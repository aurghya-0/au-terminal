//! wgpu renderer for au-terminal: instanced background quads, a glyph atlas
//! and the cursor.
//!
//! The renderer reads [`au_core::Screen`] snapshots and owns no terminal
//! semantics. Glyph rasterization is delegated to [`au_text::FontSystem`],
//! which is cached, and the resulting bitmaps are packed into one R8 atlas
//! texture.
//!
//! Rendering is damage driven: [`au_core::Screen::damage`] reports which rows
//! changed since the last frame, and only those rows are rebuilt and uploaded
//! into per-row instance buffers. Every frame still presents the full cached
//! screen (swapchain contents are not guaranteed to survive, so partial
//! GPU-side redraws would need an offscreen surface; M3 notes track that).
//!
//! DPI scaling multiplies the base font size by the window's scale factor;
//! changing it re-measures the font, clears the glyph caches and resets the
//! atlas. The atlas never evicts (2048x2048, logs when full).

// GPU math is all about small pixel coordinates: converting between
// integer dimensions and f32 clip space is intentional everywhere below.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::collections::HashMap;
use std::mem::size_of;

use au_core::{Cell, Color, Screen};
use au_text::{DEFAULT_FONT_SIZE, FontSystem, Metrics, Style};
use bytemuck::{Pod, Zeroable};

/// Atlas texture edge length in pixels.
const ATLAS_SIZE: u32 = 2048;

/// Bounds on the display scale factor, to keep absurd values from asking for
/// gigapixel fonts.
const MIN_SCALE_FACTOR: f64 = 0.25;
const MAX_SCALE_FACTOR: f64 = 8.0;

/// Default foreground: light grey.
const FOREGROUND: [f32; 4] = [0.85, 0.85, 0.85, 1.0];
/// Default background: near black.
const BACKGROUND: [f32; 4] = [0.09, 0.09, 0.09, 1.0];

/// The xterm 16-color palette.
const BASIC_COLORS: [[f32; 4]; 16] = [
    [0.0, 0.0, 0.0, 1.0],
    [0.80, 0.19, 0.19, 1.0],
    [0.05, 0.74, 0.47, 1.0],
    [0.90, 0.90, 0.06, 1.0],
    [0.14, 0.45, 0.78, 1.0],
    [0.74, 0.25, 0.74, 1.0],
    [0.07, 0.66, 0.80, 1.0],
    [0.90, 0.90, 0.90, 1.0],
    [0.40, 0.40, 0.40, 1.0],
    [0.95, 0.30, 0.30, 1.0],
    [0.14, 0.82, 0.55, 1.0],
    [0.96, 0.96, 0.26, 1.0],
    [0.23, 0.56, 0.92, 1.0],
    [0.84, 0.44, 0.84, 1.0],
    [0.16, 0.72, 0.86, 1.0],
    [1.0, 1.0, 1.0, 1.0],
];

