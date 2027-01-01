//! Zipp's window (Slint) and the controller behind it. Platform-neutral: the OS is reached
//! only through [`Shell`].
//!
//! The window is created only when it's opened and dropped when it's closed, so a copy sitting
//! in the tray holds no UI state beyond a few lists. All of this runs on the UI thread; engine
//! events arrive through [`Controller::handle`], which the platform calls on that thread.

mod arrive;
mod codes;
mod fmt;
pub use arrive::{PREVIEW_PX, Picture, Thumb, Thumbnailer, thumbnail};
pub use codes::qr_image;
#[cfg(unix)]
pub use fmt::local_time;
pub use zipp_core::names::Media;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use zipp_core::engine::{Device, Engine, Event, IncomingRequest, Refused, Retried, Target, TransferId, TransferInfo, TransferState};
use zipp_core::identity::DeviceId;
use zipp_core::proto::DeviceKind;
use zipp_core::store::{Direction, ReceiveMode, Settings};

slint::include_modules!();

pub type Rgb = (u8, u8, u8);

/// A contrast theme's colours (Windows' system colours).
pub struct ContrastColors {
    pub window: Rgb,
    pub text: Rgb,
    pub highlight: Rgb,
    pub highlight_text: Rgb,
    pub button: Rgb,
    pub button_text: Rgb,
    pub link: Rgb,
}

/// What's moving right now, summed over every transfer that hasn't finished.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Activity {
    pub sending: usize,
    pub receiving: usize,
    /// Sends waiting to reconnect after their connection dropped.
    pub reconnecting: usize,
    /// Transfers that have all gone across and are being saved, or waiting to hear that they
    /// were: their bars are full, but they aren't done.
    pub finishing: usize,
    /// Of those, sends all gone across and being asked about: did it arrive?
    pub checking: usize,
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
    /// Something arrived, or didn't: Transfers shows it.
    Transfers,
    /// About the link that's shared: Share a link shows it.
    Share,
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
    /// Files copied in the file manager. Busy if the clipboard couldn't be read (another app is
    /// holding it), which isn't the same as nothing copied; Overtaken if anything was copied
    /// since `expect` (a [`Self::clipboard_stamp`] taken at the click), checked with the
    /// clipboard in hand. One go: the caller tries again shortly, without holding up the window.
    fn clipboard_files(&self, expect: Option<u32>) -> Result<Vec<PathBuf>, CopyResult>;
    /// Puts text on the clipboard: Copied, Busy (another app is holding the clipboard), Failed
    /// (it took it but wouldn't keep it) or Overtaken, as with [`Self::clipboard_files`].
    fn copy_text(&self, text: &str, expect: Option<u32>) -> CopyResult;
    /// Opens a file manager window with `path` selected. Whether one opened.
    fn reveal(&self, path: &Path) -> bool;
    /// Opens a file in the app the system picks for it (or, failing that, shows it). Whether
    /// either worked. `path` was just found to be a file, off the interface's thread.
    fn open_file(&self, path: &Path) -> bool;
    /// Opens what one transfer saved (its top-level files and folders). A computer opens a lone
    /// file in its app, and shows anything else, or anything that would run as a program, in its
    /// folder. A phone overrides this to preview them all. Whether it worked. `lone_file`: the
    /// one path is a file, as a look off the interface's thread found, so it isn't looked at
    /// again here.
    fn open_received(&self, paths: &[PathBuf], lone_file: bool) -> bool {
        match paths {
            [one] if lone_file && !runs_as_program(one) => self.open_file(one),
            [first, ..] => self.reveal(first),
            [] => false,
        }
    }
    /// Opens a folder in the file manager. Whether it did.
    fn open_dir(&self, path: &Path) -> bool;
    /// Opens a web page in the default browser. Only ever given an http or https address that
    /// passed [`zipp_core::proto::clean_link`].
    fn open_url(&self, url: &str);
    /// The system and its version alone, such as "Windows 11 (build 26200)", for the form that
    /// reports a problem.
    fn system_name(&self) -> String;
    fn set_launch_at_login(&self, on: bool) -> Result<(), String>;
    /// A Unix time as the user's locale writes it: "14:32", "Yesterday 09:10", "3 Nov".
    fn format_time(&self, unix: i64) -> String;
    fn system_dark(&self) -> bool;
    /// A contrast theme is on (Windows' "Contrast themes"): whether its background is dark.
    fn high_contrast(&self) -> Option<bool> {
        None
    }
    /// The contrast theme's colours, while one is on, to draw with instead of the app's own.
    fn contrast_colors(&self) -> Option<ContrastColors> {
        None
    }
    fn animations(&self) -> bool;
    /// Title bar colours, after the window is shown.
    fn style_window(&self, window: &slint::Window, dark: bool, background: Rgb);
    /// Brings the window to the front (or flashes it, if Windows won't allow that).
    fn bring_to_front(&self, window: &slint::Window);
    /// Whether files dragged in from the file manager are taken by the shell's own drop
    /// target ([`Self::take_drops`]) rather than winit's, so a drop the window won't take (a
    /// dialog has it) shows the system's "no" sign rather than seeming to be taken. If not,
    /// winit's events are used.
    fn takes_drops(&self) -> bool {
        false
    }
    /// Puts the shell's drop target on the window, in place of winit's. It calls
    /// [`Controller::drop_hover`] and [`Controller::drop_files`]. Whether it did: winit's is gone
    /// once tried, so if not it's tried again shortly.
    fn take_drops(&self, _window: &slint::Window) -> bool {
        false
    }
    /// Whether there are files on the clipboard (copied in the file manager), to say so in a
    /// menu before it's read. Where that can't be told cheaply: true, and reading it says.
    fn clipboard_has_files(&self) -> bool {
        true
    }
    /// Something needs the person, without taking the keyboard from whatever they're doing:
    /// the window's taskbar button flashes if it isn't the one in use. Whether it is.
    fn ask_attention(&self, window: &slint::Window) -> bool {
        use slint::winit_030::{WinitWindowAccessor, winit::window::UserAttentionType};
        window
            .with_winit_window(|w| {
                let in_use = w.has_focus() && w.is_minimized() != Some(true);
                if !in_use {
                    w.request_user_attention(Some(UserAttentionType::Informational));
                }
                in_use
            })
            .unwrap_or(false)
    }
    fn notify(&self, title: &str, body: &str, kind: NoticeKind);
    /// Called after the window is closed and dropped: a chance to hand its memory back.
    fn release_memory(&self) {}
    /// Transfers started, moved or finished. `window` is the open window, if there is one.
    fn activity(&self, _window: Option<&slint::Window>, _a: &Activity) {}
    /// Quits the whole app.
    fn quit(&self);
    /// A maximised window's place when it isn't maximised: its top-left corner (in pixels on the
    /// screen) and its inside size (in scaled points).
    fn restored_bounds(&self, _window: &slint::Window) -> Option<(i32, i32, f32, f32)> {
        None
    }
    /// Whether a window whose top-left corner is at `x`, `y` (in pixels) would show its title bar
    /// on a screen, so it can open where it was last.
    fn on_screen(&self, _x: i32, _y: i32) -> bool {
        true
    }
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
    /// A screen reader is running (Narrator, NVDA): a card in a window of its own, which never
    /// takes the keyboard, isn't something it can reach, so a notification says it too.
    fn screen_reader(&self) -> bool {
        false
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
    /// (one photo, full size) too, for apps that take a picture rather than a file. `paths` were
    /// just found to be there (off the interface's thread), so aren't looked for again. `expect`: a
    /// [`Self::clipboard_stamp`] taken earlier; if anything has been copied since, this is
    /// dropped as [`CopyResult::Overtaken`].
    fn copy_files(&self, _paths: &[PathBuf], _picture: Option<&Picture>, _expect: Option<u32>) -> CopyResult {
        CopyResult::Busy
    }
    /// A number that changes whenever anything is put on the clipboard, by any app (0 if this
    /// system can't say), so a slow copy can tell it's been overtaken.
    fn clipboard_stamp(&self) -> u32 {
        0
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
    /// The history the list on screen was made from: its lines are numbered by place in this,
    /// which a transfer finishing meanwhile can't shift.
    history: Vec<zipp_core::store::HistoryEntry>,
    staged: Vec<PathBuf>,
    /// A web page waiting for a device to be picked, from a phone's share sheet. Staged files
    /// and a staged page replace each other.
    staged_link: Option<String>,
    /// Each device what's staged went to, with the transfer taking it there and how that went,
    /// and what was staged then: the card and the devices' lines say so while it's still the
    /// same files, which can go on to other devices before they're put away.
    staged_sends: Vec<StagedSend>,
    sent_for: Vec<PathBuf>,
    /// Which count of what's staged is current: an older one finishing late is dropped.
    staged_gen: u64,
    /// What's been counted already, so adding one more doesn't count the rest again.
    counted: HashMap<PathBuf, (bool, u64, u64)>,
    /// Files are being dropped: the list is redone once they're all in.
    drop_pending: bool,
    /// Likewise for checking which history entries' folders are still there.
    history_gen: u64,
    /// What the last look on the disk found for each history entry (by its number): whether
    /// what it saved went, and whether its folder is still there. Lines are drawn from this until
    /// the next look, so they don't flicker back to "there" in between.
    history_found: HashMap<u64, (Gone, bool)>,
    /// A look at History's files is under way; and another was asked for meanwhile.
    history_checking: bool,
    history_again: bool,
    /// The History line a request came in over, while it (or its menu) had the keyboard: its
    /// entry and its place then, to go back to once the request has gone.
    history_back: Option<(u64, i32)>,
    /// Letters typed on a History line to find one by its name, and when the last came.
    find_typed: String,
    find_at: Option<Instant>,
    address_busy: bool,
    /// The address being tried, so an answer about another one is left alone.
    address_text: String,
    address_error: String,
    listen_error: Option<String>,
    /// Other devices can't find this one (announcing on the network didn't start).
    discovery_error: Option<String>,
    toast: String,
    /// Whether the message on show is about a problem.
    toast_problem: bool,
    toast_gen: u64,
    page: i32,
    /// When sends that didn't get there ended, so a device's line says so only for a while.
    failed_at: HashMap<TransferId, Instant>,
    /// Transfers someone asked to cancel: one that got there all the same says so, rather than
    /// leaving them to think it stopped.
    cancel_asked: HashSet<TransferId>,
    /// Sends started from a line of History (Check, Send again): that line says what became of
    /// each, so it leaves Transfers once it's over.
    from_history: HashSet<TransferId>,
    /// Requests a notification has been sent for, so none is told twice.
    announced: HashSet<TransferId>,
    /// When each request still waiting came.
    asked_at: HashMap<TransferId, Instant>,
    /// What the message on show can do about the problem it's about: its button's words, and
    /// what pressing it does.
    toast_act: Option<(String, ToastAct)>,
    /// A message that could put something right, covered by a later problem: it comes back
    /// when that one goes, rather than being lost with its button.
    toast_held: Option<(String, String, ToastAct)>,
    /// Lists changed for now that couldn't be written to disk yet: Try again writes them all.
    unsaved: Vec<Kept>,
}

/// How long a send that didn't get there stays on its device's line (Transfers keeps it).
const FAILED_SHOWS: Duration = Duration::from_secs(10 * 60);

/// What's staged, sent to one device.
struct StagedSend {
    device: String,
    name: String,
    transfer: TransferId,
    outcome: Outcome,
    /// How it ended, for the device's line: "Sent", "Sent · 2 left out", "Didn't send · The
    /// other device stopped answering", "Declined".
    line: String,
    /// Links and unreadable files left out, so it didn't all get there.
    skipped: usize,
}

impl StagedSend {
    fn new(device: String, name: String, transfer: TransferId) -> StagedSend {
        StagedSend { device, name, transfer, outcome: Outcome::Going, line: String::new(), skipped: 0 }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    Going,
    Sent,
    Declined,
    Failed,
    Cancelled,
    /// Sent whole, never confirmed.
    Unsure,
    /// Tried again to check, and nothing more sent: not there, or changed since. Send again.
    Changed,
}

/// A list kept on disk, for saying that a change to it couldn't be written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kept {
    Devices,
    History,
}

impl Kept {
    fn name(self) -> &'static str {
        match self {
            Kept::Devices => "Your device list",
            Kept::History => "History",
        }
    }

    /// "Your device list", or "Your device list and History".
    fn names(kept: &[Kept]) -> String {
        kept.iter().map(|k| k.name()).collect::<Vec<_>>().join(" and ")
    }

    fn list(self) -> zipp_core::engine::SavedList {
        match self {
            Kept::Devices => zipp_core::engine::SavedList::Devices,
            Kept::History => zipp_core::engine::SavedList::History,
        }
    }

    fn of(list: zipp_core::engine::SavedList) -> Kept {
        if list == zipp_core::engine::SavedList::Devices { Kept::Devices } else { Kept::History }
    }
}

impl Outcome {
    /// For a device's line (`DeviceRow.result`): 0 nothing yet, 1 sent, 2 failed, 3 declined, 4
    /// cancelled, 5 may have arrived, 6 checked and nothing more sent (Send again sends it now).
    fn code(self) -> i32 {
        match self {
            Outcome::Going => 0,
            Outcome::Sent => 1,
            Outcome::Failed => 2,
            Outcome::Declined => 3,
            Outcome::Cancelled => 4,
            Outcome::Unsure => 5,
            Outcome::Changed => 6,
        }
    }
}

struct Window {
    win: MainWindow,
    transfers: Rc<VecModel<TransferRow>>,
    devices: Rc<VecModel<DeviceRow>>,
    /// Not yet styled: the native window appears only once the event loop runs.
    fresh: Cell<bool>,
    /// The shell takes its drops (see [`Shell::take_drops`]).
    drops: Cell<bool>,
}

pub struct Controller {
    engine: Engine,
    shell: Box<dyn Shell>,
    st: RefCell<State>,
    win: RefCell<Option<Window>>,
    me: RefCell<Weak<Controller>>,
    quitting: Cell<bool>,
    /// Asked to quit (from the tray) once the transfers in progress have finished.
    quit_after: Cell<bool>,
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
            quit_after: Cell::new(false),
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

    /// Whether the person is using the window: shown, not minimised, and the one with the
    /// keyboard. Shown behind another app, news has to reach them some other way.
    pub(crate) fn window_in_use(&self) -> bool {
        use slint::winit_030::WinitWindowAccessor;
        self.win.borrow().as_ref().is_some_and(|w| {
            let win = w.win.window();
            win.is_visible() && win.with_winit_window(|x| x.has_focus() && x.is_minimized() != Some(true)).unwrap_or(true)
        })
    }

    /// Transfers still running, for "quit anyway?" decisions.
    pub fn active(&self) -> usize {
        self.st.borrow().transfers.iter().filter(|t| !t.state.is_final()).count()
    }

