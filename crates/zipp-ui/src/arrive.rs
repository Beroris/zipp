//! What's arriving: one entry per received transfer that has started moving, with previews of its
//! photos and videos as each one lands. A phone shows the newest as a sheet; a computer shows
//! cards, in the corner of the window or (where the shell offers it) of the screen.
//!
//! Previews are made off the UI thread, one at a time, by the shell's [`Thumbnailer`]; the
//! default reads common image formats. Files still arriving keep a partial name, so a thumbnailer
//! can't go by the extension: videos wait until their transfer is done and they have their own.

use std::path::{Path, PathBuf};
use std::sync::mpsc;

use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use zipp_core::engine::{TransferId, TransferInfo, TransferState, human_bytes, moved};
use zipp_core::names::{Media, PARTIAL_SUFFIX, media_kind};
use zipp_core::store::Direction;

use crate::{App, ArrivalRow, CardWindow, Controller, Preview, Theme, fmt};

/// Longest side of a preview, in pixels: sharp enough for a phone's big preview, small enough to
/// keep a couple of dozen.
pub const PREVIEW_PX: u32 = 720;
/// Previews made per transfer; past this, files are only counted.
const MAX_PREVIEWS: usize = 24;
/// Cards on screen at once (the newest).
const MAX_CARDS: usize = 3;
/// A card's width, and the room around cards in the corner of the screen.
const CARD_WIDTH: f32 = 360.0;
const CARD_MARGIN: f32 = 16.0;
const CARD_GAP: f32 = 10.0;

/// A preview's pixels, made on a worker thread.
pub struct Thumb {
    pub width: u32,
    pub height: u32,
    /// RGBA, 8 bits each, row after row.
    pub rgba: Vec<u8>,
}

/// Makes a preview of a photo or video no bigger than `px` on its longest side. Runs on a worker
/// thread. The file may have a partial name ("IMG_0042.jpg.zipp-part"), so go by its contents.
pub type Thumbnailer = fn(path: &Path, media: Media, px: u32) -> Option<Thumb>;

/// Photos in the common formats, turned the right way up. Videos and anything else: None.
pub fn thumbnail(path: &Path, media: Media, px: u32) -> Option<Thumb> {
    use image::ImageDecoder;
    if media != Media::Photo {
        return None;
    }
    let mut decoder = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.into_decoder().ok()?;
    let orientation = decoder.orientation().ok();
    let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    let small = img.thumbnail(px, px).into_rgba8();
    Some(Thumb { width: small.width(), height: small.height(), rgba: small.into_raw() })
}

/// Previews for a page shared as a link: small JPEGs of each photo and video, made off the UI
/// thread one by one, handed over as they're ready. Stops if sharing stops.
pub(crate) fn make_share_previews(previews: zipp_core::share::Previews, make: Thumbnailer) {
    let _ = std::thread::Builder::new().name("zipp-share-previews".into()).spawn(move || {
        for (item, path, media) in previews.media() {
            if !previews.wanted() {
                return;
            }
            if let Some(jpeg) = make(&path, media, SHARE_PREVIEW_PX).or_else(|| thumbnail(&path, media, SHARE_PREVIEW_PX)).and_then(|t| jpeg(&t)) {
                previews.add(item, jpeg);
            }
        }
        previews.done();
    });
}

/// Big enough for the one large preview a single photo gets, small enough to load fast.
const SHARE_PREVIEW_PX: u32 = 640;

fn jpeg(t: &Thumb) -> Option<Vec<u8>> {
    let rgb: Vec<u8> = t.rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 78).encode(&rgb, t.width, t.height, image::ExtendedColorType::Rgb8).ok()?;
    Some(out)
}

/// A file's name as sent, without the partial suffix it has while arriving.
fn real_name(path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    name.strip_suffix(PARTIAL_SUFFIX).map(str::to_owned).unwrap_or(name)
}

fn media_code(m: Option<Media>) -> i32 {
    match m {
        Some(Media::Photo) => 1,
        Some(Media::Video) => 2,
        None => 0,
    }
}

struct Item {
    path: PathBuf,
    media: Media,
    image: Option<Image>,
    asked: bool,
}

