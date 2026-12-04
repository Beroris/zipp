//! Files dragged in from File Explorer. Zipp's own drop target stands in for winit's, so that
//! while a dialog has the window Windows shows its "no" cursor over it, as over any app's
//! dialog, rather than a copy cursor for a drop that would come to nothing. Over the window the
//! picture of what's dragged carries on under the pointer, saying "Send with Zipp" when it would
//! be taken, as File Explorer's own places say "Copy to Documents".

use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;
use std::path::PathBuf;

use windows::Win32::Foundation::{GlobalFree, HWND, POINT, POINTL};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::{CFSTR_DROPDESCRIPTION, CLSID_DragDropHelper, DROPDESCRIPTION, DROPIMAGE_COPY, DROPIMAGE_INVALID, DragQueryFileW, HDROP, IDropTargetHelper};
use windows::core::{Ref, Result, implement};

use crate::util;

/// Takes the window's drops over from winit. Whether it did.
pub fn take(hwnd: HWND) -> bool {
    let target: IDropTarget = Target::new(hwnd).into();
    unsafe {
        // Only one target to a window: winit's goes first. (winit takes back whatever is there
        // when its window goes, which lets this one go too.)
        // That can only fail here for want of memory (winit registered on this window, so OLE
        // is ready and the window is real): tried again at once, then every few seconds until
        // it works (Controller::take_drops).
        let _ = RevokeDragDrop(hwnd);
        RegisterDragDrop(hwnd, &target).is_ok() || RegisterDragDrop(hwnd, &target).is_ok()
    }
}

#[implement(IDropTarget)]
struct Target {
    window: HWND,
    /// What's being dragged has files in it: anything else (text, say) isn't for Zipp.
    files: Cell<bool>,
    /// Draws the picture of what's dragged over the window, as Windows' own windows do.
    helper: Option<IDropTargetHelper>,
    /// What's being dragged, while it's over the window: what the picture says is set on it.
    data: RefCell<Option<IDataObject>>,
    /// Whether the picture says "Send with Zipp" (or what Windows says itself), once set.
    says: Cell<Option<bool>>,
}

impl Target {
    fn new(window: HWND) -> Self {
        let helper = unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) }.ok();
        Target { window, files: Cell::new(false), helper, data: RefCell::new(None), says: Cell::new(None) }
    }

    /// What the picture says: "Send with Zipp" when the drop would be taken; otherwise Windows'
    /// own, which over a dialog is its "no" sign.
    fn say(&self, taken: bool) {
        if self.says.replace(Some(taken)) == Some(taken) {
            return;
        }
        let data = self.data.borrow().clone();
        if let Some(d) = data {
            describe(&d, taken);
        }
    }

    /// Gone, or dropped: the picture is Windows' own again over whatever it goes to next.
    fn done(&self) {
        self.say(false);
        self.says.set(None);
        self.data.replace(None);
    }
}

/// Files as Explorer drags them: a list of paths (CF_HDROP) in memory.
fn files_format() -> FORMATETC {
    FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 }
}

/// What the picture of a drag says under it.
fn description_format() -> FORMATETC {
    let format = unsafe { RegisterClipboardFormatW(CFSTR_DROPDESCRIPTION) } as u16;
    FORMATETC { cfFormat: format, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 }
}

/// Sets what the picture of the drag says: "Send with Zipp", or nothing of Zipp's.
fn describe(data: &IDataObject, taken: bool) {
    let put = |s: &str| {
        let mut buf = [0u16; 260];
        s.encode_utf16().take(259).enumerate().for_each(|(i, c)| buf[i] = c);
        buf
    };
    let mut d = DROPDESCRIPTION { r#type: DROPIMAGE_INVALID, ..Default::default() };
    if taken {
        d.r#type = DROPIMAGE_COPY;
        d.szMessage = put("Send with %1");
        d.szInsert = put("Zipp");
    }
    unsafe {
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, size_of::<DROPDESCRIPTION>()) else { return };
        let p = GlobalLock(mem) as *mut DROPDESCRIPTION;
        if p.is_null() {
            let _ = GlobalFree(Some(mem));
            return;
        }
        p.write_unaligned(d);
        let _ = GlobalUnlock(mem);
        let medium = STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: mem }, pUnkForRelease: ManuallyDrop::new(None) };
        // Taken by the drag if it's set; otherwise still Zipp's to free.
        if data.SetData(&description_format(), &medium, true).is_err() {
            let _ = GlobalFree(Some(mem));
        }
    }
}

/// Whether a drop would be taken now, with what's allowed (`offered`, from the drag), and the
/// cursor that says so: a copy, as sending leaves the files where they are, or "no".
fn answer(files: bool, offered: DROPEFFECT) -> (bool, DROPEFFECT) {
    let mut taken = false;
    if files && offered.0 & DROPEFFECT_COPY.0 != 0 {
        crate::host::with_ctrl(|c| taken = c.drops_taken());
    }
    (taken, if taken { DROPEFFECT_COPY } else { DROPEFFECT_NONE })
}

/// Says the answer back to Windows through the drag's own pointer, which holds what's allowed.
fn reply(effect: *mut DROPEFFECT, files: bool) -> bool {
    if effect.is_null() {
        return false;
    }
    unsafe {
        let (taken, e) = answer(files, *effect);
        *effect = e;
        taken
    }
}

