//! Pure-CPU Slint outer application shell and extensible module host (`rdp-ui`).
//!
//! This crate renders ONLY the outer workbench chrome using Slint's pure-CPU software
//! renderer (`renderer-software` + `backend-winit`). Remote Desktop video NEVER enters
//! Slint's render tree — instead, `WorkbenchUi` tracks the exact physical-pixel
//! `ViewportRect` and visibility (`bool`) of the viewport host container so `crates/app`
//! can position and show/hide the independent Win32 child `HWND` (`ViewportPresenter`)
//! with strict Win32 airspace safety.

pub mod hwnd;
pub mod models;

use std::cell::RefCell;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

pub use hwnd::extract_raw_hwnd;
pub use models::{
    ConnectRequest, ExtensionToolDescriptor, LogEntry, WorkbenchSettings, build_quick_connect_config,
    default_extension_tools, filter_profiles, logical_to_physical_rect,
};
pub use rdp_core::{
    ActiveRenderBackend, AppModuleId, AppProfile, CoreError, CoreResult, FrameSurfaceKind,
    GpuAdapterInfo, ModuleDescriptor, PresentStats, RawHwnd, RdpSessionConfig, RenderBackend,
    ResolutionMode, ScaleMode, SessionMetrics, SessionState, ViewportRect, default_modules,
};

slint::include_modules!();

const MAX_LOG_ENTRIES: usize = 300;

/// Descriptor for an open RDP session tab in the multi-session tab bar.
#[derive(Debug, Clone)]
pub struct SessionTabDescriptor {
    pub id: String,
    pub title: String,
    pub host_label: String,
    pub status: SessionState,
    pub active: bool,
}

struct UiInternalState {
    modules: Vec<ModuleDescriptor>,
    extension_tools: Vec<ExtensionToolDescriptor>,
    profiles: Vec<AppProfile>,
    logs: Vec<LogEntry>,
    last_viewport_rect: Option<ViewportRect>,
    last_viewport_visible: Option<bool>,
    on_connect_cb: Option<Rc<dyn Fn(RdpSessionConfig)>>,
    on_connect_with_options_cb: Option<Rc<dyn Fn(ConnectRequest)>>,
    on_custom_module_cb: Option<Rc<dyn Fn(AppModuleId)>>,
    on_module_changed_cb: Option<Rc<dyn Fn(AppModuleId, bool)>>,
    on_profiles_changed_cb: Option<Rc<dyn Fn(Vec<AppProfile>)>>,
}

impl Default for UiInternalState {
    fn default() -> Self {
        let mut default_profile = AppProfile::default_local_test();
        default_profile.name = "本地测试 (127.0.0.1)".to_string();

        Self {
            modules: default_modules(),
            extension_tools: default_extension_tools(),
            profiles: vec![default_profile],
            logs: vec![LogEntry {
                timestamp: "00:00:00".to_string(),
                level: "INFO".to_string(),
                source: "workbench".to_string(),
                message: "Slint 纯 CPU 工作台已就绪 · Win32 独立视口安全隔离已启用".to_string(),
            }],
            last_viewport_rect: None,
            last_viewport_visible: None,
            on_connect_cb: None,
            on_connect_with_options_cb: None,
            on_custom_module_cb: None,
            on_module_changed_cb: None,
            on_profiles_changed_cb: None,
        }
    }
}

/// High-level Rust controller wrapping the compiled Slint [`AppWindow`].
pub struct WorkbenchUi {
    window: AppWindow,
    state: Rc<RefCell<UiInternalState>>,
}

impl WorkbenchUi {
    /// Instantiates the Slint `AppWindow`, seeds the default local test profile
    /// (`127.0.0.1:3389`, `bgi`/`123456`) and extensible non-RDP tool slots, and wires
    /// internal page interactions (profile editor, extension filtering, log clearing).
    pub fn new() -> CoreResult<Self> {
        let window = AppWindow::new()
            .map_err(|e| CoreError::Internal(format!("failed to create Slint AppWindow: {e}")))?;

        let state = Rc::new(RefCell::new(UiInternalState::default()));
        let ui = Self { window, state };

        ui.sync_profiles_to_slint();
        ui.sync_extensions_to_slint();
        ui.sync_custom_rail_modules_to_slint();
        ui.sync_logs_to_slint();
        ui.select_profile_into_editor("local-test");
        if let Some(first_tool_id) = ui
            .state
            .borrow()
            .extension_tools
            .first()
            .map(|t| t.id.clone())
        {
            ui.select_extension_tool(&first_tool_id);
        }

        ui.wire_internal_handlers();
        Ok(ui)
    }

    /// Returns a reference to the underlying Slint `AppWindow`.
    #[inline]
    pub fn app_window(&self) -> &AppWindow {
        &self.window
    }

    /// Returns a reference to the underlying `slint::Window`.
    #[inline]
    pub fn window(&self) -> &slint::Window {
        self.window.window()
    }

    /// Returns a thread-safe weak handle to `AppWindow` for `slint::invoke_from_event_loop`.
    #[inline]
    pub fn as_weak(&self) -> slint::Weak<AppWindow> {
        self.window.as_weak()
    }

    /// Shows the window without blocking. Call [`Self::native_hwnd`] after this returns.
    pub fn show(&self) -> CoreResult<()> {
        self.window
            .show()
            .map_err(|e| CoreError::Internal(format!("failed to show AppWindow: {e}")))
    }

    /// Hides the window.
    pub fn hide(&self) -> CoreResult<()> {
        self.window
            .hide()
            .map_err(|e| CoreError::Internal(format!("failed to hide AppWindow: {e}")))
    }

    /// Runs the Slint event loop until the window is closed.
    pub fn run(&self) -> CoreResult<()> {
        self.window
            .run()
            .map_err(|e| CoreError::Internal(format!("Slint event loop error: {e}")))
    }

    /// Extracts the native Win32 `HWND` from Slint's window via `raw-window-handle-06`.
    pub fn native_hwnd(&self) -> CoreResult<RawHwnd> {
        extract_raw_hwnd(self.window.window())
    }

    /// Returns the current physical-pixel viewport rect of the RDP viewport container.
    pub fn current_viewport_rect(&self) -> ViewportRect {
        let scale = self.window.window().scale_factor();
        logical_to_physical_rect(
            self.window.get_tracked_vp_x(),
            self.window.get_tracked_vp_y(),
            self.window.get_tracked_vp_w(),
            self.window.get_tracked_vp_h(),
            scale,
        )
    }

