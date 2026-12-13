use std::sync::{Arc, Condvar, Mutex};

use rdp_core::{
    CoreError, CoreResult, DibSlotDesc, DirtyRect, FrameSurface, ScaleMode, SharedDibBuffer,
    SharedDibState, push_and_cap_dirty_rects,
};
use tracing::warn;

use crate::coords::compute_dest_rect;
use crate::nv12::nv12_to_bgra_slice;

#[cfg(windows)]
struct DibBacking {
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    hbitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    old_obj: windows::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut u8,
    len: usize,
}

#[cfg(windows)]
// SAFETY: `DibBacking` owns a private memory DC and DIBSection bitmap; all access is serialized
// by `&mut CpuPresenter` / `Mutex<Win32ViewportPresenter>`.
unsafe impl Send for DibBacking {}
#[cfg(windows)]
unsafe impl Sync for DibBacking {}

#[cfg(windows)]
impl Drop for DibBacking {
    fn drop(&mut self) {
        use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, HGDIOBJ, SelectObject};
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                }
                let _ = DeleteDC(self.mem_dc);
            }
            if !self.hbitmap.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.hbitmap.0));
            }
        }
    }
}

#[cfg(windows)]
impl DibBacking {
    fn create(width: u32, height: u32) -> CoreResult<Self> {
        use std::ffi::c_void;
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, HGDIOBJ, SelectObject,
        };

        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| {
                CoreError::InvalidArgument(format!("DIB dimensions overflow: {width}x{height}"))
            })?;

        let mem_dc = unsafe { CreateCompatibleDC(None) };
        if mem_dc.is_invalid() {
            return Err(CoreError::RenderBackend(
                "CreateCompatibleDC failed for CpuPresenter".to_string(),
            ));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // Top-down DIB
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
        let hbitmap = match unsafe {
            CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
        } {
            Ok(bmp) => bmp,
            Err(e) => {
                unsafe {
                    let _ = DeleteDC(mem_dc);
                }
                return Err(CoreError::RenderBackend(format!(
                    "CreateDIBSection failed ({width}x{height}): {e}"
                )));
            }
        };
        if bits_ptr.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(hbitmap.0));
                let _ = DeleteDC(mem_dc);
            }
            return Err(CoreError::RenderBackend(
                "CreateDIBSection returned null pixel pointer".to_string(),
            ));
        }
        let old_obj = unsafe { SelectObject(mem_dc, HGDIOBJ(hbitmap.0)) };
        Ok(Self {
            mem_dc,
            hbitmap,
            old_obj,
            bits: bits_ptr as *mut u8,
            len,
        })
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        if self.bits.is_null() || self.len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.bits, self.len) }
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        if self.bits.is_null() || self.len == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(self.bits, self.len) }
        }
    }
}


/// Pure-CPU GDI presenter with zero GPU/D3D11 dependencies.
///
/// Maintains a persistent top-down 32-bit BGRA `CreateDIBSection` (on Windows) plus a
/// scaled `CreateDIBSection` (via `fast_image_resize`) so dirty-rect updates only copy
/// modified pixels and `BitBlt` only changed regions to the child `HWND`.
pub struct CpuPresenter {
    fb_width: u32,
    fb_height: u32,
    #[cfg(windows)]
    dibs: [Option<DibBacking>; 2],
    #[cfg(windows)]
    front_idx: usize,
    #[cfg(windows)]
    scaled_dib: Option<DibBacking>,
    #[cfg(windows)]
    scaled_width: u32,
    #[cfg(windows)]
    scaled_height: u32,
    #[cfg(windows)]
    resizer: fast_image_resize::Resizer,
    #[cfg(windows)]
    scale_scratch: Vec<u8>,
    #[cfg(not(windows))]
    framebuffer: Vec<u8>,
    shared_dib: Arc<SharedDibBuffer>,
    last_dirty_rects: Vec<DirtyRect>,
    last_fb_resized: bool,
}

impl Drop for CpuPresenter {
    fn drop(&mut self) {
        self.invalidate_shared_dib();
    }
}

impl Default for CpuPresenter {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuPresenter {
    pub fn new() -> Self {
        Self {
            fb_width: 0,
            fb_height: 0,
            #[cfg(windows)]
            dibs: [None, None],
            #[cfg(windows)]
            front_idx: 0,
            #[cfg(windows)]
            scaled_dib: None,
            #[cfg(windows)]
            scaled_width: 0,
            #[cfg(windows)]
            scaled_height: 0,
            #[cfg(windows)]
            resizer: fast_image_resize::Resizer::new(),
            #[cfg(windows)]
            scale_scratch: Vec::new(),
            #[cfg(not(windows))]
            framebuffer: Vec::new(),
            shared_dib: Arc::new((Mutex::new(SharedDibState::default()), Condvar::new())),
            last_dirty_rects: Vec::new(),
            last_fb_resized: false,
        }
    }

    #[cfg(windows)]
    #[inline]
    fn front_dib(&self) -> Option<&DibBacking> {
        self.dibs[self.front_idx & 1].as_ref()
    }

    #[cfg(windows)]
    #[inline]
    fn front_dib_mut(&mut self) -> Option<&mut DibBacking> {
        self.dibs[self.front_idx & 1].as_mut()
    }

    /// Returns a handle to the shared double-DIB descriptor for lock-free zero-copy writes
    /// from `rdp-client` when CPU presentation is active.
    pub fn shared_dib(&self) -> Arc<SharedDibBuffer> {
        Arc::clone(&self.shared_dib)
    }

