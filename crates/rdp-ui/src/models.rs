//! Pure-Rust models, viewport coordinate conversion, and Slint bridge helpers.

use rdp_core::{
    ActiveRenderBackend, AppModuleId, AppProfile, FrameSurfaceKind, KeyboardCaptureMode,
    ModuleDescriptor, RdpSessionConfig, RenderBackend, ResolutionMode, ScaleMode, SessionState,
    ViewportRect,
};
use serde::{Deserialize, Serialize};

/// Descriptor for a non-RDP extension tool hosted in the Extensions Hub (`扩展工具箱`).
///
/// Future non-RDP features can be registered via [`crate::WorkbenchUi::register_extension_tool`]
/// or [`crate::WorkbenchUi::register_module`] with zero coupling to the RDP viewport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionToolDescriptor {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub category: String,
    pub icon: String,
    pub version: String,
    pub badge: String,
    pub description: String,
    pub status: String,
    pub enabled: bool,
    /// When `true`, also pins this module directly into the left Activity Rail.
    pub pinned_to_rail: bool,
}

impl ExtensionToolDescriptor {
    /// Converts this tool into a `rdp_core::ModuleDescriptor` (always `requires_native_viewport = false`).
    pub fn to_module_descriptor(&self, order: i32) -> ModuleDescriptor {
        ModuleDescriptor {
            id: AppModuleId::Custom(self.id.clone()),
            title: self.title.clone(),
            icon: self.icon.clone(),
            requires_native_viewport: false,
            order,
            enabled: self.enabled,
        }
    }
}

/// Default showcase extension slots demonstrating the non-RDP modular architecture.
pub fn default_extension_tools() -> Vec<ExtensionToolDescriptor> {
    vec![
        ExtensionToolDescriptor {
            id: "ext-quick-notes".to_string(),
            title: "运维便签与脚本片段".to_string(),
            subtitle: "集中管理常用 PowerShell / CMD / 排查命令片段".to_string(),
            category: "效率工具".to_string(),
            icon: "terminal".to_string(),
            version: "0.1.0".to_string(),
            badge: "SLOT".to_string(),
            description: "非 RDP 独立扩展模块槽位：用于存放常用命令模板、服务器清单笔记与一键复制片段。切换到此模块时自动隐藏原生 RDP 视口。".to_string(),
            status: "就绪".to_string(),
            enabled: true,
            pinned_to_rail: false,
        },
        ExtensionToolDescriptor {
            id: "ext-net-probe".to_string(),
            title: "网络连通性与端口探测".to_string(),
            subtitle: "快速检测目标主机 TCP 3389 / TLS 延迟与可达性".to_string(),
            category: "网络运维".to_string(),
            icon: "globe".to_string(),
            version: "0.1.0".to_string(),
            badge: "SLOT".to_string(),
            description: "非 RDP 独立网络工具槽位：支持在建立远程桌面前批量探测局域网主机端口、DNS 与往返时延，无需启动 RDP 会话。".to_string(),
            status: "就绪".to_string(),
            enabled: true,
            pinned_to_rail: false,
        },
        ExtensionToolDescriptor {
            id: "ext-file-hub".to_string(),
            title: "本地工作区文件助手".to_string(),
            subtitle: "快速浏览与整理本地下载、日志与截图目录".to_string(),
            category: "系统工具".to_string(),
            icon: "folder".to_string(),
            version: "0.1.0".to_string(),
            badge: "SLOT".to_string(),
            description: "非 RDP 独立文件管理扩展槽位：展示未来工作台如何作为通用桌面工具容器平滑接入各类本地效率功能。".to_string(),
            status: "就绪".to_string(),
            enabled: true,
            pinned_to_rail: false,
        },
    ]
}

/// Log entry shown in the Diagnostics event log stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: String,
    pub source: String,
    pub message: String,
}