/// The answer given, for the picture.
fn effect_of(effect: *mut DROPEFFECT) -> DROPEFFECT {
    if effect.is_null() { DROPEFFECT_NONE } else { unsafe { *effect } }
}

fn point(at: &POINTL) -> POINT {
    POINT { x: at.x, y: at.y }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let files = data.as_ref().is_some_and(|d| unsafe { d.QueryGetData(&files_format()) }.is_ok());
        self.files.set(files);
        self.data.replace(data.as_ref().cloned());
        self.says.set(None);
        let taken = reply(effect, files);
        // Said before the picture is drawn, so it's drawn saying it.
        self.say(taken);
        if let (Some(h), Some(d)) = (&self.helper, data.as_ref()) {
            let _ = unsafe { h.DragEnter(self.window, d, &point(at), effect_of(effect)) };
        }
        crate::host::with_ctrl(|c| c.drop_hover(taken));
        Ok(())
    }

    // Asked again as it moves: a dialog can open (a request coming in) or close meanwhile.
    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let taken = reply(effect, self.files.get());
        self.say(taken);
        if let Some(h) = &self.helper {
            let _ = unsafe { h.DragOver(&point(at), effect_of(effect)) };
        }
        crate::host::with_ctrl(|c| c.drop_hover(taken));
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.done();
        if let Some(h) = &self.helper {
            let _ = unsafe { h.DragLeave() };
        }
        crate::host::with_ctrl(|c| c.drop_hover(false));
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let taken = reply(effect, self.files.get());
        let paths = if taken { data.as_ref().map(paths_in).unwrap_or_default() } else { Vec::new() };
        if paths.is_empty() && !effect.is_null() {
            unsafe { *effect = DROPEFFECT_NONE };
        }
        self.done();
        if let (Some(h), Some(d)) = (&self.helper, data.as_ref()) {
            let _ = unsafe { h.Drop(d, &point(at), effect_of(effect)) };
        }
        crate::host::with_ctrl(move |c| {
            if paths.is_empty() {
                c.drop_hover(false);
            } else {
                c.drop_files(paths);
            }
        });
        Ok(())
    }
}

/// The paths in what was dropped.
fn paths_in(data: &IDataObject) -> Vec<PathBuf> {
    let mut out = Vec::new();
    unsafe {
        let Ok(mut medium) = data.GetData(&files_format()) else { return out };
        let drop = HDROP(medium.u.hGlobal.0);
        let n = DragQueryFileW(drop, u32::MAX, None);
        for i in 0..n {
            let len = DragQueryFileW(drop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(drop, i, Some(&mut buf));
            out.push(PathBuf::from(util::from_wide(&buf)));
        }
        ReleaseStgMedium(&mut medium);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    use windows::Win32::UI::Shell::{BHID_DataObject, DROPIMAGETYPE, IShellItem, SHCreateItemFromParsingName};
    use windows::core::PCWSTR;

    /// What the picture of the drag says: its kind, words and the part in bold.
    fn said(data: &IDataObject) -> Option<(DROPIMAGETYPE, String, String)> {
        unsafe {
            let mut m = data.GetData(&description_format()).ok()?;
            let p = GlobalLock(m.u.hGlobal) as *const DROPDESCRIPTION;
            let d = p.read_unaligned();
            let _ = GlobalUnlock(m.u.hGlobal);
            ReleaseStgMedium(&mut m);
            let (kind, message, insert) = (d.r#type, d.szMessage, d.szInsert);
            Some((kind, util::from_wide(&message), util::from_wide(&insert)))
        }
    }

    /// A file as File Explorer drags it: its paths are read, and with no window to take it
    /// (nothing open, as with a dialog in front), Windows is told "no", and the picture says
    /// nothing of Zipp's.
    #[test]
    fn a_dragged_file_is_read_and_refused_with_nothing_to_take_it() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let file = std::env::temp_dir().join(format!("zipp-drop-{}.txt", std::process::id()));
        std::fs::write(&file, b"x").unwrap();
        let path = util::wide_path(&file);
        let item: IShellItem = unsafe { SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None) }.unwrap();
        let data: IDataObject = unsafe { item.BindToHandler(None, &BHID_DataObject) }.unwrap();
        assert_eq!(paths_in(&data), vec![file.clone()]);
        // Where it would be taken, the picture says so.
        describe(&data, true);
        assert_eq!(said(&data), Some((DROPIMAGE_COPY, "Send with %1".to_string(), "Zipp".to_string())));
        let target: IDropTarget = Target::new(HWND::default()).into();
        let mut effect = DROPEFFECT_COPY;
        unsafe { target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect) }.unwrap();
        assert_eq!(effect, DROPEFFECT_NONE);
        assert_eq!(said(&data).map(|s| s.0), Some(DROPIMAGE_INVALID));
        let mut effect = DROPEFFECT_COPY;
        unsafe { target.Drop(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect) }.unwrap();
        assert_eq!(effect, DROPEFFECT_NONE);
        let _ = std::fs::remove_file(&file);
    }
}
