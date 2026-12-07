//! Win32 glue: native drag/resize for the frameless window, single instance.

#[cfg(windows)]
mod imp {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW};
    use slint::winit_030::{winit::window::ResizeDirection as D, WinitWindowAccessor};

    fn hwnd(w: &slint::Window) -> Option<HWND> {
        match w.window_handle().window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    /// Start the native move (ht = 2, caption) or resize (10..=17, the Win32 HT* codes) loop.
    /// Goes through winit so it also resets the pointer state when the loop ends; posting
    /// WM_NCLBUTTONDOWN by hand left Slint thinking the button was still pressed.
    pub fn begin_nc(w: &slint::Window, ht: usize) {
        crate::dlog::line(&format!("begin native drag/resize ht={ht}"));
        let dir = match ht {
            10 => D::West,
            11 => D::East,
            12 => D::North,
            13 => D::NorthWest,
            14 => D::NorthEast,
            15 => D::South,
            16 => D::SouthWest,
            17 => D::SouthEast,
            _ => {
                w.with_winit_window(|win| win.drag_window().ok());
                return;
            }
        };
        w.with_winit_window(|win| win.drag_resize_window(dir).ok());
    }

    /// Hide to the tray without destroying the window: Slint's own hide()/show() recreates the
    /// surface, and the software renderer then repaints only dirty regions onto a blank buffer.
    pub fn hide(w: &slint::Window) {
        if let Some(h) = hwnd(w) {
            unsafe {
                ShowWindow(h, windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE);
            }
        }
    }

    pub fn focus(w: &slint::Window) {
        if let Some(h) = hwnd(w) {
            unsafe {
                ShowWindow(h, SW_SHOW);
                SetForegroundWindow(h);
            }
        }
    }

    /// False when another Dashy (Slint build) already runs; that one is brought to the front.
    pub fn single_instance() -> bool {
        unsafe {
            let name: Vec<u16> = "Local\\dev.dashy.slint.single-instance\0".encode_utf16().collect();
            let m = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if !m.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
                let title: Vec<u16> = "Dashy\0".encode_utf16().collect();
                let h = FindWindowW(std::ptr::null(), title.as_ptr());
                if !h.is_null() {
                    ShowWindow(h, SW_RESTORE);
                    SetForegroundWindow(h);
                }
                return false;
            }
            true // the handle stays open for the process lifetime on purpose
        }
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub fn begin_nc(_: &slint::Window, _: usize) {}
#[cfg(not(windows))]
pub fn hide(_: &slint::Window) {}
#[cfg(not(windows))]
pub fn focus(_: &slint::Window) {}
#[cfg(not(windows))]
pub fn single_instance() -> bool { true }
