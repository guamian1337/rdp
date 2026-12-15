//! Independent Win32 child HWND presenter (`ViewportPresenter` implementation).
//!
//! Supports D3D11 (preferring iGPU, zero-copy `D3d11Texture` + NV12 + BGRA dirty-rect)
//! with seamless runtime fallback to pure-CPU GDI presentation.

pub mod coords;
pub mod cpu_presenter;
pub mod d3d11_presenter;
pub mod device;
pub mod hwnd_host;
pub mod nv12;

use std::sync::{Arc, Mutex};
use std::time::Instant;

use tracing::{info, warn};

pub use coords::{DestRect, compute_dest_rect, map_client_to_remote};
pub use cpu_presenter::CpuPresenter;
pub use d3d11_presenter::D3d11Presenter;
pub use device::{SharedD3d11Device, enumerate_adapters};
pub use hwnd_host::HwndHost;
pub use nv12::nv12_to_bgra;
pub use rdp_core::{
    ActiveRenderBackend, CoreError, CoreResult, D3d11DeviceHandle, D3d11DeviceProvider,
    FrameBytes, FrameSurface, GpuAdapterInfo, GpuDeviceConfig, InputCallback, InputEvent,
    KeyboardCaptureMode, PointerUpdate, PresentStats, RawHwnd, RenderBackend, ScaleMode,
    SharedDibBuffer, ViewportPresenter, ViewportRect,
};

struct CpuRenderState {
    cpu: CpuPresenter,
    scale_mode: ScaleMode,
    viewport_width: u32,
    viewport_height: u32,
}

/// Production Win32 child-HWND viewport presenter with single shared `ID3D11Device`
/// (preferring integrated GPU) and automatic seamless pure-CPU GDI fallback.
pub struct Win32ViewportPresenter {
    config: GpuDeviceConfig,
    active_backend: ActiveRenderBackend,
    shared_device: Option<SharedD3d11Device>,
    parent_hwnd: Option<RawHwnd>,
    last_rect: ViewportRect,
    last_visible: bool,
    dirty_while_hidden: bool,
    pending_host_recreate: bool,
    host: Option<HwndHost>,
    d3d11: Option<D3d11Presenter>,
    cpu_state: Arc<Mutex<CpuRenderState>>,
    last_surface: Option<FrameSurface>,
    scale_mode: ScaleMode,
    keyboard_capture_mode: KeyboardCaptureMode,
    remote_resolution: (u32, u32),
    input_callback: Option<InputCallback>,
    dropped_frames: u64,
}

impl Win32ViewportPresenter {
    /// Creates a new presenter using `config`.
    ///
    /// When `config.backend == RenderBackend::AutoD3d11`, eagerly initializes the single
    /// shared `ID3D11Device` so `device_handle()` is immediately available for D3D11VA
    /// decoders. If D3D11 initialization fails, seamlessly falls back to `ActiveRenderBackend::Cpu`.
    pub fn new(config: GpuDeviceConfig) -> Self {
        Self::new_with_shared_device(config, None)
    }

    /// Creates a new presenter using `config` and an optional pre-existing `SharedD3d11Device`
    /// so multiple RDP sessions can share a single `ID3D11Device`.
    pub fn new_with_shared_device(
        config: GpuDeviceConfig,
        shared: Option<SharedD3d11Device>,
    ) -> Self {
        let (shared_device, active_backend) = match config.backend {
            RenderBackend::ForceCpu => (None, ActiveRenderBackend::Cpu),
            RenderBackend::AutoD3d11 => match shared {
                Some(dev) => (Some(dev), ActiveRenderBackend::D3d11),
                None => match SharedD3d11Device::create(&config) {
                    Ok(dev) => (Some(dev), ActiveRenderBackend::D3d11),
                    Err(err) => {
                        warn!(
                            error = %err,
                            "D3D11 device initialization failed; falling back to pure-CPU GDI backend"
                        );
                        (None, ActiveRenderBackend::Cpu)
                    }
                },
            },
        };

        Self {
            config,
            active_backend,
            shared_device,
            parent_hwnd: None,
            last_rect: ViewportRect::default(),
            last_visible: true,
            dirty_while_hidden: false,
            pending_host_recreate: false,
            host: None,
            d3d11: None,
            cpu_state: Arc::new(Mutex::new(CpuRenderState {
                cpu: CpuPresenter::new(),
                scale_mode: ScaleMode::Fit,
                viewport_width: 0,
                viewport_height: 0,
            })),
            last_surface: None,
            scale_mode: ScaleMode::Fit,
            keyboard_capture_mode: KeyboardCaptureMode::RawInput,
            remote_resolution: (0, 0),
            input_callback: None,
            dropped_frames: 0,
        }
    }

    /// Returns the current device configuration.
    #[inline]
    pub fn config(&self) -> &GpuDeviceConfig {
        &self.config
    }

    /// Updates the keyboard capture strategy for the Win32 child viewport HWND.
    pub fn set_keyboard_capture_mode(&mut self, mode: KeyboardCaptureMode) {
        self.keyboard_capture_mode = mode;
        if let Some(host) = &self.host {
            host.set_keyboard_capture_mode(mode);
        }
    }

    /// Returns the currently active presentation backend.
    #[inline]
    pub fn active_backend(&self) -> ActiveRenderBackend {
        self.active_backend
    }

    /// Returns a clone of the underlying `SharedD3d11Device` when D3D11 is active.
    #[inline]
    pub fn shared_device(&self) -> Option<SharedD3d11Device> {
        if self.active_backend == ActiveRenderBackend::D3d11 {
            self.shared_device.clone()
        } else {
            None
        }
    }

    /// Updates the native Win32 hardware cursor on the attached child viewport `HWND`.
    pub fn set_pointer(&mut self, update: PointerUpdate) {
        if let Some(host) = &self.host {
            host.set_pointer(update);
        }
    }