/// Connection request emitted by Quick Connect or a saved Profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectRequest {
    pub config: RdpSessionConfig,
    pub title: Option<String>,
    pub scale_mode: Option<ScaleMode>,
    pub render_backend: Option<RenderBackend>,
    pub resolution_mode: Option<ResolutionMode>,
}

/// Snapshot of user-editable Workbench Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkbenchSettings {
    pub dark_theme: bool,
    pub compact_rail: bool,
    pub default_backend: RenderBackend,
    pub default_scale_mode: ScaleMode,
    #[serde(default)]
    pub keyboard_capture_mode: KeyboardCaptureMode,
    pub default_enable_egfx: bool,
    pub default_prefer_hw_decode: bool,
    pub default_accept_invalid_certs: bool,
    pub default_width: u32,
    pub default_height: u32,
}

impl Default for WorkbenchSettings {
    fn default() -> Self {
        Self {
            dark_theme: true,
            compact_rail: false,
            default_backend: RenderBackend::AutoD3d11,
            default_scale_mode: ScaleMode::Original,
            keyboard_capture_mode: KeyboardCaptureMode::RawInput,
            default_enable_egfx: true,
            default_prefer_hw_decode: true,
            default_accept_invalid_certs: true,
            default_width: 1920,
            default_height: 1080,
        }
    }
}

/// Converts logical Slint viewport bounds + DPI scale factor to physical Win32 `ViewportRect`.
#[inline]
pub fn logical_to_physical_rect(
    x_logical: f32,
    y_logical: f32,
    width_logical: f32,
    height_logical: f32,
    scale_factor: f32,
) -> ViewportRect {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let left = (x_logical * scale).round() as i32;
    let top = (y_logical * scale).round() as i32;
    let right = ((x_logical + width_logical.max(0.0)) * scale).round() as i32;
    let bottom = ((y_logical + height_logical.max(0.0)) * scale).round() as i32;
    let width = (right - left).max(0) as u32;
    let height = (bottom - top).max(0) as u32;
    ViewportRect::new(left, top, width, height)
}

#[inline]
pub fn scale_mode_to_index(mode: ScaleMode) -> i32 {
    match mode {
        ScaleMode::Fit => 0,
        ScaleMode::Original => 1,
        ScaleMode::Stretch => 2,
    }
}

#[inline]
pub fn index_to_scale_mode(idx: i32) -> ScaleMode {
    match idx {
        1 => ScaleMode::Original,
        2 => ScaleMode::Stretch,
        _ => ScaleMode::Fit,
    }
}

#[inline]
pub fn backend_to_index(backend: RenderBackend) -> i32 {
    match backend {
        RenderBackend::AutoD3d11 => 0,
        RenderBackend::ForceCpu => 1,
    }
}

#[inline]
pub fn index_to_backend(idx: i32) -> RenderBackend {
    match idx {
        1 => RenderBackend::ForceCpu,
        _ => RenderBackend::AutoD3d11,
    }
}

#[inline]
pub fn keyboard_capture_mode_to_index(mode: KeyboardCaptureMode) -> i32 {
    match mode {
        KeyboardCaptureMode::RawInput => 0,
        KeyboardCaptureMode::LegacyHook => 1,
    }
}

#[inline]
pub fn index_to_keyboard_capture_mode(idx: i32) -> KeyboardCaptureMode {
    match idx {
        1 => KeyboardCaptureMode::LegacyHook,
        _ => KeyboardCaptureMode::RawInput,
    }
}

#[inline]
pub fn resolution_preset_to_dims(preset: i32) -> (u32, u32) {
    match preset {
        1 => (1600, 900),
        2 => (1920, 1080),
        _ => (1280, 720),
    }
}

#[inline]
pub fn dims_to_resolution_preset(width: u32, height: u32) -> i32 {
    match (width, height) {
        (1600, 900) => 1,
        (1920, 1080) => 2,
        _ => 0,
    }
}

