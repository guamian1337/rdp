use serde::{Deserialize, Serialize};

use crate::gpu::RenderBackend;
use crate::presenter::ScaleMode;
use crate::session::RdpSessionConfig;

/// Identifier for top-level application modules in the extensible Slint shell.
///
/// Built-in variants cover core RDP functionality, while [`Self::Custom`] allows
/// adding arbitrary non-RDP modules in the future without breaking existing code.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AppModuleId {
    #[default]
    RemoteDesktop,
    Profiles,
    Settings,
    Diagnostics,
    Custom(String),
}

impl AppModuleId {
    pub fn as_str(&self) -> &str {
        match self {
            Self::RemoteDesktop => "remote-desktop",
            Self::Profiles => "profiles",
            Self::Settings => "settings",
            Self::Diagnostics => "diagnostics",
            Self::Custom(id) => id.as_str(),
        }
    }

    pub fn from_id_str(id: &str) -> Self {
        match id {
            "remote-desktop" => Self::RemoteDesktop,
            "profiles" => Self::Profiles,
            "settings" => Self::Settings,
            "diagnostics" => Self::Diagnostics,
            other => Self::Custom(other.to_string()),
        }
    }
}

/// Metadata describing a sidebar/navigation module in the Slint application shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleDescriptor {
    pub id: AppModuleId,
    pub title: String,
    pub icon: String,
    /// Whether this module hosts the native Win32 child `HWND` RDP viewport.
    /// When switching to any module with `requires_native_viewport == false`, the host
    /// MUST hide the child `HWND` (`set_visible(false)`) to avoid airspace overlap.
    pub requires_native_viewport: bool,
    pub order: i32,
    pub enabled: bool,
}

/// Returns the default set of built-in application modules.
pub fn default_modules() -> Vec<ModuleDescriptor> {
    vec![
        ModuleDescriptor {
            id: AppModuleId::RemoteDesktop,
            title: "Remote Desktop".to_string(),
            icon: "monitor".to_string(),
            requires_native_viewport: true,
            order: 0,
            enabled: true,
        },
        ModuleDescriptor {
            id: AppModuleId::Profiles,
            title: "Profiles".to_string(),
            icon: "bookmark".to_string(),
            requires_native_viewport: false,
            order: 10,
            enabled: true,
        },
        ModuleDescriptor {
            id: AppModuleId::Settings,
            title: "Settings".to_string(),
            icon: "sliders".to_string(),
            requires_native_viewport: false,
            order: 20,
            enabled: true,
        },
        ModuleDescriptor {
            id: AppModuleId::Diagnostics,
            title: "Diagnostics".to_string(),
            icon: "activity".to_string(),
            requires_native_viewport: false,
            order: 30,
            enabled: true,
        },
    ]
}

/// Saved connection profile combining RDP session parameters and viewport preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppProfile {
    pub id: String,
    pub name: String,
    pub session: RdpSessionConfig,
    pub scale_mode: ScaleMode,
    pub render_backend: RenderBackend,
}

impl AppProfile {
    /// Built-in default local test profile (`127.0.0.1:3389`, user `bgi`, pass `123456`).
    pub fn default_local_test() -> Self {
        Self {
            id: "local-test".to_string(),
            name: "Local Windows RDP (127.0.0.1)".to_string(),
            session: RdpSessionConfig::local_test(),
            scale_mode: ScaleMode::Original,
            render_backend: RenderBackend::AutoD3d11,
        }
    }
}

impl Default for AppProfile {
    fn default() -> Self {
        Self::default_local_test()
    }
}