    /// Quits once nothing is moving: straight away if nothing is.
    pub fn quit_when_done(&self) {
        if self.active() == 0 {
            self.shell.quit();
            return;
        }
        self.quit_after.set(true);
        self.shell.notify("Zipp will quit when it's done", "The transfers in progress finish first.", NoticeKind::Info);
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
            if t.finishing || t.stalled {
                a.finishing += 1;
            }
            if t.stalled && matches!(t.state, TransferState::Preparing | TransferState::Connecting | TransferState::Waiting) {
                a.checking += 1;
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
        // Opened again after it was closed with transfers running: that close no longer quits
        // Zipp when they finish. Quit from the tray's "when it's done" still does.
        self.quitting.set(false);
        if self.win.borrow().is_none() {
            match self.build() {
                Ok(w) => {
                    self.restore_place(&w.win);
                    *self.win.borrow_mut() = Some(w);
                }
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

    /// Opens a new window where the last one was, at its size, maximised if it was. A corner
    /// that's no longer on a screen (one unplugged since) leaves the system to place it.
    fn restore_place(&self, win: &MainWindow) {
        let Some(p) = self.engine.settings().window else { return };
        let w = win.window();
        if p.width >= 200.0 && p.height >= 200.0 {
            w.set_size(slint::LogicalSize::new(p.width, p.height));
        }
        if self.shell.on_screen(p.x, p.y) {
            w.set_position(slint::PhysicalPosition::new(p.x, p.y));
        }
        if p.maximized {
            w.set_maximized(true);
        }
    }

    /// Notes where the window is, for [`Self::restore_place`]. Minimised, it keeps what it had;
    /// maximised, it keeps the size it goes back to.
    fn remember_place(&self) {
        let place = self.win.borrow().as_ref().and_then(|w| {
            let w = w.win.window();
            if !w.is_visible() || w.is_minimized() {
                return None;
            }
            if w.is_maximized() {
                // Where it goes back to: from the system, else as it was last time, else the usual
                // size where it is now.
                let (x, y, width, height) = self.shell.restored_bounds(w).unwrap_or_else(|| match self.engine.settings().window {
                    Some(p) => (p.x, p.y, p.width, p.height),
                    None => (w.position().x + 48, w.position().y + 48, 820.0, 600.0),
                });
                return Some(zipp_core::store::WindowPlace { x, y, width: width.round(), height: height.round(), maximized: true });
            }
            let at = w.position();
            let size = w.size().to_logical(w.scale_factor());
            Some(zipp_core::store::WindowPlace { x: at.x, y: at.y, width: size.width.round(), height: size.height.round(), maximized: false })
        });
        let Some(place) = place else { return };
        let mut s = self.engine.settings();
        if s.window.as_ref() != Some(&place) {
            s.window = Some(place);
            // Not worth a message if it can't be saved: the window just opens where it would anyway.
            self.engine.change_settings_quietly(s);
        }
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

    /// The window is going: a device still being added by address, or made one of yours, from
    /// one of its dialogs isn't after all. Nobody would see how it went.
    fn cancel_dialogs(&self) {
        self.cancel_address();
        self.cancel_found();
    }

    /// The add-by-address dialog closed: a device it was still connecting to isn't added.
    pub(crate) fn cancel_address(&self) {
        let busy = {
            let mut st = self.st.borrow_mut();
            st.address_error.clear();
            std::mem::take(&mut st.address_busy)
        };
        if busy {
            self.engine.cancel_probe();
        }
        self.refresh_address();
    }

    /// Hides and drops the window and any cards, for quitting.
    pub fn close_window(&self) {
        self.remember_place();
        self.cancel_dialogs();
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
        self.recheck_share();
        self.recheck_code_network();
    }

    /// From the tray menu.
    pub fn set_receive_mode(&self, mode: ReceiveMode) {
        let mut s = self.engine.settings();
        s.receive_mode = mode;
        self.save_settings(s);
        self.refresh_settings();
        self.refresh_status();
    }

    pub fn open_page(&self, page: i32) {
        self.st.borrow_mut().page = page;
        self.open();
        self.with_win(|w| w.global::<App>().set_page(page));
    }

    /// Picks files or a folder to send, ready for a device to be picked next.
    fn choose(&self, pick: Pick, add: bool) {
        // A handle of its own, so nothing is borrowed while the picker is open.
        let Some(win) = self.win.borrow().as_ref().map(|w| w.win.clone_strong()) else { return };
        let weak = self.weak();
        self.shell.pick_to_send(
            win.window(),
            pick,
            Box::new(move |paths| {
                if let Some(c) = weak.upgrade() {
                    if add { c.add_staged(paths) } else { c.stage(paths) }
                }
            }),
        );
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
        self.remember_place();
        let to_tray = self.closes_to_tray();
        if to_tray || self.active() > 0 {
            // Drop the window (and everything it holds) once this callback has returned.
            let weak = self.weak();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(c) = weak.upgrade()
                    && !c.window_visible()
                {
                    c.requests_out_of_window();
                    // A link shared goes on working from the tray (its menu can stop it).
                    c.close_codes();
                    c.cancel_dialogs();
                    c.win.borrow_mut().take();
                    c.shell.release_memory();
                }
            });
            if !to_tray {
                self.shell.notify("Zipp is still running", "It closes when the transfers in progress finish.", NoticeKind::Info);
                self.quitting.set(true);
            }
            slint::CloseRequestResponse::HideWindow
        } else if self.shared_title().is_some() && self.window_visible() {
            // Quitting would stop a link shared, and any download from it: asked first.
            self.with_win(|w| w.global::<App>().set_quit_ask(true));
            slint::CloseRequestResponse::KeepWindowShown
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
        let dark = self.set_theme(&win.global::<Theme>());
        // The page colour (Theme.background), for the title bar.
        let bg = if dark { (0x0d, 0x0d, 0x0f) } else { (0xf0, 0xf0, 0xf2) };
        self.shell.style_window(win.window(), dark, bg);
        // The cards in the corner follow too.
        self.restyle_cards();
    }

    /// Light or dark, a contrast theme's own colours, and motion, for the window or a card.
    /// Whether it's dark.
    pub(crate) fn set_theme(&self, t: &Theme<'_>) -> bool {
        // A contrast theme decides light or dark itself, whatever the app setting says.
        let contrast = self.shell.high_contrast();
        let dark = contrast.unwrap_or_else(|| self.shell.system_dark());
        t.set_dark(dark);
        t.set_high_contrast(contrast.is_some());
        if let Some(c) = self.shell.contrast_colors() {
            let rgb = |(r, g, b): Rgb| slint::Color::from_rgb_u8(r, g, b);
            t.set_sys_window(rgb(c.window));
            t.set_sys_text(rgb(c.text));
            t.set_sys_highlight(rgb(c.highlight));
            t.set_sys_highlight_text(rgb(c.highlight_text));
            t.set_sys_button(rgb(c.button));
            t.set_sys_button_text(rgb(c.button_text));
            t.set_sys_link(rgb(c.link));
        }
        t.set_motion(self.shell.animations());
        t.set_touch(self.shell.touch());
        dark
    }

    fn build(&self) -> Result<Window, String> {
        ensure_backend();
        let win = MainWindow::new().map_err(|e| e.to_string())?;
        let transfers = Rc::new(VecModel::<TransferRow>::default());
        let app = win.global::<App>();
        app.set_has_tray(self.shell.has_tray());
        app.set_transfers(ModelRc::from(transfers.clone()));
        let devices = Rc::new(VecModel::<DeviceRow>::default());
        app.set_devices(ModelRc::from(devices.clone()));
        app.set_version(env!("CARGO_PKG_VERSION").into());
        app.set_report_note(zipp_core::report::hint(env!("CARGO_PKG_VERSION"), &self.shell.system_name()).into());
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
        // Shown again: what's there may have changed since (a drive plugged back in).
        on!(on_page_shown, |c, page: i32| {
            if page == 2 {
                c.check_history();
            }
        });
        // The arrow keys, Home and End in a list: the line they land on takes the keyboard.
        on!(on_step_device, |c, from: SharedString, by: i32| {
            let ids: Vec<SharedString> = c.win.borrow().as_ref().map(|w| (0..w.devices.row_count()).filter_map(|i| w.devices.row_data(i)).map(|d| d.id).collect()).unwrap_or_default();
            if let Some(id) = step_in(&ids, &from, by) {
                c.with_win(|w| w.global::<App>().set_focus_device(id));
            }
        });
        on!(on_step_transfer, |c, from: i32, by: i32| {
            let ids = c.finished_ids();
            if let Some(id) = step_in(&ids, &from, by) {
                c.with_win(|w| w.global::<App>().set_focus_transfer(id));
            }
        });
        on!(on_step_history, |c, from: i32, by: i32| {
            let lines: Vec<i32> = (0..c.st.borrow().history.len() as i32).collect();
            if let Some(i) = step_in(&lines, &from, by) {
                c.with_win(|w| w.global::<App>().set_focus_history(i));
            }
        });
        {
            let w = w.clone();
            app.on_find_history(move |from, typed| w.upgrade().is_some_and(|c| c.find_history(from, &typed)));
        }
        app.on_menu_letter(|items, from, typed| menu_letter(&items.iter().collect::<Vec<_>>(), from, &typed));
        {
            let w = w.clone();
            app.on_clipboard_has_files(move || w.upgrade().is_none_or(|c| c.shell.clipboard_has_files()));
        }
        on!(on_send_files, |c, id: SharedString| c.send_picked(&id, Pick::Files));
        on!(on_send_folder, |c, id: SharedString| c.send_picked(&id, Pick::Folder));
        on!(on_send_any, |c, id: SharedString| c.send_picked(&id, Pick::Any));
        on!(on_send_clipboard, |c, id: SharedString| {
            c.with_clipboard(Rc::new(|c: &Controller, expect| c.shell.clipboard_files(expect)), move |c, r| match r {
                Err(CopyResult::Overtaken) => c.problem("Not sent: something else was copied meanwhile. Try again to send that."),
                Err(_) => c.problem("Couldn't read the clipboard: another app is using it. Try again."),
                Ok(files) if files.is_empty() => c.toast("There are no copied files. Copy some in File Explorer first."),
                Ok(files) => {
                    c.send_to(&id, files);
                }
            });
        });
        on!(on_send_staged, |c, id: SharedString| {
            let link = c.st.borrow_mut().staged_link.take();
            if let Some(url) = link {
                c.refresh_staged();
                c.send_link_to(&id, url);
                return;
            }
            // The same files again to a device they didn't all get to: the same send, by its
            // number, so if they got there after all that's said rather than saved twice, and
            // what got across is picked up from (only part there, a send a Receive once code let
            // in included); or, where that's what its own Try again does, as a new one.
            let again = {
                let st = c.st.borrow();
                let same = st.sent_for == st.staged;
                st.staged_sends.iter().find(|s| same && s.device == id.as_str() && matches!(s.outcome, Outcome::Failed | Outcome::Cancelled | Outcome::Unsure | Outcome::Changed)).map(|s| s.transfer)
            };
            // Already under way from History, say: that's the one the line follows.
            if let Some(old) = again
                && let Retried::Started(new) | Retried::Following(new) = c.engine.try_again(old)
            {
                for s in c.st.borrow_mut().staged_sends.iter_mut().filter(|s| s.transfer == old) {
                    *s = StagedSend::new(std::mem::take(&mut s.device), std::mem::take(&mut s.name), new);
                }
                c.dismiss(old);
                c.refresh_sent();
                return;
            }
            // They stay, so they can go to another device too; the card and the line say how
            // it went.
            let (files, old) = {
                let mut st = c.st.borrow_mut();
                let mut old = Vec::new();
                if st.sent_for != st.staged {
                    st.sent_for = st.staged.clone();
                    old = std::mem::take(&mut st.staged_sends);
                }
                (st.staged.clone(), old)
            };
            c.let_go_staged(old);
            if files.is_empty() {
                return;
            }
            if let Some(transfer) = c.send_to(&id, files) {
                let name = c.engine.devices().into_iter().find(|d| d.id.to_text() == id.as_str()).map(|d| d.name).unwrap_or_default();
                let old: Vec<StagedSend> = {
                    let mut st = c.st.borrow_mut();
                    let (old, keep) = std::mem::take(&mut st.staged_sends).into_iter().partition(|s| s.device == id.as_str());
                    st.staged_sends = keep;
                    st.staged_sends.push(StagedSend::new(id.to_string(), name, transfer));
                    old
                };
                c.let_go_staged(old);
            }
            c.refresh_sent();
        });
        on!(on_choose_files, |c| c.choose(Pick::Files, false));
        // Ctrl+V: files copied in File Explorer join what's waiting.
        on!(on_paste, |c| c.with_clipboard(Rc::new(|c: &Controller, expect| c.shell.clipboard_files(expect)), |c, r| match r {
            Err(CopyResult::Overtaken) => c.problem("Not pasted: something else was copied meanwhile. Paste again to add that."),
            Err(_) => c.problem("Couldn't read the clipboard: another app is using it. Try again."),
            Ok(files) if files.is_empty() => c.toast("There are no copied files to add. Copy some in File Explorer first."),
            Ok(files) => {
                c.st.borrow_mut().page = 0;
                c.with_win(|w| w.global::<App>().set_page(0));
                c.add_staged(files);
            }
        }));
        on!(on_copy_transfer, |c, id: i32| {
            // All of them, gone or not: the copy says which it left out.
            let paths: Vec<PathBuf> = c.st.borrow().transfers.iter().find(|t| t.id as i32 == id).map(|t| t.saved_to.clone()).unwrap_or_default();
            c.copy_and_say(paths);
        });
        on!(on_choose_folder, |c| c.choose(Pick::Folder, false));
        on!(on_add_staged, |c| c.choose(Pick::Files, true));
        on!(on_add_staged_folder, |c| c.choose(Pick::Folder, true));
        on!(on_unstage, |c, i: i32| {
            {
                let mut st = c.st.borrow_mut();
                if let Ok(i) = usize::try_from(i)
                    && i < st.staged.len()
                {
                    st.staged.remove(i);
                }
            }
            c.refresh_staged();
        });
        on!(on_clear_staged, |c| {
            let old = {
                let mut st = c.st.borrow_mut();
                st.staged.clear();
                st.staged_link = None;
                st.sent_for.clear();
                std::mem::take(&mut st.staged_sends)
            };
            c.let_go_staged(old);
            c.refresh_staged();
        });
        on!(on_forget, |c, id: SharedString| {
            let by_key = c.removed_by_key();
            if let Some(id) = DeviceId::parse(&id) {
                let name = c.engine.devices().into_iter().find(|d| d.id == id).map(|d| d.name).filter(|n| !n.is_empty()).unwrap_or_else(|| "That device".to_owned());
                // From the keyboard, the focus stays with the device once it's listed again under
                // the others, or goes to the device now where it was if it's gone.
                let before = c.device_rows().iter().position(|d| d.id.as_str() == id.to_text());
                // Written in the background: if it can't be, that's said when it's known.
                c.engine.forget_soon(id);
                c.toast(&format!("{name} is no longer one of your devices"));
                if by_key {
                    let after = c.device_rows();
                    let text = id.to_text();
                    let next = if after.iter().any(|d| d.id.as_str() == text) {
                        Some(text)
                    } else {
                        before.and_then(|i| after.get(i.min(after.len().saturating_sub(1)))).map(|d| d.id.to_string())
                    };
                    c.with_win(|w| w.global::<App>().set_focus_device(next.unwrap_or_default().into()));
                }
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
                st.address_text = text.to_string();
                st.address_error.clear();
            }
            c.refresh_address();
            c.engine.probe(text.to_string());
        });
        on!(on_cancel_address, |c| c.cancel_address());
        on!(on_accept, |c, id: i32, mine: bool| c.answer(id as TransferId, true, mine));
        on!(on_decline, |c, id: i32| c.answer(id as TransferId, false, false));
        on!(on_cancel, |c, id: i32| c.cancel_transfer(id as TransferId));
        on!(on_retry, |c, id: i32| {
            let old = id as TransferId;
            match c.engine.try_again(old) {
                Retried::Started(new) => c.hand_over(old, new),
                // Already under way (from History, say): that's the line to watch, here, where it
                // was asked for, so it stays once it's over.
                Retried::Following(new) => {
                    c.st.borrow_mut().from_history.remove(&new);
                    c.hand_over(old, new);
                }
                // Nothing left to send again with (it was let go): the line goes, and says why.
                Retried::Gone => {
                    c.dismiss(old);
                    c.problem("That can't be sent again. Choose the files again to send them.");
                }
            }
        });
        on!(on_open_transfer, |c, id: i32| {
            let link = c.st.borrow().transfers.iter().find(|t| t.id == id as TransferId).and_then(|t| t.link.clone());
            if let Some(url) = link {
                c.shell.open_url(&url);
                return;
            }
            let paths = c.st.borrow().transfers.iter().find(|t| t.id == id as TransferId).map(|t| t.saved_to.clone()).unwrap_or_default();
            let n = paths.len();
            c.open_saved(paths, move |c, r| c.say_opened(false, n, r));
        });
        on!(on_reveal_transfer, |c, id: i32| {
            let paths = c.st.borrow().transfers.iter().find(|t| t.id == id as TransferId).map(|t| t.saved_to.clone()).unwrap_or_default();
            let n = paths.len();
            c.reveal_saved(paths, move |c, r| c.say_opened(true, n, r));
        });
        on!(on_dismiss_transfer, |c, id: i32| c.dismiss(id as TransferId));
        on!(on_clear_finished, |c| {
            let done: Vec<TransferId> = c.st.borrow().transfers.iter().filter(|t| t.state.is_final()).map(|t| t.id).collect();
            for id in done {
                c.let_go(id);
            }
            c.st.borrow_mut().transfers.retain(|t| !t.state.is_final());
            c.refresh_transfers();
            c.refresh_device_status();
        });
        on!(on_dismiss_toast, |c| c.clear_toast());
        on!(on_toast_act, |c| {
            let act = c.st.borrow_mut().toast_act.take();
            c.clear_toast();
            if let Some((_, act)) = act {
                act(&c);
            }
        });
        on!(on_history_interrupted, |c, i: i32| {
            let id = c.shown_history(i).map(|e| e.id);
            c.st.borrow_mut().history_back = id.map(|id| (id, i));
        });
        // Back to that line, found by its entry (where it is now), or the one in its place if
        // it's gone; only if History is still the page.
        on!(on_resume_focus, |c| {
            let Some((id, was)) = c.st.borrow_mut().history_back.take() else { return };
            let at = {
                let st = c.st.borrow();
                let n = st.history.len() as i32;
                if st.page != 2 || n == 0 {
                    return;
                }
                st.history.iter().position(|h| h.id == id).map_or(was.min(n - 1), |p| p as i32)
            };
            c.with_win(|w| w.global::<App>().set_focus_history(at));
        });
        on!(on_quit_anyway, |c| {
            c.stop_sharing();
            // Closing now goes as it would have with nothing shared.
            if matches!(c.close_requested(), slint::CloseRequestResponse::HideWindow) {
                c.with_win(|w| {
                    let _ = w.hide();
                });
            }
        });
        on!(on_forget_history, |c, i: i32| {
            let by_key = c.removed_by_key();
            let Some(e) = c.shown_history(i) else { return };
            let left = c.st.borrow().history.len().saturating_sub(1) as i32;
            // Written in the background: if it can't be, that's said when it's known.
            c.engine.forget_history_soon(&e);
            // The list is drawn again when the engine says it changed: the line that's then where
            // this one was (or the last) takes the focus.
            if by_key {
                c.with_win(|w| w.global::<App>().set_focus_history(if left == 0 { -1 } else { i.min(left - 1) }));
            }
        });
        on!(on_clear_history, |c| c.engine.clear_history_soon());
        on!(on_open_history, |c, i: i32| {
            let Some(e) = c.shown_history(i) else { return };
            if let Some(url) = e.link.as_deref() {
                c.shell.open_url(url);
                return;
            }
            match recorded(c.shell.as_ref(), &e) {
                (_, items) if !items.is_empty() => {
                    let n = items.len();
                    c.open_saved(items, move |c, r| c.say_opened(false, n, r));
                }
                // Kept from before Zipp noted what each transfer saved: its folder.
                (Some(dir), _) => c.open_folder(dir),
                (None, _) => c.problem(FOLDER_GONE),
            }
        });
        // Asked again whether a send that may have arrived did, or sent again: the line says how
        // it's going, here where it was asked for, and what becomes of it takes its place.
        on!(on_check_history, |c, i: i32| {
            let Some(e) = c.shown_history(i) else { return };
            match c.engine.check_sent(&e) {
                Ok(new) => c.took_over(&e, new),
                Err(why) => c.history_refused(&e, why, true),
            }
        });
        // Stops what's under way from a line (a check, or a send again): its line stays as it was.
        on!(on_stop_history, |c, i: i32| {
            let Some(e) = c.shown_history(i) else { return };
            let going = c.st.borrow().transfers.iter().find(|t| !t.state.is_final() && t.direction == Direction::Sent && t.line == Some(e.id)).map(|t| t.id);
            if let Some(id) = going {
                c.cancel_transfer(id);
            }
        });
        on!(on_resend_history, |c, i: i32| {
            let Some(e) = c.shown_history(i) else { return };
            match c.engine.send_again(&e) {
                Ok(new) => c.took_over(&e, new),
                Err(why) => c.history_refused(&e, why, false),
            }
        });
        on!(on_copy_history, |c, i: i32| {
            let Some(e) = c.shown_history(i) else { return };
            c.copy_and_say(recorded(c.shell.as_ref(), &e).1);
        });
        on!(on_reveal_history, |c, i: i32| {
            let Some(e) = c.shown_history(i) else { return };
            match recorded(c.shell.as_ref(), &e) {
                (_, items) if !items.is_empty() => {
                    let n = items.len();
                    c.reveal_saved(items, move |c, r| c.say_opened(true, n, r));
                }
                (Some(dir), _) => c.open_folder(dir),
                (None, _) => c.problem(FOLDER_GONE),
            }
        });
        on!(on_choose_download_dir, |c| {
            let picked = c.win.borrow().as_ref().and_then(|w| c.shell.pick_folder(w.win.window(), "Save received files to"));
            if let Some(dir) = picked {
                let mut s = c.engine.settings();
                s.download_dir = Some(dir);
                c.save_settings(s);
                c.refresh_settings();
            }
        });
        on!(on_open_download_dir, |c| {
            let d = c.engine.download_dir();
            let _ = std::thread::Builder::new().name("zipp-look".into()).spawn(move || {
                let made = std::fs::create_dir_all(&d).map_err(|e| zipp_core::plain_error(&e));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(c) = current() else { return };
                    match made {
                        Ok(()) if c.shell.open_dir(&d) => {}
                        Ok(()) => c.problem("Couldn't open the folder."),
                        Err(why) => c.problem(&format!("Couldn't open the folder: {why}.")),
                    }
                });
            });
        });
        on!(on_settings_changed, |c| c.settings_from_view());
        on!(on_copy_id, |c| {
            c.copy(&c.engine.id().to_text(), "Device ID copied");
        });
        on!(on_report_problem, |c| {
            c.shell.open_url(&zipp_core::report::form_url(env!("CARGO_PKG_VERSION"), &c.shell.system_name()));
        });

        on!(on_copy_address, |c| {
            if let Some(a) = c.engine.local_address() {
                c.copy(&a, "Address copied");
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
        Ok(Window { win, transfers, devices, fresh: Cell::new(true), drops: Cell::new(false) })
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
            // Coming back to the window too: a contrast theme can have been turned on or changed
            // meanwhile, which doesn't always say so.
            if first || matches!(ev, WindowEvent::ThemeChanged(_) | WindowEvent::Focused(true)) {
                c.with_win(|w| {
                    c.apply_theme(w);
                    if first {
                        c.shell.bring_to_front(w.window());
                    }
                });
                // Its drops, the shell's way, once it exists.
                if first {
                    c.take_drops();
                }
                if first {
                    // A new window has a new taskbar button: show progress on it too.
                    c.report_activity();
                }
            }
            // Where the shell doesn't take drops itself (see `Shell::take_drops`).
            let taken = c.drops_taken();
            match ev {
                WindowEvent::HoveredFile(_) => c.drop_hover(true),
                WindowEvent::HoveredFileCancelled => c.drop_hover(false),
                WindowEvent::DroppedFile(_) if !taken => c.drop_hover(false),
                // One event per file dropped: the list is redone once, after the last.
                WindowEvent::DroppedFile(p) => {
                    let first = {
                        let mut st = c.st.borrow_mut();
                        st.staged_link = None;
                        if !st.staged.contains(p) {
                            st.staged.push(p.clone());
                        }
                        st.page = 0;
                        !std::mem::replace(&mut st.drop_pending, true)
                    };
                    if first {
                        c.with_win(|w| {
                            let app = w.global::<App>();
                            app.set_drop_hover(false);
                            app.set_page(0);
                        });
                        let weak = c.weak();
                        slint::Timer::single_shot(Duration::from_millis(30), move || {
                            if let Some(c) = weak.upgrade() {
                                c.st.borrow_mut().drop_pending = false;
                                c.refresh_staged();
                            }
                        });
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    /// Whether files dropped on the window now would be taken: not while a dialog has it, as
    /// with Windows' own, so the page under it stays as it was.
    pub fn drops_taken(&self) -> bool {
        self.win.borrow().as_ref().is_some_and(|w| !w.win.get_modal())
    }

    /// Files are being dragged over the window (`on`), or not any more: the sign that dropping
    /// them sends them, if they'd be taken.
    pub fn drop_hover(&self, on: bool) {
        let on = on && self.drops_taken();
        self.with_win(|w| w.global::<App>().set_drop_hover(on));
    }

    /// Files dropped on the window, all at once: waiting to be sent, on the Send page.
    pub fn drop_files(&self, paths: Vec<PathBuf>) {
        if !self.drops_taken() || paths.is_empty() {
            self.drop_hover(false);
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            st.staged_link = None;
            for p in paths {
                if !st.staged.contains(&p) {
                    st.staged.push(p);
                }
            }
            st.page = 0;
        }
        self.with_win(|w| {
            let app = w.global::<App>();
            app.set_drop_hover(false);
            app.set_page(0);
        });
        self.refresh_staged();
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
    }

    fn send_to(&self, id: &str, paths: Vec<PathBuf>) -> Option<TransferId> {
        let id = DeviceId::parse(id)?;
        Some(self.engine.send(Target::Device(id), paths))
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

    /// Who can send narrowed: the engine turned down every request still waiting (all from other
    /// people's devices: yours never ask), so they go, and that's said.
    fn drop_requests(&self, mode: ReceiveMode) {
        let n = std::mem::take(&mut self.st.borrow_mut().requests).len();
        if n == 0 {
            return;
        }
        self.refresh_requests();
        let why = if mode == ReceiveMode::Off { "receiving is off" } else { "only your devices can send now" };
        let text = if n == 1 { format!("Declined the request that was waiting: {why}") } else { format!("Declined the {n} requests that were waiting: {why}") };
        self.toast(&text);
        // Changed from the tray, say, with the window closed: someone was waiting, so it's said.
        if !self.window_in_use() {
            self.shell.notify("Zipp", &text, NoticeKind::Info);
        }
    }

    /// Something started from a line of History (`new`): the send's finished line in Transfers,
    /// if it's still there, is this one now, so the two can't disagree, and can't both be tried
    /// again.
    fn took_over(&self, e: &zipp_core::store::HistoryEntry, new: TransferId) {
        let olds: Vec<TransferId> = self.st.borrow().transfers.iter().filter(|t| t.id != new && t.direction == Direction::Sent && t.state.is_final() && t.line == Some(e.id)).map(|t| t.id).collect();
        for old in olds {
            self.hand_over(old, new);
        }
        // What's staged for a device from that send, its line in Transfers cleared meanwhile: its
        // line follows this one too, so its button can't send it a second time.
        let moved: Vec<TransferId> = {
            let mut st = self.st.borrow_mut();
            st.from_history.insert(new);
            let mut moved = Vec::new();
            for s in st.staged_sends.iter_mut().filter(|s| s.transfer != new && self.engine.line_of(s.transfer) == Some(e.id)) {
                moved.push(s.transfer);
                *s = StagedSend::new(std::mem::take(&mut s.device), std::mem::take(&mut s.name), new);
            }
            moved
        };
        if !moved.is_empty() {
            for old in moved {
                self.let_go(old);
            }
            self.refresh_sent();
        }
        self.refresh_history();
    }

    /// Check (`check`) or Send again on a line of History did nothing: something from it is
    /// under way already (the line says so now), or it can't be done any more, which is said.
    fn history_refused(&self, e: &zipp_core::store::HistoryEntry, why: Refused, check: bool) {
        use zipp_core::engine::{CANT_CHECK, FORGOTTEN};
        self.refresh_history();
        let text = match why {
            Refused::UnderWay => return,
            Refused::TooOld => "It was sent too long ago to check whether it arrived.",
            // Its line changed under the click: it's known now, and the line says how it went.
            Refused::CantAsk if check && !e.unconfirmed => return,
            Refused::CantAsk if check && e.outcome == CANT_CHECK => "Its files have changed since it was sent, so whether it arrived can't be checked.",
            Refused::CantAsk if check && e.outcome == FORGOTTEN => "The other device can't tell whether it arrived.",
            Refused::CantAsk if check => "Whether that arrived can't be checked any more.",
            Refused::CantAsk => "That can't be sent again from here.",
            Refused::NotKept => "Zipp didn't keep which files they were. Choose the files again to send them.",
        };
        self.problem(text);
    }

    /// A finished send is followed by another for the same send (Try again, or a check from
    /// History): what's staged goes with it, and its line goes.
    fn hand_over(&self, old: TransferId, new: TransferId) {
        for s in self.st.borrow_mut().staged_sends.iter_mut().filter(|s| s.transfer == old) {
            *s = StagedSend::new(std::mem::take(&mut s.device), std::mem::take(&mut s.name), new);
        }
        self.dismiss(old);
        self.refresh_sent();
    }

    fn dismiss(&self, id: TransferId) {
        let by_key = self.removed_by_key();
        // Removed from the keyboard, the focus goes on to the next finished line, or the one
        // before it at the end.
        let next = {
            let mut st = self.st.borrow_mut();
            let done: Vec<TransferId> = st.transfers.iter().filter(|t| t.state.is_final()).map(|t| t.id).collect();
            st.transfers.retain(|t| t.id != id || !t.state.is_final());
            done.iter().position(|&t| t == id).and_then(|i| done.get(i + 1).or_else(|| done.get(i.checked_sub(1)?))).copied()
        };
        self.let_go(id);
        self.refresh_transfers();
        self.refresh_device_status();
        if by_key {
            self.with_win(|w| w.global::<App>().set_focus_transfer(next.map_or(-1, |n| n as i32)));
        }
    }

    /// A finished transfer is off the list: the engine lets go of what it needs to send it again,
    /// unless a device's line still offers Try again for what's staged, which keeps its number
    /// (so if it got there after all, it isn't saved twice).
    fn let_go(&self, id: TransferId) {
        if !self.st.borrow().staged_sends.iter().any(|s| s.transfer == id) {
            self.engine.forget_transfer(id);
        }
    }

    /// What's staged went, or was sent afresh: sends kept only for a device's Try again, and no
    /// longer listed, are let go.
    fn let_go_staged(&self, sends: Vec<StagedSend>) {
        let listed: Vec<TransferId> = self.st.borrow().transfers.iter().map(|t| t.id).collect();
        for s in sends {
            if !listed.contains(&s.transfer) {
                self.engine.forget_transfer(s.transfer);
            }
        }
    }

    /// Whether the line being removed was removed from the keyboard (and so where the focus goes
    /// next matters). Asking clears it.
    fn removed_by_key(&self) -> bool {
        self.win.borrow().as_ref().is_some_and(|w| {
            let a = w.win.global::<App>();
            let by_key = a.get_removed_by_key();
            a.set_removed_by_key(false);
            by_key
        })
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
                Err(e) => self.problem(&format!("Couldn't change that: {e}")),
            }
        }
        let previews_changed = s.previews != old.previews;
        self.save_settings(s);
        self.refresh_settings();
        self.refresh_status();
        // Cards already on screen go (or come back) at once.
        if previews_changed {
            self.show_arrivals();
        }
    }

    /// Copies text, and says so: `done` if it worked, otherwise that it didn't.
    fn copy(&self, text: &str, done: &str) {
        let (text, done) = (text.to_owned(), done.to_owned());
        let attempt = move |c: &Controller, expect| match c.shell.copy_text(&text, expect) {
            CopyResult::Copied => Ok(()),
            r => Err(r),
        };
        self.with_clipboard(Rc::new(attempt), move |c, r| match r {
            Ok(()) => c.toast(&done),
            Err(CopyResult::Busy) => c.problem("Couldn't copy: another app is using the clipboard. Try again."),
            Err(CopyResult::Overtaken) => c.problem("Not copied: something else was copied meanwhile."),
            Err(_) => c.problem("Couldn't copy. Try again."),
        });
    }

    /// Has a go at the clipboard (`attempt`), and if another app has it (Busy), a few more,
    /// further apart each time (about half a second in all): on a timer, so the window isn't
    /// held up while a clipboard manager reads what was just copied. Each go is given what was
    /// on the clipboard at the click, to check with the clipboard in hand: anything copied
    /// meanwhile, by any app, stops it (Overtaken), as copying over it would lose it and pasting
    /// it would add what wasn't asked for. `then` gets what came of it.
    fn with_clipboard<T: 'static>(&self, attempt: ClipboardTry<T>, then: impl FnOnce(&Controller, Result<T, CopyResult>) + 'static) {
        // 0: this system can't say.
        let stamp = Some(self.shell.clipboard_stamp()).filter(|s| *s != 0);
        self.clipboard_try(attempt, Box::new(then), stamp, arrive::CLIPBOARD_TRIES);
    }

    fn clipboard_try<T: 'static>(&self, attempt: ClipboardTry<T>, then: ClipboardThen<T>, stamp: Option<u32>, tries: u32) {
        match attempt(self, stamp) {
            Err(CopyResult::Busy) if tries > 1 => {
                let weak = self.weak();
                slint::Timer::single_shot(arrive::clipboard_pause(tries), move || {
                    if let Some(c) = weak.upgrade() {
                        c.clipboard_try(attempt, then, stamp, tries - 1);
                    }
                });
            }
            r => then(self, r),
        }
    }

    /// Whether a dialog (or a request) is open: messages wait under it, out of sight.
    fn covered(&self) -> bool {
        self.with_app(|a| a.get_requests().row_count() > 0 || a.get_address_open() || a.get_code_open() || a.get_found_open()).unwrap_or(false)
    }

    fn toast(&self, text: &str) {
        // A problem still on show isn't covered up by news (the problem usually says it already).
        if self.st.borrow().toast_problem && !self.st.borrow().toast.is_empty() {
            return;
        }
        self.show_toast(text, false);
    }

    /// Something went wrong: said for longer, and marked as a problem.
    fn problem(&self, text: &str) {
        self.show_toast(text, true);
    }

    /// A problem that matters even when nobody is looking at the window (closed to the tray,
    /// starting there, or behind another app): a notification says it too.
    pub fn warn(&self, text: &str) {
        self.problem(text);
        if !self.window_in_use() {
            self.shell.notify("Zipp", text, NoticeKind::Info);
        }
    }

    /// Opens what a transfer saved (what of it is still there), once a look off this thread
    /// says what that is, and tells `done` what came of it.
    pub(crate) fn open_saved(&self, paths: Vec<PathBuf>, done: impl FnOnce(&Controller, Opened) + Send + 'static) {
        if paths.is_empty() {
            return;
        }
        look_then(paths, move |c, f| {
            let r = if f.there.is_empty() {
                Opened::Gone(f.gone)
            } else if c.shell.open_received(&f.there, f.lone_file) {
                Opened::Yes
            } else {
                Opened::Failed
            };
            done(c, r);
        });
    }

    /// Shows what a transfer saved in its folder; with none of it there, the folder it was saved
    /// to, if that is. Looks off this thread first, as [`Controller::open_saved`] does.
    pub(crate) fn reveal_saved(&self, paths: Vec<PathBuf>, done: impl FnOnce(&Controller, Opened) + Send + 'static) {
        if paths.is_empty() {
            return;
        }
        look_then(paths, move |c, f| {
            let r = match (f.there.first(), &f.dir) {
                (Some(p), _) if c.shell.reveal(p) => Opened::Yes,
                (None, Some(dir)) if c.shell.open_dir(dir) => Opened::Folder,
                (None, None) => Opened::Gone(f.gone),
                _ => Opened::Failed,
            };
            done(c, r);
        });
    }

    /// Opens the folder a transfer saved to (one from before Zipp noted what each saved).
    fn open_folder(&self, dir: PathBuf) {
        look_then(vec![dir.clone()], move |c, f| {
            let r = if f.there.is_empty() {
                Opened::Gone(f.gone)
            } else if c.shell.open_dir(&dir) {
                Opened::Yes
            } else {
                Opened::Failed
            };
            c.say_opened(true, 1, r);
        });
    }

    /// Says in the window what came of opening `n` things a transfer saved, or of showing them
    /// in their folder (`reveal`), unless it simply worked.
    pub(crate) fn say_opened(&self, reveal: bool, n: usize, r: Opened) {
        let one = n == 1;
        match r {
            Opened::Yes => {}
            Opened::Folder => self.toast(if one { "It was moved or deleted. This is the folder it was saved to." } else { "They were moved or deleted. This is the folder they were saved to." }),
            Opened::Gone(Gone::Unreachable) => self.problem(if one {
                "Couldn't open it: where it was saved can't be reached right now."
            } else {
                "Couldn't open them: where they were saved can't be reached right now."
            }),
            Opened::Gone(_) if reveal => self.problem(FOLDER_GONE),
            Opened::Gone(_) => self.problem(if one { "Couldn't open it: it was moved or deleted." } else { "Couldn't open them: they were moved or deleted." }),
            Opened::Failed => self.problem(if one { "Couldn't open it." } else { "Couldn't open them." }),
        }
    }

    /// Copies received files from Transfers or History (a lone photo as a picture too, as the
    /// card does), and says how it went.
    fn copy_and_say(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return self.problem("Those files aren't there any more.");
        }
        let n = paths.len();
        // In the same words as the card.
        self.copy_received(paths, move |c, r| match r {
            CopyResult::Copied => c.toast(copied_text(n)),
            CopyResult::Superseded => {}
            _ => c.problem(&r.note(n)),
        });
    }

    /// Applies settings at once; they're written in the background, and a failure to write them
    /// comes back as [`Event::NotSaved`], said even from the tray menu with no window to show it.
    fn save_settings(&self, s: Settings) {
        let mode = s.receive_mode;
        let was = self.engine.settings().receive_mode;
        self.engine.change_settings(s);
        if mode != was {
            self.recheck_code();
            // Narrowed: the engine turned down requests still waiting, so they go from here too.
            if mode != ReceiveMode::Everyone {
                self.drop_requests(mode);
            }
        }
    }

    /// Has the shell take the window's drops (see [`Shell::take_drops`]). If that didn't work,
    /// tried again every few seconds until it does, or the window goes: winit's are gone by
    /// then, and a drag doesn't bring the window forward to try again.
    fn take_drops(&self) {
        if !self.shell.takes_drops() {
            return;
        }
        let taken = {
            let w = self.win.borrow();
            let Some(w) = w.as_ref() else { return };
            if !w.drops.get() {
                w.drops.set(self.shell.take_drops(w.win.window()));
            }
            w.drops.get()
        };
        if !taken {
            let weak = self.weak();
            slint::Timer::single_shot(Duration::from_secs(2), move || {
                if let Some(c) = weak.upgrade() {
                    c.take_drops();
                }
            });
        }
    }

    /// Takes a message away if it's still the one on show, now it's out of date ("Getting
    /// the link ready…" once it's ready, say), so it doesn't come back from behind a dialog.
    pub(crate) fn drop_toast(&self, text: &str) {
        if self.st.borrow().toast == text {
            self.clear_toast();
        }
    }

    fn clear_toast(&self) {
        let held = {
            let mut st = self.st.borrow_mut();
            st.toast.clear();
            st.toast_act = None;
            st.toast_gen += 1;
            st.toast_held.take()
        };
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_toast("".into());
            a.set_toast_action("".into());
        });
        // What it covered can still be put right: it's back.
        if let Some((text, action, act)) = held {
            self.show_with(&text, &action, act);
        }
    }

    /// A problem that a button on the message can put right (`act`), labelled `action`.
    fn problem_with(&self, text: &str, action: &str, act: impl Fn(&Controller) + 'static) {
        self.show_with(text, action, Rc::new(act));
    }

    fn show_with(&self, text: &str, action: &str, act: ToastAct) {
        self.show_toast(text, true);
        {
            let mut st = self.st.borrow_mut();
            st.toast_act = Some((action.to_owned(), act));
            // It says it all again, so any older one like it isn't brought back after it.
            st.toast_held = None;
        }
        self.with_win(|w| w.global::<App>().set_toast_action(action.into()));
    }

    /// A change made for now that couldn't be written to disk (another app had the file): it
    /// says so (it's undone when Zipp restarts), with Try again to write it.
    /// Every list still waiting to be written is tried, not just this one.
    fn not_saved(&self, text: String, kept: Kept) {
        {
            let mut st = self.st.borrow_mut();
            if !st.unsaved.contains(&kept) {
                st.unsaved.push(kept);
            }
        }
        self.problem_with(&text, "Try again", |c| {
            let pending = std::mem::take(&mut c.st.borrow_mut().unsaved);
            // Written in the background, so a slow disk doesn't hold up the window.
            c.engine.save_lists_soon(pending.iter().map(|k| k.list()).collect(), move |done| {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(c) = current() {
                        c.saved_again(pending, done);
                    }
                });
            });
        });
    }

    /// What came of Try again on a list that couldn't be written: said.
    fn saved_again(&self, pending: Vec<Kept>, done: Vec<(zipp_core::engine::SavedList, Result<(), String>)>) {
        let c = self;
        {
            let mut failed = Vec::new();
            let mut why = String::new();
            for (list, saved) in done {
                if let Err(e) = saved {
                    failed.push(Kept::of(list));
                    why = e;
                }
            }
            match failed.as_slice() {
                // A message come back after another Try again had saved it.
                [] if pending.is_empty() => c.toast("Everything is saved"),
                [] if pending.len() > 1 => c.toast(&format!("{} are saved", Kept::names(&pending))),
                [] => c.toast(&format!("{} is saved", Kept::names(&pending))),
                [one] => c.not_saved(format!("{} still couldn't be saved ({why}), so the change lasts only until Zipp restarts.", one.name()), *one),
                [first, ..] => {
                    c.st.borrow_mut().unsaved = failed.clone();
                    c.not_saved(format!("{} still couldn't be saved ({why}), so the changes last only until Zipp restarts.", Kept::names(&failed)), *first);
                }
            }
        }
    }

    fn show_toast(&self, text: &str, problem: bool) {
        let stamp = {
            let mut st = self.st.borrow_mut();
            // One with a button, covered: kept to come back.
            if let Some((action, act)) = st.toast_act.take()
                && !st.toast.is_empty()
            {
                st.toast_held = Some((std::mem::take(&mut st.toast), action, act));
            }
            st.toast = text.to_owned();
            st.toast_problem = problem;
            st.toast_act = None;
            st.toast_gen += 1;
            st.toast_gen
        };
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_toast_problem(problem);
            a.set_toast(text.into());
            a.set_toast_action("".into());
        });
        // Long enough to read: longer for a longer message, and longer still for a problem, which
        // can also be closed.
        let ms = if problem { 12000 } else { (1600 + 45 * text.chars().count() as u64).clamp(2600, 6000) };
        self.expire_toast(stamp, problem, ms);
    }

    /// Takes message `stamp` away after `ms`, if it's still the one on show. A problem doesn't
    /// run out while a dialog keeps it out of sight: it waits to be seen.
    fn expire_toast(&self, stamp: u64, problem: bool, ms: u64) {
        let weak = self.weak();
        slint::Timer::single_shot(Duration::from_millis(ms), move || {
            let Some(c) = weak.upgrade() else { return };
            // One that can be put right stays until it is, or it's closed.
            let current = c.st.borrow().toast_gen == stamp && c.st.borrow().toast_act.is_none();
            if current && problem && c.covered() {
                c.expire_toast(stamp, problem, ms);
            } else if current {
                c.clear_toast();
            }
        });
    }

    /// Says who's asking to send what in a notification: always, even with notifications off,
    /// because someone is waiting for an answer.
    /// Once each: a card put away, no room on the screen, the window closed and a screen reader
    /// all come here.
    pub(crate) fn announce_request(&self, id: TransferId) {
        let Some((title, body)) = self.st.borrow().requests.iter().find(|r| r.id == id).map(|r| (format!("{} wants to send you {}", r.peer.name, r.title), fmt::summary(r.files, r.bytes))) else { return };
        if !self.st.borrow_mut().announced.insert(id) {
            return;
        }
        self.shell.notify(&title, &format!("{body}. Click to accept or decline."), NoticeKind::Request(id));
    }

    /// The window closed with requests still waiting in it: each goes where it can be seen, a
    /// card in the corner of the screen or a notification, rather than waiting out of sight
    /// until the sender gives up.
    fn requests_out_of_window(&self) {
        let waiting: Vec<TransferInfo> = {
            let st = self.st.borrow();
            st.requests.iter().filter_map(|r| st.transfers.iter().find(|t| t.id == r.id && t.state == TransferState::Waiting).cloned()).collect()
        };
        for t in waiting {
            if !self.arrival_asking(&t) || self.shell.screen_reader() {
                self.announce_request(t.id);
            }
        }
    }

    /// Stops a transfer, remembering it was asked, so one that had all got there already says so.
    pub(crate) fn cancel_transfer(&self, id: TransferId) {
        let going = self.st.borrow().transfers.iter().any(|t| t.id == id && !t.state.is_final());
        if going {
            self.st.borrow_mut().cancel_asked.insert(id);
        }
        self.engine.cancel(id);
    }

    fn notify(&self, title: &str, body: &str, kind: NoticeKind) {
        if self.engine.settings().notifications {
            self.shell.notify(title, body, kind);
        }
    }

    /// The user clicked a notification.
    /// The request waiting longest for an answer, and who it's from: for the tray's menu.
    pub fn waiting_request(&self) -> Option<(TransferId, String)> {
        self.st.borrow().requests.first().map(|r| (r.id, r.peer.name.clone()))
    }

    pub fn notice_clicked(&self, kind: NoticeKind) {
        match kind {
            // Windows can't say which of its notifications was clicked, so a click shows what
            // arrived rather than opening a file that may belong to another one.
            NoticeKind::Transfers => self.open_page(1),
            NoticeKind::Request(id) => {
                // That request first, if it's still asking, rather than whichever came before it.
                let moved = {
                    let mut st = self.st.borrow_mut();
                    match st.requests.iter().position(|r| r.id == id) {
                        Some(i) if i > 0 => {
                            let r = st.requests.remove(i);
                            st.requests.insert(0, r);
                            true
                        }
                        _ => false,
                    }
                };
                if moved {
                    self.refresh_requests();
                }
                self.open();
            }
            NoticeKind::Share => self.show_shared(),
            NoticeKind::Info => self.open(),
        }
    }

    // ---- engine events ------------------------------------------------------------------------

    pub fn handle(&self, e: Event) {
        match e {
            Event::DevicesChanged | Event::TrustChanged => self.refresh_devices(),
            Event::Transfer(t) => self.on_transfer(t),
            Event::Incoming(r) => {
                // On its way here before Receive from was narrowed: the engine has turned it
                // down already (only other people's devices ask), so it isn't offered.
                if self.engine.settings().receive_mode != ReceiveMode::Everyone {
                    return;
                }
                let id = r.id;
                {
                    let mut st = self.st.borrow_mut();
                    st.requests.push(r);
                    st.asked_at.insert(id, Instant::now());
                }
                self.refresh_requests();
                // In the window the person is using, the request shows in it. Otherwise the
                // window's taskbar button flashes (it doesn't jump in front of what they're
                // typing in) and a notification says who's asking: always, even with
                // notifications off, because someone is waiting for an answer.
                let seen = self.window_visible() && self.win.borrow().as_ref().is_some_and(|w| self.shell.ask_attention(w.win.window()));
                // Where cards show in the corner of the screen, it's a card, which shows even
                // with Do not disturb on; otherwise a notification. A card never takes the
                // keyboard, so with a screen reader running, a notification as well.
                let t = if seen { None } else { self.st.borrow().transfers.iter().find(|t| t.id == id).cloned() };
                if !seen && (!t.is_some_and(|t| self.arrival_asking(&t)) || self.shell.screen_reader()) {
                    self.announce_request(id);
                }
            }
            Event::IncomingWithdrawn(id) => {
                let gone = {
                    let mut st = self.st.borrow_mut();
                    let peer = st.requests.iter().find(|r| r.id == id).map(|r| r.peer.name.clone());
                    st.requests.retain(|r| r.id != id);
                    peer
                };
                self.refresh_requests();
                // Rather than vanish: the sender gave up, or it went unanswered too long.
                if let Some(peer) = gone {
                    self.toast(&format!("{peer} stopped waiting for an answer"));
                }
            }
            Event::HistoryChanged => self.refresh_history(),
            Event::Probed { address, result } => {
                {
                    let mut st = self.st.borrow_mut();
                    // Already on its way when the dialog was cancelled: the device list shows it
                    // anyway, and the dialog isn't about it any more.
                    if !st.address_busy || st.address_text != address {
                        return;
                    }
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
            // A list that writing again could put right: with Try again.
            Event::NotSaved(text, Some(list)) => {
                self.not_saved(text.clone(), if list == zipp_core::engine::SavedList::Devices { Kept::Devices } else { Kept::History });
                if !self.window_in_use() {
                    self.shell.notify("Zipp", &text, NoticeKind::Info);
                }
            }
            Event::NotSaved(text, None) => self.warn(&text),
            Event::DiscoveryFailed(e) => {
                self.st.borrow_mut().discovery_error = Some(e);
                self.refresh_status();
            }
            Event::CodeUsed { purpose, peer, code } => self.code_used(purpose, peer, code),
            Event::Paired { attempt, result } => self.paired(attempt, result),
            Event::Downloaded { token, count } => self.downloaded(&token, count),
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
        // Didn't get there, or not known to have: not one stopped from here, or a check that
        // found nothing to ask about.
        let failed_sent = t.direction == Direction::Sent && !link && matches!(t.state, TransferState::Failed(_) | TransferState::Declined(_) | TransferState::Cancelled { by_peer: true }) && !fmt::moved(&t);
        let changed_sent = fmt::changed(&t);
        let unsure_sent = fmt::unsure(&t) && !changed_sent;
        let (title, peer, saved) = (t.title.clone(), t.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default(), t.saved_to.clone());
        let status = fmt::status(&t);
        let id = t.id;
        let mut superseded = false;
        // Started from History, and over while History is in front of you, which says what
        // became of it: off Transfers, rather than a second line about it there. Otherwise it
        // stays there, where it was followed.
        let watching_history = finished_now && self.st.borrow().page == 2 && self.window_in_use();
        let mut from_history = false;
        let mut sent_changed = false;
        let mut too_late = false;
        // A send that will take the place of a line in History, starting or over: that line says
        // so, and its button waits meanwhile.
        let line_changed;
        {
            let mut st = self.st.borrow_mut();
            if finished_now {
                too_late = st.cancel_asked.remove(&id) && t.state == TransferState::Done;
                st.announced.remove(&id);
                st.asked_at.remove(&id);
            }
            // The very same files sent again got here (the sender tried again, or carried on
            // where it stopped), told by their fingerprint: the earlier failure no longer needs
            // anyone's attention. Sending, a retry replaces its failure itself.
            if t.state == TransferState::Done && t.direction == Direction::Received && !t.fingerprint.is_empty() {
                let before = st.transfers.len();
                st.transfers.retain(|x| x.id == id || !(matches!(x.state, TransferState::Failed(_)) && x.direction == Direction::Received && x.fingerprint == t.fingerprint));
                superseded = st.transfers.len() != before;
            }
            if finished_now && t.direction == Direction::Sent && matches!(t.state, TransferState::Failed(_) | TransferState::Declined(_)) {
                st.failed_at.insert(id, Instant::now());
                // Off the device's line once it's old news.
                let weak = self.weak();
                slint::Timer::single_shot(FAILED_SHOWS, move || {
                    if let Some(c) = weak.upgrade() {
                        c.refresh_device_status();
                    }
                });
            }
            if finished_now {
                let (outcome, line) = match &t.state {
                    TransferState::Done if t.skipped > 0 => (Outcome::Sent, format!("Sent · {} left out (links or unreadable)", t.skipped)),
                    TransferState::Done => (Outcome::Sent, "Sent".to_owned()),
                    TransferState::Declined(_) => (Outcome::Declined, fmt::status(&t)),
                    TransferState::Failed(_) if fmt::part_there(&t) => (Outcome::Failed, fmt::changed_line(&t).to_owned()),
                    TransferState::Failed(_) if fmt::changed(&t) => (Outcome::Changed, fmt::changed_line(&t).to_owned()),
                    TransferState::Failed(_) if fmt::unsure(&t) => (Outcome::Unsure, fmt::UNSURE_LINE.to_owned()),
                    TransferState::Failed(why) => (Outcome::Failed, format!("Didn't send · {}", fmt::after_dot(fmt::without_advice(why)))),
                    TransferState::Cancelled { .. } if fmt::unsure(&t) => (Outcome::Unsure, fmt::UNSURE_LINE.to_owned()),
                    TransferState::Cancelled { .. } => (Outcome::Cancelled, fmt::status(&t)),
                    _ => (Outcome::Failed, fmt::status(&t)),
                };
                for s in st.staged_sends.iter_mut().filter(|s| s.transfer == id) {
                    s.outcome = outcome;
                    s.line.clone_from(&line);
                    s.skipped = t.skipped;
                    sent_changed = true;
                }
            }
            let line = t.line.filter(|_| t.direction == Direction::Sent);
            match st.transfers.iter_mut().find(|x| x.id == id) {
                Some(x) => {
                    line_changed = line.is_some() && x.state.is_final() != finished_now;
                    *x = t;
                }
                None => {
                    line_changed = line.is_some();
                    st.transfers.insert(0, t);
                }
            }
            if finished_now {
                st.requests.retain(|r| r.id != id);
                from_history = st.from_history.remove(&id) && watching_history;
                if from_history {
                    st.transfers.retain(|x| x.id != id);
                }
            }
        }
        if superseded || from_history {
            self.refresh_transfers();
        } else {
            self.update_transfer_row(id);
        }
        if from_history {
            self.let_go(id);
        }
        if sent_changed {
            self.refresh_sent();
        } else {
            self.refresh_device_status();
        }
        if line_changed {
            self.refresh_history();
        }
        self.report_activity();
        if too_late {
            self.toast(if received_ok { "Too late to cancel: it had all arrived." } else { "Too late to cancel: it had all gone across." });
        }
        if finished_now {
            self.refresh_requests();
            if received_ok {
                // Shown once a look off this thread finds it there.
                if self.engine.settings().open_when_received
                    && let Some(p) = saved.first()
                {
                    self.reveal_saved(vec![p.clone()], |_, _| {});
                }
                // Its card in the corner of the screen already says so, unless a screen reader
                // needs it said where it can reach it: then a notification does, which it reads
                // out even over the window. One with no card up (put away, or no room for it
                // beside requests waiting) is said in a notification.
                // One whose card is still on its way says it only if there's no room for the card.
                let reader = self.shell.screen_reader();
                let card = if self.shell.touch() || reader { arrive::CardFor::No } else { self.card_for(id) };
                if (!self.window_in_use() || reader) && card != arrive::CardFor::Shown {
                    let (head, body) = (format!("Received {title}"), format!("From {peer}. Click to see it in Zipp."));
                    if card == arrive::CardFor::Coming {
                        self.owe_notice(id, head, body);
                    } else {
                        self.notify(&head, &body, NoticeKind::Transfers);
                    }
                }
            } else if failed_received && !self.window_in_use() {
                self.notify(&format!("{title} didn't arrive"), &status, NoticeKind::Transfers);
            } else if failed_sent && !self.window_in_use() {
                // Away from the window, a send that didn't get there (or isn't known to have)
                // would otherwise go unnoticed until it's opened.
                // Asked, and none (or only part) of it there: not known to have failed outright.
                let head = if unsure_sent {
                    format!("{title} may not have arrived")
                } else if changed_sent {
                    format!("{title} may need sending again")
                } else {
                    format!("{title} didn't get to {peer}")
                };
                self.notify(&head, &format!("{}. Click to see it in Zipp.", fmt::without_advice(&status)), NoticeKind::Transfers);
            }
            // A close that waited for transfers to finish.
            if self.active() == 0 && ((self.quitting.get() && !self.closes_to_tray()) || self.quit_after.get()) {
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
        self.restore_share();
        self.show_arrivals();
        let (toast, problem, action) = {
            let st = self.st.borrow();
            (st.toast.clone(), st.toast_problem, st.toast_act.as_ref().map(|(a, _)| a.clone()).unwrap_or_default())
        };
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_toast_problem(problem);
            a.set_toast(toast.into());
            a.set_toast_action(action.into());
            a.set_device_short_id(self.engine.id().short().into());
            a.set_device_id(self.engine.id().to_text().into());
            a.set_device_kind(kind_code(self.engine.kind()));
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
            // Your own, or one added by address that stopped answering: where to try it.
            (false, _, Some(a)) => format!("Last seen at {a}"),
            (false, _, None) => "Not seen on the network right now".into(),
        };
        let (status, sending, transfer, result, progress, waiting) = self.device_status(&d.id.to_text());
        DeviceRow {
            id: d.id.to_text().into(),
            name: d.name.clone().into(),
            kind: kind_code(d.kind),
            online: d.online,
            trusted: d.trusted,
            reachable: d.online || !d.addrs.is_empty(),
            detail: detail.into(),
            short_id: d.id.short().into(),
            status,
            sending,
            progress,
            transfer,
            result,
            waiting,
        }
    }

    /// What's on its way to a device, for its line ("Sending · 42%"), whether it's still going
    /// and the transfer to cancel it; or how what's staged did there ("Sent", "Declined"), and
    /// whether it got there (1) or not (2). Then how far it has got, or -1 before it's moving
    /// (or once it has all gone across); and whether it has all gone across, with no word back.
    fn device_status(&self, id: &str) -> (SharedString, bool, i32, i32, f32, bool) {
        let st = self.st.borrow();
        let moved = |t: &TransferInfo| if t.state == TransferState::Transferring && !t.finishing && !t.stalled { fmt::progress(t) } else { -1.0 };
        // As the Transfers page says it, without the device's name: the line is the device's.
        let live = |t: &TransferInfo| match (&t.state, &t.code) {
            (TransferState::Transferring, _) if t.finishing => "Saving…".to_owned(),
            (TransferState::Transferring, _) if t.stalled => "All sent · waiting for it to confirm".to_owned(),
            (TransferState::Transferring, _) => format!("Sending · {}%", (fmt::progress(t) * 100.0).floor() as i32),
            // All of it went across before the line dropped: it's reaching it again only to hear.
            (TransferState::Reconnecting, _) if t.stalled => "All sent · reconnecting to confirm…".to_owned(),
            (TransferState::Preparing | TransferState::Connecting | TransferState::Waiting, _) if t.stalled => "All sent · checking whether it arrived…".to_owned(),
            (TransferState::Reconnecting, _) => "Reconnecting…".to_owned(),
            // The code the person over there checks, before marking this device as theirs.
            (TransferState::Waiting, Some(code)) => format!("Code {code} · waiting for an answer"),
            (TransferState::Waiting, None) if t.no_code => "Ignore any code it shows · update Zipp there".to_owned(),
            (TransferState::Waiting, None) if t.link.is_none() => "No code yet · waiting for an answer".to_owned(),
            (TransferState::Waiting, None) => "Waiting for it to be accepted".to_owned(),
            _ => "Connecting…".to_owned(),
        };
        let stalled = |t: Option<&TransferInfo>| t.is_some_and(|t| t.stalled && !t.state.is_final());
        let mine = if st.sent_for == st.staged { st.staged_sends.iter().find(|s| s.device == id) } else { None };
        // What's staged, on its way there: its own transfer, not something else sent there.
        if let Some(s) = mine.filter(|s| s.outcome == Outcome::Going) {
            let t = st.transfers.iter().find(|t| t.id == s.transfer && !t.state.is_final());
            let status = t.map_or_else(|| "Connecting…".to_owned(), live);
            // Past cancelling while it's saved over there, until it has gone on a while: then
            // Stop waiting.
            let cancel = if t.is_some_and(|t| t.finishing && !t.stalled) { -1 } else { s.transfer as i32 };
            return (status.into(), true, cancel, 0, t.map_or(-1.0, moved), stalled(t));
        }
        let to = |t: &&TransferInfo| t.direction == Direction::Sent && t.peer.as_ref().is_some_and(|p| p.id.to_text() == id);
        if let Some(t) = st.transfers.iter().filter(to).find(|t| !t.state.is_final()) {
            return (live(t).into(), true, if t.finishing && !t.stalled { -1 } else { t.id as i32 }, 0, moved(t), stalled(Some(t)));
        }
        match mine {
            Some(s) => (s.line.clone().into(), false, -1, s.outcome.code(), -1.0, false),
            // Sent there some other way (Files…, a folder): the latest one, if it didn't get
            // there, says so on the line for a while, with a way to try again. Not while files are
            // waiting: then the line, and its button, are about those.
            None if !st.staged.is_empty() || st.staged_link.is_some() => (SharedString::default(), false, -1, 0, -1.0, false),
            None => match st.transfers.iter().find(to).filter(|t| st.failed_at.get(&t.id).is_some_and(|at| at.elapsed() < FAILED_SHOWS)).map(|t| (t, &t.state)) {
                // Asked from History about files that have gone: nothing to do from here.
                Some((t, TransferState::Failed(_))) if fmt::moved(t) => (SharedString::default(), false, -1, 0, -1.0, false),
                Some((t, TransferState::Failed(_))) if fmt::part_there(t) => (fmt::changed_line(t).into(), false, t.id as i32, Outcome::Failed.code(), -1.0, false),
                Some((t, TransferState::Failed(_))) if fmt::changed(t) => (fmt::changed_line(t).into(), false, t.id as i32, Outcome::Changed.code(), -1.0, false),
                Some((t, TransferState::Failed(_))) if fmt::unsure(t) => (fmt::UNSURE_LINE.into(), false, t.id as i32, Outcome::Unsure.code(), -1.0, false),
                Some((t, TransferState::Failed(why))) => (format!("Didn't send · {}", fmt::after_dot(&fmt::reason(fmt::without_advice(why), &t.title))).into(), false, t.id as i32, Outcome::Failed.code(), -1.0, false),
                Some((t, TransferState::Declined(_))) => (fmt::status(t).into(), false, -1, Outcome::Declined.code(), -1.0, false),
                _ => (SharedString::default(), false, -1, 0, -1.0, false),
            },
        }
    }

    /// Updates the status on each device's line, in place.
    fn refresh_device_status(&self) {
        let w = self.win.borrow();
        let Some(w) = w.as_ref() else { return };
        for i in 0..w.devices.row_count() {
            if let Some(mut row) = w.devices.row_data(i) {
                let (status, sending, transfer, result, progress, waiting) = self.device_status(&row.id);
                if row.status != status || row.sending != sending || row.transfer != transfer || row.result != result || row.progress != progress || row.waiting != waiting {
                    row.status = status;
                    row.sending = sending;
                    row.progress = progress;
                    row.transfer = transfer;
                    row.result = result;
                    row.waiting = waiting;
                    w.devices.set_row_data(i, row);
                }
            }
        }
    }

    /// The devices as listed: your own first, under their own heading; each group stays online
    /// first, then by name.
    fn device_rows(&self) -> Vec<DeviceRow> {
        let mut rows: Vec<DeviceRow> = self.engine.devices().iter().map(|d| self.device_row(d)).collect();
        rows.sort_by_key(|d| !d.trusted);
        rows
    }

    fn refresh_devices(&self) {
        if self.win.borrow().is_none() {
            return;
        }
        let rows = self.device_rows();
        let online = rows.iter().filter(|d| d.online).count() as i32;
        if let Some(w) = self.win.borrow().as_ref() {
            let app = w.win.global::<App>();
            app.set_online_count(online);
            w.devices.set_vec(rows);
            // Its current line, or the first if that one went.
            let ids: Vec<SharedString> = (0..w.devices.row_count()).filter_map(|i| w.devices.row_data(i)).map(|d| d.id).collect();
            if !ids.contains(&app.get_tab_device()) {
                app.set_tab_device(ids.first().cloned().unwrap_or_default());
            }
            // The list was rebuilt under the line that had the keyboard: it gets it back.
            if app.get_list_focus() == 0 {
                app.set_focus_device(app.get_tab_device());
            }
        }
    }

    /// Finished lines in Transfers, in the order shown.
    fn finished_ids(&self) -> Vec<i32> {
        self.win.borrow().as_ref().map(|w| (0..w.transfers.row_count()).filter_map(|i| w.transfers.row_data(i)).filter(|t| t.state > 1).map(|t| t.id).collect()).unwrap_or_default()
    }

    /// Keeps Transfers' one Tab stop on a finished line that's there: the one it was on, or
    /// the first.
    fn fix_transfer_tab(&self) {
        let ids = self.finished_ids();
        self.with_win(|w| {
            let app = w.global::<App>();
            if !ids.contains(&app.get_tab_transfer()) {
                app.set_tab_transfer(ids.first().copied().unwrap_or(-1));
            }
        });
    }

    fn transfer_row(&self, t: &TransferInfo) -> TransferRow {
        let final_ = t.state.is_final();
        TransferRow {
            id: t.id as i32,
            incoming: t.direction == Direction::Received,
            title: t.title.clone().into(),
            peer: fmt::peer_line(t).into(),
            progress: fmt::progress(t),
            size: if t.link.is_some() { "Web page".to_owned() } else { fmt::summary(t.files, t.total) + &fmt::left_out(t.skipped as u64) }.into(),
            moved: format!("{} of {}", zipp_core::engine::human_bytes(t.done), zipp_core::engine::human_bytes(t.total)).into(),
            rate: if t.state == TransferState::Transferring && t.rate > 1.0 { fmt::rate(t.rate) } else { String::new() }.into(),
            left: if t.state == TransferState::Transferring { t.eta_secs.map(fmt::eta).unwrap_or_default() } else { String::new() }.into(),
            reconnecting: t.state == TransferState::Reconnecting || (t.stalled && matches!(t.state, TransferState::Preparing | TransferState::Connecting | TransferState::Waiting)),
            status: fmt::status(t).into(),
            doing: fmt::doing(t).into(),
            note: fmt::note(t).into(),
            // One that may have arrived, faint rather than red: it isn't known to have failed. Nor
            // is one checked and not sent again: nothing went wrong.
            state: if fmt::unsure(t) || fmt::changed(t) { 4 } else { fmt::state_code(&t.state) },
            again: fmt::again(t),
            // Reaching it again after it had all gone across, too: stopping then is Stop waiting.
            phase: match t.state {
                _ if final_ => 0,
                // Still being saved over there, a minute on: Stop waiting, but still going.
                _ if t.stalled && t.finishing => 3,
                _ if t.stalled => 2,
                TransferState::Transferring if t.finishing => 1,
                _ => 0,
            },
            // Gone while it's put in place over there; back as Stop waiting if that goes on a while.
            can_cancel: !final_ && (!t.finishing || t.stalled),
            // Cancel while it moves; once it has all gone, stopping only stops waiting to hear,
            // or asking whether it got there.
            stop: match t.state {
                TransferState::Preparing | TransferState::Connecting | TransferState::Waiting if t.stalled && t.direction == Direction::Sent => "Stop checking",
                _ if t.stalled => "Stop waiting",
                _ => "Cancel",
            }
            .into(),
            can_retry: t.direction == Direction::Sent && matches!(t.state, TransferState::Failed(_) | TransferState::Cancelled { .. } | TransferState::Declined(_)) && !fmt::moved(t),
            can_open: t.direction == Direction::Received && t.state == TransferState::Done && (!t.saved_to.is_empty() || t.link.is_some()),
            can_reveal: t.direction == Direction::Received && t.state == TransferState::Done && t.link.is_none() && !t.saved_to.is_empty(),
            can_copy: t.direction == Direction::Received && t.state == TransferState::Done && t.link.is_none() && !t.saved_to.is_empty() && self.shell.can_copy_files(),
        }
    }

    /// Updates one row in place, so a progress tick redraws only that card.
    fn update_transfer_row(&self, id: TransferId) {
        let finished = {
            let w = self.win.borrow();
            let Some(w) = w.as_ref() else { return };
            let st = self.st.borrow();
            let Some(t) = st.transfers.iter().find(|t| t.id == id) else { return };
            let row = self.transfer_row(t);
            let finished = row.state > 1;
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
            finished
        };
        // One that just finished can be the list's first line, and so its Tab stop.
        if finished {
            self.fix_transfer_tab();
        }
    }

    fn refresh_transfers(&self) {
        {
            let w = self.win.borrow();
            let Some(w) = w.as_ref() else { return };
            let st = self.st.borrow();
            let rows: Vec<TransferRow> = st.transfers.iter().map(|t| self.transfer_row(t)).collect();
            w.transfers.set_vec(rows);
            w.win.global::<App>().set_active_count(st.transfers.iter().filter(|t| !t.state.is_final()).count() as i32);
        }
        self.fix_transfer_tab();
        // The list was rebuilt under the line that had the keyboard: it gets it back.
        self.with_win(|w| {
            let app = w.global::<App>();
            if app.get_list_focus() == 1 && app.get_tab_transfer() >= 0 {
                app.set_focus_transfer(app.get_tab_transfer());
            }
        });
    }

    fn refresh_requests(&self) {
        let rows: Vec<RequestRow> = self
            .st
            .borrow()
            .requests
            .iter()
            .map(|r| {
                // Every top-level file and folder, with what's in it, up to the engine's limit.
                // Each is named once, whole, in the list, one alone too; the heading names who's
                // sending, and says how many and how much.
                let total = r.tops.max(r.items.len());
                let more = total.saturating_sub(r.items.len());
                let items: Vec<RequestLine> = r
                    .items
                    .iter()
                    .map(|i| RequestLine {
                        name: i.name.as_str().into(),
                        folder: i.folder,
                        detail: if i.folder { fmt::summary(i.files, i.bytes) } else { zipp_core::engine::human_bytes(i.bytes) }.into(),
                    })
                    .collect();
                let all_files = more == 0 && r.items.iter().all(|i| !i.folder);
                let what = match (total, r.items.first()) {
                    // Nothing listed (a web page): its title.
                    (_, None) => r.title.clone(),
                    (1, Some(i)) if i.folder => "a folder".to_owned(),
                    (1, Some(_)) => "a file".to_owned(),
                    _ if all_files => format!("{total} files"),
                    _ => format!("{total} items"),
                };
                let size = if r.items.is_empty() { String::new() } else { format!(" · {}", zipp_core::engine::human_bytes(r.bytes)) };
                let title = if r.items.len() == 1 { r.items[0].name.clone() } else { what.clone() };
                // None from a Zipp too old to make one: the sheet says so instead.
                let code = r.code.clone().unwrap_or_default();
                let digits: String = code.chars().filter(|c| !c.is_whitespace()).collect();
                let (code_a, code_b) = digits.split_at(digits.len() / 2);
                RequestRow {
                    id: r.id as i32,
                    peer: r.peer.name.clone().into(),
                    peer_short_id: r.peer.id.short().into(),
                    trusted: r.trusted,
                    title: title.into(),
                    detail: if r.resume_from > 0 {
                        format!("wants to send you {what}{size} · {} already here", zipp_core::engine::human_bytes(r.resume_from))
                    } else {
                        format!("wants to send you {what}{size}")
                    }
                    .into(),
                    items: ModelRc::new(VecModel::from(items)),
                    more: more as i32,
                    code: code.into(),
                    code_a: code_a.into(),
                    code_b: code_b.into(),
                }
            })
            .collect();
        self.with_win(|w| w.global::<App>().set_requests(ModelRc::new(VecModel::from(rows))));
        // The first is the one being asked about, in the window or on its card: its sender shows
        // the code from now on.
        let front = self.st.borrow().requests.first().map(|r| r.id);
        if let Some(id) = front {
            self.engine.asking(id);
        }
    }

    /// Letters typed on a History line: the keyboard goes to the next line whose name starts
    /// with them, as in any Windows list. Typed within a second of each other they make one
    /// search; one letter again and again goes through the lines starting with it. Whether the
    /// key was one of those.
    fn find_history(&self, from: i32, typed: &str) -> bool {
        if typed.is_empty() || typed.chars().any(|ch| ch.is_control() || (''..='').contains(&ch)) {
            return false;
        }
        let now = Instant::now();
        let mut st = self.st.borrow_mut();
        if st.find_at.is_none_or(|t| now.duration_since(t) > Duration::from_secs(1)) {
            st.find_typed.clear();
        }
        // A space only within a search: alone, it isn't one.
        if st.find_typed.is_empty() && typed == " " {
            return false;
        }
        st.find_at = Some(now);
        st.find_typed.push_str(&typed.to_lowercase());
        let first = st.find_typed.chars().next().unwrap_or(' ');
        let (sought, start) = if st.find_typed.chars().all(|ch| ch == first) { (first.to_string(), from + 1) } else { (st.find_typed.clone(), from) };
        let n = st.history.len() as i32;
        let hit = (0..n).map(|k| (start + k).rem_euclid(n.max(1))).find(|&i| st.history[i as usize].title.to_lowercase().starts_with(&sought));
        drop(st);
        if let Some(i) = hit {
            self.with_win(|w| w.global::<App>().set_focus_history(i));
        }
        true
    }

    fn refresh_history(&self) {
        if self.win.borrow().is_none() {
            return;
        }
        let history = self.engine.history();
        let rows: Vec<HistoryRow> = {
            let st = self.st.borrow();
            history
                .iter()
                .enumerate()
                .map(|(i, h)| {
                    let (gone, folder) = st.history_found.get(&h.id).copied().unwrap_or((Gone::No, true));
                    self.history_row(i, h, gone, folder)
                })
                .collect()
        };
        // The current line (the list's Tab stop, or the one with the keyboard), by what it is
        // rather than where it was: a new entry at the top moves it down one.
        let (tab, focused) = self.win.borrow().as_ref().map(|w| {
            let a = w.win.global::<App>();
            (a.get_tab_history(), a.get_list_focus() == 2)
        }).unwrap_or((-1, false));
        let (tab, same) = {
            let mut st = self.st.borrow_mut();
            let was = usize::try_from(tab).ok().and_then(|i| st.history.get(i).map(|e| e.id));
            let at = was.and_then(|id| history.iter().position(|h| h.id == id));
            let last = history.len() as i32 - 1;
            let tab = at.map_or(tab.clamp(0, last.max(0)), |i| i as i32);
            let tab = if history.is_empty() { -1 } else { tab };
            // The same lines in the same order, only some changed (a check under way, its answer):
            // those change where they are, so a line's open menu stays open.
            let same = st.history.len() == history.len() && st.history.iter().zip(&history).all(|(a, b)| a.id == b.id);
            st.history = history;
            st.history_gen += 1;
            (tab, same)
        };
        self.with_win(|w| {
            let app = w.global::<App>();
            let shown = app.get_history();
            if same && shown.row_count() == rows.len() {
                for (i, row) in rows.into_iter().enumerate() {
                    if shown.row_data(i).as_ref() != Some(&row) {
                        shown.set_row_data(i, row);
                    }
                }
                return;
            }
            app.set_history(ModelRc::new(VecModel::from(rows)));
            app.set_tab_history(tab);
            // Rebuilt under the line that had the keyboard: the same entry gets it back.
            if focused && tab >= 0 {
                app.set_focus_history(tab);
            }
        });
        self.check_history();
    }

    /// A line of the history list. Until a look on the disk says otherwise, what it saved is
    /// taken as there (`gone` No, `folder` true).
    fn history_row(&self, i: usize, h: &zipp_core::store::HistoryEntry, gone: Gone, folder: bool) -> HistoryRow {
        use zipp_core::engine::{CANT_CHECK, FORGOTTEN};
        let incoming = h.direction == Direction::Received;
        // A send under way that will take this line's place (Check or Send again from here, or
        // Try again in Transfers), followed there; and whether it only asks, about this very send.
        let going = self.st.borrow().transfers.iter().find(|t| !t.state.is_final() && t.direction == Direction::Sent && t.line == Some(h.id)).map(|t| (t.id, h.sent_as.as_ref().is_some_and(|s| zipp_core::engine::hex16(&t.number) == s.number)));
        let after = going.map(|(_, same)| same);
        let asking = after.is_some();
        let checking = after == Some(true) && h.unconfirmed;
        // Too long ago for the other device to remember it arriving, or it couldn't say: no use
        // asking.
        let stale = zipp_core::store::now_secs() - h.when > zipp_core::engine::CHECKABLE_FOR_SECS || h.outcome == FORGOTTEN;
        // Files on this device it can point to: what was saved, or what was sent.
        let placed = h.ok && h.link.is_none() && h.saved_to.is_some();
        let saved = placed && incoming;
        let one = h.items.len() <= 1;
        let detail = match (h.ok, &h.link, gone) {
            (true, Some(_), _) => "Web page".to_owned(),
            // Why it can't be opened any more, where Open was. What was sent is the sender's
            // own business once it's gone: the line just doesn't offer to show it.
            (true, None, Gone::Moved) if one && incoming => "Moved or deleted since it arrived".to_owned(),
            (true, None, Gone::Moved) if incoming => "Moved or deleted since they arrived".to_owned(),
            (true, None, Gone::Unreachable) if one && incoming => "Where it was saved can't be reached right now".to_owned(),
            (true, None, Gone::Unreachable) if incoming => "Where they were saved can't be reached right now".to_owned(),
            (true, None, _) => fmt::summary(h.files, h.bytes) + &fmt::left_out(h.skipped),
            (false, _, _) if checking => format!("Checking with {}…", h.peer_name),
            (false, _, _) if asking => "Sending again…".to_owned(),
            // Where it was sent from is away (a drive unplugged): nothing can be done till it's back.
            (false, None, Gone::Unreachable) if !incoming && h.unconfirmed => "May have arrived · where it was sent from can't be reached right now".to_owned(),
            (false, None, Gone::Unreachable) if !incoming => format!("{} · where it was sent from can't be reached right now", fmt::reason(fmt::without_advice(&h.outcome), &h.title)),
            // Asked about from here, and its files had changed or gone since.
            (false, _, _) if h.unconfirmed && h.outcome == CANT_CHECK => "May have arrived · changed since, so it can't be checked".to_owned(),
            (false, _, _) if h.unconfirmed && gone == Gone::Moved => "May have arrived · moved or deleted since, so it can't be checked".to_owned(),
            (false, _, _) if h.unconfirmed && h.outcome == FORGOTTEN => "May have arrived · the other device can't tell".to_owned(),
            (false, _, _) if h.unconfirmed && stale && h.sent_as.is_some() => "May have arrived · too long ago to check".to_owned(),
            // Asked, with no answer to be had: why.
            (false, _, _) if h.unconfirmed && h.outcome.starts_with(zipp_core::engine::NOT_CHECKED) => format!("May have arrived · couldn't check: {}", fmt::without_advice(&h.outcome[zipp_core::engine::NOT_CHECKED.len()..])),
            (false, _, _) if h.unconfirmed => "Not confirmed, so it may have arrived".to_owned(),
            // Nothing to send again: said, where Send again would be.
            (false, None, Gone::Moved) if !incoming => format!("{} · moved or deleted since", fmt::reason(fmt::without_advice(&h.outcome), &h.title)),
            (false, _, _) => fmt::reason(fmt::without_advice(&h.outcome), &h.title),
        };
        // Not known to have failed: not in red.
        let unsure = !h.ok && h.unconfirmed;
        let there = gone == Gone::No;
        // What it sent is where it was: it can be asked about, or sent again. (Its drive away,
        // the button waits for it.)
        let sent_files = !incoming && h.link.is_none() && h.saved_to.is_some() && !h.items.is_empty() && gone != Gone::Moved;
        let act = if !sent_files || h.ok {
            0
        } else if unsure && h.sent_as.is_some() && !stale && h.outcome != CANT_CHECK {
            1
        } else if !unsure || h.outcome == CANT_CHECK || stale {
            // As in Transfers: the same send tried again, or sent as a new one.
            if zipp_core::engine::sends_afresh(&h.outcome, h.unconfirmed) { 2 } else { 3 }
        } else {
            0
        };
        HistoryRow {
            index: i as i32,
            title: h.title.clone().into(),
            peer: if incoming { format!("From {}", h.peer_name) } else { format!("To {}", h.peer_name) }.into(),
            // Kept on one line where the line wraps ("Yesterday 08:40").
            when: self.shell.format_time(h.when).replace(' ', "\u{a0}").into(),
            detail: detail.into(),
            // All of it, not how much went: one kept from before that was noted doesn't say.
            size: match (h.ok, h.offered) {
                _ if h.link.is_some() || h.files == 0 => String::new(),
                (true, _) => fmt::summary(h.files, h.bytes),
                (false, Some(all)) => fmt::summary(h.files, all),
                (false, None) => String::new(),
            }
            .into(),
            ok: h.ok,
            unsure,
            incoming,
            can_open: h.ok && (h.link.is_some() || (saved && there)),
            can_reveal: (saved && (there || folder)) || (placed && !incoming && there),
            can_copy: saved && there && self.shell.can_copy_files(),
            act,
            // Its files out of reach for now: its button waits. (Under way, its button stops it.)
            busy: act > 0 && !asking && !there,
            // What's under way can be stopped from here too; the line stays till it's over.
            stop: match after {
                _ if h.ok => "",
                _ if checking => "Stop checking",
                Some(_) => "Cancel sending",
                None => "",
            }
            .into(),
            under_way: going.map_or(-1, |(id, _)| id as i32),
            button: match act {
                _ if h.ok => "Open",
                _ if checking => "Stop checking",
                _ if asking => "Cancel",
                _ if act == 0 => "Open",
                1 => "Check",
                3 => "Try again",
                _ => "Send again",
            }
            .into(),
        }
    }

    /// Looks off this thread for what each received entry saved, and marks the lines whose files
    /// went (or whose drive can't be reached), or came back: at each new list, and each time
    /// History is shown, since a drive can come back in the meantime.
    ///
    /// One look at a time: asked again meanwhile, another follows when it's done. Each drive or
    /// share is tried once, so one that went costs one wait, not one per entry.
    fn check_history(&self) {
        let places: Vec<(u64, Vec<PathBuf>)> = {
            let mut st = self.st.borrow_mut();
            if st.history_checking {
                st.history_again = true;
                return;
            }
            st.history_checking = true;
            st.history
                .iter()
                .filter_map(|h| {
                    // What arrived, and what was sent (to be asked about, or sent again).
                    let placed = (h.ok || h.direction == Direction::Sent) && h.link.is_none();
                    let (dir, items) = recorded(self.shell.as_ref(), h);
                    // One from before Zipp noted what each transfer saved: its folder.
                    let p: Vec<PathBuf> = if items.is_empty() { dir.into_iter().collect() } else { items };
                    (placed && !p.is_empty()).then_some((h.id, p))
                })
                .collect()
        };
        let check = move || {
            let mut roots: HashMap<PathBuf, bool> = HashMap::new();
            let found: Vec<(u64, Gone, bool)> = places
                .iter()
                .map(|(id, p)| {
                    let root = p[0].ancestors().last().map(Path::to_path_buf).unwrap_or_default();
                    let reachable = root.as_os_str().is_empty() || *roots.entry(root.clone()).or_insert_with(|| root.exists());
                    if !reachable {
                        return (*id, Gone::Unreachable, false);
                    }
                    let f = find(p);
                    (*id, f.gone, f.gone == Gone::No || f.dir.is_some())
                })
                .collect();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(c) = current() else { return };
                let again = {
                    let mut st = c.st.borrow_mut();
                    st.history_checking = false;
                    st.history_found = found.iter().map(|&(id, gone, folder)| (id, (gone, folder))).collect();
                    std::mem::take(&mut st.history_again)
                };
                c.with_win(|w| {
                    let rows = w.global::<App>().get_history();
                    let st = c.st.borrow();
                    for (i, h) in st.history.iter().enumerate() {
                        let Some(old) = rows.row_data(i) else { continue };
                        let (gone, folder) = st.history_found.get(&h.id).copied().unwrap_or((Gone::No, true));
                        let new = c.history_row(i, h, gone, folder);
                        if new != old {
                            rows.set_row_data(i, new);
                        }
                    }
                });
                if again {
                    c.check_history();
                }
            });
        };
        if std::thread::Builder::new().name("zipp-history".into()).spawn(check).is_err() {
            self.st.borrow_mut().history_checking = false;
        }
    }

    /// A line of the history list as shown, not as it may be by now.
    fn shown_history(&self, line: i32) -> Option<zipp_core::store::HistoryEntry> {
        self.st.borrow().history.get(usize::try_from(line).ok()?).cloned()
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
        let (err, unseen) = {
            let st = self.st.borrow();
            (st.listen_error.clone(), st.discovery_error.is_some())
        };
        // Who it receives from, named as the choices it opens name them (in Settings and the tray).
        let mut line = match s.receive_mode {
            ReceiveMode::Everyone => "From everyone",
            ReceiveMode::MineOnly => "From my devices",
            ReceiveMode::Off => "Receiving is off",
        }
        .to_owned();
        if s.receive_mode != ReceiveMode::Off {
            if unseen {
                line += " · can't be found";
            } else if !s.visible {
                line += " · hidden";
            }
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
        // Counts are kept only for what's still staged: one taken off (or cleared) and staged
        // again later is counted afresh, since what's in it may have changed meanwhile.
        {
            let mut st = self.st.borrow_mut();
            let State { counted, staged, .. } = &mut *st;
            counted.retain(|p, _| staged.contains(p));
        }
        let st = self.st.borrow();
        if let Some(url) = &st.staged_link {
            let title = zipp_core::proto::link_title(url);
            drop(st);
            self.with_win(|w| {
                let a = w.global::<App>();
                a.set_staged_count(1);
                a.set_staged_link(true);
                a.set_staged_title(title.into());
                a.set_staged_items(ModelRc::default());
                a.set_staged_sent("".into());
                a.set_staged_done(false);
                a.set_staged_going(false);
            });
            return;
        }
        // Names straight away; how many files and how big once they're counted, off this thread
        // (a folder can hold thousands).
        let title = match st.staged.as_slice() {
            [] => String::new(),
            [one] => file_name(one),
            more => format!("{} items", more.len()),
        };
        let paths = st.staged.clone();
        let known: Vec<Option<(bool, u64, u64)>> = paths.iter().map(|p| st.counted.get(p).copied()).collect();
        // What's counted already keeps its size: only the new ones wait for theirs.
        let items: Vec<StagedLine> = paths.iter().zip(&known).map(|(p, k)| staged_line(p, *k)).collect();
        drop(st);
        let turn = {
            let mut st = self.st.borrow_mut();
            st.staged_gen += 1;
            st.staged_gen
        };
        COUNTING.store(turn, Ordering::Relaxed);
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_staged_count(paths.len() as i32);
            a.set_staged_link(false);
            a.set_staged_title(title.into());
            set_rows(&a.get_staged_items(), items, |rows| a.set_staged_items(rows));
        });
        self.refresh_sent();
        if paths.is_empty() {
            return;
        }
        // Stops early once a newer count has started.
        let count = move || {
            let stale = || COUNTING.load(Ordering::Relaxed) != turn;
            let mut counts = Vec::with_capacity(paths.len());
            for (p, k) in paths.iter().zip(known) {
                match k.or_else(|| count_files(p, &stale)) {
                    Some(c) => counts.push(c),
                    None => return,
                }
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(c) = crate::current() {
                    c.staged_counted(turn, counts);
                }
            });
        };
        let _ = std::thread::Builder::new().name("zipp-count".into()).spawn(count);
    }

    /// What's staged, counted: the title and each line get their sizes (in place, so a line
    /// with the keyboard keeps it).
    fn staged_counted(&self, turn: u64, counts: Vec<(bool, u64, u64)>) {
        let mut st = self.st.borrow_mut();
        // Changed since: a newer count is on its way.
        if st.staged_gen != turn || st.staged.len() != counts.len() {
            return;
        }
        let counted: HashMap<PathBuf, (bool, u64, u64)> = st.staged.iter().cloned().zip(counts.iter().copied()).collect();
        st.counted = counted;
        let (files, bytes) = counts.iter().fold((0, 0), |(f, b), c| (f + c.1, b + c.2));
        let title = match (st.staged.as_slice(), counts.as_slice()) {
            ([one], [c]) => format!("{} · {}", file_name(one), staged_size(*c)),
            _ => fmt::summary(files, bytes),
        };
        let items: Vec<StagedLine> = st.staged.iter().zip(&counts).map(|(p, c)| staged_line(p, Some(*c))).collect();
        drop(st);
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_staged_title(title.into());
            set_rows(&a.get_staged_items(), items, |rows| a.set_staged_items(rows));
        });
    }

    /// How sending what's staged went, on its card and on the devices' lines: "Sending to Desk
    /// PC", "Sent to Desk PC · declined by iPhone", "Sent to 3 devices". The card's tick waits
    /// until every one has got there.
    fn refresh_sent(&self) {
        let (line, done, going) = {
            let st = self.st.borrow();
            if st.sent_for != st.staged || st.staged_link.is_some() {
                (String::new(), false, false)
            } else {
                // Changed since, and so not checked: it may have reached it all the same.
                let counts = |s: Outcome, o: Outcome| s == o || (o == Outcome::Unsure && s == Outcome::Changed);
                let names = |o: Outcome| -> Vec<&str> { st.staged_sends.iter().filter(|s| counts(s.outcome, o)).map(|s| if s.name.is_empty() { "a device" } else { s.name.as_str() }).collect() };
                let list = |n: &[&str]| match n {
                    [one] => (*one).to_owned(),
                    // Two names when they fit on the card's line; otherwise how many.
                    [a, b] if a.chars().count() + b.chars().count() <= 26 => format!("{a} and {b}"),
                    more => format!("{} devices", more.len()),
                };
                // All alike, by name: "Sent to Desk PC". Mixed, by how many, short enough for the
                // card: "Sent to 1 of 3 · 1 sending · 1 failed". Each device's line says which.
                let total = st.staged_sends.len();
                let kinds = [Outcome::Sent, Outcome::Going, Outcome::Declined, Outcome::Failed, Outcome::Unsure, Outcome::Cancelled];
                let mixed = kinds.iter().filter(|&&o| !names(o).is_empty()).count() > 1;
                let mut parts = Vec::new();
                for (o, named, counted) in [
                    (Outcome::Sent, "sent to", "sent"),
                    (Outcome::Going, "sending to", "sending"),
                    (Outcome::Declined, "declined by", "declined"),
                    (Outcome::Failed, "didn't reach", "failed"),
                    (Outcome::Unsure, "may have reached", "unconfirmed"),
                    (Outcome::Cancelled, "cancelled for", "cancelled"),
                ] {
                    let n = names(o);
                    if n.is_empty() {
                        continue;
                    }
                    parts.push(match (mixed, parts.is_empty()) {
                        (false, _) => format!("{named} {}", list(&n)),
                        (true, true) if o == Outcome::Sent => format!("sent to {} of {total}", n.len()),
                        (true, true) if o == Outcome::Going => format!("sending to {} of {total}", n.len()),
                        _ => format!("{} {counted}", n.len()),
                    });
                }
                // The same files went to each, so what was left out is the same each time.
                let left_out = st.staged_sends.iter().map(|s| s.skipped).max().unwrap_or(0);
                if left_out > 0 {
                    parts.push(format!("{left_out} left out"));
                }
                let mut line = parts.join(" · ");
                if let Some(first) = line.get(..1) {
                    line = first.to_uppercase() + &line[1..];
                }
                // The tick: everything got where it was sent, apart from sends this person stopped.
                let done = st.staged_sends.iter().any(|s| s.outcome == Outcome::Sent) && st.staged_sends.iter().all(|s| (s.outcome == Outcome::Sent && s.skipped == 0) || s.outcome == Outcome::Cancelled);
                let going = st.staged_sends.iter().any(|s| s.outcome == Outcome::Going);
                (line, done, going)
            }
        };
        self.with_win(|w| {
            let a = w.global::<App>();
            a.set_staged_sent(line.into());
            a.set_staged_done(done);
            a.set_staged_going(going);
        });
        self.refresh_device_status();
    }

    /// More files for what's staged, leaving out any already there.
    fn add_staged(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            st.staged_link = None;
            for p in paths {
                if !st.staged.contains(&p) {
                    st.staged.push(p);
                }
            }
        }
        self.refresh_staged();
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
/// A thing waiting to be sent, as its line in the list says it; its size once it's counted.
fn staged_line(p: &Path, count: Option<(bool, u64, u64)>) -> StagedLine {
    StagedLine { name: file_name(p).into(), folder: count.is_some_and(|c| c.0), detail: count.map(staged_size).unwrap_or_default().into() }
}

