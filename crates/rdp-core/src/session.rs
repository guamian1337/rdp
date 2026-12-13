use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::gpu::{ActiveRenderBackend, D3d11DeviceHandle};
use crate::presenter::InputEvent;
use crate::surface::{FrameSurface, SharedDibBuffer};

/// Connection and codec settings for an RDP session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RdpSessionConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub domain: Option<String>,
    pub width: u32,
    pub height: u32,
    /// Enable MS-RDPEGFX (Graphics Pipeline Extension) dynamic virtual channel.
    pub enable_egfx: bool,
    /// Prefer D3D11VA hardware decoding for EGFX H.264/AVC420 streams when a shared
    /// `ID3D11Device` is available.
    pub prefer_hw_decode: bool,
    /// Accept self-signed / untrusted TLS certificates (useful for localhost / LAN hosts).
    pub accept_invalid_certs: bool,
    /// Requested color depth in bits per pixel (typically 32).
    pub color_depth: u8,
}

impl Default for RdpSessionConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 3389,
            username: String::new(),
            password: String::new(),
            domain: None,
            width: 1920,
            height: 1080,
            enable_egfx: true,
            prefer_hw_decode: true,
            accept_invalid_certs: true,
            color_depth: 32,
        }
    }
}

impl RdpSessionConfig {
    /// Default local test configuration (`127.0.0.1:3389`, user `bgi`, pass `123456`).
    pub fn local_test() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 3389,
            username: "bgi".to_string(),
            password: "123456".to_string(),
            domain: None,
            width: 1920,
            height: 1080,
            enable_egfx: true,
            prefer_hw_decode: true,
            accept_invalid_certs: true,
            color_depth: 32,
        }
    }

    pub fn socket_addr_string(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Lifecycle state of an RDP session.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SessionState {
    #[default]
    Disconnected,
    Connecting,
    Authenticating,
    Connected,
    Reconnecting {
        attempt: u32,
    },
    Failed(String),
}

impl SessionState {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected)
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Disconnected => "Disconnected",
            Self::Connecting => "Connecting...",
            Self::Authenticating => "Authenticating...",
            Self::Connected => "Connected",
            Self::Reconnecting { .. } => "Reconnecting...",
            Self::Failed(_) => "Failed",
        }
    }
}

/// Runtime telemetry snapshot displayed in the Slint status bar / diagnostics module.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionMetrics {
    pub fps: f32,
    pub present_time_ms: f32,
    pub bandwidth_kbps: f32,
    pub egfx_active: bool,
    pub hw_decode_active: bool,
    pub active_backend: ActiveRenderBackend,
    pub remote_width: u32,
    pub remote_height: u32,
    pub gpu_name: String,
    pub frames_presented: u64,
    pub frames_dropped: u64,
    #[serde(default)]
    pub h264_updates: u64,
    #[serde(default)]
    pub bitmap_updates: u64,
    #[serde(default)]
    pub last_codec: String,
    #[serde(default)]
    pub decoder_name: String,
}

/// Commands sent from the UI/app coordinator to `rdp-client`.
#[derive(Debug, Clone)]
pub enum RdpCommand {
    Connect(RdpSessionConfig),
    Disconnect,
    Input(InputEvent),
    Resize { width: u32, height: u32 },
    SendCtrlAltDel,
    /// Shares (or clears) the presenter's `ID3D11Device` for zero-copy D3D11VA decoding.
    AttachD3d11Device(Option<D3d11DeviceHandle>),
    AttachSharedDib(Option<Arc<Mutex<SharedDibBuffer>>>),
}

/// Server-side hardware pointer update emitted by `rdp-client`.
#[derive(Debug, Clone)]
pub enum PointerUpdate {
    Default,
    Hidden,
    Position { x: u16, y: u16 },
    Bitmap {
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: Arc<[u8]>,
    },
}

/// Events emitted by `rdp-client` back to the app/UI/presenter loop.
#[derive(Debug, Clone)]
pub enum RdpEvent {
    StateChanged(SessionState),
    Frame(FrameSurface),
    Pointer(PointerUpdate),
    Metrics(SessionMetrics),
    DesktopResized { width: u32, height: u32 },
    Error(String),
}