pub(crate) struct Arrival {
    t: TransferInfo,
    /// Photos and videos that have landed, with their previews (the first few dozen).
    items: Vec<Item>,
    /// Every photo and video that has landed, for saving or sharing them all.
    media: Vec<PathBuf>,
    /// Files of any kind that have landed.
    landed: u64,
    /// Put out of the way while still arriving; it carries on, and shows in Transfers.
    hidden: bool,
    window: Option<CardWindow>,
}

#[derive(Default)]
pub(crate) struct Arrivals {
    /// Oldest first.
    list: Vec<Arrival>,
    previews: Option<mpsc::Sender<Job>>,
}

struct Job {
    id: TransferId,
    path: PathBuf,
    media: Media,
    make: Thumbnailer,
}

/// "12 photos and videos", "3 photos", or the transfer's own title.
fn what(t: &TransferInfo) -> String {
    let media = t.photos + t.videos;
    if t.files <= 1 || media != t.files {
        return t.title.clone();
    }
    match (t.photos, t.videos) {
        (p, 0) => fmt::count(p, "photo", "photos"),
        (0, v) => fmt::count(v, "video", "videos"),
        _ => format!("{} photos and videos", t.files),
    }
}

/// "Holiday · 1.4 GB" for one folder of photos, else "12 files · 1.4 GB" or just the size.
fn detail(t: &TransferInfo) -> String {
    let size = human_bytes(t.total);
    if what(t) == t.title {
        return if t.files > 1 { fmt::summary(t.files, t.total) } else { size };
    }
    // Several loose files are titled "IMG_0001.jpg and 11 more", which the count already says.
    if t.title.contains(" and ") { size } else { format!("{} · {size}", t.title) }
}

impl Controller {
    // ---- engine events ------------------------------------------------------------------------

    /// A transfer changed. Received ones that have started moving show what's arriving.
    pub(crate) fn arrival_transfer(&self, t: &TransferInfo) {
        if t.direction != Direction::Received {
            return;
        }
        let gone = matches!(t.state, TransferState::Cancelled { by_peer: false } | TransferState::Declined(_));
        {
            let mut ar = self.arrivals.borrow_mut();
            match ar.list.iter().position(|a| a.t.id == t.id) {
                Some(i) if gone => drop(ar.list.remove(i)),
                Some(i) => ar.list[i].t = t.clone(),
                None if gone || matches!(t.state, TransferState::Preparing | TransferState::Connecting | TransferState::Waiting) => return,
                // One that failed before anything moved needs no card: the notification says so.
                None if matches!(t.state, TransferState::Failed(_) | TransferState::Cancelled { .. }) && t.done == 0 => return,
                None => ar.list.push(Arrival { t: t.clone(), items: Vec::new(), media: Vec::new(), landed: 0, hidden: false, window: None }),
            }
        }
        self.show_arrivals();
    }

    pub(crate) fn arrival_landed(&self, id: TransferId, paths: Vec<PathBuf>) {
        let mut ask = Vec::new();
        {
            let mut ar = self.arrivals.borrow_mut();
            let Some(a) = ar.list.iter_mut().find(|a| a.t.id == id) else { return };
            a.landed += paths.len() as u64;
            for path in paths {
                let Some(media) = media_kind(&real_name(&path)) else { continue };
                a.media.push(path.clone());
                if a.items.len() < MAX_PREVIEWS {
                    let ready = media == Media::Photo || !is_partial(&path);
                    if ready {
                        ask.push((path.clone(), media));
                    }
                    a.items.push(Item { path, media, image: None, asked: ready });
                }
            }
        }
        for (path, media) in ask {
            self.ask_preview(id, path, media);
        }
        self.show_arrivals();
    }

    /// The transfer is done: its files have their final names, so videos can be previewed now.
    pub(crate) fn arrival_placed(&self, id: TransferId, moves: Vec<(PathBuf, PathBuf)>) {
        let mut ask = Vec::new();
        {
            let mut ar = self.arrivals.borrow_mut();
            let Some(a) = ar.list.iter_mut().find(|a| a.t.id == id) else { return };
            for p in a.media.iter_mut() {
                *p = moved(p, &moves);
            }
            for it in a.items.iter_mut() {
                it.path = moved(&it.path, &moves);
                if !it.asked {
                    it.asked = true;
                    ask.push((it.path.clone(), it.media));
                }
            }
        }
        for (path, media) in ask {
            self.ask_preview(id, path, media);
        }
    }

    // ---- previews -----------------------------------------------------------------------------