#[inline]
pub fn resolution_mode_to_index(mode: ResolutionMode) -> i32 {
    match mode {
        ResolutionMode::Dynamic => 0,
        ResolutionMode::Fixed { width: 1920, height: 1080 } => 1,
        ResolutionMode::Fixed { width: 1600, height: 900 } => 2,
        ResolutionMode::Fixed { width: 1280, height: 720 } => 3,
        ResolutionMode::Fixed { .. } => 4,
    }
}

#[inline]
pub fn index_to_resolution_mode(idx: i32, cfg: &RdpSessionConfig) -> ResolutionMode {
    match idx {
        1 => ResolutionMode::Fixed { width: 1920, height: 1080 },
        2 => ResolutionMode::Fixed { width: 1600, height: 900 },
        3 => ResolutionMode::Fixed { width: 1280, height: 720 },
        4 => ResolutionMode::Fixed {
            width: cfg.width.max(200),
            height: cfg.height.max(200),
        },
        _ => ResolutionMode::Dynamic,
    }
}

#[inline]
pub fn session_state_to_ui(state: &SessionState) -> (i32, String, String) {
    match state {
        SessionState::Disconnected => (0, "未连接".to_string(), String::new()),
        SessionState::Connecting => (1, "正在连接...".to_string(), String::new()),
        SessionState::Authenticating => (2, "身份验证中...".to_string(), String::new()),
        SessionState::Connected => (3, "已连接".to_string(), String::new()),
        SessionState::Reconnecting { attempt } => {
            (4, format!("正在重连 (#{attempt})..."), String::new())
        }
        SessionState::Failed(err) => (5, "连接失败".to_string(), err.clone()),
    }
}

#[inline]
pub fn format_backend_label(backend: ActiveRenderBackend, is_integrated: Option<bool>) -> String {
    match backend {
        ActiveRenderBackend::D3d11 => match is_integrated {
            Some(true) => "D3D11 · iGPU".to_string(),
            Some(false) => "D3D11 · dGPU".to_string(),
            None => "D3D11".to_string(),
        },
        ActiveRenderBackend::Cpu => "CPU Fallback".to_string(),
    }
}

#[inline]
pub fn surface_kind_label(kind: FrameSurfaceKind) -> &'static str {
    match kind {
        FrameSurfaceKind::BgraDirty => "BGRA Dirty",
        FrameSurfaceKind::Nv12 => "NV12 Planar",
        FrameSurfaceKind::D3d11Texture => "D3D11Tex (0-Copy)",
    }
}

/// Builds a `RdpSessionConfig` from quick-connect form inputs.
pub fn build_quick_connect_config(
    host: &str,
    port_str: &str,
    username: &str,
    password: &str,
    enable_egfx: bool,
    prefer_hw_decode: bool,
    settings: &WorkbenchSettings,
) -> RdpSessionConfig {
    let trimmed_host = host.trim();
    let host = if trimmed_host.is_empty() {
        "127.0.0.1".to_string()
    } else {
        trimmed_host.to_string()
    };
    let port = port_str.trim().parse::<u16>().unwrap_or(3389);

    RdpSessionConfig {
        host,
        port,
        username: username.trim().to_string(),
        password: password.to_string(),
        domain: None,
        width: settings.default_width,
        height: settings.default_height,
        enable_egfx,
        prefer_hw_decode,
        accept_invalid_certs: settings.default_accept_invalid_certs,
        color_depth: 32,
    }
}

/// Filters profiles by case-insensitive substring match against name, host, or username.
pub fn filter_profiles<'a>(profiles: &'a [AppProfile], query: &str) -> Vec<&'a AppProfile> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return profiles.iter().collect();
    }
    profiles
        .iter()
        .filter(|p| {
            p.name.to_lowercase().contains(&q)
                || p.session.host.to_lowercase().contains(&q)
                || p.session.username.to_lowercase().contains(&q)
        })
        .collect()
}
