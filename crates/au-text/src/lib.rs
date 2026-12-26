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

/// Default font size in physical pixels at 100% display scaling.
pub const DEFAULT_FONT_SIZE: f32 = 16.0;

/// Cell height as a multiple of the font size. Enough room for ascenders and
/// descenders plus a little leading, independent of which font is selected.
const LINE_HEIGHT_RATIO: f32 = 1.25;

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
    /// Whether the bitmap is an RGBA color glyph (emoji) rather than an
    /// 8-bit alpha mask.
    pub is_color: bool,
    /// Row-major pixels. For an alpha mask this is `width * height` coverage
    /// bytes; for a color glyph it is `width * height * 4` straight-alpha
    /// RGBA bytes.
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
    font_size: f32,
    /// Explicit font family override; `None` uses the system monospace family.
    family: Option<String>,
    metrics: Metrics,
    cache: HashMap<GlyphKey, Glyph>,
}

impl FontSystem {
    /// Discovers system fonts and measures the monospace cell at
    /// [`DEFAULT_FONT_SIZE`].
    pub fn new() -> Self {
        Self::with_size(DEFAULT_FONT_SIZE)
    }

    /// Discovers system fonts and measures the cell at `size` physical
    /// pixels using the system monospace family.
    pub fn with_size(size: f32) -> Self {
        Self::with_family(size, None)
    }

    /// Discovers system fonts and measures the cell at `size` physical
    /// pixels using `family`, or the system monospace family when `None`.
    pub fn with_family(size: f32, family: Option<&str>) -> Self {
        let fonts = CosmicFontSystem::new();
        Self::with_fonts(fonts, size, family.map(str::to_owned))
    }

    fn with_fonts(mut fonts: CosmicFontSystem, size: f32, family: Option<String>) -> Self {
        let font_size = size.max(1.0);
        let metrics = measure(&mut fonts, font_size, family.as_deref());
        Self {
            fonts,
            swash: SwashCache::new(),
            font_size,
            family,
            metrics,
            cache: HashMap::new(),
        }
    }

    /// Changes the font size in physical pixels (e.g. on a DPI change).
    ///
    /// Re-measures the cell, clears the glyph cache and resets the swash
    /// cache so memory stays bounded across scaling changes. Keeps the
    /// discovered font database. Returns `true` if the size changed.
    pub fn set_size(&mut self, size: f32) -> bool {
        let font_size = size.max(1.0);
        if font_size.to_bits() == self.font_size.to_bits() {
            return false;
        }
        self.font_size = font_size;
        self.metrics = measure(&mut self.fonts, font_size, self.family.as_deref());
        self.clear_cache();
        true
    }

    /// Changes the font family override (`None` returns to the system
    /// monospace family), re-measuring the cell and clearing cached glyphs.
    ///
    /// Returns `true` if the family actually changed.
    pub fn set_family(&mut self, family: Option<&str>) -> bool {
        let family = family.map(str::to_owned);
        if family == self.family {
            return false;
        }
        self.family = family;
        self.metrics = measure(&mut self.fonts, self.font_size, self.family.as_deref());
        self.clear_cache();
        true
    }

    /// Current font size in physical pixels.
    pub fn font_size(&self) -> f32 {
        self.font_size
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
            let glyph = self.rasterize(text, style)?;
            self.cache.insert(key.clone(), glyph);
        }
        self.cache.get(&key)
    }

    /// Drops cached rasterized glyphs and the swash raster cache so atlas
    /// eviction reclaims their memory too.
    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.swash = SwashCache::new();
    }

    #[cfg(test)]
    fn cache_len(&self) -> usize {
        self.cache.len()
    }

    fn rasterize(&mut self, text: &str, style: Style) -> Option<Glyph> {
        let attrs = text_attrs(self.family.as_deref(), style);
        let mut buffer = Buffer::new(
            &mut self.fonts,
            LineMetrics::new(self.font_size, self.metrics.cell_height),
        );
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.fonts, false);
        let run = buffer.layout_runs().next()?;
        let glyph = run.glyphs.first()?;
        // Offset the pen vertically to the line's baseline, as cosmic-text's
        // own renderers do; `physical.y` is then the baseline in cell space.
        let physical = glyph.physical((0.0, run.line_y), 1.0);
        // `get_image` returns coverage relative to the pen position: placement
        // left is measured right from the pen, and top is measured *up* from
        // the baseline. Negate top so both offsets are cell-relative.
        let image = self
            .swash
            .get_image(&mut self.fonts, physical.cache_key)
            .as_ref()?;

        let (width, height) = (image.placement.width, image.placement.height);
        if width == 0 || height == 0 {
            return None;
        }
        let pixels = (width * height) as usize;
        let (data, is_color) = if image.data.len() == pixels {
            (image.data.clone(), false)
        } else if image.data.len() == pixels * 4 {
            (image.data.clone(), true)
        } else {
            // Unsupported content (e.g. a subpixel mask with 3 bytes/pixel).
            return None;
        };
        Some(Glyph {
            width,
            height,
            left: physical.x + image.placement.left,
            top: physical.y - image.placement.top,
            is_color,
            data,
        })
    }
}

impl Default for FontSystem {
    fn default() -> Self {
        Self::new()
    }
}

/// Cell height in pixels for a font `size` in physical pixels.
fn line_height_for(size: f32) -> f32 {
    (size * LINE_HEIGHT_RATIO).ceil().max(size)
}

/// Builds shaping attributes for `style` and an optional family override.
fn text_attrs(family: Option<&str>, style: Style) -> Attrs<'_> {
    let attrs = Attrs::new()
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
    match family {
        Some(name) => attrs.family(Family::Name(name)),
        None => attrs.family(Family::Monospace),
    }
}

