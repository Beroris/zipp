//! Renders the window's pages with made-up devices and transfers to PNG files, the way the
//! software renderer draws them, for looking at the design without running Zipp.
//!
//! `cargo run -p zipp-ui --example shots -- <folder> [scale] [light]`

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, Model, ModelRc, PhysicalSize, SharedString, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use zipp_ui::*;

/// Hands out the main window first, then a fresh window for each card, kept for rendering.
struct Shots {
    main: Rc<MinimalSoftwareWindow>,
    given: std::cell::Cell<bool>,
    cards: Rc<std::cell::RefCell<Vec<Rc<MinimalSoftwareWindow>>>>,
}

impl Platform for Shots {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        if !self.given.replace(true) {
            return Ok(self.main.clone());
        }
        let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        self.cards.borrow_mut().push(w.clone());
        Ok(w)
    }
}

fn s(v: &str) -> SharedString {
    v.into()
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn device(id: &str, name: &str, kind: i32, online: bool, trusted: bool, detail: &str) -> DeviceRow {
    DeviceRow {
        id: s(id),
        name: s(name),
        kind,
        online,
        trusted,
        reachable: online || trusted,
        detail: s(detail),
        short_id: s("K3QD-9TXA"),
        status: s(""),
        sending: false,
        progress: -1.0,
        transfer: -1,
        result: 0,
        waiting: false,
    }
}

fn transfer(id: i32, incoming: bool, title: &str, peer: &str, state: i32, progress: f32, status: &str) -> TransferRow {
    TransferRow {
        id,
        incoming,
        title: s(title),
        peer: s(peer),
        progress,
        size: s("3 files · 2.4 GB"),
        moved: s("1.5 GB of 2.4 GB"),
        rate: s("48.2 MB/s"),
        left: s("about 20 seconds left"),
        reconnecting: false,
        status: s(status),
        doing: s(if incoming { "Receiving" } else { "Sending" }),
        note: s(""),
        phase: 0,
        state,
        can_cancel: state < 2,
        stop: s("Cancel"),
        // As the controller allows: only what was sent from here can be sent again.
        can_retry: state == 3 && !incoming,
        again: 0,
        can_open: state == 2 && incoming,
        can_reveal: state == 2 && incoming,
        can_copy: state == 2 && incoming,
    }
}

fn history(index: i32, title: &str, peer: &str, when: &str, ok: bool, incoming: bool) -> HistoryRow {
    HistoryRow {
        index,
        title: s(title),
        peer: s(&if incoming { format!("From {peer}") } else { format!("To {peer}") }),
        // Kept on one line where the line wraps, as the app does.
        when: s(&when.replace(' ', " ")),
        detail: s(if ok { "1 file · 2.1 GB" } else { "Couldn't save it: another app is using it" }),
        size: s("1 file · 2.1 GB"),
        ok,
        incoming,
        can_open: ok && incoming,
        can_reveal: ok && incoming,
        can_copy: ok && incoming,
        unsure: false,
        act: 0,
        busy: false,
        button: s("Open"),
        stop: s(""),
        under_way: -1,
    }
}

fn fill(win: &MainWindow) {
    let app = win.global::<App>();
    app.set_devices(model(vec![
        // In the order the app gives them: your own first, then online first, then by name.
        device("c", "Living room PC", 1, true, true, "192.168.1.40"),
        device("b", "iPhone", 3, false, true, "Last seen at 192.168.1.158"),
        device("a", "Sean's MacBook Pro", 2, true, false, "192.168.1.151"),
    ]));
    app.set_online_count(2);
    app.set_device_name(s("Main PC"));
    app.set_device_short_id(s("XLWP-QPFB"));
    app.set_device_kind(1);
    app.set_device_address(s("192.168.1.20:53317"));
    app.set_status_line(s("From everyone"));
    app.set_transfers(model(vec![
        transfer(1, true, "Holiday photos", "From iPhone", 1, 0.62, "48.2 MB/s · about 20 seconds left"),
        transfer(2, false, "Project.zip", "To Sean's MacBook Pro", 0, 0.0, "Waiting for Sean's MacBook Pro to accept"),
        transfer(3, true, "Invoice.pdf", "From Living room PC", 2, 1.0, "Done · 220 KB"),
        transfer(4, false, "Screen recording.mp4", "To Sean's MacBook Pro", 3, 0.3, "The other device stopped answering"),
    ]));
    app.set_active_count(2);
    app.set_history(model(vec![
        history(0, "Holiday photos", "iPhone", "Today 09:12", true, true),
        history(1, "Invoice.pdf", "Living room PC", "Today 08:40", true, false),
        history(2, "Screen recording.mp4", "Sean's MacBook Pro", "Yesterday", false, true),
        history(3, "notes.txt", "iPhone", "Mon", true, true),
    ]));
    // Each list's one Tab stop, as the controller sets it: its first line.
    app.set_tab_device(s("c"));
    app.set_tab_transfer(3);
    app.set_tab_history(0);
    app.set_set_name(s("Main PC"));
    app.set_set_download_dir(s("C:\\Users\\you\\Downloads"));
    app.set_set_visible(true);
    app.set_set_keep_history(true);
    app.set_set_close_to_tray(true);
    app.set_set_notifications(true);
    app.set_version(s("1.0.0"));
    app.set_report_note(zipp_core::report::hint("1.0.0", "Windows 11 (build 26200)").into());
}

fn render(win: &Rc<MinimalSoftwareWindow>, size: PhysicalSize, out: &Path) {
    win.set_size(size);
    let (w, h) = (size.width as usize, size.height as usize);
    let mut buf = vec![PremultipliedRgbaColor::default(); w * h];
    // A few frames, as the event loop would run them, so what the view works out after a layout
    // (its `changed` handlers) has settled.
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
        win.request_redraw();
        win.draw_if_needed(|r| {
            r.render(&mut buf, w);
        });
    }
    let mut img = image::RgbaImage::new(size.width, size.height);
    for (p, c) in img.pixels_mut().zip(buf.iter()) {
        *p = image::Rgba([c.red, c.green, c.blue, 255]);
    }
    img.save(out).expect("save the picture");
    println!("{}", out.display());
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().unwrap_or_else(|| "shots".into()));
    let scale: f32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(1.0);
    let light = args.next().as_deref() == Some("light");
    std::fs::create_dir_all(&dir).expect("make the folder");

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let cards = Rc::new(std::cell::RefCell::new(Vec::new()));
    slint::platform::set_platform(Box::new(Shots { main: window.clone(), given: Default::default(), cards: cards.clone() })).expect("set the platform");
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });

    let win = MainWindow::new().expect("make the window");
    let theme = win.global::<Theme>();
    theme.set_dark(!light);
    theme.set_motion(false);
    fill(&win);
    win.show().expect("show");

    let size = PhysicalSize::new((820.0 * scale) as u32, (600.0 * scale) as u32);
    let tag = if light { "light" } else { "dark" };
    let app = win.global::<App>();
    let weak = win.as_weak();
    app.on_navigate(move |page| {
        if let Some(w) = weak.upgrade() {
            w.global::<App>().set_page(page);
        }
    });
    // Files copied, until the right-clicked menu below, which shows "Copied files" dimmed.
    let copied = std::rc::Rc::new(std::cell::Cell::new(true));
    {
        let copied = copied.clone();
        app.on_clipboard_has_files(move || copied.get());
    }
    for (page, name) in [(0, "send"), (1, "transfers"), (2, "history"), (3, "settings")] {
        app.set_page(page);
        render(&window, size, &dir.join(format!("{name}-{tag}@{scale}x.png")));
    }
    // The last moment of two: one all here and being put in place (too late to cancel), one
    // all sent with no word back yet.
    {
        let end = |id, incoming, title: &str, peer: &str, doing: &str, status: &str, can_cancel| TransferRow {
            doing: s(doing),
            note: s(if incoming { "All here · too late to cancel" } else if can_cancel { "All sent · no word back yet" } else { "All sent · too late to cancel" }),
            phase: if can_cancel { 2 } else { 1 },
            can_cancel,
            stop: s(if can_cancel { "Stop waiting" } else { "Cancel" }),
            moved: s("2.4 GB of 2.4 GB"),
            rate: s(""),
            left: s(""),
            ..transfer(id, incoming, title, peer, 1, 1.0, status)
        };
        let before = app.get_transfers();
        app.set_page(1);
        app.set_transfers(model(vec![
            end(1, true, "Holiday photos", "From iPhone", "Saving…", "2.4 GB · Saving…", false),
            end(2, false, "Project.zip", "To Sean's MacBook Pro", "Waiting for Sean's MacBook Pro to confirm…", "2.4 GB · Waiting for Sean's MacBook Pro to confirm…", true),
            before.row_data(2).unwrap(),
        ]));
        render(&window, size, &dir.join(format!("transfers-saving-{tag}@{scale}x.png")));
        // The line dropped mid-way: reaching it again, with how far it got.
        app.set_transfers(model(vec![
            TransferRow { reconnecting: true, rate: s(""), left: s(""), ..transfer(5, false, "Slides.pptx", "To Desk PC", 1, 0.62, "Reconnecting…") },
            before.row_data(0).unwrap(),
            before.row_data(2).unwrap(),
        ]));
        render(&window, size, &dir.join(format!("transfers-reconnecting-{tag}@{scale}x.png")));
        // All sent, and still not confirmed after a minute: still being saved over there (it says
        // so), reaching it again after the line dropped, and asking again whether it arrived.
        let says = |row: TransferRow, doing: &str, note: &str| TransferRow { doing: s(doing), note: s(note), ..row };
        app.set_transfers(model(vec![
            says(TransferRow { phase: 3, ..end(4, false, "Backup.7z", "To Desk PC", "", "All sent · Desk PC is still saving it", true) }, "Saving on Desk PC…", "All sent · taking longer than usual"),
            says(TransferRow { reconnecting: true, ..end(2, false, "Project.zip", "To Sean's MacBook Pro", "", "All sent · reconnecting to confirm…", true) }, "Reconnecting to confirm…", "All sent · the connection dropped"),
            says(TransferRow { state: 0, reconnecting: true, stop: s("Stop checking"), ..end(3, false, "Budget.xlsx", "To Living room PC", "", "All sent · checking with Living room PC…", true) }, "Checking with Living room PC…", "All sent · no confirmation came back"),
        ]));
        app.set_active_count(3);
        render(&window, size, &dir.join(format!("transfers-reconfirm-{tag}@{scale}x.png")));
        // Shown from its line in History ("Show in Transfers"): brought into view and picked out
        // for a moment.
        app.set_show_transfer(3);
        render(&window, size, &dir.join(format!("transfers-shown-{tag}@{scale}x.png")));
        app.set_show_transfer(-1);
        // The same from the keyboard: once the card is in view, the keyboard goes to its button,
        // or, with nothing on it to press, to the card itself.
        for (id, name) in [(3, "keys"), (5, "held")] {
            if id == 5 {
                app.set_transfers(model(vec![end(5, false, "Report.pdf", "To Desk PC", "Waiting for Desk PC to confirm…", "All sent · waiting to hear", false)]));
                app.set_active_count(1);
            }
            app.set_show_keyed(true);
            app.set_show_transfer(id);
            render(&window, size, &dir.join(format!("transfers-shown-{name}-{tag}@{scale}x.png")));
            std::thread::sleep(std::time::Duration::from_millis(80));
            render(&window, size, &dir.join(format!("transfers-shown-{name}-{tag}@{scale}x.png")));
            app.set_show_transfer(-1);
        }
        app.set_active_count(2);
        app.set_transfers(before);
    }

    // Files waiting for a device.
    app.set_page(0);
    app.set_staged_count(3);
    app.set_staged_title(s("128 files · 12.4 MB"));
    let line = |name: &str, folder: bool, detail: &str| StagedLine { name: s(name), folder, detail: s(detail) };
    app.set_staged_items(model(vec![
        line("Quarterly report, final version for the board.pdf", false, "1.2 MB"),
        line("Budget.xlsx", false, "48 KB"),
        line("Photos", true, "126 files · 11.1 MB"),
    ]));
    render(&window, size, &dir.join(format!("staged-{tag}@{scale}x.png")));
    // A click on what's waiting lists it, to take one out or add more; another hides it.
    {
        use slint::LogicalPosition;
        use slint::platform::PointerEventButton::Left;
        let click = |x: f32, y: f32| {
            let position = LogicalPosition::new(x, y);
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button: Left });
            window.dispatch_event(WindowEvent::PointerReleased { position, button: Left });
        };
        click(340.0, 133.0);
        render(&window, size, &dir.join(format!("staged-open-{tag}@{scale}x.png")));
        click(340.0, 133.0);
        window.dispatch_event(WindowEvent::PointerExited);
    }
    // Sent to one device, on its way to another: each says how it's going, and the same files
    // can go to a third before Done.
    app.set_staged_sent(s("Sent to 1 of 3 · 1 sending · 1 failed"));
    app.set_staged_going(true);
    let mut devices: Vec<DeviceRow> = app.get_devices().iter().collect();
    devices[0].status = s("Sent");
    devices[0].result = 1;
    devices[1].status = s("Didn't send · The other device stopped answering");
    devices[1].result = 2;
    devices[2].status = s("Sending · 42%");
    devices[2].sending = true;
    devices[2].progress = 0.42;
    devices[2].transfer = 2;
    app.set_devices(model(devices.clone()));
    render(&window, size, &dir.join(format!("staged-sent-{tag}@{scale}x.png")));
    // Both there: the tick.
    app.set_staged_sent(s("Sent to 2 devices"));
    app.set_staged_going(false);
    app.set_staged_done(true);
    devices[1].status = s("");
    devices[1].result = 0;
    devices[2].status = s("Sent");
    devices[2].sending = false;
    devices[2].progress = -1.0;
    devices[2].result = 1;
    app.set_devices(model(devices));
    render(&window, size, &dir.join(format!("staged-done-{tag}@{scale}x.png")));
    app.set_staged_sent(s(""));
    app.set_staged_done(false);
    fill(&win);
    // A problem: a warning sign, and it wraps rather than being cut short.
    app.set_toast_problem(true);
    app.set_toast(s("Desk PC is removed for now, but your device list couldn't be saved (another app is using it), so it will be back when Zipp restarts."));
    app.set_toast_action(s("Try again"));
    render(&window, size, &dir.join(format!("toast-problem-{tag}@{scale}x.png")));
    app.set_toast(s(""));
    app.set_toast_action(s(""));
    app.set_toast_problem(false);
    app.set_staged_count(0);

    // What to send to a device: a click on its line opens the menu under "Send"; a right-click
    // opens it where the pointer is. A click on the page's title closes it.
    {
        use slint::LogicalPosition;
        use slint::platform::PointerEventButton;
        let click = |x: f32, y: f32, button: PointerEventButton| {
            let position = LogicalPosition::new(x, y);
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        render(&window, size, &dir.join(format!("send-{tag}@{scale}x.png")));
        // The first device's line, below the "My devices" heading.
        click(420.0, 146.0, PointerEventButton::Left);
        render(&window, size, &dir.join(format!("send-menu-{tag}@{scale}x.png")));
        click(240.0, 44.0, PointerEventButton::Left);
        // The third (not one of yours), right-clicked, with nothing copied.
        copied.set(false);
        click(330.0, 300.0, PointerEventButton::Right);
        render(&window, size, &dir.join(format!("send-context-{tag}@{scale}x.png")));
        // The arrow keys move through it (the focus goes with them): Down twice is the second item.
        window.dispatch_event(WindowEvent::PointerExited);
        for _ in 0..2 {
            window.dispatch_event(WindowEvent::KeyPressed { text: slint::platform::Key::DownArrow.into() });
            window.dispatch_event(WindowEvent::KeyReleased { text: slint::platform::Key::DownArrow.into() });
        }
        render(&window, size, &dir.join(format!("send-context-keys-{tag}@{scale}x.png")));
        window.dispatch_event(WindowEvent::KeyPressed { text: slint::platform::Key::Escape.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: slint::platform::Key::Escape.into() });
        render(&window, size, &dir.join(format!("send-context-closed-{tag}@{scale}x.png")));
        click(240.0, 44.0, PointerEventButton::Left);
        window.dispatch_event(WindowEvent::PointerExited);
        // Who may send, from the foot of the sidebar: its menu, then the arrow keys in it.
        click(100.0, 569.0, PointerEventButton::Left);
        render(&window, size, &dir.join(format!("receive-menu-{tag}@{scale}x.png")));
        window.dispatch_event(WindowEvent::PointerExited);
        for _ in 0..2 {
            window.dispatch_event(WindowEvent::KeyPressed { text: slint::platform::Key::DownArrow.into() });
            window.dispatch_event(WindowEvent::KeyReleased { text: slint::platform::Key::DownArrow.into() });
        }
        render(&window, size, &dir.join(format!("receive-menu-keys-{tag}@{scale}x.png")));
        window.dispatch_event(WindowEvent::KeyPressed { text: slint::platform::Key::Escape.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: slint::platform::Key::Escape.into() });
    }

    // Shared as a link, the dialog closed: it goes on, with a way to stop.
    app.set_sharing(true);
    app.set_share_title(s("Sharing 3 files"));
    app.set_share_detail(s("12.4 MB · 1 download"));
    render(&window, size, &dir.join(format!("sharing-{tag}@{scale}x.png")));
    app.set_sharing(false);

    // A finished transfer's menu, right-clicked; and a history line's.
    {
        use slint::LogicalPosition;
        use slint::platform::PointerEventButton;
        let click = |x: f32, y: f32, button: PointerEventButton| {
            let position = LogicalPosition::new(x, y);
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        app.set_page(1);
        click(400.0, 421.0, PointerEventButton::Right);
        render(&window, size, &dir.join(format!("transfers-menu-{tag}@{scale}x.png")));
        click(240.0, 44.0, PointerEventButton::Left);
        app.set_page(2);
        click(400.0, 123.0, PointerEventButton::Right);
        render(&window, size, &dir.join(format!("history-menu-{tag}@{scale}x.png")));
        click(240.0, 44.0, PointerEventButton::Left);
        // A send that may have arrived can be asked about; one that failed can be sent again.
        let before = app.get_history();
        let unsure = HistoryRow { detail: s("Not confirmed, so it may have arrived"), ok: false, unsure: true, act: 1, button: s("Check"), ..history(0, "Project.zip", "Desk PC", "Today 09:40", true, false) };
        // Being asked about, and one being sent again (what becomes of it takes the line's place).
        let busy = HistoryRow { detail: s("Checking with Living room PC…"), ok: false, unsure: true, act: 1, button: s("Stop checking"), stop: s("Stop checking"), under_way: 7, ..history(2, "Report.pdf", "Living room PC", "Today 09:21", true, false) };
        let failed = HistoryRow { detail: s("Desk PC declined it"), act: 3, button: s("Try again"), ..history(1, "Budget.xlsx", "Desk PC", "Today 09:02", false, false) };
        let again = HistoryRow { detail: s("Sending again…"), ok: false, act: 2, button: s("Cancel"), stop: s("Cancel sending"), under_way: 8, ..history(3, "Slides.pptx", "Desk PC", "Today 08:51", true, false) };
        app.set_history(model(vec![unsure, busy, failed, again, before.row_data(1).unwrap(), before.row_data(2).unwrap()]));
        render(&window, size, &dir.join(format!("history-unsure-{tag}@{scale}x.png")));
        click(400.0, 123.0, PointerEventButton::Right);
        render(&window, size, &dir.join(format!("history-check-{tag}@{scale}x.png")));
        // A request coming in while a menu is open: the menu closes, so nothing sits over it.
        app.set_requests(model(vec![RequestRow {
            id: 9,
            peer: s("Sean's MacBook Pro"),
            peer_short_id: s("K3QD-9TXA"),
            trusted: false,
            title: s("Holiday.mov"),
            detail: s("wants to send you a file · 2.0 GB"),
            items: model(vec![RequestLine { name: s("Holiday.mov"), folder: false, detail: s("2.0 GB") }]),
            more: 0,
            code: s("4829 1307"),
            code_a: s("4829"),
            code_b: s("1307"),
        }]));
        render(&window, size, &dir.join(format!("request-over-menu-{tag}@{scale}x.png")));
        app.set_requests(model(vec![]));
        render(&window, size, &dir.join(format!("request-over-menu-after-{tag}@{scale}x.png")));
        // The menu of one being checked: Stop checking, and the arrow keys stay on it.
        click(400.0, 200.0, PointerEventButton::Right);
        render(&window, size, &dir.join(format!("history-busy-menu-{tag}@{scale}x.png")));
        for k in [slint::platform::Key::DownArrow, slint::platform::Key::DownArrow] {
            window.dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            window.dispatch_event(WindowEvent::KeyReleased { text: k.into() });
        }
        render(&window, size, &dir.join(format!("history-busy-menu-keys-{tag}@{scale}x.png")));
        window.dispatch_event(WindowEvent::KeyPressed { text: slint::platform::Key::Escape.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: slint::platform::Key::Escape.into() });
        app.set_history(before);
        // A click picks a line out, as in a Windows list (a double-click opens it).
        click(400.0, 181.0, PointerEventButton::Left);
        window.dispatch_event(WindowEvent::PointerExited);
        render(&window, size, &dir.join(format!("history-selected-{tag}@{scale}x.png")));
        app.set_page(0);
    }

    // Nothing found yet.
    app.set_devices(model(vec![]));
    app.set_online_count(0);
    render(&window, size, &dir.join(format!("empty-{tag}@{scale}x.png")));
    // Files waiting and no device to send them to: the link is the way on.
    app.set_staged_count(2);
    app.set_staged_title(s("2 files · 1.3 MB"));
    app.set_staged_items(model(vec![
        StagedLine { name: s("Quarterly report.pdf"), folder: false, detail: s("1.2 MB") },
        StagedLine { name: s("Budget.xlsx"), folder: false, detail: s("48 KB") },
    ]));
    render(&window, size, &dir.join(format!("empty-staged-{tag}@{scale}x.png")));
    // The same at the smallest size: Share as a link keeps its words, being the only way on.
    let least = PhysicalSize::new((520.0 * scale) as u32, (460.0 * scale) as u32);
    render(&window, least, &dir.join(format!("smallest-empty-staged-{tag}@{scale}x.png")));
    app.set_staged_count(0);
    render(&window, least, &dir.join(format!("smallest-empty-{tag}@{scale}x.png")));
    fill(&win);

    // Someone asking to send.
    app.set_requests(model(vec![RequestRow {
        id: 1,
        peer: s("Sean's MacBook Pro"),
        peer_short_id: s("K3QD-9TXA"),
        trusted: false,
        // As the controller words a request: who's sending as the heading, then how many and
        // how much, and the names in the list under it.
        title: s("3 items"),
        detail: s("wants to send you 3 items · 2.1 GB"),
        items: model(vec![
            RequestLine { name: s("Holiday.mov"), folder: false, detail: s("2.0 GB") },
            RequestLine { name: s("Notes"), folder: true, detail: s("14 files · 3.1 MB") },
            RequestLine { name: s("Budget.xlsx"), folder: false, detail: s("48 KB") },
        ]),
        more: 0,
        code: s("4829 1307"),
        code_a: s("4829"),
        code_b: s("1307"),
    }]));
    render(&window, size, &dir.join(format!("request-{tag}@{scale}x.png")));
    // Tab round the sheet: four presses go switch, Decline, Accept, then back to the switch;
    // Shift+Tab from there goes to Accept. Neither may leave the sheet.
    // (winit sends Shift+Tab as Tab with Shift held, so that's what this sends.)
    let key = |k: slint::platform::Key, shift: bool| {
        use slint::platform::Key::Shift;
        if shift {
            window.dispatch_event(WindowEvent::KeyPressed { text: Shift.into() });
        }
        window.dispatch_event(WindowEvent::KeyPressed { text: k.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: k.into() });
        if shift {
            window.dispatch_event(WindowEvent::KeyReleased { text: Shift.into() });
        }
    };
    for n in 1..=4 {
        key(slint::platform::Key::Tab, false);
        render(&window, size, &dir.join(format!("request-tab{n}-{tag}@{scale}x.png")));
    }
    key(slint::platform::Key::Tab, true);
    render(&window, size, &dir.join(format!("request-backtab-{tag}@{scale}x.png")));
    render(&window, PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32), &dir.join(format!("request-narrow-{tag}@{scale}x.png")));
    // From a Zipp too old to make a code: no code and no "Add to my devices", at both sizes.
    let coded = app.get_requests();
    let mut old = coded.row_data(0).expect("a request");
    (old.code, old.code_a, old.code_b) = (s(""), s(""), s(""));
    app.set_requests(model(vec![old]));
    render(&window, size, &dir.join(format!("request-old-{tag}@{scale}x.png")));
    render(&window, PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32), &dir.join(format!("request-old-narrow-{tag}@{scale}x.png")));
    app.set_requests(coded);
    // The arrow keys scroll the list from wherever the focus is: with more than fit, two rows
    // down moves it on two names.
    let three = app.get_requests();
    let mut many = three.row_data(0).expect("a request");
    many.id = 4;
    many.title = s("8 files");
    many.detail = s("wants to send you 8 files · 140 MB");
    many.items = model((1..=8).map(|n| RequestLine { name: s(&format!("Scan {n:02}.pdf")), folder: false, detail: s("17.5 MB") }).collect());
    app.set_requests(model(vec![many]));
    render(&window, PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32), &dir.join(format!("request-narrow-many-{tag}@{scale}x.png")));
    key(slint::platform::Key::DownArrow, false);
    key(slint::platform::Key::DownArrow, false);
    render(&window, PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32), &dir.join(format!("request-narrow-scrolled-{tag}@{scale}x.png")));
    app.set_requests(three);
    let mut long = app.get_requests().row_data(0).expect("a request");
    long.id = 2;
    long.title = s("3 items");
    long.items = model(vec![
        RequestLine { name: s("Family holiday in Portugal, summer 2026 (edited final version).mov"), folder: false, detail: s("2.0 GB") },
        RequestLine { name: s("Notes"), folder: true, detail: s("14 files · 3.1 MB") },
        RequestLine { name: s("Budget.xlsx"), folder: false, detail: s("48 KB") },
    ]);
    app.set_requests(model(vec![long.clone()]));
    render(&window, PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32), &dir.join(format!("request-long-{tag}@{scale}x.png")));
    render(&window, size, &dir.join(format!("request-long-wide-{tag}@{scale}x.png")));
    // One file: named once, whole, in the list.
    long.id = 3;
    long.title = s("Family holiday in Portugal, summer 2026 (edited final version, with the drone shots).mov");
    long.detail = s("wants to send you a file · 2.1 GB");
    long.items = model(vec![RequestLine { name: long.title.clone(), folder: false, detail: s("2.1 GB") }]);
    app.set_requests(model(vec![long.clone()]));
    render(&window, size, &dir.join(format!("request-one-{tag}@{scale}x.png")));
    // A very long name: it wraps in the list, as long as it needs.
    long.id = 5;
    long.title = s("Family holiday in Portugal, summer 2026, the whole week from Lisbon down the coast to Lagos and back (edited final version, with the drone shots and the music).mov");
    long.items = model(vec![RequestLine { name: long.title.clone(), folder: false, detail: s("2.1 GB") }]);
    app.set_requests(model(vec![long.clone()]));
    render(&window, size, &dir.join(format!("request-one-long-{tag}@{scale}x.png")));
    app.set_requests(model(vec![]));
    // With the request gone the focus is back on the window: Tab reaches the page on show in the
    // sidebar, the one stop for all of them, and Down goes on to the next page and shows it.
    render(&window, size, &dir.join(format!("closed-{tag}@{scale}x.png")));
    key(slint::platform::Key::Tab, false);
    render(&window, size, &dir.join(format!("send-tab1-{tag}@{scale}x.png")));
    key(slint::platform::Key::DownArrow, false);
    render(&window, size, &dir.join(format!("send-arrow-{tag}@{scale}x.png")));
    assert_eq!(app.get_page(), 1, "Down in the sidebar didn't go on to Transfers");
    key(slint::platform::Key::Tab, false);
    render(&window, size, &dir.join(format!("send-tab2-{tag}@{scale}x.png")));
    app.set_page(0);
    render(&window, size, &dir.join(format!("closed-again-{tag}@{scale}x.png")));
    // From a control on the page, Ctrl+3 takes that control away; Ctrl+1 must still work after.
    for _ in 0..6 {
        key(slint::platform::Key::Tab, false);
    }
    render(&window, size, &dir.join(format!("page-focus-{tag}@{scale}x.png")));
    let ctrl = |c: &str| {
        use slint::platform::Key::Control;
        window.dispatch_event(WindowEvent::KeyPressed { text: Control.into() });
        window.dispatch_event(WindowEvent::KeyPressed { text: c.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: c.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: Control.into() });
    };
    ctrl("3");
    render(&window, size, &dir.join(format!("page-ctrl3-{tag}@{scale}x.png")));
    ctrl("1");
    render(&window, size, &dir.join(format!("page-ctrl1-{tag}@{scale}x.png")));
    // Enter on Show code opens the sheet; a second Enter must not reach the button behind it.
    let opened = std::rc::Rc::new(std::cell::Cell::new(0));
    let weak = win.as_weak();
    let count = opened.clone();
    app.on_open_code(move |_| {
        count.set(count.get() + 1);
        if let Some(w) = weak.upgrade() {
            w.global::<App>().set_code_open(true);
        }
    });
    // The page in the sidebar, who may send, refresh, then Show code.
    for _ in 0..4 {
        key(slint::platform::Key::Tab, false);
    }
    render(&window, size, &dir.join(format!("showcode-focus-{tag}@{scale}x.png")));
    key(slint::platform::Key::Return, false);
    render(&window, size, &dir.join(format!("showcode-open-{tag}@{scale}x.png")));
    key(slint::platform::Key::Return, false);
    render(&window, size, &dir.join(format!("showcode-enter2-{tag}@{scale}x.png")));
    assert_eq!(opened.get(), 1, "a second Enter reached the Show code button behind the sheet");
    // Nor do the page shortcuts reach behind it.
    ctrl("3");
    assert_eq!(app.get_page(), 0, "Ctrl+3 changed the page behind the sheet");
    app.set_code_open(false);
    render(&window, size, &dir.join(format!("showcode-closed-{tag}@{scale}x.png")));
    // A pasted Zipp code: its sheet takes the focus, so Escape cancels it straight away.
    let cancelled = std::rc::Rc::new(std::cell::Cell::new(false));
    let weak = win.as_weak();
    let flag = cancelled.clone();
    app.on_found_cancel(move || {
        flag.set(true);
        if let Some(w) = weak.upgrade() {
            w.global::<App>().set_found_open(false);
        }
    });
    app.set_found_name(s("Sean's MacBook Pro"));
    app.set_found_kind(2);
    app.set_found_detail(s("Mac · K3QD-9TXA"));
    app.set_found_open(true);
    render(&window, size, &dir.join(format!("found-{tag}@{scale}x.png")));
    // Sending once, with nothing waiting to go: files or a folder, picked from there.
    app.set_found_purpose(1);
    render(&window, size, &dir.join(format!("found-once-{tag}@{scale}x.png")));
    app.set_found_purpose(0);
    key(slint::platform::Key::Escape, false);
    assert!(cancelled.get(), "Escape didn't reach the Zipp code sheet");
    render(&window, size, &dir.join(format!("found-closed-{tag}@{scale}x.png")));

    // The other overlays keep the keyboard too: three Tabs in each, and none may reach the page.
    app.set_address_open(true);
    render(&window, size, &dir.join(format!("address-{tag}@{scale}x.png")));
    for n in 1..=3 {
        key(slint::platform::Key::Tab, false);
        render(&window, size, &dir.join(format!("address-tab{n}-{tag}@{scale}x.png")));
    }
    app.set_address_open(false);
    app.set_code_image(qr_image("zipp://pair/L7OR-NO4J/192.168.1.20:53317/5f0c2a9e"));
    app.set_code_left(s("Works once · expires in 4:12"));
    app.set_code_fraction(0.7);
    app.set_code_open(true);
    render(&window, size, &dir.join(format!("code-{tag}@{scale}x.png")));
    for n in 1..=4 {
        key(slint::platform::Key::Tab, false);
        render(&window, size, &dir.join(format!("code-tab{n}-{tag}@{scale}x.png")));
        if n == 1 {
            // The arrow keys change tab, and the focus ring goes with the one chosen.
            key(slint::platform::Key::RightArrow, false);
            render(&window, size, &dir.join(format!("code-arrow-{tag}@{scale}x.png")));
            key(slint::platform::Key::LeftArrow, false);
        }
    }
    render(&window, PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32), &dir.join(format!("code-narrow-{tag}@{scale}x.png")));
    // Receive once while receiving is off: no code, and why.
    app.set_code_tab(1);
    app.set_code_blocked(true);
    render(&window, size, &dir.join(format!("code-blocked-{tag}@{scale}x.png")));
    app.set_code_blocked(false);
    // Pairing off every network: no code, and why.
    app.set_code_tab(0);
    app.set_code_offline(true);
    render(&window, size, &dir.join(format!("code-offline-{tag}@{scale}x.png")));
    app.set_code_offline(false);
    app.set_code_tab(1);
    // Shared as a link, on a computer with two networks: which one it's on, and its menu.
    app.set_code_tab(2);
    app.set_sharing(true);
    app.set_share_title(s("Sharing 3 files"));
    app.set_share_detail(s("12.4 MB · no downloads yet"));
    app.set_share_url(s("http://192.168.1.20:53317/k3Jd9QpX"));
    app.set_share_image(qr_image("http://192.168.1.20:53317/k3Jd9QpX"));
    app.set_share_networks(model(vec![s("Wi-Fi · 192.168.1.20"), s("Tailscale · 100.101.2.3")]));
    app.set_share_network(0);
    render(&window, size, &dir.join(format!("code-share-{tag}@{scale}x.png")));
    for n in 1..=5 {
        key(slint::platform::Key::Tab, false);
        render(&window, size, &dir.join(format!("code-share-tab{n}-{tag}@{scale}x.png")));
    }
    // The network changed while it's on show: said under the tabs, in place of what it does.
    app.set_share_problem(s("The network changed, so this is a new link. Share it again."));
    render(&window, size, &dir.join(format!("code-share-moved-{tag}@{scale}x.png")));
    // Sharing other files didn't work, while this link still does: said so, whole.
    app.set_share_problem(s("Couldn't share that: Budget.xlsx can't be read. The link shared before still works."));
    app.set_share_retry(true);
    render(&window, size, &dir.join(format!("code-share-failed-{tag}@{scale}x.png")));
    app.set_share_problem(s(""));
    app.set_share_retry(false);
    app.set_sharing(false);
    // Nothing shared, the last try didn't work: why, and Try again.
    app.set_share_problem(s("Couldn't share that: Budget.xlsx can't be read"));
    app.set_share_retry(true);
    render(&window, size, &dir.join(format!("code-share-retry-{tag}@{scale}x.png")));
    app.set_share_problem(s(""));
    app.set_share_retry(false);
    app.set_share_networks(model(vec![]));
    app.set_code_tab(0);
    // A request arriving over the code sheet comes out on top and takes the keyboard from it.
    let over = RequestRow { id: 3, title: s("Holiday.mov"), items: model(vec![RequestLine { name: s("Holiday.mov"), folder: false, detail: s("2.1 GB") }]), ..long };
    app.set_requests(model(vec![over]));
    render(&window, size, &dir.join(format!("code-request-{tag}@{scale}x.png")));
    for n in 1..=3 {
        key(slint::platform::Key::Tab, false);
        render(&window, size, &dir.join(format!("code-request-tab{n}-{tag}@{scale}x.png")));
    }
    app.set_requests(model(vec![]));
    app.set_code_open(false);

    // A small window: the sidebar keeps its names.
    let small = PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32);
    render(&window, small, &dir.join(format!("narrow-{tag}@{scale}x.png")));
    app.set_page(3);
    render(&window, small, &dir.join(format!("narrow-settings-{tag}@{scale}x.png")));
    app.set_page(0);
    // The smallest the app allows (half a 1366-pixel screen at 125%): the sidebar folds to icons.
    let least = PhysicalSize::new((520.0 * scale) as u32, (460.0 * scale) as u32);
    for (page, name) in [(0, "send"), (1, "transfers"), (2, "history"), (3, "settings")] {
        app.set_page(page);
        render(&window, least, &dir.join(format!("smallest-{name}-{tag}@{scale}x.png")));
    }
    // Tab through Settings there: the page scrolls to keep the control with the keyboard in view.
    for n in 1..=12 {
        key(slint::platform::Key::Tab, false);
        if n % 3 == 0 {
            render(&window, least, &dir.join(format!("smallest-settings-tab{n}-{tag}@{scale}x.png")));
        }
    }
    app.set_page(0);
    app.set_code_open(true);
    render(&window, least, &dir.join(format!("smallest-code-{tag}@{scale}x.png")));
    // Shared as a link on two networks, at the smallest size: the tallest the dialog gets.
    app.set_code_tab(2);
    app.set_sharing(true);
    app.set_share_networks(model(vec![s("Wi-Fi · 192.168.1.20"), s("Tailscale · 100.101.2.3")]));
    render(&window, least, &dir.join(format!("smallest-code-share-{tag}@{scale}x.png")));
    // Taller still: with what happened to it said over two lines.
    app.set_share_problem(s("Couldn't share that: Budget.xlsx can't be read. The link shared before still works."));
    app.set_share_retry(true);
    render(&window, least, &dir.join(format!("smallest-code-share-failed-{tag}@{scale}x.png")));
    app.set_share_problem(s(""));
    app.set_share_retry(false);
    // And nothing shared yet.
    app.set_sharing(false);
    render(&window, least, &dir.join(format!("smallest-code-share-none-{tag}@{scale}x.png")));
    app.set_sharing(true);
    // Closing the window (not kept in the notification area) would quit and stop the link:
    // asked first.
    app.set_code_open(false);
    app.set_quit_ask(true);
    render(&window, size, &dir.join(format!("quit-share-{tag}@{scale}x.png")));
    app.set_quit_ask(false);
    app.set_code_open(true);
    app.set_sharing(false);
    app.set_share_networks(model(vec![]));
    app.set_code_tab(0);
    app.set_code_open(false);
    // The folded sidebar from the keyboard: the page with the keyboard says what it is beside it,
    // as its tip does under the pointer.
    app.set_page(1);
    render(&window, least, &dir.join(format!("smallest-rail-tab-{tag}@{scale}x.png")));
    key(slint::platform::Key::Tab, false);
    render(&window, least, &dir.join(format!("smallest-rail-tab-{tag}@{scale}x.png")));
    // Up to the first page (the arrow keys go through the pages): its tip sits clear of the
    // page's title too.
    key(slint::platform::Key::UpArrow, false);
    render(&window, least, &dir.join(format!("smallest-rail-tab-first-{tag}@{scale}x.png")));
    app.set_page(0);

    // A photo that has arrived, as a card in the corner of the window.
    app.set_cards(model(vec![ArrivalRow {
        id: 7,
        from: s("iPhone"),
        title: s("IMG_2041.jpg"),
        detail: s(""),
        state: 1,
        heroes: model(vec![photo(1200, 900)]),
        place: s("Downloads"),
        ..Default::default()
    }]));
    render(&window, size, &dir.join(format!("arrived-{tag}@{scale}x.png")));
    // A message while it's there goes above it, clear of its buttons.
    app.set_toast(s("Copied. Paste it into a folder or another app."));
    render(&window, size, &dir.join(format!("arrived-toast-{tag}@{scale}x.png")));
    app.set_toast(s(""));

    // Two that have arrived: the earlier one shrinks to its header and buttons.
    let first = app.get_cards().row_data(0).expect("a card");
    let second = ArrivalRow { id: 8, title: s("IMG_2042.jpg"), ..first.clone() };
    app.set_cards(model(vec![first, second]));
    render(&window, size, &dir.join(format!("arrived-two-{tag}@{scale}x.png")));
    // Three at the smallest window, the oldest still arriving: only what fits shows.
    let original = app.get_cards().row_data(0).expect("a card");
    let done = ArrivalRow { keep: 1, ..app.get_cards().row_data(1).expect("a card") };
    let moving = ArrivalRow { id: 9, state: 0, keep: 0, title: s("Screen recording.mp4"), detail: s(""), progress: 0.4, percent: 40, moved: s("480 MB of 1.2 GB"), left: s("about 20 seconds left"), ..done.clone() };
    let newest = ArrivalRow { id: 10, title: s("IMG_2043.jpg"), ..done.clone() };
    app.set_cards(model(vec![moving.clone(), done.clone(), newest.clone()]));
    render(&window, small, &dir.join(format!("arrived-three-narrow-{tag}@{scale}x.png")));
    app.set_cards(model(vec![moving, done, newest]));
    render(&window, size, &dir.join(format!("arrived-three-{tag}@{scale}x.png")));
    app.set_cards(model(vec![original]));

    // The same, as Windows shows it: a card in a window of its own, in the corner of the screen.
    let card = CardWindow::new().expect("make a card");
    card.global::<Theme>().set_dark(!light);
    card.global::<Theme>().set_motion(false);
    // Windows can put what arrived on the clipboard.
    let arrived = ArrivalRow { can_copy: true, ..app.get_cards().row_data(0).expect("a card") };
    // First as it's still arriving, then finished: the height it asks for follows at once, with
    // no paint in between (the size of its window is set from it before it's drawn).
    card.set_a(ArrivalRow { state: 0, progress: 0.4, percent: 40, moved: s("1.2 MB of 3.1 MB"), heroes: model(vec![]), ..arrived.clone() });
    card.show().expect("show the card");
    let cw = cards.borrow().last().cloned().expect("the card's window");
    cw.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-arriving-{tag}@{scale}x.png")));
    // All of it there, being put in place: too late to cancel.
    card.set_a(ArrivalRow { state: 0, progress: 1.0, percent: 100, moved: s("3.1 MB"), left: s(""), finishing: true, heroes: model(vec![]), ..arrived.clone() });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-finishing-{tag}@{scale}x.png")));
    // Someone asks while the window is closed: the request as a card.
    card.set_a(ArrivalRow { state: 3, from: s("Sean's MacBook Pro"), title: s("Project files"), detail: s("24 files · 318 MB"), heroes: model(vec![]), ..arrived.clone() });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-asking-{tag}@{scale}x.png")));
    // It stopped part-way: what it was, and why.
    card.set_a(ArrivalRow { state: 2, title: s("Holiday photos"), status: s("Not enough space on this device"), heroes: model(vec![]), ..arrived.clone() });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-failed-{tag}@{scale}x.png")));
    // Several photos on their way, some here already.
    let tile = |ready, now| Preview { image: if ready { photo(400, 300) } else { Default::default() }, ready, now, media: 1 };
    card.set_a(ArrivalRow {
        state: 0,
        title: s("24 photos"),
        progress: 0.4,
        percent: 40,
        moved: s("38 MB of 95 MB"),
        left: s("about 5 seconds left"),
        tiles: model(vec![tile(true, false), tile(true, false), tile(false, true), tile(false, false)]),
        more: 20,
        heroes: model(vec![]),
        ..arrived.clone()
    });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-tiles-{tag}@{scale}x.png")));
    card.set_a(arrived.clone());
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-{tag}@{scale}x.png")));
    // A wide photo, just copied.
    card.set_a(ArrivalRow { heroes: model(vec![photo(1920, 1080)]), copied: true, ..arrived.clone() });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-copied-{tag}@{scale}x.png")));
    // The clipboard was busy: it says so, to try again.
    card.set_a(ArrivalRow { copy_failed: true, copy_why: s("Couldn't copy: another app has the clipboard."), ..arrived.clone() });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-copy-failed-{tag}@{scale}x.png")));
    // The file was moved since: Copy can't help, and says why.
    card.set_a(ArrivalRow { copy_gone: true, copy_why: s("Moved or deleted since it arrived."), ..arrived.clone() });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-copy-gone-{tag}@{scale}x.png")));
    card.set_a(arrived);
    card.set_compact(true);
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-compact-{tag}@{scale}x.png")));
}

/// A made-up photo: a soft diagonal of greys and the icon's orange.
fn photo(w: u32, h: u32) -> slint::Image {
    let mut px = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
    let (fw, fh) = (w as f32, h as f32);
    for (i, p) in px.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = ((i as u32 % w) as f32 / fw, (i as u32 / w) as f32 / fh);
        let t = (x * 0.6 + y * 0.4).clamp(0.0, 1.0);
        let sun = (1.0 - ((x - 0.7).powi(2) + (y - 0.35).powi(2)).sqrt() * 4.0).clamp(0.0, 1.0);
        *p = slint::Rgba8Pixel {
            r: (60.0 + 120.0 * t + 120.0 * sun).min(255.0) as u8,
            g: (70.0 + 80.0 * t + 50.0 * sun).min(255.0) as u8,
            b: (90.0 + 40.0 * t).min(255.0) as u8,
            a: 255,
        };
    }
    slint::Image::from_rgba8(px)
}
