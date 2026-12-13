//! Hardware (D3D11VA) and Media Foundation H.264 video decoder hooks for IronRDP EGFX.

use std::sync::Arc;

use ironrdp_egfx::decode::H264Decoder;
use rdp_core::{
    CoreError, CoreResult, D3d11DeviceHandle, DirtyRect, EncodedVideoFrame, FrameSurface,
    VideoDecoderHook,
};
use tracing::{debug, info, warn};

/// Creates the default platform H.264 decoder for [`ironrdp_egfx::GraphicsPipelineClient`].
///
/// On Windows, this initializes [`ironrdp_egfx_native::MediaFoundationH264Decoder`] configured
/// with `YuvMatrix::Bt709Full` (matching MS-RDPEGFX AVC420 colorimetry). Returns `None` if
/// initialization fails so the session can still fall back to non-H.264 codecs (ClearCodec,
/// RemoteFX, Planar, Uncompressed, or FastPath bitmaps).
#[cfg(windows)]
pub fn create_egfx_h264_decoder() -> Option<Box<dyn H264Decoder>> {
    match ironrdp_egfx_native::MediaFoundationH264Decoder::new(
        ironrdp_egfx_native::YuvMatrix::Bt709Full,
    ) {
        Ok(decoder) => {
            info!("Initialized Windows Media Foundation H.264 decoder for EGFX");
            Some(Box::new(decoder))
        }
        Err(err) => {
            warn!(%err, "Failed to initialize Media Foundation H.264 decoder; falling back to non-H.264 codecs");
            None
        }
    }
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
            data: Arc::from(bgra),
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
}