    fn ask_preview(&self, id: TransferId, path: PathBuf, media: Media) {
        let make = self.shell.thumbnailer();
        let job = Job { id, path, media, make };
        let mut ar = self.arrivals.borrow_mut();
        let tx = ar.previews.get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            let _ = std::thread::Builder::new().name("zipp-previews".into()).spawn(move || {
                while let Ok(j) = rx.recv() {
                    let thumb = (j.make)(&j.path, j.media, PREVIEW_PX).or_else(|| thumbnail(&j.path, j.media, PREVIEW_PX));
                    let Some(t) = thumb else { continue };
                    if t.rgba.len() != (t.width * t.height * 4) as usize {
                        continue;
                    }
                    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&t.rgba, t.width, t.height);
                    let (id, path) = (j.id, j.path);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(c) = crate::current() {
                            c.preview_made(id, &path, Image::from_rgba8(buf));
                        }
                    });
                }
            });
            tx
        });
        let _ = tx.send(job);
    }

    fn preview_made(&self, id: TransferId, path: &Path, image: Image) {
        {
            let mut ar = self.arrivals.borrow_mut();
            let Some(a) = ar.list.iter_mut().find(|a| a.t.id == id) else { return };
            // Asked for at its partial path and made after the transfer finished, a file has
            // moved since: then it's found by its name.
            let name = real_name(path);
            let i = a.items.iter().position(|it| it.path == path).or_else(|| a.items.iter().position(|it| it.image.is_none() && real_name(&it.path) == name));
            let Some(i) = i else { return };
            a.items[i].image = Some(image);
        }
        self.show_arrivals();
    }

    // ---- showing them -------------------------------------------------------------------------

    fn row(&self, a: &Arrival, slots: usize) -> ArrivalRow {
        let t = &a.t;
        let state = match &t.state {
            TransferState::Done => 1,
            TransferState::Failed(_) | TransferState::Cancelled { .. } | TransferState::Declined(_) => 2,
            _ => 0,
        };
        let progress = fmt::progress(t);
        let moving = state == 0;
        // Tiles: what landed (photos and videos first, with their previews), the one arriving
        // now, then the rest still to come. Only a window of them shows.
        let files = t.files.max(a.landed) as usize;
        let others = (a.landed as usize).saturating_sub(a.media.len());
        let landed = a.items.len() + others;
        let now = usize::from(moving && landed < files);
        let total = files.max(landed + now);
        let (start, shown, more) = if total <= slots {
            (0, total, 0)
        } else {
            let shown = slots - 1;
            let start = if moving { (landed + now).saturating_sub(shown).min(total - shown) } else { 0 };
            (start, shown, total - start - shown)
        };
        let coming = if t.photos + t.videos == t.files { 1 } else { 0 };
        let tiles: Vec<Preview> = (start..start + shown)
            .map(|i| {
                if let Some(it) = a.items.get(i) {
                    Preview { image: it.image.clone().unwrap_or_default(), ready: it.image.is_some(), media: media_code(Some(it.media)), now: false }
                } else if i < landed {
                    Preview { image: Image::default(), ready: false, media: 0, now: false }
                } else {
                    Preview { image: Image::default(), ready: false, media: coming, now: i == landed && now == 1 }
                }
            })
            .collect();
        let heroes: Vec<Image> = a.items.iter().filter_map(|it| it.image.clone()).collect();
        let place = match t.saved_to.as_slice() {
            [one] if one.is_dir() => self.shell.place_name(one),
            [first, ..] => first.parent().map(|p| self.shell.place_name(p)).unwrap_or_default(),
            [] => String::new(),
        };
        ArrivalRow {
            id: t.id as i32,
            from: t.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default().into(),
            title: what(t).into(),
            detail: detail(t).into(),
            state,
            status: if state == 2 { fmt::status(t) } else { String::new() }.into(),
            percent: (progress * 100.0).floor() as i32,
            progress,
            moved: format!("{} of {}", human_bytes(t.done.min(t.total)), human_bytes(t.total)).into(),
            left: match (t.rate > 1.0, t.eta_secs) {
                (true, Some(s)) => format!("{} · {}", fmt::rate(t.rate), fmt::eta(s)),
                (true, None) => fmt::rate(t.rate),
                _ => String::new(),
            }
            .into(),
            tiles: ModelRc::new(VecModel::from(tiles)),
            more: more as i32,
            heroes: ModelRc::new(VecModel::from(heroes)),
            place: place.into(),
            can_save: self.shell.can_save_photos() && !a.media.is_empty(),
            keep: 0,
        }
    }

    /// Puts what's arriving on screen: the newest as a sheet on a phone, cards on a computer.
    pub(crate) fn show_arrivals(&self) {
        if self.shell.touch() {
            let row = {
                let ar = self.arrivals.borrow();
                ar.list.iter().rev().find(|a| !a.hidden).map(|a| self.row(a, 8))
            };
            self.with_win(|w| {
                let app = w.global::<App>();
                match row {
                    Some(r) => {
                        app.set_arrival(r);
                        app.set_arrival_open(true);
                    }
                    None => app.set_arrival_open(false),
                }
            });
            return;
        }
        let cards = self.engine.settings().notifications;
        if self.shell.card_corner().is_some() {
            self.show_card_windows(cards);
            return;
        }
        let rows: Vec<ArrivalRow> = if cards {
            let ar = self.arrivals.borrow();
            let visible: Vec<&Arrival> = ar.list.iter().filter(|a| !a.hidden).collect();
            let mut rows: Vec<ArrivalRow> = visible.iter().skip(visible.len().saturating_sub(MAX_CARDS)).map(|a| self.row(a, 5)).collect();
            // Which older cards a short window keeps: ones still arriving first (so their Cancel
            // stays in view), then the newer finished ones. The cards keep their places in time.
            if let Some((_, older)) = rows.split_last_mut() {
                let mut order: Vec<usize> = (0..older.len()).rev().collect();
                order.sort_by_key(|&i| older[i].state != 0);
                for (rank, i) in order.into_iter().enumerate() {
                    older[i].keep = rank as i32;
                }
            }
            rows
        } else {
            Vec::new()
        };
        self.with_win(|w| w.global::<App>().set_cards(ModelRc::new(VecModel::from(rows))));
    }

    /// Cards in windows of their own, stacked up from the corner of the screen.
    fn show_card_windows(&self, on: bool) {
        let ids: Vec<TransferId> = {
            let ar = self.arrivals.borrow();
            let visible: Vec<&Arrival> = ar.list.iter().filter(|a| on && !a.hidden).collect();
            visible.iter().skip(visible.len().saturating_sub(MAX_CARDS)).map(|a| a.t.id).collect()
        };
        // Close the ones no longer shown.
        let closing: Vec<CardWindow> = self.arrivals.borrow_mut().list.iter_mut().filter(|a| !ids.contains(&a.t.id)).filter_map(|a| a.window.take()).collect();
        for w in closing {
            let _ = w.hide();
        }
        if ids.is_empty() {
            return;
        }
        crate::ensure_backend();
        let dark = self.shell.system_dark();
        for id in &ids {
            let row = {
                let ar = self.arrivals.borrow();
                let Some(a) = ar.list.iter().find(|a| a.t.id == *id) else { continue };
                self.row(a, 5)
            };
            let existing = self.arrivals.borrow().list.iter().find(|a| a.t.id == *id).and_then(|a| a.window.as_ref().map(|w| w.clone_strong()));
            match existing {
                Some(w) => {
                    if w.get_a() != row {
                        w.set_a(row);
                    }
                }
                None => {
                    let Ok(w) = CardWindow::new() else { continue };
                    self.hook_card(&w);
                    let theme = w.global::<Theme>();
                    theme.set_dark(dark);
                    theme.set_motion(self.shell.animations());
                    w.set_a(row);
                    if let Some(a) = self.arrivals.borrow_mut().list.iter_mut().find(|a| a.t.id == *id) {
                        a.window = Some(w.clone_strong());
                    }
                }
            }
        }
        self.place_cards();
    }

    /// Stacks the cards up from the bottom right corner of the screen, the newest lowest.
    fn place_cards(&self) {
        let Some(corner) = self.shell.card_corner() else { return };
        let windows: Vec<CardWindow> = self.arrivals.borrow().list.iter().rev().filter_map(|a| a.window.as_ref().map(|w| w.clone_strong())).collect();
        let s = corner.scale;
        let x = corner.x - ((CARD_MARGIN + CARD_WIDTH) * s).round() as i32;
        let mut bottom = corner.y - (CARD_MARGIN * s).round() as i32;
        let width = (CARD_WIDTH * s).round() as u32;
        let mut full = false;
        // The newest card's picture may take what the work area has left after its header,
        // buttons and margins, so even a tall photo on a short screen keeps its Close button.
        let room = (corner.y - corner.top) as f32 / s - 2.0 * CARD_MARGIN - 120.0;
        // Only the newest shows its picture: the ones above it shrink to their header and buttons.
        for (n, w) in windows.into_iter().enumerate() {
            w.set_compact(n > 0);
            if n == 0 {
                w.set_hero_max(room.clamp(80.0, 340.0));
            }
            let h = (w.get_want_height() * s).round() as i32;
            // Older cards with no room left above the newer ones wait, hidden, in Transfers.
            full |= n > 0 && bottom - h < corner.top + (CARD_MARGIN * s).round() as i32;
            if full {
                let _ = w.hide();
                continue;
            }
            let size = slint::PhysicalSize::new(width, h.max(1) as u32);
            if w.window().size() != size {
                w.window().set_size(size);
            }
            w.window().set_position(slint::PhysicalPosition::new(x, bottom - h));
            if !w.window().is_visible() {
                let _ = w.show();
            }
            bottom -= h + (CARD_GAP * s).round() as i32;
        }
    }

    fn hook_card(&self, w: &CardWindow) {
        let weak = self.weak();
        macro_rules! on {
            ($setter:ident, |$c:ident $(, $arg:ident : $ty:ty)*| $body:expr) => {{
                let weak = weak.clone();
                w.$setter(move |$($arg: $ty),*| {
                    if let Some($c) = weak.upgrade() {
                        $body
                    }
                });
            }};
        }
        on!(on_cancel, |c, id: i32| c.engine.cancel(id as TransferId));
        on!(on_put_away, |c, id: i32| c.put_away(id as TransferId));
        on!(on_open, |c, id: i32| c.open_arrival(id as TransferId));
        on!(on_reveal, |c, id: i32| c.reveal_arrival(id as TransferId));
        on!(on_show, |c, id: i32, i: i32| c.show_arrival_item(id as TransferId, i as usize));
        on!(on_drag, |c, id: i32, i: i32| c.drag_arrival_item(id as TransferId, i as usize));
        // The native window exists once its first event arrives: the shell styles it then.
        use slint::winit_030::{EventResult, WinitWindowAccessor};
        let weak = self.weak();
        let styled = std::cell::Cell::new(false);
        w.window().on_winit_window_event(move |win, _| {
            if !styled.replace(true)
                && let Some(c) = weak.upgrade()
            {
                c.shell.style_card(win);
            }
            EventResult::Propagate
        });
    }

    // ---- actions ------------------------------------------------------------------------------

    pub(crate) fn hook_arrivals(&self, app: &App) {
        let weak = self.weak();
        macro_rules! on {
            ($setter:ident, |$c:ident $(, $arg:ident : $ty:ty)*| $body:expr) => {{
                let weak = weak.clone();
                app.$setter(move |$($arg: $ty),*| {
                    if let Some($c) = weak.upgrade() {
                        $body
                    }
                });
            }};
        }
        on!(on_arrival_cancel, |c, id: i32| c.engine.cancel(id as TransferId));
        on!(on_arrival_hide, |c, id: i32| c.put_away(id as TransferId));
        on!(on_arrival_dismiss, |c, id: i32| c.put_away(id as TransferId));
        on!(on_arrival_open_all, |c, id: i32| c.open_arrival(id as TransferId));
        on!(on_arrival_reveal, |c, id: i32| c.reveal_arrival(id as TransferId));
        on!(on_arrival_save, |c, id: i32| {
            let paths = c.arrivals.borrow().list.iter().find(|a| a.t.id == id as TransferId).map(|a| a.media.clone()).unwrap_or_default();
            if paths.is_empty() {
                return;
            }
            c.toast(&format!("Saving {} to Photos…", fmt::count(paths.len() as u64, "item", "items")));
            c.shell.save_to_photos(paths);
        });
        on!(on_arrival_share, |c, id: i32| {
            let paths = c
                .arrivals
                .borrow()
                .list
                .iter()
                .find(|a| a.t.id == id as TransferId)
                .map(|a| if a.media.len() as u64 == a.t.files { a.media.clone() } else { a.t.saved_to.clone() })
                .unwrap_or_default();
            let win = c.win.borrow().as_ref().map(|w| w.win.clone_strong());
            if let Some(win) = win {
                c.shell.share(win.window(), paths);
            }
        });
        on!(on_arrival_show, |c, id: i32, i: i32| c.show_arrival_item(id as TransferId, i as usize));
    }

    /// Brings one back to the front (a tap on its notification or Live Activity). One from
    /// before Zipp was last stopped is gone: History has it.
    pub fn show_arrival(&self, id: TransferId) {
        let found = {
            let mut ar = self.arrivals.borrow_mut();
            match ar.list.iter().position(|a| a.t.id == id) {
                Some(i) => {
                    let mut a = ar.list.remove(i);
                    a.hidden = false;
                    ar.list.push(a);
                    true
                }
                None => false,
            }
        };
        if found {
            self.open();
            self.show_arrivals();
        } else {
            self.open_page(2);
        }
    }

    /// How saving to Photos went.
    pub fn photos_saved(&self, saved: usize, failed: usize, denied: bool) {
        let text = if denied {
            "Zipp isn't allowed to add to Photos. You can allow it in Settings › Zipp.".to_owned()
        } else if failed == 0 {
            format!("Saved {} to Photos", fmt::count(saved as u64, "item", "items"))
        } else if saved == 0 {
            "Photos couldn't take these".to_owned()
        } else {
            format!("Saved {saved} to Photos. {failed} couldn't be added.")
        };
        self.toast(&text);
    }

    /// Hides one still arriving (it carries on, in Transfers); puts away one that's finished.
    fn put_away(&self, id: TransferId) {
        {
            let mut ar = self.arrivals.borrow_mut();
            if let Some(i) = ar.list.iter().position(|a| a.t.id == id) {
                if ar.list[i].t.state.is_final() {
                    let a = ar.list.remove(i);
                    if let Some(w) = a.window {
                        let _ = w.hide();
                    }
                } else {
                    ar.list[i].hidden = true;
                }
            }
        }
        self.show_arrivals();
    }

    fn open_arrival(&self, id: TransferId) {
        let paths = self.arrivals.borrow().list.iter().find(|a| a.t.id == id).map(|a| a.t.saved_to.clone()).unwrap_or_default();
        self.shell.open_received(&paths);
        if !self.shell.touch() {
            self.put_away(id);
        }
    }

    fn reveal_arrival(&self, id: TransferId) {
        let first = self.arrivals.borrow().list.iter().find(|a| a.t.id == id).and_then(|a| a.t.saved_to.first().cloned());
        if let Some(p) = first {
            self.shell.reveal(&p);
        }
        self.put_away(id);
    }

    /// The `i`th preview, full size, in its own app (or the phone's preview).
    fn show_arrival_item(&self, id: TransferId, i: usize) {
        let path = {
            let ar = self.arrivals.borrow();
            ar.list.iter().find(|a| a.t.id == id).and_then(|a| a.items.iter().filter(|it| it.image.is_some()).nth(i).map(|it| it.path.clone()))
        };
        if let Some(p) = path {
            self.shell.open_received(&[p]);
        }
    }

    /// The `i`th preview, dragged out of its card into another app. Once it lands there the card
    /// has done its job and goes.
    fn drag_arrival_item(&self, id: TransferId, i: usize) {
        let found = {
            let ar = self.arrivals.borrow();
            ar.list.iter().find(|a| a.t.id == id).and_then(|a| {
                let path = a.items.iter().filter(|it| it.image.is_some()).nth(i).map(|it| it.path.clone())?;
                Some((path, a.window.as_ref()?.clone_strong()))
            })
        };
        let Some((path, w)) = found else { return };
        let dropped = self.shell.drag_out(w.window(), &[path]);
        // The system kept the mouse while it dragged: the card never saw the button go up.
        w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position: slint::LogicalPosition::new(-1.0, -1.0),
            button: slint::platform::PointerEventButton::Left,
        });
        w.window().dispatch_event(slint::platform::WindowEvent::PointerExited);
        if dropped {
            self.put_away(id);
        }
    }

    /// What's arriving now, as the system shows it outside the window (a Live Activity).
    pub(crate) fn live(&self, t: &TransferInfo) {
        let ar = self.arrivals.borrow();
        let a = ar.list.iter().find(|a| a.t.id == t.id);
        let preview = a.and_then(|a| a.items.iter().rev().find(|it| it.media == Media::Photo).map(|it| it.path.clone()));
        let progress = fmt::progress(t) as f64;
        let moving = matches!(t.state, TransferState::Transferring | TransferState::Reconnecting);
        let l = crate::Live {
            id: t.id,
            incoming: t.direction == Direction::Received,
            peer: t.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
            title: what(t),
            progress,
            // "Waiting for Main PC to accept" until it moves.
            moved: if moving || t.state == TransferState::Done { format!("{} of {}", human_bytes(t.done.min(t.total)), human_bytes(t.total)) } else { fmt::status(t) },
            left: t.eta_secs.filter(|_| t.state == TransferState::Transferring).map(fmt::eta).unwrap_or_default(),
            state: match &t.state {
                TransferState::Done => crate::LiveState::Done,
                s if s.is_final() => crate::LiveState::Failed(fmt::status(t)),
                TransferState::Transferring | TransferState::Reconnecting => crate::LiveState::Moving,
                _ => crate::LiveState::Starting,
            },
            preview,
            saved: t.saved_to.clone(),
            media: a.map(|a| a.media.clone()).unwrap_or_default(),
        };
        drop(ar);
        self.shell.live(&l);
    }

    /// Takes every card off the screen, for quitting.
    pub(crate) fn end_arrivals(&self) {
        let windows: Vec<CardWindow> = self.arrivals.borrow_mut().list.iter_mut().filter_map(|a| a.window.take()).collect();
        for w in windows {
            let _ = w.hide();
        }
    }

    /// Whether a card is on screen (the UI is running even with the main window closed).
    pub fn has_cards(&self) -> bool {
        self.arrivals.borrow().list.iter().any(|a| a.window.is_some())
    }
}

