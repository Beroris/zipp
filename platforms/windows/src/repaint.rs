//! Draws a whole window again when Windows has thrown away what it shows.
//!
//! Slint's software renderer draws only what changed since the last frame, and copies only that
//! to the window. When Windows loses the contents (the window was hidden, the screen's mode
//! changed, the PC slept) nothing in Zipp has changed, so nothing would be copied: the window
//! stays blank, and comes back in pieces as the pointer passes over them. winit passes on every
//! WM_PAINT alike, so the window's messages are looked at before winit gets them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use i_slint_core::lengths::{LogicalPoint, LogicalRect, LogicalSize};
use i_slint_core::window::{WindowAdapter, WindowInner};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetUpdateRect, InvalidateRect};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{PBT_APMRESUMEAUTOMATIC, WM_ACTIVATE, WM_DISPLAYCHANGE, WM_NCDESTROY, WM_PAINT, WM_POWERBROADCAST};

const SUBCLASS_ID: usize = 1;

thread_local! {
    static WATCHED: RefCell<HashMap<isize, Weak<dyn WindowAdapter>>> = RefCell::default();
}

/// Watches a window (the main one, or a card) from here on. Asking again changes nothing. On the
/// interface's own thread.
pub fn watch(hwnd: HWND, window: &slint::Window) {
    let key = hwnd.0 as isize;
    if WATCHED.with(|w| w.borrow().contains_key(&key)) {
        return;
    }
    if unsafe { SetWindowSubclass(hwnd, Some(look), SUBCLASS_ID, 0).as_bool() } {
        WATCHED.with(|w| w.borrow_mut().insert(key, Rc::downgrade(&WindowInner::from_pub(window).window_adapter())));
        // For anything lost before now.
        repaint(hwnd);
    }
}

unsafe extern "system" fn look(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    unsafe {
        match message {
            // A frame Zipp asked for comes with nothing to update (winit asks with
            // RDW_INTERNALPAINT). Anything else is Windows wanting lost contents back.
            WM_PAINT if GetUpdateRect(hwnd, None, false).as_bool() => whole_next_frame(hwnd),
            // Times when the contents can go without Windows saying so: another screen mode,
            // waking from sleep. Coming to the front costs one frame and covers whatever is left.
            WM_DISPLAYCHANGE => repaint(hwnd),
            WM_POWERBROADCAST if wp.0 as u32 == PBT_APMRESUMEAUTOMATIC => repaint(hwnd),
            WM_ACTIVATE if wp.0 & 0xffff != 0 => repaint(hwnd),
            WM_NCDESTROY => {
                let _ = RemoveWindowSubclass(hwnd, Some(look), SUBCLASS_ID);
                WATCHED.with(|w| w.borrow_mut().remove(&(hwnd.0 as isize)));
            }
            _ => {}
        }
        DefSubclassProc(hwnd, message, wp, lp)
    }
}

/// Has Windows send a WM_PAINT for the whole window.
fn repaint(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// Makes the frame about to be drawn a whole one.
fn whole_next_frame(hwnd: HWND) {
    let Some(adapter) = WATCHED.with(|w| w.borrow().get(&(hwnd.0 as isize)).and_then(Weak::upgrade)) else { return };
    let window = adapter.window();
    let size = window.size().to_logical(window.scale_factor());
    // A pixel over, so rounding at a fractional scale can't leave an edge out. The renderer cuts
    // it to the window.
    let all = LogicalRect::new(LogicalPoint::default(), LogicalSize::new(size.width + 1.0, size.height + 1.0));
    adapter.renderer().mark_dirty_region(all.into());
}