/// The 6x6x6 color cube levels.
const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// Errors from renderer setup.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    /// The GPU surface could not be created.
    #[error("could not create a GPU surface: {0}")]
    Surface(#[from] wgpu::CreateSurfaceError),
    /// No GPU adapter was available.
    #[error("no GPU adapter available: {0}")]
    Adapter(#[from] wgpu::RequestAdapterError),
    /// The logical device could not be created.
    #[error("could not create GPU device: {0}")]
    Device(#[from] wgpu::RequestDeviceError),
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct BackgroundInstance {
    pos: [f32; 2],
    size: [f32; 2],
    color: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct GlyphInstance {
    pos: [f32; 2],
    size: [f32; 2],
    uv_pos: [f32; 2],
    uv_size: [f32; 2],
    color: [f32; 4],
}

/// Per-row instance buffers. Only damaged rows are rebuilt and uploaded.
struct RowInstances {
    background_buffer: wgpu::Buffer,
    background_capacity: u64,
    background_count: u32,
    glyph_buffer: wgpu::Buffer,
    glyph_capacity: u64,
    glyph_count: u32,
}

impl RowInstances {
    fn new(device: &wgpu::Device, cols: u16) -> Self {
        // At most one background and one underline/cursor quad per cell, and
        // at most one glyph per cell.
        let background_capacity =
            (u64::from(cols) * 2).max(1) * size_of::<BackgroundInstance>() as u64;
        let glyph_capacity = u64::from(cols).max(1) * size_of::<GlyphInstance>() as u64;
        Self {
            background_buffer: create_instance_buffer(device, "backgrounds", background_capacity),
            background_capacity,
            background_count: 0,
            glyph_buffer: create_instance_buffer(device, "glyphs", glyph_capacity),
            glyph_capacity,
            glyph_count: 0,
        }
    }
}

fn create_instance_buffer(device: &wgpu::Device, label: &str, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// Uploads `data` into `buffer`, growing it when needed.
fn upload_instances<T: Pod>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    buffer: &mut wgpu::Buffer,
    capacity: &mut u64,
    data: &[T],
    label: &str,
) {
    let bytes = bytemuck::cast_slice(data);
    if bytes.is_empty() {
        return;
    }
    let needed = bytes.len() as u64;
    if needed > *capacity {
        let new_capacity = needed.next_power_of_two();
        *buffer = create_instance_buffer(device, label, new_capacity);
        *capacity = new_capacity;
    }
    queue.write_buffer(buffer, 0, bytes);
}

/// A glyph placed in the atlas.
#[derive(Clone, Copy, Debug)]
struct AtlasGlyph {
    uv_pos: [f32; 2],
    uv_size: [f32; 2],
    size: [f32; 2],
    left: i32,
    top: i32,
}

/// Simple shelf allocator for the atlas.
struct Shelf {
    x: u32,
    y: u32,
    height: u32,
}

impl Shelf {
    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if self.x + width > ATLAS_SIZE {
            self.x = 0;
            self.y += self.height;
            self.height = 0;
        }
        if self.y + height > ATLAS_SIZE {
            return None;
        }
        let position = (self.x, self.y);
        self.x += width;
        self.height = self.height.max(height);
        Some(position)
    }
}

/// Pending atlas upload.
struct Upload {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

/// The layout the cached row buffers were built for.
///
/// A change in any field invalidates every row, so the next frame rebuilds
/// them all. Cell metrics are compared by bit pattern to keep the key `Eq`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
    cell_width_bits: u32,
    cell_height_bits: u32,
}

impl Layout {
    fn new(width: u32, height: u32, screen: &Screen, metrics: Metrics) -> Self {
        let cell_width = metrics.cell_width;
        let cell_height = metrics.cell_height;
        let cols = visible_cell_count(width, cell_width, screen.cols());
        let rows = visible_cell_count(height, cell_height, screen.rows());
        Self {
            width,
            height,
            cols,
            rows,
            cell_width_bits: cell_width.to_bits(),
            cell_height_bits: cell_height.to_bits(),
        }
    }

    fn cell_width(self) -> f32 {
        f32::from_bits(self.cell_width_bits)
    }

    fn cell_height(self) -> f32 {
        f32::from_bits(self.cell_height_bits)
    }
}

/// Number of cells of size `cell` that fit in `pixels`, capped by `limit`.
fn visible_cell_count(pixels: u32, cell: f32, limit: u16) -> u16 {
    let fits = (pixels as f32 / cell.max(1.0)) as u32;
    u16::try_from(fits).unwrap_or(u16::MAX).min(limit)
}

/// The GPU renderer.
pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,

    background_pipeline: wgpu::RenderPipeline,
    glyph_pipeline: wgpu::RenderPipeline,
    rows: Vec<RowInstances>,
    layout: Option<Layout>,

    atlas_texture: wgpu::Texture,
    atlas_bind_group: wgpu::BindGroup,
    shelf: Shelf,
    uploads: Vec<Upload>,
    simple_glyphs: [HashMap<char, AtlasGlyph>; 4],
    cluster_glyphs: [HashMap<String, AtlasGlyph>; 4],
    atlas_full_logged: bool,

    fonts: FontSystem,
    scale_factor: f64,
    /// Whether the swapchain format is sRGB, so palette colors must be
    /// converted to linear light before reaching the shaders/clear value.
    srgb_target: bool,
    backgrounds: Vec<BackgroundInstance>,
    glyphs: Vec<GlyphInstance>,
}

impl Renderer {
    /// Creates the GPU state for `target` (usually `Arc<winit::Window>`) with
    /// an initial physical surface size and display scale factor.
    ///
    /// # Errors
    /// Returns an error when the surface, adapter or device cannot be created.
    pub fn new(
        target: impl Into<wgpu::SurfaceTarget<'static>>,
        width: u32,
        height: u32,
        scale_factor: f64,
    ) -> Result<Self, RenderError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let surface = instance.create_surface(target)?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("au"),
                ..Default::default()
            }))?;

        let capabilities = surface.get_capabilities(&adapter);
        let format = preferred_format(&capabilities.formats);
        let srgb_target = is_srgb_format(format);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: width.max(1),
            height: height.max(1),
            present_mode: if capabilities
                .present_modes
                .contains(&wgpu::PresentMode::Fifo)
            {
                wgpu::PresentMode::Fifo
            } else {
                capabilities.present_modes[0]
            },
            alpha_mode: capabilities.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let background_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("background shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("background.wgsl").into()),
        });
        let glyph_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("glyph shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("glyph.wgsl").into()),
        });
        let background_pipeline = build_background_pipeline(&device, &background_shader, format);
        let (atlas_texture, atlas_layout, atlas_bind_group) = create_atlas(&device);
        let glyph_pipeline = build_glyph_pipeline(&device, &glyph_shader, format, &atlas_layout);

        let scale_factor = clamp_scale(scale_factor);
        Ok(Self {
            surface,
            background_pipeline,
            glyph_pipeline,
            rows: Vec::new(),
            device,
            queue,
            config,
            atlas_texture,
            atlas_bind_group,
            shelf: Shelf {
                x: 0,
                y: 0,
                height: 0,
            },
            uploads: Vec::new(),
            simple_glyphs: empty_glyph_cache(),
            cluster_glyphs: empty_glyph_cache(),
            atlas_full_logged: false,
            fonts: FontSystem::with_size(font_size_for(scale_factor)),
            scale_factor,
            srgb_target,
            backgrounds: Vec::new(),
            glyphs: Vec::new(),
            layout: None,
        })
    }

    /// Current display scale factor.
    pub fn scale_factor(&self) -> f64 {
        self.scale_factor
    }

    /// Applies a new display scale factor.
    ///
    /// This re-measures the font at the scaled size, clears the glyph caches
    /// and resets the atlas; the next [`Self::draw`] rebuilds every row.
    /// Returns `true` when the scale factor actually changed.
    pub fn set_scale_factor(&mut self, scale_factor: f64) -> bool {
        let scale_factor = clamp_scale(scale_factor);
        if scale_factor.to_bits() == self.scale_factor.to_bits() {
            return false;
        }
        self.scale_factor = scale_factor;
        self.fonts.set_size(font_size_for(scale_factor));
        self.shelf = Shelf {
            x: 0,
            y: 0,
            height: 0,
        };
        self.uploads.clear();
        self.simple_glyphs = empty_glyph_cache();
        self.cluster_glyphs = empty_glyph_cache();
        self.atlas_full_logged = false;
        self.layout = None;
        self.rows.clear();
        true
    }

    /// Cell size in physical pixels, derived from the font metrics.
    pub fn cell_size(&self) -> (u32, u32) {
        let metrics = self.fonts.metrics();
        (
            metrics.cell_width.ceil().max(1.0) as u32,
            metrics.cell_height.ceil().max(1.0) as u32,
        )
    }

    /// Number of text columns and rows the window fits.
    pub fn grid_size(&self) -> (u16, u16) {
        let (cell_width, cell_height) = self.cell_size();
        (
            u16::try_from(self.config.width / cell_width)
                .unwrap_or(u16::MAX)
                .max(1),
            u16::try_from(self.config.height / cell_height)
                .unwrap_or(u16::MAX)
                .max(1),
        )
    }

    /// Updates the surface for a new physical window size.
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        if width == self.config.width && height == self.config.height {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        // The next draw sees a different layout and rebuilds every row.
    }

    /// Draws `screen` and presents one frame.
    ///
    /// Only rows reported by [`au_core::Screen::damage`] (or every row when
    /// the layout or the screen's full-damage flag demands it) are rebuilt.
    /// Returns `true` if a frame was presented; the caller can then clear
    /// the screen's damage.
    pub fn draw(&mut self, screen: &Screen) -> bool {
        let Some(frame) = self.acquire_frame() else {
            return false;
        };

        let layout = Layout::new(
            self.config.width,
            self.config.height,
            screen,
            self.fonts.metrics(),
        );
        let layout_changed = self.layout != Some(layout);
        if layout_changed {
            self.rows = (0..layout.rows)
                .map(|_| RowInstances::new(&self.device, layout.cols))
                .collect();
            self.layout = Some(layout);
        }

        if layout_changed || screen.damage().is_full() {
            for row in 0..layout.rows {
                self.rebuild_row(screen, row);
            }
        } else {
            for row in screen.damage().changed_rows() {
                if row < layout.rows {
                    self.rebuild_row(screen, row);
                }
            }
        }
        self.upload_atlas();

        let background = output_color(BACKGROUND, self.srgb_target);
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("terminal"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(background[0]),
                            g: f64::from(background[1]),
                            b: f64::from(background[2]),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.background_pipeline);
            for row in &self.rows {
                if row.background_count == 0 {
                    continue;
                }
                pass.set_vertex_buffer(0, row.background_buffer.slice(..));
                pass.draw(0..6, 0..row.background_count);
            }
            pass.set_pipeline(&self.glyph_pipeline);
            pass.set_bind_group(0, &self.atlas_bind_group, &[]);
            for row in &self.rows {
                if row.glyph_count == 0 {
                    continue;
                }
                pass.set_vertex_buffer(0, row.glyph_buffer.slice(..));
                pass.draw(0..6, 0..row.glyph_count);
            }
        }
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(frame);
        true
    }

    /// Acquires the next swapchain image, reconfiguring once if the surface
    /// is outdated or lost.
    fn acquire_frame(&mut self) -> Option<wgpu::SurfaceTexture> {
        let mut reconfigured = false;
        loop {
            match self.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(texture)
                | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => return Some(texture),
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    if reconfigured {
                        return None;
                    }
                    self.surface.configure(&self.device, &self.config);
                    reconfigured = true;
                }
                other => {
                    tracing::debug!(?other, "skipping frame: surface unavailable");
                    return None;
                }
            }
        }
    }

    /// Rebuilds the instance lists of one row and uploads them.
    fn rebuild_row(&mut self, screen: &Screen, row: u16) {
        let Some(layout) = self.layout else {
            return;
        };
        let cell_width = layout.cell_width();
        let cell_height = layout.cell_height();
        let view = [layout.width as f32, layout.height as f32];
        let [view_width, view_height] = view;
        let cursor = screen.cursor();
        let cursor_visible = screen.modes().cursor_visible;
        let srgb_target = self.srgb_target;
        // Bit patterns, not float equality: palette colors must match exactly
        // to skip a redundant background quad over the clear color.
        let default_background = output_color(BACKGROUND, srgb_target).map(f32::to_bits);

        self.backgrounds.clear();
        self.glyphs.clear();

        for col in 0..layout.cols {
            let cell = screen.cell(row, col);
            if cell.wide_tail {
                continue;
            }
            let (mut fg, mut bg) = (
                color(cell.fg, FOREGROUND, srgb_target),
                color(cell.bg, BACKGROUND, srgb_target),
            );
            if cell.attrs.reverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.attrs.dim {
                fg = [fg[0] * 0.6, fg[1] * 0.6, fg[2] * 0.6, fg[3]];
            }
            let x = f32::from(col) * cell_width;
            let y = f32::from(row) * cell_height;
            let is_cursor = cursor_visible && cursor.row == row && cursor.col == col;
            if is_cursor {
                std::mem::swap(&mut fg, &mut bg);
            }

            if bg.map(f32::to_bits) != default_background || is_cursor {
                push_background(
                    &mut self.backgrounds,
                    view,
                    x,
                    y,
                    cell_width,
                    cell_height,
                    bg,
                );
            }
            if cell.attrs.underline {
                push_background(
                    &mut self.backgrounds,
                    view,
                    x,
                    y + cell_height - 2.0,
                    cell_width,
                    2.0,
                    fg,
                );
            }

            if cell.extra.is_none() && cell.ch == ' ' {
                continue;
            }
            let style = Style {
                bold: cell.attrs.bold,
                italic: cell.attrs.italic,
            };
            if let Some(glyph) = self.atlas_glyph(cell, style) {
                self.glyphs.push(GlyphInstance {
                    pos: [
                        clip_x(x + glyph.left as f32, view_width),
                        clip_y(y + glyph.top as f32, view_height),
                    ],
                    size: [
                        glyph.size[0] / view_width * 2.0,
                        -glyph.size[1] / view_height * 2.0,
                    ],
                    uv_pos: glyph.uv_pos,
                    uv_size: glyph.uv_size,
                    color: fg,
                });
            }
        }

        let state = &mut self.rows[usize::from(row)];
        state.background_count = u32::try_from(self.backgrounds.len()).unwrap_or(u32::MAX);
        upload_instances(
            &self.device,
            &self.queue,
            &mut state.background_buffer,
            &mut state.background_capacity,
            &self.backgrounds,
            "backgrounds",
        );
        state.glyph_count = u32::try_from(self.glyphs.len()).unwrap_or(u32::MAX);
        upload_instances(
            &self.device,
            &self.queue,
            &mut state.glyph_buffer,
            &mut state.glyph_capacity,
            &self.glyphs,
            "glyphs",
        );
    }

    /// Returns the atlas placement for a cell, rasterizing if needed.
    fn atlas_glyph(&mut self, cell: &Cell, style: Style) -> Option<AtlasGlyph> {
        let slot = style_index(style);
        if let Some(extra) = &cell.extra {
            let mut text = String::with_capacity(cell.ch.len_utf8() + extra.len());
            text.push(cell.ch);
            text.push_str(extra);
            if let Some(&placed) = self.cluster_glyphs[slot].get(&text) {
                return Some(placed);
            }
            let placed = self.place_glyph(&text, style)?;
            self.cluster_glyphs[slot].insert(text, placed);
            return Some(placed);
        }
        if let Some(&placed) = self.simple_glyphs[slot].get(&cell.ch) {
            return Some(placed);
        }
        let mut buffer = [0u8; 4];
        let placed = self.place_glyph(cell.ch.encode_utf8(&mut buffer), style)?;
        self.simple_glyphs[slot].insert(cell.ch, placed);
        Some(placed)
    }

    /// Rasterizes one glyph and allocates it in the atlas.
    fn place_glyph(&mut self, text: &str, style: Style) -> Option<AtlasGlyph> {
        if self.atlas_full_logged {
            return None;
        }
        let glyph = self.fonts.glyph(text, style)?;
        let width = glyph.width;
        let height = glyph.height;
        let left = glyph.left;
        let top = glyph.top;
        let data = glyph.data.clone();
        let Some((x, y)) = self.shelf.allocate(width, height) else {
            tracing::warn!("glyph atlas is full; further glyphs will not render");
            self.atlas_full_logged = true;
            return None;
        };

        let placed = AtlasGlyph {
            uv_pos: [x as f32 / ATLAS_SIZE as f32, y as f32 / ATLAS_SIZE as f32],
            uv_size: [
                width as f32 / ATLAS_SIZE as f32,
                height as f32 / ATLAS_SIZE as f32,
            ],
            size: [width as f32, height as f32],
            left,
            top,
        };
        self.uploads.push(Upload {
            x,
            y,
            width,
            height,
            data,
        });
        Some(placed)
    }

    /// Copies pending glyph bitmaps into the atlas texture.
    fn upload_atlas(&mut self) {
        for upload in self.uploads.drain(..) {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.atlas_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: upload.x,
                        y: upload.y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &upload.data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(upload.width),
                    rows_per_image: Some(upload.height),
                },
                wgpu::Extent3d {
                    width: upload.width,
                    height: upload.height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

/// Clamps a display scale factor into the supported range.
fn clamp_scale(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() {
        scale_factor.clamp(MIN_SCALE_FACTOR, MAX_SCALE_FACTOR)
    } else {
        1.0
    }
}

/// Physical font size for a display scale factor.
fn font_size_for(scale_factor: f64) -> f32 {
    let scaled = DEFAULT_FONT_SIZE * scale_factor as f32;
    scaled.max(1.0)
}

/// Empty glyph caches indexed by style.
fn empty_glyph_cache<T>() -> [HashMap<T, AtlasGlyph>; 4] {
    std::array::from_fn(|_| HashMap::new())
}

/// Style to cache slot: bit 0 is bold, bit 1 is italic.
fn style_index(style: Style) -> usize {
    usize::from(style.bold) | (usize::from(style.italic) << 1)
}

/// Pushes a solid quad in pixel coordinates.
fn push_background(
    out: &mut Vec<BackgroundInstance>,
    [view_width, view_height]: [f32; 2],
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    color: [f32; 4],
) {
    out.push(BackgroundInstance {
        pos: [clip_x(x, view_width), clip_y(y, view_height)],
        size: [width / view_width * 2.0, -height / view_height * 2.0],
        color,
    });
}

/// Builds the background (solid quads) pipeline.
fn build_background_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("background layout"),
        bind_group_layouts: &[],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("background pipeline"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<BackgroundInstance>() as wgpu::BufferAddress,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &[
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x2,
                        offset: 0,
                        shader_location: 0,
                    },
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x2,
                        offset: 8,
                        shader_location: 1,
                    },
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x4,
                        offset: 16,
                        shader_location: 2,
                    },
                ],
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Creates the glyph atlas texture, its bind-group layout and bind group.
fn create_atlas(device: &wgpu::Device) -> (wgpu::Texture, wgpu::BindGroupLayout, wgpu::BindGroup) {
    let atlas_texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("glyph atlas"),
        size: wgpu::Extent3d {
            width: ATLAS_SIZE,
            height: ATLAS_SIZE,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let atlas_view = atlas_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("glyph sampler"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });

    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("glyph bind group layout"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("glyph bind group"),
        layout: &bind_group_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&atlas_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
        ],
    });

    (atlas_texture, bind_group_layout, bind_group)
}

