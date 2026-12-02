//! Zipp's window (Slint) and the controller behind it. Platform-neutral: the OS is reached
//! only through [`Shell`].
//!
//! The window is created only when it's opened and dropped when it's closed, so a copy sitting
//! in the tray holds no UI state beyond a few lists. All of this runs on the UI thread; engine
//! events arrive through [`Controller::handle`], which the platform calls on that thread.

mod arrive;
mod codes;
mod fmt;
pub use arrive::{PREVIEW_PX, Thumb, Thumbnailer, thumbnail};
#[cfg(unix)]
pub use fmt::local_time;
pub use zipp_core::names::Media;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;
use zipp_core::engine::{Device, Engine, Event, IncomingRequest, Target, TransferId, TransferInfo, TransferState};
use zipp_core::identity::DeviceId;
use zipp_core::proto::DeviceKind;
use zipp_core::store::{Direction, ReceiveMode, Settings};

slint::include_modules!();

pub type Rgb = (u8, u8, u8);

/// What's moving right now, summed over every transfer that hasn't finished.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Activity {
    pub sending: usize,
    pub receiving: usize,
    /// Sends waiting to reconnect after their connection dropped.
    pub reconnecting: usize,
    /// Bytes moved and expected, over transfers that have started moving.
    pub done: u64,
    pub total: u64,
}

impl Activity {
    pub fn active(&self) -> usize {
        self.sending + self.receiving
    }

    /// 0 to 1, or None while nothing is moving yet.
    pub fn fraction(&self) -> Option<f64> {
        (self.total > 0).then(|| (self.done as f64 / self.total as f64).clamp(0.0, 1.0))
    }
}

/// A transfer as the system shows it outside the window: on iOS, a Live Activity while it moves
/// and a notification when something has arrived.
#[derive(Clone, Debug)]
pub struct Live {
    pub id: TransferId,
    pub incoming: bool,
    pub peer: String,
    /// "12 photos and videos", or the transfer's title.
    pub title: String,
    pub progress: f64,
    /// "920 MB of 1.4 GB" and "about 5 s left" (may be empty).
    pub moved: String,
    pub left: String,
    pub state: LiveState,
    /// The newest photo that has arrived, for a thumbnail.
    pub preview: Option<PathBuf>,
    /// Where a finished transfer's items are, and every photo and video among them.
    pub saved: Vec<PathBuf>,
    pub media: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LiveState {
    /// Connecting, or waiting for an answer.
    Starting,
    Moving,
    Done,
    Failed(String),
}

/// The window system, with a hook that keeps cards (windows of their own in the corner of the
/// screen) from taking the focus or a taskbar button. Platforms select it before making any
/// window; Windows, which starts it only when something first needs a window, gets it then.
pub fn backend() -> slint::BackendSelector {
    slint::BackendSelector::new().with_winit_window_attributes_hook(|attrs| {
        if attrs.title != "Zipp card" {
            return attrs;
        }
        let attrs = attrs.with_active(false).with_resizable(false);
        #[cfg(windows)]
        {
            use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
            attrs.with_skip_taskbar(true)
        }
        #[cfg(not(windows))]
        attrs
    })
}

/// Selects [`backend`] unless the platform already selected one.
fn ensure_backend() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = backend().select();
    });
}

thread_local! {
    static CURRENT: RefCell<Weak<Controller>> = const { RefCell::new(Weak::new()) };
}

/// The controller, for work finished on another thread and handed back to this one.
fn current() -> Option<Rc<Controller>> {
    CURRENT.with(|c| c.borrow().upgrade())
}

/// Where cards stack up from, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardCorner {
    pub x: i32,
    pub y: i32,
    /// The top of the work area: cards stop stacking before they reach it.
    pub top: i32,
    pub scale: f32,
}

/// Why a notification was shown, so a click on it can lead to the right place.
#[derive(Clone, Debug)]
pub enum NoticeKind {
    Request(TransferId),
    Received(Vec<PathBuf>),
    Info,
}

