//! AVC444 and AVC444v2 view combination
//!
//! An AVC444 picture travels as two YUV 4:2:0 pictures decoded by one H.264 decoder
//! ([MS-RDPEGFX] 2.2.4.5, "RFX_AVC444_BITMAP_STREAM"): the main view carries luma and
//! subsampled chroma, and the auxiliary view carries the remaining chroma samples.
//! [`Yuv444Frame`] holds the combined picture of one surface. A luma-only or chroma-only
//! update combines with what earlier updates left, as [MS-RDPEGFX] 3.3.8.3.2 ("YUV420p
//! Stream Combination for YUV444 mode") and 3.3.8.3.3 ("YUV420p Stream Combination for
//! YUV444v2 mode") require.
//!
//! The same type splits a picture into the two views on the encoding side.
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0

use ironrdp_pdu::geometry::ExclusiveRectangle;

use crate::decode::{DecoderResult, Yuv420Frame, Yuv420View};

/// Pixel alignment of H.264 macroblocks, to which views are padded.
const MACROBLOCK: usize = 16;

/// Largest change the reverse chroma filter may make before it is applied ([MS-RDPEGFX] 3.3.8.3.2).
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
const REVERSE_FILTER_THRESHOLD: u8 = 30;

/// How the auxiliary view packs the chroma samples the main view leaves out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Avc444Layout {
    /// `RFX_AVC444_BITMAP_STREAM`: odd chroma rows interleaved per macroblock ([MS-RDPEGFX] 3.3.8.3.2).
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    V1,
    /// `RFX_AVC444V2_BITMAP_STREAM`: odd chroma columns side by side ([MS-RDPEGFX] 3.3.8.3.3).
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    V2,
}

/// A YUV 4:4:4 picture in the MS-RDPEGFX color space
///
/// The planes are padded to whole macroblocks.
/// Between the reverse chroma filter's inputs, the even-row, even-column chroma sample holds
/// the main view's subsampled value, and the filter runs when the picture is converted to RGBA.
#[derive(Clone)]
pub struct Yuv444Frame {
    width: u16,
    height: u16,
    /// Bytes per plane row, `width` rounded up to a whole macroblock.
    stride: usize,
    /// INVARIANT: `y`, `u` and `v` are `stride * rows` bytes, and `rows` is `height` rounded up to a whole macroblock.
    rows: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    /// Tracks whether an auxiliary view (or `from_rgba`) populated distinct 2x2 chroma samples.
    /// When `false`, every 2x2 chroma block is uniform so `reverse_filter` is an identity no-op.
    has_auxiliary: bool,
}

impl Yuv444Frame {
    /// Creates a black picture.
    pub fn new(width: u16, height: u16) -> Self {
        let stride = usize::from(width).next_multiple_of(MACROBLOCK);
        let rows = usize::from(height).next_multiple_of(MACROBLOCK);
        let size = stride * rows;
        Self {
            width,
            height,
            stride,
            rows,
            y: vec![0; size],
            u: vec![128; size],
            v: vec![128; size],
            has_auxiliary: false,
        }
    }

    /// Converts tightly packed RGBA pixels with the forward transform of [MS-RDPEGFX] 3.3.8.3.1
    /// ("Color Conversion").
    ///
    /// Like a decoded picture, the even-row, even-column chroma samples hold their 2x2 block's
    /// average, which [`Self::to_rgba`] reverses.
    ///
    /// Returns `None` when `rgba` is shorter than `width * height * 4` bytes.
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    pub fn from_rgba(rgba: &[u8], width: u16, height: u16) -> Option<Self> {
        let row_bytes = usize::from(width) * 4;
        if rgba.len() < row_bytes * usize::from(height) {
            return None;
        }
        let mut frame = Self::new(width, height);
        if row_bytes == 0 {
            return Some(frame);
        }
        for (row, pixels) in rgba.chunks_exact(row_bytes).take(usize::from(height)).enumerate() {
            let line = row * frame.stride;
            for (col, pixel) in pixels.chunks_exact(4).enumerate() {
                let (y, u, v) = rgb_to_yuv(pixel[0], pixel[1], pixel[2]);
                frame.y[line + col] = y;
                frame.u[line + col] = u;
                frame.v[line + col] = v;
            }
        }
        for row in (0..frame.rows).step_by(2) {
            for col in (0..frame.stride).step_by(2) {
                let at = row * frame.stride + col;
                let below = at + frame.stride;
                frame.u[at] = average(frame.u[at], frame.u[at + 1], frame.u[below], frame.u[below + 1]);
                frame.v[at] = average(frame.v[at], frame.v[at + 1], frame.v[below], frame.v[below + 1]);
            }
        }
        frame.has_auxiliary = true;
        Some(frame)
    }

    /// Bytes [`Self::new`] allocates for a `width` by `height` picture.
    pub fn allocation_size(width: u16, height: u16) -> usize {
        let plane = usize::from(width).next_multiple_of(MACROBLOCK) * usize::from(height).next_multiple_of(MACROBLOCK);
        plane // Y
            + plane // U
            + plane // V
    }

