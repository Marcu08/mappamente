//! Application configuration directory.
//!
//! Production resolves the platform directory once at startup in
//! [`ConfigDir::system`]; components receive an explicit `&ConfigDir` so tests
//! can supply a temporary directory without mutating process environment.

use std::path::{Path, PathBuf};

/// Directory holding the user-local files (`ui.conf`, `recent.json`,
/// `draft.mappa`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigDir(PathBuf);

#[cfg(all(unix, not(target_os = "macos")))]
fn unix_config_base(
    xdg_config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    xdg_config_home
        .map(PathBuf::from)
        .or_else(|| home.map(|home| PathBuf::from(home).join(".config")))
}

impl ConfigDir {
    /// Resolves the standard directory for the current platform.
    ///
    /// Returns `None` when the environment does not provide a home directory;
    /// callers then behave exactly as before, using in-memory defaults and
    /// skipping optional saves.
    #[must_use]
    pub fn system() -> Option<Self> {
        #[cfg(target_os = "windows")]
        let base = std::env::var_os("APPDATA").map(PathBuf::from);
        #[cfg(target_os = "macos")]
        let base = std::env::var_os("HOME").map(PathBuf::from);
        #[cfg(all(unix, not(target_os = "macos")))]
        let base = unix_config_base(
            std::env::var_os("XDG_CONFIG_HOME"),
            std::env::var_os("HOME"),
        );
        base.map(Self::from_base)
    }

    /// Uses an explicit directory. Intended for tests and embedders.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    /// Resolves the application sub-directory from a platform base directory.
    /// Kept separate from [`Self::system`] so the convention is testable
    /// without touching environment variables.
    #[must_use]
    pub fn from_base(base: PathBuf) -> Self {
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        let directory = base.join("mappamente");
        #[cfg(target_os = "macos")]
        let directory = base
            .join("Library")
            .join("Application Support")
            .join("mappamente");
        Self(directory)
    }

    /// Path of a file inside this directory.
    #[must_use]
    pub fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// The directory itself.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_base_follows_the_platform_convention() {
        let base = PathBuf::from("/some/base");
        let resolved = ConfigDir::from_base(base.clone());
        #[cfg(target_os = "macos")]
        assert_eq!(
            resolved.path(),
            base.join("Library")
                .join("Application Support")
                .join("mappamente")
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(resolved.path(), base.join("mappamente"));
    }

    #[test]
    fn files_are_joined_inside_the_directory() {
        let config = ConfigDir::new("custom");
        assert_eq!(config.file("ui.conf"), Path::new("custom/ui.conf"));
        assert_eq!(config.file("recent.json"), Path::new("custom/recent.json"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn unix_config_base_prefers_xdg_config_home() {
        assert_eq!(
            unix_config_base(Some("/xdg".into()), Some("/home/user".into())),
            Some(PathBuf::from("/xdg"))
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn unix_config_base_falls_back_to_home_dot_config() {
        assert_eq!(
            unix_config_base(None, Some("/home/user".into())),
            Some(PathBuf::from("/home/user/.config"))
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn unix_config_base_is_none_without_a_home() {
        assert_eq!(unix_config_base(None, None), None);
    }
}
