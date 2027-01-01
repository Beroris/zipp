//! What's arriving: one entry per received transfer that has started moving, with previews of its
//! photos and videos as each one lands. A phone shows the newest as a sheet; a computer shows
//! cards, in the corner of the window or (where the shell offers it) of the screen.
//!
//! Previews are made off the UI thread, one at a time, by the shell's [`Thumbnailer`]; the
//! default reads common image formats. Files still arriving keep a partial name, so a thumbnailer
//! can't go by the extension: videos wait until their transfer is done and they have their own.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, ModelRc, PhysicalPosition, Rgba8Pixel, SharedPixelBuffer, VecModel};
use zipp_core::engine::{TransferId, TransferInfo, TransferState, human_bytes, moved};
use zipp_core::names::{Media, PARTIAL_SUFFIX, media_kind};
use zipp_core::store::Direction;

use crate::{App, ArrivalRow, CardWindow, Controller, CopyResult, Gone, Opened, Preview, Theme, find, fmt};

/// Longest side of a preview, in pixels: sharp enough for a phone's big preview, small enough to
/// keep a couple of dozen.
pub const PREVIEW_PX: u32 = 720;
/// Previews made per transfer; past this, files are only counted.
const MAX_PREVIEWS: usize = 24;
/// Cards on screen at once (the newest).
const MAX_CARDS: usize = 3;

/// A request's card closed while it waits: how long after it came that a notification reminds,
/// leaving half a minute to answer before the sender stops waiting.
const REMIND_AFTER: Duration = Duration::from_secs(zipp_core::engine::DECISION.as_secs() - 30);
/// At least this long after a request's card is closed before it's reminded of, and at least
/// this long left to answer it when it is.
const REMIND_GAP: Duration = Duration::from_secs(10);
/// A card's width, and the room around cards in the corner of the screen.
const CARD_WIDTH: f32 = 360.0;
const CARD_MARGIN: f32 = 16.0;
const CARD_GAP: f32 = 10.0;
/// How long a card takes to come in, to move along the stack, and to go.
const ENTER: Duration = Duration::from_millis(280);
const SHIFT: Duration = Duration::from_millis(220);
const LEAVE: Duration = Duration::from_millis(170);
/// How far a card slides in from the right as it fades in, and out as it fades out.
const SLIDE_IN: f32 = 36.0;
const SLIDE_OUT: f32 = 20.0;
/// Animation frames while a card moves.
const FRAME: Duration = Duration::from_millis(15);
/// The longest a new card waits before it comes in, for its transfer to finish and its preview.
const HOLD: Duration = Duration::from_millis(600);
/// How long a card says "Copied" before it goes.
const COPIED_FOR: Duration = Duration::from_millis(900);
/// How often a card that's up looks for whether its files are still there.
const GONE_EVERY: Duration = Duration::from_secs(2);
/// The longest side of a photo put on the clipboard as a picture. Phone photos fit whole.
const CLIPBOARD_PX: u32 = 8192;
/// Times to try the clipboard while another app holds it, 20 ms apart.
pub(crate) const CLIPBOARD_TRIES: u32 = 6;

/// How long to wait before the next go at a clipboard another app is holding, with `tries`
/// goes left: 20 ms, then twice as long each time up to a quarter of a second (about half a
/// second in all), as a clipboard manager may read a big copy for a while.
pub(crate) fn clipboard_pause(tries: u32) -> Duration {
    Duration::from_millis((20u64 << CLIPBOARD_TRIES.saturating_sub(tries)).min(250))
}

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

/// A picture for the clipboard, made off the UI thread: its pixels, and a PNG's file as it is
/// too, so apps that read one keep its transparency.
pub struct Picture {
    pub pixels: Thumb,
    pub png: Option<Vec<u8>>,
    /// On Windows, the pixels as its clipboard takes a picture (a DIB: a bitmap header, then
    /// rows bottom up), made here too so the window's thread only hands it over. Empty elsewhere.
    pub dib: Vec<u8>,
}

/// What of `paths` is still there, how many aren't, and for a lone photo the picture too. Both
/// can take a while (a big photo, a network drive that went), so never on the interface's thread.
/// What's there to copy, how many of what was asked for aren't, and a lone photo's picture.
type Ready = (Vec<PathBuf>, usize, Option<Picture>);

/// Told how a copy went.
type CopyDone = Box<dyn FnOnce(&Controller, CopyResult)>;

fn ready_to_copy(paths: &[PathBuf]) -> Ready {
    let there: Vec<PathBuf> = paths.iter().filter(|p| p.exists()).cloned().collect();
    let picture = match there.as_slice() {
        [one] if one.is_file() && media_kind(&real_name(one)) == Some(Media::Photo) => full_picture(one),
        _ => None,
    };
    let missing = paths.len() - there.len();
    (there, missing, picture)
}

/// A photo at full size, turned the right way up, for the clipboard. Only a huge one is made
/// smaller, to CLIPBOARD_PX on its longest side.
fn full_picture(path: &Path) -> Option<Picture> {
    use image::ImageDecoder;
    let mut decoder = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.into_decoder().ok()?;
    let orientation = decoder.orientation().ok();
    let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    if img.width().max(img.height()) > CLIPBOARD_PX {
        img = img.resize(CLIPBOARD_PX, CLIPBOARD_PX, image::imageops::FilterType::Triangle);
    }
    let rgba = img.into_rgba8();
    let png = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png")).then(|| std::fs::read(path).ok()).flatten();
    let pixels = Thumb { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() };
    let dib = if cfg!(windows) { dib_of(&pixels) } else { Vec::new() };
    Some(Picture { pixels, png, dib })
}

