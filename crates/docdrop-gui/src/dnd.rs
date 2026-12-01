//! Files dragged in from Explorer, with the point they're over, and files copied in Explorer
//! (Ctrl+C) read from the clipboard.
//!
//! winit's own drop target only says that files arrived, not where, so the window registers
//! this OLE `IDropTarget` instead (eframe's `drag_and_drop` is off). The UI reads `Shared` each
//! frame: the hover point picks the folder under the cursor, and a drop lands there.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui;

/// A point in window client pixels (physical). Divide by `pixels_per_point` for egui points.
pub type Px = (f32, f32);

#[derive(Default)]
pub struct State {
    /// Files are being dragged over the window, at this point.
    pub hover: Option<Px>,
    pub hover_count: usize,
    /// Files were dropped here; the UI takes them.
    pub dropped: Option<(Vec<PathBuf>, Px)>,
}

#[derive(Default)]
pub struct Shared {
    pub state: Mutex<State>,
    /// Whether a drop would be accepted right now (connected, an app picked).
    pub accept: AtomicBool,
    /// Ctrl+V / Shift+Insert was pressed. egui-winit drops the key when the clipboard holds
    /// files rather than text, so the window procedure watches for it instead.
    pub paste: AtomicBool,
}

#[cfg(windows)]
pub use imp::{clipboard_files, register};

#[cfg(not(windows))]
pub fn register(_: &eframe::CreationContext<'_>) -> Option<Arc<Shared>> {
    None
}
#[cfg(not(windows))]
pub fn clipboard_files() -> Vec<PathBuf> {
    vec![]
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, POINT, POINTL};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::{
        CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, OleGetClipboard,
        OleInitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
    };
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_INSERT, VK_SHIFT};
    use windows::Win32::UI::Shell::{DefSubclassProc, DragQueryFileW, HDROP, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN;
    use windows::core::{Ref, Result, implement};

    fn hdrop_format() -> FORMATETC {
        FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        }
    }

    /// The file paths in a data object (empty if it holds no files).
    fn files_of(obj: &IDataObject) -> Vec<PathBuf> {
        unsafe {
            let Ok(mut med) = obj.GetData(&hdrop_format()) else { return vec![] };
            let hdrop = HDROP(med.u.hGlobal.0);
            let n = DragQueryFileW(hdrop, u32::MAX, None);
            let mut out = Vec::with_capacity(n as usize);
            for i in 0..n {
                let len = DragQueryFileW(hdrop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                DragQueryFileW(hdrop, i, Some(&mut buf));
                out.push(PathBuf::from(OsString::from_wide(&buf[..len])));
            }
            ReleaseStgMedium(&mut med);
            out
        }
    }

    pub fn clipboard_files() -> Vec<PathBuf> {
        unsafe { OleGetClipboard().map(|o| files_of(&o)).unwrap_or_default() }
    }

    #[implement(IDropTarget)]
    struct Target {
        hwnd: isize,
        shared: Arc<Shared>,
        ctx: egui::Context,
        has_files: std::cell::Cell<usize>,
    }

    impl Target {
        fn client(&self, pt: &POINTL) -> Px {
            let mut p = POINT { x: pt.x, y: pt.y };
            unsafe {
                let _ = ScreenToClient(HWND(self.hwnd as _), &mut p);
            }
            (p.x as f32, p.y as f32)
        }

        fn over(&self, pt: &POINTL, effect: *mut DROPEFFECT) {
            let n = self.has_files.get();
            {
                let mut s = self.shared.state.lock().unwrap();
                s.hover = (n > 0).then(|| self.client(pt));
                s.hover_count = n;
            }
            let ok = n > 0 && self.shared.accept.load(Ordering::Relaxed);
            unsafe {
                *effect = if ok { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
            }
            self.ctx.request_repaint();
        }
    }

    impl IDropTarget_Impl for Target_Impl {
        fn DragEnter(&self, obj: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
            let n = obj.as_ref().map(|o| files_of(o).len()).unwrap_or(0);
            self.has_files.set(n);
            self.over(pt, effect);
            Ok(())
        }

        fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
            self.over(pt, effect);
            Ok(())
        }

        fn DragLeave(&self) -> Result<()> {
            self.has_files.set(0);
            self.shared.state.lock().unwrap().hover = None;
            self.ctx.request_repaint();
            Ok(())
        }

        fn Drop(&self, obj: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
            let files = obj.as_ref().map(files_of).unwrap_or_default();
            let ok = !files.is_empty() && self.shared.accept.load(Ordering::Relaxed);
            {
                let mut s = self.shared.state.lock().unwrap();
                s.hover = None;
                if ok {
                    s.dropped = Some((files, self.client(pt)));
                }
            }
            self.has_files.set(0);
            unsafe {
                *effect = if ok { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
            }
            self.ctx.request_repaint();
            Ok(())
        }
    }

    unsafe extern "system" fn keys(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _id: usize, data: usize) -> LRESULT {
        unsafe {
            if msg == WM_KEYDOWN {
                let down = |vk: u16| GetKeyState(vk as i32) < 0;
                let vk = w.0 as u16;
                if (vk == b'V' as u16 && down(VK_CONTROL.0)) || (vk == VK_INSERT.0 && down(VK_SHIFT.0)) {
                    let shared = &*(data as *const Shared);
                    shared.paste.store(true, Ordering::Relaxed);
                }
            }
            DefSubclassProc(hwnd, msg, w, l)
        }
    }

    /// Registers the drop target on the eframe window.
    pub fn register(cc: &eframe::CreationContext<'_>) -> Option<Arc<Shared>> {
        let RawWindowHandle::Win32(h) = cc.window_handle().ok()?.as_raw() else { return None };
        let hwnd = h.hwnd.get();
        let shared = Arc::new(Shared::default());
        let target: IDropTarget = Target {
            hwnd,
            shared: shared.clone(),
            ctx: cc.egui_ctx.clone(),
            has_files: std::cell::Cell::new(0),
        }
        .into();
        unsafe {
            let _ = OleInitialize(None);
            let _ = RevokeDragDrop(HWND(hwnd as _));
            RegisterDragDrop(HWND(hwnd as _), &target).ok()?;
            // The Arc is kept alive for the window's life by leaking one reference.
            let data = Arc::into_raw(shared.clone()) as usize;
            let _ = SetWindowSubclass(HWND(hwnd as _), Some(keys), 1, data);
        }
        Some(shared)
    }
}