    /// Invalidates the shared double-DIB descriptor and waits for any in-flight writer/reader
    /// to finish before returning (safe to call before destroying or reallocating DIBs).
    pub fn invalidate_shared_dib(&self) {
        let (lock, cvar) = &*self.shared_dib;
        if let Ok(mut state) = lock.lock() {
            state.clear();
            while state.writer_active || state.reader_active {
                let Ok(next) = cvar.wait(state) else {
                    break;
                };
                state = next;
            }
        }
    }

    fn ensure_framebuffer_size(&mut self, width: u32, height: u32) -> CoreResult<bool> {
        let _len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| {
                CoreError::InvalidArgument(format!(
                    "Framebuffer dimensions overflow: {width}x{height}"
                ))
            })?;

        #[cfg(windows)]
        let already_sized =
            self.fb_width == width && self.fb_height == height && self.front_dib().is_some();
        #[cfg(not(windows))]
        let already_sized =
            self.fb_width == width && self.fb_height == height && self.framebuffer.len() == len;

        if already_sized {
            return Ok(false);
        }

        #[cfg(windows)]
        {
            self.invalidate_shared_dib();
            self.dibs = [None, None];
            self.front_idx = 0;
            let dib0 = DibBacking::create(width, height)?;
            let dib1 = DibBacking::create(width, height)?;
            let stride = (width as usize) * 4;
            let slot0 = DibSlotDesc {
                ptr: dib0.bits as usize,
                byte_len: dib0.len,
                width,
                height,
                stride,
            };
            let slot1 = DibSlotDesc {
                ptr: dib1.bits as usize,
                byte_len: dib1.len,
                width,
                height,
                stride,
            };
            let (lock, _) = &*self.shared_dib;
            if let Ok(mut state) = lock.lock() {
                state.set_slots(slot0, slot1);
            }
            self.dibs = [Some(dib0), Some(dib1)];
        }

        #[cfg(not(windows))]
        {
            self.framebuffer.resize(len, 0);
        }

        self.fb_width = width;
        self.fb_height = height;
        self.last_fb_resized = true;
        Ok(true)
    }

    #[cfg(windows)]
    fn ensure_scaled_dib_size(&mut self, width: u32, height: u32) -> CoreResult<bool> {
        if self.scaled_width == width && self.scaled_height == height && self.scaled_dib.is_some() {
            return Ok(false);
        }
        self.scaled_dib = None;
        self.scaled_dib = Some(DibBacking::create(width, height)?);
        self.scaled_width = width;
        self.scaled_height = height;
        Ok(true)
    }

    #[inline]
    fn framebuffer_mut(&mut self) -> &mut [u8] {
        #[cfg(windows)]
        {
            self.front_dib_mut().map(|d| d.as_mut_slice()).unwrap_or(&mut [])
        }
        #[cfg(not(windows))]
        {
            &mut self.framebuffer
        }
    }