/// A 32-bit DIB of `t`, its transparency laid over white (the clipboard's DIB has none).
fn dib_of(t: &Thumb) -> Vec<u8> {
    let (w, h) = (t.width as usize, t.height as usize);
    if w == 0 || h == 0 || t.rgba.len() != w * h * 4 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(40 + w * h * 4);
    // BITMAPINFOHEADER.
    out.extend(40u32.to_le_bytes());
    out.extend((w as i32).to_le_bytes());
    out.extend((h as i32).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(32u16.to_le_bytes());
    out.extend(0u32.to_le_bytes()); // BI_RGB
    out.extend(((w * h * 4) as u32).to_le_bytes());
    out.extend(2835i32.to_le_bytes()); // 72 dpi
    out.extend(2835i32.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    for row in t.rgba.chunks_exact(w * 4).rev() {
        for p in row.chunks_exact(4) {
            let a = p[3] as u32;
            let over = |c: u8| ((c as u32 * a + 255 * (255 - a)) / 255) as u8;
            out.extend([over(p[2]), over(p[1]), over(p[0]), 255]);
        }
    }
    out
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
    /// Just put on the clipboard: the card says so, then goes.
    copied: bool,
    /// Couldn't go on the clipboard (another app had it): the card says so until Copy is
    /// tried again.
    copy_failed: bool,
    /// What the card says under its buttons about the last copy (why it failed, or what it
    /// left out), or nothing.
    copy_note: String,
    /// Arrived, but none of it can be found where it was saved: there's nothing to open or
    /// copy. Looked at every few seconds while the card is up, off this thread, so it also comes
    /// back when the files do.
    gone: Gone,
    /// Where it was saved, said once it's finished ("Downloads"), rather than worked out
    /// again each time the card is drawn.
    place: Option<String>,
    /// Being read to go on the clipboard (a big photo takes a moment).
    copying: bool,
    /// The notification it finished with, held back while its card was on its way: dropped if
    /// the card comes in, said if there turns out to be no room for it.
    owed: Option<(String, String)>,
    window: Option<Card>,
}

/// Whether a transfer's card is in the corner of the screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CardFor {
    /// None: put away, never made, or no room for it beside requests waiting.
    No,
    Shown,
    /// Made, and about to come in (or find there's no room).
    Coming,
}

/// A card in a window of its own, in the corner of the screen.
struct Card {
    w: CardWindow,
    /// Its native window exists and is styled, so it can be shown without a flash of the
    /// unstyled one.
    ready: bool,
    /// Where it belongs (its top left, in physical pixels), once placed.
    at: Option<(i32, i32)>,
    /// On its way in, or along the stack.
    motion: Option<Motion>,
    /// When it was made: a new card waits a moment before it comes in (see `holds_back`).
    made: Instant,
}

/// A card on its way somewhere: how far it was from where it belongs, and how opaque, when it
/// set off. Both ease out to nothing and to full.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Motion {
    start: Instant,
    length: Duration,
    dx: f32,
    dy: f32,
    alpha: f32,
}

impl Motion {
    fn progress(&self, now: Instant) -> f32 {
        (now.saturating_duration_since(self.start).as_secs_f32() / self.length.as_secs_f32()).clamp(0.0, 1.0)
    }

    /// Where it is now, from where it belongs, and how opaque.
    fn at(&self, now: Instant) -> (f32, f32, f32) {
        // Ease out: quick to start, settling gently.
        let e = 1.0 - (1.0 - self.progress(now)).powi(3);
        (self.dx * (1.0 - e), self.dy * (1.0 - e), self.alpha + (1.0 - self.alpha) * e)
    }

    fn done(&self, now: Instant) -> bool {
        self.progress(now) >= 1.0
    }
}

/// A card on its way out: fading and sliding away from where it was, then gone.
struct Leaving {
    w: CardWindow,
    from: (i32, i32),
    alpha: f32,
    /// How far it slides, in physical pixels.
    dx: f32,
    start: Instant,
}

#[derive(Default)]
pub(crate) struct Arrivals {
    /// Oldest first.
    list: Vec<Arrival>,
    previews: Option<mpsc::Sender<Job>>,
    /// Cards put away, fading out.
    leaving: Vec<Leaving>,
    /// Moves the cards along while any of them is moving.
    frames: slint::Timer,
    /// Looks for whether arrived files are still there while their cards are up.
    watch: slint::Timer,
    /// A look is under way.
    looking: bool,
    /// Which copy to the clipboard is the latest: one that finishes after a newer one is dropped.
    copy_turn: u64,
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

/// Under the title while it arrives: "Holiday" for one folder of photos, "12 files" for a
/// folder of other things, else nothing. Not the size: the line under the bar says it
/// ("1.2 MB of 3.1 MB").
fn detail(t: &TransferInfo) -> String {
    if what(t) == t.title {
        return if t.files > 1 { fmt::count(t.files, "file", "files") } else { String::new() };
    }
    // Several loose files are titled "IMG_0001.jpg and 11 more", which the count already says.
    if t.title.contains(" and ") { String::new() } else { t.title.clone() }
}

impl Controller {
    // ---- engine events ------------------------------------------------------------------------

    /// A transfer changed. Received ones that have started moving show what's arriving.
    pub(crate) fn arrival_transfer(&self, t: &TransferInfo) {
        if t.direction != Direction::Received {
            return;
        }
        let gone = matches!(t.state, TransferState::Cancelled { by_peer: false } | TransferState::Declined(_));
        // With previews turned off, a computer has nothing to show it in: one that has finished
        // isn't kept, and a new one isn't started.
        let shown = self.previews_on();
        let removed = {
            let mut ar = self.arrivals.borrow_mut();
            match ar.list.iter().position(|a| a.t.id == t.id) {
                Some(i) if gone || (!shown && t.state.is_final()) => ar.list.remove(i).window,
                // A request on a card that ended without a yes (turned down in the window,
                // withdrawn, never answered): its card just goes.
                Some(i) if ar.list[i].t.state == TransferState::Waiting && t.state.is_final() && t.state != TransferState::Done && t.done == 0 => ar.list.remove(i).window,
                Some(i) => {
                    ar.list[i].t = t.clone();
                    if t.state == TransferState::Done && ar.list[i].place.is_none() {
                        ar.list[i].place = Some(self.place_of(t));
                    }
                    None
                }
                None if !shown || gone || matches!(t.state, TransferState::Preparing | TransferState::Connecting | TransferState::Waiting) => return,
                // One that failed before anything moved needs no card: the notification says so.
                None if matches!(t.state, TransferState::Failed(_) | TransferState::Cancelled { .. }) && t.done == 0 => return,
                None => {
                    ar.list.push(Arrival { t: t.clone(), items: Vec::new(), media: Vec::new(), landed: 0, hidden: false, copied: false, copy_failed: false, copy_note: String::new(), gone: Gone::No, place: (t.state == TransferState::Done).then(|| self.place_of(t)), copying: false, owed: None, window: None });
                    None
                }
            }
        };
        if let Some(c) = removed {
            self.retire(c);
        }
        self.show_arrivals();
    }

