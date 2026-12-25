//! RGBA colors and `#RRGGBB` / `#RRGGBBAA` parsing.

use std::fmt;

/// An 8-bit per channel RGBA color, stored in sRGB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
    /// Alpha channel (255 = opaque).
    pub a: u8,
}

impl Color {
    /// Creates an opaque color from RGB channels.
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self {
            r,
            g,
            b,
            a: u8::MAX,
        }
    }

    /// Creates a color from all four channels.
    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parses `#RRGGBB` (opaque) or `#RRGGBBAA`.
    ///
    /// Surrounding whitespace and hex letter case are ignored.
    ///
    /// # Errors
    /// Returns [`ColorError`] when the string is not a 6- or 8-digit hex
    /// color with a leading `#`.
    pub fn parse_hex(text: &str) -> Result<Self, ColorError> {
        let trimmed = text.trim();
        let Some(hex) = trimmed.strip_prefix('#') else {
            return Err(ColorError(trimmed.to_owned()));
        };
        if !matches!(hex.len(), 6 | 8) || !hex.is_ascii() {
            return Err(ColorError(trimmed.to_owned()));
        }
        let channel = |start: usize| {
            u8::from_str_radix(&hex[start..start + 2], 16)
                .map_err(|_| ColorError(trimmed.to_owned()))
        };
        let r = channel(0)?;
        let g = channel(2)?;
        let b = channel(4)?;
        let a = if hex.len() == 8 { channel(6)? } else { u8::MAX };
        Ok(Self { r, g, b, a })
    }

    /// Converts to sRGB floats in `0.0..=1.0`, as consumed by the renderer.
    #[must_use]
    pub fn to_f32(self) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            f32::from(self.a) / 255.0,
        ]
    }
}

/// Error returned when a color string is malformed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected `#RRGGBB` or `#RRGGBBAA`, got `{0}`")]
pub struct ColorError(pub String);

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "#{:02x}{:02x}{:02x}{:02x}",
            self.r, self.g, self.b, self.a
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Color;

    #[test]
    fn parses_rgb_and_rgba_hex() {
        assert_eq!(Color::parse_hex("#ff8000"), Ok(Color::rgb(255, 128, 0)));
        assert_eq!(
            Color::parse_hex("  #0a0B0c0D "),
            Ok(Color::rgba(10, 11, 12, 13))
        );
    }

    #[test]
    fn rejects_malformed_colors_with_the_original_text() {
        for bad in ["ff0000", "#fff", "#gg0000", "#1234567", "#12345g"] {
            let err = Color::parse_hex(bad).expect_err(bad);
            assert!(err.to_string().contains(bad.trim()), "{err}");
        }
    }

    #[test]
    fn converts_to_srgb_floats() {
        assert_eq!(Color::rgb(255, 0, 51).to_f32(), [1.0, 0.0, 0.2, 1.0]);
        assert_eq!(Color::rgba(0, 0, 0, 0).to_f32(), [0.0, 0.0, 0.0, 0.0]);
    }
}