    fn wait_writer_and_sync_front(&mut self) -> FallbackWriterGuard {
        let (lock, cvar) = &*self.shared_dib;
        if let Ok(mut state) = lock.lock() {
            while state.writer_active {
                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if !state.pending_back_dirty.is_empty() {
                state.front_idx = state.back_idx();
                #[cfg(windows)]
                {
                    self.front_idx = state.front_idx;
                }
                let pending = std::mem::take(&mut state.pending_back_dirty);
                push_and_cap_dirty_rects(&mut state.prev_front_dirty, &pending, 64);
            }
            state.writer_active = true;
        }
        FallbackWriterGuard(Arc::clone(&self.shared_dib))
    }

    fn record_front_fallback_dirty(&self, rects: &[DirtyRect]) {
        if rects.is_empty() {
            return;
        }
        let (lock, _) = &*self.shared_dib;
        if let Ok(mut state) = lock.lock()
            && state.slots[0].is_valid()
            && state.slots[1].is_valid()
        {
            push_and_cap_dirty_rects(&mut state.prev_front_dirty, rects, 64);
        }
    }

    /// Updates the internal CPU BGRA framebuffer from `surface` and returns the number
    /// of dirty regions updated.
    pub fn update_framebuffer(&mut self, surface: &FrameSurface) -> CoreResult<usize> {
        match surface {
            FrameSurface::BgraDirty {
                width,
                height,
                stride,
                data,
                dirty_rects,
            } => {
                if *width == 0 || *height == 0 {
                    return Err(CoreError::InvalidArgument(
                        "BgraDirty frame dimensions must be non-zero".to_string(),
                    ));
                }
                let row_bytes = (*width as usize) * 4;
                let stride_usize = *stride as usize;
                if stride_usize < row_bytes {
                    return Err(CoreError::InvalidArgument(format!(
                        "BgraDirty stride ({stride}) < width * 4 ({row_bytes})"
                    )));
                }

                let resized = self.ensure_framebuffer_size(*width, *height)?;
                let _writer_guard = self.wait_writer_and_sync_front();

                let rects: Vec<DirtyRect> = if dirty_rects.is_empty() || resized {
                    vec![DirtyRect::full(*width, *height)]
                } else {
                    dirty_rects
                        .iter()
                        .map(|r| r.clamp(*width, *height))
                        .filter(|r| !r.is_empty())
                        .collect()
                };

                for r in &rects {
                    let copy_bytes = (r.width as usize) * 4;
                    for row in r.y..(r.y + r.height) {
                        let src_off = (row as usize) * stride_usize + (r.x as usize) * 4;
                        let dst_off = (row as usize) * row_bytes + (r.x as usize) * 4;
                        if src_off + copy_bytes > data.len() {
                            return Err(CoreError::InvalidArgument(format!(
                                "BgraDirty buffer too small at row {row}: need {}, have {}",
                                src_off + copy_bytes,
                                data.len()
                            )));
                        }
                        let fb = self.framebuffer_mut();
                        fb[dst_off..dst_off + copy_bytes]
                            .copy_from_slice(&data[src_off..src_off + copy_bytes]);
                    }
                }

                let count = rects.len();
                self.record_front_fallback_dirty(&rects);
                self.last_dirty_rects = rects;
                Ok(count)
            }

            FrameSurface::BgraPatches {
                width,
                height,
                patches,
            } => {
                if *width == 0 || *height == 0 {
                    return Err(CoreError::InvalidArgument(
                        "BgraPatches frame dimensions must be non-zero".to_string(),
                    ));
                }
                let resized = self.ensure_framebuffer_size(*width, *height)?;
                if patches.is_empty() {
                    self.last_dirty_rects.clear();
                    return Ok(0);
                }
                let _writer_guard = self.wait_writer_and_sync_front();

                let row_bytes = (*width as usize) * 4;
                let mut updated = Vec::with_capacity(patches.len());

                for patch in patches {
                    let r = patch.rect.clamp(*width, *height);
                    if r.is_empty() {
                        continue;
                    }
                    let copy_bytes = (r.width as usize) * 4;
                    let stride_usize = patch.stride as usize;
                    if stride_usize < copy_bytes {
                        return Err(CoreError::InvalidArgument(format!(
                            "BgraPatch stride ({}) < rect width * 4 ({copy_bytes})",
                            patch.stride
                        )));
                    }
                    let dx = r.x.saturating_sub(patch.rect.x) as usize;
                    let dy = r.y.saturating_sub(patch.rect.y) as usize;
                    if r.x == 0
                        && r.width == *width
                        && stride_usize == row_bytes
                        && dx == 0
                        && dy == 0
                    {
                        let total_bytes = (r.height as usize) * row_bytes;
                        let dst_off = (r.y as usize) * row_bytes;
                        if total_bytes > patch.data.len() {
                            return Err(CoreError::InvalidArgument(format!(
                                "BgraPatch buffer too small: need {total_bytes}, have {}",
                                patch.data.len()
                            )));
                        }
                        let fb = self.framebuffer_mut();
                        fb[dst_off..dst_off + total_bytes]
                            .copy_from_slice(&patch.data[..total_bytes]);
                    } else {
                        for row_idx in 0..r.height {
                            let src_off = (dy + row_idx as usize) * stride_usize + dx * 4;
                            let dst_off = ((r.y + row_idx) as usize) * row_bytes + (r.x as usize) * 4;
                            if src_off + copy_bytes > patch.data.len() {
                                return Err(CoreError::InvalidArgument(format!(
                                    "BgraPatch buffer too small at row {}: need {}, have {}",
                                    r.y + row_idx,
                                    src_off + copy_bytes,
                                    patch.data.len()
                                )));
                            }
                            let fb = self.framebuffer_mut();
                            fb[dst_off..dst_off + copy_bytes]
                                .copy_from_slice(&patch.data[src_off..src_off + copy_bytes]);
                        }
                    }
                    updated.push(r);
                }

                let count = updated.len();
                if count == 0 {
                    self.last_dirty_rects.clear();
                } else if resized {
                    let full = vec![DirtyRect::full(*width, *height)];
                    self.record_front_fallback_dirty(&full);
                    self.last_dirty_rects = full;
                } else {
                    self.record_front_fallback_dirty(&updated);
                    self.last_dirty_rects = updated;
                }
                Ok(count)
            }

            FrameSurface::Nv12 {
                width,
                height,
                y_stride,
                uv_stride,
                y_plane,
                uv_plane,
            } => {
                self.ensure_framebuffer_size(*width, *height)?;
                let _writer_guard = self.wait_writer_and_sync_front();
                let fb = self.framebuffer_mut();
                nv12_to_bgra_slice(
                    *width, *height, *y_stride, *uv_stride, y_plane, uv_plane, fb,
                )?;
                let full = vec![DirtyRect::full(*width, *height)];
                self.record_front_fallback_dirty(&full);
                self.last_dirty_rects = full;
                Ok(1)
            }

            FrameSurface::DibDirty {
                width,
                height,
                dirty_rects,
            } => {
                if *width == 0 || *height == 0 {
                    self.last_dirty_rects.clear();
                    return Ok(0);
                }
                if self.fb_width != *width || self.fb_height != *height {
                    self.last_dirty_rects.clear();
                    return Ok(0);
                }
                #[cfg(windows)]
                if self.front_dib().is_none() {
                    self.last_dirty_rects.clear();
                    return Ok(0);
                }
                let (lock, cvar) = &*self.shared_dib;
                let swapped_dirty: Vec<DirtyRect> = if let Ok(mut state) = lock.lock() {
                    while state.writer_active {
                        state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
                    }
                    if !state.pending_back_dirty.is_empty() {
                        state.front_idx = state.back_idx();
                        self.front_idx = state.front_idx;
                        let pending = std::mem::take(&mut state.pending_back_dirty);
                        push_and_cap_dirty_rects(&mut state.prev_front_dirty, &pending, 64);
                        pending
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };

                let source_rects = if !swapped_dirty.is_empty() {
                    swapped_dirty
                } else {
                    dirty_rects.clone()
                };
                let rects: Vec<DirtyRect> = if source_rects.is_empty() {
                    vec![DirtyRect::full(*width, *height)]
                } else {
                    source_rects
                        .into_iter()
                        .map(|r| r.clamp(*width, *height))
                        .filter(|r| !r.is_empty())
                        .collect()
                };
                let count = rects.len();
                self.last_dirty_rects = rects;
                Ok(count)
            }

            FrameSurface::D3d11Texture { .. } | FrameSurface::D3d11Avc444 { .. } => {
                warn!("Received D3D11 GPU surface while CPU presenter is active");
                Err(CoreError::Unsupported(
                    "D3D11 GPU surface cannot be presented on CPU GDI backend".to_string(),
                ))
            }
        }
    }

    /// Updates the internal CPU BGRA framebuffer across a batch of surfaces, accumulating
    /// dirty rectangles for a single `BitBlt` pass.
    pub fn update_framebuffer_batch(&mut self, surfaces: &[FrameSurface]) -> CoreResult<usize> {
        let mut accumulated = Vec::new();
        let mut any_resized = false;
        let mut total_dirty = 0usize;

        for surface in surfaces {
            let prev_w = self.fb_width;
            let prev_h = self.fb_height;
            let count = self.update_framebuffer(surface)?;
            if count > 0 {
                total_dirty += count;
                if self.fb_width != prev_w || self.fb_height != prev_h {
                    any_resized = true;
                    accumulated.clear();
                    accumulated.push(DirtyRect::full(self.fb_width, self.fb_height));
                } else if !any_resized {
                    accumulated.extend_from_slice(&self.last_dirty_rects);
                }
            }
        }

        if total_dirty > 0 {
            coalesce_dirty_rects(&mut accumulated, self.fb_width, self.fb_height);
            self.last_dirty_rects = accumulated;
        } else {
            self.last_dirty_rects.clear();
        }
        Ok(total_dirty)
    }

    #[inline]
    pub fn framebuffer(&self) -> &[u8] {
        #[cfg(windows)]
        {
            self.front_dib().map(|d| d.as_slice()).unwrap_or(&[])
        }
        #[cfg(not(windows))]
        {
            &self.framebuffer
        }
    }

    #[inline]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.fb_width, self.fb_height)
    }

    #[cfg(windows)]
    fn fill_opaque_bgra_rect(
        hdc: windows::Win32::Graphics::Gdi::HDC,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        use std::ffi::c_void;
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, SRCCOPY, StretchDIBits,
        };

        if w <= 0 || h <= 0 {
            return;
        }
        // Solid #0B0F14 in BGRA with alpha = 0xFF so DWM-composed parent windows
        // never treat the letterbox area as transparent.
        const BG_PIXEL: [u8; 4] = [0x14, 0x0F, 0x0B, 0xFF];
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 1,
                biHeight: -1,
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
        unsafe {
            let _ = StretchDIBits(
                hdc,
                x,
                y,
                w,
                h,
                0,
                0,
                1,
                1,
                Some(BG_PIXEL.as_ptr() as *const c_void),
                &bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
    }

    /// Fills the entire child HWND with opaque `#0B0F14` (matching D3D11 clear color).
    #[cfg(windows)]
    pub fn clear_hwnd(
        &self,
        hwnd: windows::Win32::Foundation::HWND,
        vp_w: u32,
        vp_h: u32,
    ) -> CoreResult<()> {
        use windows::Win32::Graphics::Gdi::{GdiFlush, GetDC, ReleaseDC};

        if vp_w == 0 || vp_h == 0 {
            return Ok(());
        }
        let hdc = unsafe { GetDC(Some(hwnd)) };
        if hdc.is_invalid() {
            return Err(CoreError::RenderBackend(
                "GetDC returned null handle for child HWND".to_string(),
            ));
        }
        Self::fill_opaque_bgra_rect(hdc, 0, 0, vp_w as i32, vp_h as i32);
        unsafe {
            let _ = ReleaseDC(Some(hwnd), hdc);
            let _ = GdiFlush();
        }
        Ok(())
    }

    #[cfg(windows)]
    fn paint_letterbox_strips(
        hdc: windows::Win32::Graphics::Gdi::HDC,
        vp_w: u32,
        vp_h: u32,
        dst: crate::coords::DestRect,
    ) {
        // Paint only uncovered letterbox/pillarbox strips with opaque alpha=0xFF BGRA
        // (GDI FillRect leaves alpha=0x00, causing DWM transparency bleed-through).
        let vp_wi = vp_w as i32;
        let vp_hi = vp_h as i32;
        let dst_right = (dst.x + dst.width as i32).min(vp_wi);
        let dst_bottom = (dst.y + dst.height as i32).min(vp_hi);

        if dst.y > 0 {
            Self::fill_opaque_bgra_rect(hdc, 0, 0, vp_wi, dst.y);
        }
        if dst_bottom < vp_hi {
            Self::fill_opaque_bgra_rect(hdc, 0, dst_bottom, vp_wi, vp_hi - dst_bottom);
        }
        if dst.x > 0 {
            let strip_top = dst.y.max(0);
            Self::fill_opaque_bgra_rect(hdc, 0, strip_top, dst.x, dst_bottom - strip_top);
        }
        if dst_right < vp_wi {
            let strip_top = dst.y.max(0);
            Self::fill_opaque_bgra_rect(
                hdc,
                dst_right,
                strip_top,
                vp_wi - dst_right,
                dst_bottom - strip_top,
            );
        }
    }

    #[cfg(windows)]
    fn resize_region_to_scaled_dib(
        &mut self,
        dst_w: u32,
        dst_h: u32,
        sx0: u32,
        sy0: u32,
        sw: u32,
        sh: u32,
        tx0: u32,
        ty0: u32,
        tw: u32,
        th: u32,
    ) -> CoreResult<()> {
        use fast_image_resize::images::{Image, ImageRef};
        use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions};

        let Some(src_dib) = self.dibs[self.front_idx & 1].as_ref() else {
            return Ok(());
        };
        let src_img = ImageRef::new(self.fb_width, self.fb_height, src_dib.as_slice(), PixelType::U8x4)
            .map_err(|e| CoreError::RenderBackend(format!("fast_image_resize src: {e}")))?;

        let opts = ResizeOptions::new()
            .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
            .use_alpha(false)
            .crop(sx0 as f64, sy0 as f64, sw as f64, sh as f64);

        if tw == dst_w && tx0 == 0 {
            let Some(scaled_dib) = &mut self.scaled_dib else {
                return Ok(());
            };
            let dst_stride = (dst_w as usize) * 4;
            let start_off = (ty0 as usize) * dst_stride;
            let end_off = start_off + (th as usize) * dst_stride;
            let dst_slice = &mut scaled_dib.as_mut_slice()[start_off..end_off];
            let mut dst_img = Image::from_slice_u8(tw, th, dst_slice, PixelType::U8x4)
                .map_err(|e| CoreError::RenderBackend(format!("fast_image_resize dst: {e}")))?;
            self.resizer
                .resize(&src_img, &mut dst_img, &opts)
                .map_err(|e| CoreError::RenderBackend(format!("fast_image_resize: {e}")))?;
        } else {
            let scratch_len = (tw as usize) * (th as usize) * 4;
            if self.scale_scratch.len() < scratch_len {
                self.scale_scratch.resize(scratch_len, 0xFF);
            }
            let mut dst_img =
                Image::from_slice_u8(tw, th, &mut self.scale_scratch[..scratch_len], PixelType::U8x4)
                    .map_err(|e| CoreError::RenderBackend(format!("fast_image_resize dst: {e}")))?;

            self.resizer
                .resize(&src_img, &mut dst_img, &opts)
                .map_err(|e| CoreError::RenderBackend(format!("fast_image_resize: {e}")))?;

            let Some(scaled_dib) = &mut self.scaled_dib else {
                return Ok(());
            };
            let dst_slice = scaled_dib.as_mut_slice();
            let dst_stride = (dst_w as usize) * 4;
            let row_bytes = (tw as usize) * 4;
            for row in 0..th as usize {
                let s_off = row * row_bytes;
                let d_off = (ty0 as usize + row) * dst_stride + (tx0 as usize) * 4;
                dst_slice[d_off..d_off + row_bytes]
                    .copy_from_slice(&self.scale_scratch[s_off..s_off + row_bytes]);
            }
        }
        let _ = dst_h;
        Ok(())
    }

    #[cfg(windows)]
    fn blit_rects_to_hdc(
        &mut self,
        hdc: windows::Win32::Graphics::Gdi::HDC,
        vp_w: u32,
        vp_h: u32,
        scale_mode: ScaleMode,
        full_redraw: bool,
    ) -> CoreResult<()> {
        use windows::Win32::Graphics::Gdi::{BitBlt, SRCCOPY};

        if self.fb_width == 0 || self.fb_height == 0 || self.front_dib().is_none() {
            return Ok(());
        }

        let dst = compute_dest_rect(vp_w, vp_h, self.fb_width, self.fb_height, scale_mode);
        if full_redraw || self.last_fb_resized {
            Self::paint_letterbox_strips(hdc, vp_w, vp_h, dst);
        }

        if dst.width == self.fb_width && dst.height == self.fb_height {
            self.scaled_dib = None;
            self.scaled_width = 0;
            self.scaled_height = 0;
            let Some(dib) = self.front_dib() else {
                return Ok(());
            };
            if full_redraw || self.last_fb_resized {
                unsafe {
                    let _ = BitBlt(
                        hdc,
                        dst.x,
                        dst.y,
                        dst.width as i32,
                        dst.height as i32,
                        Some(dib.mem_dc),
                        0,
                        0,
                        SRCCOPY,
                    );
                }
            } else {
                for r in &self.last_dirty_rects {
                    unsafe {
                        let _ = BitBlt(
                            hdc,
                            dst.x + r.x as i32,
                            dst.y + r.y as i32,
                            r.width as i32,
                            r.height as i32,
                            Some(dib.mem_dc),
                            r.x as i32,
                            r.y as i32,
                            SRCCOPY,
                        );
                    }
                }
            }
        } else {
            let dst_w = dst.width.max(1);
            let dst_h = dst.height.max(1);
            let scaled_resized = self.ensure_scaled_dib_size(dst_w, dst_h)?;
            if full_redraw || self.last_fb_resized || scaled_resized {
                self.resize_region_to_scaled_dib(
                    dst_w,
                    dst_h,
                    0,
                    0,
                    self.fb_width,
                    self.fb_height,
                    0,
                    0,
                    dst_w,
                    dst_h,
                )?;
                if let Some(scaled) = &self.scaled_dib {
                    unsafe {
                        let _ = BitBlt(
                            hdc,
                            dst.x,
                            dst.y,
                            dst_w as i32,
                            dst_h as i32,
                            Some(scaled.mem_dc),
                            0,
                            0,
                            SRCCOPY,
                        );
                    }
                }
            } else {
                let dirty = self.last_dirty_rects.clone();
                for r in dirty {
                    let sx0 = r.x.saturating_sub(2);
                    let sy0 = r.y.saturating_sub(2);
                    let sx1 = r.x.saturating_add(r.width).saturating_add(2).min(self.fb_width);
                    let sy1 = r.y.saturating_add(r.height).saturating_add(2).min(self.fb_height);
                    let sw = sx1.saturating_sub(sx0);
                    let sh = sy1.saturating_sub(sy0);
                    if sw == 0 || sh == 0 {
                        continue;
                    }
                    let tx0 = ((sx0 as u64 * dst_w as u64) / self.fb_width as u64) as u32;
                    let ty0 = ((sy0 as u64 * dst_h as u64) / self.fb_height as u64) as u32;
                    let tx1 = ((sx1 as u64 * dst_w as u64).div_ceil(self.fb_width as u64)) as u32;
                    let ty1 = ((sy1 as u64 * dst_h as u64).div_ceil(self.fb_height as u64)) as u32;
                    let tx1 = tx1.min(dst_w);
                    let ty1 = ty1.min(dst_h);
                    if tx0 >= dst_w || ty0 >= dst_h {
                        continue;
                    }
                    let tw = tx1.saturating_sub(tx0).max(1).min(dst_w - tx0);
                    let th = ty1.saturating_sub(ty0).max(1).min(dst_h - ty0);
                    self.resize_region_to_scaled_dib(
                        dst_w, dst_h, sx0, sy0, sw, sh, tx0, ty0, tw, th,
                    )?;
                    if let Some(scaled) = &self.scaled_dib {
                        unsafe {
                            let _ = BitBlt(
                                hdc,
                                dst.x + tx0 as i32,
                                dst.y + ty0 as i32,
                                tw as i32,
                                th as i32,
                                Some(scaled.mem_dc),
                                tx0 as i32,
                                ty0 as i32,
                                SRCCOPY,
                            );
                        }
                    }
                }
            }
        }

        self.last_fb_resized = false;
        Ok(())
    }

    /// Handles `WM_PAINT` using `BeginPaint`'s `ps.hdc` and `ps.rcPaint`, painting opaque
    /// `#0B0F14` letterbox strips and blitting only the intersecting region from the active DIB.
    #[cfg(windows)]
    pub fn paint_hwnd_rect(
        &mut self,
        hdc: windows::Win32::Graphics::Gdi::HDC,
        vp_w: u32,
        vp_h: u32,
        rc_paint: windows::Win32::Foundation::RECT,
        scale_mode: ScaleMode,
    ) {
        use windows::Win32::Graphics::Gdi::{BitBlt, SRCCOPY};

        if vp_w == 0 || vp_h == 0 {
            return;
        }
        if self.fb_width == 0 || self.fb_height == 0 || self.front_dib().is_none() {
            let rw = (rc_paint.right - rc_paint.left).max(0);
            let rh = (rc_paint.bottom - rc_paint.top).max(0);
            if rw > 0 && rh > 0 {
                Self::fill_opaque_bgra_rect(hdc, rc_paint.left, rc_paint.top, rw, rh);
            } else {
                Self::fill_opaque_bgra_rect(hdc, 0, 0, vp_w as i32, vp_h as i32);
            }
            return;
        }

        let dst = compute_dest_rect(vp_w, vp_h, self.fb_width, self.fb_height, scale_mode);
        Self::paint_letterbox_strips(hdc, vp_w, vp_h, dst);

        let ix0 = rc_paint.left.max(dst.x);
        let iy0 = rc_paint.top.max(dst.y);
        let ix1 = rc_paint.right.min(dst.x + dst.width as i32);
        let iy1 = rc_paint.bottom.min(dst.y + dst.height as i32);
        let iw = ix1 - ix0;
        let ih = iy1 - iy0;
        if iw <= 0 || ih <= 0 {
            return;
        }

        let src_x = ix0 - dst.x;
        let src_y = iy0 - dst.y;

        if dst.width == self.fb_width && dst.height == self.fb_height {
            if let Some(dib) = self.front_dib() {
                unsafe {
                    let _ = BitBlt(
                        hdc,
                        ix0,
                        iy0,
                        iw,
                        ih,
                        Some(dib.mem_dc),
                        src_x,
                        src_y,
                        SRCCOPY,
                    );
                }
            }
        } else {
            let dst_w = dst.width.max(1);
            let dst_h = dst.height.max(1);
            if let Ok(scaled_resized) = self.ensure_scaled_dib_size(dst_w, dst_h) {
                if scaled_resized || self.last_fb_resized {
                    let _ = self.resize_region_to_scaled_dib(
                        dst_w,
                        dst_h,
                        0,
                        0,
                        self.fb_width,
                        self.fb_height,
                        0,
                        0,
                        dst_w,
                        dst_h,
                    );
                    self.last_fb_resized = false;
                }
            }
            if let Some(scaled) = &self.scaled_dib {
                unsafe {
                    let _ = BitBlt(
                        hdc,
                        ix0,
                        iy0,
                        iw,
                        ih,
                        Some(scaled.mem_dc),
                        src_x,
                        src_y,
                        SRCCOPY,
                    );
                }
            }
        }
    }

    /// Blits the cached CPU framebuffer (or clears to `#0B0F14` if no frame has arrived yet)
    /// onto `hwnd` with opaque letterbox strips.
    #[cfg(windows)]
    pub fn redraw_to_hwnd(
        &mut self,
        hwnd: windows::Win32::Foundation::HWND,
        vp_w: u32,
        vp_h: u32,
        scale_mode: ScaleMode,
    ) -> CoreResult<()> {
        use windows::Win32::Graphics::Gdi::{GdiFlush, GetDC, ReleaseDC};

        if vp_w == 0 || vp_h == 0 {
            return Ok(());
        }
        if self.fb_width == 0 || self.fb_height == 0 || self.front_dib().is_none() {
            return self.clear_hwnd(hwnd, vp_w, vp_h);
        }

        let hdc = unsafe { GetDC(Some(hwnd)) };
        if hdc.is_invalid() {
            return Err(CoreError::RenderBackend(
                "GetDC returned null handle for child HWND".to_string(),
            ));
        }

        let res = self.blit_rects_to_hdc(hdc, vp_w, vp_h, scale_mode, true);
        unsafe {
            let _ = ReleaseDC(Some(hwnd), hdc);
            let _ = GdiFlush();
        }
        res
    }

    #[cfg(windows)]
    pub fn present_to_hwnd(
        &mut self,
        hwnd: windows::Win32::Foundation::HWND,
        vp_w: u32,
        vp_h: u32,
        surface: &FrameSurface,
        scale_mode: ScaleMode,
    ) -> CoreResult<usize> {
        self.present_batch_to_hwnd(hwnd, vp_w, vp_h, std::slice::from_ref(surface), scale_mode)
    }

    #[cfg(windows)]
    pub fn present_batch_to_hwnd(
        &mut self,
        hwnd: windows::Win32::Foundation::HWND,
        vp_w: u32,
        vp_h: u32,
        surfaces: &[FrameSurface],
        scale_mode: ScaleMode,
    ) -> CoreResult<usize> {
        use windows::Win32::Graphics::Gdi::{GdiFlush, GetDC, ReleaseDC};

        let dirty_count = self.update_framebuffer_batch(surfaces)?;
        if dirty_count == 0 || vp_w == 0 || vp_h == 0 || self.front_dib().is_none() {
            return Ok(dirty_count);
        }

        let hdc = unsafe { GetDC(Some(hwnd)) };
        if hdc.is_invalid() {
            return Err(CoreError::RenderBackend(
                "GetDC returned null handle for child HWND".to_string(),
            ));
        }

        {
            let (lock, _) = &*self.shared_dib;
            if let Ok(mut state) = lock.lock() {
                state.reader_active = true;
            }
        }
        let res = self.blit_rects_to_hdc(hdc, vp_w, vp_h, scale_mode, false);
        unsafe {
            let _ = GdiFlush();
            let _ = ReleaseDC(Some(hwnd), hdc);
        }
        {
            let (lock, cvar) = &*self.shared_dib;
            if let Ok(mut state) = lock.lock() {
                state.reader_active = false;
                cvar.notify_all();
            }
        }
        res.map(|()| dirty_count)
    }
}

struct FallbackWriterGuard(Arc<SharedDibBuffer>);

impl Drop for FallbackWriterGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut state) = lock.lock() {
            state.writer_active = false;
            cvar.notify_all();
        }
    }
}