/// "1.2 MB" for a file, "126 files · 11.1 MB" for a folder.
fn staged_size((folder, files, bytes): (bool, u64, u64)) -> String {
    if folder { fmt::summary(files, bytes) } else { zipp_core::engine::human_bytes(bytes) }
}

/// Puts `new` in a list's model changing only what differs, so the lines that stay are the same
/// lines, keeping the focus: one taken out is removed, sizes come in place. Anything else, or a
/// model that isn't a plain list, is replaced with `replace`.
fn set_rows<T: Clone + PartialEq + 'static>(model: &ModelRc<T>, new: Vec<T>, replace: impl FnOnce(ModelRc<T>)) {
    let Some(rows) = model.as_any().downcast_ref::<VecModel<T>>() else {
        replace(ModelRc::new(VecModel::from(new)));
        return;
    };
    let old = rows.row_count();
    if new.len() + 1 == old {
        let at = (0..new.len()).find(|&i| rows.row_data(i).as_ref() != Some(&new[i])).unwrap_or(new.len());
        rows.remove(at);
    } else if new.len() != old {
        rows.set_vec(new);
        return;
    }
    for (i, row) in new.into_iter().enumerate() {
        if rows.row_data(i).as_ref() != Some(&row) {
            rows.set_row_data(i, row);
        }
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

/// Whether `p` is a folder, how many files are in it (1 for a file) and their size. Blocking:
/// a big folder takes a while. Links to other folders aren't followed.
fn count_files(p: &Path, stale: &dyn Fn() -> bool) -> Option<(bool, u64, u64)> {
    let Ok(meta) = std::fs::metadata(p) else { return Some((false, 0, 0)) };
    if !meta.is_dir() {
        return Some((false, 1, meta.len()));
    }
    let (mut files, mut bytes) = (0u64, 0u64);
    let mut dirs = vec![p.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        if stale() {
            return None;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => dirs.push(e.path()),
                Ok(t) if t.is_file() => {
                    files += 1;
                    bytes += e.metadata().map_or(0, |m| m.len());
                }
                _ => {}
            }
        }
    }
    Some((true, files, bytes))
}

