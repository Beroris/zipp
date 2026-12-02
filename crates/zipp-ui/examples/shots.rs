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
        left: s("about 20 s left"),
        reconnecting: false,
        status: s(status),
        state,
        can_cancel: state < 2,
        can_retry: state == 3,
        can_open: state == 2 && incoming,
    }
}

fn history(index: i32, title: &str, peer: &str, when: &str, ok: bool, incoming: bool) -> HistoryRow {
    HistoryRow {
        index,
        title: s(title),
        peer: s(peer),
        when: s(when),
        detail: s(if ok { "2.1 GB" } else { "The other device stopped answering" }),
        ok,
        incoming,
        can_open: ok && incoming,
    }
}

fn fill(win: &MainWindow) {
    let app = win.global::<App>();
    app.set_devices(model(vec![
        device("a", "Sean's MacBook Pro", 2, true, false, "192.168.1.151"),
        device("b", "iPhone", 3, false, true, "Last seen at 192.168.1.158"),
        device("c", "Living room PC", 1, true, true, "192.168.1.40"),
    ]));
    app.set_online_count(2);
    app.set_device_name(s("Main PC"));
    app.set_device_short_id(s("XLWP-QPFB"));
    app.set_device_address(s("192.168.1.20:53317"));
    app.set_status_line(s("Everyone can send"));
    app.set_transfers(model(vec![
        transfer(1, true, "Holiday photos", "From iPhone", 1, 0.62, "48.2 MB/s · about 20 s left"),
        transfer(2, false, "Project.zip", "To Sean's MacBook Pro", 0, 0.0, "Waiting for Sean's MacBook Pro to accept"),
        transfer(3, false, "Invoice.pdf", "To Living room PC", 2, 1.0, "Done · 220 KB"),
        transfer(4, true, "Screen recording.mp4", "From Sean's MacBook Pro", 3, 0.3, "The other device stopped answering"),
    ]));
    app.set_active_count(2);
    app.set_history(model(vec![
        history(0, "Holiday photos", "iPhone", "Today 09:12", true, true),
        history(1, "Invoice.pdf", "Living room PC", "Today 08:40", true, false),
        history(2, "Screen recording.mp4", "Sean's MacBook Pro", "Yesterday", false, true),
        history(3, "notes.txt", "iPhone", "Mon", true, true),
    ]));
    app.set_set_name(s("Main PC"));
    app.set_set_download_dir(s("C:\\Users\\you\\Downloads"));
    app.set_set_visible(true);
    app.set_set_keep_history(true);
    app.set_set_close_to_tray(true);
    app.set_set_notifications(true);
    app.set_version(s("1.0.0"));
}

