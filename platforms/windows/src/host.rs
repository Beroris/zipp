//! The hidden window behind the tray icon, and the two-phase event loop.
//!
//! Until the window is first opened the app runs a plain Win32 message loop: the tray icon, the
//! engine's events and commands from a second launch all arrive as messages to one hidden window,
//! and Slint isn't even started. Opening the window starts Slint, whose event loop then takes over
//! (it dispatches this window's messages too) for the rest of the run.
//!
//! Work reaches the UI thread through [`post`]: queued and woken with a message in the first
//! phase, through `slint::invoke_from_event_loop` in the second.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{LIM_LARGE, LIM_SMALL, LoadIconMetric};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;
use zipp_core::engine::Event;
use zipp_core::store::ReceiveMode;
use zipp_ui::{Controller, NoticeKind};

use crate::util::{self, wide};

const WM_WAKE: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
const TRAY_ID: u32 = 1;
const TRIM_TIMER: usize = 1;
const NET_TIMER: usize = 2;
const WM_NETCHANGE: u32 = WM_APP + 3;
/// Marks a WM_COPYDATA payload as one of ours.
const MAGIC: usize = 0x5a49_5031; // "ZIP1"
/// A keyboard selection of the icon (Enter or Space on it).
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

const MENU_OPEN: usize = 1;
const MENU_QUIT: usize = 2;
const MENU_STOP_SHARING: usize = 3;
const MENU_CLOSE_CARDS: usize = 4;
const MENU_SHOW_ARRIVED: usize = 5;
const MENU_REQUEST: usize = 6;
const MENU_CLOSE_REQUEST: usize = 7;
const MENU_SHOW_SHARE: usize = 8;
const MENU_EVERYONE: usize = 10;
const MENU_MINE: usize = 11;
const MENU_OFF: usize = 12;

/// Something for the UI thread to do.
pub enum Action {
    // Boxed: an event is far bigger than the other actions.
    Engine(Box<Event>),
    Show,
    Stage(Vec<PathBuf>),
    Notice(NoticeKind),
    Quit,
}

struct Queue {
    slint: bool,
    items: VecDeque<Action>,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { slint: false, items: VecDeque::new() });
static HOST: AtomicIsize = AtomicIsize::new(0);
/// What the last notification was about, for when it's clicked.
static LAST_NOTICE: Mutex<Option<NoticeKind>> = Mutex::new(None);

thread_local! {
    static CTRL: RefCell<Option<Rc<Controller>>> = const { RefCell::new(None) };
    static QUITTING: Cell<bool> = const { Cell::new(false) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static TIP: RefCell<String> = const { RefCell::new(String::new()) };
    static AWAKE: Cell<bool> = const { Cell::new(false) };
    static TASKBAR: RefCell<Option<ITaskbarList3>> = const { RefCell::new(None) };
}

fn host() -> HWND {
    HWND(HOST.load(Ordering::Acquire) as *mut _)
}

/// Hands `a` to the UI thread. Callable from any thread.
pub fn post(a: Action) {
    let mut q = QUEUE.lock().unwrap();
    if q.slint {
        drop(q);
        let _ = slint::invoke_from_event_loop(move || run(a));
    } else {
        q.items.push_back(a);
        drop(q);
        unsafe {
            let _ = PostMessageW(Some(host()), WM_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

pub(crate) fn with_ctrl(f: impl FnOnce(&Rc<Controller>)) {
    let c = CTRL.with(|c| c.borrow().clone());
    if let Some(c) = c {
        f(&c);
    }
}

fn with_ctrl_has_ui() -> bool {
    CTRL.with(|c| c.borrow().as_ref().is_some_and(|c| c.has_ui()))
}

fn run(a: Action) {
    match a {
        Action::Engine(e) => with_ctrl(|c| c.handle(*e)),
        Action::Show => with_ctrl(|c| c.open()),
        Action::Stage(paths) => with_ctrl(|c| c.stage(paths)),
        Action::Notice(k) => with_ctrl(|c| c.notice_clicked(k)),
        Action::Quit => quit_now(),
    }
}

fn quit_now() {
    QUITTING.with(|q| q.set(true));
    if QUEUE.lock().unwrap().slint {
        let _ = slint::quit_event_loop();
    } else {
        unsafe { PostQuitMessage(0) };
    }
}

// ---- the tray icon --------------------------------------------------------------------------

fn icon(large: bool) -> HICON {
    unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        // MAKEINTRESOURCE(1): the app icon, by its resource number.
        #[allow(clippy::manual_dangling_ptr)]
        let id = PCWSTR(1 as *const u16);
        LoadIconMetric(Some(module.into()), id, if large { LIM_LARGE } else { LIM_SMALL }).unwrap_or_default()
    }
}

fn tray_data() -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: host(), uID: TRAY_ID, ..Default::default() }
}

fn add_tray() {
    let mut d = tray_data();
    d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    d.uCallbackMessage = WM_TRAY;
    d.hIcon = icon(false);
    TIP.with(|t| {
        let t = t.borrow();
        util::fill(&mut d.szTip, if t.is_empty() { util::APP_NAME } else { t.as_str() });
    });
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &d);
        d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &d);
    }
}

