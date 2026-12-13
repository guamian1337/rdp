use rdp_core::{CoreError, CoreResult, DirtyRect, FrameSurface, ScaleMode};
use tracing::warn;

use crate::coords::compute_dest_rect;
use crate::nv12::nv12_to_bgra;

/// Pure-CPU GDI presenter with zero GPU/D3D11 dependencies.
///
/// Maintains a persistent top-down 32-bit BGRA framebuffer so dirty-rect updates only
/// copy modified pixels before blitting to the child `HWND`.
pub struct CpuPresenter {
    fb_width: u32,
    fb_height: u32,
    framebuffer: Vec<u8>,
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
            framebuffer: Vec::new(),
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

                let resized = self.fb_width != *width || self.fb_height != *height;
                if resized {
                    self.fb_width = *width;
                    self.fb_height = *height;
                    self.framebuffer
                        .resize((*width as usize) * (*height as usize) * 4, 0);
                }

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
                        self.framebuffer[dst_off..dst_off + copy_bytes]
                            .copy_from_slice(&data[src_off..src_off + copy_bytes]);
                    }
                }

                Ok(rects.len())
            }

            FrameSurface::Nv12 {
                width,
                height,
                y_stride,
                uv_stride,
                y_plane,
                uv_plane,
            } => {
                nv12_to_bgra(
                    *width,
                    *height,
                    *y_stride,
                    *uv_stride,
                    y_plane,
                    uv_plane,
                    &mut self.framebuffer,
                )?;
                self.fb_width = *width;
                self.fb_height = *height;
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
        &self.framebuffer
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
        use std::ffi::c_void;
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, COLORONCOLOR, DIB_RGB_COLORS, GdiFlush, GetDC,
            ReleaseDC, SRCCOPY, SetStretchBltMode, StretchDIBits,
        };

        if vp_w == 0 || vp_h == 0 {
            return Ok(());
        }
        if self.fb_width == 0 || self.fb_height == 0 || self.framebuffer.is_empty() {
            return self.clear_hwnd(hwnd, vp_w, vp_h);
        }

        let hdc = unsafe { GetDC(Some(hwnd)) };
        if hdc.is_invalid() {
            return Err(CoreError::RenderBackend(
                "GetDC returned null handle for child HWND".to_string(),
            ));
        }

        let dst = compute_dest_rect(vp_w, vp_h, self.fb_width, self.fb_height, scale_mode);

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

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.fb_width as i32,
                biHeight: -(self.fb_height as i32), // Top-down DIB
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
            let _ = SetStretchBltMode(hdc, COLORONCOLOR);
            let _ = StretchDIBits(
                hdc,
                dst.x,
                dst.y,
                dst.width as i32,
                dst.height as i32,
                0,
                0,
                self.fb_width as i32,
                self.fb_height as i32,
                Some(self.framebuffer.as_ptr() as *const c_void),
                &bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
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
        let dirty_count = self.update_framebuffer(surface)?;
        if dirty_count == 0 {
            return Ok(0);
        }
        self.redraw_to_hwnd(hwnd, vp_w, vp_h, scale_mode)?;
        Ok(dirty_count)
    }
}
