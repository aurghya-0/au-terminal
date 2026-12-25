//! TOML configuration, defaults, paths, themes and hot reload for
//! au-terminal.
//!
//! # Example
//!
//! ```toml
//! [general]
//! shell = "pwsh.exe"
//! shell_args = ["-NoLogo"]
//! working_directory = "~"
//! scrollback = 10000          # lines; 0 disables history (max 1_000_000)
//! cursor_blink = true
//! wheel_scroll_lines = 3      # 1..=100
//! option_as_meta = "none"     # macOS: "none" | "left" | "right" | "both"
//!
//! [font]
//! family = "Cascadia Mono"    # omit for the platform default
//! size = 16.0                 # 4.0..=128.0
//!
//! [clipboard]
//! osc52 = "deny"              # "deny" | "allow" | "ask"
//!
//! # Optional: start from a theme file (relative paths resolve against the
//! # config file's directory; `~` expands to the home directory). Inline
//! # `[colors]` entries override the theme file.
//! theme = "themes/dark.toml"
//!
//! [colors]
//! foreground = "#d9d9d9"
//! background = "#171717"
//! cursor = "#d9d9d9"
//! selection = "#4073d973"     # #RRGGBB or #RRGGBBAA
//! red = "#cc3030"
//! bright_blue = "#3b8feb"
//! ```
//!
//! A theme file uses the same color keys without the `[colors]` table:
//!
//! ```toml
//! background = "#101010"
//! foreground = "#e0e0e0"
//! ```
//!
//! Missing keys keep their defaults, so partial configs and theme files are
//! valid. Unknown keys are rejected to catch typos.

mod color;
mod paths;
mod theme;
mod watch;

use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub use color::{Color, ColorError};
pub use paths::{config_dir, default_config_path, expand_tilde, home_dir};
use theme::RawTheme;
pub use theme::{ANSI_COLOR_NAMES, Theme};
pub use watch::{ConfigWatcher, WatchError, watch};

/// Default scrollback capacity in lines.
pub const DEFAULT_SCROLLBACK: usize = 10_000;
/// Upper bound accepted for `general.scrollback`.
pub const MAX_SCROLLBACK: usize = 1_000_000;
/// Default font size in physical-independent pixels.
pub const DEFAULT_FONT_SIZE: f32 = 16.0;
/// Smallest accepted `font.size`.
pub const MIN_FONT_SIZE: f32 = 4.0;
/// Largest accepted `font.size`.
pub const MAX_FONT_SIZE: f32 = 128.0;
/// Default number of lines scrolled per wheel notch.
pub const DEFAULT_WHEEL_SCROLL_LINES: usize = 3;
/// Largest accepted `general.wheel_scroll_lines`.
pub const MAX_WHEEL_SCROLL_LINES: usize = 100;

/// Fully validated configuration with defaults filled in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    /// Shell, working directory, scrollback and interaction defaults.
    pub general: GeneralConfig,
    /// Font selection and size.
    pub font: FontConfig,
    /// Resolved color theme.
    pub colors: Theme,
    /// Clipboard policy.
    pub clipboard: ClipboardConfig,
    /// Resolved path of the theme file loaded, when `theme` was set.
    pub theme_path: Option<PathBuf>,
}

/// How the macOS Option key is interpreted.
///
/// `None` keeps the normal macOS behavior (Option composes characters and
/// dead keys). `Left`, `Right` and `Both` treat the selected Option key(s)
/// as Alt/Meta, so terminal input receives an `ESC` prefix instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OptionAsMeta {
    /// Option composes characters and dead keys.
    #[default]
    None,
    /// Left Option acts as Meta.
    Left,
    /// Right Option acts as Meta.
    Right,
    /// Both Option keys act as Meta.
    Both,
}