pub fn remove_tray() {
    let d = tray_data();
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &d);
    }
}

/// A notification from the tray icon. Windows shows it as a toast.
pub fn notify(title: &str, body: &str, kind: NoticeKind) {
    {
        // A click says only that a notification from this icon was clicked, not which. With
        // another still up, a click could be on either, so it just opens Zipp (where both show).
        // Two about what arrived lead to the same place either way: Transfers.
        let mut last = LAST_NOTICE.lock().unwrap();
        *last = Some(match (last.take(), kind) {
            (None, k) => k,
            (Some(NoticeKind::Transfers), NoticeKind::Transfers) => NoticeKind::Transfers,
            (Some(NoticeKind::Share), NoticeKind::Share) => NoticeKind::Share,
            _ => NoticeKind::Info,
        });
    }
    let mut d = tray_data();
    d.uFlags = NIF_INFO;
    util::fill(&mut d.szInfoTitle, title);
    util::fill(&mut d.szInfo, body);
    d.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON;
    d.hBalloonIcon = icon(true);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
    }
}

fn tray_menu(x: i32, y: i32) {
    let mut mode = ReceiveMode::Everyone;
    let mut active = 0;
    let mut shared = None;
    let mut arrived = false;
    let mut request_card = false;
    let mut asking = None;
    with_ctrl(|c| {
        mode = c.engine().settings().receive_mode;
        active = c.active();
        shared = c.shared_title();
        arrived = c.has_arrival_cards();
        request_card = c.has_request_card();
        asking = c.waiting_request();
    });
    crate::shell::set_menu_theme(crate::shell::dark());
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let Ok(sub) = CreatePopupMenu() else { return };
        let item = |m: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
            let t = wide(text);
            let _ = AppendMenuW(m, flags, id, PCWSTR(t.as_ptr()));
        };
        item(sub, MF_STRING, MENU_EVERYONE, "Everyone");
        item(sub, MF_STRING, MENU_MINE, "My devices");
        item(sub, MF_STRING, MENU_OFF, "Nobody");
        // One of three: marked with a bullet, as Windows marks a choice, not a tick.
        let on = match mode {
            ReceiveMode::Everyone => MENU_EVERYONE,
            ReceiveMode::MineOnly => MENU_MINE,
            ReceiveMode::Off => MENU_OFF,
        };
        let _ = CheckMenuRadioItem(sub, MENU_EVERYONE as u32, MENU_OFF as u32, on as u32, MF_BYCOMMAND.0);
        item(menu, MF_STRING, MENU_OPEN, "Open Zipp");
        let _ = SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
        let t = wide("Receive from");
        let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(t.as_ptr()));
        if active > 0 {
            item(menu, MF_GRAYED, 0, &if active == 1 { "1 transfer in progress".to_owned() } else { format!("{active} transfers in progress") });
        }
        // A link keeps working with the window closed: this is where it can be stopped. The cards
        // in the corner never take the keyboard: from here (Win+B reaches it), what arrived opens
        // in the window, where the keyboard can act on it, and the cards close.
        // A request waiting for an answer: reviewed in the window, where the code is checked.
        if shared.is_some() || arrived || request_card || asking.is_some() {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        if let Some((_, from)) = &asking {
            item(menu, MF_STRING, MENU_REQUEST, &format!("Review the request from {from}…"));
        }
        // Each kind closes on its own: closing what arrived leaves a request still asking.
        if arrived {
            item(menu, MF_STRING, MENU_SHOW_ARRIVED, "Show what arrived");
            item(menu, MF_STRING, MENU_CLOSE_CARDS, "Close arrival cards");
        }
        if request_card {
            item(menu, MF_STRING, MENU_CLOSE_REQUEST, "Close the request card");
        }
        if shared.is_some() {
            item(menu, MF_STRING, MENU_SHOW_SHARE, "Show the shared link");
            item(menu, MF_STRING, MENU_STOP_SHARING, "Stop sharing the link");
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        item(menu, MF_STRING, MENU_QUIT, "Quit");
        // The menu closes when it loses focus only if its owner is the foreground window.
        let _ = SetForegroundWindow(host());
        let cmd = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON).0, x, y, host(), None);
        let _ = PostMessageW(Some(host()), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            MENU_OPEN => post(Action::Show),
            MENU_STOP_SHARING => with_ctrl(|c| c.stop_sharing()),
            MENU_CLOSE_CARDS => with_ctrl(|c| c.put_away_cards(false)),
            MENU_CLOSE_REQUEST => with_ctrl(|c| c.put_away_cards(true)),
            MENU_SHOW_ARRIVED => post(Action::Notice(NoticeKind::Transfers)),
            MENU_SHOW_SHARE => post(Action::Notice(NoticeKind::Share)),
            MENU_REQUEST => {
                if let Some((id, _)) = asking {
                    post(Action::Notice(NoticeKind::Request(id)));
                }
            }
            // With transfers under way, quitting stops them: it asks, and can wait for them.
            MENU_QUIT if active > 0 => match ask_quit(active) {
                Quit::Now => post(Action::Quit),
                Quit::WhenDone => with_ctrl(|c| c.quit_when_done()),
                Quit::No => {}
            },
            MENU_QUIT => post(Action::Quit),
            id @ (MENU_EVERYONE | MENU_MINE | MENU_OFF) => with_ctrl(|c| {
                c.set_receive_mode(match id {
                    MENU_MINE => ReceiveMode::MineOnly,
                    MENU_OFF => ReceiveMode::Off,
                    _ => ReceiveMode::Everyone,
                })
            }),
            _ => {}
        }
    }
}

