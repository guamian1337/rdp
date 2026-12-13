//! MS-RDPEGFX (Graphics Pipeline Extension) handler and dirty-rect helpers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::client::{BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler, Surface};
use ironrdp_egfx::decode::{DecoderFactory, GpuAvc444Update, GpuTextureFrame, H264Decoder};
use ironrdp_egfx::pdu::{
    CapabilitiesV8Flags, CapabilitiesV10Flags, CapabilitiesV81Flags, CapabilitiesV103Flags,
    CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitySet, Codec1Type,
};
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use rdp_core::{
    Avc444LayoutKind, BgraPatch, D3d11DeviceHandle, D3d11TextureHandle, DirtyRect, FrameBytes,
    FrameSurface, RdpEvent, SharedDibBuffer, push_and_cap_dirty_rects, subtract_dirty_rects,
};
use tracing::{debug, info, warn};

use crate::decoder::{
    DECODER_KIND_FFMPEG, DECODER_KIND_MEDIA_FOUNDATION, DECODER_KIND_NONE,
    create_egfx_h264_decoder_with_kind,
};

/// Lock-free shared state updated by [`ClientEgfxHandler`] and read by the session loop
/// for live telemetry and capability tracking.
#[derive(Debug, Default)]
pub struct EgfxState {
    active: AtomicBool,
    gpu_zero_copy: AtomicBool,
    frames_completed: AtomicU64,
    bitmap_updates: AtomicU64,
    h264_updates: AtomicU64,
    last_codec: AtomicU8,
    decoder_kind: AtomicU8,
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
    pub fn set_gpu_zero_copy(&self, enabled: bool) {
        self.gpu_zero_copy.store(enabled, Ordering::Relaxed);
    }