pub trait Shell {
    fn pick_files(&self, parent: &slint::Window) -> Vec<PathBuf>;
    fn pick_folder(&self, parent: &slint::Window, title: &str) -> Option<PathBuf>;
    /// Asks for something to send and calls `done` with it, or with nothing if the person
    /// cancelled. Phones show their pickers as sheets that answer later; the default uses the
    /// blocking pickers above.
    fn pick_to_send(&self, parent: &slint::Window, what: Pick, done: Box<dyn FnOnce(Vec<PathBuf>)>) {
        let paths = match what {
            Pick::Folder => self.pick_folder(parent, "Choose a folder to send").into_iter().collect(),
            Pick::Files | Pick::Any => self.pick_files(parent),
        };
        done(paths);
    }
    /// Files on the clipboard (copied in Explorer).
    fn clipboard_files(&self) -> Vec<PathBuf>;
    fn copy_text(&self, text: &str);
    /// Opens a file manager window with `path` selected.
    fn reveal(&self, path: &Path);
    /// Opens a file in the app the system picks for it.
    fn open_file(&self, path: &Path);
    /// Opens what one transfer saved (its top-level files and folders). A computer opens a lone
    /// file in its app, and shows anything else, or anything that would run as a program, in its
    /// folder. A phone overrides this to preview them all.
    fn open_received(&self, paths: &[PathBuf]) {
        match paths {
            [one] if one.is_file() && !runs_as_program(one) => self.open_file(one),
            [first, ..] => self.reveal(first),
            [] => {}
        }
    }
    fn open_dir(&self, path: &Path);
    /// Opens a web page in the default browser. Only ever given an http or https address that
    /// passed [`zipp_core::proto::clean_link`].
    fn open_url(&self, url: &str);
    fn set_launch_at_login(&self, on: bool) -> Result<(), String>;
    /// A Unix time as the user's locale writes it: "14:32", "Yesterday 09:10", "3 Nov".
    fn format_time(&self, unix: i64) -> String;
    fn system_dark(&self) -> bool;
    fn animations(&self) -> bool;
    /// Title bar colours, after the window is shown.
    fn style_window(&self, window: &slint::Window, dark: bool, background: Rgb);
    /// Brings the window to the front (or flashes it, if Windows won't allow that).
    fn bring_to_front(&self, window: &slint::Window);
    fn notify(&self, title: &str, body: &str, kind: NoticeKind);
    /// Called after the window is closed and dropped: a chance to hand its memory back.
    fn release_memory(&self) {}
    /// Transfers started, moved or finished. `window` is the open window, if there is one.
    fn activity(&self, _window: Option<&slint::Window>, _a: &Activity) {}
    /// Quits the whole app.
    fn quit(&self);
    /// Whether there's a tray (or menu bar) icon to keep running in with the window closed.
    /// Without one, closing the window quits once nothing is in flight.
    fn has_tray(&self) -> bool {
        true
    }
    /// Where something saved earlier is now. iOS moves an app's folder when the app is updated,
    /// so paths kept in the history need re-pointing there.
    fn locate(&self, saved: &Path) -> PathBuf {
        saved.to_path_buf()
    }
    /// A phone or tablet: bigger type and controls, and no dragging files in or copying them.
    fn touch(&self) -> bool {
        false
    }
    /// Draws the page tabs the system's own way (iOS, in its glass), floating over the bottom of
    /// the window, and returns the height they cover there. `None`: the window draws its own.
    /// Called again whenever anything in `tabs` changes.
    fn tab_bar(&self, _window: &slint::Window, _tabs: &Tabs) -> Option<f32> {
        None
    }
    /// Whether there's a camera to read Zipp codes with.
    fn can_scan(&self) -> bool {
        false
    }
    /// Reads a QR code with the camera and calls `done` with its text, or None if the person
    /// cancelled.
    fn scan(&self, _window: &slint::Window, done: Box<dyn FnOnce(Option<String>)>) {
        done(None);
    }
    /// Makes previews of what arrives. The default reads common image formats.
    fn thumbnailer(&self) -> Thumbnailer {
        arrive::thumbnail
    }
    /// A folder as the person knows it: "Downloads › Holiday", "On My iPhone › Zipp".
    fn place_name(&self, dir: &Path) -> String {
        fmt::short_path(dir, 48)
    }
    /// Whether photos and videos can go into the system's photo library.
    fn can_save_photos(&self) -> bool {
        false
    }
    fn save_to_photos(&self, _paths: Vec<PathBuf>) {}
    /// The system's share sheet, for files.
    fn share(&self, _window: &slint::Window, _paths: Vec<PathBuf>) {}
    /// The bottom right corner of the screen's work area (clear of the taskbar) in physical
    /// pixels, and the screen's scale, for cards in windows of their own. None: cards go in the
    /// corner of Zipp's window instead.
    fn card_corner(&self) -> Option<CardCorner> {
        None
    }
    /// A card's window now exists, not yet shown: round its corners, keep it out of the way.
    fn style_card(&self, _window: &slint::Window) {}
    /// How opaque a card's window is, from 0 to 1, as it fades in or out. Cards still slide
    /// where a system can't fade a window.
    fn card_alpha(&self, _window: &slint::Window, _alpha: f32) {}
    /// Puts a card's window on screen `alpha` opaque: `show` shows it. Where showing a window
    /// undoes its styling, the shell puts it back before the window can be seen.
    fn show_card(&self, window: &slint::Window, alpha: f32, show: &mut dyn FnMut()) {
        show();
        self.card_alpha(window, alpha);
    }
    /// Whether files can be put on the clipboard, to paste into another app.
    fn can_copy_files(&self) -> bool {
        false
    }
    /// Puts files on the clipboard as if they were copied in the file manager, and `picture`
    /// (one photo, full size) too, for apps that take a picture rather than a file. True if the
    /// clipboard took them.
    fn copy_files(&self, _paths: &[PathBuf], _picture: Option<&Thumb>) -> bool {
        false
    }
    /// Lets the person drag files out of `window` (a card) into another app, while the mouse
    /// button is down. True if they were dropped somewhere; false if not, or if this system can't.
    fn drag_out(&self, _window: &slint::Window, _paths: &[PathBuf]) -> bool {
        false
    }
    /// A transfer started, moved or finished, either way: for a Live Activity, and a
    /// notification when something has arrived while Zipp isn't on screen.
    fn live(&self, _l: &Live) {}
}

/// What to ask for, to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Files,
    Folder,
    /// Whatever the person chooses: on a phone, photos and videos, the camera, files or a folder.
    Any,
}

/// What a system-drawn tab bar shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tabs {
    /// The window is narrow enough for tabs (wider ones have a pill of pages at the top).
    pub narrow: bool,
    /// Something covers the page (an incoming request, a dialog): the tabs step aside.
    pub covered: bool,
    pub page: i32,
    /// Transfers in progress, for a count on the Transfers tab.
    pub active: i32,
    /// The room the system keeps at the bottom of the window (the home bar), in logical pixels.
    pub bottom_inset: f32,
}

#[derive(Default)]
struct State {
    /// Newest first.
    transfers: Vec<TransferInfo>,
    requests: Vec<IncomingRequest>,
    staged: Vec<PathBuf>,
    /// A web page waiting for a device to be picked, from a phone's share sheet. Staged files
    /// and a staged page replace each other.
    staged_link: Option<String>,
    /// The next drop replaces what's staged rather than adding to it.
    drop_fresh: bool,
    address_busy: bool,
    address_error: String,
    listen_error: Option<String>,
    toast: String,
    toast_gen: u64,
    page: i32,
}

struct Window {
    win: MainWindow,
    transfers: Rc<VecModel<TransferRow>>,
    /// Not yet styled: the native window appears only once the event loop runs.
    fresh: Cell<bool>,
}

pub struct Controller {
    engine: Engine,
    shell: Box<dyn Shell>,
    st: RefCell<State>,
    win: RefCell<Option<Window>>,
    me: RefCell<Weak<Controller>>,
    quitting: Cell<bool>,
    codes: RefCell<codes::Codes>,
    arrivals: RefCell<arrive::Arrivals>,
}

