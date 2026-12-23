//! Throwaway CPU text view for M1/M2.
//!
//! Draws a [`au_core::Screen`] as monospace text with a bitmap font into a
//! `softbuffer` surface. This is intentionally temporary: the real GPU
//! renderer is `au-render` (M3).

use std::num::NonZeroU32;
use std::sync::Arc;

use au_core::{Color, Screen};
use font8x8::UnicodeFonts;
use winit::window::Window;

/// Bitmap font magnification: 8x8 glyphs become 16x16 cells.
const GLYPH_SCALE: usize = 2;
/// Cell size in physical pixels. `GLYPH_SCALE` is 2, so the cast is exact.
#[allow(clippy::cast_possible_truncation)]
pub(crate) const CELL_WIDTH: u32 = 8 * GLYPH_SCALE as u32;
/// Cell size in physical pixels. `GLYPH_SCALE` is 2, so the cast is exact.
#[allow(clippy::cast_possible_truncation)]
pub(crate) const CELL_HEIGHT: u32 = 8 * GLYPH_SCALE as u32;

const BACKGROUND: u32 = 0x0018_1818;
const FOREGROUND: u32 = 0x00D8_D8D8;

/// The xterm 16-color palette.
const BASIC_COLORS: [u32; 16] = [
    0x0000_0000,
    0x00CD_3131,
    0x000D_BC79,
    0x00E5_E510,
    0x0024_72C8,
    0x00BC_3FBC,
    0x0011_A8CD,
    0x00E5_E5E5,
    0x0066_6666,
    0x00F1_4C4C,
    0x0023_D18B,
    0x00F5_F543,
    0x003B_8EEA,
    0x00D6_70D6,
    0x0029_B8DB,
    0x00FF_FFFF,
];

/// The 256-color palette levels used by the 6x6x6 cube.
const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// A CPU-rendered text surface.
pub(crate) struct View {
    // Field order matters: the surface must be dropped before the context.
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    _context: softbuffer::Context<Arc<Window>>,
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
}

impl View {
    /// Creates the view for `window`, or `None` if the surface cannot be
    /// created (the app keeps running without text output).
    pub(crate) fn new(window: &Arc<Window>) -> Option<Self> {
        let context = match softbuffer::Context::new(Arc::clone(window)) {
            Ok(context) => context,
            Err(err) => {
                tracing::warn!(%err, "softbuffer context creation failed");
                return None;
            }
        };
        let surface = match softbuffer::Surface::new(&context, Arc::clone(window)) {
            Ok(surface) => surface,
            Err(err) => {
                tracing::warn!(%err, "softbuffer surface creation failed");
                return None;
            }
        };
        let size = window.inner_size();
        let mut view = Self {
            surface,
            _context: context,
            width: size.width,
            height: size.height,
            cols: 0,
            rows: 0,
        };
        view.resize(size.width, size.height);
        Some(view)
    }

    /// Number of columns the current width fits.
    pub(crate) fn cols(&self) -> u16 {
        self.cols
    }

    /// Number of rows the current height fits.
    pub(crate) fn rows(&self) -> u16 {
        self.rows
    }

