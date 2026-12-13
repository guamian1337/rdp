//! Persistent JSON storage for saved RDP connection profiles and workbench settings.

use std::path::{Path, PathBuf};

use rdp_core::AppProfile;
use rdp_ui::WorkbenchSettings;
use tracing::warn;

use crate::logging::app_data_dir;

fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, contents)?;
    std::fs::rename(&tmp_path, path)
}

pub fn profiles_file_path() -> PathBuf {
    app_data_dir().join("profiles.json")
}

pub fn settings_file_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

pub fn load_profiles_or_default() -> Vec<AppProfile> {
    let path = profiles_file_path();
    load_profiles_from(&path).unwrap_or_else(|| {
        let mut default_profile = AppProfile::default_local_test();
        default_profile.name = "本地测试 (127.0.0.1)".to_string();
        vec![default_profile]
    })
}

pub fn load_profiles_from(path: &Path) -> Option<Vec<AppProfile>> {
    let raw = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Vec<AppProfile>>(&raw) {
        Ok(list) if !list.is_empty() => Some(list),
        Ok(_) => None,
        Err(err) => {
            warn!(error = %err, path = %path.display(), "Failed to parse profiles.json");
            None
        }
    }
}

pub fn save_profiles(profiles: &[AppProfile]) {
    let path = profiles_file_path();
    if let Err(err) = save_profiles_to(&path, profiles) {
        warn!(error = %err, path = %path.display(), "Failed to persist profiles.json");
    }
}

pub fn save_profiles_to(path: &Path, profiles: &[AppProfile]) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(profiles).map_err(std::io::Error::other)?;
    write_atomic(path, &json)
}

pub fn load_settings_or_default() -> WorkbenchSettings {
    let path = settings_file_path();
    load_settings_from(&path).unwrap_or_default()
}

pub fn load_settings_from(path: &Path) -> Option<WorkbenchSettings> {
    let raw = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<WorkbenchSettings>(&raw) {
        Ok(settings) => Some(settings),
        Err(err) => {
            warn!(error = %err, path = %path.display(), "Failed to parse settings.json");
            None
        }
    }
}

pub fn save_settings(settings: &WorkbenchSettings) {
    let path = settings_file_path();
    if let Err(err) = save_settings_to(&path, settings) {
        warn!(error = %err, path = %path.display(), "Failed to persist settings.json");
    }
}

pub fn save_settings_to(path: &Path, settings: &WorkbenchSettings) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(settings).map_err(std::io::Error::other)?;
    write_atomic(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_profiles_and_settings_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rdp_storage_test_{}", std::process::id()));
        let profiles_path = dir.join("profiles.json");
        let settings_path = dir.join("settings.json");

        let profiles = vec![AppProfile::default_local_test()];
        save_profiles_to(&profiles_path, &profiles).expect("save profiles");
        let loaded_profiles = load_profiles_from(&profiles_path).expect("load profiles");
        assert_eq!(loaded_profiles, profiles);
        assert!(!profiles_path.with_extension("json.tmp").exists());

        let mut settings = WorkbenchSettings::default();
        settings.dark_theme = false;
        settings.default_width = 1600;
        settings.default_height = 900;
        save_settings_to(&settings_path, &settings).expect("save settings");
        let loaded_settings = load_settings_from(&settings_path).expect("load settings");
        assert_eq!(loaded_settings, settings);
        assert!(!settings_path.with_extension("json.tmp").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