fn kind_code(k: DeviceKind) -> i32 {
    match k {
        DeviceKind::Desktop => 1,
        DeviceKind::Laptop => 2,
        DeviceKind::Phone => 3,
        DeviceKind::Tablet => 4,
        DeviceKind::Unknown => 0,
    }
}

impl Controller {
    pub fn new(engine: Engine, shell: Box<dyn Shell>) -> Rc<Controller> {
        let c = Rc::new(Controller {
            engine,
            shell,
            st: RefCell::new(State::default()),
            win: RefCell::new(None),
            me: RefCell::new(Weak::new()),
            quitting: Cell::new(false),
            codes: RefCell::default(),
            arrivals: RefCell::default(),
        });
        *c.me.borrow_mut() = Rc::downgrade(&c);
        CURRENT.with(|cur| *cur.borrow_mut() = Rc::downgrade(&c));
        c
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    fn weak(&self) -> Weak<Controller> {
        self.me.borrow().clone()
    }

    pub fn window_visible(&self) -> bool {
        self.win.borrow().as_ref().is_some_and(|w| w.win.window().is_visible())
    }

    /// Transfers still running, for "quit anyway?" decisions.
    pub fn active(&self) -> usize {
        self.st.borrow().transfers.iter().filter(|t| !t.state.is_final()).count()
    }

    pub fn is_quitting(&self) -> bool {
        self.quitting.get()
    }

    pub fn activity(&self) -> Activity {
        let mut a = Activity::default();
        for t in self.st.borrow().transfers.iter().filter(|t| !t.state.is_final()) {
            match t.direction {
                Direction::Sent => a.sending += 1,
                Direction::Received => a.receiving += 1,
            }
            if t.state == TransferState::Reconnecting {
                a.reconnecting += 1;
            }
            if matches!(t.state, TransferState::Transferring | TransferState::Reconnecting) {
                a.done += t.done;
                a.total += t.total;
            }
        }
        a
    }

    fn report_activity(&self) {
        let a = self.activity();
        let w = self.win.borrow();
        self.shell.activity(w.as_ref().map(|w| w.win.window()), &a);
    }

    // ---- opening and closing the window ----------------------------------------------------

    /// Shows the window, creating it if needed, and brings it to the front.
    pub fn open(&self) {
        if self.win.borrow().is_none() {
            match self.build() {
                Ok(w) => *self.win.borrow_mut() = Some(w),
                Err(e) => {
                    self.shell.notify("Zipp", &format!("The window couldn't open: {e}"), NoticeKind::Info);
                    return;
                }
            }
            self.refresh_all();
        }
        let w = self.win.borrow();
        let Some(w) = w.as_ref() else { return };
        let _ = w.win.show();
        self.apply_theme(&w.win);
        self.sync_tabs(&w.win);
        self.shell.bring_to_front(w.win.window());
    }

    /// Hands the tabs to the system, where it draws them, and leaves room for them.
    fn sync_tabs(&self, win: &MainWindow) {
        let app = win.global::<App>();
        let tabs = Tabs { narrow: win.get_compact(), covered: win.get_modal(), page: app.get_page(), active: app.get_active_count(), bottom_inset: win.get_bottom_inset() };
        let space = self.shell.tab_bar(win.window(), &tabs);
        app.set_native_tabs(space.is_some());
        app.set_bottom_space(space.unwrap_or(0.0));
    }

    /// Whether the window exists (shown, or about to be).
    pub fn has_window(&self) -> bool {
        self.win.borrow().is_some()
    }

    /// Whether anything of the UI is on screen: the window, or a card.
    pub fn has_ui(&self) -> bool {
        self.has_window() || self.has_cards()
    }

    /// Hides and drops the window and any cards, for quitting.
    pub fn close_window(&self) {
        self.end_codes();
        self.end_arrivals();
        let w = self.win.borrow_mut().take();
        if let Some(w) = w {
            let _ = w.win.hide();
        }
    }

    /// The network changed: look for devices again and show the new address.
    pub fn network_changed(&self) {
        self.engine.network_changed();
        self.refresh_status();
    }

    /// From the tray menu.
    pub fn set_receive_mode(&self, mode: ReceiveMode) {
        let mut s = self.engine.settings();
        s.receive_mode = mode;
        self.engine.update_settings(s);
        self.refresh_settings();
        self.refresh_status();
    }

    pub fn open_page(&self, page: i32) {
        self.st.borrow_mut().page = page;
        self.open();
        self.with_win(|w| w.global::<App>().set_page(page));
    }

    /// Files handed over from Explorer or a second launch: open the window with them ready.
    pub fn stage(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            self.open();
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            st.staged = paths;
            st.staged_link = None;
            st.page = 0;
        }
        self.open();
        self.with_win(|w| w.global::<App>().set_page(0));
        self.refresh_staged();
    }

    /// A web page to send, from a phone's share sheet: open the window ready to pick the
    /// device that should open it.
    pub fn stage_link(&self, url: String) {
        {
            let mut st = self.st.borrow_mut();
            st.staged.clear();
            st.staged_link = Some(url);
            st.page = 0;
        }
        self.open();
        self.with_win(|w| w.global::<App>().set_page(0));
        self.refresh_staged();
    }

    /// Closing the window leaves Zipp running in the tray.
    fn closes_to_tray(&self) -> bool {
        self.shell.has_tray() && self.engine.settings().close_to_tray
    }