/// General terminal and session settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneralConfig {
    /// Explicit shell executable; `None` auto-detects the platform shell.
    pub shell: Option<String>,
    /// Arguments passed to `shell` (ignored when `shell` is `None`).
    pub shell_args: Vec<String>,
    /// Initial working directory; `None` inherits the process directory.
    pub working_directory: Option<PathBuf>,
    /// Scrollback capacity in lines (`0` disables scrollback).
    pub scrollback: usize,
    /// Whether the cursor blinks.
    pub cursor_blink: bool,
    /// Lines scrolled per wheel notch.
    pub wheel_scroll_lines: usize,
    /// macOS Option-as-Meta behavior (ignored on other platforms).
    pub option_as_meta: OptionAsMeta,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            shell: None,
            shell_args: Vec::new(),
            working_directory: None,
            scrollback: DEFAULT_SCROLLBACK,
            cursor_blink: true,
            wheel_scroll_lines: DEFAULT_WHEEL_SCROLL_LINES,
            option_as_meta: OptionAsMeta::None,
        }
    }
}

/// Font selection and size.
#[derive(Clone, Debug, PartialEq)]
pub struct FontConfig {
    /// Font family override; `None` uses the platform default.
    pub family: Option<String>,
    /// Font size before display scale is applied.
    pub size: f32,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: None,
            size: DEFAULT_FONT_SIZE,
        }
    }
}

/// Policy for OSC 52 clipboard reads and writes.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Osc52Policy {
    /// Ignore OSC 52 requests (default).
    #[default]
    Deny,
    /// Apply OSC 52 requests without asking.
    Allow,
    /// Ask the user before each request (fallback behavior is decided by the
    /// application layer).
    Ask,
}

/// Clipboard-related settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClipboardConfig {
    /// OSC 52 policy.
    pub osc52: Osc52Policy,
}

/// Where a piece of configuration came from, used to make errors actionable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Origin(Option<PathBuf>);

impl Origin {
    /// Creates an origin for configuration read from `path`.
    #[must_use]
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self(Some(path.into()))
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(path) => write!(f, " in `{}`", path.display()),
            None => Ok(()),
        }
    }
}

/// Errors raised while reading or validating configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The config or theme file could not be read.
    #[error("could not read config file `{path}`: {source}")]
    Read {
        /// File that could not be read.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The file was not valid TOML or had the wrong shape.
    #[error("invalid TOML{origin}: {source}")]
    Syntax {
        /// File the invalid TOML came from.
        origin: Origin,
        /// Parser error with line and column (boxed to keep errors small).
        #[source]
        source: Box<toml::de::Error>,
    },
    /// A field had a valid TOML type but an invalid value.
    #[error("invalid config value for `{field}`{origin}: {message}")]
    Invalid {
        /// Dotted field path (for example `colors.foreground`).
        field: String,
        /// File the value came from.
        origin: Origin,
        /// Why the value was rejected.
        message: String,
    },
}

