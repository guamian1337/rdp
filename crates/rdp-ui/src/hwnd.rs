//! Native Win32 HWND extraction from Slint's `Window` via `raw-window-handle-06`.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use rdp_core::{CoreError, CoreResult, RawHwnd};

/// Extracts the native Win32 `HWND` from a Slint `Window`.
///
/// The host application (`crates/app`) calls this after `ui.show()` (once the winit
/// native window has been realized) to attach the independent Win32 child `HWND`
/// (`ViewportPresenter`) without routing RDP video through Slint.
pub fn extract_raw_hwnd(window: &slint::Window) -> CoreResult<RawHwnd> {
    let wh = window.window_handle();
    let handle = wh
        .window_handle()
        .map_err(|_| CoreError::InvalidWindowHandle)?;

    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => {
            let raw = win32.hwnd.get();
            if raw == 0 {
                Err(CoreError::InvalidWindowHandle)
            } else {
                Ok(RawHwnd::from_raw(raw))
            }
        }
        _ => Err(CoreError::Unsupported(
            "native HWND extraction is only supported on Windows (Win32)".to_string(),
        )),
    }
}
