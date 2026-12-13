//! MS-RDPEGFX (Graphics Pipeline Extension) handler and dirty-rect helpers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use ironrdp_egfx::client::{BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler, Surface};
use ironrdp_egfx::pdu::CapabilitySet;
use ironrdp_pdu::geometry::InclusiveRectangle;
use rdp_core::DirtyRect;
use tracing::{debug, info, warn};

use crate::decoder::create_egfx_h264_decoder;

/// Lock-free shared state updated by [`ClientEgfxHandler`] and read by the session loop
/// for live telemetry and capability tracking.
#[derive(Debug, Default)]
pub struct EgfxState {
    active: AtomicBool,
    frames_completed: AtomicU64,
    bitmap_updates: AtomicU64,
    output_width: AtomicU32,
    output_height: AtomicU32,
}

impl EgfxState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn frames_completed(&self) -> u64 {
        self.frames_completed.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn bitmap_updates(&self) -> u64 {
        self.bitmap_updates.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn output_dimensions(&self) -> (u32, u32) {
        (
            self.output_width.load(Ordering::Relaxed),
            self.output_height.load(Ordering::Relaxed),
        )
    }

    /// Resets EGFX active state and output dimensions (e.g. on `DeactivateAll` reactivation).
    #[inline]
    pub fn reset(&self) {
        self.active.store(false, Ordering::Relaxed);
        self.output_width.store(0, Ordering::Relaxed);
        self.output_height.store(0, Ordering::Relaxed);
    }
}

/// [`GraphicsPipelineHandler`] implementation wired into `ironrdp_egfx::GraphicsPipelineClient`.
///
/// Pixel compositing is performed via `ironrdp_session::composite_graphics_pipeline` into the
/// session's `BgrX32` `DecodedImage`, keeping this handler ultra-lightweight (atomic counters +
/// lifecycle tracing only).
pub struct ClientEgfxHandler {
    state: Arc<EgfxState>,
}

impl ClientEgfxHandler {
    pub fn new(state: Arc<EgfxState>) -> Self {
        Self { state }
    }
}

impl GraphicsPipelineHandler for ClientEgfxHandler {
    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        self.state.active.store(true, Ordering::Relaxed);
        info!(?caps, "EGFX capabilities confirmed by server");
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        self.state.output_width.store(width, Ordering::Relaxed);
        self.state.output_height.store(height, Ordering::Relaxed);
        info!(width, height, "EGFX reset graphics output");
    }

    fn on_reset_graphics_rejected(&mut self, width: u32, height: u32) {
        warn!(width, height, "EGFX reset graphics rejected due to invalid dimensions");
    }

    fn on_surface_created(&mut self, surface: &Surface) {
        debug!(
            surface_id = surface.id,
            width = surface.width,
            height = surface.height,
            "EGFX surface created"
        );
    }

    fn on_surface_deleted(&mut self, surface_id: u16) {
        debug!(surface_id, "EGFX surface deleted");
    }

    fn on_surface_mapped(&mut self, surface_id: u16, x: u32, y: u32) {
        debug!(surface_id, x, y, "EGFX surface mapped to output");
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        self.state.bitmap_updates.fetch_add(1, Ordering::Relaxed);
        debug!(
            surface_id = update.surface_id,
            codec = ?update.codec_id,
            width = update.width,
            height = update.height,
            "EGFX bitmap update decoded"
        );
    }

    fn on_frame_complete(&mut self, frame_id: u32) {
        self.state.frames_completed.fetch_add(1, Ordering::Relaxed);
        debug!(frame_id, "EGFX frame complete");
    }

    fn on_close(&mut self) {
        self.state.active.store(false, Ordering::Relaxed);
        info!("EGFX dynamic virtual channel closed");
    }
}