/// The count of what's staged that's current, for the thread counting it to see.
static COUNTING: AtomicU64 = AtomicU64::new(0);

/// Whether what a transfer saved is still where it was saved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Gone {
    #[default]
    No,
    /// Moved or deleted.
    Moved,
    /// The drive or share it was saved to isn't there (unplugged, or off the network).
    Unreachable,
}

/// What a look on the disk found of what a transfer saved.
pub(crate) struct Found {
    /// What of it is still there.
    pub there: Vec<PathBuf>,
    /// With none of it there, why.
    pub gone: Gone,
    /// With none of it there, the folder it was saved to, if that still is.
    pub dir: Option<PathBuf>,
    /// What's there is one file (not a folder).
    pub lone_file: bool,
}

/// Looks on the disk for what a transfer saved. Can take seconds for a network drive that went,
/// so never on the interface's thread.
pub(crate) fn find(paths: &[PathBuf]) -> Found {
    // Known not to be there, rather than out of reach (no permission, say): only that's gone.
    let mut blocked = false;
    let there: Vec<PathBuf> = paths
        .iter()
        .filter(|p| {
            p.try_exists().unwrap_or_else(|_| {
                blocked = true;
                false
            })
        })
        .cloned()
        .collect();
    let Some(first) = paths.first().filter(|_| there.is_empty()) else {
        let lone_file = matches!(there.as_slice(), [one] if one.is_file());
        return Found { there, gone: Gone::No, dir: None, lone_file };
    };
    let dir = first.parent().filter(|d| d.is_dir()).map(Path::to_path_buf);
    let unreachable = blocked || (dir.is_none() && first.ancestors().last().is_some_and(|root| !root.as_os_str().is_empty() && !root.exists()));
    Found { there, gone: if unreachable { Gone::Unreachable } else { Gone::Moved }, dir, lone_file: false }
}