/// Builds the glyph pipeline.
fn build_glyph_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    bind_group_layout: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("glyph layout"),
        bind_group_layouts: &[Some(bind_group_layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("glyph pipeline"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<GlyphInstance>() as wgpu::BufferAddress,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &[
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x2,
                        offset: 0,
                        shader_location: 0,
                    },
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x2,
                        offset: 8,
                        shader_location: 1,
                    },
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x2,
                        offset: 16,
                        shader_location: 2,
                    },
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x2,
                        offset: 24,
                        shader_location: 3,
                    },
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x4,
                        offset: 32,
                        shader_location: 4,
                    },
                ],
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Converts a terminal color into RGBA floats ready for the target surface.
///
/// Palette entries are authored in sRGB; an sRGB swapchain expects linear
/// values (the hardware encodes on write), while a non-sRGB target displays
/// the values directly.
fn color(value: Color, default: [f32; 4], srgb_target: bool) -> [f32; 4] {
    let srgb = match value {
        Color::Default => default,
        Color::Indexed(index) => indexed(index),
        Color::Rgb(r, g, b) => [
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            1.0,
        ],
    };
    output_color(srgb, srgb_target)
}

/// Converts sRGB RGBA to linear RGBA when the target format is sRGB.
fn output_color(srgb: [f32; 4], srgb_target: bool) -> [f32; 4] {
    if srgb_target {
        [
            srgb_to_linear(srgb[0]),
            srgb_to_linear(srgb[1]),
            srgb_to_linear(srgb[2]),
            srgb[3],
        ]
    } else {
        srgb
    }
}