/// Builds a configured [`GraphicsPipelineClient`] with optional Windows Media Foundation H.264
/// decoding (when `enable_h264` is true and available) and a per-surface decoder factory.
pub fn build_egfx_client(state: Arc<EgfxState>, enable_h264: bool) -> GraphicsPipelineClient {
    let handler = Box::new(ClientEgfxHandler::new(state));
    let h264_decoder = if enable_h264 {
        create_egfx_h264_decoder()
    } else {
        None
    };
    let mut client = GraphicsPipelineClient::new(handler, h264_decoder);

    #[cfg(windows)]
    if enable_h264 {
        client = client.with_h264_decoder_factory(Box::new(|| {
            ironrdp_egfx_native::MediaFoundationH264Decoder::new(
                ironrdp_egfx_native::YuvMatrix::Bt709Full,
            )
            .ok()
            .map(|d| Box::new(d) as Box<dyn ironrdp_egfx::decode::H264Decoder>)
        }));
    }

    client
}

/// Converts an IronRDP inclusive rectangle (`left..=right`, `top..=bottom`) into an
/// `rdp_core::DirtyRect` clamped to `(max_width, max_height)`.
#[inline]
pub fn inclusive_rect_to_dirty_rect(
    rect: &InclusiveRectangle,
    max_width: u32,
    max_height: u32,
) -> DirtyRect {
    let x = u32::from(rect.left);
    let y = u32::from(rect.top);
    let width = u32::from(rect.right)
        .saturating_sub(x)
        .saturating_add(1);
    let height = u32::from(rect.bottom)
        .saturating_sub(y)
        .saturating_add(1);
    DirtyRect::new(x, y, width, height).clamp(max_width, max_height)
}

/// Converts a slice of IronRDP inclusive damage rectangles into non-empty clamped `DirtyRect`s.
pub fn damage_regions_to_dirty_rects(
    regions: &[InclusiveRectangle],
    fallback: Option<&InclusiveRectangle>,
    max_width: u32,
    max_height: u32,
) -> Vec<DirtyRect> {
    let mut rects: Vec<DirtyRect> = regions
        .iter()
        .map(|r| inclusive_rect_to_dirty_rect(r, max_width, max_height))
        .filter(|r| !r.is_empty())
        .collect();

    if rects.is_empty() {
        if let Some(region) = fallback {
            let r = inclusive_rect_to_dirty_rect(region, max_width, max_height);
            if !r.is_empty() {
                rects.push(r);
            }
        }
    }

    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inclusive_rect_conversion_handles_inclusive_bounds_and_clamping() {
        let rect = InclusiveRectangle {
            left: 10,
            top: 20,
            right: 109,
            bottom: 69,
        };
        let dirty = inclusive_rect_to_dirty_rect(&rect, 1280, 720);
        assert_eq!(dirty, DirtyRect::new(10, 20, 100, 50));

        // Clamped when exceeding framebuffer bounds
        let oob = InclusiveRectangle {
            left: 1200,
            top: 700,
            right: 1500,
            bottom: 900,
        };
        let clamped = inclusive_rect_to_dirty_rect(&oob, 1280, 720);
        assert_eq!(clamped, DirtyRect::new(1200, 700, 80, 20));
    }

    #[test]
    fn damage_regions_falls_back_to_bounding_region_when_empty() {
        let bounding = InclusiveRectangle {
            left: 0,
            top: 0,
            right: 639,
            bottom: 479,
        };
        let rects = damage_regions_to_dirty_rects(&[], Some(&bounding), 1280, 720);
        assert_eq!(rects, vec![DirtyRect::new(0, 0, 640, 480)]);
    }

    #[test]
    fn egfx_default_capabilities_include_v10_7_and_build_respects_enable_h264() {
        let state = EgfxState::new();
        let handler = ClientEgfxHandler::new(Arc::clone(&state));
        let caps = handler.capabilities();
        assert!(matches!(caps.first(), Some(CapabilitySet::V10_7 { .. })));

        // Both H.264-enabled and H.264-disabled clients construct cleanly.
        let _hw = build_egfx_client(Arc::clone(&state), true);
        let _sw = build_egfx_client(Arc::clone(&state), false);

        state.active.store(true, Ordering::Relaxed);
        state.output_width.store(1920, Ordering::Relaxed);
        state.output_height.store(1080, Ordering::Relaxed);
        state.reset();
        assert!(!state.is_active());
        assert_eq!(state.output_dimensions(), (0, 0));
    }
}
