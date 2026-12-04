//! Zipp codes in the window: showing this device's (as QR codes), using one read off another
//! device, and sharing as a link.

use crate::{App, Controller, CopyResult, NoticeKind, Pick, StagedSend, kind_code};
use std::rc::Rc;
use slint::{ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer};
use std::path::PathBuf;
use std::time::Instant;
use zipp_core::code::{Link, Purpose};
use zipp_core::engine::{Peer, ShareInfo};
use zipp_core::store::ReceiveMode;

/// The code dialog's tabs.
const TAB_SHARE: i32 = 2;

#[derive(Default)]
pub(crate) struct Codes {
    /// The code on show, and when it runs out.
    showing: Option<(Link, Instant, Instant)>,
    /// Shared as a link.
    share: Option<ShareInfo>,
    downloads: u32,
    /// The network went, so the link can't be opened until it's back.
    share_offline: bool,
    /// Where else the link can be opened, best first: looked up when sharing starts and when
    /// the network changes, not at every redraw.
    share_addrs: Vec<zipp_core::engine::ShareAddress>,
    /// A code read off another device, waiting for a yes.
    found: Option<Link>,
    busy: bool,
    /// The pairing the dialog is waiting on (the number `Engine::pair` gave): an answer to any other is
    /// news at most, never the dialog's.
    attempt: u64,
    error: String,
    /// Getting files ready to share (walking folders, off this thread).
    preparing: bool,
    /// Which "Copied" on the dialog's copy button is the current one.
    copy_gen: u64,
    /// Which getting-ready is the current one: closing the dialog moves it on, so one that
    /// finishes after that is dropped rather than shared.
    share_gen: u64,
    /// Sharing didn't work while the dialog was on another tab: said in the Share a link tab,
    /// and if that isn't looked at before the dialog closes, said then.
    problem_unseen: bool,
    /// Likewise a link that got ready while the dialog was on another tab.
    ready_unseen: bool,
    /// What's getting ready was asked for in the Share a link tab: closing the dialog drops it.
    /// Asked for elsewhere (the Send page), it carries on.
    share_here: bool,
    /// What's getting ready to be shared.
    trying: Vec<PathBuf>,
    /// The last try at sharing that didn't work: why, and what, for its Try again. Kept with
    /// the window closed, or the dialog, until another try works or sharing stops.
    failed: Option<(String, Vec<PathBuf>)>,
}

/// A link got ready while a dialog was on something else: said once that's closed.
const LINK_READY: &str = "The link is ready. It's on the Send page.";
/// The network changed while a link was shared: in the Share a link tab, and said in full
/// where the tab isn't open.
const MOVED: &str = "The network changed, so this is a new link. Share it again.";
const PREPARING: &str = "Getting the link ready…";
const MOVED_SAY: &str = "The network changed, so the link did too. Show the new one to whoever is opening it.";
/// No network for the link any more, said as it goes.
const OFFLINE_SAY: &str = "This device isn't on a network now, so the shared link can't be opened until it is again.";

fn purpose_of(tab: i32) -> Option<Purpose> {
    match tab {
        0 => Some(Purpose::Pair),
        1 => Some(Purpose::Once),
        _ => None,
    }
}

/// A QR code, dark on white, a few pixels a module so it stays crisp however it's scaled.
pub fn qr_image(text: &str) -> Image {
    use qrcode::{Color, EcLevel, QrCode};
    let Ok(code) = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::Q) else { return Image::default() };
    let w = code.width();
    let colors = code.to_colors();
    let scale = (480 / w).max(1);
    let size = w * scale;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(size as u32, size as u32);
    let (ink, paper) = (Rgba8Pixel { r: 18, g: 18, b: 20, a: 255 }, Rgba8Pixel { r: 255, g: 255, b: 255, a: 255 });
    for (k, px) in buf.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (k % size / scale, k / size / scale);
        *px = if colors[y * w + x] == Color::Dark { ink } else { paper };
    }
    Image::from_rgba8(buf)
}

