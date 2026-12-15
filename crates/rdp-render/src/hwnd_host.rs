use std::sync::{Arc, Mutex};

use rdp_core::{
    CoreError, CoreResult, InputCallback, InputEvent, KeyboardCaptureMode, MouseButton,
    PointerUpdate, RawHwnd, ScaleMode, ViewportRect,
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
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};

    use tracing::{debug, info, warn};
    use windows::Win32::Foundation::{FALSE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CreateBitmap, CreateDIBSection,
        DIB_RGB_COLORS, DeleteObject, EndPaint, HBITMAP, HBRUSH, HGDIOBJ, PAINTSTRUCT,
        ScreenToClient,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
        RIDEV_NOHOTKEYS, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::{
        CREATESTRUCTW, CallNextHookEx, CreateIconIndirect, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyWindow, DispatchMessageW, GA_ROOT, GWLP_USERDATA, GetAncestor,
        GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
        GetWindowThreadProcessId, HC_ACTION, HCURSOR, HICON, HTCLIENT, ICONINFO, IDC_ARROW,
        IsChild, IsWindow, IsWindowVisible, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LoadCursorW,
        MA_ACTIVATE, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW, RegisterClassW, RI_KEY_BREAK,
        RI_KEY_E0, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SetCursor,
        SetWindowLongPtrW, SetWindowPos, SetWindowsHookExW, ShowWindow, TranslateMessage,
        WH_KEYBOARD_LL, WINDOW_EX_STYLE, WM_APP, WM_CHAR, WM_ERASEBKGND, WM_INPUT, WM_KEYDOWN,
        WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
        WM_MOUSEACTIVATE, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_NCDESTROY,
        WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETFOCUS, WM_SETCURSOR, WM_SIZE,
        WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WNDCLASS_STYLES,
        WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WindowFromPoint, XBUTTON1,
    };
    use windows::core::{PCWSTR, w};

    const VIEWPORT_CLASS_NAME: PCWSTR = w!("RdpNativeViewportHostClass");
    const WM_DESTROY_HOST: u32 = WM_APP + 1;
    const WM_REFRESH_CURSOR: u32 = WM_APP + 2;

    const MOD_LWIN: u8 = 1 << 0;
    const MOD_RWIN: u8 = 1 << 1;
    const MOD_LCTRL: u8 = 1 << 2;
    const MOD_RCTRL: u8 = 1 << 3;
    const MOD_LALT: u8 = 1 << 4;
    const MOD_RALT: u8 = 1 << 5;

    const MODE_RAW_INPUT: u8 = 0;
    const MODE_LEGACY_HOOK: u8 = 1;

    static KEYBOARD_MODE: AtomicU8 = AtomicU8::new(MODE_RAW_INPUT);
    static ACTIVE_HWND: AtomicIsize = AtomicIsize::new(0);
    static RAWINPUT_HWND: AtomicIsize = AtomicIsize::new(0);
    static MODIFIER_MASK: AtomicU8 = AtomicU8::new(0);
    static ACTIVE_INPUT_CB: Mutex<Option<InputCallback>> = Mutex::new(None);
    static KBD_HOOK_THREAD: OnceLock<()> = OnceLock::new();
    static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

    #[inline]
    fn extract_raw_keyboard_event(vkey: u16, make_code: u16, flags: u16) -> Option<(u16, bool, bool)> {
        // Ignore Windows fake prefix / overrun markers (e.g. 0xFF for Pause/Break).
        if vkey == 0xFF {
            return None;
        }
        let pressed = (flags & RI_KEY_BREAK as u16) == 0;
        let mut extended = (flags & RI_KEY_E0 as u16) != 0;
        let mut scancode = make_code & 0xFF;
        if scancode == 0 {
            if vkey == 0x5B {
                scancode = 0x5B;
                extended = true;
            } else if vkey == 0x5C {
                scancode = 0x5C;
                extended = true;
            } else {
                return None;
            }
        }
        Some((scancode, extended, pressed))
    }

    fn register_raw_keyboard(hwnd: HWND) {
        let rid = [RAWINPUTDEVICE {
            usUsagePage: 0x01, // HID_USAGE_PAGE_GENERIC
            usUsage: 0x06,     // HID_USAGE_GENERIC_KEYBOARD
            dwFlags: RIDEV_NOHOTKEYS,
            hwndTarget: hwnd,
        }];
        unsafe {
            if let Err(e) = RegisterRawInputDevices(&rid, std::mem::size_of::<RAWINPUTDEVICE>() as u32) {
                warn!(error = %e, "RegisterRawInputDevices(RIDEV_NOHOTKEYS) failed");
            } else {
                RAWINPUT_HWND.store(hwnd.0 as isize, Ordering::Release);
            }
        }
    }

    fn remove_keyboard_raw_input() {
        RAWINPUT_HWND.store(0, Ordering::Release);
        let rid = [RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x06,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: HWND::default(),
        }];
        unsafe {
            let _ = RegisterRawInputDevices(&rid, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        }
    }

    fn unregister_raw_keyboard(hwnd: HWND) {
        let hwnd_raw = hwnd.0 as isize;
        if RAWINPUT_HWND
            .compare_exchange(hwnd_raw, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            remove_keyboard_raw_input();
        }
    }

    #[inline]
    fn extract_ll_scancode(kb: &KBDLLHOOKSTRUCT) -> (u16, bool) {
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
        (scancode, extended)
    }

    fn should_swallow_local_shortcut(vk: u32, pressed: bool, modifiers: &mut u8) -> bool {
        let bit = match vk {
            0x11 | 0xA2 => Some(MOD_LCTRL),
            0xA3 => Some(MOD_RCTRL),
            0x12 | 0xA4 => Some(MOD_LALT),
            0xA5 => Some(MOD_RALT),
            0x5B => Some(MOD_LWIN),
            0x5C => Some(MOD_RWIN),
            _ => None,
        };
        let prev = *modifiers;
        if let Some(b) = bit {
            if pressed {
                *modifiers |= b;
            } else {
                *modifiers &= !b;
            }
            if vk == 0x5B || vk == 0x5C {
                return pressed || (prev & b) != 0;
            }
            return pressed;
        }
        if !pressed {
            return false;
        }
        *modifiers != 0 || vk == 0x2C || (0x70..=0x7B).contains(&vk)
    }

    unsafe extern "system" fn low_level_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code != HC_ACTION as i32 || KEYBOARD_MODE.load(Ordering::Acquire) != MODE_LEGACY_HOOK {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let active_raw = ACTIVE_HWND.load(Ordering::Acquire);
        if active_raw == 0 {
            MODIFIER_MASK.store(0, Ordering::Release);
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let active = HWND(active_raw as *mut c_void);
        let is_active_foreground = unsafe {
            IsWindowVisible(active).as_bool()
                && GetAncestor(active, GA_ROOT) == GetForegroundWindow()
        };
        if !is_active_foreground {
            MODIFIER_MASK.store(0, Ordering::Release);
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let pressed = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);

        let mut mods = MODIFIER_MASK.load(Ordering::Acquire);
        let swallow = should_swallow_local_shortcut(kb.vkCode, pressed, &mut mods);
        MODIFIER_MASK.store(mods, Ordering::Release);

        let (scancode, extended) = extract_ll_scancode(kb);
        if scancode != 0 {
            if let Some(cb) = ACTIVE_INPUT_CB.lock().ok().and_then(|g| g.clone()) {
                cb(InputEvent::Key {
                    scancode,
                    extended,
                    pressed,
                });
            }
        }

        if swallow {
            LRESULT(1)
        } else {
            unsafe { CallNextHookEx(None, code, wparam, lparam) }
        }
    }

    fn ensure_keyboard_hook_installed() {
        KBD_HOOK_THREAD.get_or_init(|| {
            if let Err(e) = std::thread::Builder::new()
                .name("rdp-kbd-hook".to_string())
                .spawn(|| unsafe {
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);

                    let hmod = GetModuleHandleW(None).ok().map(HINSTANCE::from);
                    match SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hmod, 0) {
                        Ok(hhook) => {
                            HOOK_INSTALLED.store(true, Ordering::Release);
                            info!(
                                hook = hhook.0 as isize,
                                tid = GetCurrentThreadId(),
                                "Installed resident WH_KEYBOARD_LL hook on rdp-kbd-hook thread"
                            );
                        }
                        Err(e) => {
                            warn!(error = %e, "SetWindowsHookExW(WH_KEYBOARD_LL) failed");
                            return;
                        }
                    }

                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                })
            {
                warn!(error = %e, "Failed to spawn rdp-kbd-hook thread");
            }
        });
    }

    fn activate_keyboard_capture(hwnd: HWND, cb: Option<InputCallback>) {
        match KEYBOARD_MODE.load(Ordering::Acquire) {
            MODE_LEGACY_HOOK => {
                // Clear kernel `pHidTable->dwFlags & 0x10` (registered by winit or prior
                // Raw Input mode) so win32kfull delivers WH_KEYBOARD_LL to this process.
                remove_keyboard_raw_input();
                ensure_keyboard_hook_installed();
                if let Ok(mut guard) = ACTIVE_INPUT_CB.lock() {
                    *guard = cb;
                }
                MODIFIER_MASK.store(0, Ordering::Release);
                ACTIVE_HWND.store(hwnd.0 as isize, Ordering::Release);
            }
            _ => {
                ACTIVE_HWND.store(0, Ordering::Release);
                MODIFIER_MASK.store(0, Ordering::Release);
                register_raw_keyboard(hwnd);
            }
        }
    }

    fn deactivate_keyboard_capture(hwnd: HWND) {
        unregister_raw_keyboard(hwnd);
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
                deactivate_keyboard_capture(hwnd);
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
            WM_INPUT => {
                let is_active_foreground = unsafe {
                    IsWindowVisible(hwnd).as_bool()
                        && GetAncestor(hwnd, GA_ROOT) == GetForegroundWindow()
                };
                if is_active_foreground {
                    let mut raw = RAWINPUT::default();
                    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
                    let read = unsafe {
                        GetRawInputData(
                            HRAWINPUT(lparam.0 as *mut c_void),
                            RID_INPUT,
                            Some(&mut raw as *mut RAWINPUT as *mut c_void),
                            &mut size,
                            std::mem::size_of::<RAWINPUTHEADER>() as u32,
                        )
                    };
                    if read != u32::MAX && raw.header.dwType == RIM_TYPEKEYBOARD.0 {
                        let kb = unsafe { raw.data.keyboard };
                        if let Some((scancode, extended, pressed)) =
                            extract_raw_keyboard_event(kb.VKey, kb.MakeCode, kb.Flags)
                        {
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
                    }
                }
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                let legacy_hook_active = KEYBOARD_MODE.load(Ordering::Acquire) == MODE_LEGACY_HOOK
                    && HOOK_INSTALLED.load(Ordering::Acquire);
                if RAWINPUT_HWND.load(Ordering::Acquire) != hwnd.0 as isize && !legacy_hook_active {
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
                }
                return LRESULT(0);
            }
            WM_CHAR => {
                return LRESULT(0);
            }
            WM_SETFOCUS | WM_KILLFOCUS => {
                let focused = msg == WM_SETFOCUS;
                if focused {
                    if let Some(state) = get_state_arc(hwnd) {
                        let cb = state.lock().ok().and_then(|guard| {
                            guard.emit(InputEvent::FocusChanged { focused: true });
                            guard.input_callback.clone()
                        });
                        activate_keyboard_capture(hwnd, cb);
                    }
                } else {
                    MODIFIER_MASK.store(0, Ordering::Release);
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
            if visible {
                let cb = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|guard| guard.input_callback.clone());
                activate_keyboard_capture(hwnd, cb);
            } else {
                deactivate_keyboard_capture(hwnd);
            }
            Ok(())
        }

        pub fn set_keyboard_capture_mode(&self, mode: KeyboardCaptureMode) {
            let encoded = match mode {
                KeyboardCaptureMode::RawInput => MODE_RAW_INPUT,
                KeyboardCaptureMode::LegacyHook => MODE_LEGACY_HOOK,
            };
            KEYBOARD_MODE.store(encoded, Ordering::Release);
            let hwnd = self.hwnd();
            let is_visible = unsafe { IsWindowVisible(hwnd).as_bool() };
            if is_visible {
                let cb = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|guard| guard.input_callback.clone());
                activate_keyboard_capture(hwnd, cb);
            } else if encoded == MODE_LEGACY_HOOK {
                remove_keyboard_raw_input();
            }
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
                    deactivate_keyboard_capture(hwnd);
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
        #[ignore = "uses global SendInput and foreground window; run with --ignored --test-threads=1"]
        fn resident_hook_intercepts_win_key_for_visible_foreground_host() {
            use std::sync::atomic::AtomicBool;
            use windows::Win32::UI::Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
                SendInput, VIRTUAL_KEY,
            };
            use windows::Win32::UI::WindowsAndMessaging::{SetForegroundWindow, WS_OVERLAPPEDWINDOW};

            let hmodule = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
            let parent = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!("RdpWinKeyHookTest"),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    200,
                    150,
                    None,
                    None,
                    Some(hmodule.into()),
                    None,
                )
            }
            .expect("CreateWindowExW test parent");
            unsafe {
                let _ = ShowWindow(parent, SW_SHOWNOACTIVATE);
                let _ = SetForegroundWindow(parent);
            }

            let got_win_down = Arc::new(AtomicBool::new(false));
            let got_win_up = Arc::new(AtomicBool::new(false));
            let d = Arc::clone(&got_win_down);
            let u = Arc::clone(&got_win_up);
            let cb: InputCallback = Arc::new(move |ev| {
                if let InputEvent::Key {
                    scancode: 0x5B,
                    extended: true,
                    pressed,
                } = ev
                {
                    if pressed {
                        d.store(true, Ordering::Release);
                    } else {
                        u.store(true, Ordering::Release);
                    }
                }
            });

            let host = HwndHost::create(
                RawHwnd::from_raw(parent.0 as isize),
                ViewportRect::new(0, 0, 200, 150),
                ScaleMode::Original,
                200,
                150,
                Some(cb),
            )
            .expect("HwndHost::create");
            host.set_visible(true).expect("set_visible(true)");
            std::thread::sleep(std::time::Duration::from_millis(200));

            let down = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0x5B),
                        wScan: 0x5B,
                        dwFlags: KEYEVENTF_EXTENDEDKEY,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            let mut up = down;
            up.Anonymous.ki.dwFlags = KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP;

            let fg = unsafe { GetForegroundWindow() };
            if fg == parent {
                let sent = unsafe { SendInput(&[down, up], std::mem::size_of::<INPUT>() as i32) };
                assert_eq!(sent, 2);
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
                while std::time::Instant::now() < deadline {
                    unsafe {
                        let mut msg = MSG::default();
                        while windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
                            &mut msg,
                            None,
                            0,
                            0,
                            windows::Win32::UI::WindowsAndMessaging::PM_REMOVE,
                        )
                        .as_bool()
                        {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                    if got_win_down.load(Ordering::Acquire) && got_win_up.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                assert!(got_win_down.load(Ordering::Acquire), "remote must receive Win down");
                assert!(got_win_up.load(Ordering::Acquire), "remote must receive Win up");
                assert_eq!(
                    unsafe { GetForegroundWindow() },
                    parent,
                    "local Start Menu must not steal focus"
                );
            }

            drop(host);
            unsafe {
                let _ = DestroyWindow(parent);
            }
        }

        #[test]
        fn extract_raw_keyboard_event_handles_win_and_fake_prefix() {
            assert_eq!(extract_raw_keyboard_event(0xFF, 0x2A, 0), None);
            assert_eq!(extract_raw_keyboard_event(0x5B, 0, 0), Some((0x5B, true, true)));
            assert_eq!(
                extract_raw_keyboard_event(0x5B, 0x5B, RI_KEY_E0 as u16 | RI_KEY_BREAK as u16),
                Some((0x5B, true, false))
            );
            assert_eq!(
                extract_raw_keyboard_event(b'A' as u16, 0x1E, 0),
                Some((0x1E, false, true))
            );
        }

        #[test]
        fn should_swallow_local_shortcut_handles_win_and_alt_tab() {
            let mut mods = 0u8;
            assert!(should_swallow_local_shortcut(0x5B, true, &mut mods));
            assert!(should_swallow_local_shortcut(0x5B, false, &mut mods));
            assert_eq!(mods, 0);

            assert!(should_swallow_local_shortcut(0xA4, true, &mut mods)); // LALT down
            assert!(should_swallow_local_shortcut(0x09, true, &mut mods)); // Tab down
            assert!(!should_swallow_local_shortcut(0x09, false, &mut mods)); // Tab up
            assert!(!should_swallow_local_shortcut(0xA4, false, &mut mods)); // LALT up
            assert_eq!(mods, 0);

            assert!(!should_swallow_local_shortcut(b'A' as u32, true, &mut mods));
        }

        #[test]
        fn extract_ll_scancode_handles_win_key_fallback_and_extended_flag() {
            let mut kb = KBDLLHOOKSTRUCT::default();
            kb.vkCode = 0x5B;
            kb.scanCode = 0;
            assert_eq!(extract_ll_scancode(&kb), (0x5B, true));

            kb.vkCode = 0x5C;
            kb.scanCode = 0;
            assert_eq!(extract_ll_scancode(&kb), (0x5C, true));

            kb.vkCode = b'A' as u32;
            kb.scanCode = 0x1E;
            assert_eq!(extract_ll_scancode(&kb), (0x1E, false));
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
        pub fn set_keyboard_capture_mode(&self, _mode: KeyboardCaptureMode) {}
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