    /// Returns whether the native Win32 child `HWND` should currently be visible
    /// according to the airspace safety contract.
    pub fn is_viewport_visible(&self) -> bool {
        self.window.get_effective_viewport_visible()
    }

    // =========================================================================
    // Extensible Non-RDP Module Registry API
    // =========================================================================

    /// Registers a custom non-RDP module via `rdp_core::ModuleDescriptor`.
    ///
    /// Custom modules (`AppModuleId::Custom(_)`) automatically appear in the left
    /// Activity Rail AND in the Extensions Hub (`扩展工具箱`), and strictly enforce
    /// `requires_native_viewport` (hiding the Win32 child HWND whenever `false`).
    pub fn register_module(&self, descriptor: ModuleDescriptor) {
        {
            let mut st = self.state.borrow_mut();
            if let Some(existing) = st.modules.iter_mut().find(|m| m.id == descriptor.id) {
                *existing = descriptor.clone();
            } else {
                st.modules.push(descriptor.clone());
            }
            st.modules.sort_by_key(|m| m.order);

            if let AppModuleId::Custom(ref custom_id) = descriptor.id {
                let exists = st.extension_tools.iter().any(|t| t.id == *custom_id);
                if !exists {
                    st.extension_tools.push(ExtensionToolDescriptor {
                        id: custom_id.clone(),
                        title: descriptor.title.clone(),
                        subtitle: "通过 ModuleDescriptor 动态注册的自定义模块".to_string(),
                        category: "自定义模块".to_string(),
                        icon: descriptor.icon.clone(),
                        version: "1.0.0".to_string(),
                        badge: "CUSTOM".to_string(),
                        description: format!(
                            "独立扩展模块 '{}'（requires_native_viewport = {}）。",
                            descriptor.title, descriptor.requires_native_viewport
                        ),
                        status: if descriptor.enabled { "已启用" } else { "已禁用" }.to_string(),
                        enabled: descriptor.enabled,
                        pinned_to_rail: true,
                    });
                }
            }
        }

        self.sync_custom_rail_modules_to_slint();
        self.sync_extensions_to_slint();
    }

    /// Registers a rich non-RDP tool card into the Extensions Hub (`扩展工具箱`).
    /// If `tool.pinned_to_rail` is `true`, it is also pinned directly into the left Activity Rail.
    pub fn register_extension_tool(&self, tool: ExtensionToolDescriptor) {
        let should_pin = tool.pinned_to_rail;
        let desc = tool.to_module_descriptor(100);
        {
            let mut st = self.state.borrow_mut();
            if let Some(existing) = st.extension_tools.iter_mut().find(|t| t.id == tool.id) {
                *existing = tool;
            } else {
                st.extension_tools.push(tool);
            }
            if should_pin {
                if let Some(existing) = st.modules.iter_mut().find(|m| m.id == desc.id) {
                    *existing = desc;
                } else {
                    st.modules.push(desc);
                }
                st.modules.sort_by_key(|m| m.order);
            }
        }
        self.sync_custom_rail_modules_to_slint();
        self.sync_extensions_to_slint();
    }

    /// Returns a snapshot of all registered `ModuleDescriptor`s (built-in + custom).
    pub fn registered_modules(&self) -> Vec<ModuleDescriptor> {
        self.state.borrow().modules.clone()
    }

    /// Programmatically switches the active workbench page/module.
    pub fn set_active_module(&self, id: &AppModuleId) {
        let id_str = id.as_str();
        let (title, requires_vp) = match id {
            AppModuleId::RemoteDesktop => ("远程桌面".to_string(), true),
            AppModuleId::Profiles => ("连接管理".to_string(), false),
            AppModuleId::Diagnostics => ("性能与诊断".to_string(), false),
            AppModuleId::Settings => ("设置".to_string(), false),
            AppModuleId::Custom(cid) if cid == "extensions" => ("扩展工具箱".to_string(), false),
            AppModuleId::Custom(cid) => {
                let st = self.state.borrow();
                if let Some(tool) = st.extension_tools.iter().find(|t| t.id == *cid) {
                    self.window.set_active_custom_title(tool.title.clone().into());
                    self.window
                        .set_active_custom_subtitle(tool.subtitle.clone().into());
                    self.window
                        .set_active_custom_description(tool.description.clone().into());
                    self.window.set_active_custom_icon(tool.icon.clone().into());
                    self.window.set_active_custom_status(tool.status.clone().into());
                    (tool.title.clone(), false)
                } else if let Some(m) = st.modules.iter().find(|m| m.id == *id) {
                    self.window.set_active_custom_title(m.title.clone().into());
                    self.window.set_active_custom_icon(m.icon.clone().into());
                    (m.title.clone(), m.requires_native_viewport)
                } else {
                    (cid.clone(), false)
                }
            }
        };

        self.window.set_active_module_id(id_str.into());
        self.window.set_active_module_title(title.into());
        self.window.set_active_module_requires_viewport(requires_vp);
    }

    /// Marks whether a modal/popover is open so the native Win32 child `HWND` hides immediately.
    pub fn set_modal_open(&self, open: bool) {
        self.window.set_modal_open(open);
    }

    // =========================================================================
    // Session, Metrics, GPU & Diagnostics Updaters
    // =========================================================================

    /// Updates the RDP session lifecycle state and triggers airspace visibility updates.
    pub fn set_session_state(&self, state: &SessionState) {
        let (code, text, err) = models::session_state_to_ui(state);
        self.window.set_session_status(code);
        self.window.set_session_status_text(text.into());
        self.window.set_last_error(err.into());
    }

    /// Updates the active target host label shown in the Remote Desktop session bar.
    pub fn set_active_host_label(&self, label: impl Into<String>) {
        self.window.set_active_host_label(label.into().into());
    }

    /// Updates the multi-session tab strip.
    pub fn set_session_tabs(&self, tabs: &[SessionTabDescriptor]) {
        let items: Vec<SessionTabItem> = tabs
            .iter()
            .map(|t| {
                let (code, text, _) = models::session_state_to_ui(&t.status);
                SessionTabItem {
                    id: t.id.clone().into(),
                    title: t.title.clone().into(),
                    host_label: t.host_label.clone().into(),
                    status: code,
                    status_text: text.into(),
                    active: t.active,
                }
            })
            .collect();
        self.window.set_session_tabs(ModelRc::new(VecModel::from(items)));
    }

    pub fn set_active_session_id(&self, id: &str) {
        self.window.set_active_session_id(id.into());
    }

