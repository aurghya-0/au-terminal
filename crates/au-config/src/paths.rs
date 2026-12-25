//! Per-platform config paths and leading-tilde expansion.

use std::path::{Path, PathBuf};

/// Directory that holds `config.toml` and user theme files.
///
/// - Windows: `%APPDATA%\au` (falling back to `%USERPROFILE%\AppData\Roaming\au`)
/// - macOS: `~/Library/Application Support/au`
/// - Linux/BSD: `$XDG_CONFIG_HOME/au` or `~/.config/au`
///
/// If the relevant environment variables are unset, this falls back to a
/// relative `au` directory.
#[must_use]
pub fn config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(appdata).join("au");
        }
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Roaming")
                .join("au");
        }
        PathBuf::from("au")
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("au");
        }
        PathBuf::from("au")
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("au");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".config").join("au");
        }
        PathBuf::from("au")
    }
}

/// Path to the default configuration file (`<config_dir>/config.toml`).
#[must_use]
pub fn default_config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Returns the user's home directory from the platform environment.
#[must_use]
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let key = "USERPROFILE";
    #[cfg(not(windows))]
    let key = "HOME";
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Expands a leading `~` or `~/…` to the user's home directory.
///
/// Any other path (including `~otheruser/...`) is returned unchanged.
#[must_use]
pub fn expand_tilde(raw: &str) -> PathBuf {
    expand_tilde_with(raw, home_dir().as_deref())
}

/// Pure helper behind [`expand_tilde`], testable without touching the
/// environment.
fn expand_tilde_with(raw: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(raw);
    };
    if raw == "~" {
        return home.to_path_buf();
    }
    let rest = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"));
    match rest {
        Some(rest) => home.join(rest),
        None => PathBuf::from(raw),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{config_dir, default_config_path, expand_tilde_with};

    #[test]
    fn config_file_lives_inside_config_dir() {
        assert_eq!(default_config_path(), config_dir().join("config.toml"));
        assert!(config_dir().file_name().is_some_and(|n| n == "au"));
    }

    #[test]
    fn expands_home_shorthand_only() {
        let home = Path::new("/home/tester");
        assert_eq!(
            expand_tilde_with("~", Some(home)),
            PathBuf::from("/home/tester")
        );
        assert_eq!(
            expand_tilde_with("~/themes/dark.toml", Some(home)),
            PathBuf::from("/home/tester/themes/dark.toml")
        );
        assert_eq!(
            expand_tilde_with("themes/dark.toml", Some(home)),
            PathBuf::from("themes/dark.toml")
        );
        assert_eq!(
            expand_tilde_with("~other/x", Some(home)),
            PathBuf::from("~other/x")
        );
        assert_eq!(expand_tilde_with("~/x", None), PathBuf::from("~/x"));
    }
}