    fn close_requested(&self) -> slint::CloseRequestResponse {
        let to_tray = self.closes_to_tray();
        if to_tray || self.active() > 0 {
            // Drop the window (and everything it holds) once this callback has returned.
            let weak = self.weak();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(c) = weak.upgrade()
                    && !c.window_visible()
                {
                    c.end_codes();
                    c.win.borrow_mut().take();
                    c.shell.release_memory();
                }
            });
            if !to_tray {
                self.shell.notify("Zipp is still running", "It closes when the transfers in progress finish.", NoticeKind::Info);
                self.quitting.set(true);
            }
            slint::CloseRequestResponse::HideWindow
        } else {
            self.shell.quit();
            slint::CloseRequestResponse::HideWindow
        }
    }

    fn with_win(&self, f: impl FnOnce(&MainWindow)) {
        if let Some(w) = self.win.borrow().as_ref() {
            f(&w.win);
        }
    }

    fn apply_theme(&self, win: &MainWindow) {
        let t = win.global::<Theme>();
        let dark = self.shell.system_dark();
        t.set_dark(dark);
        t.set_motion(self.shell.animations());
        t.set_touch(self.shell.touch());
        // The page colour (Theme.background), for the title bar.
        let bg = if dark { (0x0d, 0x0d, 0x0f) } else { (0xf0, 0xf0, 0xf2) };
        self.shell.style_window(win.window(), dark, bg);
    }

    fn build(&self) -> Result<Window, String> {
        ensure_backend();
        let win = MainWindow::new().map_err(|e| e.to_string())?;
        let transfers = Rc::new(VecModel::<TransferRow>::default());
        let app = win.global::<App>();
        app.set_has_tray(self.shell.has_tray());
        app.set_transfers(ModelRc::from(transfers.clone()));
        app.set_version(env!("CARGO_PKG_VERSION").into());
        app.set_page(self.st.borrow().page);
        app.set_can_scan(self.shell.can_scan());
        self.hook_codes(&app);
        self.hook_arrivals(&app);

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
        on!(on_navigate, |c, page: i32| {
            c.st.borrow_mut().page = page;
            c.with_win(|w| w.global::<App>().set_page(page));
        });
        on!(on_chrome_changed, |c| c.with_win(|w| c.sync_tabs(w)));
        on!(on_send_files, |c, id: SharedString| c.send_picked(&id, Pick::Files));
        on!(on_send_folder, |c, id: SharedString| c.send_picked(&id, Pick::Folder));
        on!(on_send_any, |c, id: SharedString| c.send_picked(&id, Pick::Any));
        on!(on_send_clipboard, |c, id: SharedString| {
            let files = c.shell.clipboard_files();
            if files.is_empty() {
                c.toast("There are no copied files. Copy some in File Explorer first.");
            } else {
                c.send_to(&id, files);
            }
        });
        on!(on_send_staged, |c, id: SharedString| {
            let link = c.st.borrow_mut().staged_link.take();
            if let Some(url) = link {
                c.refresh_staged();
                c.send_link_to(&id, url);
                return;
            }
            let files = std::mem::take(&mut c.st.borrow_mut().staged);
            c.refresh_staged();
            if !files.is_empty() {
                c.send_to(&id, files);
            }
        });
        on!(on_choose_files, |c| {
            // A handle of its own, so nothing is borrowed while the picker is open.
            let Some(win) = c.win.borrow().as_ref().map(|w| w.win.clone_strong()) else { return };
            let weak = c.weak();
            c.shell.pick_to_send(
                win.window(),
                Pick::Files,
                Box::new(move |paths| {
                    if let Some(c) = weak.upgrade() {
                        c.stage(paths);
                    }
                }),
            );
        });
        on!(on_clear_staged, |c| {
            c.st.borrow_mut().staged.clear();
            c.st.borrow_mut().staged_link = None;
            c.refresh_staged();
        });
        on!(on_forget, |c, id: SharedString| {
            if let Some(id) = DeviceId::parse(&id) {
                c.engine.forget(id);
                c.toast("No longer one of your devices");
            }
        });
        on!(on_refresh, |c| {
            c.engine.refresh();
            c.toast("Looking for devices…");
        });
        on!(on_add_address, |c, text: SharedString| {
            if zipp_core::code::Link::parse(&text).is_some() {
                c.open_link(&text);
                return;
            }
            {
                let mut st = c.st.borrow_mut();
                st.address_busy = true;
                st.address_error.clear();
            }
            c.refresh_address();
            c.engine.probe(text.to_string());
        });
        on!(on_accept, |c, id: i32, mine: bool| c.answer(id as TransferId, true, mine));
        on!(on_decline, |c, id: i32| c.answer(id as TransferId, false, false));
        on!(on_cancel, |c, id: i32| c.engine.cancel(id as TransferId));
        on!(on_retry, |c, id: i32| {
            if c.engine.retry(id as TransferId).is_some() {
                c.dismiss(id as TransferId);
            }
        });
        on!(on_open_transfer, |c, id: i32| {
            let link = c.st.borrow().transfers.iter().find(|t| t.id == id as TransferId).and_then(|t| t.link.clone());
            if let Some(url) = link {
                c.shell.open_url(&url);
                return;
            }
            let paths = c.st.borrow().transfers.iter().find(|t| t.id == id as TransferId).map(|t| t.saved_to.clone()).unwrap_or_default();
            c.shell.open_received(&paths);
        });
        on!(on_reveal_transfer, |c, id: i32| {
            let path = c.st.borrow().transfers.iter().find(|t| t.id == id as TransferId).and_then(|t| t.saved_to.first().cloned());
            if let Some(p) = path {
                c.shell.reveal(&p);
            }
        });
        on!(on_dismiss_transfer, |c, id: i32| c.dismiss(id as TransferId));
        on!(on_clear_finished, |c| {
            c.st.borrow_mut().transfers.retain(|t| !t.state.is_final());
            c.refresh_transfers();
        });
        on!(on_clear_history, |c| c.engine.clear_history());
        on!(on_open_history, |c, i: i32| {
            let h = c.engine.history();
            let Some(e) = h.get(i as usize) else { return };
            if let Some(url) = e.link.as_deref() {
                c.shell.open_url(url);
                return;
            }
            let paths = saved_items(c.shell.as_ref(), e);
            match (saved_dir(c.shell.as_ref(), e), paths.is_empty()) {
                (_, false) => c.shell.open_received(&paths),
                (Some(dir), true) => c.shell.open_dir(&dir),
                (None, true) => {}
            }
        });
        on!(on_reveal_history, |c, i: i32| {
            let h = c.engine.history();
            let Some(e) = h.get(i as usize) else { return };
            match (saved_items(c.shell.as_ref(), e).first(), saved_dir(c.shell.as_ref(), e)) {
                (Some(p), _) => c.shell.reveal(p),
                (None, Some(dir)) => c.shell.open_dir(&dir),
                (None, None) => {}
            }
        });
        on!(on_choose_download_dir, |c| {
            let picked = c.win.borrow().as_ref().and_then(|w| c.shell.pick_folder(w.win.window(), "Save received files to"));
            if let Some(dir) = picked {
                let mut s = c.engine.settings();
                s.download_dir = Some(dir);
                c.engine.update_settings(s);
                c.refresh_settings();
            }
        });
        on!(on_open_download_dir, |c| {
            let d = c.engine.download_dir();
            let _ = std::fs::create_dir_all(&d);
            c.shell.open_dir(&d);
        });
        on!(on_settings_changed, |c| c.settings_from_view());
        on!(on_copy_id, |c| {
            c.shell.copy_text(&c.engine.id().to_text());
            c.toast("Device ID copied");
        });
        on!(on_copy_address, |c| {
            if let Some(a) = c.engine.local_address() {
                c.shell.copy_text(&a);
                c.toast("Address copied");
            }
        });

        {
            let w = w.clone();
            win.window().on_close_requested(move || match w.upgrade() {
                Some(c) => c.close_requested(),
                None => slint::CloseRequestResponse::HideWindow,
            });
        }
        self.hook_drops(&win);
        Ok(Window { win, transfers, fresh: Cell::new(true) })
    }

    /// Files dragged from the file manager. winit reports them one at a time; they're gathered
    /// into one set per drop.
    fn hook_drops(&self, win: &MainWindow) {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
        let w = self.weak();
        win.window().on_winit_window_event(move |_, ev| {
            let Some(c) = w.upgrade() else { return EventResult::Propagate };
            // The first event means the native window now exists: style its title bar and
            // bring it forward, which couldn't happen while it was only requested.
            let first = c.win.borrow().as_ref().is_some_and(|w| w.fresh.replace(false));
            if first || matches!(ev, WindowEvent::ThemeChanged(_)) {
                c.with_win(|w| {
                    c.apply_theme(w);
                    if first {
                        c.shell.bring_to_front(w.window());
                    }
                });
                if first {
                    // A new window has a new taskbar button: show progress on it too.
                    c.report_activity();
                }
            }
            match ev {
                WindowEvent::HoveredFile(_) => {
                    c.st.borrow_mut().drop_fresh = true;
                    c.with_win(|w| w.global::<App>().set_drop_hover(true));
                }
                WindowEvent::HoveredFileCancelled => c.with_win(|w| w.global::<App>().set_drop_hover(false)),
                WindowEvent::DroppedFile(p) => {
                    {
                        let mut st = c.st.borrow_mut();
                        if st.drop_fresh {
                            st.staged.clear();
                            st.drop_fresh = false;
                        }
                        st.staged_link = None;
                        if !st.staged.contains(p) {
                            st.staged.push(p.clone());
                        }
                        st.page = 0;
                    }
                    c.with_win(|w| {
                        let app = w.global::<App>();
                        app.set_drop_hover(false);
                        app.set_page(0);
                    });
                    c.refresh_staged();
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    // ---- actions ------------------------------------------------------------------------------

    fn send_picked(&self, id: &str, what: Pick) {
        // A handle of its own, so nothing is borrowed while the picker is open.
        let Some(win) = self.win.borrow().as_ref().map(|w| w.win.clone_strong()) else { return };
        let (weak, id) = (self.weak(), id.to_owned());
        self.shell.pick_to_send(
            win.window(),
            what,
            Box::new(move |paths| {
                if let Some(c) = weak.upgrade()
                    && !paths.is_empty()
                {
                    c.send_to(&id, paths);
                }
            }),
        );
    }

    fn send_link_to(&self, id: &str, url: String) {
        let Some(id) = DeviceId::parse(id) else { return };
        self.engine.send_link(Target::Device(id), url);
        self.st.borrow_mut().page = 1;
        self.with_win(|w| w.global::<App>().set_page(1));
    }

    fn send_to(&self, id: &str, paths: Vec<PathBuf>) {
        let Some(id) = DeviceId::parse(id) else { return };
        self.engine.send(Target::Device(id), paths);
        self.st.borrow_mut().page = 1;
        self.with_win(|w| w.global::<App>().set_page(1));
    }

    fn answer(&self, id: TransferId, accept: bool, mine: bool) {
        if accept && mine {
            self.engine.accept_as_mine(id);
        } else {
            self.engine.respond(id, accept);
        }
        self.st.borrow_mut().requests.retain(|r| r.id != id);
        self.refresh_requests();
        if accept {
            self.st.borrow_mut().page = 1;
            self.with_win(|w| w.global::<App>().set_page(1));
        }
    }

    fn dismiss(&self, id: TransferId) {
        self.st.borrow_mut().transfers.retain(|t| t.id != id || !t.state.is_final());
        self.refresh_transfers();
    }

    fn settings_from_view(&self) {
        let Some((name, mode, visible, keep, tray, login, notify, previews, open)) = self.win.borrow().as_ref().map(|w| {
            let a = w.win.global::<App>();
            (
                a.get_set_name(),
                a.get_set_receive_mode(),
                a.get_set_visible(),
                a.get_set_keep_history(),
                a.get_set_close_to_tray(),
                a.get_set_launch_at_login(),
                a.get_set_notifications(),
                a.get_set_previews(),
                a.get_set_open_when_received(),
            )
        }) else {
            return;
        };
        let old = self.engine.settings();
        let mut s = old.clone();
        s.device_name = if name.trim().is_empty() { None } else { Some(name.to_string()) };
        s.receive_mode = match mode {
            1 => ReceiveMode::MineOnly,
            2 => ReceiveMode::Off,
            _ => ReceiveMode::Everyone,
        };
        s.visible = visible;
        s.keep_history = keep;
        s.close_to_tray = tray;
        s.notifications = notify;
        s.previews = previews;
        s.open_when_received = open;
        if login != old.launch_at_login {
            match self.shell.set_launch_at_login(login) {
                Ok(()) => s.launch_at_login = login,
                Err(e) => self.toast(&format!("Couldn't change that: {e}")),
            }
        }
        let previews_changed = s.previews != old.previews;
        self.engine.update_settings(s);
        self.refresh_settings();
        self.refresh_status();
        // Cards already on screen go (or come back) at once.
        if previews_changed {
            self.show_arrivals();
        }
    }

    fn toast(&self, text: &str) {
        let stamp = {
            let mut st = self.st.borrow_mut();
            st.toast = text.to_owned();
            st.toast_gen += 1;
            st.toast_gen
        };
        self.with_win(|w| w.global::<App>().set_toast(text.into()));
        let weak = self.weak();
        slint::Timer::single_shot(Duration::from_millis(2600), move || {
            if let Some(c) = weak.upgrade() {
                let current = c.st.borrow().toast_gen == stamp;
                if current {
                    c.st.borrow_mut().toast.clear();
                    c.with_win(|w| w.global::<App>().set_toast("".into()));
                }
            }
        });
    }

    fn notify(&self, title: &str, body: &str, kind: NoticeKind) {
        if self.engine.settings().notifications {
            self.shell.notify(title, body, kind);
        }
    }

    /// The user clicked a notification.
    pub fn notice_clicked(&self, kind: NoticeKind) {
        match kind {
            NoticeKind::Received(paths) => self.shell.open_received(&paths),
            NoticeKind::Request(_) => self.open(),
            NoticeKind::Info => self.open(),
        }
    }

    // ---- engine events ------------------------------------------------------------------------

    pub fn handle(&self, e: Event) {
        match e {
            Event::DevicesChanged | Event::TrustChanged => self.refresh_devices(),
            Event::Transfer(t) => self.on_transfer(t),
            Event::Incoming(r) => {
                let title = format!("{} wants to send you {}", r.peer.name, r.title);
                let body = fmt::summary(r.files, r.bytes);
                let id = r.id;
                self.st.borrow_mut().requests.push(r);
                self.refresh_requests();
                if self.window_visible() {
                    self.with_win(|w| self.shell.bring_to_front(w.window()));
                } else {
                    self.notify(&title, &format!("{body}. Click to accept or decline."), NoticeKind::Request(id));
                }
            }
            Event::IncomingWithdrawn(id) => {
                self.st.borrow_mut().requests.retain(|r| r.id != id);
                self.refresh_requests();
            }
            Event::HistoryChanged => self.refresh_history(),
            Event::Probed { result, .. } => {
                {
                    let mut st = self.st.borrow_mut();
                    st.address_busy = false;
                    match &result {
                        Ok(_) => st.address_error.clear(),
                        Err(e) => st.address_error = e.clone(),
                    }
                }
                if result.is_ok() {
                    self.with_win(|w| w.global::<App>().set_address_open(false));
                    self.toast("Device added");
                }
                self.refresh_address();
                self.refresh_devices();
            }
            Event::Listening { .. } => {
                self.st.borrow_mut().listen_error = None;
                self.refresh_status();
            }
            Event::ListenFailed(e) => {
                self.st.borrow_mut().listen_error = Some(e);
                self.refresh_status();
            }
            Event::CodeUsed { purpose, peer } => self.code_used(purpose, peer),
            Event::Paired(result) => self.paired(result),
            Event::Downloaded { count } => self.downloaded(count),
            Event::Landed { id, paths } => self.arrival_landed(id, paths),
            Event::Placed { id, moves } => self.arrival_placed(id, moves),
        }
    }

    fn on_transfer(&self, t: TransferInfo) {
        // A web page: no card, Live Activity or notice; one from your own device just opens.
        let link = t.link.is_some();
        if let Some(url) = t.link.as_deref()
            && t.direction == Direction::Received
            && t.state == TransferState::Done
        {
            self.shell.open_url(url);
        }
        if !link {
            self.arrival_transfer(&t);
            self.live(&t);
        }
        let finished_now = t.state.is_final();
        let received_ok = t.state == TransferState::Done && t.direction == Direction::Received && !link;
        let failed_received = t.direction == Direction::Received && matches!(t.state, TransferState::Failed(_)) && t.total > 0;
        let (title, peer, saved) = (t.title.clone(), t.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default(), t.saved_to.clone());
        let status = fmt::status(&t);
        let id = t.id;
        let mut superseded = false;
        {
            let mut st = self.st.borrow_mut();
            // A later attempt at the same thing got through (a retry, or a resumed transfer):
            // the earlier failure no longer needs anyone's attention.
            if t.state == TransferState::Done {
                let before = st.transfers.len();
                let peer = t.peer.as_ref().map(|p| p.id);
                st.transfers.retain(|x| {
                    x.id == id || !(matches!(x.state, TransferState::Failed(_)) && x.direction == t.direction && x.title == t.title && x.peer.as_ref().map(|p| p.id) == peer)
                });
                superseded = st.transfers.len() != before;
            }
            match st.transfers.iter_mut().find(|x| x.id == id) {
                Some(x) => *x = t,
                None => st.transfers.insert(0, t),
            }
            if finished_now {
                st.requests.retain(|r| r.id != id);
            }
        }
        if superseded {
            self.refresh_transfers();
        } else {
            self.update_transfer_row(id);
        }
        self.report_activity();
        if finished_now {
            self.refresh_requests();
            if received_ok {
                if self.engine.settings().open_when_received
                    && let Some(p) = saved.first()
                {
                    self.shell.reveal(p);
                }
                // A card in the corner of the screen already says so.
                let carded = !self.shell.touch() && self.shell.card_corner().is_some() && self.engine.settings().previews;
                if !self.window_visible() && !carded {
                    self.notify(&format!("Received {title}"), &format!("From {peer}. Click to open it."), NoticeKind::Received(saved));
                }
            } else if failed_received && !self.window_visible() {
                self.notify(&format!("{title} didn't arrive"), &status, NoticeKind::Info);
            }
            // A close that waited for transfers to finish.
            if self.quitting.get() && self.active() == 0 && !self.closes_to_tray() {
                self.shell.quit();
            }
        }
    }

    // ---- filling the views --------------------------------------------------------------------

    fn refresh_all(&self) {
        self.refresh_devices();
        self.refresh_transfers();
        self.refresh_requests();
        self.refresh_history();
        self.refresh_settings();
        self.refresh_staged();
        self.refresh_address();
        self.refresh_status();
        self.show_arrivals();
        let toast = self.st.borrow().toast.clone();
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_toast(toast.into());
            a.set_device_short_id(self.engine.id().short().into());
            a.set_device_id(self.engine.id().to_text().into());
        });
    }

    fn device_row(&self, d: &Device) -> DeviceRow {
        let addr = d.addrs.first().map(|a| match a {
            std::net::SocketAddr::V4(v4) => v4.ip().to_string(),
            std::net::SocketAddr::V6(v6) => v6.ip().to_string(),
        });
        let detail = match (d.online, d.trusted, addr) {
            (true, _, Some(a)) => a,
            (true, _, None) => String::new(),
            (false, true, Some(a)) => format!("Last seen at {a}"),
            (false, _, _) => "Not seen on the network right now".into(),
        };
        DeviceRow {
            id: d.id.to_text().into(),
            name: d.name.clone().into(),
            kind: kind_code(d.kind),
            online: d.online,
            trusted: d.trusted,
            reachable: d.online || (d.trusted && !d.addrs.is_empty()),
            detail: detail.into(),
            short_id: d.id.short().into(),
        }
    }

    fn refresh_devices(&self) {
        if self.win.borrow().is_none() {
            return;
        }
        let rows: Vec<DeviceRow> = self.engine.devices().iter().map(|d| self.device_row(d)).collect();
        let online = rows.iter().filter(|d| d.online).count() as i32;
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_online_count(online);
            a.set_devices(ModelRc::new(VecModel::from(rows)));
        });
    }

    fn transfer_row(t: &TransferInfo) -> TransferRow {
        let final_ = t.state.is_final();
        TransferRow {
            id: t.id as i32,
            incoming: t.direction == Direction::Received,
            title: t.title.clone().into(),
            peer: fmt::peer_line(t).into(),
            progress: fmt::progress(t),
            size: if t.link.is_some() { "Web page".to_owned() } else { fmt::summary(t.files, t.total) }.into(),
            moved: format!("{} of {}", zipp_core::engine::human_bytes(t.done), zipp_core::engine::human_bytes(t.total)).into(),
            rate: if t.state == TransferState::Transferring && t.rate > 1.0 { fmt::rate(t.rate) } else { String::new() }.into(),
            left: if t.state == TransferState::Transferring { t.eta_secs.map(fmt::eta).unwrap_or_default() } else { String::new() }.into(),
            reconnecting: t.state == TransferState::Reconnecting,
            status: fmt::status(t).into(),
            state: fmt::state_code(&t.state),
            can_cancel: !final_,
            can_retry: t.direction == Direction::Sent && matches!(t.state, TransferState::Failed(_) | TransferState::Cancelled { .. } | TransferState::Declined(_)),
            can_open: t.direction == Direction::Received && t.state == TransferState::Done && (!t.saved_to.is_empty() || t.link.is_some()),
        }
    }

    /// Updates one row in place, so a progress tick redraws only that card.
    fn update_transfer_row(&self, id: TransferId) {
        let w = self.win.borrow();
        let Some(w) = w.as_ref() else { return };
        let st = self.st.borrow();
        let Some(t) = st.transfers.iter().find(|t| t.id == id) else { return };
        let row = Self::transfer_row(t);
        let pos = (0..w.transfers.row_count()).find(|&i| w.transfers.row_data(i).is_some_and(|r| r.id == id as i32));
        match pos {
            Some(i) => {
                if w.transfers.row_data(i).as_ref() != Some(&row) {
                    w.transfers.set_row_data(i, row);
                }
            }
            None => w.transfers.insert(0, row),
        }
        let active = st.transfers.iter().filter(|t| !t.state.is_final()).count() as i32;
        let app = w.win.global::<App>();
        if app.get_active_count() != active {
            app.set_active_count(active);
        }
    }

    fn refresh_transfers(&self) {
        let w = self.win.borrow();
        let Some(w) = w.as_ref() else { return };
        let st = self.st.borrow();
        let rows: Vec<TransferRow> = st.transfers.iter().map(Self::transfer_row).collect();
        w.transfers.set_vec(rows);
        w.win.global::<App>().set_active_count(st.transfers.iter().filter(|t| !t.state.is_final()).count() as i32);
    }

    fn refresh_requests(&self) {
        let rows: Vec<RequestRow> = self
            .st
            .borrow()
            .requests
            .iter()
            .map(|r| {
                // Five names at most: the title ("Photos and 7 more") says how many there are in all.
                let total = r.title.rsplit_once(" and ").and_then(|(_, n)| n.strip_suffix(" more")?.parse::<usize>().ok()).map_or(r.names.len(), |n| n + 1);
                let more = if r.names.len() == 5 { total.saturating_sub(5) } else { 0 };
                let names: Vec<SharedString> = if r.names.len() > 1 { r.names.iter().map(|n| n.as_str().into()).collect() } else { Vec::new() };
                let digits: String = r.code.chars().filter(|c| !c.is_whitespace()).collect();
                let (code_a, code_b) = digits.split_at(digits.len() / 2);
                RequestRow {
                    id: r.id as i32,
                    peer: r.peer.name.clone().into(),
                    peer_short_id: r.peer.id.short().into(),
                    trusted: r.trusted,
                    title: r.title.clone().into(),
                    detail: if r.resume_from > 0 {
                        format!("{} · {} already here", fmt::summary(r.files, r.bytes), zipp_core::engine::human_bytes(r.resume_from))
                    } else {
                        fmt::summary(r.files, r.bytes)
                    }
                    .into(),
                    files: ModelRc::new(VecModel::from(names)),
                    more: more as i32,
                    code: r.code.clone().into(),
                    code_a: code_a.into(),
                    code_b: code_b.into(),
                }
            })
            .collect();
        self.with_win(|w| w.global::<App>().set_requests(ModelRc::new(VecModel::from(rows))));
    }

    fn refresh_history(&self) {
        if self.win.borrow().is_none() {
            return;
        }
        let rows: Vec<HistoryRow> = self
            .engine
            .history()
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let incoming = h.direction == Direction::Received;
                HistoryRow {
                    index: i as i32,
                    title: h.title.clone().into(),
                    peer: if incoming { format!("From {}", h.peer_name) } else { format!("To {}", h.peer_name) }.into(),
                    when: self.shell.format_time(h.when).into(),
                    detail: match (h.ok, &h.link) {
                        (true, Some(_)) => "Web page".to_owned(),
                        (true, None) => fmt::summary(h.files, h.bytes),
                        (false, _) => h.outcome.clone(),
                    }
                    .into(),
                    ok: h.ok,
                    incoming,
                    can_open: h.ok && (h.link.is_some() || (incoming && saved_dir(self.shell.as_ref(), h).is_some())),
                }
            })
            .collect();
        self.with_win(|w| w.global::<App>().set_history(ModelRc::new(VecModel::from(rows))));
    }

    fn refresh_settings(&self) {
        let s: Settings = self.engine.settings();
        let name = self.engine.name();
        let dir = self.engine.download_dir();
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_set_name(s.device_name.clone().unwrap_or_default().into());
            a.set_device_name(name.clone().into());
            a.set_set_download_dir(fmt::short_path(&dir, 56).into());
            a.set_set_receive_mode(match s.receive_mode {
                ReceiveMode::Everyone => 0,
                ReceiveMode::MineOnly => 1,
                ReceiveMode::Off => 2,
            });
            a.set_set_visible(s.visible);
            a.set_set_keep_history(s.keep_history);
            a.set_set_close_to_tray(s.close_to_tray);
            a.set_set_launch_at_login(s.launch_at_login);
            a.set_set_notifications(s.notifications);
            a.set_set_previews(s.previews);
            a.set_set_open_when_received(s.open_when_received);
        });
    }

    fn refresh_status(&self) {
        let s = self.engine.settings();
        let err = self.st.borrow().listen_error.clone();
        let mut line = match s.receive_mode {
            ReceiveMode::Everyone => "Everyone can send".to_owned(),
            ReceiveMode::MineOnly => "Only your devices can send".to_owned(),
            ReceiveMode::Off => "Not receiving".to_owned(),
        };
        if !s.visible && s.receive_mode != ReceiveMode::Off {
            line += " · hidden";
        }
        if let Some(e) = err {
            line = format!("Can't receive: {e}");
        }
        let name = self.engine.name();
        let address = self.engine.local_address().unwrap_or_default();
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_status_line(line.into());
            a.set_device_address(address.into());
            a.set_device_name(name.into());
        });
    }

    fn refresh_staged(&self) {
        let st = self.st.borrow();
        if let Some(url) = &st.staged_link {
            let title = zipp_core::proto::link_title(url);
            drop(st);
            self.with_win(|w| {
                let a = w.global::<App>();
                a.set_staged_count(1);
                a.set_staged_link(true);
                a.set_staged_title(title.into());
            });
            return;
        }
        let title = match st.staged.as_slice() {
            [] => String::new(),
            [one] => one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| one.display().to_string()),
            [first, rest @ ..] => format!("{} and {} more", first.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), rest.len()),
        };
        let n = st.staged.len() as i32;
        drop(st);
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_staged_count(n);
            a.set_staged_link(false);
            a.set_staged_title(title.into());
        });
    }

    fn refresh_address(&self) {
        let (busy, err) = {
            let st = self.st.borrow();
            (st.address_busy, st.address_error.clone())
        };
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_address_busy(busy);
            a.set_address_error(err.into());
        });
    }
}