/// Merges overlapping dirty rectangles and collapses to full-frame when dirty area exceeds 60%
/// or too many disjoint fragments accumulate.
fn coalesce_dirty_rects(rects: &mut Vec<DirtyRect>, fb_width: u32, fb_height: u32) {
    rects.retain(|r| !r.is_empty());
    if rects.is_empty() || fb_width == 0 || fb_height == 0 {
        return;
    }

    if rects.len() <= 32 {
        let mut merged = true;
        while merged && rects.len() > 1 {
            merged = false;
            'outer: for i in 0..rects.len() {
                for j in (i + 1)..rects.len() {
                    if rects_overlap(rects[i], rects[j]) {
                        rects[i] = rects_union(rects[i], rects[j]);
                        rects.swap_remove(j);
                        merged = true;
                        break 'outer;
                    }
                }
            }
        }
    }

    let total_screen = u64::from(fb_width) * u64::from(fb_height);
    let dirty_area: u64 = rects
        .iter()
        .map(|r| u64::from(r.width) * u64::from(r.height))
        .sum();
    if rects.len() > 32 || dirty_area.saturating_mul(100) > total_screen.saturating_mul(60) {
        rects.clear();
        rects.push(DirtyRect::full(fb_width, fb_height));
    }
}

#[inline]
fn rects_overlap(a: DirtyRect, b: DirtyRect) -> bool {
    let a_r = a.x.saturating_add(a.width);
    let a_b = a.y.saturating_add(a.height);
    let b_r = b.x.saturating_add(b.width);
    let b_b = b.y.saturating_add(b.height);
    a.x < b_r && b.x < a_r && a.y < b_b && b.y < a_b
}

