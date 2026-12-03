//! Persistent, small GUI settings (`~/.config/git2pkg/settings.json`).

use crate::gui::i18n::ThemeMode;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiSettings {
    pub output_dir: Option<PathBuf>,
    pub theme: Option<ThemeMode>,
    /// Last used folder for build logs (manual or automatic).
    pub last_log_dir: Option<PathBuf>,
    /// Optional target release as a container image (e.g. `ubuntu:24.04`).
    pub target_image: Option<String>,
    /// Package version without the Git snapshot suffix.
    pub clean_version: Option<bool>,
}

impl GuiSettings {
    pub fn config_path() -> PathBuf {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join(".config/git2pkg/settings.json")
    }

    pub fn load_from(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|content| serde_json::from_str::<Self>(&content).ok())
            .unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> bool {
        if let Some(parent) = path.parent() {
            if fs::create_dir_all(parent).is_err() {
                return false;
            }
        }
        let Some(json) = serde_json::to_string_pretty(self).ok() else {
            return false;
        };
        // Write alongside first, then replace: an abort or a full disk
        // must not destroy the only settings file.
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        true
    }

    pub fn load() -> Self {
        Self::load_from(&Self::config_path())
    }

    pub fn save(&self) {
        let _ = self.save_to(&Self::config_path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "git2pkg-settings-{}-{}.json",
            name,
            std::process::id()
        ))
    }

    #[test]
    fn settings_save_and_load() {
        let path = test_path("roundtrip");
        let settings = GuiSettings {
            output_dir: Some(PathBuf::from("/tmp/example-output")),
            theme: Some(ThemeMode::Dark),
            last_log_dir: Some(PathBuf::from("/tmp/example-logs")),
            target_image: Some("ubuntu:24.04".to_string()),
            clean_version: Some(true),
        };
        assert!(settings.save_to(&path));
        assert_eq!(GuiSettings::load_from(&path), settings);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn settings_fallback_for_missing_or_broken_file() {
        let path = test_path("fallback");
        let _ = fs::remove_file(&path);
        assert_eq!(GuiSettings::load_from(&path), GuiSettings::default());

        fs::write(&path, "{ this is not json").unwrap();
        assert_eq!(GuiSettings::load_from(&path), GuiSettings::default());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn settings_empty_file_uses_defaults() {
        let path = test_path("empty");
        fs::write(&path, "").unwrap();
        assert_eq!(GuiSettings::load_from(&path), GuiSettings::default());
        let _ = fs::remove_file(path);
    }
}