/// The folder a history entry saved into, if it's still there.
fn saved_dir(shell: &dyn Shell, e: &zipp_core::store::HistoryEntry) -> Option<PathBuf> {
    e.saved_to.as_deref().map(|d| shell.locate(d)).filter(|d| d.is_dir())
}

/// What a history entry saved that's still there.
fn saved_items(shell: &dyn Shell, e: &zipp_core::store::HistoryEntry) -> Vec<PathBuf> {
    let Some(dir) = saved_dir(shell, e) else { return Vec::new() };
    e.items.iter().map(|n| dir.join(n)).filter(|p| p.exists()).collect()
}

/// Files that would run as a program rather than open as a document, which Zipp never opens
/// with one click: it shows them in their folder instead, for the person to decide.
pub fn runs_as_program(p: &Path) -> bool {
    const RUNS: &[&str] = &[
        "app",
        "appimage",
        "appref-ms",
        "application",
        "bat",
        "cmd",
        "com",
        "command",
        "cpl",
        "desktop",
        "exe",
        "gadget",
        "hta",
        "inf",
        "ins",
        "isp",
        "jar",
        "js",
        "jse",
        "lnk",
        "msc",
        "msi",
        "msp",
        "mst",
        "pif",
        "pkg",
        "ps1",
        "ps2",
        "psc1",
        "psc2",
        "psd1",
        "psm1",
        "reg",
        "run",
        "scf",
        "scr",
        "sct",
        "sh",
        "shb",
        "url",
        "vb",
        "vbe",
        "vbs",
        "website",
        "ws",
        "wsc",
        "wsf",
        "wsh",
        "xbap",
    ];
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| RUNS.iter().any(|r| r.eq_ignore_ascii_case(e)))
}

#[cfg(test)]
mod tests {
    use super::runs_as_program;
    use std::path::Path;

    #[test]
    fn programs_are_shown_rather_than_opened() {
        for p in ["setup.exe", "SETUP.EXE", "x.ps1", "run.sh", "a.command", "Thing.lnk", "go.desktop"] {
            assert!(runs_as_program(Path::new(p)), "{p}");
        }
        for p in ["photo.jpg", "notes.txt", "report.pdf", "README", "archive.zip", "song.mp3"] {
            assert!(!runs_as_program(Path::new(p)), "{p}");
        }
    }
}
