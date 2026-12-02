//! Windows' side of the UI: file pickers, the clipboard, Explorer, the Run key, the user's date
//! format, the theme and accent, and the title bar.

use std::path::{Path, PathBuf};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{COLORREF, FILETIME, GlobalFree, HANDLE, HGLOBAL, HWND, POINT, RECT, SYSTEMTIME};
use windows::Win32::Globalization::{DATE_SHORTDATE, ENUM_DATE_FORMATS_FLAGS, GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_CLOAK, DWMWA_COLOR_DEFAULT, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DWMWINDOWATTRIBUTE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW, SetClipboardData};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GetProcessHeap, GlobalAlloc, GlobalLock, GlobalUnlock, HEAP_FLAGS, HeapCompact, SETPROCESSWORKINGSETSIZEEX_FLAGS, SetProcessWorkingSetSizeEx,
};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, KEY_READ};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    DROPFILES, DragQueryFileW, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, HDROP, IFileOpenDialog,
    ILCreateFromPathW, ILFree, IShellItem, SHOpenFolderAndSelectItems, SIGDN_FILESYSPATH, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GWL_EXSTYLE, GetWindowLongPtrW, IsIconic, LWA_ALPHA, SPI_GETCLIENTAREAANIMATION, SPI_GETWORKAREA, SW_RESTORE,
    SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, ShowWindow, SystemParametersInfoW, WS_EX_APPWINDOW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PCSTR, PCWSTR, w};
use zipp_ui::{CardCorner, NoticeKind, Rgb, Shell};

use crate::util::{self, RegKey, wide, wide_path};

pub struct WinShell;

const PERSONALIZE: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

pub fn hwnd(window: &slint::Window) -> Option<HWND> {
    let handle = window.window_handle();
    match handle.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

fn set_attr<T>(hwnd: HWND, attr: DWMWINDOWATTRIBUTE, value: &T) {
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, attr, value as *const T as *const _, std::mem::size_of::<T>() as u32);
    }
}

fn colorref(c: Rgb) -> COLORREF {
    COLORREF(c.0 as u32 | (c.1 as u32) << 8 | (c.2 as u32) << 16)
}

pub fn dark() -> bool {
    // Development builds can be shown in either theme without changing Windows' setting.
    #[cfg(debug_assertions)]
    if let Ok(t) = std::env::var("ZIPP_THEME") {
        return t == "dark";
    }
    // Missing on old builds: those only had light apps.
    RegKey::open(HKEY_CURRENT_USER, PERSONALIZE, KEY_READ).and_then(|k| k.dword("AppsUseLightTheme")).is_some_and(|v| v == 0)
}

/// Dark or light context menus (the tray menu), to match the system.
pub fn set_menu_theme(dark: bool) {
    // uxtheme exports these by ordinal only: SetPreferredAppMode (135) and FlushMenuThemes (136).
    // Windows' own apps use them for dark context menus. Where they're missing, menus stay light.
    type SetMode = unsafe extern "system" fn(i32) -> i32;
    type Flush = unsafe extern "system" fn();
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        let Ok(lib) = LoadLibraryW(w!("uxtheme.dll")) else { return };
        let (Some(set), Some(flush)) = (GetProcAddress(lib, PCSTR(135 as *const u8)), GetProcAddress(lib, PCSTR(136 as *const u8))) else { return };
        let set: SetMode = std::mem::transmute(set);
        let flush: Flush = std::mem::transmute(flush);
        // 2: always dark, 3: always light.
        set(if dark { 2 } else { 3 });
        flush();
    }
}

/// The paths an open dialog returned.
fn pick(parent: &slint::Window, folder: bool, title: &str) -> Vec<PathBuf> {
    unsafe {
        let Ok(dlg) = CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) else { return Vec::new() };
        let mut opts = dlg.GetOptions().unwrap_or_default() | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
        opts |= if folder { FOS_PICKFOLDERS } else { FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST };
        let _ = dlg.SetOptions(opts);
        let t = wide(title);
        let _ = dlg.SetTitle(PCWSTR(t.as_ptr()));
        if dlg.Show(hwnd(parent)).is_err() {
            return Vec::new();
        }
        let Ok(items) = dlg.GetResults() else { return Vec::new() };
        let n = items.GetCount().unwrap_or(0);
        (0..n).filter_map(|i| items.GetItemAt(i).ok()).filter_map(|it: IShellItem| item_path(&it)).collect()
    }
}