/// Looks on the disk off this thread, then hands what it found to `then`, back on this one.
fn look_then(paths: Vec<PathBuf>, then: impl FnOnce(&Controller, Found) + Send + 'static) {
    let _ = std::thread::Builder::new().name("zipp-look".into()).spawn(move || {
        let found = find(&paths);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(c) = current() {
                then(&c, found);
            }
        });
    });
}

/// What came of opening something a transfer saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Opened {
    Yes,
    /// None of it was there, so the folder it was saved to opened instead.
    Folder,
    /// None of it was there (nor, to show it in, its folder).
    Gone(Gone),
    /// The system couldn't open it.
    Failed,
}

/// How putting files on the clipboard went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyResult {
    Copied,
    /// None of them are where they were saved any more.
    Gone,
    /// Another app kept the clipboard.
    Busy,
    /// The clipboard was had, but wouldn't take the files (and may have been emptied).
    Failed,
    /// Something else was copied while this got ready (in another app): that wins, and this
    /// isn't put there.
    Overtaken,
    /// Copied again here since: the newer copy is the one that counts, and this says nothing.
    Superseded,
    /// Copied, all but this many, which aren't where they were saved any more.
    Partly(usize),
}

impl CopyResult {
    /// What a card (or the window) says about copying `n` items, if anything.
    pub fn note(self, n: usize) -> String {
        match self {
            CopyResult::Busy => "Couldn't copy: another app has the clipboard.".into(),
            CopyResult::Failed => "Couldn't copy. Try again.".into(),
            CopyResult::Overtaken => "Not copied: something else was copied meanwhile.".into(),
            CopyResult::Gone if n == 1 => "Couldn't copy: it was moved or deleted.".into(),
            CopyResult::Gone => "Couldn't copy: they were moved or deleted.".into(),
            CopyResult::Partly(1) => "Copied, except 1 that was moved or deleted.".into(),
            CopyResult::Partly(n) => format!("Copied, except {n} that were moved or deleted."),
            CopyResult::Copied | CopyResult::Superseded => String::new(),
        }
    }
}

