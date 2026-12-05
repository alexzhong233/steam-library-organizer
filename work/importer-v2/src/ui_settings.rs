//! UI preferences kept on disk so upgrades / cache clears / machine changes
//! do not reset the theme or the AI endpoint. Port of `ui_settings.go`.
//!
//! The API key is stored in plaintext in a private file (0600 / dir 0700), the
//! same trade-off the user accepted for the single-file desktop build.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::shared::write_json_atomic;

/// Only guards this file's read-modify-write; it must not share a lock with
/// the GUI state (see `guiState.mu` in the Go version).
static UI_SETTINGS_MU: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub theme: String,
    pub ai_url: String,
    pub model: String,
    pub api_key: String,
}

impl UiSettings {
    fn with_defaults() -> Self {
        Self {
            theme: "dark".to_string(),
            ..Default::default()
        }
    }
}

/// `None` means "field not submitted", `Some("")` means "clear this field".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettingsPatch {
    pub theme: Option<String>,
    pub ai_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
}

pub fn ui_settings_path(home: &Path) -> PathBuf {
    home.join("ui-settings.json")
}

fn apply_string(map: &serde_json::Map<String, Value>, key: &str, target: &mut String) {
    if let Some(Value::String(value)) = map.get(key) {
        *target = value.clone();
    }
}

/// Tolerant loader: a broken file or a single bad field falls back to the
/// defaults instead of taking down the GUI (same as Go's ignored Unmarshal).
pub fn load_ui_settings(home: &Path) -> UiSettings {
    let mut settings = UiSettings::with_defaults();
    if let Ok(bytes) = fs::read(ui_settings_path(home)) {
        if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) {
            apply_string(&map, "theme", &mut settings.theme);
            apply_string(&map, "ai_url", &mut settings.ai_url);
            apply_string(&map, "model", &mut settings.model);
            apply_string(&map, "api_key", &mut settings.api_key);
        }
    }
    if settings.theme != "light" {
        settings.theme = "dark".to_string();
    }
    settings
}

pub fn save_ui_settings(home: &Path, settings: &UiSettings) -> Result<(), String> {
    write_json_atomic(&ui_settings_path(home), settings)
}

/// Merge a partial update into the on-disk value and write it back.
pub fn merge_ui_settings(home: &Path, patch: UiSettingsPatch) -> Result<UiSettings, String> {
    // Go's sync.Mutex does not poison; recover the guard if a previous holder
    // panicked so a panic cannot permanently wedge the settings API.
    let _guard = UI_SETTINGS_MU.lock().unwrap_or_else(|e| e.into_inner());
    let mut current = load_ui_settings(home);
    if let Some(theme) = patch.theme {
        current.theme = if theme == "light" {
            "light".to_string()
        } else {
            "dark".to_string()
        };
    }
    if let Some(url) = patch.ai_url {
        current.ai_url = url.trim().to_string();
    }
    if let Some(model) = patch.model {
        current.model = model.trim().to_string();
    }
    if let Some(key) = patch.api_key {
        current.api_key = key.trim().to_string();
    }
    save_ui_settings(home, &current)?;
    Ok(current)
}
