//! Shared contracts, data types, and traits for the ultra-low-CPU Windows RDP client.
//!
//! `rdp-core` intentionally has zero heavy UI, Win32, or RDP protocol dependencies so
//! `rdp-render`, `rdp-client`, `rdp-ui`, and `app` can compile independently against a
//! single stable contract.

pub mod error;
pub mod gpu;
pub mod module;
pub mod presenter;
pub mod session;
pub mod surface;

pub use error::{CoreError, CoreResult};
pub use gpu::{
    ActiveRenderBackend, D3d11DeviceHandle, D3d11DeviceProvider, EncodedVideoFrame, GpuAdapterInfo,
    GpuDeviceConfig, RenderBackend, VideoCodec, VideoDecoderHook,
};
pub use module::{AppModuleId, AppProfile, ModuleDescriptor, default_modules};
pub use presenter::{
    InputCallback, InputEvent, KeyboardCaptureMode, MouseButton, PresentStats, RawHwnd,
    ResolutionMode, ScaleMode, ViewportPresenter, ViewportRect,
};
pub use session::{
    PointerUpdate, RdpCommand, RdpEvent, RdpSessionConfig, SessionMetrics, SessionState,
};
pub use surface::{
    Avc444LayoutKind, BgraPatch, D3d11TextureHandle, DibSlotDesc, DirtyRect, FrameBytes,
    FrameSurface, FrameSurfaceKind, SharedDibBuffer, SharedDibState, push_and_cap_dirty_rects,
    subtract_dirty_rects,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_local_test_profile_matches_spec() {
        let profile = AppProfile::default_local_test();
        assert_eq!(profile.session.host, "127.0.0.1");
        assert_eq!(profile.session.port, 3389);
        assert_eq!(profile.session.username, "bgi");
        assert_eq!(profile.session.password, "123456");
        assert!(profile.session.enable_egfx);
        assert!(profile.session.prefer_hw_decode);
        assert_eq!(profile.scale_mode, ScaleMode::Original);
        assert_eq!(profile.render_backend, RenderBackend::AutoD3d11);
    }

    #[test]
    fn dirty_rect_clamp_and_surface_metadata() {
        let clamped = DirtyRect::new(100, 100, 500, 500).clamp(320, 240);
        assert_eq!(clamped, DirtyRect::new(100, 100, 220, 140));

        let surface = FrameSurface::BgraDirty {
            width: 320,
            height: 240,
            stride: 320 * 4,
            data: FrameBytes::from(vec![0u8; 320 * 240 * 4]),
            dirty_rects: vec![clamped],
        };
        assert_eq!(surface.dimensions(), (320, 240));
        assert_eq!(surface.kind(), FrameSurfaceKind::BgraDirty);
    }

    #[test]
    fn default_modules_mark_only_rdp_as_native_viewport() {
        let modules = default_modules();
        assert!(modules.len() >= 4);
        assert_eq!(modules[0].id, AppModuleId::RemoteDesktop);
        assert!(modules[0].requires_native_viewport);
        assert!(modules[1..].iter().all(|m| !m.requires_native_viewport));
        assert_eq!(
            AppModuleId::from_id_str("custom-tool"),
            AppModuleId::Custom("custom-tool".to_string())
        );
    }
}