    /// Bytes this picture holds.
    pub fn allocated_bytes(&self) -> usize {
        self.y.len() + self.u.len() + self.v.len()
    }

    /// Picture width in pixels.
    pub fn width(&self) -> u16 {
        self.width
    }

    /// Picture height in pixels.
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Takes luma and subsampled chroma from a main view, within `rects`.
    ///
    /// Inside the rectangles the picture becomes the 4:2:0 picture of the view until an
    /// auxiliary view covers them, as for macroblocks in a received luma subframe. Luma is
    /// taken within the rectangles only; chroma for every 2x2 block they touch, since a
    /// block shares its subsampled value.
    pub fn apply_main_view<'a>(
        &mut self,
        view: impl Into<Yuv420View<'a>>,
        rects: &[ExclusiveRectangle],
    ) {
        let view = view.into();
        for rect in rects {
            let Some(area) = self.chroma_block_area(rect) else {
                continue;
            };
            let luma_rows = usize::from(rect.top)..usize::from(rect.bottom.min(self.height));
            let luma_left = usize::from(rect.left);
            for row in area.top..area.bottom {
                let (Some(luma), Some(u), Some(v)) = (view.luma_row(row), view.u_row(row / 2), view.v_row(row / 2))
                else {
                    break;
                };
                let line = row * self.stride;
                let right = area.right.min(luma.len());
                if right <= area.left {
                    break;
                }
                let luma_right = right.min(usize::from(rect.right));
                if luma_rows.contains(&row) && luma_left < luma_right {
                    self.y[line + luma_left..line + luma_right].copy_from_slice(&luma[luma_left..luma_right]);
                }
                if row > area.top && row % 2 == 1 {
                    let prev_line = (row - 1) * self.stride;
                    self.u
                        .copy_within(prev_line + area.left..prev_line + right, line + area.left);
                    self.v
                        .copy_within(prev_line + area.left..prev_line + right, line + area.left);
                } else {
                    let u_dst = &mut self.u[line + area.left..line + right];
                    let u_src = &u[area.left / 2..];
                    upsample_2x_row(u_src, u_dst);

                    let v_dst = &mut self.v[line + area.left..line + right];
                    let v_src = &v[area.left / 2..];
                    upsample_2x_row(v_src, v_dst);
                }
            }
        }
    }

    /// Takes the chroma samples the main view leaves out from an auxiliary view, within `rects`.
    ///
    /// The luma and subsampled chroma are the ones the main views left there.
    pub fn apply_auxiliary_view<'a>(
        &mut self,
        layout: Avc444Layout,
        view: impl Into<Yuv420View<'a>>,
        rects: &[ExclusiveRectangle],
    ) {
        let view = view.into();
        self.has_auxiliary = true;
        for rect in rects {
            let Some(area) = self.chroma_block_area(rect) else {
                continue;
            };
            match layout {
                Avc444Layout::V1 => self.apply_auxiliary_v1(&view, &area),
                Avc444Layout::V2 => self.apply_auxiliary_v2(&view, &area),
            }
        }
    }

    /// Converts `rect` to tightly packed RGBA with the reverse transform of [MS-RDPEGFX]
    /// 3.3.8.3.1 ("Color Conversion"), after the reverse chroma filter of 3.3.8.3.2.
    ///
    /// `rect` is clipped to the picture.
    ///
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
    pub fn to_rgba(&self, rect: &ExclusiveRectangle) -> Vec<u8> {
        let mut out = Vec::new();
        self.convert_to_4ch_into(rect, false, &mut out);
        out
    }

    /// Converts `rect` to tightly packed BGRA (for direct Win32/D3D11 presentation)
    /// after the reverse chroma filter of [MS-RDPEGFX] 3.3.8.3.2.
    pub fn to_bgra(&self, rect: &ExclusiveRectangle) -> Vec<u8> {
        let mut out = Vec::new();
        self.convert_to_4ch_into(rect, true, &mut out);
        out
    }

    /// Converts `rect` to tightly packed BGRA directly into `out_buf` (reusing its capacity
    /// without zero-initializing it first).
    pub fn to_bgra_into(&self, rect: &ExclusiveRectangle, out_buf: &mut Vec<u8>) {
        self.convert_to_4ch_into(rect, true, out_buf);
    }

    /// Converts `rect` directly into a caller-provided strided BGRA buffer `dst` (starting at
    /// `rect`'s top-left pixel, with `dst_stride` bytes per row). Returns `false` if `rect` is
    /// empty or `dst` / `dst_stride` is too small.
    pub fn to_bgra_into_strided(
        &self,
        rect: &ExclusiveRectangle,
        dst: &mut [u8],
        dst_stride: usize,
    ) -> bool {
        self.convert_to_4ch_strided(rect, true, dst, dst_stride)
    }

    fn convert_to_4ch_into(&self, rect: &ExclusiveRectangle, bgra: bool, out_buf: &mut Vec<u8>) {
        let right = usize::from(rect.right.min(self.width));
        let bottom = usize::from(rect.bottom.min(self.height));
        let (left, top) = (usize::from(rect.left), usize::from(rect.top));
        if !(left < right && top < bottom) {
            out_buf.clear();
            return;
        }
        let width = right - left;
        let height = bottom - top;
        let needed = width * height * 4;
        out_buf.clear();
        out_buf.reserve(needed);

        // SAFETY: `spare_capacity_mut()[..needed]` is valid for writes of `needed` bytes and
        // `MaybeUninit<u8>` has identical layout to `u8`. Every stripe/row is fully written by
        // `convert_to_4ch_strided` before `set_len(needed)`.
        let out_slice = unsafe {
            let spare = out_buf.spare_capacity_mut();
            core::slice::from_raw_parts_mut(spare.as_mut_ptr().cast::<u8>(), needed)
        };
        if self.convert_to_4ch_strided(rect, bgra, out_slice, width * 4) {
            // SAFETY: All `needed` bytes of `out_slice` were initialized above.
            unsafe {
                out_buf.set_len(needed);
            }
        }
    }

    fn convert_to_4ch_strided(
        &self,
        rect: &ExclusiveRectangle,
        bgra: bool,
        out_slice: &mut [u8],
        out_stride: usize,
    ) -> bool {
        let right = usize::from(rect.right.min(self.width));
        let bottom = usize::from(rect.bottom.min(self.height));
        let (left, top) = (usize::from(rect.left), usize::from(rect.top));
        if !(left < right && top < bottom) {
            return false;
        }
        let width = right - left;
        let height = bottom - top;
        let row_bytes = width * 4;
        let min_len = (height - 1) * out_stride + row_bytes;
        if out_stride < row_bytes || out_slice.len() < min_len {
            return false;
        }

        let row_width_u32 = u32::try_from(width).unwrap_or(u32::MAX);
        let Ok(out_stride_u32) = u32::try_from(out_stride) else {
            return false;
        };
        let plane_stride_u32 = u32::try_from(self.stride).unwrap_or(u32::MAX);

        if !self.has_auxiliary {
            let full_rows = if out_slice.len() >= height * out_stride {
                height
            } else {
                height - 1
            };
            if full_rows > 0 {
                let start_off = top * self.stride + left;
                let planar = yuvutils_rs::YuvPlanarImage {
                    y_plane: &self.y[start_off..],
                    y_stride: plane_stride_u32,
                    u_plane: &self.u[start_off..],
                    u_stride: plane_stride_u32,
                    v_plane: &self.v[start_off..],
                    v_stride: plane_stride_u32,
                    width: row_width_u32,
                    height: u32::try_from(full_rows).unwrap_or(u32::MAX),
                };
                let out_chunk = &mut out_slice[..full_rows * out_stride];
                let res = if bgra {
                    yuvutils_rs::yuv444_to_bgra(
                        &planar,
                        out_chunk,
                        out_stride_u32,
                        yuvutils_rs::YuvRange::Full,
                        yuvutils_rs::YuvStandardMatrix::Bt709,
                    )
                } else {
                    yuvutils_rs::yuv444_to_rgba(
                        &planar,
                        out_chunk,
                        out_stride_u32,
                        yuvutils_rs::YuvRange::Full,
                        yuvutils_rs::YuvStandardMatrix::Bt709,
                    )
                };
                if res.is_err() {
                    for r in 0..full_rows {
                        let off = r * out_stride;
                        out_chunk[off..off + row_bytes].fill(0);
                    }
                }
            }
            if full_rows < height {
                let last_row = top + full_rows;
                let start_off = last_row * self.stride + left;
                let planar = yuvutils_rs::YuvPlanarImage {
                    y_plane: &self.y[start_off..],
                    y_stride: plane_stride_u32,
                    u_plane: &self.u[start_off..],
                    u_stride: plane_stride_u32,
                    v_plane: &self.v[start_off..],
                    v_stride: plane_stride_u32,
                    width: row_width_u32,
                    height: 1,
                };
                let last_off = full_rows * out_stride;
                let out_last = &mut out_slice[last_off..last_off + row_bytes];
                let res = if bgra {
                    yuvutils_rs::yuv444_to_bgra(
                        &planar,
                        out_last,
                        row_width_u32.saturating_mul(4),
                        yuvutils_rs::YuvRange::Full,
                        yuvutils_rs::YuvStandardMatrix::Bt709,
                    )
                } else {
                    yuvutils_rs::yuv444_to_rgba(
                        &planar,
                        out_last,
                        row_width_u32.saturating_mul(4),
                        yuvutils_rs::YuvRange::Full,
                        yuvutils_rs::YuvStandardMatrix::Bt709,
                    )
                };
                if res.is_err() {
                    out_last.fill(0);
                }
            }
            return true;
        }

        const STACK_STRIPE_BYTES: usize = 16 * 1024;
        let stripe_rows = (STACK_STRIPE_BYTES / width).clamp(1, 16).min(height);
        let stripe_plane_bytes = width * stripe_rows;

        let mut u_stack = [0u8; STACK_STRIPE_BYTES];
        let mut v_stack = [0u8; STACK_STRIPE_BYTES];
        let mut u_heap = Vec::new();
        let mut v_heap = Vec::new();
        let (u_stripe_buf, v_stripe_buf): (&mut [u8], &mut [u8]) =
            if stripe_plane_bytes <= STACK_STRIPE_BYTES {
                (
                    &mut u_stack[..stripe_plane_bytes],
                    &mut v_stack[..stripe_plane_bytes],
                )
            } else {
                u_heap.resize(stripe_plane_bytes, 0);
                v_heap.resize(stripe_plane_bytes, 0);
                (&mut u_heap[..], &mut v_heap[..])
            };

        let mut row_start = top;
        let mut out_offset = 0;
        while row_start < bottom {
            let chunk_rows = (bottom - row_start).min(stripe_rows);
            let chunk_plane_bytes = chunk_rows * width;

            for r in 0..chunk_rows {
                let row = row_start + r;
                let line = row * self.stride;
                let dst_off = r * width;
                let u_dst = &mut u_stripe_buf[dst_off..dst_off + width];
                let v_dst = &mut v_stripe_buf[dst_off..dst_off + width];
                let (u, v) = (&self.u[line..line + self.stride], &self.v[line..line + self.stride]);
                if row % 2 == 0 {
                    // INVARIANT: the row below is inside the padded planes, because `rows` is even, and so is `row`.
                    let below = line + self.stride;
                    let (u_below, v_below) = (&self.u[below..below + self.stride], &self.v[below..below + self.stride]);
                    let mut col = left;
                    let mut dst_idx = 0;
                    if col % 2 == 1 {
                        u_dst[0] = u[col];
                        v_dst[0] = v[col];
                        col += 1;
                        dst_idx = 1;
                    }
                    let rem_w = width - dst_idx;
                    if rem_w > 0 {
                        reverse_filter_row(&u[col..], &u_below[col..], &mut u_dst[dst_idx..]);
                        reverse_filter_row(&v[col..], &v_below[col..], &mut v_dst[dst_idx..]);
                    }
                } else {
                    u_dst.copy_from_slice(&u[left..right]);
                    v_dst.copy_from_slice(&v[left..right]);
                }
            }

            let full_rows = if out_slice.len() >= out_offset + chunk_rows * out_stride {
                chunk_rows
            } else {
                chunk_rows - 1
            };
            if full_rows > 0 {
                let y_start_off = row_start * self.stride + left;
                let planar = yuvutils_rs::YuvPlanarImage {
                    y_plane: &self.y[y_start_off..],
                    y_stride: plane_stride_u32,
                    u_plane: &u_stripe_buf[..full_rows * width],
                    u_stride: row_width_u32,
                    v_plane: &v_stripe_buf[..full_rows * width],
                    v_stride: row_width_u32,
                    width: row_width_u32,
                    height: u32::try_from(full_rows).unwrap_or(u32::MAX),
                };
                let out_chunk = &mut out_slice[out_offset..out_offset + full_rows * out_stride];
                let res = if bgra {
                    yuvutils_rs::yuv444_to_bgra(
                        &planar,
                        out_chunk,
                        out_stride_u32,
                        yuvutils_rs::YuvRange::Full,
                        yuvutils_rs::YuvStandardMatrix::Bt709,
                    )
                } else {
                    yuvutils_rs::yuv444_to_rgba(
                        &planar,
                        out_chunk,
                        out_stride_u32,
                        yuvutils_rs::YuvRange::Full,
                        yuvutils_rs::YuvStandardMatrix::Bt709,
                    )
                };
                if res.is_err() {
                    for r in 0..full_rows {
                        let off = r * out_stride;
                        out_chunk[off..off + row_bytes].fill(0);
                    }
                }
            }
            if full_rows < chunk_rows {
                let y_start_off = (row_start + full_rows) * self.stride + left;
                let uv_off = full_rows * width;
                let planar = yuvutils_rs::YuvPlanarImage {
                    y_plane: &self.y[y_start_off..],
                    y_stride: plane_stride_u32,
                    u_plane: &u_stripe_buf[uv_off..uv_off + width],
                    u_stride: row_width_u32,
                    v_plane: &v_stripe_buf[uv_off..uv_off + width],
                    v_stride: row_width_u32,
                    width: row_width_u32,
                    height: 1,
                };
                let last_off = out_offset + full_rows * out_stride;
                let out_last = &mut out_slice[last_off..last_off + row_bytes];
                let res = if bgra {
                    yuvutils_rs::yuv444_to_bgra(
                        &planar,
                        out_last,
                        row_width_u32.saturating_mul(4),
                        yuvutils_rs::YuvRange::Full,
                        yuvutils_rs::YuvStandardMatrix::Bt709,
                    )
                } else {
                    yuvutils_rs::yuv444_to_rgba(
                        &planar,
                        out_last,
                        row_width_u32.saturating_mul(4),
                        yuvutils_rs::YuvRange::Full,
                        yuvutils_rs::YuvStandardMatrix::Bt709,
                    )
                };
                if res.is_err() {
                    out_last.fill(0);
                }
            }
            let _ = chunk_plane_bytes;

            row_start += chunk_rows;
            out_offset += chunk_rows * out_stride;
        }
        true
    }

    /// Splits the picture into its main and auxiliary views.
    ///
    /// Both views cover the padded picture. The main view carries the average of each 2x2
    /// chroma block, held in its even-row, even-column sample, which the reverse chroma filter
    /// undoes.
    pub fn split(&self, layout: Avc444Layout) -> DecoderResult<(Yuv420Frame, Yuv420Frame)> {
        let (half_stride, half_rows) = (self.stride / 2, self.rows / 2);
        let mut main_u = vec![0; half_stride * half_rows];
        let mut main_v = vec![0; half_stride * half_rows];
        for row in 0..half_rows {
            for col in 0..half_stride {
                let at = 2 * row * self.stride + 2 * col;
                main_u[row * half_stride + col] = self.u[at];
                main_v[row * half_stride + col] = self.v[at];
            }
        }

        let mut aux_y = vec![0; self.stride * self.rows];
        let mut aux_u = vec![0; half_stride * half_rows];
        let mut aux_v = vec![0; half_stride * half_rows];
        match layout {
            Avc444Layout::V1 => {
                // B4 and B5: in each macroblock row, auxiliary luma rows 0 to 7 carry the odd U
                // rows and rows 8 to 15 the odd V rows.
                for aux_row in 0..self.rows {
                    let macroblock = aux_row - aux_row % MACROBLOCK;
                    let within = aux_row % MACROBLOCK;
                    let (plane, row) = if within < MACROBLOCK / 2 {
                        (&self.u, macroblock + 2 * within + 1)
                    } else {
                        (&self.v, macroblock + 2 * (within - MACROBLOCK / 2) + 1)
                    };
                    aux_y[aux_row * self.stride..][..self.stride]
                        .copy_from_slice(&plane[row * self.stride..][..self.stride]);
                }
                // B6 and B7: odd columns of even rows.
                for row in 0..half_rows {
                    for col in 0..half_stride {
                        let at = 2 * row * self.stride + 2 * col + 1;
                        aux_u[row * half_stride + col] = self.u[at];
                        aux_v[row * half_stride + col] = self.v[at];
                    }
                }
            }
            Avc444Layout::V2 => {
                // B4 and B5: odd U columns, then odd V columns.
                for row in 0..self.rows {
                    for col in 0..half_stride {
                        let at = row * self.stride + 2 * col + 1;
                        aux_y[row * self.stride + col] = self.u[at];
                        aux_y[row * self.stride + half_stride + col] = self.v[at];
                    }
                }
                // B6 to B9: every other even column of odd rows.
                let quarter_stride = self.stride / 4;
                for row in 0..half_rows {
                    for col in 0..quarter_stride {
                        let at = (2 * row + 1) * self.stride + 4 * col;
                        let out = row * half_stride + col;
                        aux_u[out] = self.u[at];
                        aux_u[out + quarter_stride] = self.v[at];
                        aux_v[out] = self.u[at + 2];
                        aux_v[out + quarter_stride] = self.v[at + 2];
                    }
                }
            }
        }

        let (width, height) = self.padded_size()?;
        let main = Yuv420Frame::new(width, height, self.y.clone(), self.stride, main_u, main_v, half_stride)?;
        let aux = Yuv420Frame::new(width, height, aux_y, self.stride, aux_u, aux_v, half_stride)?;
        Ok((main, aux))
    }

    fn apply_auxiliary_v1(&mut self, view: &Yuv420View<'_>, area: &Area) {
        for row in area.top..area.bottom {
            let line = row * self.stride;
            if row % 2 == 1 {
                // B4 and B5: the whole odd row comes from one auxiliary luma row, U from the first
                // half of its macroblock row and V from the second.
                let u_row = row - row % MACROBLOCK + (row % MACROBLOCK) / 2;
                let (Some(u), Some(v)) = (view.luma_row(u_row), view.luma_row(u_row + MACROBLOCK / 2)) else {
                    continue;
                };
                let right = area.right.min(u.len());
                if right <= area.left {
                    continue;
                }
                self.u[line + area.left..line + right].copy_from_slice(&u[area.left..right]);
                self.v[line + area.left..line + right].copy_from_slice(&v[area.left..right]);
            } else {
                // B6 and B7: odd columns of even rows.
                let (Some(u), Some(v)) = (view.u_row(row / 2), view.v_row(row / 2)) else {
                    continue;
                };
                for col in (area.left + 1..area.right).step_by(2) {
                    let (Some(&u), Some(&v)) = (u.get(col / 2), v.get(col / 2)) else {
                        break;
                    };
                    self.u[line + col] = u;
                    self.v[line + col] = v;
                }
            }
        }
    }

    fn apply_auxiliary_v2(&mut self, view: &Yuv420View<'_>, area: &Area) {
        let half_width = v2_view_width(view) / 2;
        let quarter_width = half_width / 2;
        for row in area.top..area.bottom {
            let line = row * self.stride;
            // B4 and B5: odd columns, U on the left half of the auxiliary luma row and V on the right.
            if let Some(luma) = view.luma_row(row) {
                for col in (area.left + 1..area.right).step_by(2) {
                    let (Some(&u), Some(&v)) = (luma.get(col / 2), luma.get(half_width + col / 2)) else {
                        break;
                    };
                    self.u[line + col] = u;
                    self.v[line + col] = v;
                }
            }
            if row % 2 == 0 {
                continue;
            }
            // B6 to B9: even columns of odd rows, multiples of four from the auxiliary U plane and
            // the others from the auxiliary V plane, each with U on the left and V on the right.
            let (Some(first), Some(second)) = (view.u_row(row / 2), view.v_row(row / 2)) else {
                continue;
            };
            for col in (area.left..area.right).step_by(2) {
                let source = if col % 4 == 0 { first } else { second };
                let (Some(&u), Some(&v)) = (source.get(col / 4), source.get(quarter_width + col / 4)) else {
                    break;
                };
                self.u[line + col] = u;
                self.v[line + col] = v;
            }
        }
    }

    /// The part of `rect` inside the picture, widened to whole 2x2 chroma blocks.
    ///
    /// INVARIANT: the returned area is within `stride` columns and `rows` rows.
    fn chroma_block_area(&self, rect: &ExclusiveRectangle) -> Option<Area> {
        let left = usize::from(rect.left) & !1;
        let top = usize::from(rect.top) & !1;
        let right = usize::from(rect.right.min(self.width)).next_multiple_of(2);
        let bottom = usize::from(rect.bottom.min(self.height)).next_multiple_of(2);
        (left < right && top < bottom).then_some(Area {
            left,
            top,
            right,
            bottom,
        })
    }

    fn padded_size(&self) -> DecoderResult<(u16, u16)> {
        let (Ok(width), Ok(height)) = (u16::try_from(self.stride), u16::try_from(self.rows)) else {
            return Err(crate::decode::DecoderError::msg(
                "padded AVC444 picture exceeds 65535 pixels",
            ));
        };
        Ok((width, height))
    }
}

