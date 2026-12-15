use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::CoreResult;
use crate::gpu::{ActiveRenderBackend, D3d11DeviceHandle, GpuAdapterInfo, RenderBackend};
use crate::surface::FrameSurface;

/// Platform-agnostic wrapper for a Win32 `HWND` (`isize`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RawHwnd(pub isize);

impl RawHwnd {
    #[inline]
    pub const fn from_raw(raw: isize) -> Self {
        Self(raw)
    }

    #[inline]
    pub const fn as_isize(self) -> isize {
        self.0
    }

    #[inline]
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }
}

/// Child viewport bounds in parent client-area physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ViewportRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ViewportRect {
    #[inline]
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// How the remote desktop surface is scaled inside the child HWND viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ScaleMode {
    /// Preserve aspect ratio and fit inside viewport (letterbox/pillarbox).
    #[default]
    Fit,
    /// 1:1 pixel mapping (no scaling).
    Original,
    /// Stretch to fill the entire viewport.
    Stretch,
}

/// Keyboard capture strategy for the Win32 child viewport HWND.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum KeyboardCaptureMode {
    /// Use `RegisterRawInputDevices(..., RIDEV_NOHOTKEYS)` + `WM_INPUT`.
    /// Suppresses `Win` key and app hotkeys while bypassing local IME,
    /// leaving OS-reserved switching (`Alt+Tab`, `Ctrl+Alt+Del`) to Windows.
    #[default]
    RawInput,
    /// Unregister keyboard Raw Input (`RIDEV_REMOVE`) to clear the kernel
    /// `pHidTable->dwFlags & 0x10` flag, and install a resident `WH_KEYBOARD_LL`
    /// hook so `Win` and `Alt+Tab` can both be intercepted in-process.
    LegacyHook,
}

/// How the remote desktop's server-side resolution is managed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ResolutionMode {
    /// Dynamically resize the remote desktop (via DisplayControl) to match the viewport.
    #[default]
    Dynamic,
    /// Keep the remote desktop at a fixed resolution regardless of local window/sidebar size.
    Fixed { width: u32, height: u32 },
}

/// Per-frame presentation statistics returned by [`ViewportPresenter::present`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PresentStats {
    pub backend: ActiveRenderBackend,
    pub frame_width: u32,
    pub frame_height: u32,
    pub dirty_rect_count: usize,
    pub present_time_us: u64,
    pub dropped_frames: u64,
    pub fallback_occurred: bool,
}

/// Mouse buttons captured from the child viewport HWND.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// Input events emitted by the independent Win32 child HWND and forwarded to IronRDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InputEvent {
    /// Hardware keyboard scancode event (XT Set 1 scancode).
    Key {
        scancode: u16,
        extended: bool,
        pressed: bool,
    },
    /// Unicode character input (e.g. IME / non-ASCII).
    Unicode { codepoint: char, pressed: bool },
    /// Mouse pointer movement in remote desktop pixel coordinates.
    MouseMove { x: i32, y: i32 },
    /// Mouse button press/release in remote desktop pixel coordinates.
    MouseButton {
        button: MouseButton,
        pressed: bool,
        x: i32,
        y: i32,
    },
    /// Mouse wheel scroll (`delta_y` vertical, `delta_x` horizontal, in standard 120-unit notches).
    MouseWheel {
        delta_x: i16,
        delta_y: i16,
        x: i32,
        y: i32,
    },
    /// Keyboard/window focus change on the child viewport HWND.
    FocusChanged { focused: bool },
}

/// Callback invoked synchronously or via channel from the child HWND window procedure
/// when user input occurs inside the RDP viewport.
pub type InputCallback = Arc<dyn Fn(InputEvent) + Send + Sync + 'static>;

/// Contract for the independent Win32 child `HWND` presenter (`rdp-render`).
///
/// The presenter lives outside Slint's pure-CPU render tree so RDP video frames
/// never pass through Slint's UI compositor.
pub trait ViewportPresenter {
    /// Creates and attaches the child `HWND` to `parent_hwnd` at `rect`.
    /// Returns the created child `HWND`.
    fn attach(&mut self, parent_hwnd: RawHwnd, rect: ViewportRect) -> CoreResult<RawHwnd>;

    /// Detaches and destroys the child `HWND` and its presentation resources.
    fn detach(&mut self) -> CoreResult<()>;

    /// Returns the currently attached child `HWND`, if any.
    fn child_hwnd(&self) -> Option<RawHwnd>;

    /// Updates the child `HWND` position and size in parent client physical pixels.
    fn set_bounds(&mut self, rect: ViewportRect) -> CoreResult<()>;

    /// Shows or hides the child `HWND`.
    ///
    /// Critical for Win32 airspace management: MUST be set to `false` whenever the user
    /// switches to a non-RDP UI module, opens a modal dialog, or overlays Slint popups.
    fn set_visible(&mut self, visible: bool) -> CoreResult<()>;

    /// Informs the presenter of the remote desktop resolution for accurate mouse coordinate
    /// mapping under [`ScaleMode`].
    fn set_remote_resolution(&mut self, width: u32, height: u32);

    /// Presents a frame surface (`BgraDirty`, `Nv12`, or zero-copy `D3d11Texture`).
    fn present(&mut self, surface: FrameSurface) -> CoreResult<PresentStats>;

    /// Sets the viewport scaling mode (`Fit`, `Original`, `Stretch`).
    fn set_scale_mode(&mut self, mode: ScaleMode);

    /// Returns the current scaling mode.
    fn scale_mode(&self) -> ScaleMode;

    /// Switches or re-initializes the presentation backend at runtime (`AutoD3d11` <-> `ForceCpu`).
    /// Returns the actual active backend after any fallback.
    fn set_backend(&mut self, backend: RenderBackend) -> CoreResult<ActiveRenderBackend>;

    /// Returns the currently active presentation backend.
    fn active_backend(&self) -> ActiveRenderBackend;

    /// Returns the single shared `ID3D11Device` handle (when D3D11 is active) so D3D11VA
    /// decoders in `rdp-client` can produce zero-copy `D3d11Texture` frames.
    fn device_handle(&self) -> Option<D3d11DeviceHandle>;

    /// Returns information about the selected GPU adapter, if D3D11 is active.
    fn adapter_info(&self) -> Option<GpuAdapterInfo>;

    /// Registers (or clears) the callback receiving keyboard/mouse/focus events from the child HWND.
    fn set_input_callback(&mut self, callback: Option<InputCallback>);
}