enum Quit {
    Now,
    WhenDone,
    No,
}

/// Asks before quitting while transfers are under way: now (stopping them), once they've
/// finished, or not.
fn ask_quit(active: usize) -> Quit {
    use windows::Win32::UI::Controls::{TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDCBF_CANCEL_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TaskDialogIndirect};
    const LATER: i32 = 100;
    const NOW: i32 = 101;
    let title = wide("Zipp");
    let main = wide("Quit Zipp now?");
    let body = wide(&if active == 1 {
        "A transfer is still in progress. Quitting now stops it.".to_owned()
    } else {
        format!("{active} transfers are still in progress. Quitting now stops them.")
    });
    let later = wide(if active == 1 { "Quit when it's done" } else { "Quit when they're done" });
    let now = wide("Quit now");
    let buttons = [
        TASKDIALOG_BUTTON { nButtonID: LATER, pszButtonText: PCWSTR(later.as_ptr()) },
        TASKDIALOG_BUTTON { nButtonID: NOW, pszButtonText: PCWSTR(now.as_ptr()) },
    ];
    let config = TASKDIALOGCONFIG {
        cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        pszMainInstruction: PCWSTR(main.as_ptr()),
        pszContent: PCWSTR(body.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: LATER,
        ..Default::default()
    };
    let mut pressed = 0;
    if unsafe { TaskDialogIndirect(&config, Some(&mut pressed), None, None) }.is_err() {
        return Quit::No;
    }
    match pressed {
        NOW => Quit::Now,
        LATER => Quit::WhenDone,
        _ => Quit::No,
    }
}

// ---- commands from a second launch ----------------------------------------------------------

/// "show", "quit", or "send" followed by one path per line.
fn command(text: &str) {
    let mut lines = text.split('\n');
    match lines.next() {
        Some("quit") => {
            // If the app hasn't closed itself in a few seconds (the installer is waiting), end it.
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(5));
                crate::end_now(0);
            });
            post(Action::Quit);
        }
        Some("send") => post(Action::Stage(lines.filter(|l| !l.is_empty()).map(PathBuf::from).collect())),
        Some("show") => post(Action::Show),
        _ => {}
    }
}

