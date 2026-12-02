//! Zipp codes in the window: showing this device's (as QR codes), using one read off another
//! device, and sharing as a link.

use crate::{App, Controller, NoticeKind, Pick, kind_code};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};
use std::path::PathBuf;
use std::time::Instant;
use zipp_core::code::{Link, Purpose};
use zipp_core::engine::{Peer, ShareInfo};

/// The code dialog's tabs.
const TAB_SHARE: i32 = 2;

#[derive(Default)]
pub(crate) struct Codes {
    /// The code on show, and when it runs out.
    showing: Option<(Link, Instant, Instant)>,
    /// Shared as a link.
    share: Option<ShareInfo>,
    downloads: u32,
    /// A code read off another device, waiting for a yes.
    found: Option<Link>,
    busy: bool,
    error: String,
}

fn purpose_of(tab: i32) -> Option<Purpose> {
    match tab {
        0 => Some(Purpose::Pair),
        1 => Some(Purpose::Once),
        _ => None,
    }
}

/// A QR code, dark on white, a few pixels a module so it stays crisp however it's scaled.
fn qr_image(text: &str) -> Image {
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
                c.shell.copy_text(&t);
                c.toast("Code copied. On the other computer, paste it into Add device.");
            }
        });
        on!(on_close_code, |c| c.end_codes());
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
            let url = c.codes.borrow().share.as_ref().map(|s| s.url.clone());
            if let Some(u) = url {
                c.shell.copy_text(&u);
                c.toast("Link copied");
            }
        });
        on!(on_stop_share, |c| {
            c.engine.stop_sharing();
            c.codes.borrow_mut().share = None;
            c.refresh_share();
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
        on!(on_found_confirm, |c| c.use_found());
        on!(on_found_cancel, |c| {
            {
                let mut s = c.codes.borrow_mut();
                s.found = None;
                s.busy = false;
                s.error.clear();
            }
            c.with_app(|a| a.set_found_open(false));
        });
    }

    fn with_app<T>(&self, f: impl FnOnce(&App) -> T) -> Option<T> {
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
        for p in [Purpose::Pair, Purpose::Once] {
            if purpose_of(tab) != Some(p) {
                self.engine.hide_code(p);
            }
        }
        let shown = purpose_of(tab).map(|p| {
            let (link, expires) = self.engine.show_code(p);
            (link, Instant::now(), expires)
        });
        let image = shown.as_ref().map(|(l, _, _)| qr_image(&l.to_text()));
        self.codes.borrow_mut().showing = shown;
        self.with_app(|a| {
            a.set_code_tab(tab);
            if let Some(i) = image {
                a.set_code_image(i);
            }
        });
        self.tick_code();
        self.refresh_share();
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

    /// The dialog closed, or the window: no code works now, and sharing stops.
    pub(crate) fn end_codes(&self) {
        self.engine.hide_code(Purpose::Pair);
        self.engine.hide_code(Purpose::Once);
        let sharing = {
            let mut c = self.codes.borrow_mut();
            c.showing = None;
            c.share.take().is_some()
        };
        if sharing {
            self.engine.stop_sharing();
        }
        self.with_app(|a| a.set_code_open(false));
        self.refresh_share();
    }

    fn share(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        match self.engine.share(&paths) {
            Ok(info) => {
                crate::arrive::make_share_previews(info.previews.clone(), self.shell.thumbnailer());
                let image = qr_image(&info.url);
                {
                    let mut c = self.codes.borrow_mut();
                    c.share = Some(info);
                    c.downloads = 0;
                }
                self.open();
                self.with_app(|a| {
                    a.set_share_image(image);
                    a.set_found_open(false);
                    a.set_code_open(true);
                });
                self.show_tab(TAB_SHARE);
            }
            Err(e) => self.toast(&format!("Couldn't share that: {e}")),
        }
    }

    pub(crate) fn refresh_share(&self) {
        let (info, downloads) = {
            let c = self.codes.borrow();
            (c.share.clone(), c.downloads)
        };
        self.with_app(|a| {
            a.set_sharing(info.is_some());
            if let Some(s) = &info {
                a.set_share_url(s.url.clone().into());
                a.set_share_title(if s.files == 1 { format!("Sharing {}", s.title) } else { format!("Sharing {} files", s.files) }.into());
                let count = match downloads {
                    0 => "no downloads yet".to_owned(),
                    1 => "1 download".to_owned(),
                    n => format!("{n} downloads"),
                };
                a.set_share_detail(format!("{} · {count}", zipp_core::engine::human_bytes(s.bytes)).into());
            }
        });
    }

    pub(crate) fn downloaded(&self, count: u32) {
        let sharing = {
            let mut c = self.codes.borrow_mut();
            c.downloads = count;
            c.share.is_some()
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
            self.toast("That isn't a Zipp code");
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
        {
            let mut c = self.codes.borrow_mut();
            c.found = Some(link);
            c.busy = false;
            c.error.clear();
        }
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

    fn use_found(&self) {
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
                self.engine.pair(link);
            }
            Purpose::Once => {
                let staged = std::mem::take(&mut self.st.borrow_mut().staged);
                if !staged.is_empty() {
                    self.refresh_staged();
                    self.send_once(&link, staged);
                    return;
                }
                let Some(win) = self.win.borrow().as_ref().map(|w| w.win.clone_strong()) else { return };
                let weak = self.weak();
                self.shell.pick_to_send(
                    win.window(),
                    Pick::Any,
                    Box::new(move |paths| {
                        if let Some(c) = weak.upgrade()
                            && !paths.is_empty()
                        {
                            c.send_once(&link, paths);
                        }
                    }),
                );
            }
        }
    }

    fn send_once(&self, link: &Link, paths: Vec<PathBuf>) {
        self.codes.borrow_mut().found = None;
        self.engine.send_invited(link, paths);
        self.st.borrow_mut().page = 1;
        self.with_app(|a| {
            a.set_found_open(false);
            a.set_page(1);
        });
    }

    /// Using another device's pairing code finished.
    pub(crate) fn paired(&self, result: Result<Peer, String>) {
        match result {
            Ok(peer) => {
                self.codes.borrow_mut().found = None;
                self.with_app(|a| a.set_found_open(false));
                self.toast(&format!("{} is now one of yours", peer.name));
            }
            Err(e) => {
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
    pub(crate) fn code_used(&self, purpose: Purpose, peer: Peer) {
        let tab = if purpose == Purpose::Pair { 0 } else { 1 };
        let showing = self.with_app(|a| a.get_code_open() && a.get_code_tab() == tab).unwrap_or(false);
        if showing {
            self.codes.borrow_mut().showing = None;
            self.with_app(|a| a.set_code_open(false));
        }
        let text = match purpose {
            Purpose::Pair => format!("{} is now one of yours", peer.name),
            Purpose::Once => format!("{} is sending you something", peer.name),
        };
        if purpose == Purpose::Once {
            self.st.borrow_mut().page = 1;
            self.with_app(|a| a.set_page(1));
        }
        if self.window_visible() {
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