/// What copying received files says: "it" for one, "them" for more.
fn copied_text(n: usize) -> &'static str {
    if n == 1 { "Copied. Paste it into a folder or another app." } else { "Copied. Paste them into a folder or another app." }
}

/// The folder a transfer saved to went.
const FOLDER_GONE: &str = "Couldn't open it: the folder it was saved to isn't there any more.";

/// Where Up, Down (`by` -1 or 1), Home or End (-2 or 2) go from `from` in a list: nowhere
/// past its ends, or if `from` isn't in it.
fn step_in<T: Clone + PartialEq>(items: &[T], from: &T, by: i32) -> Option<T> {
    let at = items.iter().position(|x| x == from)? as i32;
    let last = items.len() as i32 - 1;
    let to = match by {
        -2 => 0,
        2 => last,
        _ => (at + by).clamp(0, last),
    };
    (to != at).then(|| items[to as usize].clone())
}

/// Where a history entry saved, and everything it saved there, there or not. Nothing here looks
/// on the disk.
fn recorded(shell: &dyn Shell, e: &zipp_core::store::HistoryEntry) -> (Option<PathBuf>, Vec<PathBuf>) {
    let Some(dir) = e.saved_to.as_deref().map(|d| shell.locate(d)) else { return (None, Vec::new()) };
    // A name in that folder, or the whole path of one sent from another folder.
    let items = e.items.iter().map(|n| if Path::new(n).is_absolute() { shell.locate(Path::new(n)) } else { dir.join(n) }).collect();
    (Some(dir), items)
}

