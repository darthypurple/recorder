//! Whether the app's window can be seen. While it can't (minimized, or a
//! full-screen game in front of it), the engine captures and draws only what
//! a recording needs.

/// None when it can't be told.
#[cfg(windows)]
pub fn window_hidden(frame: &eframe::Frame) -> Option<bool> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowRect, IsIconic,
    };

    let RawWindowHandle::Win32(h) = frame.window_handle().ok()?.as_raw() else { return None };
    let ours = h.hwnd.get() as HWND;
    // SAFETY: read-only queries on window handles; the out-structs are sized
    // and initialized here.
    unsafe {
        if IsIconic(ours) != 0 {
            return Some(true);
        }
        let front = GetForegroundWindow();
        if front.is_null() || front == ours || front == GetShellWindow() {
            return Some(false);
        }
        // The desktop itself is "in front" after clicking it, but it is drawn
        // behind every window.
        let mut class = [0u16; 32];
        let n = GetClassNameW(front, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        if class == "Progman" || class == "WorkerW" {
            return Some(false);
        }
        // A window covering the whole monitor ours is on: a full-screen game.
        let monitor = MonitorFromWindow(ours, MONITOR_DEFAULTTONEAREST);
        if MonitorFromWindow(front, MONITOR_DEFAULTTONEAREST) != monitor {
            return Some(false);
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        let mut r: RECT = std::mem::zeroed();
        if GetMonitorInfoW(monitor, &mut info) == 0 || GetWindowRect(front, &mut r) == 0 {
            return None;
        }
        let m = info.rcMonitor;
        Some(r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom)
    }
}

#[cfg(not(windows))]
pub fn window_hidden(_frame: &eframe::Frame) -> Option<bool> {
    None
}

/// Whether the app's window (or one of its dialogs) is the one the user is
/// using. None when it can't be told.
#[cfg(windows)]
pub fn window_focused(frame: &eframe::Frame) -> Option<bool> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GA_ROOTOWNER};

    let RawWindowHandle::Win32(h) = frame.window_handle().ok()?.as_raw() else { return None };
    let ours = h.hwnd.get() as HWND;
    // SAFETY: read-only queries on window handles.
    unsafe {
        let front = GetForegroundWindow();
        Some(!front.is_null() && (front == ours || GetAncestor(front, GA_ROOTOWNER) == ours))
    }
}

#[cfg(not(windows))]
pub fn window_focused(_frame: &eframe::Frame) -> Option<bool> {
    None
}