    fn init_d3d11_presenter_for_host(&mut self) {
        #[cfg(windows)]
        {
            let (Some(shared), Some(host)) = (&self.shared_device, &self.host) else {
                return;
            };
            let (w, h) = host.viewport_size();
            match D3d11Presenter::new(shared, host.hwnd(), w, h) {
                Ok(p) => {
                    self.d3d11 = Some(p);
                    self.active_backend = ActiveRenderBackend::D3d11;
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "D3D11Presenter initialization failed; falling back to pure-CPU GDI backend"
                    );
                    self.d3d11 = None;
                    self.shared_device = None;
                    self.active_backend = ActiveRenderBackend::Cpu;
                }
            }
        }
    }

    #[inline]
    fn is_cpu_backed_surface(surface: &FrameSurface) -> bool {
        matches!(
            surface,
            FrameSurface::BgraDirty { .. }
                | FrameSurface::BgraPatches { .. }
                | FrameSurface::Nv12 { .. }
        )
    }

    /// Returns the shared double-DIB descriptor for lock-free CPU AVC444 writes.
    pub fn shared_dib(&self) -> Arc<SharedDibBuffer> {
        self.cpu_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cpu
            .shared_dib()
    }

    fn full_cpu_surface(&self) -> Option<FrameSurface> {
        let guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = guard.cpu.dimensions();
        let fb = guard.cpu.framebuffer();
        if w == 0 || h == 0 || fb.is_empty() {
            return None;
        }
        Some(FrameSurface::BgraDirty {
            width: w,
            height: h,
            stride: w * 4,
            data: FrameBytes::from(fb.to_vec()),
            dirty_rects: Vec::new(),
        })
    }

    #[cfg(windows)]
    fn sync_host_paint_callback(&self) {
        let Some(host) = &self.host else {
            return;
        };
        if self.active_backend == ActiveRenderBackend::Cpu {
            let cpu_state = Arc::clone(&self.cpu_state);
            host.set_paint_callback(Some(Arc::new(move |hdc, rc_paint| {
                let mut guard = cpu_state.lock().unwrap_or_else(|e| e.into_inner());
                let w = guard.viewport_width;
                let h = guard.viewport_height;
                let mode = guard.scale_mode;
                guard.cpu.paint_hwnd_rect(hdc, w, h, rc_paint, mode);
            })));
        } else {
            host.set_paint_callback(None);
        }
    }

    #[cfg(not(windows))]
    fn sync_host_paint_callback(&self) {}

    /// Presents a batch of `FrameSurface`s, coalescing CPU GDI `BitBlt` + `GdiFlush()` into
    /// a single pass when the CPU backend is active.
    pub fn present_batch(&mut self, surfaces: &[FrameSurface]) -> CoreResult<PresentStats> {
        let start = Instant::now();
        if surfaces.is_empty() {
            return Ok(PresentStats {
                backend: self.active_backend,
                frame_width: self.remote_resolution.0,
                frame_height: self.remote_resolution.1,
                dirty_rect_count: 0,
                present_time_us: 0,
                dropped_frames: self.dropped_frames,
                fallback_occurred: false,
            });
        }

        let mut last_dims = (0u32, 0u32);
        for surface in surfaces {
            let (fw, fh) = surface.dimensions();
            if fw > 0 && fh > 0 {
                last_dims = (fw, fh);
                if self.remote_resolution != last_dims {
                    self.set_remote_resolution(fw, fh);
                }
            }
            if !matches!(
                surface,
                FrameSurface::D3d11Texture { .. } | FrameSurface::D3d11Avc444 { .. }
            ) {
                self.last_surface = Some(surface.clone());
            }
        }
        let (frame_width, frame_height) = last_dims;

        if !self.last_visible {
            self.dirty_while_hidden = true;
            if self.active_backend == ActiveRenderBackend::D3d11 {
                if let Some(d3d11) = &mut self.d3d11 {
                    let _ = d3d11.update_hidden_batch(surfaces);
                }
            } else {
                let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
                for surface in surfaces {
                    if Self::is_cpu_backed_surface(surface) {
                        let _ = guard.cpu.update_framebuffer(surface);
                    }
                }
            }
            return Ok(PresentStats {
                backend: self.active_backend,
                frame_width,
                frame_height,
                dirty_rect_count: 0,
                present_time_us: start.elapsed().as_micros() as u64,
                dropped_frames: self.dropped_frames,
                fallback_occurred: false,
            });
        }
        self.dirty_while_hidden = false;

        if self.pending_host_recreate && self.host.is_none() {
            let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
            for surface in surfaces {
                if Self::is_cpu_backed_surface(surface) {
                    let _ = guard.cpu.update_framebuffer(surface);
                }
            }
            return Ok(PresentStats {
                backend: self.active_backend,
                frame_width,
                frame_height,
                dirty_rect_count: 0,
                present_time_us: start.elapsed().as_micros() as u64,
                dropped_frames: self.dropped_frames,
                fallback_occurred: false,
            });
        }

        if self.host.is_none() {
            return Err(CoreError::NotAttached);
        }

        let mut fallback_occurred = false;
        let cpu_start_idx = 0usize;

        if self.active_backend == ActiveRenderBackend::D3d11 {
            if let Some(d3d11) = &mut self.d3d11 {
                match d3d11.present_batch(surfaces, self.scale_mode) {
                    Ok(total_dirty) => {
                        return Ok(PresentStats {
                            backend: ActiveRenderBackend::D3d11,
                            frame_width,
                            frame_height,
                            dirty_rect_count: total_dirty,
                            present_time_us: start.elapsed().as_micros() as u64,
                            dropped_frames: self.dropped_frames,
                            fallback_occurred: false,
                        });
                    }
                    Err(CoreError::DeviceLost(reason)) | Err(CoreError::RenderBackend(reason)) => {
                        self.trigger_cpu_fallback(&reason);
                        fallback_occurred = true;
                    }
                    Err(err) => {
                        self.dropped_frames += 1;
                        return Err(err);
                    }
                }
            } else {
                self.trigger_cpu_fallback("D3D11Presenter missing while D3D11 backend active");
                fallback_occurred = true;
            }
        }

        let remaining = &surfaces[cpu_start_idx..];
        let cpu_res = {
            let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(windows)]
            {
                if let Some(host) = &self.host {
                    let (vp_w, vp_h) = host.viewport_size();
                    guard.viewport_width = vp_w;
                    guard.viewport_height = vp_h;
                    guard.cpu.present_batch_to_hwnd(
                        host.hwnd(),
                        vp_w,
                        vp_h,
                        remaining,
                        self.scale_mode,
                    )
                } else {
                    let cpu_only: Vec<FrameSurface> = remaining
                        .iter()
                        .filter(|s| Self::is_cpu_backed_surface(s))
                        .cloned()
                        .collect();
                    guard.cpu.update_framebuffer_batch(&cpu_only)
                }
            }
            #[cfg(not(windows))]
            {
                let cpu_only: Vec<FrameSurface> = remaining
                    .iter()
                    .filter(|s| Self::is_cpu_backed_surface(s))
                    .cloned()
                    .collect();
                guard.cpu.update_framebuffer_batch(&cpu_only)
            }
        };

        match cpu_res {
            Ok(dirty_rect_count) => Ok(PresentStats {
                backend: ActiveRenderBackend::Cpu,
                frame_width,
                frame_height,
                dirty_rect_count,
                present_time_us: start.elapsed().as_micros() as u64,
                dropped_frames: self.dropped_frames,
                fallback_occurred,
            }),
            Err(err) => {
                self.dropped_frames += 1;
                Err(err)
            }
        }
    }

    fn redraw_d3d11(&mut self) {
        let res = match &mut self.d3d11 {
            Some(d3d11) => d3d11.redraw(self.scale_mode),
            None => return,
        };
        if let Err(err) = res {
            match err {
                CoreError::DeviceLost(msg) => {
                    self.trigger_cpu_fallback(&msg);
                }
                other => {
                    warn!(error = %other, "D3D11 redraw failed");
                }
            }
        }
    }

    fn trigger_cpu_fallback(&mut self, reason: &str) {
        warn!(reason, "Switching viewport presenter to pure-CPU GDI fallback");
        self.d3d11 = None;
        self.shared_device = None;
        self.active_backend = ActiveRenderBackend::Cpu;
        self.recreate_host_if_attached();
    }

    /// Recreates the child `HwndHost` so GDI presentation never shares an `HWND` that was
    /// previously bound to a DXGI flip-model swapchain (and vice-versa).
    ///
    /// If called from a non-creator worker thread (e.g. `frame_thread` during `trigger_cpu_fallback`),
    /// drops the old host (posting `WM_DESTROY_HOST` to the UI thread) and defers creation of the
    /// replacement `HwndHost` until the next `set_bounds` or `set_visible` on the UI thread.
    fn recreate_host_if_attached(&mut self) {
        let Some(parent) = self.parent_hwnd else {
            return;
        };
        if let Some(host) = &self.host {
            if !host.is_on_creator_thread() {
                self.d3d11 = None;
                self.host = None;
                self.pending_host_recreate = true;
                return;
            }
        } else if !self.pending_host_recreate {
            return;
        }
        self.d3d11 = None;
        self.host = None;
        self.pending_host_recreate = false;
        match HwndHost::create(
            parent,
            self.last_rect,
            self.scale_mode,
            self.remote_resolution.0,
            self.remote_resolution.1,
            self.input_callback.clone(),
        ) {
            Ok(host) => {
                host.set_keyboard_capture_mode(self.keyboard_capture_mode);
        let _ = host.set_visible(self.last_visible);
                self.host = Some(host);
                self.sync_host_paint_callback();
            }
            Err(err) => {
                warn!(error = %err, "Failed to recreate child HwndHost on backend switch");
            }
        }
    }

    fn ensure_host_recreated(&mut self) {
        if !self.pending_host_recreate {
            return;
        }
        let Some(parent) = self.parent_hwnd else {
            self.pending_host_recreate = false;
            return;
        };
        match HwndHost::create(
            parent,
            self.last_rect,
            self.scale_mode,
            self.remote_resolution.0,
            self.remote_resolution.1,
            self.input_callback.clone(),
        ) {
            Ok(host) => {
                host.set_keyboard_capture_mode(self.keyboard_capture_mode);
        let _ = host.set_visible(self.last_visible);
                self.host = Some(host);
                self.pending_host_recreate = false;
                if self.active_backend == ActiveRenderBackend::D3d11 && self.shared_device.is_some()
                {
                    self.init_d3d11_presenter_for_host();
                }
                self.sync_host_paint_callback();
            }
            Err(err) => {
                warn!(error = %err, "Failed to recreate deferred child HwndHost on UI thread");
            }
        }
    }
}