    pub fn set_show_launcher(&self, show: bool) {
        self.window.set_show_launcher(show);
    }

    pub fn set_resolution_mode_index(&self, idx: i32) {
        self.window.set_resolution_mode(idx);
    }

    pub fn set_log_file_path(&self, path: &str) {
        self.window.set_log_file_path(path.into());
    }

    /// Updates live telemetry values from `rdp_core::SessionMetrics`.
    pub fn update_metrics(&self, metrics: &SessionMetrics) {
        let fps = format!("{:.1}", metrics.fps);
        if self.window.get_fps_text().as_str() != fps {
            self.window.set_fps_text(fps.into());
        }
        let present_ms = format!("{:.2} ms", metrics.present_time_ms);
        if self.window.get_present_ms_text().as_str() != present_ms {
            self.window.set_present_ms_text(present_ms.into());
        }
        if self.window.get_egfx_active() != metrics.egfx_active {
            self.window.set_egfx_active(metrics.egfx_active);
        }
        if self.window.get_hw_decode_active() != metrics.hw_decode_active {
            self.window.set_hw_decode_active(metrics.hw_decode_active);
        }

        if metrics.remote_width > 0 && metrics.remote_height > 0 {
            let res = format!("{}×{}", metrics.remote_width, metrics.remote_height);
            if self.window.get_resolution_text().as_str() != res {
                self.window.set_resolution_text(res.into());
            }
        }

        let bw = if metrics.bandwidth_kbps >= 1024.0 {
            format!("{:.2} Mbps", metrics.bandwidth_kbps / 1024.0)
        } else {
            format!("{:.0} kbps", metrics.bandwidth_kbps)
        };
        if self.window.get_bandwidth_text().as_str() != bw {
            self.window.set_bandwidth_text(bw.into());
        }

        if !metrics.gpu_name.is_empty()
            && self.window.get_gpu_adapter_name().as_str() != metrics.gpu_name
        {
            self.window
                .set_gpu_adapter_name(metrics.gpu_name.clone().into());
        }

        let is_gpu = metrics.active_backend == ActiveRenderBackend::D3d11;
        if self.window.get_active_backend_is_gpu() != is_gpu {
            self.window.set_active_backend_is_gpu(is_gpu);
        }
        let frames_summary = format!(
            "{} presented / {} dropped",
            metrics.frames_presented, metrics.frames_dropped
        );
        if self.window.get_frames_summary_text().as_str() != frames_summary {
            self.window.set_frames_summary_text(frames_summary.into());
        }

        let dec_short = match metrics.decoder_name.as_str() {
            "" | "None" => "",
            "MediaFoundation" => "MF",
            other => other,
        };
        let decoder_badge = if dec_short.is_empty() {
            if metrics.hw_decode_active {
                "D3D11VA HW".to_string()
            } else {
                "SW Decode".to_string()
            }
        } else {
            format!(
                "{dec_short} · {}",
                if metrics.hw_decode_active { "HW" } else { "SW" }
            )
        };
        if self.window.get_decoder_badge_text().as_str() != decoder_badge {
            self.window.set_decoder_badge_text(decoder_badge.into());
        }

        let dec_full = if metrics.decoder_name.is_empty() || metrics.decoder_name == "None" {
            "No Decoder"
        } else {
            metrics.decoder_name.as_str()
        };
        let codec_stats = if !metrics.egfx_active && metrics.last_codec.is_empty() {
            format!("{dec_full} · FastPath / 未启用 EGFX")
        } else {
            let codec_name = if metrics.last_codec.is_empty() {
                "EGFX"
            } else {
                metrics.last_codec.as_str()
            };
            format!(
                "{dec_full} · {codec_name} · H.264 {} / Bitmap {}",
                metrics.h264_updates, metrics.bitmap_updates
            )
        };
        if self.window.get_codec_stats_text().as_str() != codec_stats {
            self.window.set_codec_stats_text(codec_stats.into());
        }
    }

    /// Updates per-frame presentation statistics (dirty rect count, surface kind, latency).
    pub fn update_present_stats(&self, stats: &PresentStats, surface_kind: FrameSurfaceKind) {
        let dirty_count = stats.dirty_rect_count as i32;
        if self.window.get_dirty_rect_count() != dirty_count {
            self.window.set_dirty_rect_count(dirty_count);
        }
        let kind_label = models::surface_kind_label(surface_kind);
        if self.window.get_surface_kind_text().as_str() != kind_label {
            self.window.set_surface_kind_text(kind_label.into());
        }
        let present_ms = format!("{:.2} ms", stats.present_time_us as f32 / 1000.0);
        if self.window.get_present_ms_text().as_str() != present_ms {
            self.window.set_present_ms_text(present_ms.into());
        }
        let is_gpu = stats.backend == ActiveRenderBackend::D3d11;
        if self.window.get_active_backend_is_gpu() != is_gpu {
            self.window.set_active_backend_is_gpu(is_gpu);
        }
    }

    /// Updates the selected DXGI GPU adapter metadata and active render backend badge.
    pub fn set_gpu_adapter(
        &self,
        adapter: Option<&GpuAdapterInfo>,
        active_backend: ActiveRenderBackend,
    ) {
        let is_gpu = active_backend == ActiveRenderBackend::D3d11;
        self.window.set_active_backend_is_gpu(is_gpu);

        if let Some(info) = adapter {
            self.window.set_gpu_adapter_name(info.name.clone().into());
            self.window.set_gpu_is_integrated(info.is_integrated);
            self.window.set_gpu_vram_text(
                format!(
                    "{} MB VRAM / {} MB Shared",
                    info.dedicated_vram_mb, info.shared_system_mb
                )
                .into(),
            );
            self.window.set_active_backend_label(
                models::format_backend_label(active_backend, Some(info.is_integrated)).into(),
            );
        } else {
            self.window.set_gpu_adapter_name(
                if is_gpu {
                    "D3D11 Hardware Adapter"
                } else {
                    "纯 CPU 软件呈现 (无 GPU 上下文)"
                }
                .into(),
            );
            self.window.set_gpu_is_integrated(false);
            self.window
                .set_gpu_vram_text("0 MB VRAM / 0 MB Shared".into());
            self.window
                .set_active_backend_label(models::format_backend_label(active_backend, None).into());
        }
    }