fn is_partial(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n.to_string_lossy().ends_with(PARTIAL_SUFFIX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zipp_core::engine::TransferInfo;

    fn info(title: &str, files: u64, photos: u64, videos: u64) -> TransferInfo {
        TransferInfo {
            id: 1,
            direction: Direction::Received,
            peer: None,
            title: title.into(),
            files,
            total: 1_400_000_000,
            done: 0,
            files_done: 0,
            photos,
            videos,
            rate: 0.0,
            eta_secs: None,
            state: TransferState::Transferring,
            saved_to: Vec::new(),
            skipped: 0,
            code: None,
            link: None,
        }
    }

    #[test]
    fn titles_say_what_is_coming() {
        assert_eq!(what(&info("Holiday", 12, 9, 3)), "12 photos and videos");
        assert_eq!(detail(&info("Holiday", 12, 9, 3)), "Holiday · 1.40 GB");
        assert_eq!(what(&info("IMG_1.jpg and 2 more", 3, 3, 0)), "3 photos");
        assert_eq!(detail(&info("IMG_1.jpg and 2 more", 3, 3, 0)), "1.40 GB");
        assert_eq!(what(&info("IMG_1.jpg", 1, 1, 0)), "IMG_1.jpg");
        assert_eq!(what(&info("Work", 4, 1, 0)), "Work");
        assert_eq!(detail(&info("Work", 4, 1, 0)), "4 files · 1.40 GB");
    }

    #[test]
    fn partial_names_are_seen_through() {
        assert_eq!(real_name(Path::new("x/IMG_1.jpg.zipp-part")), "IMG_1.jpg");
        assert!(is_partial(Path::new("x/IMG_1.jpg.zipp-part")));
        assert!(!is_partial(Path::new("x.zipp-part/IMG_1.jpg")));
    }

    #[test]
    fn photos_are_previewed_by_their_contents() {
        let dir = std::env::temp_dir().join(format!("zipp-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.png.zipp-part");
        image::RgbaImage::from_pixel(1600, 900, image::Rgba([200, 120, 80, 255])).save_with_format(&path, image::ImageFormat::Png).unwrap();
        let t = thumbnail(&path, Media::Photo, PREVIEW_PX).expect("a preview");
        assert_eq!((t.width, t.height), (720, 405));
        assert_eq!(t.rgba.len(), 720 * 405 * 4);
        assert!(thumbnail(&path, Media::Video, PREVIEW_PX).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