    /// Someone asks to send while Zipp's window isn't in use: on a computer that shows cards in
    /// the corner of the screen, the request is a card there too, which a notification couldn't
    /// be with Do not disturb on (Windows turns it on by itself for games and presenting). It
    /// says who and what, with Decline, and Answer… to see it whole in the window, where it's
    /// accepted. Once it's accepted, the same card shows it arriving. Whether there's a card.
    pub(crate) fn arrival_asking(&self, t: &TransferInfo) -> bool {
        if self.shell.card_corner().is_none() || !self.previews_on() || t.state != TransferState::Waiting {
            return false;
        }
        {
            let mut ar = self.arrivals.borrow_mut();
            if ar.list.iter().any(|a| a.t.id == t.id) {
                return true;
            }
            ar.list.push(Arrival { t: t.clone(), items: Vec::new(), media: Vec::new(), landed: 0, hidden: false, copied: false, copy_failed: false, copy_note: String::new(), gone: Gone::No, place: None, copying: false, owed: None, window: None });
        }
        self.show_arrivals();
        true
    }

    /// A request's card is out of sight (closed, or no room for it on the screen) while it's
    /// still waiting: a notification says so instead, once, so nobody is left waiting unseen.
    fn request_out_of_sight(&self, id: TransferId) {
        let waiting = self.arrivals.borrow().list.iter().any(|a| a.t.id == id && a.t.state == TransferState::Waiting);
        if waiting {
            self.announce_request(id);
        }
    }

    /// Answer… on a request's card: the window shows it whole, and the card goes. Accepted, a
    /// card of its own shows it arriving, as for one accepted in the window.
    fn answer_from_card(&self, id: TransferId) {
        let card = {
            let mut ar = self.arrivals.borrow_mut();
            ar.list.iter().position(|a| a.t.id == id).and_then(|i| ar.list.remove(i).window)
        };
        if let Some(c) = card {
            self.retire(c);
        }
        self.show_arrivals();
        self.notice_clicked(crate::NoticeKind::Request(id));
    }

    /// Whether what arrives is shown: always on a phone (its sheet), and on a computer unless
    /// the person turned the cards off.
    fn previews_on(&self) -> bool {
        self.shell.touch() || self.engine.settings().previews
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
            // Only a request on a card (see `arrival_asking`) is waiting.
            TransferState::Waiting => 3,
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
        let place = a.place.clone().unwrap_or_default();
        ArrivalRow {
            id: t.id as i32,
            from: t.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default().into(),
            title: what(t).into(),
            // Asking: how much, which is all there is to go on before saying yes.
            detail: if state == 3 { fmt::summary(t.files, t.total) } else { detail(t) }.into(),
            state,
            status: if state == 2 { fmt::status(t) } else { String::new() }.into(),
            percent: (progress * 100.0).floor() as i32,
            progress,
            // All of it here: just how much.
            moved: if t.finishing { human_bytes(t.total) } else { format!("{} of {}", human_bytes(t.done.min(t.total)), human_bytes(t.total)) }.into(),
            left: match (t.rate > 1.0, t.eta_secs) {
                _ if t.finishing && state == 0 => "Saving…".to_owned(),
                (true, Some(s)) => format!("{} · {}", fmt::rate(t.rate), fmt::eta(s)),
                (true, None) => fmt::rate(t.rate),
                _ => String::new(),
            }
            .into(),
            finishing: t.finishing && state == 0,
            tiles: ModelRc::new(VecModel::from(tiles)),
            more: more as i32,
            heroes: ModelRc::new(VecModel::from(heroes)),
            place: place.into(),
            can_save: self.shell.can_save_photos() && !a.media.is_empty(),
            can_copy: self.shell.can_copy_files() && !t.saved_to.is_empty(),
            copied: a.copied,
            copy_failed: a.copy_failed && a.gone == Gone::No,
            copy_gone: a.gone != Gone::No,
            copy_why: match a.gone {
                Gone::Moved if t.saved_to.len() == 1 => "Moved or deleted since it arrived.".to_owned(),
                Gone::Moved => "Moved or deleted since they arrived.".to_owned(),
                Gone::Unreachable => "Where it was saved can't be reached right now.".to_owned(),
                Gone::No => a.copy_note.clone(),
            }
            .into(),
            copying: a.copying,
            keep: 0,
        }
    }

    /// Where a finished transfer's things are: a folder that arrived by its own name, files by
    /// the folder they're in. Once, as it finishes, while what it wrote is surely there.
    fn place_of(&self, t: &TransferInfo) -> String {
        match t.saved_to.as_slice() {
            [one] if one.is_dir() => self.shell.place_name(one),
            [first, ..] => first.parent().map(|p| self.shell.place_name(p)).unwrap_or_default(),
            [] => String::new(),
        }
    }