    #[inline]
    pub fn is_gpu_zero_copy(&self) -> bool {
        self.gpu_zero_copy.load(Ordering::Relaxed)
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
    pub fn h264_updates(&self) -> u64 {
        self.h264_updates.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn last_codec_name(&self) -> &'static str {
        codec_code_to_name(self.last_codec.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn set_decoder_kind(&self, kind: u8) {
        self.decoder_kind.store(kind, Ordering::Relaxed);
    }

    #[inline]
    pub fn decoder_name(&self) -> &'static str {
        match self.decoder_kind.load(Ordering::Relaxed) {
            DECODER_KIND_FFMPEG => "FFmpeg",
            DECODER_KIND_MEDIA_FOUNDATION => "MediaFoundation",
            _ => "None",
        }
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
        self.last_codec.store(0, Ordering::Relaxed);
        self.output_width.store(0, Ordering::Relaxed);
        self.output_height.store(0, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_bitmap_update(&self, codec: Codec1Type) {
        self.bitmap_updates.fetch_add(1, Ordering::Relaxed);
        if matches!(
            codec,
            Codec1Type::Avc420 | Codec1Type::Avc444 | Codec1Type::Avc444v2
        ) {
            self.h264_updates.fetch_add(1, Ordering::Relaxed);
        }
        self.last_codec
            .store(codec_to_code(codec), Ordering::Relaxed);
    }
}

#[inline]
fn codec_to_code(codec: Codec1Type) -> u8 {
    match codec {
        Codec1Type::Uncompressed => 1,
        Codec1Type::RemoteFx => 2,
        Codec1Type::ClearCodec => 3,
        Codec1Type::Planar => 4,
        Codec1Type::Avc420 => 5,
        Codec1Type::Alpha => 6,
        Codec1Type::Avc444 => 7,
        Codec1Type::Avc444v2 => 8,
    }
}

#[inline]
fn codec_code_to_name(code: u8) -> &'static str {
    match code {
        1 => "Uncompressed",
        2 => "RemoteFX",
        3 => "ClearCodec",
        4 => "Planar",
        5 => "AVC420",
        6 => "Alpha",
        7 => "AVC444",
        8 => "AVC444v2",
        _ => "",
    }
}

#[inline]
fn capability_avc_flags(caps: &CapabilitySet) -> (bool, bool) {
    match caps {
        CapabilitySet::V8 { .. } => (false, false),
        CapabilitySet::V8_1 { flags } => (flags.contains(CapabilitiesV81Flags::AVC420_ENABLED), false),
        CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => {
            let avc = !flags.contains(CapabilitiesV10Flags::AVC_DISABLED);
            (avc, avc)
        }
        CapabilitySet::V10_1 => (true, true),
        CapabilitySet::V10_3 { flags } => {
            let avc = !flags.contains(CapabilitiesV103Flags::AVC_DISABLED);
            (avc, avc)
        }
        CapabilitySet::V10_4 { flags }
        | CapabilitySet::V10_5 { flags }
        | CapabilitySet::V10_6 { flags }
        | CapabilitySet::V10_6Err { flags } => {
            let avc = !flags.contains(CapabilitiesV104Flags::AVC_DISABLED);
            (avc, avc)
        }
        CapabilitySet::V10_7 { flags } => {
            let avc = !flags.contains(CapabilitiesV107Flags::AVC_DISABLED);
            (avc, avc)
        }
    }
}

/// [`GraphicsPipelineHandler`] implementation wired into `ironrdp_egfx::GraphicsPipelineClient`.
///
/// Pixel compositing is performed via `ironrdp_session::composite_graphics_pipeline` into the
/// session's `BgrX32` `DecodedImage`, keeping this handler ultra-lightweight (atomic counters +
/// lifecycle tracing only).
pub struct ClientEgfxHandler {
    state: Arc<EgfxState>,
    event_tx: Option<crossbeam_channel::Sender<RdpEvent>>,
    patch_tx: crossbeam_channel::Sender<Vec<u8>>,
    patch_rx: crossbeam_channel::Receiver<Vec<u8>>,
    avc420_only: bool,
    shared_dib: Option<Arc<SharedDibBuffer>>,
}

impl ClientEgfxHandler {
    pub fn new(state: Arc<EgfxState>) -> Self {
        Self::with_event_tx(state, None)
    }

    pub fn with_event_tx(
        state: Arc<EgfxState>,
        event_tx: Option<crossbeam_channel::Sender<RdpEvent>>,
    ) -> Self {
        Self::with_options(state, event_tx, false)
    }

    pub fn with_options(
        state: Arc<EgfxState>,
        event_tx: Option<crossbeam_channel::Sender<RdpEvent>>,
        avc420_only: bool,
    ) -> Self {
        Self::with_options_and_dib(state, event_tx, avc420_only, None)
    }

    pub fn with_options_and_dib(
        state: Arc<EgfxState>,
        event_tx: Option<crossbeam_channel::Sender<RdpEvent>>,
        avc420_only: bool,
        shared_dib: Option<Arc<SharedDibBuffer>>,
    ) -> Self {
        let (patch_tx, patch_rx) = crossbeam_channel::bounded(8);
        Self {
            state,
            event_tx,
            patch_tx,
            patch_rx,
            avc420_only,
            shared_dib,
        }
    }

    fn checkout_patch_buf(&self, min_len: usize) -> Vec<u8> {
        let mut buf = self.patch_rx.try_recv().unwrap_or_default();
        buf.clear();
        if buf.capacity() < min_len {
            buf.reserve(min_len - buf.capacity());
        }
        buf
    }
}

impl GraphicsPipelineHandler for ClientEgfxHandler {
    fn capabilities(&self) -> Vec<CapabilitySet> {
        if self.avc420_only {
            vec![
                CapabilitySet::V8_1 {
                    flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
                },
                CapabilitySet::V8 {
                    flags: CapabilitiesV8Flags::SMALL_CACHE,
                },
            ]
        } else {
            vec![
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_5 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_4 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_3 {
                    flags: CapabilitiesV103Flags::empty(),
                },
                CapabilitySet::V10_2 {
                    flags: CapabilitiesV10Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_1,
                CapabilitySet::V10 {
                    flags: CapabilitiesV10Flags::SMALL_CACHE,
                },
                CapabilitySet::V8_1 {
                    flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
                },
                CapabilitySet::V8 {
                    flags: CapabilitiesV8Flags::SMALL_CACHE,
                },
            ]
        }
    }

    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        self.state.active.store(true, Ordering::Relaxed);
        let (avc420, avc444) = capability_avc_flags(caps);
        info!(?caps, avc420, avc444, "EGFX capabilities confirmed by server");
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
        self.state.record_bitmap_update(update.codec_id);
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

    fn on_gpu_surface(&mut self, _surface_id: u16, frame: GpuTextureFrame) -> bool {
        if !self.state.is_gpu_zero_copy() {
            return false;
        }
        let Some(tx) = &self.event_tx else {
            return false;
        };
        let texture = match frame.release_guard {
            Some(guard) => {
                D3d11TextureHandle::with_guard(frame.texture_ptr as *mut std::ffi::c_void, guard)
            }
            None => D3d11TextureHandle::from_raw_addr(frame.texture_ptr),
        };
        let Some(texture) = texture else {
            return false;
        };
        let _ = tx.send(RdpEvent::Frame(FrameSurface::D3d11Texture {
            width: frame.width,
            height: frame.height,
            subresource_index: frame.subresource_index,
            texture,
        }));
        true
    }

    fn wants_gpu_avc444(&self) -> bool {
        self.event_tx.is_some() && !self.avc420_only
    }

    fn on_gpu_avc444(&mut self, update: GpuAvc444Update) -> bool {
        let Some(tx) = &self.event_tx else {
            return false;
        };
        if update.output_w == 0 || update.output_h == 0 {
            return false;
        }
        let convert_view = |view: Option<(GpuTextureFrame, Vec<ExclusiveRectangle>)>| -> Option<(
            D3d11TextureHandle,
            u32,
            u32,
            u32,
            Vec<DirtyRect>,
        )> {
            let (frame, rects) = view?;
            let texture = match frame.release_guard {
                Some(guard) => {
                    D3d11TextureHandle::with_guard(frame.texture_ptr as *mut std::ffi::c_void, guard)
                }
                None => D3d11TextureHandle::from_raw_addr(frame.texture_ptr),
            }?;
            let dirty_rects: Vec<DirtyRect> = rects
                .iter()
                .filter_map(|r| {
                    let x = u32::from(r.left);
                    let y = u32::from(r.top);
                    let w = u32::from(r.right.saturating_sub(r.left));
                    let h = u32::from(r.bottom.saturating_sub(r.top));
                    let d = DirtyRect::new(x, y, w, h).clamp(update.output_w, update.output_h);
                    (!d.is_empty()).then_some(d)
                })
                .collect();
            Some((
                texture,
                frame.subresource_index,
                frame.width,
                frame.height,
                dirty_rects,
            ))
        };

        let main = convert_view(update.main);
        let aux = convert_view(update.aux);
        if main.is_none() && aux.is_none() {
            return false;
        }

        self.state.set_gpu_zero_copy(true);
        let codec = match update.layout {
            Avc444Layout::V1 => Codec1Type::Avc444,
            Avc444Layout::V2 => Codec1Type::Avc444v2,
        };
        self.state.record_bitmap_update(codec);

        let layout = match update.layout {
            Avc444Layout::V1 => Avc444LayoutKind::V1,
            Avc444Layout::V2 => Avc444LayoutKind::V2,
        };
        let _ = tx.send(RdpEvent::Frame(FrameSurface::D3d11Avc444 {
            width: update.output_w,
            height: update.output_h,
            layout,
            main,
            aux,
        }));
        true
    }

    fn write_bgra_patches_direct(
        &mut self,
        _surface_id: u16,
        output_w: u32,
        output_h: u32,
        frame: &Yuv444Frame,
        rects: &[ExclusiveRectangle],
    ) -> bool {
        let Some(tx) = &self.event_tx else {
            return false;
        };
        let Some(shared_dib) = &self.shared_dib else {
            return false;
        };
        if rects.is_empty() || output_w == 0 || output_h == 0 {
            return false;
        }

        let curr_dirty_rects: Vec<DirtyRect> = rects
            .iter()
            .filter_map(|rect| {
                let x = u32::from(rect.left);
                let y = u32::from(rect.top);
                let w = u32::from(rect.right.saturating_sub(rect.left));
                let h = u32::from(rect.bottom.saturating_sub(rect.top));
                let d = DirtyRect::new(x, y, w, h).clamp(output_w, output_h);
                (!d.is_empty()).then_some(d)
            })
            .collect();
        if curr_dirty_rects.is_empty() {
            return true;
        }

        let (lock, cvar) = &**shared_dib;
        let (back_slot, front_slot, generation, taken_prev_dirty, pending_back) = {
            let Ok(mut state) = lock.lock() else {
                return false;
            };
            while state.writer_active {
                let Ok(next) = cvar.wait(state) else {
                    return false;
                };
                state = next;
            }
            let back_idx = state.back_idx();
            let front_idx = state.front_idx & 1;
            let back_slot = state.slots[back_idx];
            let front_slot = state.slots[front_idx];
            let row_bytes = (output_w as usize).saturating_mul(4);
            if !back_slot.is_valid()
                || !front_slot.is_valid()
                || back_slot.dimensions() != (output_w, output_h)
                || front_slot.dimensions() != (output_w, output_h)
                || back_slot.stride < row_bytes
                || front_slot.stride < row_bytes
            {
                return false;
            }
            state.writer_active = true;
            let taken = std::mem::take(&mut state.prev_front_dirty);
            let pending = state.pending_back_dirty.clone();
            (back_slot, front_slot, state.generation, taken, pending)
        };

        let write_ok = (|| -> bool {
            let Some(back_slice) = (unsafe { back_slot.as_mut_slice() }) else {
                return false;
            };
            let Some(front_slice) = (unsafe { front_slot.as_slice() }) else {
                return false;
            };

            let mut catchup = subtract_dirty_rects(&taken_prev_dirty, &curr_dirty_rects);
            if !pending_back.is_empty() && !catchup.is_empty() {
                catchup = subtract_dirty_rects(&catchup, &pending_back);
            }
            for r in &catchup {
                let c = r.clamp(output_w, output_h);
                if c.is_empty() {
                    continue;
                }
                let copy_bytes = (c.width as usize) * 4;
                if c.x == 0 && c.width == output_w && back_slot.stride == front_slot.stride {
                    let off = (c.y as usize) * back_slot.stride;
                    let total = (c.height as usize) * back_slot.stride;
                    if off + total <= back_slice.len() && off + total <= front_slice.len() {
                        back_slice[off..off + total]
                            .copy_from_slice(&front_slice[off..off + total]);
                    }
                } else {
                    for row in c.y..(c.y + c.height) {
                        let s_off = (row as usize) * front_slot.stride + (c.x as usize) * 4;
                        let d_off = (row as usize) * back_slot.stride + (c.x as usize) * 4;
                        if s_off + copy_bytes <= front_slice.len()
                            && d_off + copy_bytes <= back_slice.len()
                        {
                            back_slice[d_off..d_off + copy_bytes]
                                .copy_from_slice(&front_slice[s_off..s_off + copy_bytes]);
                        }
                    }
                }
            }

            for dirty in &curr_dirty_rects {
                let start_off = (dirty.y as usize) * back_slot.stride + (dirty.x as usize) * 4;
                if start_off >= back_slice.len() {
                    return false;
                }
                let clamped_rect = ExclusiveRectangle {
                    left: dirty.x as u16,
                    top: dirty.y as u16,
                    right: (dirty.x + dirty.width) as u16,
                    bottom: (dirty.y + dirty.height) as u16,
                };
                if !frame.to_bgra_into_strided(
                    &clamped_rect,
                    &mut back_slice[start_off..],
                    back_slot.stride,
                ) {
                    return false;
                }
            }
            true
        })();

        {
            if let Ok(mut state) = lock.lock() {
                if state.generation == generation {
                    if write_ok {
                        push_and_cap_dirty_rects(
                            &mut state.pending_back_dirty,
                            &curr_dirty_rects,
                            64,
                        );
                    } else {
                        push_and_cap_dirty_rects(
                            &mut state.prev_front_dirty,
                            &taken_prev_dirty,
                            64,
                        );
                    }
                }
                state.writer_active = false;
                cvar.notify_all();
            }
        }

        if !write_ok {
            return false;
        }

        self.state.record_bitmap_update(Codec1Type::Avc444);
        let _ = tx.send(RdpEvent::Frame(FrameSurface::DibDirty {
            width: output_w,
            height: output_h,
            dirty_rects: curr_dirty_rects,
        }));
        true
    }

    fn wants_bgra_patches(&self) -> bool {
        self.event_tx.is_some()
    }

    fn take_bgra_patch_buffer(&mut self, needed_bytes: usize) -> Vec<u8> {
        self.checkout_patch_buf(needed_bytes)
    }

    fn on_bgra_patches(
        &mut self,
        _surface_id: u16,
        output_w: u32,
        output_h: u32,
        patches: Vec<(ExclusiveRectangle, Vec<u8>)>,
    ) -> bool {
        let Some(tx) = &self.event_tx else {
            return false;
        };
        if patches.is_empty() || output_w == 0 || output_h == 0 {
            return false;
        }
        self.state.record_bitmap_update(Codec1Type::Avc444);

        let mut bgra_patches = Vec::with_capacity(patches.len());
        for (rect, bytes) in patches {
            let x = u32::from(rect.left);
            let y = u32::from(rect.top);
            let w = u32::from(rect.right.saturating_sub(rect.left));
            let h = u32::from(rect.bottom.saturating_sub(rect.top));
            let dirty = DirtyRect::new(x, y, w, h).clamp(output_w, output_h);
            if dirty.is_empty() {
                let _ = self.patch_tx.try_send(bytes);
                continue;
            }
            let stride = w.saturating_mul(4);
            let needed = (stride as usize).saturating_mul(dirty.height as usize);
            if bytes.len() < needed {
                let _ = self.patch_tx.try_send(bytes);
                continue;
            }
            bgra_patches.push(BgraPatch {
                rect: dirty,
                stride,
                data: FrameBytes::pooled(bytes, needed, self.patch_tx.clone()),
            });
        }
        if bgra_patches.is_empty() {
            return true;
        }
        let _ = tx.send(RdpEvent::Frame(FrameSurface::BgraPatches {
            width: output_w,
            height: output_h,
            patches: bgra_patches,
        }));
        true
    }
}

/// Creates a primary H.264 decoder and optional per-surface factory, updating `state` telemetry.
pub fn create_egfx_decoder_and_factory(
    state: &Arc<EgfxState>,
    d3d11_device: Option<D3d11DeviceHandle>,
    enable_h264: bool,
) -> (Option<Box<dyn H264Decoder>>, Option<DecoderFactory>) {
    if !enable_h264 {
        state.set_decoder_kind(DECODER_KIND_NONE);
        return (None, None);
    }

    let dev_ptr = d3d11_device.as_ref().map(|d| d.as_ptr());
    let (h264_decoder, kind) = create_egfx_h264_decoder_with_kind(dev_ptr);
    state.set_decoder_kind(kind);

    #[cfg(windows)]
    let factory: Option<DecoderFactory> = {
        let factory_state = Arc::clone(state);
        let factory_dev = d3d11_device;
        Some(Box::new(move || {
            let ptr = factory_dev.as_ref().map(|d| d.as_ptr());
            let (dec, kind) = create_egfx_h264_decoder_with_kind(ptr);
            if dec.is_some() {
                factory_state.set_decoder_kind(kind);
            }
            dec
        }))
    };

    #[cfg(not(windows))]
    let factory: Option<DecoderFactory> = None;

    (h264_decoder, factory)
}

/// Builds a configured [`GraphicsPipelineClient`] with optional D3D11VA zero-copy GPU output.
pub fn build_egfx_client(state: Arc<EgfxState>, enable_h264: bool) -> GraphicsPipelineClient {
    build_egfx_client_with_gpu(state, enable_h264, None, None)
}

/// Builds a configured [`GraphicsPipelineClient`] with optional shared `ID3D11Device` for
/// D3D11VA zero-copy decoding and `event_tx` for direct `FrameSurface::D3d11Texture` emission.
pub fn build_egfx_client_with_gpu(
    state: Arc<EgfxState>,
    enable_h264: bool,
    d3d11_device: Option<D3d11DeviceHandle>,
    event_tx: Option<crossbeam_channel::Sender<RdpEvent>>,
) -> GraphicsPipelineClient {
    let avc420_only = std::env::var_os("RDP_AVC420_ONLY").is_some_and(|v| v == "1");
    build_egfx_client_with_options(state, enable_h264, d3d11_device, event_tx, avc420_only)
}

/// Builds a configured [`GraphicsPipelineClient`] with optional D3D11VA zero-copy GPU output,
/// `event_tx`, and `avc420_only` capability advertisement (skipping AVC444 synthesis for pure
/// D3D11VA zero-copy AVC420 decoding).
pub fn build_egfx_client_with_options(
    state: Arc<EgfxState>,
    enable_h264: bool,
    d3d11_device: Option<D3d11DeviceHandle>,
    event_tx: Option<crossbeam_channel::Sender<RdpEvent>>,
    avc420_only: bool,
) -> GraphicsPipelineClient {
    build_egfx_client_with_dib(state, enable_h264, d3d11_device, event_tx, avc420_only, None)
}

/// Builds a configured [`GraphicsPipelineClient`] with optional D3D11VA zero-copy GPU output,
/// `event_tx`, `avc420_only` negotiation, and an optional shared CPU `CreateDIBSection` buffer
/// for direct strided AVC444 writes.
pub fn build_egfx_client_with_dib(
    state: Arc<EgfxState>,
    enable_h264: bool,
    d3d11_device: Option<D3d11DeviceHandle>,
    event_tx: Option<crossbeam_channel::Sender<RdpEvent>>,
    avc420_only: bool,
    shared_dib: Option<Arc<SharedDibBuffer>>,
) -> GraphicsPipelineClient {
    let handler = Box::new(ClientEgfxHandler::with_options_and_dib(
        Arc::clone(&state),
        event_tx,
        avc420_only,
        shared_dib,
    ));
    let (h264_decoder, factory) = create_egfx_decoder_and_factory(&state, d3d11_device, enable_h264);
    let mut client = GraphicsPipelineClient::new(handler, h264_decoder);
    if let Some(factory) = factory {
        client = client.with_h264_decoder_factory(factory);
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
        #[cfg(windows)]
        assert_eq!(state.decoder_name(), "FFmpeg");
        let _sw = build_egfx_client(Arc::clone(&state), false);
        assert_eq!(state.decoder_name(), "None");

        state.active.store(true, Ordering::Relaxed);
        state.output_width.store(1920, Ordering::Relaxed);
        state.output_height.store(1080, Ordering::Relaxed);
        state.reset();
        assert!(!state.is_active());
        assert_eq!(state.output_dimensions(), (0, 0));
    }

    #[test]
    fn egfx_state_tracks_codec_stats() {
        let state = EgfxState::new();
        let mut handler = ClientEgfxHandler::new(Arc::clone(&state));
        handler.on_capabilities_confirmed(&CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::empty(),
        });
        assert!(state.is_active());

        state.record_bitmap_update(Codec1Type::ClearCodec);
        assert_eq!(state.bitmap_updates(), 1);
        assert_eq!(state.h264_updates(), 0);
        assert_eq!(state.last_codec_name(), "ClearCodec");

        state.record_bitmap_update(Codec1Type::Avc420);
        assert_eq!(state.bitmap_updates(), 2);
        assert_eq!(state.h264_updates(), 1);
        assert_eq!(state.last_codec_name(), "AVC420");
    }

    #[test]
    fn avc420_only_option_advertises_v8_1_without_avc444() {
        let state = EgfxState::new();
        let avc420_handler = ClientEgfxHandler::with_options(Arc::clone(&state), None, true);
        let caps = avc420_handler.capabilities();
        assert_eq!(caps.len(), 2);
        let (avc420, avc444) = capability_avc_flags(&caps[0]);
        assert!(avc420);
        assert!(!avc444);

        let full_handler = ClientEgfxHandler::with_options(state, None, false);
        assert!(full_handler.capabilities().len() > 2);
    }

    #[test]
    fn direct_write_failure_restores_prev_front_dirty() {
        use rdp_core::{DibSlotDesc, SharedDibState};
        use std::sync::{Condvar, Mutex};

        let mut slot0_buf = vec![0u8; 16 * 16 * 4];
        let mut slot1_buf = vec![0u8; 16 * 16 * 4];
        let shared = Arc::new((
            Mutex::new(SharedDibState {
                slots: [
                    DibSlotDesc {
                        ptr: slot0_buf.as_mut_ptr() as usize,
                        byte_len: slot0_buf.len(),
                        width: 16,
                        height: 16,
                        stride: 16 * 4,
                    },
                    DibSlotDesc {
                        ptr: slot1_buf.as_mut_ptr() as usize,
                        byte_len: slot1_buf.len(),
                        width: 16,
                        height: 16,
                        stride: 16 * 4,
                    },
                ],
                prev_front_dirty: vec![DirtyRect::new(2, 2, 4, 4)],
                ..Default::default()
            }),
            Condvar::new(),
        ));

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut handler = ClientEgfxHandler::with_options_and_dib(
            EgfxState::new(),
            Some(tx),
            false,
            Some(Arc::clone(&shared)),
        );
        // Frame smaller than rect (8x8 vs 16x16 rect at (8,8..16,16)) -> to_bgra_into_strided returns false.
        let small_frame = Yuv444Frame::new(8, 8);
        let ok = handler.write_bgra_patches_direct(
            0,
            16,
            16,
            &small_frame,
            &[ExclusiveRectangle {
                left: 8,
                top: 8,
                right: 16,
                bottom: 16,
            }],
        );
        assert!(!ok);
        let (lock, _) = &*shared;
        let state = lock.lock().unwrap();
        assert!(!state.writer_active);
        assert_eq!(state.prev_front_dirty, vec![DirtyRect::new(2, 2, 4, 4)]);
    }
}
