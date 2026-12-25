//! Embedded application icon from `assets/icon-256.png`.
//!
//! The PNG is decoded once at startup into the RGBA form expected by
//! `winit::window::Icon` so every window gets the same titlebar/taskbar icon
//! without reading files at runtime.

use std::io::Cursor;

use winit::window::{Icon, WindowAttributes};

/// Bundled 256×256 RGBA application icon.
const ICON_PNG: &[u8] = include_bytes!("../../../assets/icon-256.png");

/// Decoded RGBA icon ready for `winit`.
#[derive(Debug, PartialEq, Eq)]
struct DecodedIcon {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
}

/// Errors while decoding the embedded icon.
#[derive(Debug, thiserror::Error)]
enum IconError {
    /// PNG decoding failed.
    #[error("PNG decode failed: {0}")]
    Png(#[from] png::DecodingError),
    /// Decoder could not size the output buffer.
    #[error("icon is too large to decode")]
    TooLarge,
    /// Embedded icon is not in the expected format.
    #[error("expected 8-bit RGBA icon, got {color:?} at {depth:?}")]
    UnsupportedFormat {
        color: png::ColorType,
        depth: png::BitDepth,
    },
    /// Decoded buffer does not match the reported dimensions.
    #[error("decoded icon dimensions do not match byte count")]
    BadDimensions,
}

/// Decodes the embedded application icon once per app startup.
pub(crate) fn window_icon() -> Option<Icon> {
    let decoded = match decode_icon(ICON_PNG) {
        Ok(decoded) => decoded,
        Err(err) => {
            tracing::warn!(%err, "could not load embedded window icon");
            return None;
        }
    };
    match Icon::from_rgba(decoded.rgba, decoded.width, decoded.height) {
        Ok(icon) => Some(icon),
        Err(err) => {
            tracing::warn!(%err, "could not create window icon");
            None
        }
    }
}

/// Attaches the icon to window attributes; Windows also receives a large
/// taskbar icon, while X11 uses the window icon and Wayland/macOS ignore
/// window-provided icons (packaging supplies desktop/bundle icons later).
pub(crate) fn apply_to_window(
    attributes: WindowAttributes,
    icon: Option<&Icon>,
) -> WindowAttributes {
    let Some(icon) = icon else {
        return attributes;
    };
    let attributes = attributes.with_window_icon(Some(icon.clone()));
    #[cfg(target_os = "windows")]
    let attributes = {
        use winit::platform::windows::WindowAttributesExtWindows;
        attributes.with_taskbar_icon(Some(icon.clone()))
    };
    attributes
}

fn decode_icon(bytes: &[u8]) -> Result<DecodedIcon, IconError> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::ALPHA | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let capacity = reader.output_buffer_size().ok_or(IconError::TooLarge)?;
    let mut buffer = vec![0; capacity];
    let info = reader.next_frame(&mut buffer)?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return Err(IconError::UnsupportedFormat {
            color: info.color_type,
            depth: info.bit_depth,
        });
    }
    buffer.truncate(info.buffer_size());
    let expected = usize::try_from(info.width)
        .ok()
        .and_then(|width| {
            usize::try_from(info.height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(IconError::BadDimensions)?;
    if buffer.len() != expected {
        return Err(IconError::BadDimensions);
    }
    Ok(DecodedIcon {
        rgba: buffer,
        width: info.width,
        height: info.height,
    })
}

#[cfg(test)]
mod tests {
    use super::{ICON_PNG, decode_icon};

    #[test]
    fn embedded_icon_decodes_to_rgba_with_transparent_corner() {
        let decoded = decode_icon(ICON_PNG).unwrap();
        assert_eq!(decoded.width, 256);
        assert_eq!(decoded.height, 256);
        assert_eq!(decoded.rgba.len(), 256 * 256 * 4);
        assert_eq!(
            decoded.rgba[3], 0,
            "rounded tile corner should be transparent"
        );
        let center = (128 * 256 + 128) * 4;
        assert!(decoded.rgba[center + 3] > 0, "icon center should be opaque");
    }

    #[test]
    fn invalid_icon_data_is_rejected() {
        assert!(decode_icon(b"not a png").is_err());
    }

    #[test]
    fn embedded_icon_builds_a_winit_icon() {
        assert!(super::window_icon().is_some());
    }
}
