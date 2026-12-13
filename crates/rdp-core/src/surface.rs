use std::any::Any;
use std::ffi::c_void;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

const MAX_POOLED_BUFFER_BYTES: usize = 36 * 1024 * 1024;

enum FrameBytesStorage {
    Vec {
        buf: Vec<u8>,
        len: usize,
        return_tx: Option<crossbeam_channel::Sender<Vec<u8>>>,
    },
    Shared(Arc<[u8]>),
}

struct FrameBytesInner {
    storage: FrameBytesStorage,
}

impl Drop for FrameBytesInner {
    fn drop(&mut self) {
        if let FrameBytesStorage::Vec {
            buf,
            return_tx: Some(tx),
            ..
        } = &mut self.storage
        {
            let mut owned = std::mem::take(buf);
            if owned.capacity() <= MAX_POOLED_BUFFER_BYTES {
                owned.clear();
                let _ = tx.try_send(owned);
            }
        }
    }
}

/// Reference-counted frame pixel buffer that optionally returns its backing `Vec<u8>`
/// to a [`crossbeam_channel::Sender`] pool when the last clone is dropped.
#[derive(Clone)]
pub struct FrameBytes(Arc<FrameBytesInner>);

impl FrameBytes {
    /// Wraps `buf` (valid up to `len` bytes) and returns `buf` to `return_tx` on drop
    /// if its capacity is at most 36 MiB.
    pub fn pooled(
        buf: Vec<u8>,
        len: usize,
        return_tx: crossbeam_channel::Sender<Vec<u8>>,
    ) -> Self {
        let clamped_len = len.min(buf.len());
        Self(Arc::new(FrameBytesInner {
            storage: FrameBytesStorage::Vec {
                buf,
                len: clamped_len,
                return_tx: Some(return_tx),
            },
        }))
    }
}

impl Deref for FrameBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        match &self.0.storage {
            FrameBytesStorage::Vec { buf, len, .. } => &buf[..(*len).min(buf.len())],
            FrameBytesStorage::Shared(arc) => arc.as_ref(),
        }
    }
}

impl AsRef<[u8]> for FrameBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl fmt::Debug for FrameBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameBytes")
            .field("len", &self.len())
            .finish()
    }
}

impl PartialEq for FrameBytes {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl Eq for FrameBytes {}

impl From<Vec<u8>> for FrameBytes {
    fn from(buf: Vec<u8>) -> Self {
        let len = buf.len();
        Self(Arc::new(FrameBytesInner {
            storage: FrameBytesStorage::Vec {
                buf,
                len,
                return_tx: None,
            },
        }))
    }
}

impl From<Arc<[u8]>> for FrameBytes {
    fn from(arc: Arc<[u8]>) -> Self {
        Self(Arc::new(FrameBytesInner {
            storage: FrameBytesStorage::Shared(arc),
        }))
    }
}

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

/// AVC444 auxiliary chroma packing layout ([MS-RDPEGFX] 3.3.8.3.2 / 3.3.8.3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Avc444LayoutKind {
    V1,
    V2,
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
    pub data: FrameBytes,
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
        data: FrameBytes,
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

    /// Zero-copy GPU AVC444 / AVC444v2 frame update carrying main and/or auxiliary
    /// D3D11VA NV12 textures and their dirty rectangles for direct GPU shader composition.
    D3d11Avc444 {
        width: u32,
        height: u32,
        layout: Avc444LayoutKind,
        main: Option<(D3d11TextureHandle, u32, u32, u32, Vec<DirtyRect>)>,
        aux: Option<(D3d11TextureHandle, u32, u32, u32, Vec<DirtyRect>)>,
    },

    /// Zero-copy CPU notification indicating that `rdp-client` wrote BGRA pixels directly
    /// into the shared `CreateDIBSection` backing for the listed dirty rectangles.
    DibDirty {
        width: u32,
        height: u32,
        dirty_rects: Vec<DirtyRect>,
    },
}

/// Thread-safe descriptor for a `CreateDIBSection` pixel buffer shared between `CpuPresenter`
/// (which owns the GDI `HBITMAP`/`HDC` on the render thread) and `ClientEgfxHandler` (which
/// writes decoded BGRA pixels directly into the DIB without intermediate `patch_buf` copies).
#[derive(Debug, Default)]
pub struct SharedDibBuffer {
    ptr: usize,
    byte_len: usize,
    width: u32,
    height: u32,
    stride: usize,
}

impl SharedDibBuffer {
    #[inline]
    pub fn set(&mut self, ptr: *mut u8, byte_len: usize, width: u32, height: u32, stride: usize) {
        self.ptr = ptr as usize;
        self.byte_len = byte_len;
        self.width = width;
        self.height = height;
        self.stride = stride;
    }

    #[inline]
    pub fn clear(&mut self) {
        self.ptr = 0;
        self.byte_len = 0;
        self.width = 0;
        self.height = 0;
        self.stride = 0;
    }

    #[inline]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[inline]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> Option<&mut [u8]> {
        if self.ptr == 0 || self.byte_len == 0 {
            return None;
        }
        // SAFETY: `CpuPresenter` updates/clears this descriptor under the same `Mutex` before
        // destroying or reallocating the underlying `CreateDIBSection` bitmap.
        Some(unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u8, self.byte_len) })
    }
}

impl FrameSurface {
    #[inline]
    pub const fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::BgraDirty { width, height, .. }
            | Self::BgraPatches { width, height, .. }
            | Self::Nv12 { width, height, .. }
            | Self::D3d11Texture { width, height, .. }
            | Self::D3d11Avc444 { width, height, .. }
            | Self::DibDirty { width, height, .. } => (*width, *height),
        }
    }

    #[inline]
    pub const fn kind(&self) -> FrameSurfaceKind {
        match self {
            Self::BgraDirty { .. } | Self::BgraPatches { .. } | Self::DibDirty { .. } => {
                FrameSurfaceKind::BgraDirty
            }
            Self::Nv12 { .. } => FrameSurfaceKind::Nv12,
            Self::D3d11Texture { .. } | Self::D3d11Avc444 { .. } => FrameSurfaceKind::D3d11Texture,
        }
    }
}
