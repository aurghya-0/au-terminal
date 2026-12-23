//! Font discovery, shaping, metrics and fallback for au-terminal.
//!
//! The monospace cell metrics come from the system's default monospace font.
//! Glyphs are shaped with cosmic-text (which also handles fallback for
//! missing characters) and rasterized with swash into 8-bit alpha coverage,
//! which `au-render` packs into its glyph atlas.
//!
//! Rasterized glyphs are cached per text cluster and style, so the expensive
//! shaping path only runs once for every distinct character combination the
//! terminal ever displays.

use std::collections::HashMap;

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem as CosmicFontSystem, Metrics as LineMetrics, Shaping,
    SwashCache, fontdb,
};

/// Font size in physical pixels.
const FONT_SIZE: f32 = 16.0;

/// Cell metrics in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    /// Advance width of one monospace cell.
    pub cell_width: f32,
    /// Height of one cell.
    pub cell_height: f32,
    /// Distance from the cell top to the text baseline.
    pub baseline: f32,
}

/// Glyph style variants; each gets its own rasterization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    /// Use a bold face.
    pub bold: bool,
    /// Use an italic face.
    pub italic: bool,
}

/// A rasterized glyph: alpha coverage plus its offset from the cell origin.
#[derive(Clone, Debug)]
pub struct Glyph {
    /// Bitmap width in pixels.
    pub width: u32,
    /// Bitmap height in pixels.
    pub height: u32,
    /// Horizontal offset of the bitmap from the cell's left edge.
    pub left: i32,
    /// Vertical offset of the bitmap from the cell's top edge.
    pub top: i32,
    /// Row-major alpha coverage, `width * height` bytes.
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct GlyphKey {
    text: String,
    style: Style,
}

/// Font stack plus a cache of rasterized glyphs.
pub struct FontSystem {
    fonts: CosmicFontSystem,
    swash: SwashCache,
    metrics: Metrics,
    cache: HashMap<GlyphKey, Option<Glyph>>,
}

impl FontSystem {
    /// Discovers system fonts and measures the monospace cell.
    pub fn new() -> Self {
        let mut fonts = CosmicFontSystem::new();
        let mut buffer = Buffer::new(&mut fonts, LineMetrics::new(FONT_SIZE, FONT_SIZE));
        buffer.set_text(
            "M",
            &Attrs::new().family(Family::Monospace),
            Shaping::Advanced,
            None,
        );
        buffer.shape_until_scroll(&mut fonts, false);
        let (cell_width, line_height, baseline) =
            buffer
                .layout_runs()
                .next()
                .map_or((FONT_SIZE * 0.6, FONT_SIZE, FONT_SIZE), |run| {
                    let width = run.glyphs.first().map_or(FONT_SIZE * 0.6, |glyph| glyph.w);
                    (width, run.line_height.max(FONT_SIZE), run.line_y)
                });
        Self {
            fonts,
            swash: SwashCache::new(),
            metrics: Metrics {
                cell_width: cell_width.max(1.0).ceil(),
                cell_height: line_height.ceil(),
                baseline,
            },
            cache: HashMap::new(),
        }
    }

    /// Cell metrics in physical pixels.
    pub fn metrics(&self) -> Metrics {
        self.metrics
    }

    /// Shapes and rasterizes one cell's text (`ch` plus any combining marks).
    ///
    /// Returns `None` for whitespace and characters no font can draw.
    pub fn glyph(&mut self, text: &str, style: Style) -> Option<&Glyph> {
        let key = GlyphKey {
            text: text.to_string(),
            style,
        };
        if !self.cache.contains_key(&key) {
            let glyph = self.rasterize(text, style);
            self.cache.insert(key.clone(), glyph);
        }
        self.cache.get(&key).and_then(Option::as_ref)
    }

    fn rasterize(&mut self, text: &str, style: Style) -> Option<Glyph> {
        let attrs = Attrs::new()
            .family(Family::Monospace)
            .weight(if style.bold {
                fontdb::Weight::BOLD
            } else {
                fontdb::Weight::NORMAL
            })
            .style(if style.italic {
                fontdb::Style::Italic
            } else {
                fontdb::Style::Normal
            });
        let mut buffer = Buffer::new(
            &mut self.fonts,
            LineMetrics::new(FONT_SIZE, self.metrics.cell_height),
        );
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.fonts, false);
        let run = buffer.layout_runs().next()?;
        let glyph = run.glyphs.first()?;
        let physical = glyph.physical((0.0, 0.0), 1.0);
        // `get_image` returns coverage relative to the pen (baseline) position.
        let image = self
            .swash
            .get_image(&mut self.fonts, physical.cache_key)
            .as_ref()?;

        let (width, height) = (image.placement.width, image.placement.height);
        if width == 0 || height == 0 {
            return None;
        }
        let pixels = (width * height) as usize;
        let data = if image.data.len() == pixels {
            image.data.clone()
        } else if image.data.len() == pixels * 4 {
            // Color glyph (emoji): keep the alpha channel until the atlas
            // can store color.
            image
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[3])
                .collect()
        } else {
            return None;
        };
        Some(Glyph {
            width,
            height,
            left: physical.x + image.placement.left,
            top: physical.y + image.placement.top,
            data,
        })
    }
}

impl Default for FontSystem {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{FontSystem, Style};

    #[test]
    fn metrics_are_positive_and_monospace() {
        let metrics = FontSystem::new().metrics();
        assert!(metrics.cell_width >= 1.0);
        assert!(metrics.cell_height >= 1.0);
        assert!(metrics.baseline > 0.0);
    }

    #[test]
    fn ascii_glyphs_rasterize_with_coverage() {
        let mut fonts = FontSystem::new();
        let glyph = fonts.glyph("A", Style::default()).expect("A rasterizes");
        assert!(glyph.width > 0 && glyph.height > 0);
        assert_eq!(glyph.data.len(), (glyph.width * glyph.height) as usize);
        assert!(glyph.data.iter().any(|&pixel| pixel > 0), "A has ink");
    }

    #[test]
    fn spaces_and_glyphs_are_cached() {
        let mut fonts = FontSystem::new();
        assert!(fonts.glyph(" ", Style::default()).is_none());
        assert!(fonts.glyph("A", Style::default()).is_some());
        assert!(fonts.glyph("A", Style::default()).is_some());
        // Bold is a different cache entry, not necessarily a different glyph.
        let _ = fonts.glyph(
            "A",
            Style {
                bold: true,
                italic: false,
            },
        );
    }
}