fn item_path(it: &IShellItem) -> Option<PathBuf> {
    unsafe {
        let p = it.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// A Unix time as a local SYSTEMTIME.
fn local(unix: i64) -> Option<SYSTEMTIME> {
    let ticks = (unix.checked_mul(10_000_000)?).checked_add(116_444_736_000_000_000)? as u64;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    unsafe {
        let mut utc = SYSTEMTIME::default();
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        let mut l = SYSTEMTIME::default();
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut l).ok()?;
        Some(l)
    }
}

fn days(t: &SYSTEMTIME) -> i64 {
    // Days since a fixed point, enough to tell "today" from "yesterday" across month ends.
    let (y, m, d) = (t.wYear as i64, t.wMonth as i64, t.wDay as i64);
    let (y, m) = if m <= 2 { (y - 1, m + 12) } else { (y, m) };
    365 * y + y / 4 - y / 100 + y / 400 + (153 * (m - 3) + 2) / 5 + d
}

fn time_text(t: &SYSTEMTIME) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetTimeFormatEx(PCWSTR::null(), TIME_NOSECONDS, Some(t), PCWSTR::null(), Some(&mut buf)) };
    if n == 0 { format!("{:02}:{:02}", t.wHour, t.wMinute) } else { util::from_wide(&buf) }
}

fn date_text(t: &SYSTEMTIME, flags: ENUM_DATE_FORMATS_FLAGS) -> String {
    let mut buf = [0u16; 80];
    let n = unsafe { GetDateFormatEx(PCWSTR::null(), flags, Some(t), PCWSTR::null(), Some(&mut buf), PCWSTR::null()) };
    if n == 0 { format!("{}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay) } else { util::from_wide(&buf) }
}

/// Copies `data` into memory the clipboard takes over. The clipboard must be open.
unsafe fn put_on_clipboard(format: u32, data: &[u8]) -> bool {
    unsafe {
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1)) else { return false };
        let p = GlobalLock(mem) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(mem));
            return false;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        let _ = GlobalUnlock(mem);
        // On success the clipboard owns the memory.
        if SetClipboardData(format, Some(HANDLE(mem.0))).is_err() {
            let _ = GlobalFree(Some(mem));
            return false;
        }
        true
    }
}

/// Files as Explorer puts them on the clipboard (CF_HDROP): a DROPFILES header, then each path
/// ending in a nul, then one more nul.
fn drop_files(files: &[&PathBuf]) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    let header = std::mem::size_of::<DROPFILES>();
    let df = DROPFILES { pFiles: header as u32, pt: POINT::default(), fNC: BOOL(0), fWide: BOOL(1) };
    let mut out = vec![0u8; header];
    unsafe { std::ptr::copy_nonoverlapping(&df as *const DROPFILES as *const u8, out.as_mut_ptr(), header) };
    for f in files {
        for unit in f.as_os_str().encode_wide().chain(Some(0)) {
            out.extend(unit.to_le_bytes());
        }
    }
    out.extend(0u16.to_le_bytes());
    out
}