    /// Updates process CPU (%) and memory (MB) readings displayed in Diagnostics & Status Bar.
    pub fn update_process_stats(&self, cpu_percent: f32, memory_mb: f32) {
        let cpu = format!("{:.1}%", cpu_percent.max(0.0));
        if self.window.get_process_cpu_text().as_str() != cpu {
            self.window.set_process_cpu_text(cpu.into());
        }
        let mem = format!("{:.0} MB", memory_mb.max(0.0));
        if self.window.get_process_mem_text().as_str() != mem {
            self.window.set_process_mem_text(mem.into());
        }
    }

    /// Appends a log line to the Diagnostics event log stream (capped at 300 entries).
    pub fn push_log(&self, level: &str, source: &str, message: impl Into<String>) {
        let entry = LogEntry {
            timestamp: current_hms_timestamp(),
            level: level.to_uppercase(),
            source: source.to_string(),
            message: message.into(),
        };
        {
            let mut st = self.state.borrow_mut();
            st.logs.push(entry);
            if st.logs.len() > MAX_LOG_ENTRIES {
                let excess = st.logs.len() - MAX_LOG_ENTRIES;
                st.logs.drain(0..excess);
            }
        }
        self.sync_logs_to_slint();
    }

    /// Clears all log lines in the Diagnostics panel.
    pub fn clear_logs(&self) {
        self.state.borrow_mut().logs.clear();
        self.sync_logs_to_slint();
    }

    /// Replaces the saved connection profiles list.
    pub fn set_profiles(&self, profiles: Vec<AppProfile>) {
        let first_id = profiles.first().map(|p| p.id.clone());
        self.state.borrow_mut().profiles = profiles;
        self.sync_profiles_to_slint();
        if let Some(id) = first_id {
            self.select_profile_into_editor(&id);
        }
    }

    /// Returns a snapshot of the current connection profiles.
    pub fn profiles(&self) -> Vec<AppProfile> {
        self.state.borrow().profiles.clone()
    }

    /// Updates the UI's selected scale mode pill.
    pub fn set_scale_mode(&self, mode: ScaleMode) {
        self.window.set_scale_mode(models::scale_mode_to_index(mode));
    }

    /// Updates the UI's selected render backend pill.
    pub fn set_render_backend(&self, backend: RenderBackend) {
        self.window
            .set_render_backend(models::backend_to_index(backend));
    }

    /// Switches between Dark (`true`) and Light (`false`) themes.
    pub fn set_dark_theme(&self, dark: bool) {
        self.window.set_dark_theme(dark);
        self.window.global::<Theme>().set_dark(dark);
    }

    /// Applies persisted [`WorkbenchSettings`] to the Slint UI controls.
    pub fn apply_settings(&self, settings: &WorkbenchSettings) {
        self.set_dark_theme(settings.dark_theme);
        self.window.set_rail_collapsed(settings.compact_rail);
        self.set_render_backend(settings.default_backend);
        self.set_scale_mode(settings.default_scale_mode);
        self.window.set_keyboard_capture_mode(
            models::keyboard_capture_mode_to_index(settings.keyboard_capture_mode),
        );
        self.window
            .set_default_enable_egfx(settings.default_enable_egfx);
        self.window
            .set_default_prefer_hw_decode(settings.default_prefer_hw_decode);
        self.window
            .set_default_accept_invalid_certs(settings.default_accept_invalid_certs);
        self.window.set_default_resolution_preset(
            models::dims_to_resolution_preset(settings.default_width, settings.default_height),
        );
    }

    /// Returns a snapshot of the current Workbench Settings.
    pub fn settings(&self) -> WorkbenchSettings {
        let (default_width, default_height) =
            models::resolution_preset_to_dims(self.window.get_default_resolution_preset());
        WorkbenchSettings {
            dark_theme: self.window.get_dark_theme(),
            compact_rail: self.window.get_rail_collapsed(),
            default_backend: models::index_to_backend(self.window.get_render_backend()),
            default_scale_mode: models::index_to_scale_mode(self.window.get_scale_mode()),
            keyboard_capture_mode: models::index_to_keyboard_capture_mode(
                self.window.get_keyboard_capture_mode(),
            ),
            default_enable_egfx: self.window.get_default_enable_egfx(),
            default_prefer_hw_decode: self.window.get_default_prefer_hw_decode(),
            default_accept_invalid_certs: self.window.get_default_accept_invalid_certs(),
            default_width,
            default_height,
        }
    }

    // =========================================================================
    // Host Application Callback Binders
    // =========================================================================

    /// Invoked when the user triggers Quick Connect or clicks Connect on a saved profile.
    pub fn on_connect<F>(&self, cb: F)
    where
        F: Fn(RdpSessionConfig) + 'static,
    {
        self.state.borrow_mut().on_connect_cb = Some(Rc::new(cb));
    }

    /// Invoked when the user triggers Quick Connect or connects a saved profile,
    /// carrying profile/UI overrides (`title`, `scale_mode`, `render_backend`, `resolution_mode`).
    pub fn on_connect_with_options<F>(&self, cb: F)
    where
        F: Fn(ConnectRequest) + 'static,
    {
        self.state.borrow_mut().on_connect_with_options_cb = Some(Rc::new(cb));
    }

    /// Invoked when the user clicks Disconnect / Cancel.
    pub fn on_disconnect<F>(&self, cb: F)
    where
        F: Fn() + 'static,
    {
        self.window.on_disconnect_requested(cb);
    }

    /// Invoked when the user clicks the `Ctrl+Alt+Del` toolbar button.
    pub fn on_send_ctrl_alt_del<F>(&self, cb: F)
    where
        F: Fn() + 'static,
    {
        self.window.on_send_ctrl_alt_del(cb);
    }

    /// Invoked when the user changes the viewport scale mode (`Fit` / `Original` / `Stretch`).
    pub fn on_scale_mode_changed<F>(&self, cb: F)
    where
        F: Fn(ScaleMode) + 'static,
    {
        self.window.on_scale_mode_changed(move |idx| {
            cb(models::index_to_scale_mode(idx));
        });
    }

    /// Invoked when the user switches the render backend (`AutoD3d11` / `ForceCpu`).
    pub fn on_backend_changed<F>(&self, cb: F)
    where
        F: Fn(RenderBackend) + 'static,
    {
        self.window.on_backend_changed(move |idx| {
            cb(models::index_to_backend(idx));
        });
    }

    pub fn on_resolution_mode_changed<F>(&self, cb: F)
    where
        F: Fn(i32) + 'static,
    {
        self.window.on_resolution_mode_changed(cb);
    }

    pub fn on_session_tab_selected<F>(&self, cb: F)
    where
        F: Fn(String) + 'static,
    {
        self.window.on_session_tab_selected(move |id| cb(id.to_string()));
    }

