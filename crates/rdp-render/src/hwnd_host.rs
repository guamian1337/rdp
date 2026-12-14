use std::sync::{Arc, Mutex};

use rdp_core::{
    CoreError, CoreResult, InputCallback, InputEvent, MouseButton, PointerUpdate, RawHwnd,
    ScaleMode, ViewportRect,
};

use crate::coords::map_client_to_remote;

#[cfg(windows)]
pub type PaintCallback = Arc<dyn Fn(windows::Win32::Graphics::Gdi::HDC, windows::Win32::Foundation::RECT) + Send + Sync>;

struct HostState {
    input_callback: Option<InputCallback>,
    #[cfg(windows)]
    paint_callback: Option<PaintCallback>,
    viewport_width: u32,
    viewport_height: u32,
    remote_width: u32,
    remote_height: u32,
    scale_mode: ScaleMode,
    pending_high_surrogate: Option<u16>,
    custom_cursor: Option<isize>,
    pending_destroy_cursors: Vec<isize>,
    cursor_hidden: bool,
}

impl HostState {
    fn emit(&self, event: InputEvent) {
        if let Some(cb) = &self.input_callback {
            cb(event);
        }
    }

    fn map_point(&self, client_x: i32, client_y: i32) -> (i32, i32) {
        map_client_to_remote(
            client_x,
            client_y,
            self.viewport_width,
            self.viewport_height,
            self.remote_width,
            self.remote_height,
            self.scale_mode,
        )
    }
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering};

    use tracing::{debug, info, warn};
    use windows::Win32::Foundation::{FALSE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CreateBitmap, CreateDIBSection,
        DIB_RGB_COLORS, DeleteObject, EndPaint, HBITMAP, HBRUSH, HGDIOBJ, PAINTSTRUCT,
        ScreenToClient,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::{
        CREATESTRUCTW, CallNextHookEx, CreateIconIndirect, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyWindow, GA_ROOT, GWLP_USERDATA, GetAncestor, GetCursorPos,
        GetForegroundWindow, GetMessageW, GetWindowLongPtrW, GetWindowThreadProcessId, HC_ACTION,
        HCURSOR, HICON, HTCLIENT, ICONINFO, IDC_ARROW, IsChild, IsWindow, KBDLLHOOKSTRUCT,
        LLKHF_EXTENDED, LoadCursorW, MA_ACTIVATE, MSG, PostMessageW, RegisterClassW, SW_HIDE,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SetCursor, SetWindowLongPtrW,
        SetWindowPos, SetWindowsHookExW, ShowWindow, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WM_APP,
        WM_CHAR, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
        WM_MOUSEWHEEL, WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
        WM_SETFOCUS, WM_SETCURSOR, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
        WM_XBUTTONUP, WNDCLASSW, WNDCLASS_STYLES, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
        WindowFromPoint, XBUTTON1,
    };
    use windows::core::{PCWSTR, w};

    const VIEWPORT_CLASS_NAME: PCWSTR = w!("RdpNativeViewportHostClass");
    const WM_DESTROY_HOST: u32 = WM_APP + 1;
    const WM_REFRESH_CURSOR: u32 = WM_APP + 2;

    const MOD_LCTRL: u8 = 1 << 0;
    const MOD_RCTRL: u8 = 1 << 1;
    const MOD_LALT: u8 = 1 << 2;
    const MOD_RALT: u8 = 1 << 3;
    const MOD_LWIN: u8 = 1 << 4;
    const MOD_RWIN: u8 = 1 << 5;

    static ACTIVE_HWND: AtomicIsize = AtomicIsize::new(0);
    static MODIFIER_MASK: AtomicU8 = AtomicU8::new(0);
    static ACTIVE_INPUT_CB: Mutex<Option<InputCallback>> = Mutex::new(None);
    static KBD_HOOK_THREAD: OnceLock<()> = OnceLock::new();

    fn modifier_bit_for_vk(vk: u32) -> Option<u8> {
        const VK_CONTROL_U32: u32 = 0x11;
        const VK_MENU_U32: u32 = 0x12;
        const VK_LWIN_U32: u32 = 0x5B;
        const VK_RWIN_U32: u32 = 0x5C;
        const VK_LCONTROL_U32: u32 = 0xA2;
        const VK_RCONTROL_U32: u32 = 0xA3;
        const VK_LMENU_U32: u32 = 0xA4;
        const VK_RMENU_U32: u32 = 0xA5;

        match vk {
            VK_LCONTROL_U32 | VK_CONTROL_U32 => Some(MOD_LCTRL),
            VK_RCONTROL_U32 => Some(MOD_RCTRL),
            VK_LMENU_U32 | VK_MENU_U32 => Some(MOD_LALT),
            VK_RMENU_U32 => Some(MOD_RALT),
            VK_LWIN_U32 => Some(MOD_LWIN),
            VK_RWIN_U32 => Some(MOD_RWIN),
            _ => None,
        }
    }

    fn should_intercept_shortcut(vk: u32, pressed: bool, modifiers: &mut u8) -> bool {
        const VK_SNAPSHOT_U32: u32 = 0x2C;
        const VK_F1_U32: u32 = 0x70;
        const VK_F12_U32: u32 = 0x7B;

        if let Some(bit) = modifier_bit_for_vk(vk) {
            if pressed {
                *modifiers |= bit;
            } else {
                *modifiers &= !bit;
            }
            return true;
        }
        if *modifiers != 0 {
            return true;
        }
        if vk == VK_SNAPSHOT_U32 || (VK_F1_U32..=VK_F12_U32).contains(&vk) {
            return true;
        }
        false
    }

    unsafe extern "system" fn low_level_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code != HC_ACTION as i32 {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let active_raw = ACTIVE_HWND.load(Ordering::Acquire);
        if active_raw == 0 {
            MODIFIER_MASK.store(0, Ordering::Release);
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let active = HWND(active_raw as *mut c_void);
        let is_foreground = unsafe { GetAncestor(active, GA_ROOT) == GetForegroundWindow() };
        if !is_foreground {
            MODIFIER_MASK.store(0, Ordering::Release);
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let pressed = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);

        let mut mods = MODIFIER_MASK.load(Ordering::Acquire);
        let intercept = should_intercept_shortcut(kb.vkCode, pressed, &mut mods);
        MODIFIER_MASK.store(mods, Ordering::Release);

        if !intercept {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let mut scancode = (kb.scanCode & 0xFF) as u16;
        let mut extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
        if scancode == 0 {
            if kb.vkCode == 0x5B {
                scancode = 0x5B;
                extended = true;
            } else if kb.vkCode == 0x5C {
                scancode = 0x5C;
                extended = true;
            }
        }

        if scancode != 0 {
            let cb = ACTIVE_INPUT_CB.lock().ok().and_then(|g| g.clone());
            if let Some(cb) = cb {
                cb(InputEvent::Key {
                    scancode,
                    extended,
                    pressed,
                });
            }
        }

        if pressed {
            LRESULT(1)
        } else {
            unsafe { CallNextHookEx(None, code, wparam, lparam) }
        }
    }

    fn ensure_keyboard_hook_thread() {
        KBD_HOOK_THREAD.get_or_init(|| {
            if let Err(e) = std::thread::Builder::new()
                .name("rdp-kbd-hook".to_string())
                .spawn(|| unsafe {
                    let hmod = GetModuleHandleW(None).ok().map(HINSTANCE::from);
                    match SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(low_level_keyboard_proc),
                        hmod,
                        0,
                    ) {
                        Ok(hhook) => {
                            info!(
                                hook = hhook.0 as isize,
                                "Installed resident WH_KEYBOARD_LL hook on rdp-kbd-hook thread"
                            );
                        }
                        Err(e) => {
                            warn!(error = %e, "SetWindowsHookExW(WH_KEYBOARD_LL) failed");
                            return;
                        }
                    }

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
                })
            {
                warn!(error = %e, "Failed to spawn rdp-kbd-hook thread");
            }
        });
    }

    fn activate_keyboard_hook_target(hwnd: HWND, cb: Option<InputCallback>) {
        ensure_keyboard_hook_thread();
        if let Ok(mut guard) = ACTIVE_INPUT_CB.lock() {
            *guard = cb;
        }
        MODIFIER_MASK.store(0, Ordering::Release);
        ACTIVE_HWND.store(hwnd.0 as isize, Ordering::Release);
    }

    fn deactivate_keyboard_hook_target(hwnd: HWND) {
        let hwnd_raw = hwnd.0 as isize;
        if ACTIVE_HWND
            .compare_exchange(hwnd_raw, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            MODIFIER_MASK.store(0, Ordering::Release);
            if let Ok(mut guard) = ACTIVE_INPUT_CB.lock() {
                *guard = None;
            }
        }
    }

    static CLASS_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

    fn ensure_window_class(hinstance: HINSTANCE) -> CoreResult<()> {
        let res = CLASS_REGISTERED.get_or_init(|| {
            let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
            let wc = WNDCLASSW {
                style: WNDCLASS_STYLES(0),
                lpfnWndProc: Some(viewport_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: Default::default(),
                hCursor: cursor,
                hbrBackground: HBRUSH::default(), // Null brush prevents GDI background flicker
                lpszMenuName: PCWSTR::null(),
                lpszClassName: VIEWPORT_CLASS_NAME,
            };
            let atom = unsafe { RegisterClassW(&wc) };
            if atom == 0 {
                Err("RegisterClassW failed for RdpNativeViewportHostClass".to_string())
            } else {
                Ok(())
            }
        });
        res.clone().map_err(CoreError::RenderBackend)
    }

    #[inline]
    fn extract_xy(lparam: LPARAM) -> (i32, i32) {
        let raw = lparam.0 as u32;
        let x = (raw & 0xFFFF) as i16 as i32;
        let y = ((raw >> 16) & 0xFFFF) as i16 as i32;
        (x, y)
    }

    #[inline]
    fn get_state_arc(hwnd: HWND) -> Option<Arc<Mutex<HostState>>> {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Mutex<HostState>;
        if ptr.is_null() {
            return None;
        }
        // Increment strong count temporarily without consuming the stored raw pointer.
        unsafe {
            Arc::increment_strong_count(ptr);
            Some(Arc::from_raw(ptr))
        }
    }

    fn drain_pending_destroy_cursors(state: &Mutex<HostState>) {
        let to_destroy: Vec<isize> = match state.lock() {
            Ok(mut guard) if !guard.pending_destroy_cursors.is_empty() => {
                std::mem::take(&mut guard.pending_destroy_cursors)
            }
            _ => return,
        };
        for raw in to_destroy {
            unsafe {
                let _ = DestroyIcon(HICON(raw as *mut c_void));
            }
        }
    }

    fn apply_cursor_for_state(state: &Mutex<HostState>) {
        let Ok(guard) = state.lock() else {
            return;
        };
        unsafe {
            if guard.cursor_hidden {
                SetCursor(None);
            } else if let Some(raw) = guard.custom_cursor {
                SetCursor(Some(HCURSOR(raw as *mut c_void)));
            } else if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(Some(arrow));
            }
        }
    }

    fn create_hcursor_from_rgba(
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: &[u8],
    ) -> Option<isize> {
        if width == 0 || height == 0 {
            return None;
        }
        let expected_len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if rgba.len() < expected_len {
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [Default::default()],
        };

        let mut bits_ptr: *mut c_void = std::ptr::null_mut();
        let hbm_color: HBITMAP =
            unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) }
                .ok()?;
        if bits_ptr.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            }
            return None;
        }

        unsafe {
            let dst_slice = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, expected_len);
            for (dst, src) in dst_slice
                .chunks_exact_mut(4)
                .zip(rgba[..expected_len].chunks_exact(4))
            {
                dst[0] = src[2]; // B
                dst[1] = src[1]; // G
                dst[2] = src[0]; // R
                dst[3] = src[3]; // A
            }
        }

        // 1bpp mask bitmap: all zeros so the 32bpp alpha channel controls transparency.
        let mask_stride = ((width as usize).div_ceil(16)) * 2;
        let mask_zeros = vec![0u8; mask_stride * (height as usize)];
        let hbm_mask: HBITMAP = unsafe {
            CreateBitmap(
                width as i32,
                height as i32,
                1,
                1,
                Some(mask_zeros.as_ptr() as *const c_void),
            )
        };
        if hbm_mask.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            }
            return None;
        }

        let icon_info = ICONINFO {
            fIcon: FALSE,
            xHotspot: hotspot_x.min(width.saturating_sub(1)) as u32,
            yHotspot: hotspot_y.min(height.saturating_sub(1)) as u32,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let created = unsafe { CreateIconIndirect(&icon_info) };

        unsafe {
            let _ = DeleteObject(HGDIOBJ(hbm_mask.0));
            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
        }

        created.ok().map(|h| h.0 as isize)
    }

    unsafe extern "system" fn viewport_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCCREATE => {
                let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
                if !cs.lpCreateParams.is_null() {
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
                    }
                }
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            WM_NCDESTROY => {
                deactivate_keyboard_hook_target(hwnd);
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
                    as *const Mutex<HostState>;
                if !ptr.is_null() {
                    unsafe {
                        let arc = Arc::from_raw(ptr);
                        if let Ok(mut guard) = arc.lock() {
                            if let Some(raw) = guard.custom_cursor.take() {
                                let _ = DestroyIcon(HICON(raw as *mut c_void));
                            }
                            for raw in guard.pending_destroy_cursors.drain(..) {
                                let _ = DestroyIcon(HICON(raw as *mut c_void));
                            }
                        }
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        drop(arc);
                    }
                }
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            WM_ERASEBKGND => {
                // Handled by D3D11 swapchain or CPU GDI presenter; returning 1 avoids flicker.
                return LRESULT(1);
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                if !hdc.is_invalid() {
                    let cb = get_state_arc(hwnd).and_then(|state| {
                        state.lock().ok().and_then(|g| g.paint_callback.clone())
                    });
                    if let Some(cb) = cb {
                        cb(ps.hdc, ps.rcPaint);
                    }
                }
                unsafe {
                    let _ = EndPaint(hwnd, &ps);
                }
                return LRESULT(0);
            }
            WM_SIZE => {
                let raw = lparam.0 as u32;
                let w = raw & 0xFFFF;
                let h = (raw >> 16) & 0xFFFF;
                if let Some(state) = get_state_arc(hwnd) {
                    if let Ok(mut guard) = state.lock() {
                        guard.viewport_width = w;
                        guard.viewport_height = h;
                    }
                }
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                let (cx, cy) = extract_xy(lparam);
                if let Some(state) = get_state_arc(hwnd) {
                    if let Ok(guard) = state.lock() {
                        let (x, y) = guard.map_point(cx, cy);
                        guard.emit(InputEvent::MouseMove { x, y });
                    }
                }
                return LRESULT(0);
            }
            WM_MOUSEACTIVATE => {
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
                return LRESULT(MA_ACTIVATE as isize);
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let pressed = matches!(
                    msg,
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                );
                if pressed {
                    unsafe {
                        let _ = SetFocus(Some(hwnd));
                    }
                }
                let button = match msg {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => MouseButton::Left,
                    WM_RBUTTONDOWN | WM_RBUTTONUP => MouseButton::Right,
                    WM_MBUTTONDOWN | WM_MBUTTONUP => MouseButton::Middle,
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        let hi = ((wparam.0 >> 16) & 0xFFFF) as u16;
                        if hi == XBUTTON1 {
                            MouseButton::X1
                        } else {
                            MouseButton::X2
                        }
                    }
                    _ => MouseButton::Left,
                };
                let (cx, cy) = extract_xy(lparam);
                if let Some(state) = get_state_arc(hwnd) {
                    if let Ok(guard) = state.lock() {
                        let (x, y) = guard.map_point(cx, cy);
                        guard.emit(InputEvent::MouseButton {
                            button,
                            pressed,
                            x,
                            y,
                        });
                    }
                }
                return LRESULT(0);
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
                let (sx, sy) = extract_xy(lparam);
                let mut pt = POINT { x: sx, y: sy };
                unsafe {
                    let _ = ScreenToClient(hwnd, &mut pt);
                }
                let (delta_x, delta_y) = if msg == WM_MOUSEWHEEL {
                    (0, delta)
                } else {
                    (delta, 0)
                };
                if let Some(state) = get_state_arc(hwnd) {
                    if let Ok(guard) = state.lock() {
                        let (x, y) = guard.map_point(pt.x, pt.y);
                        guard.emit(InputEvent::MouseWheel {
                            delta_x,
                            delta_y,
                            x,
                            y,
                        });
                    }
                }
                return LRESULT(0);
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                let scancode = ((lparam.0 >> 16) & 0xFF) as u16;
                let extended = ((lparam.0 >> 24) & 1) != 0;
                let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                if scancode != 0 {
                    if let Some(state) = get_state_arc(hwnd) {
                        if let Ok(guard) = state.lock() {
                            guard.emit(InputEvent::Key {
                                scancode,
                                extended,
                                pressed,
                            });
                        }
                    }
                }
                return LRESULT(0);
            }
            WM_CHAR => {
                let unit = (wparam.0 & 0xFFFF) as u16;
                if let Some(state) = get_state_arc(hwnd) {
                    if let Ok(mut guard) = state.lock() {
                        let resolved = if (0xD800..=0xDBFF).contains(&unit) {
                            guard.pending_high_surrogate = Some(unit);
                            None
                        } else if (0xDC00..=0xDFFF).contains(&unit) {
                            let high = guard.pending_high_surrogate.take();
                            high.and_then(|h| {
                                let cp = 0x10000
                                    + (((h as u32 - 0xD800) << 10) | (unit as u32 - 0xDC00));
                                char::from_u32(cp)
                            })
                        } else {
                            guard.pending_high_surrogate = None;
                            char::from_u32(unit as u32)
                        };

                        // Forward non-ASCII / IME characters via Unicode input so ASCII keys
                        // are not double-typed alongside hardware scancode events.
                        if let Some(ch) = resolved {
                            if !ch.is_control() && !ch.is_ascii() {
                                guard.emit(InputEvent::Unicode {
                                    codepoint: ch,
                                    pressed: true,
                                });
                                guard.emit(InputEvent::Unicode {
                                    codepoint: ch,
                                    pressed: false,
                                });
                            }
                        }
                    }
                }
                return LRESULT(0);
            }
            WM_SETFOCUS | WM_KILLFOCUS => {
                let focused = msg == WM_SETFOCUS;
                if focused {
                    if let Some(state) = get_state_arc(hwnd) {
                        let cb = state
                            .lock()
                            .ok()
                            .and_then(|guard| {
                                guard.emit(InputEvent::FocusChanged { focused: true });
                                guard.input_callback.clone()
                            });
                        activate_keyboard_hook_target(hwnd, cb);
                    }
                } else {
                    deactivate_keyboard_hook_target(hwnd);
                    if let Some(state) = get_state_arc(hwnd) {
                        if let Ok(guard) = state.lock() {
                            guard.emit(InputEvent::FocusChanged { focused: false });
                        }
                    }
                }
                return LRESULT(0);
            }
            WM_SETCURSOR => {
                if ((lparam.0 as u32) & 0xFFFF) == HTCLIENT {
                    if let Some(state) = get_state_arc(hwnd) {
                        apply_cursor_for_state(&state);
                    }
                    return LRESULT(1);
                }
            }
            WM_REFRESH_CURSOR => {
                let mut pt = POINT::default();
                let over_hwnd = unsafe {
                    if GetCursorPos(&mut pt).is_ok() {
                        let pt_hwnd = WindowFromPoint(pt);
                        pt_hwnd == hwnd || IsChild(hwnd, pt_hwnd).as_bool()
                    } else {
                        false
                    }
                };
                if let Some(state) = get_state_arc(hwnd) {
                    drain_pending_destroy_cursors(&state);
                    if over_hwnd {
                        apply_cursor_for_state(&state);
                    }
                }
                return LRESULT(0);
            }
            WM_DESTROY_HOST => {
                unsafe {
                    if IsWindow(Some(hwnd)).as_bool() {
                        if let Err(e) = DestroyWindow(hwnd) {
                            warn!(error = %e, "DestroyWindow failed in WM_DESTROY_HOST");
                        }
                    }
                }
                return LRESULT(0);
            }
            _ => {}
        }

        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// Lightweight independent Win32 child `HWND` host owned by `Win32ViewportPresenter`.
    pub struct HwndHost {
        hwnd_raw: isize,
        state: Arc<Mutex<HostState>>,
    }

    impl HwndHost {
        pub fn create(
            parent_hwnd: RawHwnd,
            rect: ViewportRect,
            scale_mode: ScaleMode,
            remote_width: u32,
            remote_height: u32,
            input_callback: Option<InputCallback>,
        ) -> CoreResult<Self> {
            if parent_hwnd.is_null() {
                return Err(CoreError::InvalidWindowHandle);
            }
            let parent = HWND(parent_hwnd.as_isize() as *mut c_void);
            if unsafe { !IsWindow(Some(parent)).as_bool() } {
                return Err(CoreError::InvalidWindowHandle);
            }

            let hmodule = unsafe { GetModuleHandleW(None) }.map_err(|e| {
                CoreError::RenderBackend(format!("GetModuleHandleW failed: {e}"))
            })?;
            let hinstance: HINSTANCE = hmodule.into();
            ensure_window_class(hinstance)?;

            let state = Arc::new(Mutex::new(HostState {
                input_callback,
                paint_callback: None,
                viewport_width: rect.width,
                viewport_height: rect.height,
                remote_width,
                remote_height,
                scale_mode,
                pending_high_surrogate: None,
                custom_cursor: None,
                pending_destroy_cursors: Vec::new(),
                cursor_hidden: false,
            }));

            let raw_state = Arc::into_raw(Arc::clone(&state)) as *const c_void;
            let style = WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;

            let hwnd = match unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    VIEWPORT_CLASS_NAME,
                    w!("RdpViewport"),
                    style,
                    rect.x,
                    rect.y,
                    rect.width as i32,
                    rect.height as i32,
                    Some(parent),
                    None,
                    Some(hinstance),
                    Some(raw_state),
                )
            } {
                Ok(h) => h,
                Err(e) => {
                    // Window creation failed before WM_NCDESTROY ran; reclaim our leaked Arc.
                    unsafe {
                        drop(Arc::from_raw(raw_state as *const Mutex<HostState>));
                    }
                    return Err(CoreError::RenderBackend(format!(
                        "CreateWindowExW failed for child viewport: {e}"
                    )));
                }
            };

            debug!(
                child_hwnd = ?hwnd,
                x = rect.x,
                y = rect.y,
                width = rect.width,
                height = rect.height,
                "Created Win32 child viewport HWND"
            );

            Ok(Self {
                hwnd_raw: hwnd.0 as isize,
                state,
            })
        }

        #[inline]
        pub fn hwnd(&self) -> HWND {
            HWND(self.hwnd_raw as *mut c_void)
        }

        #[inline]
        pub fn raw_hwnd(&self) -> RawHwnd {
            RawHwnd::from_raw(self.hwnd_raw)
        }

        pub fn set_bounds(&self, rect: ViewportRect) -> CoreResult<()> {
            if let Ok(mut guard) = self.state.lock() {
                guard.viewport_width = rect.width;
                guard.viewport_height = rect.height;
            }
            unsafe {
                SetWindowPos(
                    self.hwnd(),
                    None,
                    rect.x,
                    rect.y,
                    rect.width as i32,
                    rect.height as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            }
            .map_err(|e| CoreError::RenderBackend(format!("SetWindowPos failed: {e}")))
        }

        pub fn set_visible(&self, visible: bool) -> CoreResult<()> {
            let hwnd = self.hwnd();
            let cmd = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
            unsafe {
                let _ = ShowWindow(hwnd, cmd);
                if visible && GetAncestor(hwnd, GA_ROOT) == GetForegroundWindow() {
                    let _ = SetFocus(Some(hwnd));
                }
            }
            Ok(())
        }

        pub fn set_remote_resolution(&self, width: u32, height: u32) {
            if let Ok(mut guard) = self.state.lock() {
                guard.remote_width = width;
                guard.remote_height = height;
            }
        }

        pub fn set_scale_mode(&self, mode: ScaleMode) {
            if let Ok(mut guard) = self.state.lock() {
                guard.scale_mode = mode;
            }
        }

        pub fn set_input_callback(&self, callback: Option<InputCallback>) {
            if let Ok(mut guard) = self.state.lock() {
                guard.input_callback = callback.clone();
            }
            if ACTIVE_HWND.load(Ordering::Acquire) == self.hwnd_raw {
                if let Ok(mut guard) = ACTIVE_INPUT_CB.lock() {
                    *guard = callback;
                }
            }
        }

        pub fn set_paint_callback(&self, callback: Option<PaintCallback>) {
            if let Ok(mut guard) = self.state.lock() {
                guard.paint_callback = callback;
            }
        }

        pub fn set_pointer(&self, update: PointerUpdate) {
            let mut should_refresh = true;
            match update {
                PointerUpdate::Default => {
                    if let Ok(mut guard) = self.state.lock() {
                        guard.cursor_hidden = false;
                        if let Some(raw) = guard.custom_cursor.take() {
                            guard.pending_destroy_cursors.push(raw);
                        }
                    }
                }
                PointerUpdate::Hidden => {
                    if let Ok(mut guard) = self.state.lock() {
                        guard.cursor_hidden = true;
                    }
                }
                PointerUpdate::Position { .. } => {
                    should_refresh = false;
                }
                PointerUpdate::Bitmap {
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    rgba,
                } => {
                    if let Some(new_cursor) =
                        create_hcursor_from_rgba(width, height, hotspot_x, hotspot_y, &rgba)
                    {
                        if let Ok(mut guard) = self.state.lock() {
                            if let Some(old) = guard.custom_cursor.replace(new_cursor) {
                                guard.pending_destroy_cursors.push(old);
                            }
                            guard.cursor_hidden = false;
                        } else {
                            unsafe {
                                let _ = DestroyIcon(HICON(new_cursor as *mut c_void));
                            }
                        }
                    } else {
                        should_refresh = false;
                    }
                }
            }
            if should_refresh {
                let hwnd = self.hwnd();
                unsafe {
                    if IsWindow(Some(hwnd)).as_bool() {
                        let _ = PostMessageW(Some(hwnd), WM_REFRESH_CURSOR, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }

        pub fn viewport_size(&self) -> (u32, u32) {
            self.state
                .lock()
                .map(|g| (g.viewport_width, g.viewport_height))
                .unwrap_or((0, 0))
        }

        /// Returns `true` if the current thread is the HWND's creator thread (or if the HWND is
        /// no longer valid).
        pub fn is_on_creator_thread(&self) -> bool {
            let hwnd = self.hwnd();
            unsafe {
                if !IsWindow(Some(hwnd)).as_bool() {
                    return true;
                }
                let creator_tid = GetWindowThreadProcessId(hwnd, None);
                creator_tid == 0 || creator_tid == GetCurrentThreadId()
            }
        }
    }

    impl Drop for HwndHost {
        fn drop(&mut self) {
            let hwnd = self.hwnd();
            unsafe {
                if !IsWindow(Some(hwnd)).as_bool() {
                    return;
                }
                let creator_tid = GetWindowThreadProcessId(hwnd, None);
                let current_tid = GetCurrentThreadId();
                if creator_tid != 0 && creator_tid != current_tid {
                    if let Err(e) = PostMessageW(Some(hwnd), WM_DESTROY_HOST, WPARAM(0), LPARAM(0)) {
                        warn!(
                            error = %e,
                            creator_tid,
                            current_tid,
                            "PostMessageW(WM_DESTROY_HOST) failed while dropping HwndHost"
                        );
                    }
                } else {
                    deactivate_keyboard_hook_target(hwnd);
                    if let Err(e) = DestroyWindow(hwnd) {
                        warn!(error = %e, "DestroyWindow failed while dropping HwndHost");
                    }
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn should_intercept_shortcut_tracks_modifiers_and_passes_ime_keys() {
            let mut modifiers = 0u8;

            // Hold LCTRL (0xA2) -> press C -> release C -> release LCTRL
            assert!(should_intercept_shortcut(0xA2, true, &mut modifiers));
            assert_eq!(modifiers, MOD_LCTRL);
            assert!(should_intercept_shortcut(b'C' as u32, true, &mut modifiers));
            assert!(should_intercept_shortcut(b'C' as u32, false, &mut modifiers));
            assert!(should_intercept_shortcut(0xA2, false, &mut modifiers));
            assert_eq!(modifiers, 0);

            // Hold LALT (0xA4) -> Tab / F4 / Space -> release LALT
            assert!(should_intercept_shortcut(0xA4, true, &mut modifiers));
            assert_eq!(modifiers, MOD_LALT);
            assert!(should_intercept_shortcut(0x09, true, &mut modifiers)); // Tab
            assert!(should_intercept_shortcut(0x73, true, &mut modifiers)); // F4
            assert!(should_intercept_shortcut(0x20, true, &mut modifiers)); // Space
            assert!(should_intercept_shortcut(0xA4, false, &mut modifiers));
            assert_eq!(modifiers, 0);

            // Hold LWIN (0x5B) -> R / D / Tab -> release LWIN
            assert!(should_intercept_shortcut(0x5B, true, &mut modifiers));
            assert_eq!(modifiers, MOD_LWIN);
            assert!(should_intercept_shortcut(b'R' as u32, true, &mut modifiers));
            assert!(should_intercept_shortcut(b'D' as u32, true, &mut modifiers));
            assert!(should_intercept_shortcut(0x09, true, &mut modifiers));
            assert!(should_intercept_shortcut(0x5B, false, &mut modifiers));
            assert_eq!(modifiers, 0);

            // PrintScreen & F1..=F12 intercepted
            assert!(should_intercept_shortcut(0x2C, true, &mut modifiers));
            assert!(should_intercept_shortcut(0x70, true, &mut modifiers));
            assert!(should_intercept_shortcut(0x7B, true, &mut modifiers));

            // Focus loss clears modifiers; normal letter A & Space pass through for IME
            modifiers = MOD_LCTRL | MOD_LALT;
            modifiers = 0;
            assert!(!should_intercept_shortcut(b'A' as u32, true, &mut modifiers));
            assert!(!should_intercept_shortcut(0x20, true, &mut modifiers));
        }
    }
}

#[cfg(not(windows))]
mod win_impl {
    use super::*;

    pub struct HwndHost;

    impl HwndHost {
        pub fn create(
            _parent_hwnd: RawHwnd,
            _rect: ViewportRect,
            _scale_mode: ScaleMode,
            _remote_width: u32,
            _remote_height: u32,
            _input_callback: Option<InputCallback>,
        ) -> CoreResult<Self> {
            Err(CoreError::Unsupported(
                "Win32 HwndHost is only supported on Windows".to_string(),
            ))
        }

        pub fn raw_hwnd(&self) -> RawHwnd {
            RawHwnd::default()
        }

        pub fn set_bounds(&self, _rect: ViewportRect) -> CoreResult<()> {
            Ok(())
        }

        pub fn set_visible(&self, _visible: bool) -> CoreResult<()> {
            Ok(())
        }

        pub fn set_remote_resolution(&self, _width: u32, _height: u32) {}
        pub fn set_scale_mode(&self, _mode: ScaleMode) {}
        pub fn set_input_callback(&self, _callback: Option<InputCallback>) {}
        pub fn set_pointer(&self, _update: PointerUpdate) {}
        pub fn viewport_size(&self) -> (u32, u32) {
            (0, 0)
        }

        pub fn is_on_creator_thread(&self) -> bool {
            true
        }
    }
}

pub use win_impl::HwndHost;