/// What a button on a message about a problem does.
type ToastAct = Rc<dyn Fn(&Controller)>;

/// One go at the clipboard, given what was on it at the click (see `Controller::with_clipboard`).
type ClipboardTry<T> = Rc<dyn Fn(&Controller, Option<u32>) -> Result<T, CopyResult>>;
/// What to do with what came of it.
type ClipboardThen<T> = Box<dyn FnOnce(&Controller, Result<T, CopyResult>)>;

/// Files that would run as a program rather than open as a document, which Zipp never opens
/// with one click: it shows them in their folder instead, for the person to decide.
pub fn runs_as_program(p: &Path) -> bool {
    const RUNS: &[&str] = &[
        "accda",
        "accde",
        "accdr",
        "ade",
        "adp",
        "app",
        "appimage",
        "appinstaller",
        "application",
        "appref-ms",
        "appx",
        "appxbundle",
        "bat",
        "cdxml",
        "chm",
        "cmd",
        "com",
        "command",
        "cpl",
        "deskthemepack",
        "desktop",
        "diagcab",
        "diagcfg",
        "diagpkg",
        "exe",
        "gadget",
        "hlp",
        "hta",
        "img",
        "inf",
        "ins",
        "iso",
        "isp",
        "jar",
        "jnlp",
        "js",
        "jse",
        "library-ms",
        "lnk",
        "mda",
        "mde",
        "msc",
        "msh",
        "msh1",
        "msh1xml",
        "msh2",
        "msh2xml",
        "mshxml",
        "msi",
        "msix",
        "msixbundle",
        "msp",
        "mst",
        "msu",
        "pif",
        "pkg",
        "ps1",
        "ps1xml",
        "ps2",
        "ps2xml",
        "psc1",
        "psc2",
        "psd1",
        "psm1",
        "py",
        "pyc",
        "pyo",
        "pyw",
        "pyz",
        "pyzw",
        "rdp",
        "reg",
        "run",
        "scf",
        "scr",
        "sct",
        "search-ms",
        "settingcontent-ms",
        "sh",
        "shb",
        "theme",
        "themepack",
        "url",
        "vb",
        "vbe",
        "vbs",
        "vhd",
        "vhdx",
        "website",
        "ws",
        "wsb",
        "wsc",
        "wsf",
        "wsh",
        "xbap",
        "xll",
    ];
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| RUNS.iter().any(|r| r.eq_ignore_ascii_case(e)))
}

