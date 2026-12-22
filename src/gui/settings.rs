//! Persistent, small GUI settings (`~/.config/git2pkg/settings.json`).

use crate::gui::i18n::ThemeMode;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// Schema version of the settings file. Written by every save; a file without
/// it predates a default change and needs migration.
pub const SETTINGS_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiSettings {
    /// Version of the file.
    pub version: u32,
    pub output_dir: Option<PathBuf>,
    pub theme: Option<ThemeMode>,
    /// Last used folder for build logs (manual or automatic).
    pub last_log_dir: Option<PathBuf>,
    /// Refuse the build unless Git verifies a signature (opt-in).
    pub require_signature: Option<bool>,
    /// Build from a git archive without `.git` (opt-in).
    pub isolated_source: Option<bool>,
}

impl GuiSettings {
    /// `None` without a usable base directory: nothing is read or written then.
    pub fn config_path() -> Option<PathBuf> {
        Self::config_path_in(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }

    /// Relative values are ignored, never resolved against the working directory.
    fn config_path_in(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
        let absolute = |value: Option<&OsStr>| value.map(PathBuf::from).filter(|p| p.is_absolute());
        absolute(xdg)
            .or_else(|| absolute(home).map(|home| home.join(".config")))
            .map(|base| base.join("git2pkg/settings.json"))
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
        let Some(mut path) = Self::config_path() else {
            return Self::default();
        };
        // Earlier versions ignored XDG_CONFIG_HOME: keep reading that file
        // until the first save, so no opt-in is lost.
        if !path.exists() {
            if let Some(old) = Self::config_path_in(None, std::env::var_os("HOME").as_deref()) {
                path = old;
            }
        }
        Self::load_from(&path)
    }

    pub fn save(&self) {
        if let Some(path) = Self::config_path() {
            let _ = self.save_to(&path);
        }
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
    fn config_path_needs_an_absolute_base() {
        let os = |value: &'static str| Some(OsStr::new(value));
        assert_eq!(
            GuiSettings::config_path_in(os("/srv/cfg"), os("/home/example")),
            Some(PathBuf::from("/srv/cfg/git2pkg/settings.json"))
        );
        for xdg in [None, os(""), os("relative")] {
            assert_eq!(
                GuiSettings::config_path_in(xdg, os("/home/example")),
                Some(PathBuf::from("/home/example/.config/git2pkg/settings.json"))
            );
        }
        for home in [None, os(""), os("."), os("relative")] {
            assert_eq!(GuiSettings::config_path_in(None, home), None);
        }
    }

    #[test]
    fn settings_save_and_load() {
        let path = test_path("roundtrip");
        let settings = GuiSettings {
            version: SETTINGS_VERSION,
            output_dir: Some(PathBuf::from("/tmp/example-output")),
            theme: Some(ThemeMode::Dark),
            last_log_dir: Some(PathBuf::from("/tmp/example-logs")),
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
        fs::write(&path, r#"{"version":1,"target_image":"ubuntu:24.04"}"#).unwrap();
        let settings = GuiSettings::load_from(&path);
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert!(settings.save_to(&path));
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("target_image"), "{text}");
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
