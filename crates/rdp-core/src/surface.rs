use std::any::Any;
use std::ffi::c_void;
use std::fmt;
use std::ops::Deref;
use std::sync::{Arc, Condvar, Mutex};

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

/// Descriptor for one of the two `CreateDIBSection` backing slots in [`SharedDibState`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DibSlotDesc {
    pub ptr: usize,
    pub byte_len: usize,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
}

impl DibSlotDesc {
    #[inline]
    pub const fn is_valid(&self) -> bool {
        self.ptr != 0 && self.byte_len > 0 && self.width > 0 && self.height > 0 && self.stride > 0
    }

    #[inline]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Returns a shared read-only slice to this slot's pixels.
    ///
    /// # Safety
    /// Caller must ensure no writer is concurrently mutating this slot and the underlying
    /// `CreateDIBSection` remains alive for `'a`.
    #[inline]
    pub unsafe fn as_slice<'a>(&self) -> Option<&'a [u8]> {
        if !self.is_valid() {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.byte_len) })
    }

    /// Returns a mutable slice to this slot's pixels.
    ///
    /// # Safety
    /// Caller must ensure exclusive write access to this slot (e.g. `writer_active == true` for
    /// `back` while `reader_active` only reads `front`) and that the underlying `CreateDIBSection`
    /// remains alive for `'a`.
    #[inline]
    pub unsafe fn as_mut_slice<'a>(&self) -> Option<&'a mut [u8]> {
        if !self.is_valid() {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u8, self.byte_len) })
    }
}

/// Lock-free-coordinated double-buffered DIB state shared between `CpuPresenter` (render thread)
/// and `ClientEgfxHandler` (RDP client thread).
#[derive(Debug, Default)]
pub struct SharedDibState {
    pub slots: [DibSlotDesc; 2],
    pub front_idx: usize,
    pub generation: u64,
    pub writer_active: bool,
    pub reader_active: bool,
    pub pending_back_dirty: Vec<DirtyRect>,
    pub prev_front_dirty: Vec<DirtyRect>,
}

impl SharedDibState {
    #[inline]
    pub const fn back_idx(&self) -> usize {
        1 - (self.front_idx & 1)
    }