/// Added to [`menu_letter`]'s answer when only one item starts with the letter.
const MENU_ONLY: i32 = 1000;

/// A letter typed in a menu, taken as Windows menus without underlined letters take it: the
/// next item after the one at `from` (by place, round the end; -1 for none) whose words start
/// with it. `items` are the words in the order shown, "" for one not there or dimmed. Its
/// place, plus [`MENU_ONLY`] when it's the only one, which picks it; -1 when none starts with
/// it; -2 when what was typed isn't a letter or a number (the key isn't for this).
fn menu_letter(items: &[slint::SharedString], from: i32, typed: &str) -> i32 {
    let mut chars = typed.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else { return -2 };
    if !ch.is_alphanumeric() {
        return -2;
    }
    let key: String = ch.to_lowercase().collect();
    let hits: Vec<i32> = (0..items.len() as i32).filter(|&i| items[i as usize].chars().next().is_some_and(|c| c.to_lowercase().collect::<String>() == key)).collect();
    let Some(&first) = hits.first() else { return -1 };
    let next = hits.iter().copied().find(|&i| i > from).unwrap_or(first);
    if hits.len() == 1 { next + MENU_ONLY } else { next }
}

#[cfg(test)]
mod tests {
    use super::{MENU_ONLY, menu_letter, runs_as_program};
    use std::path::Path;

    #[test]
    fn a_letter_in_a_menu_goes_to_the_next_item_starting_with_it() {
        let items: Vec<slint::SharedString> = ["Open", "Show in folder", "Copy", "", "Send again", "Remove from history"].map(Into::into).to_vec();
        // The only one: picked.
        assert_eq!(menu_letter(&items, -1, "o"), MENU_ONLY);
        assert_eq!(menu_letter(&items, 3, "R"), 5 + MENU_ONLY);
        // More than one: the next after the cursor, round the end.
        assert_eq!(menu_letter(&items, -1, "s"), 1);
        assert_eq!(menu_letter(&items, 1, "s"), 4);
        assert_eq!(menu_letter(&items, 4, "s"), 1);
        // None, or not a letter at all (an arrow key, Return).
        assert_eq!(menu_letter(&items, -1, "x"), -1);
        assert_eq!(menu_letter(&items, -1, "\n"), -2);
        assert_eq!(menu_letter(&items, -1, "\u{F700}"), -2);
        assert_eq!(menu_letter(&items, -1, ""), -2);
        // One not there (or dimmed) isn't gone to.
        let none: Vec<slint::SharedString> = ["", "Folder…"].map(Into::into).to_vec();
        assert_eq!(menu_letter(&none, -1, "f"), 1 + MENU_ONLY);
    }

    #[test]
    fn programs_are_shown_rather_than_opened() {
        for p in ["setup.exe", "SETUP.EXE", "x.ps1", "run.sh", "a.command", "Thing.lnk", "go.desktop", "disk.iso", "App.msix", "help.chm", "add-in.xll", "x.search-ms", "Office.rdp", "fix.diagcab", "dark.themepack", "box.wsb", "app.jnlp", "tool.pyw", "db.accde", "t.ps1xml"] {
            assert!(runs_as_program(Path::new(p)), "{p}");
        }
        for p in ["photo.jpg", "notes.txt", "report.pdf", "README", "archive.zip", "song.mp3"] {
            assert!(!runs_as_program(Path::new(p)), "{p}");
        }
    }
}