    pub fn on_session_tab_closed<F>(&self, cb: F)
    where
        F: Fn(String) + 'static,
    {
        self.window.on_session_tab_closed(move |id| cb(id.to_string()));
    }

    pub fn on_new_session_tab_requested<F>(&self, cb: F)
    where
        F: Fn() + 'static,
    {
        self.window.on_new_session_tab_requested(cb);
    }

    pub fn on_open_log_dir<F>(&self, cb: F)
    where
        F: Fn() + 'static,
    {
        self.window.on_open_log_dir_requested(cb);
    }

    pub fn on_profiles_changed<F>(&self, cb: F)
    where
        F: Fn(Vec<AppProfile>) + 'static,
    {
        self.state.borrow_mut().on_profiles_changed_cb = Some(Rc::new(cb));
    }

    /// Invoked whenever the RDP viewport host container's physical bounds change.
    /// Passes `(physical_rect, scale_factor)`.
    pub fn on_viewport_geometry_changed<F>(&self, cb: F)
    where
        F: Fn(ViewportRect, f32) + 'static,
    {
        let weak = self.window.as_weak();
        let state = Rc::clone(&self.state);
        self.window
            .on_viewport_geometry_changed(move |x, y, w, h| {
                let scale = weak
                    .upgrade()
                    .map(|win| win.window().scale_factor())
                    .unwrap_or(1.0);
                let rect = logical_to_physical_rect(x, y, w, h, scale);
                let mut st = state.borrow_mut();
                if st.last_viewport_rect == Some(rect) {
                    return;
                }
                st.last_viewport_rect = Some(rect);
                drop(st);
                cb(rect, scale);
            });
    }

    /// Invoked whenever the airspace safety contract changes whether the native
    /// Win32 child `HWND` should be visible (`true`) or hidden (`false`).
    pub fn on_viewport_visibility_changed<F>(&self, cb: F)
    where
        F: Fn(bool) + 'static,
    {
        let state = Rc::clone(&self.state);
        self.window.on_viewport_visibility_changed(move |visible| {
            let mut st = state.borrow_mut();
            if st.last_viewport_visible == Some(visible) {
                return;
            }
            st.last_viewport_visible = Some(visible);
            drop(st);
            cb(visible);
        });
    }

    /// Invoked when a custom non-RDP module or extension tool is activated by the user.
    pub fn on_custom_module_activated<F>(&self, cb: F)
    where
        F: Fn(AppModuleId) + 'static,
    {
        self.state.borrow_mut().on_custom_module_cb = Some(Rc::new(cb));
    }

    /// Invoked whenever the active top-level module changes; passes `(module_id, requires_native_viewport)`.
    pub fn on_module_changed<F>(&self, cb: F)
    where
        F: Fn(AppModuleId, bool) + 'static,
    {
        self.state.borrow_mut().on_module_changed_cb = Some(Rc::new(cb));
    }

    /// Invoked when the user toggles fullscreen mode from the session bar.
    pub fn on_fullscreen_toggled<F>(&self, cb: F)
    where
        F: Fn(bool) + 'static,
    {
        self.window.on_fullscreen_toggled(cb);
    }

    /// Invoked when any Workbench setting is updated on the Settings page.
    pub fn on_settings_changed<F>(&self, cb: F)
    where
        F: Fn(WorkbenchSettings) + 'static,
    {
        let weak = self.window.as_weak();
        self.window.on_settings_changed(move || {
            if let Some(win) = weak.upgrade() {
                let (default_width, default_height) =
                    models::resolution_preset_to_dims(win.get_default_resolution_preset());
                let settings = WorkbenchSettings {
                    dark_theme: win.get_dark_theme(),
                    compact_rail: win.get_rail_collapsed(),
                    default_backend: models::index_to_backend(win.get_render_backend()),
                    default_scale_mode: models::index_to_scale_mode(win.get_scale_mode()),
                    keyboard_capture_mode: models::index_to_keyboard_capture_mode(
                        win.get_keyboard_capture_mode(),
                    ),
                    default_enable_egfx: win.get_default_enable_egfx(),
                    default_prefer_hw_decode: win.get_default_prefer_hw_decode(),
                    default_accept_invalid_certs: win.get_default_accept_invalid_certs(),
                    default_width,
                    default_height,
                };
                cb(settings);
            }
        });
    }

    // =========================================================================
    // Internal Slint <-> Rust State Synchronization
    // =========================================================================

    fn wire_internal_handlers(&self) {
        // Quick connect
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window
                .on_quick_connect_requested(move |host, port, user, pass, egfx, hw| {
                    let settings = weak
                        .upgrade()
                        .map(|w| {
                            let (dw, dh) =
                                models::resolution_preset_to_dims(w.get_default_resolution_preset());
                            WorkbenchSettings {
                                default_width: dw,
                                default_height: dh,
                                default_accept_invalid_certs: w.get_default_accept_invalid_certs(),
                                ..WorkbenchSettings::default()
                            }
                        })
                        .unwrap_or_default();

                    let cfg = build_quick_connect_config(
                        host.as_str(),
                        port.as_str(),
                        user.as_str(),
                        pass.as_str(),
                        egfx,
                        hw,
                        &settings,
                    );

                    let (scale_mode, render_backend, resolution_mode) = weak
                        .upgrade()
                        .map(|w| {
                            w.set_active_host_label(cfg.socket_addr_string().into());
                            (
                                Some(models::index_to_scale_mode(w.get_scale_mode())),
                                Some(models::index_to_backend(w.get_render_backend())),
                                Some(models::index_to_resolution_mode(
                                    w.get_resolution_mode(),
                                    &cfg,
                                )),
                            )
                        })
                        .unwrap_or((None, None, None));

                    let (cb_opts, cb_plain) = {
                        let st = state.borrow();
                        (
                            st.on_connect_with_options_cb.clone(),
                            st.on_connect_cb.clone(),
                        )
                    };
                    if let Some(cb) = cb_opts {
                        cb(ConnectRequest {
                            config: cfg,
                            title: None,
                            scale_mode,
                            render_backend,
                            resolution_mode,
                        });
                    } else if let Some(cb) = cb_plain {
                        cb(cfg);
                    }
                });
        }