    /// Reallocates the surface for a new window size.
    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.cols = u16::try_from(width / CELL_WIDTH).unwrap_or(u16::MAX);
        self.rows = u16::try_from(height / CELL_HEIGHT).unwrap_or(u16::MAX);
        if let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) {
            let _ = self.surface.resize(w, h);
        }
    }

    /// Paints `screen` into the surface and presents it.
    pub(crate) fn draw(&mut self, screen: &Screen) {
        let (width, height) = (self.width, self.height);
        if width == 0 || height == 0 {
            return;
        }
        let Ok(mut buffer) = self.surface.buffer_mut() else {
            return;
        };
        buffer.fill(BACKGROUND);

        let stride = width as usize;
        let rows = (height / CELL_HEIGHT).min(u32::from(screen.rows()));
        let cols = (width / CELL_WIDTH).min(u32::from(screen.cols()));
        let cursor = screen.cursor();
        let cursor_visible = screen.modes().cursor_visible;

        for row in 0..rows {
            for col in 0..cols {
                let cell = screen.cell(
                    u16::try_from(row).expect("fits in u16"),
                    u16::try_from(col).expect("fits in u16"),
                );
                if cell.wide_tail {
                    continue;
                }
                let mut fg = color(cell.fg, FOREGROUND);
                let mut bg = color(cell.bg, BACKGROUND);
                if cell.attrs.reverse {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cell.attrs.bold {
                    fg = brighten(fg);
                }
                let on_cursor =
                    cursor_visible && u32::from(cursor.row) == row && u32::from(cursor.col) == col;
                if on_cursor {
                    std::mem::swap(&mut fg, &mut bg);
                }
                draw_glyph(
                    &mut buffer,
                    stride,
                    col as usize,
                    row as usize,
                    cell.ch,
                    fg,
                    bg,
                );
                if cell.attrs.underline {
                    draw_underline(&mut buffer, stride, col as usize, row as usize, fg);
                }
            }
        }
        let _ = buffer.present();
    }
}

/// Maps a core color to a pixel value, using `default` for `Color::Default`.
fn color(value: Color, default: u32) -> u32 {
    match value {
        Color::Default => default,
        Color::Indexed(index) => indexed(index),
        Color::Rgb(r, g, b) => rgb(r, g, b),
    }
}

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

/// Expands a 256-color palette index to RGB.
fn indexed(index: u8) -> u32 {
    if let Some(&color) = BASIC_COLORS.get(usize::from(index)) {
        return color;
    }
    if index >= 232 {
        // 24-step grayscale ramp.
        let level = u8::try_from(8 + u32::from(index - 232) * 10).unwrap_or(255);
        return rgb(level, level, level);
    }
    let i = index - 16;
    let level = |n: u8| CUBE_LEVELS[usize::from(n) % 6];
    rgb(level(i / 36), level((i % 36) / 6), level(i % 6))
}

/// Lightens every channel (used for bold text).
fn brighten(color: u32) -> u32 {
    let channel = |shift: u32| (((color >> shift) & 0xff) + 0x40).min(0xff) << shift;
    channel(16) | channel(8) | channel(0)
}

/// Draws one cell: a bitmap glyph scaled by `GLYPH_SCALE` on `bg`.
fn draw_glyph(
    buffer: &mut [u32],
    stride: usize,
    col: usize,
    row: usize,
    ch: char,
    fg: u32,
    bg: u32,
) {
    let glyph = font8x8::BASIC_FONTS.get(ch).unwrap_or([0u8; 8]);
    let x0 = col * CELL_WIDTH as usize;
    let y0 = row * CELL_HEIGHT as usize;
    for (gy, bits) in glyph.iter().enumerate() {
        for gx in 0..8 {
            let on = *bits & (1 << gx) != 0;
            let color = if on { fg } else { bg };
            for dy in 0..GLYPH_SCALE {
                let y = y0 + gy * GLYPH_SCALE + dy;
                for dx in 0..GLYPH_SCALE {
                    let x = x0 + gx * GLYPH_SCALE + dx;
                    if let Some(pixel) = buffer.get_mut(y * stride + x) {
                        *pixel = color;
                    }
                }
            }
        }
    }
}

/// Draws the underline at the bottom of a cell.
fn draw_underline(buffer: &mut [u32], stride: usize, col: usize, row: usize, color: u32) {
    let x0 = col * CELL_WIDTH as usize;
    let y = row * CELL_HEIGHT as usize + CELL_HEIGHT as usize - 1;
    for x in x0..x0 + CELL_WIDTH as usize {
        if let Some(pixel) = buffer.get_mut(y * stride + x) {
            *pixel = color;
        }
    }
}
