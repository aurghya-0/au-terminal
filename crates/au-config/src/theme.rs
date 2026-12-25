//! Theme colors: foreground/background, cursor, selection and the 16-color
//! ANSI palette.

use serde::Deserialize;

use crate::color::Color;

/// Names of the 16 ANSI palette entries, in index order (0–7 normal, 8–15
/// bright).
pub const ANSI_COLOR_NAMES: [&str; 16] = [
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "white",
    "bright_black",
    "bright_red",
    "bright_green",
    "bright_yellow",
    "bright_blue",
    "bright_magenta",
    "bright_cyan",
    "bright_white",
];

/// A fully resolved color theme.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    /// Default text color.
    pub foreground: Color,
    /// Default cell background.
    pub background: Color,
    /// Cursor color.
    pub cursor: Color,
    /// Selection overlay (alpha controls how much shows through).
    pub selection: Color,
    /// The 16 ANSI palette colors, indexed 0–15.
    pub palette: [Color; 16],
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            foreground: Color::rgb(217, 217, 217),
            background: Color::rgb(23, 23, 23),
            cursor: Color::rgb(217, 217, 217),
            selection: Color::rgba(64, 115, 217, 115),
            palette: [
                Color::rgb(0, 0, 0),
                Color::rgb(204, 48, 48),
                Color::rgb(13, 189, 120),
                Color::rgb(230, 230, 15),
                Color::rgb(36, 115, 199),
                Color::rgb(189, 64, 189),
                Color::rgb(18, 168, 204),
                Color::rgb(230, 230, 230),
                Color::rgb(102, 102, 102),
                Color::rgb(242, 77, 77),
                Color::rgb(36, 209, 140),
                Color::rgb(245, 245, 66),
                Color::rgb(59, 143, 235),
                Color::rgb(214, 112, 214),
                Color::rgb(41, 184, 219),
                Color::rgb(255, 255, 255),
            ],
        }
    }
}

/// A partial theme as written in TOML: every field is optional and parsed
/// during validation so errors can name the offending key.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RawTheme {
    foreground: Option<String>,
    background: Option<String>,
    cursor: Option<String>,
    selection: Option<String>,
    black: Option<String>,
    red: Option<String>,
    green: Option<String>,
    yellow: Option<String>,
    blue: Option<String>,
    magenta: Option<String>,
    cyan: Option<String>,
    white: Option<String>,
    bright_black: Option<String>,
    bright_red: Option<String>,
    bright_green: Option<String>,
    bright_yellow: Option<String>,
    bright_blue: Option<String>,
    bright_magenta: Option<String>,
    bright_cyan: Option<String>,
    bright_white: Option<String>,
}

impl RawTheme {
    /// Applies every present color on top of `theme`.
    ///
    /// Validation failures are turned into [`crate::ConfigError::Invalid`]
    /// with `prefix` prepended to the field name (`colors.foreground`) and the
    /// `origin` naming the file (or nothing for inline test input).
    pub(crate) fn apply(
        &self,
        theme: &mut Theme,
        prefix: &str,
        origin: &crate::Origin,
    ) -> Result<(), crate::ConfigError> {
        let field_name = |name: &str| {
            if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}.{name}")
            }
        };
        let apply_one = |slot: &mut Color,
                         raw: &Option<String>,
                         name: &str|
         -> Result<(), crate::ConfigError> {
            if let Some(text) = raw {
                *slot = Color::parse_hex(text).map_err(|err| {
                    crate::ConfigError::invalid(field_name(name), origin.clone(), err.to_string())
                })?;
            }
            Ok(())
        };
        apply_one(&mut theme.foreground, &self.foreground, "foreground")?;
        apply_one(&mut theme.background, &self.background, "background")?;
        apply_one(&mut theme.cursor, &self.cursor, "cursor")?;
        apply_one(&mut theme.selection, &self.selection, "selection")?;
        let palette = &mut theme.palette;
        apply_one(&mut palette[0], &self.black, "black")?;
        apply_one(&mut palette[1], &self.red, "red")?;
        apply_one(&mut palette[2], &self.green, "green")?;
        apply_one(&mut palette[3], &self.yellow, "yellow")?;
        apply_one(&mut palette[4], &self.blue, "blue")?;
        apply_one(&mut palette[5], &self.magenta, "magenta")?;
        apply_one(&mut palette[6], &self.cyan, "cyan")?;
        apply_one(&mut palette[7], &self.white, "white")?;
        apply_one(&mut palette[8], &self.bright_black, "bright_black")?;
        apply_one(&mut palette[9], &self.bright_red, "bright_red")?;
        apply_one(&mut palette[10], &self.bright_green, "bright_green")?;
        apply_one(&mut palette[11], &self.bright_yellow, "bright_yellow")?;
        apply_one(&mut palette[12], &self.bright_blue, "bright_blue")?;
        apply_one(&mut palette[13], &self.bright_magenta, "bright_magenta")?;
        apply_one(&mut palette[14], &self.bright_cyan, "bright_cyan")?;
        apply_one(&mut palette[15], &self.bright_white, "bright_white")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ANSI_COLOR_NAMES, RawTheme, Theme};

    #[test]
    fn default_theme_has_sixteen_palette_colors() {
        assert_eq!(ANSI_COLOR_NAMES.len(), 16);
        let theme = Theme::default();
        assert_eq!(theme.palette.len(), 16);
        assert_eq!(theme.foreground.a, 255);
        assert!(theme.selection.a < 255, "selection is translucent");
    }

    #[test]
    fn raw_theme_is_empty_by_default() {
        let raw: RawTheme = toml::from_str("").unwrap();
        let mut theme = Theme::default();
        raw.apply(&mut theme, "", &crate::Origin::default())
            .unwrap();
        assert_eq!(theme, Theme::default());
    }
}