impl D3d11DeviceProvider for Win32ViewportPresenter {
    fn d3d11_device(&self) -> Option<D3d11DeviceHandle> {
        if self.active_backend == ActiveRenderBackend::D3d11 {
            self.shared_device.as_ref().and_then(|d| d.to_handle())
        } else {
            None
        }
    }

    fn active_backend(&self) -> ActiveRenderBackend {
        self.active_backend
    }
}

impl ViewportPresenter for Win32ViewportPresenter {
    fn attach(&mut self, parent_hwnd: RawHwnd, rect: ViewportRect) -> CoreResult<RawHwnd> {
        // Tear down any existing child HWND first.
        if self.host.is_some() {
            self.detach()?;
        }

        self.parent_hwnd = Some(parent_hwnd);
        self.last_rect = rect;
        self.pending_host_recreate = false;

        let host = HwndHost::create(
            parent_hwnd,
            rect,
            self.scale_mode,
            self.remote_resolution.0,
            self.remote_resolution.1,
            self.input_callback.clone(),
        )?;
        host.set_keyboard_capture_mode(self.keyboard_capture_mode);
        let _ = host.set_visible(self.last_visible);
        let raw = host.raw_hwnd();
        self.host = Some(host);

        if self.active_backend == ActiveRenderBackend::D3d11 && self.shared_device.is_some() {
            self.init_d3d11_presenter_for_host();
        }
        self.sync_host_paint_callback();
        {
            let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
            guard.viewport_width = rect.width;
            guard.viewport_height = rect.height;
            #[cfg(windows)]
            if self.active_backend == ActiveRenderBackend::Cpu {
                if let Some(h) = &self.host {
                    let (w, h_px) = h.viewport_size();
                    guard.viewport_width = w;
                    guard.viewport_height = h_px;
                    let _ = guard.cpu.redraw_to_hwnd(h.hwnd(), w, h_px, self.scale_mode);
                }
            }
        }

        Ok(raw)
    }

