//! Hardware (D3D11VA) and FFmpeg / Media Foundation H.264 video decoder hooks for IronRDP EGFX.

use ironrdp_egfx::decode::{
    DecodedFrame, DecoderError, DecoderResult, GpuTextureFrame, H264Decoder, Yuv420Frame,
    Yuv420View,
};
use rdp_core::{
    CoreError, CoreResult, D3d11DeviceHandle, DirtyRect, EncodedVideoFrame, FrameBytes,
    FrameSurface, VideoDecoderHook,
};
use tracing::{debug, info, warn};

#[cfg(windows)]
mod ffmpeg_ffi {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct FfmpegH264Ctx {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct FfmpegDecodedFrame {
        pub width: libc_int,
        pub height: libc_int,
        pub format: libc_int,
        pub data: [*const u8; 3],
        pub linesize: [libc_int; 3],
    }

    #[repr(C)]
    pub struct FfmpegD3d11Frame {
        pub width: libc_int,
        pub height: libc_int,
        pub subresource_index: u32,
        pub texture_ptr: *mut c_void,
        pub av_frame_ref: *mut c_void,
    }

    #[allow(non_camel_case_types)]
    pub type libc_int = i32;

    unsafe extern "C" {
        pub fn ffmpeg_h264_create(
            prefer_hw_d3d11: libc_int,
            d3d11_device: *mut c_void,
        ) -> *mut FfmpegH264Ctx;
        pub fn ffmpeg_h264_decode_yuv(
            ctx: *mut FfmpegH264Ctx,
            data: *const u8,
            len: libc_int,
            out: *mut FfmpegDecodedFrame,
        ) -> libc_int;
        pub fn ffmpeg_h264_decode_d3d11(
            ctx: *mut FfmpegH264Ctx,
            data: *const u8,
            len: libc_int,
            out: *mut FfmpegD3d11Frame,
        ) -> libc_int;
        pub fn ffmpeg_h264_release_d3d11_frame(av_frame_ref: *mut c_void);
        pub fn ffmpeg_h264_reset(ctx: *mut FfmpegH264Ctx);
        pub fn ffmpeg_h264_destroy(ctx: *mut FfmpegH264Ctx);
    }
}

/// RAII COM + AVFrame guard releasing both the cloned `AVFrame` reference (returning the
/// D3D11VA array slice to FFmpeg's pool only after presentation completes) and the `AddRef`d
/// `ID3D11Texture2D` when the `FrameSurface` is dropped.
#[cfg(windows)]
struct ComTextureGuard {
    _tex: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    av_frame_ref: *mut std::ffi::c_void,
}

#[cfg(windows)]
impl Drop for ComTextureGuard {
    fn drop(&mut self) {
        if !self.av_frame_ref.is_null() {
            unsafe { ffmpeg_ffi::ffmpeg_h264_release_d3d11_frame(self.av_frame_ref) };
            self.av_frame_ref = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
// SAFETY: `ID3D11Texture2D` COM refcounting and shared multithread-protected D3D11 textures
// are safe to transfer and drop across threads.
unsafe impl Send for ComTextureGuard {}
#[cfg(windows)]
unsafe impl Sync for ComTextureGuard {}

/// Low-latency FFmpeg 9.1 H.264 decoder (slice-threaded CPU or D3D11VA) implementing
/// [`ironrdp_egfx::decode::H264Decoder`].
#[cfg(windows)]
pub struct FfmpegH264Decoder {
    ctx: std::ptr::NonNull<ffmpeg_ffi::FfmpegH264Ctx>,
    hw_d3d11: bool,
    fallback_yuv: Yuv420Frame,
}

#[cfg(windows)]
// SAFETY: `FfmpegH264Ctx` is exclusively owned by this `FfmpegH264Decoder` instance
// and never shared across threads concurrently (`H264Decoder` requires `Send`, not `Sync`).
unsafe impl Send for FfmpegH264Decoder {}

#[cfg(windows)]
impl FfmpegH264Decoder {
    pub fn new(prefer_hw_d3d11: bool, d3d11_device: Option<*mut std::ffi::c_void>) -> Option<Self> {
        let dev_ptr = d3d11_device.unwrap_or(std::ptr::null_mut());
        let hw_d3d11 = prefer_hw_d3d11 && !dev_ptr.is_null();
        let raw = unsafe {
            ffmpeg_ffi::ffmpeg_h264_create(i32::from(prefer_hw_d3d11), dev_ptr)
        };
        std::ptr::NonNull::new(raw).map(|ctx| Self {
            ctx,
            hw_d3d11,
            fallback_yuv: Yuv420Frame::default(),
        })
    }

    fn decode_raw(&mut self, data: &[u8]) -> DecoderResult<ffmpeg_ffi::FfmpegDecodedFrame> {
        let len = i32::try_from(data.len())
            .map_err(|_| DecoderError::msg("H.264 packet exceeds i32::MAX"))?;
        if len <= 0 {
            return Err(DecoderError::msg("empty H.264 packet"));
        }
        let mut out = ffmpeg_ffi::FfmpegDecodedFrame {
            width: 0,
            height: 0,
            format: 0,
            data: [std::ptr::null(); 3],
            linesize: [0; 3],
        };
        let rc = unsafe {
            ffmpeg_ffi::ffmpeg_h264_decode_yuv(self.ctx.as_ptr(), data.as_ptr(), len, &mut out)
        };
        if rc != 0 {
            return Err(DecoderError::msg(format!(
                "ffmpeg_h264_decode_yuv returned {rc}"
            )));
        }
        if out.width <= 0 || out.height <= 0 {
            return Err(DecoderError::msg("ffmpeg decoded zero-dimension frame"));
        }
        Ok(out)
    }

    fn raw_frame_to_yuv420(frame: &ffmpeg_ffi::FfmpegDecodedFrame) -> DecoderResult<Yuv420Frame> {
        let width_u16 = u16::try_from(frame.width)
            .map_err(|_| DecoderError::msg("decoded width exceeds u16::MAX"))?;
        let height_u16 = u16::try_from(frame.height)
            .map_err(|_| DecoderError::msg("decoded height exceeds u16::MAX"))?;
        let w = usize::from(width_u16);
        let h = usize::from(height_u16);
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);

        let y_stride = usize::try_from(frame.linesize[0])
            .map_err(|_| DecoderError::msg("negative Y stride"))?;
        if frame.data[0].is_null() || y_stride < w {
            return Err(DecoderError::msg("invalid Y plane"));
        }
        let y_src = unsafe {
            std::slice::from_raw_parts(frame.data[0], y_stride.saturating_mul(h))
        };
        let mut y = Vec::with_capacity(w.saturating_mul(h));
        for row in 0..h {
            let off = row.saturating_mul(y_stride);
            y.extend_from_slice(&y_src[off..off + w]);
        }

        let mut u = Vec::with_capacity(cw.saturating_mul(ch));
        let mut v = Vec::with_capacity(cw.saturating_mul(ch));

        match frame.format {
            0 => {
                // YUV420P
                let u_stride = usize::try_from(frame.linesize[1])
                    .map_err(|_| DecoderError::msg("negative U stride"))?;
                let v_stride = usize::try_from(frame.linesize[2])
                    .map_err(|_| DecoderError::msg("negative V stride"))?;
                if frame.data[1].is_null()
                    || frame.data[2].is_null()
                    || u_stride < cw
                    || v_stride < cw
                {
                    return Err(DecoderError::msg("invalid U/V planes"));
                }
                let u_src = unsafe {
                    std::slice::from_raw_parts(frame.data[1], u_stride.saturating_mul(ch))
                };
                let v_src = unsafe {
                    std::slice::from_raw_parts(frame.data[2], v_stride.saturating_mul(ch))
                };
                for row in 0..ch {
                    let u_off = row.saturating_mul(u_stride);
                    let v_off = row.saturating_mul(v_stride);
                    u.extend_from_slice(&u_src[u_off..u_off + cw]);
                    v.extend_from_slice(&v_src[v_off..v_off + cw]);
                }
            }
            1 => {
                // NV12 -> de-interleave UV
                let uv_stride = usize::try_from(frame.linesize[1])
                    .map_err(|_| DecoderError::msg("negative UV stride"))?;
                if frame.data[1].is_null() || uv_stride < cw.saturating_mul(2) {
                    return Err(DecoderError::msg("invalid NV12 UV plane"));
                }
                let uv_src = unsafe {
                    std::slice::from_raw_parts(frame.data[1], uv_stride.saturating_mul(ch))
                };
                for row in 0..ch {
                    let off = row.saturating_mul(uv_stride);
                    for pair in uv_src[off..off + cw * 2].chunks_exact(2) {
                        u.push(pair[0]);
                        v.push(pair[1]);
                    }
                }
            }
            other => {
                return Err(DecoderError::msg(format!("unsupported pixel format {other}")));
            }
        }

        Yuv420Frame::new(width_u16, height_u16, y, w, u, v, cw)
    }
}

#[cfg(windows)]
impl Drop for FfmpegH264Decoder {
    fn drop(&mut self) {
        unsafe { ffmpeg_ffi::ffmpeg_h264_destroy(self.ctx.as_ptr()) };
    }
}

#[cfg(windows)]
impl H264Decoder for FfmpegH264Decoder {
    fn supports_yuv420(&self) -> bool {
        true
    }

    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        let frame = self.decode_raw(data)?;
        let width = u32::try_from(frame.width)
            .map_err(|_| DecoderError::msg("invalid decoded width"))?;
        let height = u32::try_from(frame.height)
            .map_err(|_| DecoderError::msg("invalid decoded height"))?;
        let rgba_stride = width.saturating_mul(4);
        let total_bytes = (rgba_stride as usize).saturating_mul(height as usize);
        let mut rgba = vec![0u8; total_bytes];

        match frame.format {
            0 => {
                // YUV420P
                let y_stride = usize::try_from(frame.linesize[0])
                    .map_err(|_| DecoderError::msg("negative Y stride"))?;
                let u_stride = usize::try_from(frame.linesize[1])
                    .map_err(|_| DecoderError::msg("negative U stride"))?;
                let v_stride = usize::try_from(frame.linesize[2])
                    .map_err(|_| DecoderError::msg("negative V stride"))?;
                let chroma_h = (height as usize).div_ceil(2);
                let y_len = y_stride.saturating_mul(height as usize);
                let u_len = u_stride.saturating_mul(chroma_h);
                let v_len = v_stride.saturating_mul(chroma_h);
                if frame.data[0].is_null() || frame.data[1].is_null() || frame.data[2].is_null() {
                    return Err(DecoderError::msg("null YUV420P plane pointer"));
                }
                let (y_plane, u_plane, v_plane) = unsafe {
                    (
                        std::slice::from_raw_parts(frame.data[0], y_len),
                        std::slice::from_raw_parts(frame.data[1], u_len),
                        std::slice::from_raw_parts(frame.data[2], v_len),
                    )
                };
                let planar = yuvutils_rs::YuvPlanarImage {
                    y_plane,
                    y_stride: y_stride as u32,
                    u_plane,
                    u_stride: u_stride as u32,
                    v_plane,
                    v_stride: v_stride as u32,
                    width,
                    height,
                };
                yuvutils_rs::yuv420_to_rgba(
                    &planar,
                    &mut rgba,
                    rgba_stride,
                    yuvutils_rs::YuvRange::Full,
                    yuvutils_rs::YuvStandardMatrix::Bt709,
                )
                .map_err(|e| DecoderError::msg(format!("yuv420_to_rgba failed: {e:?}")))?;
            }
            1 => {
                // NV12
                let y_stride = usize::try_from(frame.linesize[0])
                    .map_err(|_| DecoderError::msg("negative Y stride"))?;
                let uv_stride = usize::try_from(frame.linesize[1])
                    .map_err(|_| DecoderError::msg("negative UV stride"))?;
                let chroma_h = (height as usize).div_ceil(2);
                let y_len = y_stride.saturating_mul(height as usize);
                let uv_len = uv_stride.saturating_mul(chroma_h);
                if frame.data[0].is_null() || frame.data[1].is_null() {
                    return Err(DecoderError::msg("null NV12 plane pointer"));
                }
                let (y_plane, uv_plane) = unsafe {
                    (
                        std::slice::from_raw_parts(frame.data[0], y_len),
                        std::slice::from_raw_parts(frame.data[1], uv_len),
                    )
                };
                let bi_planar = yuvutils_rs::YuvBiPlanarImage {
                    y_plane,
                    y_stride: y_stride as u32,
                    uv_plane,
                    uv_stride: uv_stride as u32,
                    width,
                    height,
                };
                yuvutils_rs::yuv_nv12_to_rgba(
                    &bi_planar,
                    &mut rgba,
                    rgba_stride,
                    yuvutils_rs::YuvRange::Full,
                    yuvutils_rs::YuvStandardMatrix::Bt709,
                    yuvutils_rs::YuvConversionMode::Balanced,
                )
                .map_err(|e| DecoderError::msg(format!("yuv_nv12_to_rgba failed: {e:?}")))?;
            }
            other => {
                return Err(DecoderError::msg(format!("unsupported pixel format {other}")));
            }
        }

        Ok(DecodedFrame::new(rgba, width, height))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let frame = self.decode_raw(data)?;
        Self::raw_frame_to_yuv420(&frame)
    }

    fn decode_yuv420_into(&mut self, data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
        let frame = self.decode_raw(data)?;
        if frame.format == 0 {
            let width_u16 = u16::try_from(frame.width)
                .map_err(|_| DecoderError::msg("decoded width exceeds u16::MAX"))?;
            let height_u16 = u16::try_from(frame.height)
                .map_err(|_| DecoderError::msg("decoded height exceeds u16::MAX"))?;
            let w = usize::from(width_u16);
            let h = usize::from(height_u16);
            let cw = w.div_ceil(2);
            let ch = h.div_ceil(2);
            let y_stride = usize::try_from(frame.linesize[0])
                .map_err(|_| DecoderError::msg("negative Y stride"))?;
            let u_stride = usize::try_from(frame.linesize[1])
                .map_err(|_| DecoderError::msg("negative U stride"))?;
            let v_stride = usize::try_from(frame.linesize[2])
                .map_err(|_| DecoderError::msg("negative V stride"))?;
            if frame.data[0].is_null()
                || frame.data[1].is_null()
                || frame.data[2].is_null()
                || y_stride < w
                || u_stride < cw
                || v_stride < cw
            {
                return Err(DecoderError::msg("invalid U/V planes"));
            }
            if u_stride == v_stride {
                let y_len = y_stride
                    .checked_mul(h)
                    .ok_or_else(|| DecoderError::msg("Y plane size overflow"))?;
                let uv_len = u_stride
                    .checked_mul(ch)
                    .ok_or_else(|| DecoderError::msg("UV plane size overflow"))?;
                let (y_src, u_src, v_src) = unsafe {
                    (
                        std::slice::from_raw_parts(frame.data[0], y_len),
                        std::slice::from_raw_parts(frame.data[1], uv_len),
                        std::slice::from_raw_parts(frame.data[2], uv_len),
                    )
                };
                return out.refill(width_u16, height_u16, y_src, y_stride, u_src, v_src, u_stride);
            }
        }
        *out = Self::raw_frame_to_yuv420(&frame)?;
        Ok(())
    }

    fn decode_yuv420_with(
        &mut self,
        data: &[u8],
        f: &mut dyn FnMut(&Yuv420View<'_>),
    ) -> DecoderResult<bool> {
        let frame = self.decode_raw(data)?;
        if frame.format == 0 {
            let width_u16 = u16::try_from(frame.width)
                .map_err(|_| DecoderError::msg("decoded width exceeds u16::MAX"))?;
            let height_u16 = u16::try_from(frame.height)
                .map_err(|_| DecoderError::msg("decoded height exceeds u16::MAX"))?;
            let w = usize::from(width_u16);
            let h = usize::from(height_u16);
            let cw = w.div_ceil(2);
            let ch = h.div_ceil(2);
            let y_stride = usize::try_from(frame.linesize[0])
                .map_err(|_| DecoderError::msg("negative Y stride"))?;
            let u_stride = usize::try_from(frame.linesize[1])
                .map_err(|_| DecoderError::msg("negative U stride"))?;
            let v_stride = usize::try_from(frame.linesize[2])
                .map_err(|_| DecoderError::msg("negative V stride"))?;
            if frame.data[0].is_null()
                || frame.data[1].is_null()
                || frame.data[2].is_null()
                || y_stride < w
                || u_stride < cw
                || v_stride < cw
            {
                return Err(DecoderError::msg("invalid U/V planes"));
            }
            if u_stride == v_stride {
                let y_len = y_stride
                    .checked_mul(h)
                    .ok_or_else(|| DecoderError::msg("Y plane size overflow"))?;
                let uv_len = u_stride
                    .checked_mul(ch)
                    .ok_or_else(|| DecoderError::msg("UV plane size overflow"))?;
                let (y, u, v) = unsafe {
                    (
                        std::slice::from_raw_parts(frame.data[0], y_len),
                        std::slice::from_raw_parts(frame.data[1], uv_len),
                        std::slice::from_raw_parts(frame.data[2], uv_len),
                    )
                };
                let view = Yuv420View::new(width_u16, height_u16, y, y_stride, u, v, u_stride)?;
                f(&view);
                return Ok(true);
            }
        }
        self.fallback_yuv = Self::raw_frame_to_yuv420(&frame)?;
        f(&self.fallback_yuv.as_view());
        Ok(true)
    }

    fn decode_gpu(&mut self, data: &[u8]) -> Option<DecoderResult<GpuTextureFrame>> {
        if !self.hw_d3d11 {
            return None;
        }
        let len = match i32::try_from(data.len()) {
            Ok(l) if l > 0 => l,
            _ => return Some(Err(DecoderError::msg("invalid H.264 packet length for D3D11VA"))),
        };
        let mut out = ffmpeg_ffi::FfmpegD3d11Frame {
            width: 0,
            height: 0,
            subresource_index: 0,
            texture_ptr: std::ptr::null_mut(),
            av_frame_ref: std::ptr::null_mut(),
        };
        let rc = unsafe {
            ffmpeg_ffi::ffmpeg_h264_decode_d3d11(
                self.ctx.as_ptr(),
                data.as_ptr(),
                len,
                &mut out,
            )
        };
        if rc == 1 {
            return None;
        }
        if rc < 0 || out.texture_ptr.is_null() || out.width <= 0 || out.height <= 0 {
            return Some(Err(DecoderError::msg(format!(
                "ffmpeg_h264_decode_d3d11 failed ({rc})"
            ))));
        }

        let texture_ptr = out.texture_ptr as usize;
        // SAFETY: `ffmpeg_h264_decode_d3d11` called `ID3D11Texture2D_AddRef` on `out.texture_ptr`,
        // transferring one owned COM reference to `ComTextureGuard`.
        let com_tex = unsafe {
            <windows::Win32::Graphics::Direct3D11::ID3D11Texture2D as windows::core::Interface>::from_raw(
                out.texture_ptr,
            )
        };
        let guard: std::sync::Arc<dyn std::any::Any + Send + Sync> =
            std::sync::Arc::new(ComTextureGuard {
                _tex: com_tex,
                av_frame_ref: out.av_frame_ref,
            });

        Some(Ok(GpuTextureFrame {
            width: out.width as u32,
            height: out.height as u32,
            subresource_index: out.subresource_index,
            texture_ptr,
            release_guard: Some(guard),
        }))
    }

    fn reset(&mut self) {
        unsafe { ffmpeg_ffi::ffmpeg_h264_reset(self.ctx.as_ptr()) };
    }
}

/// Decoder backend kind reported to `EgfxState` telemetry (`0 = None`, `1 = FFmpeg`, `2 = MediaFoundation`).
pub const DECODER_KIND_NONE: u8 = 0;
pub const DECODER_KIND_FFMPEG: u8 = 1;
pub const DECODER_KIND_MEDIA_FOUNDATION: u8 = 2;

/// Creates the default platform H.264 decoder for [`ironrdp_egfx::GraphicsPipelineClient`]
/// along with its decoder kind tag (`DECODER_KIND_*`).
///
/// On Windows, prefers [`FfmpegH264Decoder`] (FFmpeg 9.1 low-latency slice-threaded H.264)
/// and falls back to [`ironrdp_egfx_native::MediaFoundationH264Decoder`] if unavailable.
#[cfg(windows)]
pub fn create_egfx_h264_decoder_with_kind(
    d3d11_device: Option<*mut std::ffi::c_void>,
) -> (Option<Box<dyn H264Decoder>>, u8) {
    let prefer_hw = d3d11_device.is_some();
    if let Some(decoder) = FfmpegH264Decoder::new(prefer_hw, d3d11_device) {
        info!(hw_d3d11 = prefer_hw, "Initialized FFmpeg 9.1 H.264 decoder for EGFX");
        return (Some(Box::new(decoder)), DECODER_KIND_FFMPEG);
    }

    match ironrdp_egfx_native::MediaFoundationH264Decoder::new(
        ironrdp_egfx_native::YuvMatrix::Bt709Full,
    ) {
        Ok(decoder) => {
            info!("Initialized Windows Media Foundation H.264 decoder for EGFX (FFmpeg fallback)");
            (Some(Box::new(decoder)), DECODER_KIND_MEDIA_FOUNDATION)
        }
        Err(err) => {
            warn!(%err, "Failed to initialize Media Foundation H.264 decoder; falling back to non-H.264 codecs");
            (None, DECODER_KIND_NONE)
        }
    }
}

#[cfg(not(windows))]
pub fn create_egfx_h264_decoder_with_kind(
    _d3d11_device: Option<*mut std::ffi::c_void>,
) -> (Option<Box<dyn H264Decoder>>, u8) {
    (None, DECODER_KIND_NONE)
}

/// Creates the default platform H.264 decoder for [`ironrdp_egfx::GraphicsPipelineClient`].
pub fn create_egfx_h264_decoder() -> Option<Box<dyn H264Decoder>> {
    create_egfx_h264_decoder_with_kind(None).0
}

#[cfg(not(windows))]
pub fn create_egfx_h264_decoder() -> Option<Box<dyn H264Decoder>> {
    None
}

/// D3D11VA hardware-acceleration hook implementing [`rdp_core::VideoDecoderHook`].
///
/// Accepts the single shared `ID3D11Device` handle from `rdp-render` (`ViewportPresenter::device_handle`)
/// via `RdpCommand::AttachD3d11Device`, verifies `ID3D11VideoDevice` + H.264 VLD profile support on
/// that exact device, and provides seamless fallback to Windows Media Foundation / CPU BGRA output
/// whenever hardware decode is unavailable or disabled (`RenderBackend::ForceCpu`).
pub struct D3d11VaDecoderHook {
    device: Option<D3d11DeviceHandle>,
    video_device_capable: bool,
    h264_vld_supported: bool,
    prefer_hw: bool,
    fallback_decoder: Option<Box<dyn H264Decoder>>,
}

impl D3d11VaDecoderHook {
    /// Creates a new decoder hook. Pass `prefer_hw = true` to enable D3D11VA probing
    /// when a shared `ID3D11Device` is attached.
    pub fn new(prefer_hw: bool) -> Self {
        Self {
            device: None,
            video_device_capable: false,
            h264_vld_supported: false,
            prefer_hw,
            fallback_decoder: None,
        }
    }

    /// Returns whether the attached `ID3D11Device` exposes `ID3D11VideoDevice`.
    pub fn has_video_device(&self) -> bool {
        self.video_device_capable
    }

    /// Returns whether the attached `ID3D11Device` advertises the H.264 VLD hardware profile.
    pub fn supports_h264_vld(&self) -> bool {
        self.h264_vld_supported
    }

    /// Returns the currently attached shared D3D11 device handle, if any.
    pub fn attached_device(&self) -> Option<&D3d11DeviceHandle> {
        self.device.as_ref()
    }

    fn ensure_fallback_decoder(&mut self) -> Option<&mut Box<dyn H264Decoder>> {
        if self.fallback_decoder.is_none() {
            self.fallback_decoder = create_egfx_h264_decoder();
        }
        self.fallback_decoder.as_mut()
    }
}

impl Default for D3d11VaDecoderHook {
    fn default() -> Self {
        Self::new(true)
    }
}

impl VideoDecoderHook for D3d11VaDecoderHook {
    fn attach_d3d11_device(&mut self, device: Option<D3d11DeviceHandle>) -> CoreResult<()> {
        self.device = None;
        self.video_device_capable = false;
        self.h264_vld_supported = false;

        let Some(handle) = device else {
            info!("Detached D3D11 device from video decoder hook; using CPU/MF fallback");
            return Ok(());
        };

        if !self.prefer_hw {
            info!("Hardware decode disabled by config; keeping CPU/MF fallback");
            self.device = Some(handle);
            return Ok(());
        }

        let probe = probe_d3d11_video_capabilities(&handle);
        self.video_device_capable = probe.has_video_device;
        self.h264_vld_supported = probe.has_h264_vld;
        self.device = Some(handle);

        if self.video_device_capable && self.h264_vld_supported {
            info!(
                adapter = %self.device.as_ref().map(|d| d.adapter_info().name.as_str()).unwrap_or("unknown"),
                profiles = probe.profile_count,
                "Attached shared ID3D11Device with D3D11VA H.264 VLD support"
            );
        } else {
            warn!(
                has_video_device = self.video_device_capable,
                has_h264_vld = self.h264_vld_supported,
                "Attached ID3D11Device lacks D3D11VA H.264 VLD; falling back to MF/CPU decode"
            );
        }

        Ok(())
    }

    fn is_hardware_accelerated(&self) -> bool {
        self.prefer_hw && self.device.is_some() && self.video_device_capable && self.h264_vld_supported
    }

    fn decode(&mut self, packet: &EncodedVideoFrame) -> CoreResult<Option<FrameSurface>> {
        if packet.data.is_empty() {
            return Ok(None);
        }

        // Decode via Windows Media Foundation (which utilizes D3D/DXVA internally when available
        // or falls back cleanly to CPU) and output BGRA dirty-rect surface for presentation.
        // Zero-copy D3D11Texture surface emission can be plugged in directly here when
        // IMFDXGIDeviceManager / raw D3D11VA slice submission is active.
        let Some(decoder) = self.ensure_fallback_decoder() else {
            return Err(CoreError::Decoder(
                "no H.264 decoder available on this platform".to_string(),
            ));
        };

        let decoded = decoder
            .decode(&packet.data)
            .map_err(|e| CoreError::Decoder(format!("H.264 decode failed: {e}")))?;

        let width = decoded.width();
        let height = decoded.height();
        let mut bgra = decoded.into_data();
        let required_bytes = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if bgra.len() < required_bytes {
            return Err(CoreError::Decoder(format!(
                "decoded H.264 buffer too small for {width}x{height} BGRA: got {}, need {required_bytes}",
                bgra.len()
            )));
        }
        rgba_to_bgra_in_place(&mut bgra);

        let dirty_rects = if packet.dirty_rects.is_empty() {
            vec![DirtyRect::full(width, height)]
        } else {
            packet
                .dirty_rects
                .iter()
                .map(|r| r.clamp(width, height))
                .filter(|r| !r.is_empty())
                .collect()
        };

        debug!(
            frame_id = packet.frame_id,
            surface_id = packet.surface_id,
            width,
            height,
            hw = self.is_hardware_accelerated(),
            "Decoded EGFX H.264 packet"
        );

        Ok(Some(FrameSurface::BgraDirty {
            width,
            height,
            stride: width.saturating_mul(4),
            data: FrameBytes::from(bgra),
            dirty_rects,
        }))
    }

    fn reset(&mut self) {
        self.fallback_decoder = None;
    }
}

/// Converts RGBA8888 pixels to BGRA8888 in-place (swapping R and B channels).
#[inline]
pub fn rgba_to_bgra_in_place(pixels: &mut [u8]) {
    for px in pixels.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct VideoCapabilityProbe {
    has_video_device: bool,
    has_h264_vld: bool,
    profile_count: u32,
}

#[cfg(windows)]
fn probe_d3d11_video_capabilities(handle: &D3d11DeviceHandle) -> VideoCapabilityProbe {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_DECODER_PROFILE_H264_VLD_NOFGT, ID3D11Device, ID3D11VideoDevice,
    };
    use windows::core::Interface;

    let raw_ptr = handle.as_ptr();
    if raw_ptr.is_null() {
        return VideoCapabilityProbe::default();
    }

    // SAFETY: `D3d11DeviceHandle` guarantees `raw_ptr` is a valid `ID3D11Device` COM pointer
    // kept alive by its lifetime guard for the duration of this call. `from_raw_borrowed`
    // does NOT take ownership or decrement the refcount when dropped.
    let device_ref = unsafe { ID3D11Device::from_raw_borrowed(&raw_ptr) };
    let Some(device) = device_ref else {
        return VideoCapabilityProbe::default();
    };

    let Ok(video_device) = device.cast::<ID3D11VideoDevice>() else {
        return VideoCapabilityProbe::default();
    };

    let profile_count = unsafe { video_device.GetVideoDecoderProfileCount() };
    let mut has_h264_vld = false;
    for idx in 0..profile_count {
        if let Ok(guid) = unsafe { video_device.GetVideoDecoderProfile(idx) } {
            if guid == D3D11_DECODER_PROFILE_H264_VLD_NOFGT {
                has_h264_vld = true;
                break;
            }
        }
    }

    VideoCapabilityProbe {
        has_video_device: true,
        has_h264_vld,
        profile_count,
    }
}

#[cfg(not(windows))]
fn probe_d3d11_video_capabilities(_handle: &D3d11DeviceHandle) -> VideoCapabilityProbe {
    VideoCapabilityProbe::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_to_bgra_swaps_red_and_blue() {
        let mut buf = vec![0x11, 0x22, 0x33, 0xFF, 0xAA, 0xBB, 0xCC, 0xDD];
        rgba_to_bgra_in_place(&mut buf);
        assert_eq!(buf, vec![0x33, 0x22, 0x11, 0xFF, 0xCC, 0xBB, 0xAA, 0xDD]);
    }

    #[test]
    fn decoder_hook_detach_disables_hw_accel() {
        let mut hook = D3d11VaDecoderHook::new(true);
        assert!(!hook.is_hardware_accelerated());
        hook.attach_d3d11_device(None).unwrap();
        assert!(!hook.is_hardware_accelerated());
        assert!(!hook.has_video_device());
    }

    #[cfg(windows)]
    #[test]
    fn ffmpeg_h264_decoder_initializes_and_handles_invalid_input() {
        let mut decoder =
            FfmpegH264Decoder::new(false, None).expect("FFmpeg 9.1 H.264 decoder should init");
        assert!(decoder.supports_yuv420());
        assert!(decoder.decode(&[]).is_err());
        assert!(decoder.decode(&[0x00, 0x00, 0x01, 0xFF]).is_err());
        assert!(decoder.decode_yuv420(&[]).is_err());
        decoder.reset();
    }
}