        // Connect saved profile
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_connect_profile_requested(move |profile_id| {
                let found = state
                    .borrow()
                    .profiles
                    .iter()
                    .find(|p| p.id == profile_id.as_str())
                    .cloned();

                if let Some(prof) = found {
                    if let Some(w) = weak.upgrade() {
                        w.set_qc_host(prof.session.host.clone().into());
                        w.set_qc_port(prof.session.port.to_string().into());
                        w.set_qc_username(prof.session.username.clone().into());
                        w.set_qc_password(prof.session.password.clone().into());
                        w.set_qc_enable_egfx(prof.session.enable_egfx);
                        w.set_qc_prefer_hw_decode(prof.session.prefer_hw_decode);
                        w.set_active_host_label(prof.session.socket_addr_string().into());
                        w.set_scale_mode(models::scale_mode_to_index(prof.scale_mode));
                        w.set_render_backend(models::backend_to_index(prof.render_backend));

                        // Switch back to Remote Desktop page automatically
                        w.set_active_module_id("remote-desktop".into());
                        w.set_active_module_title("远程桌面".into());
                        w.set_active_module_requires_viewport(true);
                    }
                    let (cb_opts, cb_plain) = {
                        let st = state.borrow();
                        (
                            st.on_connect_with_options_cb.clone(),
                            st.on_connect_cb.clone(),
                        )
                    };
                    if let Some(cb) = cb_opts {
                        let resolution_mode = ResolutionMode::Fixed {
                            width: prof.session.width.max(200),
                            height: prof.session.height.max(200),
                        };
                        cb(ConnectRequest {
                            config: prof.session,
                            title: Some(prof.name),
                            scale_mode: Some(prof.scale_mode),
                            render_backend: Some(prof.render_backend),
                            resolution_mode: Some(resolution_mode),
                        });
                    } else if let Some(cb) = cb_plain {
                        cb(prof.session);
                    }
                }
            });
        }

        // Profile search
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_profile_search_changed(move |query| {
                if let Some(w) = weak.upgrade() {
                    let st = state.borrow();
                    let filtered = filter_profiles(&st.profiles, query.as_str());
                    let items: Vec<ProfileItem> =
                        filtered.into_iter().map(profile_to_slint).collect();
                    w.set_profiles(ModelRc::new(VecModel::from(items)));
                }
            });
        }

        // Profile select -> populate editor
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_profile_selected(move |id| {
                if let Some(w) = weak.upgrade() {
                    let found = state
                        .borrow()
                        .profiles
                        .iter()
                        .find(|p| p.id == id.as_str())
                        .cloned();
                    if let Some(p) = found {
                        apply_profile_to_editor(&w, &p);
                    }
                }
            });
        }

        // Profile new
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_profile_new_requested(move || {
                let next_idx = state.borrow().profiles.len() + 1;
                let draft = AppProfile {
                    id: format!("profile-{next_idx}"),
                    name: format!("新建主机 #{next_idx}"),
                    session: RdpSessionConfig::default(),
                    scale_mode: ScaleMode::Original,
                    render_backend: RenderBackend::AutoD3d11,
                };
                if let Some(w) = weak.upgrade() {
                    w.set_selected_profile_id(draft.id.clone().into());
                    apply_profile_to_editor(&w, &draft);
                }
            });
        }

        // Profile save
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_profile_save_requested(
                move |id, name, host, port, user, pass, domain, width, height, egfx, hw, certs, sm, rb| {
                    let profile = AppProfile {
                        id: if id.trim().is_empty() {
                            format!("profile-{}", state.borrow().profiles.len() + 1)
                        } else {
                            id.to_string()
                        },
                        name: if name.trim().is_empty() {
                            host.to_string()
                        } else {
                            name.to_string()
                        },
                        session: RdpSessionConfig {
                            host: host.trim().to_string(),
                            port: match port.trim().parse::<u16>() {
                                Ok(p) if p > 0 => p,
                                _ => {
                                    tracing::warn!(raw = %port, "Invalid profile port; falling back to 3389");
                                    3389
                                }
                            },
                            username: user.trim().to_string(),
                            password: pass.to_string(),
                            domain: {
                                let d = domain.trim();
                                if d.is_empty() { None } else { Some(d.to_string()) }
                            },
                            width: match width.trim().parse::<u32>() {
                                Ok(w) => w.max(200),
                                Err(_) => {
                                    tracing::warn!(raw = %width, "Invalid profile width; falling back to 1920");
                                    1920
                                }
                            },
                            height: match height.trim().parse::<u32>() {
                                Ok(h) => h.max(200),
                                Err(_) => {
                                    tracing::warn!(raw = %height, "Invalid profile height; falling back to 1080");
                                    1080
                                }
                            },
                            enable_egfx: egfx,
                            prefer_hw_decode: hw,
                            accept_invalid_certs: certs,
                            color_depth: 32,
                        },
                        scale_mode: models::index_to_scale_mode(sm),
                        render_backend: models::index_to_backend(rb),
                    };

                    let (_items, snapshot, cb) = {
                        let mut st = state.borrow_mut();
                        if let Some(existing) =
                            st.profiles.iter_mut().find(|p| p.id == profile.id)
                        {
                            *existing = profile.clone();
                        } else {
                            st.profiles.push(profile.clone());
                        }
                        (
                            (),
                            st.profiles.clone(),
                            st.on_profiles_changed_cb.clone(),
                        )
                    };

                    if let Some(cb) = cb {
                        cb(snapshot.clone());
                    }

                    if let Some(w) = weak.upgrade() {
                        let query = w.get_profile_search_query();
                        let visible_items: Vec<ProfileItem> = if query.trim().is_empty() {
                            snapshot.iter().map(profile_to_slint).collect()
                        } else {
                            filter_profiles(&snapshot, query.as_str())
                                .into_iter()
                                .map(profile_to_slint)
                                .collect()
                        };
                        w.set_selected_profile_id(profile.id.into());
                        w.set_profiles(ModelRc::new(VecModel::from(visible_items)));
                    }
                },
            );
        }

        // Profile delete
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_profile_delete_requested(move |id| {
                let (items, next_profile, snapshot, cb) = {
                    let mut st = state.borrow_mut();
                    st.profiles.retain(|p| p.id != id.as_str());
                    if st.profiles.is_empty() {
                        let mut def = AppProfile::default_local_test();
                        def.name = "本地测试 (127.0.0.1)".to_string();
                        st.profiles.push(def);
                    }
                    let items = st.profiles.iter().map(profile_to_slint).collect::<Vec<_>>();
                    let first = st.profiles.first().cloned();
                    (items, first, st.profiles.clone(), st.on_profiles_changed_cb.clone())
                };

                if let Some(cb) = cb {
                    cb(snapshot.clone());
                }

                if let Some(w) = weak.upgrade() {
                    let query = w.get_profile_search_query();
                    let visible_items: Vec<ProfileItem> = if query.trim().is_empty() {
                        items
                    } else {
                        filter_profiles(&snapshot, query.as_str())
                            .into_iter()
                            .map(profile_to_slint)
                            .collect()
                    };
                    w.set_profiles(ModelRc::new(VecModel::from(visible_items)));
                    if let Some(p) = next_profile {
                        w.set_selected_profile_id(p.id.clone().into());
                        apply_profile_to_editor(&w, &p);
                    }
                }
            });
        }

        // Extension category filter
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_extension_category_changed(move |cat| {
                if let Some(w) = weak.upgrade() {
                    let st = state.borrow();
                    let items: Vec<ExtensionToolItem> = st
                        .extension_tools
                        .iter()
                        .filter(|t| cat.as_str() == "全部" || t.category == cat.as_str())
                        .map(extension_to_slint)
                        .collect();
                    w.set_extension_tools(ModelRc::new(VecModel::from(items)));
                }
            });
        }

        // Extension tool selected
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_extension_tool_selected(move |id| {
                if let Some(w) = weak.upgrade() {
                    let found = state
                        .borrow()
                        .extension_tools
                        .iter()
                        .find(|t| t.id == id.as_str())
                        .cloned();
                    if let Some(t) = found {
                        apply_tool_to_detail(&w, &t);
                    }
                }
            });
        }

        // Extension tool enabled toggle
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_extension_tool_toggled(move |id, enabled| {
                let (items, selected) = {
                    let mut st = state.borrow_mut();
                    let mut sel = None;
                    for t in &mut st.extension_tools {
                        if t.id == id.as_str() {
                            t.enabled = enabled;
                            t.status = if enabled { "就绪" } else { "已停用" }.to_string();
                            sel = Some(t.clone());
                        }
                    }
                    let items: Vec<ExtensionToolItem> =
                        st.extension_tools.iter().map(extension_to_slint).collect();
                    (items, sel)
                };
                if let Some(w) = weak.upgrade() {
                    w.set_extension_tools(ModelRc::new(VecModel::from(items)));
                    if let Some(t) = selected {
                        if w.get_selected_tool_id().as_str() == t.id {
                            apply_tool_to_detail(&w, &t);
                        }
                    }
                }
            });
        }

        // Custom module activation
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_custom_module_activated(move |id| {
                let id_str = id.to_string();
                let tool = state
                    .borrow()
                    .extension_tools
                    .iter()
                    .find(|t| t.id == id_str)
                    .cloned();

                if let Some(w) = weak.upgrade() {
                    if let Some(t) = tool {
                        w.set_active_custom_title(t.title.clone().into());
                        w.set_active_custom_subtitle(t.subtitle.clone().into());
                        w.set_active_custom_description(t.description.clone().into());
                        w.set_active_custom_icon(t.icon.clone().into());
                        w.set_active_custom_status(t.status.clone().into());
                        w.set_active_module_id(t.id.clone().into());
                        w.set_active_module_title(t.title.into());
                        w.set_active_module_requires_viewport(false);
                    }
                }

                let cb = state.borrow().on_custom_module_cb.clone();
                if let Some(cb) = cb {
                    cb(AppModuleId::from_id_str(&id_str));
                }
            });
        }

        // Module selection notification
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_module_selected(move |id| {
                let requires_vp = weak
                    .upgrade()
                    .map(|w| w.get_active_module_requires_viewport())
                    .unwrap_or(false);
                let cb = state.borrow().on_module_changed_cb.clone();
                if let Some(cb) = cb {
                    cb(AppModuleId::from_id_str(id.as_str()), requires_vp);
                }
            });
        }

        // Clear logs
        {
            let weak = self.window.as_weak();
            let state = Rc::clone(&self.state);
            self.window.on_clear_logs_requested(move || {
                state.borrow_mut().logs.clear();
                if let Some(w) = weak.upgrade() {
                    w.set_logs(ModelRc::new(VecModel::from(Vec::<LogEntryItem>::new())));
                }
            });
        }
    }

    fn sync_profiles_to_slint(&self) {
        let items: Vec<ProfileItem> = self
            .state
            .borrow()
            .profiles
            .iter()
            .map(profile_to_slint)
            .collect();
        self.window.set_profiles(ModelRc::new(VecModel::from(items)));
    }

    fn sync_extensions_to_slint(&self) {
        let items: Vec<ExtensionToolItem> = self
            .state
            .borrow()
            .extension_tools
            .iter()
            .map(extension_to_slint)
            .collect();
        self.window
            .set_extension_tools(ModelRc::new(VecModel::from(items)));
    }

    fn sync_custom_rail_modules_to_slint(&self) {
        let items: Vec<NavModuleItem> = self
            .state
            .borrow()
            .modules
            .iter()
            .filter(|m| matches!(m.id, AppModuleId::Custom(_)) && m.enabled)
            .map(|m| NavModuleItem {
                id: m.id.as_str().into(),
                title: m.title.clone().into(),
                subtitle: SharedString::new(),
                icon: m.icon.clone().into(),
                badge: SharedString::new(),
                requires_native_viewport: m.requires_native_viewport,
                is_bottom: false,
                is_custom: true,
                enabled: m.enabled,
                description: SharedString::new(),
            })
            .collect();
        self.window
            .set_custom_rail_modules(ModelRc::new(VecModel::from(items)));
    }

    fn sync_logs_to_slint(&self) {
        let items: Vec<LogEntryItem> = self
            .state
            .borrow()
            .logs
            .iter()
            .map(|l| LogEntryItem {
                timestamp: l.timestamp.clone().into(),
                level: l.level.clone().into(),
                source: l.source.clone().into(),
                message: l.message.clone().into(),
            })
            .collect();
        self.window.set_logs(ModelRc::new(VecModel::from(items)));
    }

    fn select_profile_into_editor(&self, id: &str) {
        let found = self
            .state
            .borrow()
            .profiles
            .iter()
            .find(|p| p.id == id)
            .cloned();
        if let Some(p) = found {
            self.window.set_selected_profile_id(p.id.clone().into());
            apply_profile_to_editor(&self.window, &p);
        }
    }

    fn select_extension_tool(&self, id: &str) {
        let found = self
            .state
            .borrow()
            .extension_tools
            .iter()
            .find(|t| t.id == id)
            .cloned();
        if let Some(t) = found {
            self.window.set_selected_tool_id(t.id.clone().into());
            apply_tool_to_detail(&self.window, &t);
        }
    }
}

