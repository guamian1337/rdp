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
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::sync::OnceLock;

    use tracing::{debug, info, warn};
    use windows::Win32::Foundation::{FALSE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CreateBitmap, CreateDIBSection,
        DIB_RGB_COLORS, DeleteObject, EndPaint, HBITMAP, HBRUSH, HGDIOBJ, PAINTSTRUCT,
        ScreenToClient,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, GetFocus, SetFocus, VK_CONTROL, VK_MENU,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CREATESTRUCTW, CallNextHookEx, CreateIconIndirect, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyWindow, GA_ROOT, GWLP_USERDATA, GetAncestor, GetCursorPos,
        GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId, HC_ACTION, HCURSOR,
        HHOOK, HICON, HTCLIENT, ICONINFO, IDC_ARROW, IsChild, IsWindow, KBDLLHOOKSTRUCT,
        LLKHF_ALTDOWN, LLKHF_EXTENDED, LoadCursorW, MA_ACTIVATE, PostMessageW, RegisterClassW,
        SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SetCursor, SetWindowLongPtrW,
        SetWindowPos, SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx, WH_KEYBOARD_LL,
        WINDOW_EX_STYLE, WM_APP, WM_CHAR, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE,
        WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_NCDESTROY, WM_PAINT,
        WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETFOCUS, WM_SETCURSOR, WM_SIZE, WM_SYSKEYDOWN,
        WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WNDCLASS_STYLES, WS_CHILD,
        WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WindowFromPoint, XBUTTON1,
    };
    use windows::core::{PCWSTR, w};

    const VIEWPORT_CLASS_NAME: PCWSTR = w!("RdpNativeViewportHostClass");
    const WM_DESTROY_HOST: u32 = WM_APP + 1;
    const WM_REFRESH_CURSOR: u32 = WM_APP + 2;

    #[derive(Default)]
    struct KeyboardHookState {
        hook: isize,
        active_hwnd: isize,
        state: Option<Arc<Mutex<HostState>>>,
        win_held: bool,
    }

    thread_local! {
        static KB_HOOK_STATE: RefCell<KeyboardHookState> = RefCell::new(KeyboardHookState::default());
    }

    fn should_intercept_system_shortcut(
        vk: u32,
        pressed: bool,
        alt_down: bool,
        ctrl_down: bool,
        win_held: &mut bool,
    ) -> bool {
        const VK_CONTROL_U32: u32 = 0x11;
        const VK_MENU_U32: u32 = 0x12;
        const VK_SNAPSHOT_U32: u32 = 0x2C;
        const VK_LWIN_U32: u32 = 0x5B;
        const VK_RWIN_U32: u32 = 0x5C;
        const VK_F1_U32: u32 = 0x70;
        const VK_F12_U32: u32 = 0x7B;
        const VK_LCONTROL_U32: u32 = 0xA2;
        const VK_RCONTROL_U32: u32 = 0xA3;
        const VK_LMENU_U32: u32 = 0xA4;
        const VK_RMENU_U32: u32 = 0xA5;

        if vk == VK_LWIN_U32 || vk == VK_RWIN_U32 {
            *win_held = pressed;
            return true;
        }
        if *win_held {
            return true;
        }
        if matches!(
            vk,
            VK_CONTROL_U32
                | VK_MENU_U32
                | VK_LCONTROL_U32
                | VK_RCONTROL_U32
                | VK_LMENU_U32
                | VK_RMENU_U32
        ) {
            return true;
        }
        if alt_down || ctrl_down {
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
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };

        let action: Option<(Arc<Mutex<HostState>>, u16, bool, bool)> = KB_HOOK_STATE.with(|cell| {
            let Ok(mut st) = cell.try_borrow_mut() else {
                return None;
            };
            if st.active_hwnd == 0 {
                st.win_held = false;
                return None;
            }
            let active = HWND(st.active_hwnd as *mut c_void);
            let is_focused = unsafe {
                GetFocus() == active && GetAncestor(active, GA_ROOT) == GetForegroundWindow()
            };
            if !is_focused {
                st.win_held = false;
                return None;
            }
            let Some(state) = st.state.as_ref().cloned() else {
                st.win_held = false;
                return None;
            };

            let pressed = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let alt_down = (kb.flags.0 & LLKHF_ALTDOWN.0) != 0
                || unsafe { (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0 };
            let ctrl_down =
                unsafe { (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 };

            if !should_intercept_system_shortcut(
                kb.vkCode,
                pressed,
                alt_down,
                ctrl_down,
                &mut st.win_held,
            ) {
                return None;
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
            Some((state, scancode, extended, pressed))
        });

        if let Some((state, scancode, extended, pressed)) = action {
            if scancode != 0 {
                if let Ok(guard) = state.lock() {
                    guard.emit(InputEvent::Key {
                        scancode,
                        extended,
                        pressed,
                    });
                }
            }
            return LRESULT(1);
        }

        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    fn install_keyboard_hook_for(hwnd: HWND, state: Arc<Mutex<HostState>>) {
        let hwnd_raw = hwnd.0 as isize;
        KB_HOOK_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            st.active_hwnd = hwnd_raw;
            st.state = Some(state);
            st.win_held = false;
            if st.hook == 0 {
                let hmod = unsafe { GetModuleHandleW(None) }.ok().map(HINSTANCE::from);
                match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hmod, 0) } {
                    Ok(hhook) => {
                        st.hook = hhook.0 as isize;
                        info!(hwnd = hwnd_raw, hook = st.hook, "Installed WH_KEYBOARD_LL hook for RDP viewport");
                    }
                    Err(e) => {
                        warn!(error = %e, "SetWindowsHookExW(WH_KEYBOARD_LL) failed");
                    }
                }
            }
        });
    }

    fn uninstall_keyboard_hook_for(hwnd: HWND) {
        let hwnd_raw = hwnd.0 as isize;
        KB_HOOK_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            if st.active_hwnd != hwnd_raw && hwnd_raw != 0 {
                return;
            }
            st.active_hwnd = 0;
            st.state = None;
            st.win_held = false;
            if st.hook != 0 {
                let hhook = HHOOK(st.hook as *mut c_void);
                st.hook = 0;
                unsafe {
                    let _ = UnhookWindowsHookEx(hhook);
                }
            }
        });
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
                uninstall_keyboard_hook_for(hwnd);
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
                        install_keyboard_hook_for(hwnd, Arc::clone(&state));
                        if let Ok(guard) = state.lock() {
                            guard.emit(InputEvent::FocusChanged { focused: true });
                        }
                    }
                } else {
                    uninstall_keyboard_hook_for(hwnd);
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
                guard.input_callback = callback;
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
                    uninstall_keyboard_hook_for(hwnd);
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
        fn should_intercept_system_shortcut_matches_expected_keys() {
            let mut win_held = false;

            // Win key press/release + Win+D combo
            assert!(should_intercept_system_shortcut(0x5B, true, false, false, &mut win_held));
            assert!(win_held);
            assert!(should_intercept_system_shortcut(b'D' as u32, true, false, false, &mut win_held));
            assert!(should_intercept_system_shortcut(0x5B, false, false, false, &mut win_held));
            assert!(!win_held);

            // Standalone modifier keys (Ctrl / Alt)
            assert!(should_intercept_system_shortcut(0xA2, true, false, false, &mut win_held)); // VK_LCONTROL
            assert!(should_intercept_system_shortcut(0xA2, false, false, false, &mut win_held));
            assert!(should_intercept_system_shortcut(0xA4, true, false, false, &mut win_held)); // VK_LMENU
            assert!(should_intercept_system_shortcut(0xA4, false, false, false, &mut win_held));

            // Alt+Tab, Alt+Esc, Alt+F4, Alt+Space
            assert!(should_intercept_system_shortcut(0x09, true, true, false, &mut win_held));
            assert!(should_intercept_system_shortcut(0x1B, true, true, false, &mut win_held));
            assert!(should_intercept_system_shortcut(0x73, true, true, false, &mut win_held));
            assert!(should_intercept_system_shortcut(0x20, true, true, false, &mut win_held));

            // Ctrl+Esc, Ctrl+C, Ctrl+Space & PrintScreen / F1-F12
            assert!(should_intercept_system_shortcut(0x1B, true, false, true, &mut win_held));
            assert!(should_intercept_system_shortcut(b'C' as u32, true, false, true, &mut win_held));
            assert!(should_intercept_system_shortcut(0x20, true, false, true, &mut win_held));
            assert!(should_intercept_system_shortcut(0x2C, true, false, false, &mut win_held));
            assert!(should_intercept_system_shortcut(0x70, true, false, false, &mut win_held)); // F1
            assert!(should_intercept_system_shortcut(0x7B, true, false, false, &mut win_held)); // F12

            // Normal letter keys without Ctrl/Alt/Win pass through for IME
            assert!(!should_intercept_system_shortcut(b'A' as u32, true, false, false, &mut win_held));
            assert!(!should_intercept_system_shortcut(0x20, true, false, false, &mut win_held)); // Space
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