#[inline]
fn rects_union(a: DirtyRect, b: DirtyRect) -> DirtyRect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.x.saturating_add(a.width).max(b.x.saturating_add(b.width));
    let bottom = a.y.saturating_add(a.height).max(b.y.saturating_add(b.height));
    DirtyRect::new(x, y, right - x, bottom - y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdp_core::{BgraPatch, FrameBytes};

    #[test]
    fn coalesce_dirty_rects_merges_overlapping_and_collapses_over_60_percent() {
        let mut rects = vec![
            DirtyRect::new(0, 0, 50, 50),
            DirtyRect::new(25, 25, 50, 50),
            DirtyRect::new(150, 150, 20, 20),
        ];
        coalesce_dirty_rects(&mut rects, 200, 200);
        assert_eq!(rects.len(), 2);
        assert!(rects.contains(&DirtyRect::new(0, 0, 75, 75)));
        assert!(rects.contains(&DirtyRect::new(150, 150, 20, 20)));

        // > 60% of 100x100 (= 6000) -> full frame
        let mut large = vec![DirtyRect::new(0, 0, 100, 61)];
        coalesce_dirty_rects(&mut large, 100, 100);
        assert_eq!(large, vec![DirtyRect::full(100, 100)]);
    }

    #[test]
    fn full_width_bgra_patch_uses_bulk_copy_accurately() {
        let mut presenter = CpuPresenter::new();
        let w = 16u32;
        let h = 8u32;
        let band = vec![0xABu8; (w * 4 * 4) as usize];
        let surface = FrameSurface::BgraPatches {
            width: w,
            height: h,
            patches: vec![BgraPatch {
                rect: DirtyRect::new(0, 2, w, 4),
                stride: w * 4,
                data: FrameBytes::from(band.clone()),
            }],
        };
        let updated = presenter.update_framebuffer(&surface).unwrap();
        assert_eq!(updated, 1);
        let fb = presenter.framebuffer();
        let row_bytes = (w * 4) as usize;
        assert_eq!(&fb[2 * row_bytes..6 * row_bytes], &band[..]);
        assert!(fb[0..2 * row_bytes].iter().all(|&b| b == 0));
    }

    #[test]
    fn double_dib_swap_catchup_and_fallback_sync_work() {
        let mut presenter = CpuPresenter::new();
        let shared = presenter.shared_dib();

        // Fallback frame writes to current front (slot 0) and records prev_front_dirty.
        let init = FrameSurface::BgraDirty {
            width: 32,
            height: 16,
            stride: 32 * 4,
            data: FrameBytes::from(vec![0x11u8; 32 * 16 * 4]),
            dirty_rects: vec![DirtyRect::full(32, 16)],
        };
        assert_eq!(presenter.update_framebuffer(&init).unwrap(), 1);
        {
            let (lock, _) = &*shared;
            let state = lock.lock().unwrap();
            assert_eq!(state.front_idx, 0);
            assert_eq!(state.slots[0].dimensions(), (32, 16));
            assert_eq!(state.slots[1].dimensions(), (32, 16));
            assert_eq!(state.prev_front_dirty, vec![DirtyRect::full(32, 16)]);
        }

        // Simulate writer writing directly to back (slot 1) and publishing pending_back_dirty.
        {
            let (lock, _) = &*shared;
            let mut state = lock.lock().unwrap();
            let back_idx = state.back_idx();
            assert_eq!(back_idx, 1);
            let back_slice = unsafe { state.slots[back_idx].as_mut_slice().unwrap() };
            back_slice[0..4].copy_from_slice(&[0x22, 0x33, 0x44, 0xFF]);
            state.pending_back_dirty.push(DirtyRect::new(0, 0, 1, 1));
        }

        let dirty = FrameSurface::DibDirty {
            width: 32,
            height: 16,
            dirty_rects: vec![DirtyRect::new(0, 0, 1, 1)],
        };
        assert_eq!(presenter.update_framebuffer(&dirty).unwrap(), 1);
        // Front swapped to slot 1 and pixel is visible on framebuffer().
        assert_eq!(&presenter.framebuffer()[0..4], &[0x22, 0x33, 0x44, 0xFF]);
        {
            let (lock, _) = &*shared;
            let state = lock.lock().unwrap();
            assert_eq!(state.front_idx, 1);
            assert!(state.pending_back_dirty.is_empty());
            assert!(state.prev_front_dirty.contains(&DirtyRect::new(0, 0, 1, 1)));
        }

        presenter.invalidate_shared_dib();
        let (lock, _) = &*shared;
        assert_eq!(lock.lock().unwrap().slots[0].dimensions(), (0, 0));
    }

    #[test]
    fn fallback_write_syncs_pending_back_before_modifying_front() {
        let mut presenter = CpuPresenter::new();
        let shared = presenter.shared_dib();
        let init = FrameSurface::BgraDirty {
            width: 16,
            height: 8,
            stride: 16 * 4,
            data: FrameBytes::from(vec![0x01u8; 16 * 8 * 4]),
            dirty_rects: vec![DirtyRect::full(16, 8)],
        };
        assert_eq!(presenter.update_framebuffer(&init).unwrap(), 1);

        // Writer writes newer frame to back (slot 1) without DibDirty having been processed yet.
        {
            let (lock, _) = &*shared;
            let mut state = lock.lock().unwrap();
            let back_idx = state.back_idx();
            let back_slice = unsafe { state.slots[back_idx].as_mut_slice().unwrap() };
            back_slice[16..20].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xFF]);
            state.pending_back_dirty.push(DirtyRect::new(4, 0, 1, 1));
        }

        // Now a fallback BgraPatches arrives for (0,0,1,1): wait_writer_and_sync_front must swap
        // slot 1 to front first so (4,0,1,1) from the newer back frame is preserved.
        let patch = FrameSurface::BgraPatches {
            width: 16,
            height: 8,
            patches: vec![BgraPatch {
                rect: DirtyRect::new(0, 0, 1, 1),
                stride: 4,
                data: FrameBytes::from(vec![0x55, 0x66, 0x77, 0xFF]),
            }],
        };
        assert_eq!(presenter.update_framebuffer(&patch).unwrap(), 1);
        assert_eq!(&presenter.framebuffer()[0..4], &[0x55, 0x66, 0x77, 0xFF]);
        assert_eq!(&presenter.framebuffer()[16..20], &[0xAA, 0xBB, 0xCC, 0xFF]);
    }
}