    /// Looks, on a thread of its own, whether each card that's up can still find what arrived,
    /// and shows what changed. One look at a time: a drive that went can keep one waiting.
    fn look_for_gone(&self) {
        let batch: Vec<(TransferId, Vec<PathBuf>)> = {
            let mut ar = self.arrivals.borrow_mut();
            if ar.looking {
                return;
            }
            let batch: Vec<_> = ar.list.iter().filter(|a| !a.hidden && a.t.state == TransferState::Done).map(|a| (a.t.id, a.t.saved_to.clone())).collect();
            if batch.is_empty() {
                return;
            }
            ar.looking = true;
            batch
        };
        let looked = std::thread::Builder::new().name("zipp-look".into()).spawn(move || {
            let found: Vec<(TransferId, Vec<PathBuf>, Gone)> = batch.into_iter().map(|(id, paths)| {
                let g = find(&paths).gone;
                (id, paths, g)
            }).collect();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(c) = crate::current() else { return };
                let changed = {
                    let mut ar = c.arrivals.borrow_mut();
                    ar.looking = false;
                    let mut changed = false;
                    // Only for the same card, still about the same files.
                    for (id, paths, g) in found {
                        if let Some(a) = ar.list.iter_mut().find(|a| a.t.id == id && a.t.saved_to == paths)
                            && a.gone != g
                        {
                            a.gone = g;
                            changed = true;
                        }
                    }
                    changed
                };
                if changed {
                    c.show_arrivals();
                }
            });
        });
        if looked.is_err() {
            self.arrivals.borrow_mut().looking = false;
        }
    }

    /// While a card is up for files that arrived, looks every few seconds for whether they're
    /// still there, so its buttons stay true to what can be done.
    fn watch_for_gone(&self) {
        let ar = self.arrivals.borrow();
        let any = ar.list.iter().any(|a| !a.hidden && a.t.state == TransferState::Done);
        if !any {
            ar.watch.stop();
        } else if !ar.watch.running() {
            let weak = self.weak();
            ar.watch.start(slint::TimerMode::Repeated, GONE_EVERY, move || {
                if let Some(c) = weak.upgrade() {
                    c.look_for_gone();
                }
            });
        }
    }

    /// Puts what's arriving on screen: the newest as a sheet on a phone, cards on a computer.
    pub(crate) fn show_arrivals(&self) {
        self.drop_displaced();
        self.watch_for_gone();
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
        let cards = self.engine.settings().previews;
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

    /// Finished ones pushed out of the stack by newer ones go, previews and all. Kept, they'd
    /// hold their pictures in memory and come back out of turn when a newer card closed.
    /// Transfers still lists them. One put away while still arriving stays, for its
    /// notification to bring back.
    fn drop_displaced(&self) {
        let gone: Vec<Card> = {
            let mut ar = self.arrivals.borrow_mut();
            let (mut newer, mut gone) = (0, Vec::new());
            for i in (0..ar.list.len()).rev() {
                if ar.list[i].hidden {
                    continue;
                }
                newer += 1;
                if newer > MAX_CARDS && ar.list[i].t.state.is_final() {
                    gone.extend(ar.list.remove(i).window);
                }
            }
            gone
        };
        for c in gone {
            self.retire(c);
        }
    }

    /// Cards in windows of their own, stacked up from the corner of the screen.
    fn show_card_windows(&self, on: bool) {
        let (ids, displaced) = {
            let ar = self.arrivals.borrow();
            let visible: Vec<&Arrival> = ar.list.iter().filter(|a| on && !a.hidden).collect();
            // A request waiting for an answer keeps its place; arrivals take the rest, newest
            // first. Any request there's no place for is said in a notification instead.
            let asking = |a: &&&Arrival| a.t.state == TransferState::Waiting;
            let mut keep: Vec<TransferId> = visible.iter().rev().filter(asking).take(MAX_CARDS).map(|a| a.t.id).collect();
            let room = MAX_CARDS - keep.len();
            keep.extend(visible.iter().rev().filter(|a| !asking(a)).take(room).map(|a| a.t.id));
            let ids: Vec<TransferId> = visible.iter().map(|a| a.t.id).filter(|id| keep.contains(id)).collect();
            let displaced: Vec<TransferId> = visible.iter().filter(asking).map(|a| a.t.id).filter(|id| !keep.contains(id)).collect();
            (ids, displaced)
        };
        for id in displaced {
            self.request_out_of_sight(id);
        }
        // The ones no longer shown go.
        let closing: Vec<Card> = self.arrivals.borrow_mut().list.iter_mut().filter(|a| !ids.contains(&a.t.id)).filter_map(|a| a.window.take()).collect();
        for c in closing {
            self.retire(c);
        }
        if ids.is_empty() {
            return;
        }
        crate::ensure_backend();
        for id in &ids {
            let row = {
                let ar = self.arrivals.borrow();
                let Some(a) = ar.list.iter().find(|a| a.t.id == *id) else { continue };
                self.row(a, 5)
            };
            let existing = self.arrivals.borrow().list.iter().find(|a| a.t.id == *id).and_then(|a| a.window.as_ref().map(|c| c.w.clone_strong()));
            match existing {
                Some(w) => {
                    if w.get_a() != row {
                        w.set_a(row);
                    }
                }
                None => {
                    let Ok(w) = CardWindow::new() else { continue };
                    self.hook_card(&w);
                    self.set_theme(&w.global::<Theme>());
                    w.set_a(row);
                    if let Some(a) = self.arrivals.borrow_mut().list.iter_mut().find(|a| a.t.id == *id) {
                        a.window = Some(Card { w: w.clone_strong(), ready: false, at: None, motion: None, made: Instant::now() });
                    }
                    self.when_card_made(*id, &w);
                    // Once the wait is over it comes in, finished or not.
                    let weak = self.weak();
                    slint::Timer::single_shot(HOLD, move || {
                        if let Some(c) = weak.upgrade() {
                            c.place_cards();
                        }
                    });
                }
            }
        }
        self.place_cards();
    }

    /// Slint makes a card's native window, hidden, at the next turn of its event loop. Once it's
    /// there the shell styles it, and the card can come in.
    fn when_card_made(&self, id: TransferId, w: &CardWindow) {
        use slint::winit_030::WinitWindowAccessor;
        let weak = self.weak();
        let card = w.as_weak();
        let ready = move |styled: bool| {
            let Some(c) = weak.upgrade() else { return };
            if styled && let Some(w) = card.upgrade() {
                c.shell.style_card(w.window());
            }
            // Unless it was put away while it was being made.
            if let Some(card) = c.arrivals.borrow_mut().list.iter_mut().find(|a| a.t.id == id).and_then(|a| a.window.as_mut()) {
                card.ready = true;
            }
            c.place_cards();
        };
        let made = w.as_weak();
        let ready_later = ready.clone();
        let wait = slint::spawn_local(async move {
            let Some(w) = made.upgrade() else { return };
            let styled = w.window().winit_window().await.is_ok();
            drop(w);
            ready_later(styled);
        });
        // Without the event loop's help it shows unstyled rather than not at all.
        if wait.is_err() {
            ready(false);
        }
    }

    /// Light, dark or a contrast theme changed: the cards on screen follow.
    pub(crate) fn restyle_cards(&self) {
        let cards: Vec<CardWindow> = self.arrivals.borrow().list.iter().filter_map(|a| a.window.as_ref().filter(|c| c.ready).map(|c| c.w.clone_strong())).collect();
        for w in cards {
            self.set_theme(&w.global::<Theme>());
            self.shell.style_card(w.window());
        }
    }

    /// Stacks the cards up from the bottom right corner of the screen, the newest lowest. New
    /// ones slide in from the right as they fade in, and older ones glide up to make room.
    fn place_cards(&self) {
        let Some(corner) = self.shell.card_corner() else { return };
        let animate = self.shell.animations();
        let mut cards: Vec<(Placing, bool)> = self
            .arrivals
            .borrow()
            .list
            .iter()
            .rev()
            .filter_map(|a| a.window.as_ref().filter(|c| c.ready && !holds_back(a, c)).map(|c| ((a.t.id, c.w.clone_strong(), c.at, c.motion), a.t.state == TransferState::Waiting)))
            .collect();
        // Requests waiting for an answer sit nearest the corner, so a tall picture above can't
        // push one off the screen; what's arriving and arrived stacks above them, newest lowest.
        cards.sort_by_key(|(_, asking)| !asking);
        let s = corner.scale;
        let x = corner.x - ((CARD_MARGIN + CARD_WIDTH) * s).round() as i32;
        let mut bottom = corner.y - (CARD_MARGIN * s).round() as i32;
        let width = (CARD_WIDTH * s).round() as u32;
        let mut full = false;
        let now = Instant::now();
        let mut placed = Vec::with_capacity(cards.len());
        let mut out_of_sight = Vec::new();
        let mut pictured = false;
        // Only the newest arrival shows its picture: the ones above it shrink to their header and
        // buttons.
        for (n, ((id, w, was, motion), asking)) in cards.into_iter().enumerate() {
            let hero = !asking && !pictured;
            pictured |= !asking;
            w.set_compact(!hero && !asking);
            if hero {
                // Its picture may take what the work area has left over any requests below, after
                // its header, buttons and margins, so even a tall photo on a short screen keeps
                // its Close button.
                let room = (bottom - corner.top) as f32 / s - CARD_MARGIN - 120.0;
                w.set_hero_max(room.clamp(80.0, 340.0));
            }
            let h = (w.get_want_height() * s).round() as i32;
            // Older cards with no room left above the newer ones wait, hidden, in Transfers.
            full |= n > 0 && bottom - h < corner.top + (CARD_MARGIN * s).round() as i32;
            if full {
                let _ = w.hide();
                placed.push((id, None, None));
                out_of_sight.push(id);
                continue;
            }
            let size = slint::PhysicalSize::new(width, h.max(1) as u32);
            let resized = w.window().size() != size;
            if resized {
                w.window().set_size(size);
            }
            let at = (x, bottom - h);
            let shown = w.window().is_visible();
            let motion = match (shown, was, motion) {
                // Coming in: from the right, faded out.
                (false, _, _) => animate.then_some(Motion { start: now, length: ENTER, dx: SLIDE_IN * s, dy: 0.0, alpha: 0.0 }),
                // Grown or shrunk where it is (its picture arrived): it stays put at the bottom
                // rather than sliding, still on its way in if it was.
                (true, _, Some(m)) if resized => Some(Motion { dy: 0.0, ..m }),
                // Moved along the stack: it glides there from where it is now.
                (true, Some(was), m) if was != at && !resized && animate => {
                    let (dx, dy, alpha) = m.map_or((0.0, 0.0, 1.0), |m| m.at(now));
                    let length = if alpha < 1.0 { ENTER } else { SHIFT };
                    Some(Motion { start: now, length, dx, dy: dy + (was.1 - at.1) as f32, alpha })
                }
                (true, _, m) => m,
            };
            let (dx, dy, alpha) = motion.map_or((0.0, 0.0, 1.0), |m| m.at(now));
            w.window().set_position(PhysicalPosition::new(at.0 + dx.round() as i32, at.1 + dy.round() as i32));
            if !shown {
                // Faded out before it's seen, so it never flashes at full strength.
                self.shell.show_card(w.window(), alpha, &mut || {
                    let _ = w.show();
                });
            }
            placed.push((id, Some(at), motion));
            bottom -= h + (CARD_GAP * s).round() as i32;
        }
        let mut owed = Vec::new();
        let moving = {
            let mut ar = self.arrivals.borrow_mut();
            for (id, at, motion) in placed {
                let Some(a) = ar.list.iter_mut().find(|a| a.t.id == id) else { continue };
                // Its card came in, so a notification held back for it isn't needed; with no room
                // for the card, it's said now.
                match at {
                    Some(_) => a.owed = None,
                    None => owed.extend(a.owed.take()),
                }
                if let Some(c) = a.window.as_mut() {
                    c.at = at;
                    c.motion = motion;
                }
            }
            ar.list.iter().any(|a| a.window.as_ref().is_some_and(|c| c.motion.is_some()))
        };
        if moving {
            self.run_frames();
        }
        for id in out_of_sight {
            self.request_out_of_sight(id);
        }
        for (title, body) in owed {
            if !self.window_in_use() {
                self.notify(&title, &body, crate::NoticeKind::Transfers);
            }
        }
    }

    /// A card leaves: it fades and slides out, then its window goes.
    fn retire(&self, c: Card) {
        let now = Instant::now();
        match c.at {
            Some(at) if self.shell.animations() && c.w.window().is_visible() => {
                let (dx, dy, alpha) = c.motion.map_or((0.0, 0.0, 1.0), |m| m.at(now));
                let dx_out = SLIDE_OUT * c.w.window().scale_factor();
                let from = (at.0 + dx.round() as i32, at.1 + dy.round() as i32);
                self.arrivals.borrow_mut().leaving.push(Leaving { w: c.w, from, alpha, dx: dx_out, start: now });
                self.run_frames();
            }
            _ => {
                let _ = c.w.hide();
            }
        }
    }

    /// Moves the cards a frame at a time until they've all arrived where they belong.
    fn run_frames(&self) {
        let ar = self.arrivals.borrow();
        if ar.frames.running() {
            return;
        }
        let weak = self.weak();
        ar.frames.start(slint::TimerMode::Repeated, FRAME, move || {
            if let Some(c) = weak.upgrade() {
                c.frame();
            }
        });
    }

    fn frame(&self) {
        let now = Instant::now();
        let moving: Vec<(TransferId, CardWindow, (i32, i32), Motion)> =
            self.arrivals.borrow().list.iter().filter_map(|a| a.window.as_ref().and_then(|c| Some((a.t.id, c.w.clone_strong(), c.at?, c.motion?)))).collect();
        let mut finished = Vec::new();
        for (id, w, at, m) in &moving {
            let (dx, dy, alpha) = m.at(now);
            w.window().set_position(PhysicalPosition::new(at.0 + dx.round() as i32, at.1 + dy.round() as i32));
            if m.alpha < 1.0 {
                self.shell.card_alpha(w.window(), alpha);
            }
            if m.done(now) {
                finished.push((*id, *m));
            }
        }
        let leaving = std::mem::take(&mut self.arrivals.borrow_mut().leaving);
        let mut still = Vec::new();
        for l in leaving {
            let t = (now.saturating_duration_since(l.start).as_secs_f32() / LEAVE.as_secs_f32()).min(1.0);
            if t >= 1.0 {
                let _ = l.w.hide();
                continue;
            }
            // Ease in: it gathers speed as it goes.
            let e = t * t;
            l.w.window().set_position(PhysicalPosition::new(l.from.0 + (l.dx * e).round() as i32, l.from.1));
            self.shell.card_alpha(l.w.window(), l.alpha * (1.0 - e));
            still.push(l);
        }
        let mut ar = self.arrivals.borrow_mut();
        for (id, m) in finished {
            // Unless it set off somewhere else meanwhile.
            if let Some(c) = ar.list.iter_mut().find(|a| a.t.id == id).and_then(|a| a.window.as_mut())
                && c.motion == Some(m)
            {
                c.motion = None;
            }
        }
        ar.leaving.extend(still);
        let idle = ar.leaving.is_empty() && !ar.list.iter().any(|a| a.window.as_ref().is_some_and(|c| c.motion.is_some()));
        if idle {
            ar.frames.stop();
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
        on!(on_cancel, |c, id: i32| c.cancel_transfer(id as TransferId));
        on!(on_put_away, |c, id: i32| c.put_away(id as TransferId));
        // A request: the window shows it whole, with Accept, and the card steps aside for it.
        on!(on_answer, |c, id: i32| c.answer_from_card(id as TransferId));
        on!(on_decline, |c, id: i32| c.answer(id as TransferId, false, false));
        on!(on_open, |c, id: i32| c.open_arrival(id as TransferId));
        on!(on_reveal, |c, id: i32| c.reveal_arrival(id as TransferId));
        on!(on_copy, |c, id: i32| c.copy_arrival(id as TransferId));
        on!(on_show, |c, id: i32, i: i32| c.show_arrival_item(id as TransferId, i as usize));
        on!(on_drag, |c, id: i32, i: i32| c.drag_arrival_item(id as TransferId, i as usize));
        // Its height changed after it was placed: place the cards again.
        on!(on_resized, |c| c.place_cards());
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
        on!(on_arrival_cancel, |c, id: i32| c.cancel_transfer(id as TransferId));
        on!(on_arrival_hide, |c, id: i32| c.put_away(id as TransferId));
        on!(on_arrival_dismiss, |c, id: i32| c.put_away(id as TransferId));
        on!(on_arrival_open_all, |c, id: i32| c.open_arrival(id as TransferId));
        on!(on_arrival_reveal, |c, id: i32| c.reveal_arrival(id as TransferId));
        on!(on_arrival_copy, |c, id: i32| c.copy_arrival(id as TransferId));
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
        let gone = {
            let mut ar = self.arrivals.borrow_mut();
            match ar.list.iter().position(|a| a.t.id == id) {
                Some(i) if ar.list[i].t.state.is_final() => ar.list.remove(i).window,
                Some(i) => {
                    ar.list[i].hidden = true;
                    None
                }
                None => None,
            }
        };
        if let Some(c) = gone {
            self.retire(c);
        }
        self.show_arrivals();
        // A request put out of the way is still waiting for an answer: a notification reminds,
        // if it's still waiting a little before the sender stops waiting, and nobody is looking
        // at the window. Not at once: closing it was asking for it to wait.
        if self.arrivals.borrow().list.iter().any(|a| a.t.id == id && a.t.state == TransferState::Waiting) {
            let now = Instant::now();
            let asked = self.st.borrow().asked_at.get(&id).copied().unwrap_or(now);
            // Closed late on: never straight after the click, and not at all once there'd be no
            // time left to answer it.
            let at = (asked + REMIND_AFTER).max(now + REMIND_GAP);
            if at + REMIND_GAP > asked + zipp_core::engine::DECISION {
                return;
            }
            let weak = self.weak();
            slint::Timer::single_shot(at - now, move || {
                if let Some(c) = weak.upgrade()
                    && !c.window_in_use()
                {
                    c.request_out_of_sight(id);
                }
            });
        }
    }

    /// The cards of what's arriving or arrived (`requests` false), or of requests (true), as
    /// each one's close button would (from the tray menu: the cards never take the keyboard
    /// themselves).
    pub fn put_away_cards(&self, requests: bool) {
        let ids: Vec<TransferId> = self.arrivals.borrow().list.iter().filter(|a| !a.hidden && (a.t.state == TransferState::Waiting) == requests).map(|a| a.t.id).collect();
        for id in ids {
            self.put_away(id);
        }
    }

    /// Puts what arrived on the clipboard, to paste into another app: the files, as if copied in
    /// the file manager, and a lone photo as a picture too, for apps that paste pictures. The
    /// card says "Copied", then goes.
    fn copy_arrival(&self, id: TransferId) {
        let paths = {
            let mut ar = self.arrivals.borrow_mut();
            let Some(a) = ar.list.iter_mut().find(|a| a.t.id == id) else { return };
            // A second click while it's still being read does nothing.
            if a.copying || a.t.saved_to.is_empty() {
                return;
            }
            a.copying = true;
            a.copy_failed = false;
            a.copy_note.clear();
            a.t.saved_to.clone()
        };
        self.show_arrivals();
        self.copy_received(paths, move |c, r| c.copied(id, r));
    }

    /// Puts received files on the clipboard, as if copied in the file manager, and a lone photo
    /// as a picture too, for apps that paste pictures. Used by the card, Transfers and History
    /// alike. A big photo takes a moment to read, so that's done off the UI thread; if anything
    /// else is copied meanwhile (here or in another app), that wins and this one is dropped as
    /// [`CopyResult::Overtaken`].
    pub(crate) fn copy_received(&self, paths: Vec<PathBuf>, done: impl FnOnce(&Controller, CopyResult) + Send + 'static) {
        let turn = {
            let mut ar = self.arrivals.borrow_mut();
            ar.copy_turn += 1;
            ar.copy_turn
        };
        // 0: this system can't say whether anything else was copied meanwhile.
        let stamp = Some(self.shell.clipboard_stamp()).filter(|s| *s != 0);
        // Kept where both the reader and a failure to start it can reach it.
        let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(done)));
        let theirs = slot.clone();
        let files = paths.clone();
        let read = std::thread::Builder::new().name("zipp-copy".into()).spawn(move || {
            let ready = ready_to_copy(&files);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(c) = crate::current() else { return };
                let Some(done) = theirs.lock().unwrap().take() else { return };
                c.hand_to_clipboard(ready, turn, stamp, CLIPBOARD_TRIES, Box::new(done));
            });
        });
        if read.is_err()
            && let Some(done) = slot.lock().unwrap().take()
        {
            self.hand_to_clipboard(ready_to_copy(&paths), turn, None, CLIPBOARD_TRIES, Box::new(done));
        }
    }

    /// Puts what [`ready_to_copy`] found on the clipboard, and tells `done` how it went. A
    /// newer copy here wins; one in another app is checked for with the clipboard in hand, so
    /// nothing can slip in between. Another app holding the clipboard for a moment (a clipboard
    /// manager reading what was just copied) is waited out a few times, on a timer rather than
    /// by stopping the window.
    fn hand_to_clipboard(&self, ready: Ready, turn: u64, stamp: Option<u32>, tries: u32, done: CopyDone) {
        let (there, missing, picture) = &ready;
        let r = if there.is_empty() {
            CopyResult::Gone
        } else if self.arrivals.borrow().copy_turn != turn {
            CopyResult::Superseded
        } else {
            match self.shell.copy_files(there, picture.as_ref(), stamp) {
                CopyResult::Copied if *missing > 0 => CopyResult::Partly(*missing),
                r => r,
            }
        };
        if r == CopyResult::Busy && tries > 1 {
            let weak = self.weak();
            slint::Timer::single_shot(clipboard_pause(tries), move || {
                if let Some(c) = weak.upgrade() {
                    c.hand_to_clipboard(ready, turn, stamp, tries - 1, done);
                }
            });
            return;
        }
        done(self, r);
    }

    /// Says on the card how it went: not with a toast, which would show in Zipp's window,
    /// usually closed while a card is up. Superseded (copied again since, here): the card just
    /// goes back to its plain Copy.
    fn copied(&self, id: TransferId, r: CopyResult) {
        if let Some(a) = self.arrivals.borrow_mut().list.iter_mut().find(|a| a.t.id == id) {
            a.copying = false;
            a.copied = matches!(r, CopyResult::Copied | CopyResult::Partly(_));
            a.copy_failed = matches!(r, CopyResult::Busy | CopyResult::Failed | CopyResult::Overtaken);
            if r == CopyResult::Gone && a.gone == Gone::No {
                a.gone = Gone::Moved;
            }
            a.copy_note = r.note(a.t.saved_to.len());
        }
        self.show_arrivals();
        // Only a copy of everything puts the card away: one that left files out stays to say so.
        if r != CopyResult::Copied {
            return;
        }
        let weak = self.weak();
        // Long enough to see it worked; then the card has done its job.
        slint::Timer::single_shot(COPIED_FOR, move || {
            if let Some(c) = weak.upgrade() {
                let still = c.arrivals.borrow().list.iter().any(|a| a.t.id == id && a.copied);
                if still {
                    c.put_away(id);
                }
            }
        });
    }

    /// Opens what arrived; once it has, the card has done its job. With none of it there any
    /// more, or if it couldn't be opened, the card stays and says so, rather than going as if it
    /// had opened. Whether it's there is looked at off this thread.
    fn open_arrival(&self, id: TransferId) {
        let paths = self.arrivals.borrow().list.iter().find(|a| a.t.id == id).map(|a| a.t.saved_to.clone()).unwrap_or_default();
        self.open_saved(paths, move |c, r| c.arrival_opened(id, false, r));
    }

    fn reveal_arrival(&self, id: TransferId) {
        let paths = self.arrivals.borrow().list.iter().find(|a| a.t.id == id).map(|a| a.t.saved_to.clone()).unwrap_or_default();
        self.reveal_saved(paths, move |c, r| c.arrival_opened(id, true, r));
    }

    /// What came of opening (or showing) what a card is for.
    fn arrival_opened(&self, id: TransferId, reveal: bool, r: Opened) {
        match r {
            Opened::Yes | Opened::Folder => {
                if r == Opened::Folder {
                    let n = self.arrivals.borrow().list.iter().find(|a| a.t.id == id).map_or(1, |a| a.t.saved_to.len());
                    self.say_opened(true, n, r);
                }
                if reveal || !self.shell.touch() {
                    self.put_away(id);
                }
            }
            Opened::Gone(g) => {
                if let Some(a) = self.arrivals.borrow_mut().list.iter_mut().find(|a| a.t.id == id) {
                    a.gone = if g == Gone::No { Gone::Moved } else { g };
                }
                self.show_arrivals();
            }
            // The system said no: the card stays and says so, to try again or to use its other
            // actions.
            Opened::Failed => {
                let one = self.arrivals.borrow().list.iter().find(|a| a.t.id == id).is_some_and(|a| a.t.saved_to.len() == 1);
                self.card_note(id, match (reveal, one) {
                    (true, _) => "Couldn't show where it was saved.",
                    (false, true) => "Couldn't open it.",
                    (false, false) => "Couldn't open them.",
                });
            }
        }
    }

    /// A line on a card saying what didn't work, where a copy's would go.
    fn card_note(&self, id: TransferId, text: &str) {
        if let Some(a) = self.arrivals.borrow_mut().list.iter_mut().find(|a| a.t.id == id) {
            a.copy_note = text.to_owned();
        }
        self.show_arrivals();
    }

    /// The `i`th preview, full size, in its own app (or the phone's preview).
    fn show_arrival_item(&self, id: TransferId, i: usize) {
        let path = {
            let ar = self.arrivals.borrow();
            ar.list.iter().find(|a| a.t.id == id).and_then(|a| a.items.iter().filter(|it| it.image.is_some()).nth(i).map(|it| it.path.clone()))
        };
        // Looked for off this thread first; if it went, or won't open, the card says so.
        if let Some(p) = path {
            self.open_saved(vec![p], move |c, r| {
                let note = match r {
                    Opened::Yes | Opened::Folder => return,
                    Opened::Gone(Gone::Unreachable) => "Where it was saved can't be reached right now.",
                    Opened::Gone(_) => "That one was moved or deleted.",
                    Opened::Failed => "Couldn't open it.",
                };
                c.card_note(id, note);
            });
        }
    }

    /// The `i`th preview, dragged out of its card into another app. Once it lands there the card
    /// has done its job and goes.
    fn drag_arrival_item(&self, id: TransferId, i: usize) {
        let found = {
            let ar = self.arrivals.borrow();
            ar.list.iter().find(|a| a.t.id == id).and_then(|a| {
                let path = a.items.iter().filter(|it| it.image.is_some()).nth(i).map(|it| it.path.clone())?;
                Some((path, a.window.as_ref()?.w.clone_strong()))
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
        let windows: Vec<CardWindow> = {
            let mut ar = self.arrivals.borrow_mut();
            ar.frames.stop();
            let leaving: Vec<CardWindow> = ar.leaving.drain(..).map(|l| l.w).collect();
            ar.list.iter_mut().filter_map(|a| a.window.take()).map(|c| c.w).chain(leaving).collect()
        };
        for w in windows {
            let _ = w.hide();
        }
    }

    /// Whether a card is on screen, or on its way (the UI is running even with the main window
    /// closed).
    pub fn has_cards(&self) -> bool {
        let ar = self.arrivals.borrow();
        !ar.leaving.is_empty() || ar.list.iter().any(|a| a.window.is_some())
    }

    /// Whether a card for something arriving or arrived (not a request) is on screen.
    pub fn has_arrival_cards(&self) -> bool {
        self.arrivals.borrow().list.iter().any(|a| a.window.is_some() && a.t.state != TransferState::Waiting)
    }

    /// Whether this transfer has a card on screen, or one about to come in.
    pub(crate) fn card_for(&self, id: TransferId) -> CardFor {
        let ar = self.arrivals.borrow();
        let Some((a, c)) = ar.list.iter().find(|a| a.t.id == id).and_then(|a| a.window.as_ref().map(|c| (a, c))) else { return CardFor::No };
        match c.at {
            Some(_) => CardFor::Shown,
            // Ready and not waiting its moment, yet not placed: there was no room for it.
            None if c.ready && !holds_back(a, c) => CardFor::No,
            None => CardFor::Coming,
        }
    }

    /// Says a finished transfer's notification if its card doesn't come in after all.
    pub(crate) fn owe_notice(&self, id: TransferId, title: String, body: String) {
        if let Some(a) = self.arrivals.borrow_mut().list.iter_mut().find(|a| a.t.id == id) {
            a.owed = Some((title, body));
        }
    }

    /// Whether a request's card is on screen.
    pub fn has_request_card(&self) -> bool {
        self.arrivals.borrow().list.iter().any(|a| a.window.is_some() && a.t.state == TransferState::Waiting)
    }
}

/// A new card waits a moment (HOLD at most) before it comes in, so it comes in whole: most
/// photos take less than that to arrive, and then it shows them rather than a progress bar that
/// turns into a short card that then grows. One taking longer shows its progress after the wait.
/// A card being placed: which, its window, where it is and how it's moving.
type Placing = (TransferId, CardWindow, Option<(i32, i32)>, Option<Motion>);

fn holds_back(a: &Arrival, c: &Card) -> bool {
    // A request is shown at once: someone is waiting for an answer.
    let moving = !a.t.state.is_final() && a.t.state != TransferState::Waiting;
    // Done can come before the news that its last file landed: go by what was offered.
    let previewing = a.t.state == TransferState::Done && a.t.photos > 0 && a.items.iter().all(|it| it.image.is_none());
    (moving || previewing) && c.made.elapsed() < HOLD && !c.w.window().is_visible()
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
            sent_from: Vec::new(),
            skipped: 0,
            finishing: false,
            stalled: false,
            unconfirmed: false,
            code: None,
            no_code: false,
            link: None,
            fingerprint: String::new(),
            number: [0; 16],
            addr: None,
            line: None,
        }
    }

    #[test]
    fn titles_say_what_is_coming() {
        assert_eq!(what(&info("Holiday", 12, 9, 3)), "12 photos and videos");
        assert_eq!(detail(&info("Holiday", 12, 9, 3)), "Holiday");
        assert_eq!(what(&info("IMG_1.jpg and 2 more", 3, 3, 0)), "3 photos");
        assert_eq!(detail(&info("IMG_1.jpg and 2 more", 3, 3, 0)), "");
        assert_eq!(what(&info("IMG_1.jpg", 1, 1, 0)), "IMG_1.jpg");
        assert_eq!(what(&info("Work", 4, 1, 0)), "Work");
        assert_eq!(detail(&info("Work", 4, 1, 0)), "4 files");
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