/// A picture as a device-independent bitmap (CF_DIB): 32 bits a pixel, rows bottom up. Apps that
/// ignore the fourth byte get see-through parts over white.
fn dib(t: &zipp_ui::Thumb) -> Vec<u8> {
    let (w, h) = (t.width as usize, t.height as usize);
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

impl Shell for WinShell {
    fn pick_files(&self, parent: &slint::Window) -> Vec<PathBuf> {
        pick(parent, false, "Choose files to send")
    }

    fn pick_folder(&self, parent: &slint::Window, title: &str) -> Option<PathBuf> {
        pick(parent, true, title).into_iter().next()
    }

    fn clipboard_files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        unsafe {
            if OpenClipboard(Some(crate::host::hwnd())).is_err() {
                return out;
            }
            if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
                let drop = HDROP(h.0);
                let n = DragQueryFileW(drop, u32::MAX, None);
                for i in 0..n {
                    let len = DragQueryFileW(drop, i, None) as usize;
                    let mut buf = vec![0u16; len + 1];
                    DragQueryFileW(drop, i, Some(&mut buf));
                    out.push(PathBuf::from(util::from_wide(&buf)));
                }
            }
            let _ = CloseClipboard();
        }
        out
    }

    fn copy_text(&self, text: &str) {
        let w = wide(text);
        unsafe {
            if OpenClipboard(Some(crate::host::hwnd())).is_err() {
                return;
            }
            let _ = EmptyClipboard();
            if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) {
                let p = GlobalLock(mem) as *mut u16;
                if !p.is_null() {
                    std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                    let _ = GlobalUnlock(mem);
                    // On success the clipboard owns the memory.
                    if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0))).is_err() {
                        let _ = GlobalFree(Some(HGLOBAL(mem.0)));
                    }
                }
            }
            let _ = CloseClipboard();
        }
    }

    fn reveal(&self, path: &Path) {
        if !path.exists() {
            if let Some(dir) = path.parent() {
                self.open_dir(dir);
            }
            return;
        }
        let p = wide_path(path);
        unsafe {
            let pidl: *mut ITEMIDLIST = ILCreateFromPathW(PCWSTR(p.as_ptr()));
            if pidl.is_null() {
                return;
            }
            let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
            ILFree(Some(pidl));
        }
    }

    fn open_file(&self, path: &Path) {
        // Never a program, whoever asks: those are shown in their folder for the person to decide.
        if zipp_ui::runs_as_program(path) || !path.is_file() {
            return self.reveal(path);
        }
        let p = wide_path(path);
        let r = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(p.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
        // 32 or less is a failure (no app for it, or it went away): show it instead.
        if r.0 as usize <= 32 {
            self.reveal(path);
        }
    }

    fn open_url(&self, url: &str) {
        // Checked again here: only a web address ever reaches the shell, never a file or an
        // app's own scheme.
        let Some(url) = zipp_core::proto::clean_link(url) else { return };
        let u: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
        unsafe {
            ShellExecuteW(None, w!("open"), PCWSTR(u.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
    }

    fn open_dir(&self, path: &Path) {
        // "explore" only opens folders, so a path that turned out to be a program never runs.
        let p = wide_path(path);
        unsafe {
            ShellExecuteW(None, w!("explore"), PCWSTR(p.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
    }

    fn set_launch_at_login(&self, on: bool) -> Result<(), String> {
        let key = RegKey::create(HKEY_CURRENT_USER, util::RUN_KEY).ok_or("the Run key couldn't be opened")?;
        let ok = if on { key.set_string(util::RUN_VALUE, &format!("\"{}\" --background", util::exe_path())) } else { key.delete_value(util::RUN_VALUE) };
        if ok { Ok(()) } else { Err("Windows refused the change".into()) }
    }

    fn format_time(&self, unix: i64) -> String {
        let Some(t) = local(unix) else { return String::new() };
        let now = unsafe { GetLocalTime() };
        match days(&now) - days(&t) {
            0 => time_text(&t),
            1 => format!("Yesterday {}", time_text(&t)),
            // DATE_MONTHDAY: the locale's "3 November" / "November 3".
            _ if t.wYear == now.wYear => date_text(&t, ENUM_DATE_FORMATS_FLAGS(0x80)),
            _ => date_text(&t, DATE_SHORTDATE),
        }
    }

    fn system_dark(&self) -> bool {
        dark()
    }

    fn animations(&self) -> bool {
        let mut on = BOOL(1);
        let ok = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) };
        ok.is_err() || on.as_bool()
    }

    fn style_window(&self, window: &slint::Window, dark: bool, background: Rgb) {
        let Some(h) = hwnd(window) else { return };
        set_attr(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &BOOL::from(dark));
        // The title bar takes the page colour, so the window reads as one surface (Windows 11).
        set_attr(h, DWMWA_CAPTION_COLOR, &colorref(background));
        set_attr(h, DWMWA_TEXT_COLOR, &colorref(if dark { (0xe8, 0xe8, 0xea) } else { (0x1a, 0x1a, 0x1c) }));
    }

    fn card_corner(&self) -> Option<CardCorner> {
        // The main screen's work area, which leaves out the taskbar wherever it sits.
        let mut area = RECT::default();
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut area as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) }.ok()?;
        let (mut dx, mut dy) = (96u32, 96u32);
        unsafe {
            let m = MonitorFromPoint(POINT { x: area.left, y: area.top }, MONITOR_DEFAULTTOPRIMARY);
            let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        }
        Some(CardCorner { x: area.right, y: area.bottom, top: area.top, scale: dx.max(96) as f32 / 96.0 })
    }

    fn style_card(&self, window: &slint::Window) {
        let Some(h) = hwnd(window) else { return };
        let dark = dark();
        set_attr(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &BOOL::from(dark));
        set_attr(h, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND);
        // A quiet rim to go with the card's darker grey: Windows' own is lighter (#2f2f2f).
        // Light cards keep Windows' rim.
        let rim = if dark { colorref((0x26, 0x26, 0x26)).0 } else { DWMWA_COLOR_DEFAULT };
        set_attr(h, DWMWA_BORDER_COLOR, &rim);
        unsafe {
            // Never takes the focus from what the person is doing, and stays out of Alt+Tab.
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            let ex = (ex | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0) & !WS_EX_APPWINDOW.0;
            SetWindowLongPtrW(h, GWL_EXSTYLE, ex as isize);
        }
    }

    fn show_card(&self, window: &slint::Window, alpha: f32, show: &mut dyn FnMut()) {
        // Showing a window gives it winit's own extended styles again: no longer layered (so
        // not faded), and able to take the focus. Hidden from the screen by DWM meanwhile, it
        // gets ours back before anyone can see it.
        let h = hwnd(window);
        if let Some(h) = h {
            set_attr(h, DWMWA_CLOAK, &BOOL(1));
        }
        show();
        self.style_card(window);
        self.card_alpha(window, alpha);
        if let Some(h) = h {
            set_attr(h, DWMWA_CLOAK, &BOOL(0));
        }
    }

    fn card_alpha(&self, window: &slint::Window, alpha: f32) {
        let Some(h) = hwnd(window) else { return };
        unsafe {
            // A layered window can be see-through as a whole. It stays layered once it has
            // faded in: taking that away again would need the whole card painted afresh.
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            if ex & WS_EX_LAYERED.0 == 0 {
                if alpha >= 1.0 {
                    return;
                }
                SetWindowLongPtrW(h, GWL_EXSTYLE, (ex | WS_EX_LAYERED.0) as isize);
            }
            let _ = SetLayeredWindowAttributes(h, COLORREF(0), (alpha.clamp(0.0, 1.0) * 255.0).round() as u8, LWA_ALPHA);
        }
    }

    fn can_copy_files(&self) -> bool {
        true
    }

    fn copy_files(&self, paths: &[PathBuf], picture: Option<&zipp_ui::Thumb>) -> bool {
        let files: Vec<&PathBuf> = paths.iter().filter(|p| p.exists()).collect();
        if files.is_empty() {
            return false;
        }
        unsafe {
            // Another app may have the clipboard open for a moment (a clipboard manager reading
            // what was just copied): try a few times before giving up.
            let mut tries = 0;
            while OpenClipboard(Some(crate::host::hwnd())).is_err() {
                tries += 1;
                if tries == 8 {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            let _ = EmptyClipboard();
            // As Explorer's Copy puts them: pasted in a folder they're copied, never moved.
            let ok = put_on_clipboard(CF_HDROP.0 as u32, &drop_files(&files));
            put_on_clipboard(RegisterClipboardFormatW(w!("Preferred DropEffect")), &1u32.to_le_bytes());
            if let Some(t) = picture.filter(|t| t.width > 0 && t.height > 0 && t.rgba.len() == t.width as usize * t.height as usize * 4) {
                put_on_clipboard(CF_DIB.0 as u32, &dib(t));
                // A PNG as it is too, so apps that read one keep its transparency.
                if let [one] = files.as_slice()
                    && one.extension().is_some_and(|e| e.eq_ignore_ascii_case("png"))
                    && let Ok(png) = std::fs::read(one)
                {
                    put_on_clipboard(RegisterClipboardFormatW(w!("PNG")), &png);
                }
            }
            let _ = CloseClipboard();
            ok
        }
    }

    fn drag_out(&self, window: &slint::Window, paths: &[PathBuf]) -> bool {
        use windows::Win32::System::Com::IDataObject;
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_NONE, IDropSource, OleInitialize};
        use windows::Win32::UI::Shell::{BHID_DataObject, IShellItemArray, SHCreateShellItemArrayFromIDLists, SHDoDragDrop};
        let pidls: Vec<*mut ITEMIDLIST> = paths
            .iter()
            .filter(|p| p.exists())
            .map(|p| {
                let w = wide_path(p);
                unsafe { ILCreateFromPathW(PCWSTR(w.as_ptr())) }
            })
            .filter(|p| !p.is_null())
            .collect();
        if pidls.is_empty() {
            return false;
        }
        let list: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| *p as *const ITEMIDLIST).collect();
        let dropped = unsafe {
            // Already done by the window for dropping files in; a second call only counts up.
            let _ = OleInitialize(None);
            let drag = || -> windows::core::Result<bool> {
                let items: IShellItemArray = SHCreateShellItemArrayFromIDLists(&list)?;
                let data: IDataObject = items.BindToHandler(None, &BHID_DataObject)?;
                // A copy only: whatever takes it never moves the file out of the downloads.
                // Returns once the button is let go, dropped or not.
                let effect = SHDoDragDrop(hwnd(window), &data, None::<&IDropSource>, DROPEFFECT_COPY)?;
                Ok(effect != DROPEFFECT_NONE)
            };
            let r = drag();
            for p in pidls {
                ILFree(Some(p));
            }
            r
        };
        dropped.unwrap_or(false)
    }

    fn bring_to_front(&self, window: &slint::Window) {
        let Some(h) = hwnd(window) else { return };
        unsafe {
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
            if !SetForegroundWindow(h).as_bool() {
                let f = FLASHWINFO { cbSize: std::mem::size_of::<FLASHWINFO>() as u32, hwnd: h, dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG, uCount: 3, dwTimeout: 0 };
                let _ = FlashWindowEx(&f);
            }
        }
    }

    fn notify(&self, title: &str, body: &str, kind: NoticeKind) {
        crate::host::notify(title, body, kind);
    }

    fn activity(&self, window: Option<&slint::Window>, a: &zipp_ui::Activity) {
        crate::host::activity(window.and_then(hwnd), a);
    }

    fn release_memory(&self) {
        unsafe {
            // Gives large free heap ranges back to Windows instead of keeping them committed.
            if let Ok(heap) = GetProcessHeap() {
                let _ = HeapCompact(heap, HEAP_FLAGS(0));
            }
            // Takes the window's pages out of RAM now it's gone; the ones still used come back
            // on their next use.
            let _ = SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, SETPROCESSWORKINGSETSIZEEX_FLAGS(0));
        }
    }

    fn quit(&self) {
        crate::host::post(crate::host::Action::Quit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_numbers_cross_month_and_year_ends() {
        let d = |y, m, dd| SYSTEMTIME { wYear: y, wMonth: m, wDay: dd, ..Default::default() };
        assert_eq!(days(&d(2026, 3, 1)) - days(&d(2026, 2, 28)), 1);
        assert_eq!(days(&d(2024, 3, 1)) - days(&d(2024, 2, 29)), 1);
        assert_eq!(days(&d(2027, 1, 1)) - days(&d(2026, 12, 31)), 1);
    }

    #[test]
    fn times_format() {
        let s = WinShell;
        let now = zipp_core::store::now_secs();
        assert!(!s.format_time(now).is_empty());
        assert!(s.format_time(now - 86_400).starts_with("Yesterday") || s.format_time(now - 86_400).len() > 3);
        assert!(!s.format_time(1_600_000_000).is_empty());
    }
}