impl core::fmt::Debug for Yuv444Frame {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Yuv444Frame")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// A pixel rectangle with exclusive `right` and `bottom`.
struct Area {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

/// The view width W of [MS-RDPEGFX] 3.3.8.3.3, which places V after U in AVC444v2 auxiliary rows.
///
/// Coded H.264 pictures are whole macroblocks wide, and some decoders report the width after
/// cropping, so the decoded width is rounded up to a whole macroblock.
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
// UNTESTED: that Windows servers place V at the coded picture width over two. The tests split
// views with this same width, so they cannot catch a server using another one (FreeRDP rounds the
// surface width to 32 instead). A wrong width shows as wrong colors on surfaces whose width is an
// odd number of macroblocks; check such a surface against a Windows server when changing this.
fn v2_view_width(view: &Yuv420View<'_>) -> usize {
    usize::from(view.width()).next_multiple_of(MACROBLOCK)
}

/// Recovers an even-row, even-column chroma sample from the main view's 2x2 average and the
/// block's other three samples ([MS-RDPEGFX] 3.3.8.3.2).
///
/// A change below the threshold is quantization noise, so the average is kept.
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
fn upsample_2x_row(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    {
        if dst.len() >= 32 && src.len() >= 16 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: Runtime CPUID check confirmed AVX2 support.
            unsafe { upsample_2x_row_avx2(src, dst) };
            return;
        }
    }
    upsample_2x_row_scalar(src, dst);
}

fn upsample_2x_row_scalar(src: &[u8], dst: &mut [u8]) {
    let pairs = dst.len() / 2;
    for i in 0..pairs.min(src.len()) {
        let val = src[i];
        dst[2 * i] = val;
        dst[2 * i + 1] = val;
    }
    if dst.len() % 2 == 1 && pairs < src.len() {
        dst[dst.len() - 1] = src[pairs];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn upsample_2x_row_avx2(src: &[u8], dst: &mut [u8]) {
    use core::arch::x86_64::*;

    let pairs = dst.len() / 2;
    let count = pairs.min(src.len());
    let mut i = 0;
    while i + 16 <= count {
        // SAFETY: `i + 16 <= src.len()` and `2 * i + 32 <= dst.len()`.
        unsafe {
            let v = _mm_loadu_si128(src.as_ptr().add(i).cast::<__m128i>());
            let lo = _mm_unpacklo_epi8(v, v);
            let hi = _mm_unpackhi_epi8(v, v);
            let combined = _mm256_set_m128i(hi, lo);
            _mm256_storeu_si256(dst.as_mut_ptr().add(2 * i).cast::<__m256i>(), combined);
        }
        i += 16;
    }
    for j in i..count {
        let val = src[j];
        dst[2 * j] = val;
        dst[2 * j + 1] = val;
    }
    if dst.len() % 2 == 1 && count < src.len() && dst.len() == 2 * count + 1 {
        dst[dst.len() - 1] = src[count];
    }
}

fn reverse_filter_row(top: &[u8], below: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    {
        if dst.len() >= 32
            && top.len() >= 32
            && below.len() >= 32
            && std::is_x86_feature_detected!("avx2")
        {
            // SAFETY: Runtime CPUID check confirmed AVX2 support.
            unsafe { reverse_filter_row_avx2(top, below, dst) };
            return;
        }
    }
    reverse_filter_row_scalar(top, below, dst, 0);
}

fn reverse_filter_row_scalar(top: &[u8], below: &[u8], dst: &mut [u8], start: usize) {
    let max_len = dst.len().min(top.len()).min(below.len());
    let mut i = start;
    while i + 1 < max_len {
        dst[i] = reverse_filter(top[i], top[i + 1], below[i], below[i + 1]);
        dst[i + 1] = top[i + 1];
        i += 2;
    }
    if i < max_len && i + 1 < top.len() && i + 1 < below.len() {
        dst[i] = reverse_filter(top[i], top[i + 1], below[i], below[i + 1]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn reverse_filter_row_avx2(top: &[u8], below: &[u8], dst: &mut [u8]) {
    use core::arch::x86_64::*;

    let max_len = dst.len().min(top.len()).min(below.len());
    let mask_lo = _mm256_set1_epi16(0x00FF);
    let zero = _mm256_setzero_si256();
    let max_u8 = _mm256_set1_epi16(255);
    let thresh = _mm256_set1_epi16(i16::from(REVERSE_FILTER_THRESHOLD));

    let mut i = 0;
    while i + 32 <= max_len {
        // SAFETY: `i + 32 <= max_len <= top.len(), below.len(), dst.len()`.
        unsafe {
            let t = _mm256_loadu_si256(top.as_ptr().add(i).cast::<__m256i>());
            let b_vec = _mm256_loadu_si256(below.as_ptr().add(i).cast::<__m256i>());

            let a = _mm256_and_si256(t, mask_lo);
            let r = _mm256_srli_epi16(t, 8);
            let b = _mm256_and_si256(b_vec, mask_lo);
            let d = _mm256_srli_epi16(b_vec, 8);

            let four_a = _mm256_slli_epi16(a, 2);
            let sum_rbd = _mm256_add_epi16(_mm256_add_epi16(r, b), d);
            let rev = _mm256_sub_epi16(four_a, sum_rbd);
            let rev_clamped = _mm256_min_epi16(_mm256_max_epi16(rev, zero), max_u8);

            let diff = _mm256_abs_epi16(_mm256_sub_epi16(rev_clamped, a));
            let keep_avg = _mm256_cmpgt_epi16(thresh, diff);
            let even_res = _mm256_blendv_epi8(rev_clamped, a, keep_avg);

            let out = _mm256_or_si256(even_res, _mm256_slli_epi16(r, 8));
            _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast::<__m256i>(), out);
        }
        i += 32;
    }
    reverse_filter_row_scalar(top, below, dst, i);
}

fn reverse_filter(average: u8, right: u8, below: u8, diagonal: u8) -> u8 {
    let reversed = clamp_channel(4 * i32::from(average) - i32::from(right) - i32::from(below) - i32::from(diagonal));
    if reversed.abs_diff(average) < REVERSE_FILTER_THRESHOLD {
        average
    } else {
        reversed
    }
}

fn average(a: u8, b: u8, c: u8, d: u8) -> u8 {
    clamp_channel((i32::from(a) + i32::from(b) + i32::from(c) + i32::from(d) + 2) >> 2)
}

/// Converts a pixel with the reverse transform of [MS-RDPEGFX] 3.3.8.3.1 ("Color Conversion").
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
pub(crate) fn yuv_to_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    let luma = 256 * i32::from(y);
    let u = i32::from(u) - 128;
    let v = i32::from(v) - 128;
    [
        clamp_channel((luma + 403 * v) >> 8),
        clamp_channel((luma - 48 * u - 120 * v) >> 8),
        clamp_channel((luma + 475 * u) >> 8),
        0xFF,
    ]
}

/// Converts a pixel with the forward transform of [MS-RDPEGFX] 3.3.8.3.1 ("Color Conversion").
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
fn rgb_to_yuv(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    (
        clamp_channel((54 * r + 183 * g + 18 * b) >> 8),
        clamp_channel(((-29 * r - 99 * g + 128 * b) >> 8) + 128),
        clamp_channel(((128 * r - 116 * g - 12 * b) >> 8) + 128),
    )
}

fn clamp_channel(value: i32) -> u8 {
    // The clamped value is its own low byte.
    let [low, ..] = value.clamp(0, 255).to_le_bytes();
    low
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsample_2x_row_matches_scalar_all_lengths() {
        for dst_len in 0usize..=96 {
            let src_len = dst_len.div_ceil(2) + 4;
            let src: Vec<u8> = (0..src_len).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
            let mut dst_simd = vec![0xAAu8; dst_len];
            let mut dst_scalar = vec![0xAAu8; dst_len];
            upsample_2x_row(&src, &mut dst_simd);
            upsample_2x_row_scalar(&src, &mut dst_scalar);
            assert_eq!(dst_simd, dst_scalar, "mismatch at dst_len={dst_len}");
        }
    }

    #[test]
    fn reverse_filter_row_matches_scalar_all_lengths() {
        for len in 0..=96 {
            let plane_len = len + 4;
            let top: Vec<u8> = (0..plane_len).map(|i| ((i * 73 + 5) & 0xFF) as u8).collect();
            let below: Vec<u8> = (0..plane_len).map(|i| ((i * 41 + 199) & 0xFF) as u8).collect();
            let mut dst_simd = vec![0x55u8; len];
            let mut dst_scalar = vec![0x55u8; len];
            reverse_filter_row(&top, &below, &mut dst_simd);
            reverse_filter_row_scalar(&top, &below, &mut dst_scalar, 0);
            assert_eq!(dst_simd, dst_scalar, "mismatch at len={len}");
        }
    }

    #[test]
    fn to_bgra_into_reuses_buffer_and_swaps_rb() {
        let mut frame = Yuv444Frame::new(72, 20);
        frame.has_auxiliary = true;
        for (i, y) in frame.y.iter_mut().enumerate() {
            *y = ((i * 19 + 7) & 0xFF) as u8;
        }
        for (i, u) in frame.u.iter_mut().enumerate() {
            *u = ((i * 31 + 11) & 0xFF) as u8;
        }
        for (i, v) in frame.v.iter_mut().enumerate() {
            *v = ((i * 53 + 29) & 0xFF) as u8;
        }
        let rect = ExclusiveRectangle {
            left: 1,
            top: 0,
            right: 71,
            bottom: 18,
        };
        let rgba = frame.to_rgba(&rect);
        let mut reused = Vec::with_capacity(70 * 18 * 4);
        let ptr_before = reused.as_ptr();
        frame.to_bgra_into(&rect, &mut reused);
        assert_eq!(reused.as_ptr(), ptr_before);
        assert_eq!(reused.len(), rgba.len());
        for (bgra_px, rgba_px) in reused.chunks_exact(4).zip(rgba.chunks_exact(4)) {
            assert_eq!(bgra_px, [rgba_px[2], rgba_px[1], rgba_px[0], 0xFF]);
        }
    }

    #[test]
    fn main_view_fast_path_matches_filtered_path() {
        let view = Yuv420Frame::new(
            64,
            32,
            vec![120u8; 64 * 32],
            64,
            vec![90u8; 32 * 16],
            vec![150u8; 32 * 16],
            32,
        )
        .unwrap();
        let rect = ExclusiveRectangle {
            left: 1,
            top: 1,
            right: 63,
            bottom: 31,
        };
        let mut fast = Yuv444Frame::new(64, 32);
        fast.apply_main_view(&view, &[rect.clone()]);
        assert!(!fast.has_auxiliary);

        let mut slow = fast.clone();
        slow.has_auxiliary = true;

        assert_eq!(fast.to_bgra(&rect), slow.to_bgra(&rect));
        assert_eq!(fast.to_rgba(&rect), slow.to_rgba(&rect));
    }

    #[test]
    fn to_bgra_into_strided_writes_subrect_in_full_dib_layout() {
        let mut frame = Yuv444Frame::new(64, 32);
        frame.has_auxiliary = true;
        for (i, y) in frame.y.iter_mut().enumerate() {
            *y = ((i * 13 + 5) & 0xFF) as u8;
        }
        for (i, u) in frame.u.iter_mut().enumerate() {
            *u = ((i * 23 + 17) & 0xFF) as u8;
        }
        for (i, v) in frame.v.iter_mut().enumerate() {
            *v = ((i * 37 + 41) & 0xFF) as u8;
        }
        let rect = ExclusiveRectangle {
            left: 10,
            top: 6,
            right: 50,
            bottom: 24,
        };
        let expected = frame.to_bgra(&rect);
        let dib_w = 64usize;
        let dib_h = 32usize;
        let dib_stride = dib_w * 4;
        let mut dib = vec![0xAAu8; dib_stride * dib_h];
        let start_off = usize::from(rect.top) * dib_stride + usize::from(rect.left) * 4;
        assert!(frame.to_bgra_into_strided(&rect, &mut dib[start_off..], dib_stride));

        let patch_w = usize::from(rect.right - rect.left);
        let patch_h = usize::from(rect.bottom - rect.top);
        let patch_row_bytes = patch_w * 4;
        for r in 0..patch_h {
            let dib_off = (usize::from(rect.top) + r) * dib_stride + usize::from(rect.left) * 4;
            let exp_off = r * patch_row_bytes;
            assert_eq!(
                &dib[dib_off..dib_off + patch_row_bytes],
                &expected[exp_off..exp_off + patch_row_bytes]
            );
        }
        // Outside rect remains untouched
        assert!(dib[0..usize::from(rect.top) * dib_stride].iter().all(|&b| b == 0xAA));
    }
}
