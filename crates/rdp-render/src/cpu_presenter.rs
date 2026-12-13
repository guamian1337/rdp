use rdp_core::{CoreError, CoreResult, DirtyRect, FrameSurface, ScaleMode};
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

/// Pure-CPU GDI presenter with zero GPU/D3D11 dependencies.
///
/// Maintains a persistent top-down 32-bit BGRA `CreateDIBSection` (on Windows) so dirty-rect
/// updates only copy modified pixels and `ScaleMode::Original` blits only dirty rects via `BitBlt`.
pub struct CpuPresenter {
    fb_width: u32,
    fb_height: u32,
    #[cfg(windows)]
    dib: Option<DibBacking>,
    #[cfg(not(windows))]
    framebuffer: Vec<u8>,
    last_dirty_rects: Vec<DirtyRect>,
    last_fb_resized: bool,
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
            dib: None,
            #[cfg(not(windows))]
            framebuffer: Vec::new(),
            last_dirty_rects: Vec::new(),
            last_fb_resized: false,
        }
    }

    fn ensure_framebuffer_size(&mut self, width: u32, height: u32) -> CoreResult<bool> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| {
                CoreError::InvalidArgument(format!(
                    "Framebuffer dimensions overflow: {width}x{height}"
                ))
            })?;

        #[cfg(windows)]
        let already_sized = self.fb_width == width && self.fb_height == height && self.dib.is_some();
        #[cfg(not(windows))]
        let already_sized =
            self.fb_width == width && self.fb_height == height && self.framebuffer.len() == len;

        if already_sized {
            return Ok(false);
        }

        #[cfg(windows)]
        {
            use std::ffi::c_void;
            use windows::Win32::Graphics::Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
                DIB_RGB_COLORS, DeleteDC, DeleteObject, HGDIOBJ, SelectObject,
            };

            self.dib = None;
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
            self.dib = Some(DibBacking {
                mem_dc,
                hbitmap,
                old_obj,
                bits: bits_ptr as *mut u8,
                len,
            });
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

    #[inline]
    fn framebuffer_mut(&mut self) -> &mut [u8] {
        #[cfg(windows)]
        {
            match &mut self.dib {
                Some(d) if !d.bits.is_null() && d.len > 0 => unsafe {
                    std::slice::from_raw_parts_mut(d.bits, d.len)
                },
                _ => &mut [],
            }
        }
        #[cfg(not(windows))]
        {
            &mut self.framebuffer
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
                    updated.push(r);
                }

                let count = updated.len();
                if count == 0 {
                    self.last_dirty_rects.clear();
                } else if resized {
                    self.last_dirty_rects = vec![DirtyRect::full(*width, *height)];
                } else {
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
                let fb = self.framebuffer_mut();
                nv12_to_bgra_slice(
                    *width, *height, *y_stride, *uv_stride, y_plane, uv_plane, fb,
                )?;
                self.last_dirty_rects = vec![DirtyRect::full(*width, *height)];
                Ok(1)
            }

            FrameSurface::D3d11Texture { .. } => {
                warn!("Received FrameSurface::D3d11Texture while CPU presenter is active");
                Err(CoreError::Unsupported(
                    "D3d11Texture cannot be presented on CPU GDI backend".to_string(),
                ))
            }
        }
    }

    #[inline]
    pub fn framebuffer(&self) -> &[u8] {
        #[cfg(windows)]
        {
            match &self.dib {
                Some(d) if !d.bits.is_null() && d.len > 0 => unsafe {
                    std::slice::from_raw_parts(d.bits, d.len)
                },
                _ => &[],
            }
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

    /// Blits the cached CPU framebuffer (or clears to `#0B0F14` if no frame has arrived yet)
    /// onto `hwnd` with opaque letterbox strips.
    #[cfg(windows)]
    pub fn redraw_to_hwnd(
        &self,
        hwnd: windows::Win32::Foundation::HWND,
        vp_w: u32,
        vp_h: u32,
        scale_mode: ScaleMode,
    ) -> CoreResult<()> {
        use windows::Win32::Graphics::Gdi::{
            BitBlt, COLORONCOLOR, GdiFlush, GetDC, ReleaseDC, SRCCOPY, SetStretchBltMode,
            StretchBlt,
        };

        if vp_w == 0 || vp_h == 0 {
            return Ok(());
        }
        let Some(dib) = &self.dib else {
            return self.clear_hwnd(hwnd, vp_w, vp_h);
        };
        if self.fb_width == 0 || self.fb_height == 0 {
            return self.clear_hwnd(hwnd, vp_w, vp_h);
        }

        let hdc = unsafe { GetDC(Some(hwnd)) };
        if hdc.is_invalid() {
            return Err(CoreError::RenderBackend(
                "GetDC returned null handle for child HWND".to_string(),
            ));
        }

        let dst = compute_dest_rect(vp_w, vp_h, self.fb_width, self.fb_height, scale_mode);
        Self::paint_letterbox_strips(hdc, vp_w, vp_h, dst);

        unsafe {
            if dst.width == self.fb_width && dst.height == self.fb_height {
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
            } else {
                let _ = SetStretchBltMode(hdc, COLORONCOLOR);
                let _ = StretchBlt(
                    hdc,
                    dst.x,
                    dst.y,
                    dst.width as i32,
                    dst.height as i32,
                    Some(dib.mem_dc),
                    0,
                    0,
                    self.fb_width as i32,
                    self.fb_height as i32,
                    SRCCOPY,
                );
            }
            let _ = ReleaseDC(Some(hwnd), hdc);
            let _ = GdiFlush();
        }

        Ok(())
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
        use windows::Win32::Graphics::Gdi::{
            BitBlt, COLORONCOLOR, GdiFlush, GetDC, ReleaseDC, SRCCOPY, SetStretchBltMode,
            StretchBlt,
        };

        let dirty_count = self.update_framebuffer(surface)?;
        if dirty_count == 0 || vp_w == 0 || vp_h == 0 {
            return Ok(dirty_count);
        }
        let Some(dib) = &self.dib else {
            return Ok(dirty_count);
        };

        let hdc = unsafe { GetDC(Some(hwnd)) };
        if hdc.is_invalid() {
            return Err(CoreError::RenderBackend(
                "GetDC returned null handle for child HWND".to_string(),
            ));
        }

        let dst = compute_dest_rect(vp_w, vp_h, self.fb_width, self.fb_height, scale_mode);
        if self.last_fb_resized {
            Self::paint_letterbox_strips(hdc, vp_w, vp_h, dst);
            self.last_fb_resized = false;
        }

        unsafe {
            if scale_mode == ScaleMode::Original
                && dst.width == self.fb_width
                && dst.height == self.fb_height
            {
                for r in &self.last_dirty_rects {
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
            } else {
                let _ = SetStretchBltMode(hdc, COLORONCOLOR);
                let _ = StretchBlt(
                    hdc,
                    dst.x,
                    dst.y,
                    dst.width as i32,
                    dst.height as i32,
                    Some(dib.mem_dc),
                    0,
                    0,
                    self.fb_width as i32,
                    self.fb_height as i32,
                    SRCCOPY,
                );
            }
            let _ = ReleaseDC(Some(hwnd), hdc);
            let _ = GdiFlush();
        }

        Ok(dirty_count)
    }
}