fn profile_to_slint(p: &AppProfile) -> ProfileItem {
    ProfileItem {
        id: p.id.clone().into(),
        name: p.name.clone().into(),
        host: p.session.host.clone().into(),
        port: p.session.port as i32,
        username: p.session.username.clone().into(),
        password: p.session.password.clone().into(),
        domain: p.session.domain.clone().unwrap_or_default().into(),
        width: p.session.width as i32,
        height: p.session.height as i32,
        enable_egfx: p.session.enable_egfx,
        prefer_hw_decode: p.session.prefer_hw_decode,
        accept_invalid_certs: p.session.accept_invalid_certs,
        scale_mode: models::scale_mode_to_index(p.scale_mode),
        render_backend: models::backend_to_index(p.render_backend),
    }
}

fn extension_to_slint(t: &ExtensionToolDescriptor) -> ExtensionToolItem {
    ExtensionToolItem {
        id: t.id.clone().into(),
        title: t.title.clone().into(),
        subtitle: t.subtitle.clone().into(),
        category: t.category.clone().into(),
        icon: t.icon.clone().into(),
        version: t.version.clone().into(),
        badge: t.badge.clone().into(),
        description: t.description.clone().into(),
        status: t.status.clone().into(),
        enabled: t.enabled,
        pinned_to_rail: t.pinned_to_rail,
    }
}

