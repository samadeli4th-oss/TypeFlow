//! Small helpers shared by TypeFlow's custom-drawn windows (the settings
//! panel, the suggestion list, and the Custom words, Accept keys and Sounds windows).

use std::ffi::c_void;

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetClientRect, SendMessageW, HICON, ICON_BIG, ICON_SMALL, SM_CXICON, SM_CXSMICON, WM_SETICON,
};

use crate::tray;

/// `v` pixels at 96 DPI, scaled to `dpi`.
pub fn px(v: i32, dpi: i32) -> i32 {
    v * dpi / 96
}

/// A window handle kept as a plain number (thread-locals and atomics).
pub fn handle(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

pub fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// Width and height of the window's client area.
pub fn client_size(window: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut r) };
    (r.right, r.bottom)
}

/// The largest DPI, from `dpi` down to 72, at which `fits` holds: a window
/// too tall for a small screen is drawn a little smaller instead of cut off.
pub fn fit_dpi(dpi: i32, fits: impl Fn(i32) -> bool) -> i32 {
    let mut fitted = dpi;
    while fitted > 72 && !fits(fitted) {
        fitted -= 1;
    }
    fitted
}

/// DPI of the monitor showing `point`.
pub fn dpi_at(point: POINT) -> i32 {
    let mut dpi = (96u32, 96u32);
    unsafe {
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi.0, &mut dpi.1);
    }
    dpi.0 as i32
}

/// Sets the title bar and taskbar icons at the window's own DPI, destroying
/// the ones they replace. Call again on `WM_DPICHANGED`.
pub fn set_window_icons(window: HWND) {
    unsafe {
        let dpi = GetDpiForWindow(window).max(96);
        for (kind, metric) in [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)] {
            let icon = tray::icon_of_size(true, GetSystemMetricsForDpi(metric, dpi));
            let old = SendMessageW(window, WM_SETICON, WPARAM(kind as usize), LPARAM(icon.0 as isize));
            if old.0 != 0 {
                let _ = DestroyIcon(HICON(old.0 as *mut c_void));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_and_hit_tests() {
        assert_eq!(px(10, 96), 10);
        assert_eq!(px(10, 144), 15);
        let r = RECT { left: 0, top: 0, right: 10, bottom: 5 };
        assert!(inside(&r, 0, 0) && inside(&r, 9, 4));
        assert!(!inside(&r, 10, 0) && !inside(&r, 0, 5));
    }

    #[test]
    fn shrinks_until_it_fits() {
        assert_eq!(fit_dpi(120, |_| true), 120);
        assert_eq!(fit_dpi(120, |d| d * 7 <= 700), 100);
        assert_eq!(fit_dpi(120, |_| false), 72, "never below 72");
    }
}