/// Standard sRGB transfer function, inverse (encoded value to linear light).
fn srgb_to_linear(channel: f32) -> f32 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

/// Picks an sRGB swapchain format when available so colors blend in linear
/// space and are encoded by the hardware.
fn preferred_format(formats: &[wgpu::TextureFormat]) -> wgpu::TextureFormat {
    const PREFERRED: [wgpu::TextureFormat; 2] = [
        wgpu::TextureFormat::Bgra8UnormSrgb,
        wgpu::TextureFormat::Rgba8UnormSrgb,
    ];
    PREFERRED
        .iter()
        .find(|format| formats.contains(format))
        .copied()
        .or_else(|| formats.first().copied())
        .unwrap_or(wgpu::TextureFormat::Rgba8UnormSrgb)
}

/// Whether the surface format encodes linear values as sRGB.
fn is_srgb_format(format: wgpu::TextureFormat) -> bool {
    matches!(
        format,
        wgpu::TextureFormat::Bgra8UnormSrgb | wgpu::TextureFormat::Rgba8UnormSrgb
    )
}

/// Expands a 256-color palette index.
fn indexed(index: u8) -> [f32; 4] {
    if let Some(color) = BASIC_COLORS.get(usize::from(index)) {
        return *color;
    }
    let component = |value: u8| f32::from(value) / 255.0;
    if index >= 232 {
        let level = 8 + u32::from(index - 232) * 10;
        let level = u8::try_from(level).unwrap_or(255);
        return [component(level), component(level), component(level), 1.0];
    }
    let i = index - 16;
    let level = |n: u8| CUBE_LEVELS[usize::from(n) % 6];
    [
        component(level(i / 36)),
        component(level((i % 36) / 6)),
        component(level(i % 6)),
        1.0,
    ]
}