fn render(win: &Rc<MinimalSoftwareWindow>, size: PhysicalSize, out: &Path) {
    win.set_size(size);
    win.request_redraw();
    let (w, h) = (size.width as usize, size.height as usize);
    let mut buf = vec![PremultipliedRgbaColor::default(); w * h];
    win.draw_if_needed(|r| {
        r.render(&mut buf, w);
    });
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
    for (page, name) in [(0, "send"), (1, "transfers"), (2, "history"), (3, "settings")] {
        app.set_page(page);
        render(&window, size, &dir.join(format!("{name}-{tag}@{scale}x.png")));
    }

    // Files waiting for a device.
    app.set_page(0);
    app.set_staged_count(3);
    app.set_staged_title(s("3 files · 12.4 MB"));
    render(&window, size, &dir.join(format!("staged-{tag}@{scale}x.png")));
    app.set_staged_count(0);

    // Nothing found yet.
    app.set_devices(model(vec![]));
    app.set_online_count(0);
    render(&window, size, &dir.join(format!("empty-{tag}@{scale}x.png")));
    fill(&win);

    // Someone asking to send.
    app.set_requests(model(vec![RequestRow {
        id: 1,
        peer: s("Sean's MacBook Pro"),
        peer_short_id: s("K3QD-9TXA"),
        trusted: false,
        title: s("Holiday.mov and 2 more"),
        detail: s("3 files · 2.1 GB"),
        files: model(vec![s("Holiday.mov"), s("Notes.pdf"), s("Budget.xlsx")]),
        more: 0,
        code: s("482 913"),
        code_a: s("482"),
        code_b: s("913"),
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
    // The arrow keys scroll the list from wherever the focus is: two rows down shows the last file.
    key(slint::platform::Key::DownArrow, false);
    key(slint::platform::Key::DownArrow, false);
    render(&window, PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32), &dir.join(format!("request-narrow-scrolled-{tag}@{scale}x.png")));
    let mut long = app.get_requests().row_data(0).expect("a request");
    long.id = 2;
    long.title = s("Family holiday in Portugal, summer 2026 (edited final version).mov and 2 more");
    app.set_requests(model(vec![long.clone()]));
    render(&window, PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32), &dir.join(format!("request-long-{tag}@{scale}x.png")));
    app.set_requests(model(vec![]));
    // With the request gone the focus is back on the window: Tab reaches the sidebar's pages,
    // and Return on one opens it.
    render(&window, size, &dir.join(format!("closed-{tag}@{scale}x.png")));
    for n in 1..=2 {
        key(slint::platform::Key::Tab, false);
        render(&window, size, &dir.join(format!("send-tab{n}-{tag}@{scale}x.png")));
    }
    key(slint::platform::Key::Return, false);
    render(&window, size, &dir.join(format!("send-tab-return-{tag}@{scale}x.png")));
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
    for _ in 0..7 {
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
    app.set_found_open(true);
    render(&window, size, &dir.join(format!("found-{tag}@{scale}x.png")));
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
    app.set_code_left(s("Works once · expires in 4:12"));
    app.set_code_fraction(0.7);
    app.set_code_open(true);
    render(&window, size, &dir.join(format!("code-{tag}@{scale}x.png")));
    for n in 1..=4 {
        key(slint::platform::Key::Tab, false);
        render(&window, size, &dir.join(format!("code-tab{n}-{tag}@{scale}x.png")));
    }
    render(&window, PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32), &dir.join(format!("code-narrow-{tag}@{scale}x.png")));
    // A request arriving over the code sheet comes out on top and takes the keyboard from it.
    let over = RequestRow { id: 3, title: s("Holiday.mov and 2 more"), ..long };
    app.set_requests(model(vec![over]));
    render(&window, size, &dir.join(format!("code-request-{tag}@{scale}x.png")));
    for n in 1..=3 {
        key(slint::platform::Key::Tab, false);
        render(&window, size, &dir.join(format!("code-request-tab{n}-{tag}@{scale}x.png")));
    }
    app.set_requests(model(vec![]));
    app.set_code_open(false);

    // The smallest window the app allows.
    let small = PhysicalSize::new((640.0 * scale) as u32, (460.0 * scale) as u32);
    render(&window, small, &dir.join(format!("narrow-{tag}@{scale}x.png")));
    app.set_page(3);
    render(&window, small, &dir.join(format!("narrow-settings-{tag}@{scale}x.png")));
    app.set_page(0);

    // A photo that has arrived, as a card in the corner of the window.
    app.set_cards(model(vec![ArrivalRow {
        id: 7,
        from: s("iPhone"),
        title: s("IMG_2041.jpg"),
        detail: s("Downloads · 3.1 MB"),
        state: 1,
        heroes: model(vec![photo(1200, 900)]),
        place: s("Downloads"),
        ..Default::default()
    }]));
    render(&window, size, &dir.join(format!("arrived-{tag}@{scale}x.png")));

    // Two that have arrived: the earlier one shrinks to its header and buttons.
    let first = app.get_cards().row_data(0).expect("a card");
    let second = ArrivalRow { id: 8, title: s("IMG_2042.jpg"), ..first.clone() };
    app.set_cards(model(vec![first, second]));
    render(&window, size, &dir.join(format!("arrived-two-{tag}@{scale}x.png")));
    // Three at the smallest window, the oldest still arriving: only what fits shows.
    let original = app.get_cards().row_data(0).expect("a card");
    let done = ArrivalRow { keep: 1, ..app.get_cards().row_data(1).expect("a card") };
    let moving = ArrivalRow { id: 9, state: 0, keep: 0, title: s("Screen recording.mp4"), detail: s("1.2 GB"), progress: 0.4, percent: 40, moved: s("480 MB of 1.2 GB"), left: s("about 20 s left"), ..done.clone() };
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
    card.set_a(arrived.clone());
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-{tag}@{scale}x.png")));
    // A wide photo, just copied.
    card.set_a(ArrivalRow { heroes: model(vec![photo(1920, 1080)]), copied: true, ..arrived.clone() });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-copied-{tag}@{scale}x.png")));
    // The clipboard was busy: it says so, to try again.
    card.set_a(ArrivalRow { copy_failed: true, ..arrived.clone() });
    let h = (card.get_want_height() * scale).round() as u32;
    render(&cw, PhysicalSize::new((360.0 * scale) as u32, h), &dir.join(format!("card-copy-failed-{tag}@{scale}x.png")));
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
