//! Persistent, small GUI settings (`~/.config/git2pkg/settings.json`).

use crate::gui::i18n::ThemeMode;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Schema version of the settings file. Written by every save; a file without
/// it predates a default change and needs migration.
pub const SETTINGS_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiSettings {
    /// Version of the file. Files without it predate the clean-version default,
    /// so a stored `false` there is not a user decision.
    pub version: u32,
    pub output_dir: Option<PathBuf>,
    pub theme: Option<ThemeMode>,
    /// Last used folder for build logs (manual or automatic).
    pub last_log_dir: Option<PathBuf>,
    /// Package version without the Git snapshot suffix.
    pub clean_version: Option<bool>,
    /// Refuse the build unless Git verifies a signature (opt-in).
    pub require_signature: Option<bool>,
    /// Build from a git archive without `.git` (opt-in).
    pub isolated_source: Option<bool>,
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
            .migrated()
    }

    /// An older file was written while the clean-version option defaulted to
    /// off, so its stored `false` never came from the user. Clearing it lets
    /// the current default (on) apply; a later save records the real choice.
    fn migrated(mut self) -> Self {
        if self.version < SETTINGS_VERSION {
            self.clean_version = None;
        }
        self
    }

    pub fn save_to(&self, path: &Path) -> bool {
        if let Some(parent) = path.parent() {
            if fs::create_dir_all(parent).is_err() {
                return false;
            }
        }
        let mut current = self.clone();
        current.version = SETTINGS_VERSION;
        let Some(json) = serde_json::to_string_pretty(&current).ok() else {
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
            version: SETTINGS_VERSION,
            output_dir: Some(PathBuf::from("/tmp/example-output")),
            theme: Some(ThemeMode::Dark),
            last_log_dir: Some(PathBuf::from("/tmp/example-logs")),
            clean_version: Some(true),
            require_signature: Some(true),
            isolated_source: Some(false),
        };
        assert!(settings.save_to(&path));
        assert_eq!(GuiSettings::load_from(&path), settings);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn an_old_target_release_setting_is_ignored_and_not_rewritten() {
        let path = test_path("old-target");
        fs::write(
            &path,
            r#"{"version":1,"target_image":"ubuntu:24.04","clean_version":true}"#,
        )
        .unwrap();
        let settings = GuiSettings::load_from(&path);
        assert_eq!(settings.clean_version, Some(true));
        assert!(settings.save_to(&path));
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("target_image"), "{text}");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn an_older_settings_file_does_not_force_the_clean_version_off() {
        let path = test_path("old-clean");
        fs::write(&path, r#"{"clean_version": false}"#).unwrap();
        let settings = GuiSettings::load_from(&path);
        assert_eq!(settings.clean_version, None);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn a_saved_clean_version_choice_survives() {
        let path = test_path("new-clean");
        let settings = GuiSettings {
            clean_version: Some(false),
            ..GuiSettings::default()
        };
        assert!(settings.save_to(&path));
        let loaded = GuiSettings::load_from(&path);
        assert_eq!(loaded.version, SETTINGS_VERSION);
        assert_eq!(loaded.clean_version, Some(false));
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
