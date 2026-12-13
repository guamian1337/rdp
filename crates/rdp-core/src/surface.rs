use std::any::Any;
use std::ffi::c_void;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// A dirty sub-rectangle within a frame surface (in pixels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DirtyRect {
    #[inline]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[inline]
    pub const fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Clamps this rectangle to `[0..max_width, 0..max_height]`.
    #[inline]
    pub fn clamp(&self, max_width: u32, max_height: u32) -> Self {
        let x = self.x.min(max_width);
        let y = self.y.min(max_height);
        let right = self.x.saturating_add(self.width).min(max_width);
        let bottom = self.y.saturating_add(self.height).min(max_height);
        Self {
            x,
            y,
            width: right.saturating_sub(x),
            height: bottom.saturating_sub(y),
        }
    }
}

/// Send + Sync handle to a D3D11 `ID3D11Texture2D` (or compatible COM texture pointer)
/// created on the shared `ID3D11Device`.
///
/// The optional `release_guard` allows the producer (e.g. a D3D11VA hardware decoder)
/// to attach a reference-counted COM wrapper (`Arc<ID3D11Texture2D>`) erased as `Any`
/// so the underlying COM texture stays alive while the `FrameSurface` is in flight,
/// without forcing `rdp-core` to depend on the `windows` crate.
#[derive(Clone)]
pub struct D3d11TextureHandle {
    texture_ptr: usize,
    release_guard: Option<Arc<dyn Any + Send + Sync>>,
}

impl D3d11TextureHandle {
    /// Creates a handle from a raw non-null COM interface pointer address without a guard.
    ///
    /// # Lifetime invariant
    /// Consumers borrow the raw `ID3D11Texture2D` pointer without incrementing the COM refcount.
    /// The caller MUST guarantee the underlying COM texture remains valid until presentation of
    /// all clones finishes, or prefer [`Self::with_guard`].
    #[inline]
    pub const fn from_raw_addr(texture_ptr: usize) -> Option<Self> {
        if texture_ptr == 0 {
            None
        } else {
            Some(Self {
                texture_ptr,
                release_guard: None,
            })
        }
    }

    /// Creates a handle backed by a reference-counted lifetime guard (recommended).
    #[inline]
    pub fn with_guard(
        texture_ptr: *mut c_void,
        guard: Arc<dyn Any + Send + Sync>,
    ) -> Option<Self> {
        let addr = texture_ptr as usize;
        if addr == 0 {
            None
        } else {
            Some(Self {
                texture_ptr: addr,
                release_guard: Some(guard),
            })
        }
    }

    #[inline]
    pub const fn addr(&self) -> usize {
        self.texture_ptr
    }

    #[inline]
    pub const fn as_ptr(&self) -> *mut c_void {
        self.texture_ptr as *mut c_void
    }

    #[inline]
    pub fn has_guard(&self) -> bool {
        self.release_guard.is_some()
    }
}

impl fmt::Debug for D3d11TextureHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("D3d11TextureHandle")
            .field("texture_ptr", &format_args!("0x{:x}", self.texture_ptr))
            .field("guarded", &self.release_guard.is_some())
            .finish()
    }
}

/// Discriminant for [`FrameSurface`] without carrying frame payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrameSurfaceKind {
    BgraDirty,
    Nv12,
    D3d11Texture,
}

/// Tightly-packed BGRA pixel patch for a single [`DirtyRect`].
#[derive(Debug, Clone)]
pub struct BgraPatch {
    pub rect: DirtyRect,
    pub stride: u32,
    pub data: Arc<[u8]>,
}

/// Unified video/desktop frame surface passed from `rdp-client` to `rdp-render`.
#[derive(Debug, Clone)]
pub enum FrameSurface {
    /// CPU-memory 32-bit BGRA (`B8G8R8A8` / `B8G8R8X8`) framebuffer with dirty rects.
    /// If `dirty_rects` is empty, the entire frame is treated as dirty.
    BgraDirty {
        width: u32,
        height: u32,
        stride: u32,
        data: Arc<[u8]>,
        dirty_rects: Vec<DirtyRect>,
    },

    /// Sparse BGRA dirty-rect patches containing only the changed regions' pixel bytes.
    BgraPatches {
        width: u32,
        height: u32,
        patches: Vec<BgraPatch>,
    },

    /// CPU-memory planar NV12 (`Y` + interleaved `UV`) frame, typically from software H.264/AVC420 decode.
    Nv12 {
        width: u32,
        height: u32,
        y_stride: u32,
        uv_stride: u32,
        y_plane: Arc<[u8]>,
        uv_plane: Arc<[u8]>,
    },

    /// Zero-copy GPU texture residing on the single shared `ID3D11Device` (preferring iGPU).
    /// Produced by D3D11VA hardware video decoding (H.264 / AVC420) and consumed directly
    /// by the D3D11 presenter without CPU readback.
    D3d11Texture {
        width: u32,
        height: u32,
        subresource_index: u32,
        texture: D3d11TextureHandle,
    },
}

impl FrameSurface {
    #[inline]
    pub const fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::BgraDirty { width, height, .. }
            | Self::BgraPatches { width, height, .. }
            | Self::Nv12 { width, height, .. }
            | Self::D3d11Texture { width, height, .. } => (*width, *height),
        }
    }

    #[inline]
    pub const fn kind(&self) -> FrameSurfaceKind {
        match self {
            Self::BgraDirty { .. } | Self::BgraPatches { .. } => FrameSurfaceKind::BgraDirty,
            Self::Nv12 { .. } => FrameSurfaceKind::Nv12,
            Self::D3d11Texture { .. } => FrameSurfaceKind::D3d11Texture,
        }
    }
}