/// Finds the running copy's window.
fn find_running() -> Option<HWND> {
    let class = wide(&util::window_class());
    let h = unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) }.ok()?;
    (!h.is_invalid()).then_some(h)
}

/// Sends a command to the running copy and returns its process ID. Waits up to `wait_ms` for its
/// window, for a copy that is still starting.
pub fn send(command: &str, wait_ms: u32) -> Option<u32> {
    let mut waited = 0;
    let h = loop {
        if let Some(h) = find_running() {
            break h;
        }
        if waited >= wait_ms {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        waited += 100;
    };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    if pid != 0 {
        // Lets it bring its window to the front: Windows allows that only to the app in use.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid);
        }
    }
    let bytes = command.as_bytes();
    let data = COPYDATASTRUCT { dwData: MAGIC, cbData: bytes.len() as u32, lpData: bytes.as_ptr() as *mut _ };
    let mut result = 0usize;
    unsafe {
        SendMessageTimeoutW(h, WM_COPYDATA, WPARAM(0), LPARAM(&data as *const _ as isize), SMTO_ABORTIFHUNG, 5000, Some(&mut result));
    }
    Some(pid)
}

// ---- the window procedure -------------------------------------------------------------------

fn lo(v: isize) -> u32 {
    (v as u32) & 0xffff
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_WAKE => {
            let items: Vec<Action> = QUEUE.lock().unwrap().items.drain(..).collect();
            for a in items {
                run(a);
            }
            LRESULT(0)
        }
        WM_TRAY => {
            match lo(lp.0) {
                NIN_SELECT | NIN_KEYSELECT => post(Action::Show),
                WM_CONTEXTMENU => {
                    let (x, y) = ((wp.0 & 0xffff) as i16 as i32, ((wp.0 >> 16) & 0xffff) as i16 as i32);
                    tray_menu(x, y);
                }
                // One clicked after it timed out (from the notification centre) has nothing kept for
                // it: it opens Zipp.
                NIN_BALLOONUSERCLICK => match LAST_NOTICE.lock().unwrap().take() {
                    Some(k) => post(Action::Notice(k)),
                    None => post(Action::Show),
                },
                NIN_BALLOONHIDE | NIN_BALLOONTIMEOUT => {
                    LAST_NOTICE.lock().unwrap().take();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_COPYDATA if lp.0 != 0 => {
            let data = unsafe { &*(lp.0 as *const COPYDATASTRUCT) };
            if data.dwData == MAGIC && !data.lpData.is_null() && data.cbData <= 1 << 20 {
                let bytes = unsafe { std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize) };
                command(&String::from_utf8_lossy(bytes));
                return LRESULT(1);
            }
            LRESULT(0)
        }
        WM_NETCHANGE => {
            // Addresses often change in bursts (IPv4, then IPv6, then the link-local one): act
            // once things settle.
            unsafe { SetTimer(Some(hwnd), NET_TIMER, 2500, None) };
            LRESULT(0)
        }
        WM_POWERBROADCAST if wp.0 as u32 == PBT_APMRESUMEAUTOMATIC => {
            unsafe { SetTimer(Some(hwnd), NET_TIMER, 2500, None) };
            LRESULT(1)
        }
        WM_TIMER if wp.0 == NET_TIMER => {
            unsafe {
                let _ = KillTimer(Some(hwnd), NET_TIMER);
            }
            with_ctrl(|c| c.network_changed());
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TRIM_TIMER => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TRIM_TIMER);
            }
            if !with_ctrl_has_ui() {
                zipp_ui::Shell::release_memory(&crate::shell::WinShell);
            }
            LRESULT(0)
        }
        WM_ENDSESSION if wp.0 != 0 => {
            // Signing out or shutting down: say goodbye on the network while there's still time.
            shutdown();
            crate::end_now(0);
        }
        m if m != 0 && m == TASKBAR_CREATED.with(|t| t.get()) => {
            // Explorer restarted: the tray is new and empty.
            add_tray();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Creates the hidden window and the tray icon. A top-level window (not message-only), so it
/// hears when Explorer restarts.
pub fn create() -> windows::core::Result<()> {
    let class = wide(&util::window_class());
    unsafe {
        TASKBAR_CREATED.with(|t| t.set(RegisterWindowMessageW(windows::core::w!("TaskbarCreated"))));
        let module = GetModuleHandleW(None)?;
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: module.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
        RegisterClassW(&wc);
        let title = wide(util::APP_NAME);
        let h = CreateWindowExW(WS_EX_TOOLWINDOW, PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr()), WS_POPUP, 0, 0, 0, 0, None, None, Some(module.into()), None)?;
        HOST.store(h.0 as isize, Ordering::Release);
    }
    add_tray();
    watch_network();
    Ok(())
}

/// Wakes the hidden window whenever an IP address appears or goes away.
fn watch_network() {
    use windows::Win32::NetworkManagement::IpHelper::{MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW, NotifyUnicastIpAddressChange};
    unsafe extern "system" fn changed(_: *const core::ffi::c_void, _: *const MIB_UNICASTIPADDRESS_ROW, _: MIB_NOTIFICATION_TYPE) {
        unsafe {
            let _ = PostMessageW(Some(host()), WM_NETCHANGE, WPARAM(0), LPARAM(0));
        }
    }
    let mut handle = windows::Win32::Foundation::HANDLE::default();
    // Kept for the life of the process; Windows drops it when the process ends.
    unsafe {
        let _ = NotifyUnicastIpAddressChange(windows::Win32::Networking::WinSock::AF_UNSPEC, Some(changed), None, false, &mut handle);
    }
}

/// Transfers moved: keep the PC awake while anything is in flight, and show progress on the
/// taskbar button and in the tray icon's tooltip.
pub fn activity(window: Option<HWND>, a: &zipp_ui::Activity) {
    use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
    let busy = a.active() > 0;
    if AWAKE.with(|w| w.replace(busy)) != busy {
        // Sleep would cut every connection. The screen may still turn off.
        unsafe { SetThreadExecutionState(if busy { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS }) };
    }

    let pct = a.fraction().map(|f| (f * 100.0).floor() as u32);
    // Everything that's going on is waiting for the network to come back.
    let stalled = busy && a.reconnecting == a.active();
    // Everything has gone across, and is being saved or waiting for word that it was: busy,
    // with no amount left to show.
    let finishing = busy && a.finishing == a.active();
    let what = match (a.sending, a.receiving) {
        // A dropped connection is the news, even beside others being saved.
        _ if finishing && a.reconnecting > 0 => "reconnecting to confirm".into(),
        _ if finishing && a.checking == a.active() => "checking whether it arrived".into(),
        _ if finishing => "finishing".into(),
        _ if stalled => "reconnecting".into(),
        (0, 0) => String::new(),
        (s, 0) => {
            if s == 1 {
                "sending".into()
            } else {
                format!("sending {s} transfers")
            }
        }
        (0, r) => {
            if r == 1 {
                "receiving".into()
            } else {
                format!("receiving {r} transfers")
            }
        }
        (s, r) => format!("{} transfers", s + r),
    };
    let tip = match (busy, pct) {
        (false, _) => String::new(),
        _ if finishing => format!("{} – {what}", util::APP_NAME),
        (true, Some(p)) => format!("{} – {what}, {p}%", util::APP_NAME),
        (true, None) => format!("{} – {what}", util::APP_NAME),
    };
    let changed = TIP.with(|t| {
        let mut t = t.borrow_mut();
        if *t != tip {
            *t = tip.clone();
            true
        } else {
            false
        }
    });
    if changed {
        let mut d = tray_data();
        d.uFlags = NIF_TIP | NIF_SHOWTIP;
        util::fill(&mut d.szTip, if tip.is_empty() { util::APP_NAME } else { &tip });
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
        }
    }

    if let Some(h) = window {
        TASKBAR.with(|tb| {
            let mut tb = tb.borrow_mut();
            if tb.is_none() {
                *tb = unsafe { windows::Win32::System::Com::CoCreateInstance(&TaskbarList, None, windows::Win32::System::Com::CLSCTX_INPROC_SERVER) }.ok();
            }
            let Some(tb) = tb.as_ref() else { return };
            unsafe {
                match (busy, a.fraction()) {
                    (false, _) => {
                        let _ = tb.SetProgressState(h, TBPF_NOPROGRESS);
                    }
                    // A full bar would look finished, and a paused full one stuck.
                    _ if finishing => {
                        let _ = tb.SetProgressState(h, TBPF_INDETERMINATE);
                    }
                    (true, Some(f)) => {
                        // Yellow while it waits to reconnect, as Windows shows a paused copy.
                        let _ = tb.SetProgressState(h, if stalled { TBPF_PAUSED } else { TBPF_NORMAL });
                        let _ = tb.SetProgressValue(h, (f * 1000.0) as u64, 1000);
                    }
                    // Waiting for an answer: nothing to show yet.
                    (true, None) => {
                        let _ = tb.SetProgressState(h, TBPF_NOPROGRESS);
                    }
                }
            }
        });
    }
}