impl ConfigError {
    fn invalid(field: String, origin: Origin, message: String) -> Self {
        Self::Invalid {
            field,
            origin,
            message,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawConfig {
    general: RawGeneral,
    font: RawFont,
    colors: RawTheme,
    clipboard: RawClipboard,
    theme: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawGeneral {
    shell: Option<String>,
    shell_args: Vec<String>,
    working_directory: Option<String>,
    scrollback: usize,
    cursor_blink: bool,
    wheel_scroll_lines: usize,
    option_as_meta: String,
}

impl Default for RawGeneral {
    fn default() -> Self {
        Self {
            shell: None,
            shell_args: Vec::new(),
            working_directory: None,
            scrollback: DEFAULT_SCROLLBACK,
            cursor_blink: true,
            wheel_scroll_lines: DEFAULT_WHEEL_SCROLL_LINES,
            option_as_meta: "none".to_owned(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawFont {
    family: Option<String>,
    #[serde(deserialize_with = "de_font_size")]
    size: f64,
}

impl Default for RawFont {
    fn default() -> Self {
        Self {
            family: None,
            size: f64::from(DEFAULT_FONT_SIZE),
        }
    }
}

/// Accepts both TOML integers (`size = 16`) and floats (`size = 16.0`).
fn de_font_size<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Number {
        Float(f64),
        Int(i64),
    }
    match Number::deserialize(deserializer)? {
        Number::Float(value) => Ok(value),
        Number::Int(value) => value
            .to_string()
            .parse::<f64>()
            .map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawClipboard {
    osc52: Osc52Policy,
}

impl Config {
    /// Parses and validates configuration from TOML text.
    ///
    /// Theme paths are resolved relative to the current working directory
    /// because there is no config file location; use [`Self::load_file`]
    /// when reading from disk.
    ///
    /// # Errors
    /// Returns [`ConfigError`] for TOML syntax errors, unknown keys, or
    /// invalid values.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        Self::parse_with_origin(text, Origin::default(), None)
    }

    /// Reads, parses and validates a config file.
    ///
    /// Relative `theme` paths resolve against the config file's directory.
    ///
    /// # Errors
    /// Returns [`ConfigError`] when the file cannot be read or is invalid.
    pub fn load_file(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse_with_origin(&text, Origin::path(path), path.parent())
    }

    fn parse_with_origin(
        text: &str,
        origin: Origin,
        base_dir: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text).map_err(|source| ConfigError::Syntax {
            origin: origin.clone(),
            source: Box::new(source),
        })?;

        let general = validate_general(raw.general, &origin)?;
        let font = validate_font(raw.font, &origin)?;

        let mut colors = Theme::default();
        let mut loaded_theme_path = None;
        if let Some(theme_path) = raw.theme {
            let theme_path = theme_path.trim();
            if theme_path.is_empty() {
                return Err(ConfigError::invalid(
                    "theme".to_owned(),
                    origin,
                    "theme path must not be empty".to_owned(),
                ));
            }
            let resolved = resolve_config_relative(theme_path, base_dir);
            loaded_theme_path = Some(resolved.clone());
            let theme_origin = Origin::path(&resolved);
            let theme_text =
                std::fs::read_to_string(&resolved).map_err(|source| ConfigError::Read {
                    path: resolved.clone(),
                    source,
                })?;
            let raw_theme: RawTheme =
                toml::from_str(&theme_text).map_err(|source| ConfigError::Syntax {
                    origin: theme_origin.clone(),
                    source: Box::new(source),
                })?;
            raw_theme.apply(&mut colors, "", &theme_origin)?;
        }
        raw.colors.apply(&mut colors, "colors", &origin)?;

        Ok(Self {
            general,
            font,
            colors,
            clipboard: ClipboardConfig {
                osc52: raw.clipboard.osc52,
            },
            theme_path: loaded_theme_path,
        })
    }
}

/// Loads configuration from `path`, or from the platform default path when
/// `path` is `None`.
///
/// A missing default file is not an error (defaults are returned), but a
/// missing file explicitly requested with `Some(path)` is.
///
/// # Errors
/// Returns [`ConfigError`] when the file cannot be read or is invalid.
pub fn load(path: Option<&Path>) -> Result<Config, ConfigError> {
    if let Some(path) = path {
        return Config::load_file(path);
    }
    let path = default_config_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => Config::parse_with_origin(&text, Origin::path(&path), path.parent()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Config::default()),
        Err(source) => Err(ConfigError::Read { path, source }),
    }
}

fn validate_general(raw: RawGeneral, origin: &Origin) -> Result<GeneralConfig, ConfigError> {
    let shell = match raw.shell {
        Some(shell) => {
            let shell = shell.trim();
            if shell.is_empty() {
                return Err(ConfigError::invalid(
                    "general.shell".to_owned(),
                    origin.clone(),
                    "shell must not be empty".to_owned(),
                ));
            }
            Some(shell.to_owned())
        }
        None => None,
    };
    let working_directory = match raw.working_directory {
        Some(dir) => {
            let dir = dir.trim();
            if dir.is_empty() {
                return Err(ConfigError::invalid(
                    "general.working_directory".to_owned(),
                    origin.clone(),
                    "working directory must not be empty".to_owned(),
                ));
            }
            Some(PathBuf::from(dir))
        }
        None => None,
    };
    if raw.scrollback > MAX_SCROLLBACK {
        return Err(ConfigError::invalid(
            "general.scrollback".to_owned(),
            origin.clone(),
            format!(
                "must be at most {MAX_SCROLLBACK} lines (got {})",
                raw.scrollback
            ),
        ));
    }
    if !(1..=MAX_WHEEL_SCROLL_LINES).contains(&raw.wheel_scroll_lines) {
        return Err(ConfigError::invalid(
            "general.wheel_scroll_lines".to_owned(),
            origin.clone(),
            format!("must be between 1 and {MAX_WHEEL_SCROLL_LINES}"),
        ));
    }
    let option_as_meta = match raw.option_as_meta.trim().to_ascii_lowercase().as_str() {
        "none" => OptionAsMeta::None,
        "left" => OptionAsMeta::Left,
        "right" => OptionAsMeta::Right,
        "both" => OptionAsMeta::Both,
        _ => {
            return Err(ConfigError::invalid(
                "general.option_as_meta".to_owned(),
                origin.clone(),
                "must be one of \"none\", \"left\", \"right\", \"both\"".to_owned(),
            ));
        }
    };
    Ok(GeneralConfig {
        shell,
        shell_args: raw.shell_args,
        working_directory,
        scrollback: raw.scrollback,
        cursor_blink: raw.cursor_blink,
        wheel_scroll_lines: raw.wheel_scroll_lines,
        option_as_meta,
    })
}

fn validate_font(raw: RawFont, origin: &Origin) -> Result<FontConfig, ConfigError> {
    let family = match raw.family {
        Some(family) => {
            let family = family.trim();
            if family.is_empty() {
                return Err(ConfigError::invalid(
                    "font.family".to_owned(),
                    origin.clone(),
                    "font family must not be empty".to_owned(),
                ));
            }
            Some(family.to_owned())
        }
        None => None,
    };
    let size_range = f64::from(MIN_FONT_SIZE)..=f64::from(MAX_FONT_SIZE);
    if !raw.size.is_finite() || !size_range.contains(&raw.size) {
        return Err(ConfigError::invalid(
            "font.size".to_owned(),
            origin.clone(),
            format!(
                "must be between {MIN_FONT_SIZE} and {MAX_FONT_SIZE} (got {})",
                raw.size
            ),
        ));
    }
    // Range-checked to 4.0..=128.0, so the narrowing cast cannot overflow.
    #[allow(clippy::cast_possible_truncation)]
    let size = raw.size as f32;
    Ok(FontConfig { family, size })
}

/// Resolves a path from the config file: accept absolute paths, `~`, or a
/// path relative to the directory containing the config file.
fn resolve_config_relative(raw: &str, base_dir: Option<&Path>) -> PathBuf {
    let expanded = expand_tilde(raw);
    if expanded.is_absolute() {
        return expanded;
    }
    match base_dir {
        Some(dir) => dir.join(expanded),
        None => expanded,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = format!(
                "au-config-test-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, contents: &str) -> PathBuf {
            let path = self.0.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn default_config_matches_documented_defaults() {
        let config = Config::default();
        assert_eq!(config.general, GeneralConfig::default());
        assert_eq!(config.general.shell, None);
        assert_eq!(config.general.scrollback, 10_000);
        assert!(config.general.cursor_blink);
        assert_eq!(config.general.wheel_scroll_lines, 3);
        assert_eq!(config.general.option_as_meta, OptionAsMeta::None);
        assert_eq!(config.font.family, None);
        assert_eq!(config.font.size, 16.0);
        assert_eq!(config.clipboard.osc52, Osc52Policy::Deny);
        assert_eq!(config.colors, Theme::default());
        assert_eq!(config.theme_path, None);
        assert_eq!(Config::parse("").unwrap(), config);
    }

    #[test]
    fn parses_a_full_config() {
        let config = Config::parse(
            r##"
            [general]
            shell = "  /bin/zsh  "
            shell_args = ["-l"]
            working_directory = "/tmp"
            scrollback = 0
            cursor_blink = false
            wheel_scroll_lines = 5
            option_as_meta = "both"

            [font]
            family = " JetBrains Mono "
            size = 18

            [clipboard]
            osc52 = "allow"

            [colors]
            foreground = "#ff0000"
            background = "#00ff0080"
            red = "#111111"
            bright_white = "#eeeeee"
            "##,
        )
        .unwrap();
        assert_eq!(config.general.shell.as_deref(), Some("/bin/zsh"));
        assert_eq!(config.general.shell_args, ["-l"]);
        assert_eq!(
            config.general.working_directory,
            Some(PathBuf::from("/tmp"))
        );
        assert_eq!(config.general.scrollback, 0);
        assert!(!config.general.cursor_blink);
        assert_eq!(config.general.wheel_scroll_lines, 5);
        assert_eq!(config.general.option_as_meta, OptionAsMeta::Both);
        assert_eq!(config.font.family.as_deref(), Some("JetBrains Mono"));
        assert_eq!(config.font.size, 18.0);
        assert_eq!(config.clipboard.osc52, Osc52Policy::Allow);
        assert_eq!(config.colors.foreground, Color::rgb(255, 0, 0));
        assert_eq!(config.colors.background, Color::rgba(0, 255, 0, 0x80));
        assert_eq!(config.colors.palette[1], Color::rgb(0x11, 0x11, 0x11));
        assert_eq!(config.colors.palette[15], Color::rgb(0xee, 0xee, 0xee));
        // Unspecified colors keep their defaults.
        assert_eq!(config.colors.palette[2], Theme::default().palette[2]);
    }

    #[test]
    fn option_as_meta_accepts_each_mode_case_insensitively() {
        for (text, expected) in [
            ("none", OptionAsMeta::None),
            ("Left", OptionAsMeta::Left),
            ("right", OptionAsMeta::Right),
            (" both ", OptionAsMeta::Both),
        ] {
            let config = Config::parse(&format!("[general]\noption_as_meta = \"{text}\""))
                .expect("valid option_as_meta");
            assert_eq!(config.general.option_as_meta, expected);
        }
    }

    #[test]
    fn accepts_float_and_integer_font_sizes() {
        assert_eq!(
            Config::parse("[font]\nsize = 16.5").unwrap().font.size,
            16.5
        );
        assert_eq!(Config::parse("[font]\nsize = 16").unwrap().font.size, 16.0);
    }

    #[test]
    fn parses_all_osc52_policies() {
        for (text, policy) in [
            ("deny", Osc52Policy::Deny),
            ("allow", Osc52Policy::Allow),
            ("ask", Osc52Policy::Ask),
        ] {
            let config = Config::parse(&format!("[clipboard]\nosc52 = \"{text}\"")).unwrap();
            assert_eq!(config.clipboard.osc52, policy);
        }
        let err = Config::parse("[clipboard]\nosc52 = \"maybe\"").unwrap_err();
        assert!(
            matches!(&err, ConfigError::Syntax { .. })
                && err.to_string().contains("unknown variant"),
            "{err}"
        );
    }

    #[test]
    fn unknown_keys_are_rejected_in_every_table() {
        for text in [
            "bogus = 1",
            "[general]\nbogus = 1",
            "[font]\nbogus = 1",
            "[clipboard]\nbogus = 1",
            "[colors]\nbogus = \"#ffffff\"",
        ] {
            let err = Config::parse(text).unwrap_err();
            let message = err.to_string();
            assert!(message.contains("unknown field"), "{text}: {message}");
        }
    }

    #[test]
    fn syntax_errors_are_reported_as_syntax() {
        let err = Config::parse("[general\nscrollback = 5").unwrap_err();
        assert!(matches!(err, ConfigError::Syntax { .. }), "{err}");
        assert!(err.to_string().contains("invalid TOML"), "{err}");
    }

    #[test]
    fn invalid_colors_name_the_field() {
        let err = Config::parse("[colors]\nforeground = \"red\"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("colors.foreground"), "{err}");
        assert!(err.contains("#RRGGBB"), "{err}");
    }

    #[test]
    fn validates_ranges_and_non_empty_strings() {
        let cases = [
            ("[general]\nscrollback = 1000001", "general.scrollback"),
            (
                "[general]\nwheel_scroll_lines = 0",
                "general.wheel_scroll_lines",
            ),
            (
                "[general]\nwheel_scroll_lines = 101",
                "general.wheel_scroll_lines",
            ),
            ("[general]\nshell = \"   \"", "general.shell"),
            (
                "[general]\nworking_directory = \"\"",
                "general.working_directory",
            ),
            (
                "[general]\noption_as_meta = \"sometimes\"",
                "general.option_as_meta",
            ),
            ("[font]\nsize = 3.9", "font.size"),
            ("[font]\nsize = 128.1", "font.size"),
            ("[font]\nsize = nan", "font.size"),
            ("[font]\nsize = inf", "font.size"),
            ("[font]\nfamily = \"\"", "font.family"),
        ];
        for (text, field) in cases {
            let err = Config::parse(text).unwrap_err().to_string();
            assert!(err.contains(field), "{text}: {err}");
        }
        // Boundary values are accepted.
        assert_eq!(
            Config::parse("[font]\nsize = 128").unwrap().font.size,
            128.0
        );
        assert_eq!(
            Config::parse("[general]\nscrollback = 1000000")
                .unwrap()
                .general
                .scrollback,
            1_000_000
        );
    }

    #[test]
    fn loads_theme_file_relative_to_config_and_applies_inline_overrides() {
        let dir = TempDir::new();
        dir.write(
            "themes/dark.toml",
            r##"
            background = "#101010"
            foreground = "#e0e0e0"
            blue = "#0000ff"
            "##,
        );
        let config_path = dir.write(
            "config.toml",
            r##"
            theme = "themes/dark.toml"

            [colors]
            foreground = "#ffffff"
            "##,
        );
        let config = Config::load_file(&config_path).unwrap();
        assert_eq!(config.colors.background, Color::rgb(0x10, 0x10, 0x10));
        assert_eq!(config.colors.foreground, Color::rgb(0xff, 0xff, 0xff));
        assert_eq!(config.colors.palette[4], Color::rgb(0, 0, 0xff));
        assert_eq!(config.colors.palette[1], Theme::default().palette[1]);
        assert_eq!(
            config.theme_path,
            Some(dir.0.join("themes").join("dark.toml"))
        );
    }

    #[test]
    fn theme_errors_point_at_the_theme_file() {
        let dir = TempDir::new();
        let theme_path = dir.write("theme.toml", "background = \"nope\"\n");
        let config_path = dir.write("config.toml", "theme = \"theme.toml\"\n");
        let err = Config::load_file(&config_path).unwrap_err().to_string();
        assert!(err.contains("background"), "{err}");
        assert!(
            err.contains(
                &theme_path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            ),
            "{err}"
        );

        dir.write("bad.toml", "[unterminated\n");
        let config_path = dir.write("config.toml", "theme = \"bad.toml\"\n");
        let err = Config::load_file(&config_path).unwrap_err();
        assert!(matches!(err, ConfigError::Syntax { .. }), "{err}");
        let message = err.to_string();
        assert!(message.contains("bad.toml"), "{message}");
    }

    #[test]
    fn missing_theme_and_empty_theme_path_are_errors() {
        let dir = TempDir::new();
        let config_path = dir.write("config.toml", "theme = \"missing.toml\"\n");
        let err = Config::load_file(&config_path).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }), "{err}");
        assert!(err.to_string().contains("missing.toml"), "{err}");

        let err = Config::parse("theme = \"  \"").unwrap_err().to_string();
        assert!(err.contains("theme"), "{err}");
    }

    #[test]
    fn loads_or_reports_missing_files() {
        let dir = TempDir::new();
        let missing = dir.0.join("nope.toml");
        let err = Config::load_file(&missing).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }), "{err}");
        let err = load(Some(&missing)).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }), "{err}");

        let path = dir.write("config.toml", "[general]\nscrollback = 42\n");
        assert_eq!(load(Some(&path)).unwrap().general.scrollback, 42);
    }
}