    #[inline]
    pub fn set_slots(&mut self, slot0: DibSlotDesc, slot1: DibSlotDesc) {
        self.slots = [slot0, slot1];
        self.front_idx = 0;
        self.pending_back_dirty.clear();
        self.prev_front_dirty.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    #[inline]
    pub fn clear(&mut self) {
        self.slots = [DibSlotDesc::default(); 2];
        self.pending_back_dirty.clear();
        self.prev_front_dirty.clear();
        self.generation = self.generation.wrapping_add(1);
    }
}

/// Shared double-DIB synchronization primitive (`Arc<(Mutex<SharedDibState>, Condvar)>`).
pub type SharedDibBuffer = (Mutex<SharedDibState>, Condvar);

/// Appends non-empty rectangles from `src` to `dst` and collapses `dst` into a single
/// bounding box if `dst.len() > cap`, preventing unbounded fragmentation under bursty updates.
pub fn push_and_cap_dirty_rects(dst: &mut Vec<DirtyRect>, src: &[DirtyRect], cap: usize) {
    dst.extend(src.iter().copied().filter(|r| !r.is_empty()));
    if cap > 0 && dst.len() > cap {
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_r = 0u32;
        let mut max_b = 0u32;
        for r in dst.iter() {
            min_x = min_x.min(r.x);
            min_y = min_y.min(r.y);
            max_r = max_r.max(r.x.saturating_add(r.width));
            max_b = max_b.max(r.y.saturating_add(r.height));
        }
        dst.clear();
        if min_x < max_r && min_y < max_b {
            dst.push(DirtyRect::new(min_x, min_y, max_r - min_x, max_b - min_y));
        }
    }
}

/// Subtracts all rectangles in `covered` from each rectangle in `prev`, returning the remaining
/// non-overlapping uncovered sub-rectangles.
pub fn subtract_dirty_rects(prev: &[DirtyRect], covered: &[DirtyRect]) -> Vec<DirtyRect> {
    let mut current: Vec<DirtyRect> = prev.iter().copied().filter(|r| !r.is_empty()).collect();
    if current.is_empty() || covered.is_empty() {
        return current;
    }
    let mut next = Vec::with_capacity(current.len());
    for c in covered {
        if c.is_empty() {
            continue;
        }
        next.clear();
        for &r in &current {
            subtract_single_rect(r, *c, &mut next);
        }
        std::mem::swap(&mut current, &mut next);
        if current.is_empty() {
            break;
        }
    }
    current
}

#[inline]
fn subtract_single_rect(r: DirtyRect, c: DirtyRect, out: &mut Vec<DirtyRect>) {
    let r_right = r.x.saturating_add(r.width);
    let r_bottom = r.y.saturating_add(r.height);
    let c_right = c.x.saturating_add(c.width);
    let c_bottom = c.y.saturating_add(c.height);

    let ix0 = r.x.max(c.x);
    let iy0 = r.y.max(c.y);
    let ix1 = r_right.min(c_right);
    let iy1 = r_bottom.min(c_bottom);

    if ix0 >= ix1 || iy0 >= iy1 {
        out.push(r);
        return;
    }
    if iy0 > r.y {
        out.push(DirtyRect::new(r.x, r.y, r.width, iy0 - r.y));
    }
    if r_bottom > iy1 {
        out.push(DirtyRect::new(r.x, iy1, r.width, r_bottom - iy1));
    }
    if ix0 > r.x {
        out.push(DirtyRect::new(r.x, iy0, ix0 - r.x, iy1 - iy0));
    }
    if r_right > ix1 {
        out.push(DirtyRect::new(ix1, iy0, r_right - ix1, iy1 - iy0));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtract_dirty_rects_handles_full_none_and_partial_overlap() {
        // Completely covered -> empty
        let prev = [DirtyRect::new(10, 10, 40, 40)];
        let covered = [DirtyRect::new(0, 0, 100, 100)];
        assert!(subtract_dirty_rects(&prev, &covered).is_empty());

        // No overlap -> kept unchanged
        let disjoint = [DirtyRect::new(60, 60, 20, 20)];
        assert_eq!(subtract_dirty_rects(&prev, &disjoint), prev);

        // Partial center-right overlap -> split into non-overlapping strips with exact area
        let partial = [DirtyRect::new(20, 20, 40, 20)];
        let out = subtract_dirty_rects(&prev, &partial);
        assert!(!out.is_empty());
        let orig_area: u64 = prev.iter().map(|r| u64::from(r.width) * u64::from(r.height)).sum();
        let out_area: u64 = out.iter().map(|r| u64::from(r.width) * u64::from(r.height)).sum();
        // Overlap is (20..50, 20..40) = 30 * 20 = 600
        assert_eq!(orig_area - 600, out_area);
        for i in 0..out.len() {
            for j in (i + 1)..out.len() {
                let a = out[i];
                let b = out[j];
                let overlap_x = a.x < b.x + b.width && b.x < a.x + a.width;
                let overlap_y = a.y < b.y + b.height && b.y < a.y + a.height;
                assert!(!(overlap_x && overlap_y), "sub-rects must not overlap");
            }
        }
    }

    #[test]
    fn push_and_cap_dirty_rects_collapses_into_bounding_box_over_cap() {
        let mut dst = vec![DirtyRect::new(10, 20, 5, 5), DirtyRect::new(30, 40, 10, 10)];
        let extra = [DirtyRect::new(50, 60, 20, 15)];
        push_and_cap_dirty_rects(&mut dst, &extra, 2);
        assert_eq!(dst, vec![DirtyRect::new(10, 20, 60, 55)]);
    }
}