pub fn hwnd() -> HWND {
    host()
}

/// Runs the app until it quits.
pub fn run_app(ctrl: Rc<Controller>, start: Option<Action>) {
    CTRL.with(|c| *c.borrow_mut() = Some(ctrl.clone()));
    if let Some(a) = start {
        run(a);
    }
    if !ctrl.has_ui() {
        // Started in the tray: once start-up settles, hand back the pages it used.
        unsafe { SetTimer(Some(host()), TRIM_TIMER, 4000, None) };
    }
    // Phase one: Win32 only, until something needs a window (Zipp's own, or a card for what's
    // arriving).
    let mut msg = MSG::default();
    while !ctrl.has_ui() && !QUITTING.with(|q| q.get()) {
        if !unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    if !QUITTING.with(|q| q.get()) {
        // Phase two: Slint's loop. From here on work arrives through invoke_from_event_loop;
        // anything queued in between is handed over first.
        let left: Vec<Action> = {
            let mut q = QUEUE.lock().unwrap();
            q.slint = true;
            q.items.drain(..).collect()
        };
        for a in left {
            run(a);
        }
        if !QUITTING.with(|q| q.get()) {
            let _ = slint::run_event_loop_until_quit();
        }
    }
    shutdown();
}

/// Stops the engine (cancelling transfers and leaving the network) and removes the tray icon.
fn shutdown() {
    remove_tray();
    let c = CTRL.with(|c| c.borrow_mut().take());
    if let Some(c) = c {
        c.close_window();
        // The engine stops when the last reference goes.
        drop(c);
    }
}