/// Pixel x to clip-space x.
fn clip_x(x: f32, width: f32) -> f32 {
    x / width * 2.0 - 1.0
}

/// Pixel y (top-down) to clip-space y.
fn clip_y(y: f32, height: f32) -> f32 {
    1.0 - y / height * 2.0
}

#[cfg(test)]
mod tests {
    use au_core::Screen;
    use au_text::Metrics;

    use super::{
        BASIC_COLORS, DEFAULT_FONT_SIZE, Layout, clamp_scale, font_size_for, indexed,
        is_srgb_format, output_color, preferred_format, srgb_to_linear, visible_cell_count,
    };

    #[test]
    fn palette_expansion() {
        assert_eq!(indexed(1), BASIC_COLORS[1]);
        // 232 is the first grayscale step.
        assert_eq!(indexed(232), [8.0 / 255.0, 8.0 / 255.0, 8.0 / 255.0, 1.0]);
        // 16 starts the 6x6x6 cube at black.
        assert_eq!(indexed(16), [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn scale_factor_scales_font_size() {
        assert_eq!(font_size_for(1.0), DEFAULT_FONT_SIZE);
        assert!(font_size_for(2.0) > DEFAULT_FONT_SIZE);
        assert!(font_size_for(1.5) > DEFAULT_FONT_SIZE);
        assert_eq!(clamp_scale(f64::NAN), 1.0);
        assert_eq!(clamp_scale(0.0), 0.25);
        assert_eq!(clamp_scale(100.0), 8.0);
    }

    #[test]
    fn visible_cells_fit_and_clamp() {
        assert_eq!(visible_cell_count(100, 10.0, 80), 10);
        assert_eq!(visible_cell_count(100, 10.0, 5), 5);
        assert_eq!(visible_cell_count(0, 10.0, 80), 0);
        assert_eq!(visible_cell_count(100, 0.0, 80), 80);
    }

    #[test]
    fn srgb_colors_are_linearised_for_srgb_targets() {
        assert_eq!(srgb_to_linear(0.0), 0.0);
        assert_eq!(srgb_to_linear(1.0), 1.0);
        // Mid grey encodes to ~0.214 linear (not 0.5).
        let mid = srgb_to_linear(0.5);
        assert!((mid - 0.214).abs() < 0.001, "mid grey: {mid}");
        // A near-black sRGB background must stay near black on an sRGB target.
        let linear = output_color(super::BACKGROUND, true);
        assert!(linear[0] < 0.01, "background linearised: {linear:?}");
        // Non-sRGB targets take the palette values as authored.
        assert_eq!(output_color(super::BACKGROUND, false), super::BACKGROUND);
    }

    #[test]
    fn preferred_format_prefers_srgb_variants() {
        use wgpu::TextureFormat::{Bgra8Unorm, Bgra8UnormSrgb, Rgba8Unorm};
        assert_eq!(
            preferred_format(&[Bgra8Unorm, Bgra8UnormSrgb]),
            Bgra8UnormSrgb
        );
        assert_eq!(preferred_format(&[Rgba8Unorm]), Rgba8Unorm);
        assert_eq!(preferred_format(&[]), wgpu::TextureFormat::Rgba8UnormSrgb);
        assert!(is_srgb_format(Bgra8UnormSrgb));
        assert!(!is_srgb_format(Bgra8Unorm));
    }

    #[test]
    fn layout_invalidates_on_surface_grid_or_metric_changes() {
        let screen = Screen::new(80, 24);
        let metrics = Metrics {
            cell_width: 10.0,
            cell_height: 20.0,
            baseline: 15.0,
        };
        let base = Layout::new(800, 600, &screen, metrics);
        assert_eq!((base.cols, base.rows), (80, 24));
        // Identical inputs produce an equal layout (no row rebuild).
        assert_eq!(base, Layout::new(800, 600, &screen, metrics));
        // A narrower surface shrinks the grid.
        let narrower = Layout::new(790, 600, &screen, metrics);
        assert_ne!(base, narrower);
        assert_eq!((narrower.cols, narrower.rows), (79, 24));
        // A DPI-driven metric change invalidates the layout too.
        let scaled = Layout::new(
            800,
            600,
            &screen,
            Metrics {
                cell_width: 15.0,
                cell_height: 30.0,
                baseline: 22.0,
            },
        );
        assert_ne!(base, scaled);
        assert_eq!((scaled.cols, scaled.rows), (53, 20));
        // The layout is clamped to the terminal grid, not the window.
        let tiny = Screen::new(4, 2);
        let clamped = Layout::new(800, 600, &tiny, metrics);
        assert_eq!((clamped.cols, clamped.rows), (4, 2));
    }
}