    fn detach(&mut self) -> CoreResult<()> {
        self.d3d11 = None;
        self.host = None;
        self.parent_hwnd = None;
        self.pending_host_recreate = false;
        Ok(())
    }

    fn child_hwnd(&self) -> Option<RawHwnd> {
        self.host.as_ref().map(|h| h.raw_hwnd())
    }

    fn set_bounds(&mut self, rect: ViewportRect) -> CoreResult<()> {
        self.last_rect = rect;
        self.ensure_host_recreated();
        let host = self.host.as_ref().ok_or(CoreError::NotAttached)?;
        host.set_bounds(rect)?;

        if let Some(d3d11) = &mut self.d3d11 {
            if let Err(err) = d3d11.resize(rect.width, rect.height) {
                match err {
                    CoreError::DeviceLost(msg) => {
                        self.trigger_cpu_fallback(&msg);
                    }
                    other => {
                        warn!(error = %other, "D3D11 swapchain resize failed");
                    }
                }
            } else {
                self.redraw_d3d11();
            }
        }
        {
            let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
            guard.viewport_width = rect.width;
            guard.viewport_height = rect.height;
        }
        #[cfg(windows)]
        if self.active_backend == ActiveRenderBackend::Cpu {
            if let Some(h) = &self.host {
                let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
                let _ = guard
                    .cpu
                    .redraw_to_hwnd(h.hwnd(), rect.width, rect.height, self.scale_mode);
            }
        }
        Ok(())
    }

    fn set_visible(&mut self, visible: bool) -> CoreResult<()> {
        self.last_visible = visible;
        self.ensure_host_recreated();
        let host = self.host.as_ref().ok_or(CoreError::NotAttached)?;
        host.set_visible(visible)?;
        if visible {
            if self.dirty_while_hidden {
                self.dirty_while_hidden = false;
                if self.active_backend == ActiveRenderBackend::D3d11 {
                    if let Some(surface) = self.full_cpu_surface().or_else(|| self.last_surface.clone())
                    {
                        let _ = self.present(surface);
                        return Ok(());
                    }
                } else if self.cpu_state.lock().unwrap_or_else(|e| e.into_inner()).cpu.framebuffer().is_empty() {
                    if let Some(surface) = self.last_surface.clone() {
                        let _ = self.present(surface);
                        return Ok(());
                    }
                }
            }
            if self.d3d11.is_some() {
                self.redraw_d3d11();
            }
            #[cfg(windows)]
            if self.active_backend == ActiveRenderBackend::Cpu {
                if let Some(host) = &self.host {
                    let (w, h) = host.viewport_size();
                    let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.viewport_width = w;
                    guard.viewport_height = h;
                    let _ = guard.cpu.redraw_to_hwnd(host.hwnd(), w, h, self.scale_mode);
                }
            }
        }
        Ok(())
    }

    fn set_remote_resolution(&mut self, width: u32, height: u32) {
        self.remote_resolution = (width, height);
        if let Some(host) = &self.host {
            host.set_remote_resolution(width, height);
        }
    }

    fn present(&mut self, surface: FrameSurface) -> CoreResult<PresentStats> {
        self.present_batch(std::slice::from_ref(&surface))
    }

    fn set_scale_mode(&mut self, mode: ScaleMode) {
        self.scale_mode = mode;
        {
            let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
            guard.scale_mode = mode;
        }
        if let Some(host) = &self.host {
            host.set_scale_mode(mode);
        }
        if self.d3d11.is_some() {
            self.redraw_d3d11();
        }
        #[cfg(windows)]
        if self.active_backend == ActiveRenderBackend::Cpu {
            if let Some(host) = &self.host {
                let (w, h) = host.viewport_size();
                let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
                guard.viewport_width = w;
                guard.viewport_height = h;
                let _ = guard.cpu.redraw_to_hwnd(host.hwnd(), w, h, self.scale_mode);
            }
        }
    }

    fn scale_mode(&self) -> ScaleMode {
        self.scale_mode
    }

