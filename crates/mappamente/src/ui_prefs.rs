//! Small, user-local UI preferences.
//!
//! This file only stores view preferences (theme, grid, motion). It never
//! stores map data or API keys and lives in the platform config directory, not
//! next to `.mappa` files.

use std::fs;

use mappamente_core::theme::Palette;

use crate::config::ConfigDir;

/// View preferences persisted between sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiPrefs {
    /// Manual theme choice; `None` follows the OS on the next new map.
    pub theme: Option<String>,
    /// Whether the dot grid is visible.
    pub grid: bool,
    /// Whether short transitions are enabled.
    pub animations: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            theme: None,
            grid: true,
            animations: true,
        }
    }
}

impl UiPrefs {
    /// Loads preferences from `config`, falling back to defaults on any error.
    #[must_use]
    pub fn load_in(config: Option<&ConfigDir>) -> Self {
        let Some(path) = config.map(|dir| dir.file("ui.conf")) else {
            return Self::default();
        };
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut prefs = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim().trim_start_matches('\u{feff}') {
                "theme" => {
                    let valid = Palette::NAMES
                        .iter()
                        .find(|name| name.eq_ignore_ascii_case(value));
                    prefs.theme = valid.map(|name| (*name).to_owned());
                }
                "grid" => prefs.grid = value != "off",
                "animations" => prefs.animations = value != "off",
                _ => {}
            }
        }
        prefs
    }

    /// Saves preferences to `config`. Filesystem errors are intentionally
    /// ignored: they must never block the editor.
    pub fn save_in(&self, config: Option<&ConfigDir>) {
        let Some(path) = config.map(|dir| dir.file("ui.conf")) else {
            return;
        };
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let theme = self.theme.as_deref().unwrap_or("system");
        let text = format!(
            "theme={theme}\ngrid={}\nanimations={}\n",
            if self.grid { "on" } else { "off" },
            if self.animations { "on" } else { "off" }
        );
        let _ = fs::write(path, text);
    }

    /// Resolves the theme for a new or welcome map.
    #[must_use]
    pub fn theme_or(&self, system_theme: Option<&str>) -> String {
        self.theme
            .clone()
            .or_else(|| system_theme.map(str::to_owned))
            .unwrap_or_else(|| "dark".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_round_trip_in_an_explicit_directory() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-prefs-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        let config = ConfigDir::new(&directory);
        let prefs = UiPrefs {
            theme: Some("ocean".to_owned()),
            grid: false,
            animations: false,
        };

        prefs.save_in(Some(&config));
        let loaded = UiPrefs::load_in(Some(&config));

        assert_eq!(loaded, prefs);
        assert!(directory.join("ui.conf").is_file());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn missing_directory_falls_back_to_defaults() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-prefs-missing-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        let config = ConfigDir::new(&directory);
        assert_eq!(UiPrefs::load_in(Some(&config)), UiPrefs::default());
        assert!(!directory.exists());
        assert_eq!(UiPrefs::load_in(None), UiPrefs::default());
    }

    #[test]
    fn defaults_and_theme_resolution() {
        let prefs = UiPrefs::default();
        assert!(prefs.grid);
        assert!(prefs.animations);
        assert_eq!(prefs.theme_or(Some("light")), "light");
        assert_eq!(prefs.theme_or(None), "dark");

        let manual = UiPrefs {
            theme: Some("paper".to_owned()),
            ..UiPrefs::default()
        };
        assert_eq!(manual.theme_or(Some("dark")), "paper");
    }
}