fn clock(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

impl Controller {
    pub(crate) fn hook_codes(&self, app: &App) {
        let w = self.weak();
        macro_rules! on {
            ($setter:ident, |$c:ident $(, $arg:ident : $ty:ty)*| $body:expr) => {{
                let w = w.clone();
                app.$setter(move |$($arg: $ty),*| {
                    if let Some($c) = w.upgrade() {
                        $body
                    }
                });
            }};
        }
        on!(on_open_code, |c, tab: i32| c.open_code(tab));
        on!(on_code_tab_changed, |c, tab: i32| c.show_tab(tab));
        on!(on_new_code, |c| {
            let tab = c.with_app(|a| a.get_code_tab()).unwrap_or(0);
            c.show_tab(tab);
        });
        on!(on_code_tick, |c| c.tick_code());
        on!(on_copy_code, |c| {
            let text = c.codes.borrow().showing.as_ref().map(|(l, _, _)| l.to_text());
            if let Some(t) = text {
                c.copy_here(&t, false);
            }
        });
        on!(on_close_code, |c| c.close_codes());
        on!(on_share_again, |c| c.share_again());
        on!(on_share_staged, |c| {
            let paths = c.st.borrow().staged.clone();
            c.share(paths);
        });
        on!(on_share_pick, |c| {
            let Some(win) = c.win.borrow().as_ref().map(|w| w.win.clone_strong()) else { return };
            let weak = c.weak();
            c.shell.pick_to_send(
                win.window(),
                Pick::Any,
                Box::new(move |paths| {
                    if let Some(c) = weak.upgrade()
                        && !paths.is_empty()
                    {
                        c.share(paths);
                    }
                }),
            );
        });
        on!(on_copy_share, |c| {
            // Windows says the network changed only once it settles: the link is checked against
            // the addresses this device has now, so what's copied isn't one that leads nowhere.
            c.recheck_share();
            // Off the network the link can't be opened: nothing to copy.
            let url = c.codes.borrow().share.as_ref().filter(|_| !c.codes.borrow().share_offline).map(|s| s.url.clone());
            if let Some(u) = url {
                c.copy_here(&u, true);
            }
        });
        on!(on_stop_share, |c| c.stop_sharing());
        // By its name and address, not its place in the list: the list can change under an open
        // menu when the network does.
        on!(on_share_network_picked, |c, network: slint::SharedString| {
            let url = c.codes.borrow().share_addrs.iter().find(|a| a.network == network.as_str()).map(|a| a.url.clone());
            let Some(url) = url else { return };
            if let Some(s) = c.codes.borrow_mut().share.as_mut() {
                s.url = url;
            }
            c.restore_share();
            // Picked by the person: what was said about the network changing is out of date.
            if c.with_app(|a| a.get_share_problem() == MOVED).unwrap_or(false) {
                c.with_app(|a| a.set_share_problem("".into()));
                c.codes.borrow_mut().problem_unseen = false;
            }
        });
        on!(on_scan, |c| {
            let Some(win) = c.win.borrow().as_ref().map(|w| w.win.clone_strong()) else { return };
            let weak = c.weak();
            c.shell.scan(
                win.window(),
                Box::new(move |text| {
                    if let Some(c) = weak.upgrade()
                        && let Some(t) = text
                    {
                        c.open_link(&t);
                    }
                }),
            );
        });
        on!(on_found_confirm, |c| c.use_found(Pick::Any));
        on!(on_found_folder, |c| c.use_found(Pick::Folder));
        on!(on_found_cancel, |c| c.cancel_found());
    }

    pub(crate) fn with_app<T>(&self, f: impl FnOnce(&App) -> T) -> Option<T> {
        self.win.borrow().as_ref().map(|w| f(&w.win.global::<App>()))
    }

    /// Opens the code dialog on a tab.
    pub fn open_code(&self, tab: i32) {
        self.open();
        self.with_app(|a| {
            a.set_found_open(false);
            a.set_code_open(true);
        });
        self.show_tab(tab);
    }

    /// Shows a tab: a fresh code on the first two, what's shared on the third. Only the code in
    /// view works; the other is taken off show.
    fn show_tab(&self, tab: i32) {
        self.copy_said_done();
        // What went wrong sharing, or a link got ready, stays in its tab until it's seen there,
        // or the dialog closes. A try that didn't work is there again each time, with Try again.
        if tab == TAB_SHARE {
            let failed = {
                let mut c = self.codes.borrow_mut();
                c.problem_unseen = false;
                c.ready_unseen = false;
                c.failed.as_ref().map(|(why, _)| why.clone())
            };
            if let Some(why) = failed {
                self.with_app(|a| {
                    if a.get_share_problem().is_empty() {
                        a.set_share_problem(why.into());
                    }
                    a.set_share_retry(true);
                });
            }
        }
        for p in [Purpose::Pair, Purpose::Once] {
            if purpose_of(tab) != Some(p) {
                self.engine.hide_code(p);
            }
        }
        // Receiving from nobody: a receive-once code would let nothing in, so there isn't one.
        let blocked = purpose_of(tab) == Some(Purpose::Once) && self.engine.settings().receive_mode == ReceiveMode::Off;
        let mut shown = purpose_of(tab).filter(|_| !blocked).map(|p| {
            let (link, expires) = self.engine.show_code(p);
            (link, Instant::now(), expires)
        });
        // Off every network a code would say nowhere to find this device: there isn't one, and
        // the tab says why, until there's a network again (network_changed).
        let offline = shown.as_ref().is_some_and(|(l, _, _)| l.addrs.is_empty());
        if offline && let Some(p) = purpose_of(tab) {
            self.engine.hide_code(p);
            shown = None;
        }
        let image = shown.as_ref().map(|(l, _, _)| qr_image(&l.to_text()));
        self.codes.borrow_mut().showing = shown;
        self.with_app(|a| {
            a.set_code_tab(tab);
            a.set_code_blocked(blocked);
            a.set_code_offline(offline);
            a.set_code_image(image.unwrap_or_default());
        });
        self.tick_code();
        self.refresh_share();
    }

    /// The network changed: a code on show that says an address this device doesn't have now
    /// may lead nowhere, so there's a fresh one (or, off every network, why there isn't); and one
    /// comes by itself once there's a network again. One more address (a VPN coming on, WSL
    /// starting) leaves it: someone may be typing or scanning it.
    pub(crate) fn recheck_code_network(&self) {
        let tab = self.with_app(|a| a.get_code_open().then(|| a.get_code_tab())).flatten();
        let Some(tab) = tab.filter(|t| purpose_of(*t).is_some()) else { return };
        let now = self.engine.code_addresses();
        let stale = {
            let c = self.codes.borrow();
            match &c.showing {
                Some((l, _, _)) => now.is_empty() || l.addrs.iter().any(|a| !now.contains(a)),
                // None on show: off the network before (or receiving is off, which this leaves).
                None => self.with_app(|a| a.get_code_offline()).unwrap_or(false),
            }
        };
        if stale {
            self.show_tab(tab);
        }
    }

    /// Who can send changed: the receive-once tab, if it's on show, follows.
    pub(crate) fn recheck_code(&self) {
        let tab = self.with_app(|a| a.get_code_open().then(|| a.get_code_tab())).flatten();
        if tab == Some(1) {
            self.show_tab(1);
        }
    }

    fn tick_code(&self) {
        let left = self.codes.borrow().showing.as_ref().map(|(_, from, until)| {
            let now = Instant::now();
            let total = until.saturating_duration_since(*from).as_secs_f32().max(1.0);
            let left = until.saturating_duration_since(now);
            (left, left.as_secs_f32() / total)
        });
        let Some((left, fraction)) = left else { return };
        if left.is_zero() {
            // Ran out while on screen: here's a new one.
            let tab = self.with_app(|a| a.get_code_tab()).unwrap_or(0);
            if purpose_of(tab).is_some() {
                self.show_tab(tab);
            }
            return;
        }
        let text = format!("Works once · expires in {}", clock(left.as_secs()));
        self.with_app(|a| {
            a.set_code_left(text.into());
            a.set_code_fraction(fraction);
        });
    }

    /// The dialog for a code read from another device closed (or the window did).
    pub(crate) fn cancel_found(&self) {
        {
            let mut s = self.codes.borrow_mut();
            s.found = None;
            // Still connecting to make it one of yours: it isn't, after all.
            if std::mem::take(&mut s.busy) {
                self.engine.cancel_pair();
            }
            s.error.clear();
        }
        self.with_app(|a| a.set_found_open(false));
    }

    /// Copies the code or link on show, and says how that went on its button, in the dialog,
    /// rather than in a message that would sit over it. A `link` is checked again at each try:
    /// one the network moved away from meanwhile isn't copied, and the tab says it changed.
    fn copy_here(&self, text: &str, link: bool) {
        let text = text.to_owned();
        // This click's turn: closing the dialog, changing tab or another click moves it on, and
        // then a copy still waiting for the clipboard is dropped, and says nothing.
        let stamp = {
            let mut s = self.codes.borrow_mut();
            s.copy_gen += 1;
            s.copy_gen
        };
        let attempt = move |c: &Controller, expect| {
            if c.codes.borrow().copy_gen != stamp {
                return Err(CopyResult::Superseded);
            }
            if link && c.engine.share_url_now(&text).as_deref() != Some(text.as_str()) {
                c.recheck_share();
                return Err(CopyResult::Superseded);
            }
            match c.shell.copy_text(&text, expect) {
                CopyResult::Copied => Ok(()),
                r => Err(r),
            }
        };
        self.with_clipboard(Rc::new(attempt), move |c, r| {
            if c.codes.borrow().copy_gen != stamp {
                return;
            }
            let (said, spoken) = match r {
                Ok(()) => ("Copied", "Copied"),
                Err(CopyResult::Busy) => ("Couldn't copy", "Couldn't copy: another app is using the clipboard. Try again."),
                Err(CopyResult::Overtaken) => ("Couldn't copy", "Not copied: something else was copied meanwhile."),
                Err(_) => ("Couldn't copy", "Couldn't copy. Try again."),
            };
            c.with_app(|a| {
                a.set_copy_said(said.into());
                a.set_copy_spoken(spoken.into());
            });
            let weak = c.weak();
            slint::Timer::single_shot(std::time::Duration::from_millis(2500), move || {
                if let Some(c) = weak.upgrade()
                    && c.codes.borrow().copy_gen == stamp
                {
                    c.with_app(|a| a.set_copy_said("".into()));
                }
            });
        });
    }

    /// The copy button says what it does again.
    fn copy_said_done(&self) {
        self.codes.borrow_mut().copy_gen += 1;
        self.with_app(|a| a.set_copy_said("".into()));
    }

    /// The dialog closed: its codes stop working, and what its Share a link tab was getting
    /// ready is dropped (what the Send page asked for carries on). A link already shared keeps
    /// working, with a line on the Send page to stop it.
    pub(crate) fn close_codes(&self) {
        self.copy_said_done();
        self.engine.hide_code(Purpose::Pair);
        self.engine.hide_code(Purpose::Once);
        let (unseen, ready, preparing) = {
            let mut c = self.codes.borrow_mut();
            c.showing = None;
            if c.share_here {
                c.preparing = false;
                c.share_gen += 1;
            }
            (std::mem::take(&mut c.problem_unseen), std::mem::take(&mut c.ready_unseen), c.preparing)
        };
        let why = self.with_app(|a| {
            let why = a.get_share_problem();
            a.set_code_open(false);
            a.set_code_for("".into());
            a.set_share_preparing(preparing);
            a.set_share_problem("".into());
            why
        });
        // Sharing went wrong, or a link got ready, in a tab that wasn't looked at: said now,
        // where it will be seen.
        if let Some(why) = why.filter(|w| unseen && !w.is_empty()) {
            if why == MOVED {
                self.warn(MOVED_SAY);
            } else if self.codes.borrow().failed.is_some() {
                // A try at sharing that didn't work: with its way to try again.
                self.problem_with(&why, "Try again", |c| c.share_again());
            } else {
                self.problem(&why);
            }
        } else if ready {
            self.toast(LINK_READY);
        }
    }

    /// Stops sharing as a link, and drops a link still getting ready.
    pub fn stop_sharing(&self) {
        // A copy of it still waiting for the clipboard is dropped too, and what was said about
        // the link that's gone.
        self.copy_said_done();
        {
            let mut c = self.codes.borrow_mut();
            c.preparing = false;
            c.share_gen += 1;
            c.share = None;
            c.share_addrs.clear();
            c.problem_unseen = false;
            c.ready_unseen = false;
            c.trying.clear();
            c.failed = None;
        }
        self.with_app(|a| {
            a.set_share_problem("".into());
            a.set_share_retry(false);
        });
        self.engine.stop_sharing();
        self.refresh_share();
    }

    /// The link that's shared, in the code dialog's Share a link tab (from the menu of Zipp's
    /// icon, or a notification about it), or why the last try at one didn't work, with the way
    /// to try again; just the window if there's neither now.
    pub fn show_shared(&self) {
        let problem = self.codes.borrow().failed.is_some() || self.with_app(|a| !a.get_share_problem().is_empty()).unwrap_or(false);
        if self.codes.borrow().share.is_some() || problem {
            self.open_code(TAB_SHARE);
        } else {
            self.open();
        }
    }

    /// What's shared as a link, for the tray menu.
    pub fn shared_title(&self) -> Option<String> {
        self.codes.borrow().share.as_ref().map(|s| s.title.clone())
    }

    /// The network changed: a link on an address this device no longer has would lead nowhere,
    /// so it moves to the address it has now, and the person is told to show it again.
    pub(crate) fn recheck_share(&self) {
        let Some(old) = self.codes.borrow().share.as_ref().map(|s| s.url.clone()) else { return };
        let now = self.engine.share_url_now(&old);
        self.codes.borrow_mut().share_addrs = self.engine.share_addresses();
        let was_offline = std::mem::replace(&mut self.codes.borrow_mut().share_offline, now.is_none());
        match now {
            Some(url) if url != old => {
                if let Some(s) = self.codes.borrow_mut().share.as_mut() {
                    s.url = url;
                }
                self.restore_share();
                // In the dialog, if it's open, under Share a link's tabs: a message would wait
                // behind it. On another tab, it's there when that tab is, and said when the
                // dialog closes if it wasn't looked at.
                if self.code_open() {
                    self.with_app(|a| a.set_share_problem(MOVED.into()));
                    let seen = self.share_tab_open();
                    self.codes.borrow_mut().problem_unseen = !seen;
                    // Not looking at the window: a notification says so too, as it would with
                    // the window closed.
                    if !self.window_in_use() {
                        self.shell.notify("Zipp", MOVED_SAY, NoticeKind::Share);
                    }
                } else {
                    // Said as a problem is, with a notification when the window isn't being
                    // looked at, which leads to the new link.
                    self.problem(MOVED_SAY);
                    if !self.window_in_use() {
                        self.shell.notify("Zipp", MOVED_SAY, NoticeKind::Share);
                    }
                }
            }
            // The same address: still the list of networks may have changed (a VPN came on).
            Some(_) => self.refresh_share(),
            // Can't be opened now: a copy of it still waiting for the clipboard is dropped. Said
            // once as it goes, with a notification when the window isn't being looked at, so the
            // link isn't handed out meanwhile from memory; the window shows it till it's back.
            None => {
                self.copy_said_done();
                self.refresh_share();
                if !was_offline && !self.window_in_use() {
                    self.shell.notify("Zipp", OFFLINE_SAY, NoticeKind::Share);
                }
            }
        }
    }

    /// A new window shows what's still shared: its line on the Send page and its QR code. Also
    /// when the link changes (another network): a copy of the old one still waiting for the
    /// clipboard is dropped.
    pub(crate) fn restore_share(&self) {
        self.copy_said_done();
        let url = self.codes.borrow().share.as_ref().map(|s| s.url.clone());
        if let Some(u) = url {
            let image = qr_image(&u);
            self.with_app(|a| a.set_share_image(image));
        }
        self.refresh_share();
    }

    /// Quitting: no code works now, and sharing stops.
    pub(crate) fn end_codes(&self) {
        self.copy_said_done();
        self.engine.hide_code(Purpose::Pair);
        self.engine.hide_code(Purpose::Once);
        let sharing = {
            let mut c = self.codes.borrow_mut();
            c.showing = None;
            c.preparing = false;
            c.share_gen += 1;
            c.share.take().is_some()
        };
        if sharing {
            self.engine.stop_sharing();
        }
        self.with_app(|a| {
            a.set_code_open(false);
            a.set_code_for("".into());
        });
        self.refresh_share();
    }

    /// Walks what's to be shared on another thread, so a big folder doesn't stop the window
    /// drawing, then shares it ([`Self::shared`]).
    fn share(&self, paths: Vec<PathBuf>) {
        let turn = {
            let mut c = self.codes.borrow_mut();
            if paths.is_empty() || std::mem::replace(&mut c.preparing, true) {
                return;
            }
            c.share_gen += 1;
            c.share_gen
        };
        // The Share a link tab says so on its button, which waits meanwhile.
        let here = self.share_tab_open();
        {
            let mut c = self.codes.borrow_mut();
            c.problem_unseen = false;
            c.ready_unseen = false;
            c.share_here = here;
            c.trying = paths.clone();
            c.failed = None;
        }
        self.with_app(|a| {
            a.set_share_preparing(true);
            a.set_share_problem("".into());
            a.set_share_retry(false);
        });
        // Elsewhere it's said only if it takes a moment: most of the time the link is ready
        // straight away.
        let weak = self.weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(400), move || {
            // Not behind the dialog, where it would wait until it's out of date: its tab says so.
            if let Some(c) = weak.upgrade()
                && c.codes.borrow().preparing
                && !c.code_open()
            {
                c.toast(PREPARING);
            }
        });
        let name = self.engine.name();
        let walk = move || {
            let built = zipp_core::share::Share::build(&paths, name).map_err(|e| zipp_core::plain_error(&e));
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(c) = crate::current() {
                    c.shared(turn, built);
                }
            });
        };
        if std::thread::Builder::new().name("zipp-share".into()).spawn(walk).is_err() {
            self.codes.borrow_mut().preparing = false;
            self.share_failed("Couldn't share that: out of resources");
        }
    }

    /// Whether the dialog is open on Share a link, which then says how sharing goes itself.
    fn share_tab_open(&self) -> bool {
        self.with_app(|a| a.get_code_open() && a.get_code_tab() == TAB_SHARE).unwrap_or(false)
    }

    /// Sharing didn't work: said in the Share a link tab, with the way to try again (a message
    /// would wait behind the dialog), and if the dialog isn't open, as a problem too; with a
    /// notification when the window isn't being looked at (closed meanwhile, or behind another
    /// app), which opens that tab.
    fn share_failed(&self, why: &str) {
        self.drop_toast(PREPARING);
        // A link shared before still works: said, so the one on show isn't taken for the new one.
        let why = if self.codes.borrow().share.is_some() { format!("{why}. The link shared before still works.") } else { why.to_owned() };
        {
            let mut c = self.codes.borrow_mut();
            let paths = std::mem::take(&mut c.trying);
            c.failed = Some((why.clone(), paths));
        }
        self.with_app(|a| {
            a.set_share_preparing(false);
            a.set_share_problem(why.as_str().into());
            a.set_share_retry(true);
        });
        if self.code_open() {
            let seen = self.share_tab_open();
            self.codes.borrow_mut().problem_unseen = !seen;
        } else {
            self.problem_with(&why, "Try again", |c| c.share_again());
        }
        if !self.window_in_use() {
            self.shell.notify("Zipp", &why, NoticeKind::Share);
        }
    }

    /// The last try at sharing, again, with the same files.
    pub(crate) fn share_again(&self) {
        let paths = self.codes.borrow_mut().failed.take().map(|(_, p)| p).unwrap_or_default();
        if paths.is_empty() {
            self.show_shared();
        } else {
            self.share(paths);
        }
    }

    fn code_open(&self) -> bool {
        self.with_app(|a| a.get_code_open()).unwrap_or(false)
    }

    fn shared(&self, turn: u64, built: Result<zipp_core::share::Share, String>) {
        {
            let mut c = self.codes.borrow_mut();
            // Closed (or started again) while it was getting ready: not wanted any more.
            if !c.preparing || c.share_gen != turn {
                return;
            }
            c.preparing = false;
        }
        self.drop_toast(PREPARING);
        self.with_app(|a| a.set_share_preparing(false));
        match built.and_then(|s| self.engine.share_built(s)) {
            Ok(info) => {
                crate::arrive::make_share_previews(info.previews.clone(), self.shell.thumbnailer());
                let image = qr_image(&info.url);
                {
                    let mut c = self.codes.borrow_mut();
                    c.share = Some(info);
                    c.downloads = 0;
                    c.share_offline = false;
                    c.share_addrs = self.engine.share_addresses();
                    c.trying.clear();
                    c.failed = None;
                }
                self.with_app(|a| a.set_share_retry(false));
                // A dialog open on something else meanwhile (a code being shown to someone, or a
                // device being added): it stays as it is, and the link waits in its tab and on
                // the Send page, said when that dialog closes. Otherwise the dialog shows it.
                // The window closed meanwhile stays closed: the link is on the Send page when
                // it's opened (and in the menu of Zipp's icon), and a notification says so.
                let shown = self.window_visible();
                let elsewhere = self
                    .with_app(|a| (a.get_code_open() && a.get_code_tab() != TAB_SHARE) || a.get_found_open() || a.get_address_open())
                    .unwrap_or(false);
                self.with_app(|a| a.set_share_problem("".into()));
                if !shown || elsewhere {
                    self.with_app(|a| a.set_share_image(image));
                    self.refresh_share();
                    if self.code_open() {
                        self.codes.borrow_mut().ready_unseen = true;
                    } else if shown {
                        self.toast(LINK_READY);
                    }
                } else {
                    self.with_app(|a| {
                        a.set_share_image(image);
                        a.set_found_open(false);
                        a.set_code_open(true);
                    });
                    self.show_tab(TAB_SHARE);
                }
                // Not looking at the window (behind another app, say): it isn't brought forward
                // over what they're doing.
                if !self.window_in_use() {
                    self.notify("Zipp", LINK_READY, NoticeKind::Share);
                }
            }
            Err(e) => self.share_failed(&format!("Couldn't share that: {e}")),
        }
    }

    pub(crate) fn refresh_share(&self) {
        let (info, downloads, offline, networks, network, preparing) = {
            let c = self.codes.borrow();
            let networks: Vec<slint::SharedString> = c.share_addrs.iter().map(|a| a.network.as_str().into()).collect();
            let network = c.share.as_ref().and_then(|s| c.share_addrs.iter().position(|a| a.url == s.url)).unwrap_or(0);
            (c.share.clone(), c.downloads, c.share_offline, networks, network, c.preparing)
        };
        self.with_app(|a| {
            a.set_sharing(info.is_some());
            a.set_share_preparing(preparing);
            a.set_share_offline(offline);
            // Only when they change, so an open menu of them isn't made afresh each download.
            if !a.get_share_networks().iter().eq(networks.iter().cloned()) {
                a.set_share_networks(slint::ModelRc::new(slint::VecModel::from(networks)));
                a.set_share_networks_turn(a.get_share_networks_turn() + 1);
            }
            a.set_share_network(network as i32);
            if let Some(s) = &info {
                a.set_share_url(s.url.clone().into());
                a.set_share_title(if s.files == 1 { format!("Sharing {}", s.title) } else { format!("Sharing {} files", s.files) }.into());
                let count = match downloads {
                    0 => "no downloads yet".to_owned(),
                    1 => "1 download".to_owned(),
                    n => format!("{n} downloads"),
                };
                a.set_share_detail(if offline {
                    "Not on a network now, so it can't be opened".into()
                } else {
                    format!("{}{} · {count}", zipp_core::engine::human_bytes(s.bytes), crate::fmt::left_out(s.skipped as u64)).into()
                });
            }
        });
    }

    /// A download of a link finished: counted on it if it's still the one shared, not on one
    /// that took its place.
    pub(crate) fn downloaded(&self, token: &str, count: u32) {
        let sharing = {
            let mut c = self.codes.borrow_mut();
            let this = c.share.as_ref().is_some_and(|s| s.token == token);
            if this {
                c.downloads = count;
            }
            this
        };
        if sharing {
            self.refresh_share();
        }
    }

    /// A code read with the camera, pasted into Add by address or opened from another app:
    /// asks before using it.
    pub fn open_link(&self, text: &str) {
        // A web page from the share sheet, to send to a device that opens it.
        if let Some(url) = zipp_core::code::send_link_target(text) {
            self.stage_link(url);
            return;
        }
        let Some(link) = Link::parse(text) else {
            self.open();
            self.problem("That isn't a Zipp code");
            return;
        };
        if link.id == self.engine.id() {
            self.open();
            self.toast("That's this device's own code");
            return;
        }
        let known = self.engine.devices().into_iter().find(|d| d.id == link.id);
        let name = known.as_ref().map(|d| d.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| if link.name.is_empty() { "this device".into() } else { link.name.clone() });
        let kind = known.as_ref().map(|d| kind_code(d.kind)).unwrap_or(0);
        let detail = link.id.short();
        let purpose = if link.purpose == Purpose::Pair { 0 } else { 1 };
        // This replaces whatever the dialogs were doing: a device still being made one of yours,
        // or added by address, isn't after all (and can't answer into this dialog).
        {
            let mut c = self.codes.borrow_mut();
            if std::mem::take(&mut c.busy) {
                self.engine.cancel_pair();
            }
            c.found = Some(link);
            c.error.clear();
        }
        self.cancel_address();
        self.open();
        self.with_app(|a| {
            a.set_address_open(false);
            a.set_found_purpose(purpose);
            a.set_found_name(name.into());
            a.set_found_kind(kind);
            a.set_found_detail(detail.into());
            a.set_found_busy(false);
            a.set_found_error("".into());
            a.set_found_open(true);
        });
    }

    /// `pick`: what to ask for, sending once with nothing waiting to go.
    fn use_found(&self, pick: Pick) {
        let Some(link) = self.codes.borrow().found.clone() else { return };
        match link.purpose {
            Purpose::Pair => {
                {
                    let mut c = self.codes.borrow_mut();
                    c.busy = true;
                    c.error.clear();
                }
                self.with_app(|a| {
                    a.set_found_busy(true);
                    a.set_found_error("".into());
                });
                let attempt = self.engine.pair(link);
                self.codes.borrow_mut().attempt = attempt;
            }
            Purpose::Once => {
                // What's staged stays, like any send, and its card says how it went.
                let staged = self.st.borrow().staged.clone();
                if !staged.is_empty() {
                    let device = link.id.to_text();
                    let name = self.engine.devices().into_iter().find(|d| d.id == link.id).map(|d| d.name).filter(|n| !n.is_empty()).unwrap_or_else(|| link.name.clone());
                    let transfer = self.send_once(&link, staged, false);
                    {
                        let mut st = self.st.borrow_mut();
                        if st.sent_for != st.staged {
                            st.sent_for = st.staged.clone();
                            st.staged_sends.clear();
                        }
                        st.staged_sends.retain(|s| s.device != device);
                        st.staged_sends.push(StagedSend::new(device, name, transfer));
                    }
                    self.refresh_sent();
                    return;
                }
                let Some(win) = self.win.borrow().as_ref().map(|w| w.win.clone_strong()) else { return };
                let weak = self.weak();
                self.shell.pick_to_send(
                    win.window(),
                    pick,
                    Box::new(move |paths| {
                        if let Some(c) = weak.upgrade()
                            && !paths.is_empty()
                        {
                            c.send_once(&link, paths, true);
                        }
                    }),
                );
            }
        }
    }

    /// Sends to a device that showed a code for it. Files picked just for it have nowhere else
    /// to show how they're doing, so Transfers comes up; what's staged has its card.
    fn send_once(&self, link: &Link, paths: Vec<PathBuf>, show: bool) -> zipp_core::engine::TransferId {
        self.codes.borrow_mut().found = None;
        let id = self.engine.send_invited(link, paths);
        if show {
            self.st.borrow_mut().page = 1;
        }
        self.with_app(|a| {
            a.set_found_open(false);
            if show {
                a.set_page(1);
            }
        });
        id
    }

    /// Using another device's pairing code finished.
    pub(crate) fn paired(&self, attempt: u64, result: Result<Peer, String>) {
        // The answer the dialog is waiting for, rather than one to an attempt before it.
        let awaited = {
            let c = self.codes.borrow();
            c.busy && c.attempt == attempt
        };
        match result {
            Ok(peer) => {
                // The dialog goes only if it's about making this device yours: one finishing
                // after its dialog closed leaves a newer one as it is, for another device, or
                // for sending to this one with its Receive once code.
                let ours = {
                    let mut c = self.codes.borrow_mut();
                    // Not if it's busy with a newer attempt for it: that one finishes for itself.
                    let ours = c.found.as_ref().is_some_and(|l| l.id == peer.id && l.purpose == Purpose::Pair) && (awaited || !c.busy);
                    if ours {
                        c.found = None;
                        c.busy = false;
                        c.error.clear();
                    }
                    ours
                };
                if ours {
                    self.with_app(|a| {
                        a.set_found_busy(false);
                        a.set_found_open(false);
                    });
                }
                // Also when it finished after the dialog was closed: it's still news.
                let text = format!("{} is now one of your devices", peer.name);
                self.toast(&text);
                if !self.window_in_use() {
                    self.notify(&text, "", NoticeKind::Info);
                }
            }
            Err(e) => {
                // An earlier attempt's failure, arriving after another began: not this dialog's.
                if !awaited {
                    return;
                }
                {
                    let mut c = self.codes.borrow_mut();
                    c.busy = false;
                    c.error = e.clone();
                }
                self.with_app(|a| {
                    a.set_found_busy(false);
                    a.set_found_error(e.into());
                });
            }
        }
    }

    /// Someone used a code this device showed.
    pub(crate) fn code_used(&self, purpose: Purpose, peer: Peer, code: [u8; zipp_core::code::SECRET_LEN]) {
        let tab = if purpose == Purpose::Pair { 0 } else { 1 };
        // That very code: one made since (New code) stays up, for whoever it's for.
        let same = self.codes.borrow().showing.as_ref().is_some_and(|(l, _, _)| l.secret == code);
        let showing = same && self.with_app(|a| a.get_code_open() && a.get_code_tab() == tab).unwrap_or(false);
        if showing {
            // Spent: a copy of it still waiting for the clipboard is dropped.
            self.copy_said_done();
            self.codes.borrow_mut().showing = None;
            self.with_app(|a| {
                a.set_code_open(false);
                a.set_code_for("".into());
            });
        }
        let text = match purpose {
            Purpose::Pair => format!("{} is now one of your devices", peer.name),
            Purpose::Once => format!("{} is sending you something", peer.name),
        };
        // What's coming shows in Transfers; not switched to under a dialog that's still open (a
        // request, Add a device), which the toast doesn't interrupt either.
        let covered = self.with_app(|a| a.get_requests().row_count() > 0 || a.get_address_open() || a.get_code_open() || a.get_found_open()).unwrap_or(false);
        if purpose == Purpose::Once && !covered {
            self.st.borrow_mut().page = 1;
            self.with_app(|a| a.set_page(1));
        }
        if self.window_in_use() {
            self.toast(&text);
        } else {
            self.notify(&text, "", NoticeKind::Info);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes a code as drawn, with Zipp's mark over its middle as the window shows it.
    fn read_back(text: &str) -> String {
        let image = qr_image(text);
        let buf = image.to_rgba8().expect("pixels");
        let size = buf.width() as usize;
        let px = buf.as_slice();
        // The tile's mark covers 19% of a 196 px tile, whose code is 168 px across.
        let mark = size * 19 * 196 / 100 / 168;
        let lo = (size - mark) / 2;
        let quiet = size / 8;
        let full = size + 2 * quiet;
        let mut img = rqrr::PreparedImage::prepare_from_greyscale(full, full, |x, y| {
            let (Some(x), Some(y)) = (x.checked_sub(quiet), y.checked_sub(quiet)) else { return 255 };
            if x >= size || y >= size {
                return 255;
            }
            if (lo..lo + mark).contains(&x) && (lo..lo + mark).contains(&y) {
                return 18;
            }
            px[y * size + x].r
        });
        let grids = img.detect_grids();
        assert_eq!(grids.len(), 1, "one code found");
        grids[0].decode().expect("decodes").1
    }

    #[test]
    fn codes_read_back_through_the_mark() {
        let link = "zipp://add?d=JKHY44ZI3IS2BJAGQ6RVWLMVZCQ5ZERB7JS7JOU4OCDEM5A4WTPA&s=G4NOC7XJUYU6OOEZ&a=192.168.1.127:58870,10.20.30.40:58870,172.16.0.5:58870&n=Alex%27s%20MacBook%20Pro";
        assert_eq!(read_back(link), link);
        let url = "http://192.168.1.127:58870/yyxbk34w5x3dto3ujhla";
        assert_eq!(read_back(url), url);
    }
}