    fn set_backend(&mut self, backend: RenderBackend) -> CoreResult<ActiveRenderBackend> {
        if !matches!(backend, RenderBackend::ForceCpu) {
            self.cpu_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cpu
                .invalidate_shared_dib();
        }
        self.config.backend = backend;
        match backend {
            RenderBackend::ForceCpu => {
                info!("Switching viewport presenter backend to ForceCpu");
                let was_d3d11 = self.active_backend == ActiveRenderBackend::D3d11;
                self.d3d11 = None;
                self.shared_device = None;
                self.active_backend = ActiveRenderBackend::Cpu;
                if was_d3d11 {
                    self.recreate_host_if_attached();
                } else {
                    self.sync_host_paint_callback();
                }
                {
                    let mut guard = self.cpu_state.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.cpu.framebuffer().is_empty() {
                        if let Some(surface) = self.last_surface.clone() {
                            let _ = guard.cpu.update_framebuffer(&surface);
                        }
                    }
                    #[cfg(windows)]
                    if let Some(host) = &self.host {
                        let (w, h) = host.viewport_size();
                        guard.viewport_width = w;
                        guard.viewport_height = h;
                        let _ = guard.cpu.redraw_to_hwnd(host.hwnd(), w, h, self.scale_mode);
                    }
                }
                Ok(ActiveRenderBackend::Cpu)
            }
            RenderBackend::AutoD3d11 => {
                if self.active_backend == ActiveRenderBackend::D3d11 && self.shared_device.is_some()
                {
                    if self.host.is_some() && self.d3d11.is_none() {
                        self.init_d3d11_presenter_for_host();
                    }
                    return Ok(self.active_backend);
                }

                let was_cpu = self.active_backend == ActiveRenderBackend::Cpu;
                match SharedD3d11Device::create(&self.config) {
                    Ok(dev) => {
                        self.shared_device = Some(dev);
                        self.active_backend = ActiveRenderBackend::D3d11;
                        if was_cpu {
                            self.recreate_host_if_attached();
                        }
                        if self.host.is_some() {
                            self.init_d3d11_presenter_for_host();
                            self.sync_host_paint_callback();
                            if let Some(surface) =
                                self.full_cpu_surface().or_else(|| self.last_surface.clone())
                            {
                                if let Some(d3d11) = &mut self.d3d11 {
                                    if let Err(err) = d3d11.present(&surface, self.scale_mode) {
                                        match err {
                                            CoreError::DeviceLost(reason)
                                            | CoreError::RenderBackend(reason) => {
                                                self.trigger_cpu_fallback(&reason);
                                            }
                                            other => {
                                                warn!(
                                                    error = %other,
                                                    "Failed to upload CPU framebuffer after AutoD3d11 switch"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Ok(self.active_backend)
                    }
                    Err(err) => {
                        warn!(
                            error = %err,
                            "AutoD3d11 requested but D3D11 init failed; staying on CPU backend"
                        );
                        self.d3d11 = None;
                        self.shared_device = None;
                        self.active_backend = ActiveRenderBackend::Cpu;
                        Ok(ActiveRenderBackend::Cpu)
                    }
                }
            }
        }
    }

    fn active_backend(&self) -> ActiveRenderBackend {
        self.active_backend
    }

    fn device_handle(&self) -> Option<D3d11DeviceHandle> {
        self.d3d11_device()
    }

    fn adapter_info(&self) -> Option<GpuAdapterInfo> {
        if self.active_backend == ActiveRenderBackend::D3d11 {
            self.shared_device.as_ref().map(|d| d.adapter_info().clone())
        } else {
            None
        }
    }

    fn set_input_callback(&mut self, callback: Option<InputCallback>) {
        self.input_callback = callback.clone();
        if let Some(host) = &self.host {
            host.set_input_callback(callback);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rdp_core::DirtyRect;

    use super::*;

    #[test]
    fn enumerate_dxgi_adapters_succeeds() {
        let adapters = enumerate_adapters().expect("enumerate_adapters should succeed");
        #[cfg(windows)]
        {
            assert!(
                !adapters.is_empty(),
                "Windows machine should enumerate at least one DXGI adapter"
            );
            for a in &adapters {
                println!(
                    "Adapter: {} | vendor=0x{:04x} device=0x{:04x} igpu={} sw={} vram={}MB shared={}MB",
                    a.name,
                    a.vendor_id,
                    a.device_id,
                    a.is_integrated,
                    a.is_software,
                    a.dedicated_vram_mb,
                    a.shared_system_mb
                );
            }
        }
    }

    #[test]
    fn coordinate_mapping_fit_original_stretch() {
        // Remote 1920x1080 inside 1920x1200 viewport:
        // Fit -> dst is (0, 60, 1920, 1080)
        assert_eq!(
            compute_dest_rect(1920, 1200, 1920, 1080, ScaleMode::Fit),
            DestRect::new(0, 60, 1920, 1080)
        );
        // Top letterbox bar clamps to y = 0
        assert_eq!(
            map_client_to_remote(960, 10, 1920, 1200, 1920, 1080, ScaleMode::Fit),
            (960, 0)
        );
        // Center of viewport maps to center of remote
        assert_eq!(
            map_client_to_remote(960, 600, 1920, 1200, 1920, 1080, ScaleMode::Fit),
            (960, 540)
        );
        // Bottom letterbox bar clamps to y = 1079
        assert_eq!(
            map_client_to_remote(960, 1190, 1920, 1200, 1920, 1080, ScaleMode::Fit),
            (960, 1079)
        );

        // Stretch: 960x540 viewport -> 1920x1080 remote (2x scale)
        assert_eq!(
            map_client_to_remote(480, 270, 960, 540, 1920, 1080, ScaleMode::Stretch),
            (960, 540)
        );

        // Original: 800x600 remote inside 1000x800 viewport -> centered at (100, 100)
        assert_eq!(
            compute_dest_rect(1000, 800, 800, 600, ScaleMode::Original),
            DestRect::new(100, 100, 800, 600)
        );
        assert_eq!(
            map_client_to_remote(150, 200, 1000, 800, 800, 600, ScaleMode::Original),
            (50, 100)
        );
        // Outside left/top clamps to 0
        assert_eq!(
            map_client_to_remote(20, 10, 1000, 800, 800, 600, ScaleMode::Original),
            (0, 0)
        );
    }

    #[test]
    fn nv12_to_bgra_cpu_conversion_accuracy() {
        // 4x4 frame: pure white in full-range BT.709 (Y=255, U=128, V=128)
        let y_white = vec![255u8; 4 * 4];
        let uv_neutral = vec![128u8; 4 * 2];
        let mut bgra = Vec::new();
        nv12_to_bgra(4, 4, 4, 4, &y_white, &uv_neutral, &mut bgra).unwrap();
        assert_eq!(bgra.len(), 4 * 4 * 4);
        for px in bgra.chunks_exact(4) {
            assert!(px[0] >= 253 && px[1] >= 253 && px[2] >= 253 && px[3] == 255);
        }

        // Pure black in full-range BT.709 (Y=0, U=128, V=128)
        let y_black = vec![0u8; 4 * 4];
        nv12_to_bgra(4, 4, 4, 4, &y_black, &uv_neutral, &mut bgra).unwrap();
        for px in bgra.chunks_exact(4) {
            assert_eq!(px, &[0, 0, 0, 255]);
        }
    }

    #[test]
    fn cpu_presenter_dirty_rect_updates_only_modified_region() {
        let mut cpu = CpuPresenter::new();
        // Initial 4x4 frame filled with 0x11
        let frame1 = FrameSurface::BgraDirty {
            width: 4,
            height: 4,
            stride: 16,
            data: vec![0x11u8; 4 * 4 * 4].into(),
            dirty_rects: vec![],
        };
        assert_eq!(cpu.update_framebuffer(&frame1).unwrap(), 1);
        assert!(cpu.framebuffer().iter().all(|&b| b == 0x11));

        // Update only pixel (1, 1) to 0xAA via dirty rect
        let mut data2 = vec![0x00u8; 4 * 4 * 4];
        let off = (1 * 4 + 1) * 4;
        data2[off..off + 4].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xFF]);
        let frame2 = FrameSurface::BgraDirty {
            width: 4,
            height: 4,
            stride: 16,
            data: data2.into(),
            dirty_rects: vec![DirtyRect::new(1, 1, 1, 1)],
        };
        assert_eq!(cpu.update_framebuffer(&frame2).unwrap(), 1);
        // Modified pixel updated, untouched pixels preserved!
        assert_eq!(&cpu.framebuffer()[off..off + 4], &[0xAA, 0xBB, 0xCC, 0xFF]);
        assert_eq!(&cpu.framebuffer()[0..4], &[0x11, 0x11, 0x11, 0x11]);
    }

    #[test]
    fn presenter_creation_and_runtime_backend_switch() {
        let mut presenter = Win32ViewportPresenter::new(GpuDeviceConfig::default());
        println!(
            "Initial backend: {:?}, adapter: {:?}",
            presenter.active_backend(),
            presenter.adapter_info()
        );

        if presenter.active_backend() == ActiveRenderBackend::D3d11 {
            let handle = presenter
                .device_handle()
                .expect("D3D11 backend must expose shared D3d11DeviceHandle");
            assert_ne!(handle.addr(), 0);
            assert!(presenter.d3d11_device().is_some());
        }

        // Switch to ForceCpu at runtime
        let active = presenter
            .set_backend(RenderBackend::ForceCpu)
            .expect("set_backend(ForceCpu) should succeed");
        assert_eq!(active, ActiveRenderBackend::Cpu);
        assert_eq!(presenter.active_backend(), ActiveRenderBackend::Cpu);
        assert!(presenter.device_handle().is_none());
        assert!(presenter.adapter_info().is_none());

        // Switch back to AutoD3d11
        let active_back = presenter
            .set_backend(RenderBackend::AutoD3d11)
            .expect("set_backend(AutoD3d11) should succeed");
        assert_eq!(active_back, presenter.active_backend());
    }

    #[cfg(windows)]
    #[test]
    fn end_to_end_hwnd_d3d11_and_cpu_present_smoke() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
        };
        use windows::core::w;

        let hmodule = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("RdpRenderTestParent"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                320,
                240,
                None,
                None,
                Some(hmodule.into()),
                None,
            )
        }
        .expect("CreateWindowExW test parent");

        let mut presenter = Win32ViewportPresenter::new(GpuDeviceConfig::default());
        let child = presenter
            .attach(
                RawHwnd::from_raw(parent.0 as isize),
                ViewportRect::new(0, 0, 320, 240),
            )
            .expect("attach should create child HWND");
        assert!(!child.is_null());
        assert_eq!(presenter.child_hwnd(), Some(child));

        // Present BGRA dirty-rect frame on active backend (D3D11 on GPU machine)
        let bgra = FrameSurface::BgraDirty {
            width: 64,
            height: 64,
            stride: 64 * 4,
            data: vec![0x80u8; 64 * 64 * 4].into(),
            dirty_rects: vec![DirtyRect::new(8, 8, 16, 16)],
        };
        let stats1 = presenter
            .present(bgra.clone())
            .expect("present BGRA on active backend");
        assert_eq!(stats1.frame_width, 64);
        assert_eq!(stats1.frame_height, 64);

        // Present NV12 frame on active backend (exercises HLSL NV12 shader on D3D11)
        let nv12 = FrameSurface::Nv12 {
            width: 64,
            height: 64,
            y_stride: 64,
            uv_stride: 64,
            y_plane: Arc::from(vec![180u8; 64 * 64]),
            uv_plane: Arc::from(vec![128u8; 64 * 32]),
        };
        let stats2 = presenter
            .present(nv12.clone())
            .expect("present NV12 on active backend");
        assert_eq!(stats2.frame_width, 64);

        // Resize + airspace hide/show
        presenter
            .set_bounds(ViewportRect::new(10, 10, 400, 300))
            .expect("set_bounds");
        presenter.set_visible(false).expect("hide");
        presenter.set_visible(true).expect("show");

        // Runtime switch to ForceCpu and present both BGRA + NV12
        let active = presenter
            .set_backend(RenderBackend::ForceCpu)
            .expect("switch to ForceCpu");
        assert_eq!(active, ActiveRenderBackend::Cpu);
        let stats3 = presenter.present(bgra).expect("present BGRA on CPU");
        assert_eq!(stats3.backend, ActiveRenderBackend::Cpu);
        let stats4 = presenter.present(nv12).expect("present NV12 on CPU");
        assert_eq!(stats4.backend, ActiveRenderBackend::Cpu);

        presenter.detach().expect("detach");
        assert!(presenter.child_hwnd().is_none());

        unsafe {
            let _ = DestroyWindow(parent);
        }
    }

    #[cfg(windows)]
    #[test]
    fn hwnd_host_starts_hidden_and_detects_creator_thread() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, IsWindowVisible, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
        };
        use windows::core::w;

        let hmodule = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("RdpHostVisTestParent"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                160,
                120,
                None,
                None,
                Some(hmodule.into()),
                None,
            )
        }
        .expect("CreateWindowExW test parent");

        let host = HwndHost::create(
            RawHwnd::from_raw(parent.0 as isize),
            ViewportRect::new(0, 0, 160, 120),
            ScaleMode::Fit,
            160,
            120,
            None,
        )
        .expect("HwndHost::create");

        assert!(
            unsafe { !IsWindowVisible(host.hwnd()).as_bool() },
            "HwndHost::create must not include WS_VISIBLE"
        );
        assert!(host.is_on_creator_thread());

        let host = std::sync::Arc::new(host);
        let host_bg = std::sync::Arc::clone(&host);
        let on_creator_in_worker = std::thread::spawn(move || host_bg.is_on_creator_thread())
            .join()
            .expect("worker join");
        assert!(!on_creator_in_worker);

        drop(host);
        unsafe {
            let _ = DestroyWindow(parent);
        }
    }

    #[cfg(windows)]
    #[test]
    fn dirty_while_hidden_and_clamped_empty_dirty_rects() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
        };
        use windows::core::w;

