use std::any::Any;
use std::ffi::c_void;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::CoreResult;
use crate::surface::{DirtyRect, FrameSurface};

/// User/configuration preference for how the RDP viewport is rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum RenderBackend {
    /// Prefer D3D11 hardware presentation (favoring integrated GPU) with automatic
    /// seamless fallback to pure-CPU GDI/BitBlt presentation if D3D11 is unavailable
    /// or encounters an unrecoverable device error.
    #[default]
    AutoD3d11,
    /// Force pure-CPU presentation (zero GPU/D3D11 usage).
    ForceCpu,
}

/// The render backend currently active in the viewport presenter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ActiveRenderBackend {
    D3d11,
    #[default]
    Cpu,
}

impl ActiveRenderBackend {
    #[inline]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::D3d11 => "D3D11",
            Self::Cpu => "CPU (GDI)",
        }
    }
}

/// Metadata describing a DXGI graphics adapter considered for D3D11 presentation/decoding.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GpuAdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub luid_low: u32,
    pub luid_high: i32,
    pub is_integrated: bool,
    pub is_software: bool,
    pub dedicated_vram_mb: u64,
    pub shared_system_mb: u64,
}

/// Configuration for selecting and initializing the shared D3D11 device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDeviceConfig {
    pub backend: RenderBackend,
    /// Prefer integrated GPU (iGPU) over discrete GPU to minimize idle power and PCIe wakeups.
    pub prefer_integrated_gpu: bool,
    /// Create D3D11 device with `VIDEO_SUPPORT` and multithread protection so D3D11VA decoders
    /// can share the exact same `ID3D11Device` for zero-copy texture presentation.
    pub enable_video_support: bool,
    /// Allow Microsoft Basic Render Driver (WARP). Defaults to `false` because our pure-CPU
    /// GDI dirty-rect presenter uses significantly less CPU than WARP.
    pub allow_warp_fallback: bool,
    /// Optional explicit adapter LUID `(low, high)` override.
    pub preferred_adapter_luid: Option<(u32, i32)>,
}

impl Default for GpuDeviceConfig {
    fn default() -> Self {
        Self {
            backend: RenderBackend::AutoD3d11,
            prefer_integrated_gpu: true,
            enable_video_support: true,
            allow_warp_fallback: false,
            preferred_adapter_luid: None,
        }
    }
}

/// Send + Sync handle to the single shared `ID3D11Device` owned by `rdp-render`.
///
/// Passed to `rdp-client` / D3D11VA hardware decoders so decoded textures live on the
/// exact same device as the swapchain presenter (zero-copy).
#[derive(Clone)]
pub struct D3d11DeviceHandle {
    device_ptr: usize,
    adapter: GpuAdapterInfo,
    release_guard: Option<Arc<dyn Any + Send + Sync>>,
}

impl D3d11DeviceHandle {
    /// Creates a handle from a raw `ID3D11Device` pointer and an optional lifetime guard
    /// (typically `Arc<ID3D11Device>`).
    ///
    /// # Lifetime invariant
    /// Consumers (such as `D3d11VaDecoderHook`) borrow the raw `ID3D11Device` pointer via
    /// `from_raw_borrowed` without incrementing the COM refcount. Callers MUST provide a
    /// `release_guard` that keeps the underlying COM device alive for at least as long as any
    /// `D3d11DeviceHandle` clone, or otherwise guarantee the pointer outlives all clones.
    #[inline]
    pub fn new(
        device_ptr: *mut c_void,
        adapter: GpuAdapterInfo,
        release_guard: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Option<Self> {
        let addr = device_ptr as usize;
        if addr == 0 {
            None
        } else {
            Some(Self {
                device_ptr: addr,
                adapter,
                release_guard,
            })
        }
    }

    #[inline]
    pub const fn addr(&self) -> usize {
        self.device_ptr
    }

    #[inline]
    pub const fn as_ptr(&self) -> *mut c_void {
        self.device_ptr as *mut c_void
    }

    #[inline]
    pub fn adapter_info(&self) -> &GpuAdapterInfo {
        &self.adapter
    }
}

impl fmt::Debug for D3d11DeviceHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("D3d11DeviceHandle")
            .field("device_ptr", &format_args!("0x{:x}", self.device_ptr))
            .field("adapter", &self.adapter)
            .field("guarded", &self.release_guard.is_some())
            .finish()
    }
}

/// Trait implemented by the presenter/render engine to expose its single shared `ID3D11Device`
/// to video decoders (D3D11VA / Media Foundation).
pub trait D3d11DeviceProvider: Send + Sync {
    /// Returns the shared `ID3D11Device` handle if D3D11 is active, or `None` when running
    /// in pure-CPU fallback mode.
    fn d3d11_device(&self) -> Option<D3d11DeviceHandle>;

    /// Returns the currently active presentation backend.
    fn active_backend(&self) -> ActiveRenderBackend;
}

/// Codec type for compressed EGFX video frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Avc420,
    Avc444,
}

/// Encoded video payload received from IronRDP EGFX (e.g., H.264 / AVC420).
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub surface_id: u16,
    pub frame_id: u32,
    pub data: Arc<[u8]>,
    pub dirty_rects: Vec<DirtyRect>,
}

/// Hook for pluggable hardware (D3D11VA) or software video decoding in `rdp-client`.
///
/// When `attach_d3d11_device(Some(handle))` succeeds, `decode` can output zero-copy
/// [`FrameSurface::D3d11Texture`] frames. When `None` is attached (or hardware decode fails),
/// the implementation seamlessly falls back to CPU output ([`FrameSurface::Nv12`] or
/// [`FrameSurface::BgraDirty`]).
pub trait VideoDecoderHook: Send {
    fn attach_d3d11_device(&mut self, device: Option<D3d11DeviceHandle>) -> CoreResult<()>;
    fn is_hardware_accelerated(&self) -> bool;
    fn decode(&mut self, packet: &EncodedVideoFrame) -> CoreResult<Option<FrameSurface>>;
    fn reset(&mut self);
}