fn apply_profile_to_editor(w: &AppWindow, p: &AppProfile) {
    w.set_edit_profile_id(p.id.clone().into());
    w.set_edit_profile_name(p.name.clone().into());
    w.set_edit_profile_host(p.session.host.clone().into());
    w.set_edit_profile_port(p.session.port.to_string().into());
    w.set_edit_profile_username(p.session.username.clone().into());
    w.set_edit_profile_password(p.session.password.clone().into());
    w.set_edit_profile_domain(p.session.domain.clone().unwrap_or_default().into());
    w.set_edit_profile_width(p.session.width.to_string().into());
    w.set_edit_profile_height(p.session.height.to_string().into());
    w.set_edit_profile_enable_egfx(p.session.enable_egfx);
    w.set_edit_profile_prefer_hw_decode(p.session.prefer_hw_decode);
    w.set_edit_profile_accept_invalid_certs(p.session.accept_invalid_certs);
    w.set_edit_profile_scale_mode(models::scale_mode_to_index(p.scale_mode));
    w.set_edit_profile_render_backend(models::backend_to_index(p.render_backend));
}

fn apply_tool_to_detail(w: &AppWindow, t: &ExtensionToolDescriptor) {
    w.set_selected_tool_id(t.id.clone().into());
    w.set_selected_tool_title(t.title.clone().into());
    w.set_selected_tool_description(t.description.clone().into());
    w.set_selected_tool_category(t.category.clone().into());
    w.set_selected_tool_version(t.version.clone().into());
    w.set_selected_tool_status(t.status.clone().into());
}

fn current_hms_timestamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_to_physical_rect_scales_and_clamps() {
        let r = logical_to_physical_rect(204.0, 44.0, 1000.0, 700.0, 1.5);
        assert_eq!(r, ViewportRect::new(306, 66, 1500, 1050));

        let r_neg = logical_to_physical_rect(10.0, 20.0, -5.0, 0.0, 2.0);
        assert_eq!(r_neg, ViewportRect::new(20, 40, 0, 0));
        assert!(r_neg.is_empty());

        let r_zero_scale = logical_to_physical_rect(10.0, 20.0, 100.0, 200.0, 0.0);
        assert_eq!(r_zero_scale, ViewportRect::new(10, 20, 100, 200));

        // Fractional DPI (125%): edge-based rounding avoids 1px gaps.
        let r_frac = logical_to_physical_rect(1.0, 1.0, 10.0, 10.0, 1.25);
        assert_eq!(r_frac, ViewportRect::new(1, 1, 13, 13));
    }

    #[test]
    fn quick_connect_config_defaults_and_parsing() {
        let settings = WorkbenchSettings::default();
        let cfg = build_quick_connect_config(
            " 127.0.0.1 ",
            "3389",
            "bgi",
            "123456",
            true,
            true,
            &settings,
        );
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 3389);
        assert_eq!(cfg.username, "bgi");
        assert_eq!(cfg.password, "123456");
        assert!(cfg.enable_egfx);
        assert!(cfg.prefer_hw_decode);
        assert_eq!(cfg.width, 1920);
        assert_eq!(cfg.height, 1080);

        let fallback = build_quick_connect_config("", "bad-port", "u", "p", false, false, &settings);
        assert_eq!(fallback.host, "127.0.0.1");
        assert_eq!(fallback.port, 3389);
    }

    #[test]
    fn extension_tools_never_require_native_viewport() {
        let tools = default_extension_tools();
        assert!(!tools.is_empty());
        for (i, t) in tools.iter().enumerate() {
            let desc = t.to_module_descriptor(100 + i as i32);
            assert!(!desc.requires_native_viewport);
            assert_eq!(desc.id, AppModuleId::Custom(t.id.clone()));
        }
    }

    #[test]
    fn profile_search_filtering_matches_name_host_and_user() {
        let mut p1 = AppProfile::default_local_test();
        p1.name = "本地测试".to_string();
        let mut p2 = AppProfile::default_local_test();
        p2.id = "prod".to_string();
        p2.name = "Production Jumpbox".to_string();
        p2.session.host = "10.0.0.42".to_string();
        p2.session.username = "admin".to_string();

        let all = vec![p1, p2];
        assert_eq!(filter_profiles(&all, "").len(), 2);
        assert_eq!(filter_profiles(&all, "10.0.0").len(), 1);
        assert_eq!(filter_profiles(&all, "ADMIN").len(), 1);
        assert_eq!(filter_profiles(&all, "本地").len(), 1);
        assert_eq!(filter_profiles(&all, "nonexistent").len(), 0);
    }

    #[test]
    fn enum_index_roundtrips() {
        for mode in [ScaleMode::Fit, ScaleMode::Original, ScaleMode::Stretch] {
            assert_eq!(
                models::index_to_scale_mode(models::scale_mode_to_index(mode)),
                mode
            );
        }
        for backend in [RenderBackend::AutoD3d11, RenderBackend::ForceCpu] {
            assert_eq!(
                models::index_to_backend(models::backend_to_index(backend)),
                backend
            );
        }
    }
}