        let hmodule = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("RdpDirtyHiddenTestParent"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                160,
                120,
                None,
                None,
                Some(hmodule.into()),
                None,
            )
        }
        .expect("CreateWindowExW test parent");

        let mut presenter = Win32ViewportPresenter::new(GpuDeviceConfig::default());
        presenter
            .attach(
                RawHwnd::from_raw(parent.0 as isize),
                ViewportRect::new(0, 0, 160, 120),
            )
            .expect("attach");

        // Present an initial 8x8 frame so the upload texture exists (not recreated).
        let init_bgra = FrameSurface::BgraDirty {
            width: 8,
            height: 8,
            stride: 32,
            data: vec![0x11u8; 8 * 8 * 4].into(),
            dirty_rects: vec![],
        };
        assert_eq!(presenter.present(init_bgra).expect("present init").dirty_rect_count, 1);

        // Out-of-bounds dirty rect clamps to empty and skips draw_and_present (dirty_rect_count == 0).
        let oob_bgra = FrameSurface::BgraDirty {
            width: 8,
            height: 8,
            stride: 32,
            data: vec![0x55u8; 8 * 8 * 4].into(),
            dirty_rects: vec![DirtyRect::new(100, 100, 4, 4)],
        };
        let stats_oob = presenter.present(oob_bgra).expect("present oob");
        assert_eq!(stats_oob.dirty_rect_count, 0);

        // Hide, present two disjoint dirty rects, then show -> CPU framebuffer has both.
        presenter.set_visible(false).expect("hide");
        let mut buf1 = vec![0u8; 8 * 8 * 4];
        buf1[0..4].copy_from_slice(&[0x10, 0x20, 0x30, 0xFF]);
        presenter
            .present(FrameSurface::BgraDirty {
                width: 8,
                height: 8,
                stride: 32,
                data: buf1.into(),
                dirty_rects: vec![DirtyRect::new(0, 0, 1, 1)],
            })
            .expect("present hidden 1");

        let mut buf2 = vec![0u8; 8 * 8 * 4];
        let off2 = (2 * 8 + 3) * 4;
        buf2[off2..off2 + 4].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xFF]);
        presenter
            .present(FrameSurface::BgraDirty {
                width: 8,
                height: 8,
                stride: 32,
                data: buf2.into(),
                dirty_rects: vec![DirtyRect::new(3, 2, 1, 1)],
            })
            .expect("present hidden 2");

        if presenter.active_backend == ActiveRenderBackend::Cpu {
            let guard = presenter.cpu_state.lock().unwrap();
            assert_eq!(&guard.cpu.framebuffer()[0..4], &[0x10, 0x20, 0x30, 0xFF]);
            assert_eq!(
                &guard.cpu.framebuffer()[off2..off2 + 4],
                &[0xAA, 0xBB, 0xCC, 0xFF]
            );
        } else {
            assert!(presenter.dirty_while_hidden);
        }

        presenter.set_visible(true).expect("show");

        // Also verify CPU backend accumulates dirty rects while hidden.
        presenter.set_backend(RenderBackend::ForceCpu);
        presenter.set_visible(false).expect("hide cpu");
        let mut cpu_buf1 = vec![0u8; 8 * 8 * 4];
        cpu_buf1[0..4].copy_from_slice(&[0x10, 0x20, 0x30, 0xFF]);
        presenter
            .present(FrameSurface::BgraDirty {
                width: 8,
                height: 8,
                stride: 32,
                data: cpu_buf1.into(),
                dirty_rects: vec![DirtyRect::new(0, 0, 1, 1)],
            })
            .expect("present hidden cpu 1");
        let mut cpu_buf2 = vec![0u8; 8 * 8 * 4];
        cpu_buf2[off2..off2 + 4].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xFF]);
        presenter
            .present(FrameSurface::BgraDirty {
                width: 8,
                height: 8,
                stride: 32,
                data: cpu_buf2.into(),
                dirty_rects: vec![DirtyRect::new(3, 2, 1, 1)],
            })
            .expect("present hidden cpu 2");
        {
            let guard = presenter.cpu_state.lock().unwrap();
            assert_eq!(&guard.cpu.framebuffer()[0..4], &[0x10, 0x20, 0x30, 0xFF]);
            assert_eq!(
                &guard.cpu.framebuffer()[off2..off2 + 4],
                &[0xAA, 0xBB, 0xCC, 0xFF]
            );
        }
        presenter.set_visible(true).expect("show cpu");

        // Exercise hardware cursor updates on attached HWND
        presenter.set_pointer(PointerUpdate::Bitmap {
            width: 4,
            height: 4,
            hotspot_x: 1,
            hotspot_y: 1,
            rgba: Arc::from(vec![0xFFu8; 4 * 4 * 4]),
        });
        presenter.set_pointer(PointerUpdate::Hidden);
        presenter.set_pointer(PointerUpdate::Position { x: 10, y: 10 });
        presenter.set_pointer(PointerUpdate::Default);

        presenter.detach().expect("detach");
        unsafe {
            let _ = DestroyWindow(parent);
        }
    }

    #[test]
    fn cpu_presenter_handles_bgra_patches_and_shared_device_clone() {
        let mut cpu = CpuPresenter::new();
        let patch = rdp_core::BgraPatch {
            rect: DirtyRect::new(2, 1, 2, 2),
            stride: 8,
            data: vec![
                0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xFF, // row 1
                0x77, 0x88, 0x99, 0xFF, 0xAA, 0xBB, 0xCC, 0xFF, // row 2
            ]
            .into(),
        };
        let count = cpu
            .update_framebuffer(&FrameSurface::BgraPatches {
                width: 4,
                height: 4,
                patches: vec![patch],
            })
            .expect("update_framebuffer BgraPatches");
        assert_eq!(count, 1);
        let fb = cpu.framebuffer();
        assert_eq!(fb.len(), 4 * 4 * 4);
        assert_eq!(
            &fb[(1 * 4 + 2) * 4..(1 * 4 + 4) * 4],
            &[0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xFF]
        );
        assert_eq!(
            &fb[(2 * 4 + 2) * 4..(2 * 4 + 4) * 4],
            &[0x77, 0x88, 0x99, 0xFF, 0xAA, 0xBB, 0xCC, 0xFF]
        );
        assert_eq!(&fb[0..4], &[0, 0, 0, 0]);

        let p1 = Win32ViewportPresenter::new(GpuDeviceConfig::default());
        let shared = p1.shared_device();
        let p2 = Win32ViewportPresenter::new_with_shared_device(GpuDeviceConfig::default(), shared);
        assert_eq!(p1.active_backend(), p2.active_backend());
    }

    #[cfg(windows)]
    #[test]
    fn cpu_present_batch_and_scaled_dib_work() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
        };
        use windows::core::w;

        let hmodule = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("RdpBatchScaleTestParent"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                150,
                None,
                None,
                Some(hmodule.into()),
                None,
            )
        }
        .expect("CreateWindowExW test parent");

        let mut cfg = GpuDeviceConfig::default();
        cfg.backend = RenderBackend::ForceCpu;
        let mut presenter = Win32ViewportPresenter::new(cfg);
        presenter
            .attach(
                RawHwnd::from_raw(parent.0 as isize),
                ViewportRect::new(0, 0, 200, 150),
            )
            .expect("attach");
        presenter.set_scale_mode(ScaleMode::Stretch);

        let f1 = FrameSurface::BgraDirty {
            width: 32,
            height: 32,
            stride: 32 * 4,
            data: vec![0x22u8; 32 * 32 * 4].into(),
            dirty_rects: vec![],
        };
        let f2 = FrameSurface::BgraPatches {
            width: 32,
            height: 32,
            patches: vec![rdp_core::BgraPatch {
                rect: DirtyRect::new(4, 4, 8, 8),
                stride: 8 * 4,
                data: vec![0x88u8; 8 * 8 * 4].into(),
            }],
        };
        let stats = presenter.present_batch(&[f1, f2]).expect("present_batch");
        assert_eq!(stats.backend, ActiveRenderBackend::Cpu);
        assert_eq!(stats.dirty_rect_count, 2);

        // Incremental scaled patch (hits fast_image_resize dirty-rect crop path)
        let f3 = FrameSurface::BgraPatches {
            width: 32,
            height: 32,
            patches: vec![rdp_core::BgraPatch {
                rect: DirtyRect::new(10, 10, 4, 4),
                stride: 4 * 4,
                data: vec![0xCCu8; 4 * 4 * 4].into(),
            }],
        };
        let stats3 = presenter.present(f3).expect("present scaled incremental");
        assert_eq!(stats3.dirty_rect_count, 1);

        presenter.detach().expect("detach");
        unsafe {
            let _ = DestroyWindow(parent);
        }
    }

    #[cfg(windows)]
    #[test]
    fn d3d11_mixed_codec_batch_composes_into_single_canvas() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
        };
        use windows::core::w;

        let hmodule = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("RdpMixedCodecTestParent"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                160,
                120,
                None,
                None,
                Some(hmodule.into()),
                None,
            )
        }
        .expect("CreateWindowExW test parent");

        let mut presenter = Win32ViewportPresenter::new(GpuDeviceConfig::default());
        presenter
            .attach(
                RawHwnd::from_raw(parent.0 as isize),
                ViewportRect::new(0, 0, 160, 120),
            )
            .expect("attach");

        // Mix NV12 + BgraPatches + BgraDirty in one batch at 16x16.
        let nv12 = FrameSurface::Nv12 {
            width: 16,
            height: 16,
            y_stride: 16,
            uv_stride: 16,
            y_plane: vec![128u8; 16 * 16].into(),
            uv_plane: vec![128u8; 16 * 8].into(),
        };
        let patches = FrameSurface::BgraPatches {
            width: 16,
            height: 16,
            patches: vec![rdp_core::BgraPatch {
                rect: DirtyRect::new(2, 2, 4, 4),
                stride: 4 * 4,
                data: vec![0xAAu8; 4 * 4 * 4].into(),
            }],
        };
        let dirty = FrameSurface::BgraDirty {
            width: 16,
            height: 16,
            stride: 16 * 4,
            data: vec![0x55u8; 16 * 16 * 4].into(),
            dirty_rects: vec![DirtyRect::new(8, 8, 4, 4)],
        };

        let stats = presenter
            .present_batch(&[nv12, patches, dirty.clone()])
            .expect("present_batch mixed");
        assert!(stats.dirty_rect_count >= 3);

        // Hidden mixed batch + show triggers redraw without error.
        presenter.set_visible(false).expect("hide");
        let _ = presenter.present_batch(&[dirty]).expect("hidden mixed");
        presenter.set_visible(true).expect("show");

        presenter.detach().expect("detach");
        unsafe {
            let _ = DestroyWindow(parent);
        }
    }
}