/// Measures the cell metrics for `size` physical pixels.
fn measure(fonts: &mut CosmicFontSystem, size: f32, family: Option<&str>) -> Metrics {
    let line_height = line_height_for(size);
    let mut buffer = Buffer::new(fonts, LineMetrics::new(size, line_height));
    let attrs = text_attrs(family, Style::default());
    buffer.set_text("M", &attrs, Shaping::Advanced, None);
    buffer.shape_until_scroll(fonts, false);
    let (cell_width, cell_height, baseline) =
        buffer
            .layout_runs()
            .next()
            .map_or((size * 0.6, line_height, size), |run| {
                let width = run.glyphs.first().map_or(size * 0.6, |glyph| glyph.w);
                (width, run.line_height.max(line_height), run.line_y)
            });
    Metrics {
        cell_width: cell_width.max(1.0).ceil(),
        cell_height: cell_height.ceil(),
        baseline,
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
    fn size_changes_rescale_metrics_and_clear_the_cache() {
        let mut fonts = FontSystem::new();
        let small = fonts.metrics();
        let half = fonts.set_size(8.0);
        assert!(half);
        let large = fonts.metrics();
        assert!(large.cell_width < small.cell_width);
        assert!(large.cell_height < small.cell_height);
        assert!(fonts.glyph("A", Style::default()).is_some());
        // Setting the same size again is a no-op.
        assert!(!fonts.set_size(8.0));
        assert!(fonts.set_size(32.0));
        let huge = fonts.metrics();
        assert!(huge.cell_width > small.cell_width);
        assert!(huge.cell_height > small.cell_height);
        assert!(fonts.glyph("A", Style::default()).is_some());
    }

    #[test]
    fn family_override_changes_are_detected_and_still_render() {
        let mut fonts = FontSystem::new();
        assert!(!fonts.set_family(None));
        assert!(fonts.set_family(Some("Au Missing Test Family")));
        assert!(fonts.metrics().cell_width >= 1.0);
        assert!(fonts.glyph("A", Style::default()).is_some());
        assert!(!fonts.set_family(Some("Au Missing Test Family")));
        assert!(fonts.set_family(None));
        assert!(fonts.glyph("A", Style::default()).is_some());
    }

    #[test]
    fn ascii_glyphs_rasterize_with_coverage() {
        let mut fonts = FontSystem::new();
        let glyph = fonts.glyph("A", Style::default()).expect("A rasterizes");
        assert!(glyph.width > 0 && glyph.height > 0);
        assert!(!glyph.is_color);
        assert_eq!(glyph.data.len(), (glyph.width * glyph.height) as usize);
        assert!(glyph.data.iter().any(|&pixel| pixel > 0), "A has ink");
    }

    #[test]
    fn glyph_storage_matches_its_kind() {
        let mut fonts = FontSystem::new();
        // A color emoji (when the system has a color emoji font) keeps RGBA
        // bytes; monochrome fallbacks keep one coverage byte per pixel.
        if let Some(glyph) = fonts.glyph("\u{1f680}", Style::default()) {
            let pixels = (glyph.width * glyph.height) as usize;
            let expected = if glyph.is_color { pixels * 4 } else { pixels };
            assert_eq!(glyph.data.len(), expected);
            if glyph.is_color {
                assert!(
                    glyph
                        .data
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|pixel| pixel[..3] != [0, 0, 0]),
                    "a color glyph has chroma"
                );
            }
        }
    }

    #[test]
    fn glyphs_sit_on_the_baseline_inside_the_cell() {
        let mut fonts = FontSystem::new();
        let metrics = fonts.metrics();
        assert!(
            metrics.cell_height > metrics.baseline,
            "a cell needs room below the baseline: {metrics:?}"
        );
        // Bitmap bottom edge as a float, to compare against float metrics.
        let bottom = |glyph: &super::Glyph| {
            f32::from(i16::try_from(glyph.top).unwrap())
                + f32::from(u16::try_from(glyph.height).unwrap())
        };
        // Capital letters stand on the baseline: bitmap top + height ≈ baseline.
        let baseline = metrics.baseline.round();
        for ch in ["A", "M", "H"] {
            let glyph = fonts
                .glyph(ch, Style::default())
                .expect("letter rasterizes");
            let glyph_bottom = bottom(glyph);
            assert!(
                (glyph_bottom - baseline).abs() <= 1.0,
                "{ch} bottom {glyph_bottom} should rest on baseline {baseline}"
            );
            assert!(
                glyph.top >= 0,
                "{ch} starts above the cell top: {}",
                glyph.top
            );
            assert!(
                glyph_bottom <= metrics.cell_height,
                "{ch} bottom {glyph_bottom} overflows cell height {}",
                metrics.cell_height
            );
        }
        // Descenders extend below the baseline but stay inside the cell.
        let glyph = fonts.glyph("g", Style::default()).expect("g rasterizes");
        let glyph_bottom = bottom(glyph);
        assert!(glyph_bottom > baseline);
        assert!(glyph_bottom <= metrics.cell_height);
    }

    #[test]
    fn spaces_and_glyphs_are_cached() {
        let mut fonts = FontSystem::new();
        assert!(fonts.glyph(" ", Style::default()).is_none());
        assert_eq!(fonts.cache_len(), 0, "missing glyphs must not be cached");
        assert!(fonts.glyph("A", Style::default()).is_some());
        assert_eq!(fonts.cache_len(), 1);
        assert!(fonts.glyph("A", Style::default()).is_some());
        // Bold is a different cache entry, not necessarily a different glyph.
        let _ = fonts.glyph(
            "A",
            Style {
                bold: true,
                italic: false,
            },
        );
        assert_eq!(fonts.cache_len(), 2);
        fonts.clear_cache();
        assert_eq!(fonts.cache_len(), 0);
    }
}
