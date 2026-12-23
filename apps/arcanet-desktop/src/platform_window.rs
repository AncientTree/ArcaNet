//! Native window hide/show helpers.
//!
//! GPUI 0.3 exposes `minimize_window`/`activate_window` but no window `hide()`
//! or `show()`. We use the raw window handle to hide the window to the tray
//! without destroying it (and therefore without stopping the managed node).

use gpui_kit::{App, Window};
use raw_window_handle::RawWindowHandle;

#[cfg(any(windows, target_os = "macos"))]
fn raw_window_handle(window: &Window) -> Option<RawWindowHandle> {
    let handle = <Window as raw_window_handle::HasWindowHandle>::window_handle(window).ok()?;
    Some(handle.as_raw())
}

#[cfg(windows)]
fn native_hwnd(window: &Window) -> Option<windows_sys::Win32::Foundation::HWND> {
    match raw_window_handle(window)? {
        RawWindowHandle::Win32(handle) => {
            Some(handle.hwnd.get() as usize as windows_sys::Win32::Foundation::HWND)
        }
        _ => None,
    }
}

#[cfg(windows)]
fn update_visibility(window: &Window, show: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW,
    };
    let Some(hwnd) = native_hwnd(window) else {
        return;
    };
    unsafe {
        if show {
            ShowWindow(hwnd, SW_SHOW);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        } else {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Hide the main window without closing it. The GPUI window stays alive.
pub fn hide_window(window: &mut Window, cx: &mut App) {
    #[cfg(windows)]
    {
        let _ = cx;
        update_visibility(window, false);
    }
    #[cfg(target_os = "macos")]
    {
        use objc2::msg_send;
        use objc2::runtime::AnyObject;

        if let Some(RawWindowHandle::AppKit(handle)) = raw_window_handle(window) {
            let view = handle.ns_view.as_ptr() as *mut AnyObject;
            let ns_window: *mut AnyObject = unsafe { msg_send![view, window] };
            if !ns_window.is_null() {
                let nil: *mut AnyObject = std::ptr::null_mut();
                let _: () = unsafe { msg_send![ns_window, orderOut: nil] };
            }
        }
        cx.set_activation_policy(gpui_kit::ActivationPolicy::Accessory);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = cx;
        window.minimize_window();
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = cx;
        window.minimize_window();
    }
}

/// Show, restore, focus and raise the main window.
pub fn show_window(window: &mut Window, cx: &mut App) {
    #[cfg(windows)]
    {
        let _ = cx;
        update_visibility(window, true);
        window.activate_window();
    }
    #[cfg(target_os = "macos")]
    {
        use objc2::msg_send;
        use objc2::runtime::AnyObject;

        cx.set_activation_policy(gpui_kit::ActivationPolicy::Regular);
        cx.activate(true);
        if let Some(RawWindowHandle::AppKit(handle)) = raw_window_handle(window) {
            let view = handle.ns_view.as_ptr() as *mut AnyObject;
            let ns_window: *mut AnyObject = unsafe { msg_send![view, window] };
            if !ns_window.is_null() {
                let nil: *mut AnyObject = std::ptr::null_mut();
                let _: () = unsafe { msg_send![ns_window, makeKeyAndOrderFront: nil] };
            }
        }
        window.activate_window();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = cx;
        window.activate_window();
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = cx;
        window.activate_window();
    }
    window.refresh();
}
