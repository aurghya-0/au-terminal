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

use au_core::{Attrs, Cell, Color, Terminal, Underline, Viewport};
use au_text::{DEFAULT_FONT_SIZE, FontSystem, Metrics, Style};
use bytemuck::{Pod, Zeroable};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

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
/// Selection overlay (sRGB with alpha, composited over the cell background).
const SELECTION: [f32; 4] = [0.25, 0.45, 0.85, 0.45];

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

/// Colors used to draw a terminal, all authored in sRGB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// Default text color (cells with [`Color::Default`] foreground).
    pub foreground: [f32; 4],
    /// Default cell/clear color.
    pub background: [f32; 4],
    /// Cursor cell color.
    pub cursor: [f32; 4],
    /// Selection overlay, composited over the cell background.
    pub selection: [f32; 4],
    /// The 16 ANSI palette entries, indexed 0–15.
    pub palette: [[f32; 4]; 16],
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            foreground: FOREGROUND,
            background: BACKGROUND,
            cursor: FOREGROUND,
            selection: SELECTION,
            palette: BASIC_COLORS,
        }
    }
}

/// Appearance settings passed to [`Renderer::new`].
#[derive(Clone, Debug, PartialEq)]
pub struct RendererConfig {
    /// Base font size in physical pixels at scale factor 1.0.
    pub font_size: f32,
    /// Optional font family override; `None` uses the system monospace family.
    pub font_family: Option<String>,
    /// Terminal colors.
    pub palette: Palette,
}

impl Default for RendererConfig {
    fn default() -> Self {
        Self {
            font_size: DEFAULT_FONT_SIZE,
            font_family: None,
            palette: Palette::default(),
        }
    }
}

/// Inline IME composition text drawn over the cells at the cursor.
///
/// The renderer owns no terminal semantics: this is presentation-only state
/// supplied by the application while an input method is composing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preedit {
    /// Composition text in UTF-8.
    pub text: String,
    /// Byte range `(start, end)` of the IME cursor/selection inside `text`.
    pub cursor: Option<(usize, usize)>,
}

/// One cell of the laid-out composition overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PreeditCell {
    row: u16,
    col: u16,
    cell: Cell,
}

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
    color_buffer: wgpu::Buffer,
    color_capacity: u64,
    color_count: u32,
}

impl RowInstances {
    fn new(device: &wgpu::Device, cols: u16) -> Self {
        // At most one background per cell (plus decoration segments, which
        // grow the buffer on demand), and at most one glyph per cell in
        // either the mask or the color glyph list.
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
            color_buffer: create_instance_buffer(device, "color glyphs", glyph_capacity),
            color_capacity: glyph_capacity,
            color_count: 0,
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

/// Uploads the pending background and glyph instance lists into one row.
fn upload_row_state(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    state: &mut RowInstances,
    backgrounds: &[BackgroundInstance],
    glyphs: &[GlyphInstance],
    color_glyphs: &[GlyphInstance],
) {
    state.background_count = u32::try_from(backgrounds.len()).unwrap_or(u32::MAX);
    upload_instances(
        device,
        queue,
        &mut state.background_buffer,
        &mut state.background_capacity,
        backgrounds,
        "backgrounds",
    );
    state.glyph_count = u32::try_from(glyphs.len()).unwrap_or(u32::MAX);
    upload_instances(
        device,
        queue,
        &mut state.glyph_buffer,
        &mut state.glyph_capacity,
        glyphs,
        "glyphs",
    );
    state.color_count = u32::try_from(color_glyphs.len()).unwrap_or(u32::MAX);
    upload_instances(
        device,
        queue,
        &mut state.color_buffer,
        &mut state.color_capacity,
        color_glyphs,
        "color glyphs",
    );
}

/// A glyph placed in an atlas.
#[derive(Clone, Copy, Debug)]
struct AtlasGlyph {
    uv_pos: [f32; 2],
    uv_size: [f32; 2],
    size: [f32; 2],
    left: i32,
    top: i32,
    /// Whether the glyph lives in the RGBA color atlas (emoji).
    color: bool,
}

/// Simple shelf allocator for the atlas.
struct Shelf {
    x: u32,
    y: u32,
    height: u32,
}

impl Shelf {
    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width > ATLAS_SIZE || height > ATLAS_SIZE {
            return None;
        }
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

/// One glyph atlas: the mask (R8) or color (RGBA8) texture plus its shelf
/// allocator and pending uploads.
struct Atlas {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    shelf: Shelf,
    uploads: Vec<Upload>,
    /// Set when an allocation failed; the frame loop evicts the caches and
    /// retries once with a fresh atlas.
    overflowed: bool,
    /// Bytes per pixel stored in the texture (1 for R8, 4 for RGBA8).
    channels: u32,
}

impl Atlas {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        label: &str,
        format: wgpu::TextureFormat,
        channels: u32,
    ) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("glyph sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });
        Self {
            texture,
            bind_group,
            shelf: Shelf {
                x: 0,
                y: 0,
                height: 0,
            },
            uploads: Vec::new(),
            overflowed: false,
            channels,
        }
    }

    /// Resets the allocator and uploads; old texels become unreachable.
    fn reset(&mut self) {
        self.shelf = Shelf {
            x: 0,
            y: 0,
            height: 0,
        };
        self.uploads.clear();
        self.overflowed = false;
    }

    /// Allocates space for a glyph and queues its bitmap for upload.
    ///
    /// Returns `None` when the shelf is full; the caller evicts the caches
    /// and rebuilds the frame with a fresh atlas.
    fn allocate(&mut self, width: u32, height: u32, data: Vec<u8>) -> Option<(u32, u32)> {
        if self.overflowed {
            return None;
        }
        let Some(position) = self.shelf.allocate(width, height) else {
            self.overflowed = true;
            return None;
        };
        self.uploads.push(Upload {
            x: position.0,
            y: position.1,
            width,
            height,
            data,
        });
        Some(position)
    }

    /// Copies pending glyph bitmaps into the atlas texture.
    fn upload(&mut self, queue: &wgpu::Queue) {
        for upload in self.uploads.drain(..) {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.texture,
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
                    bytes_per_row: Some(upload.width * self.channels),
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
    /// Height reserved for the tab bar at the top of the window.
    top_offset: u32,
    cell_width_bits: u32,
    cell_height_bits: u32,
    baseline_bits: u32,
}

impl Layout {
    fn new(width: u32, height: u32, cols: u16, rows: u16, metrics: Metrics) -> Self {
        let cell_width = metrics.cell_width;
        let cell_height = metrics.cell_height;
        let top_offset = metrics.cell_height.ceil().max(1.0) as u32;
        let cols = visible_cell_count(width, cell_width, cols);
        let rows = visible_cell_count(height.saturating_sub(top_offset), cell_height, rows);
        Self {
            width,
            height,
            cols,
            rows,
            top_offset,
            cell_width_bits: cell_width.to_bits(),
            cell_height_bits: cell_height.to_bits(),
            baseline_bits: metrics.baseline.to_bits(),
        }
    }

    fn cell_width(self) -> f32 {
        f32::from_bits(self.cell_width_bits)
    }

    fn cell_height(self) -> f32 {
        f32::from_bits(self.cell_height_bits)
    }

    fn baseline(self) -> f32 {
        f32::from_bits(self.baseline_bits)
    }
}

/// Number of cells of size `cell` that fit in `pixels`, capped by `limit`.
fn visible_cell_count(pixels: u32, cell: f32, limit: u16) -> u16 {
    let fits = (pixels as f32 / cell.max(1.0)) as u32;
    u16::try_from(fits).unwrap_or(u16::MAX).min(limit)
}

/// Surface, device and configuration created together for a new renderer.
struct Gpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    format: wgpu::TextureFormat,
    srgb_target: bool,
    config: wgpu::SurfaceConfiguration,
}

/// Creates the surface, requests an adapter/device and configures the
/// surface for its preferred format.
fn create_gpu(
    target: impl Into<wgpu::SurfaceTarget<'static>>,
    width: u32,
    height: u32,
) -> Result<Gpu, RenderError> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let surface = instance.create_surface(target)?;
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: Some(&surface),
        ..Default::default()
    }))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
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
    Ok(Gpu {
        surface,
        device,
        queue,
        format,
        srgb_target,
        config,
    })
}

/// The GPU renderer.
pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,

    background_pipeline: wgpu::RenderPipeline,
    glyph_pipeline: wgpu::RenderPipeline,
    color_glyph_pipeline: wgpu::RenderPipeline,
    rows: Vec<RowInstances>,
    layout: Option<Layout>,
    /// The effective cursor drawn in the last presented frame, if visible.
    /// Used to rebuild the cursor's row(s) when blink or visibility changes
    /// without the grid itself being damaged.
    last_cursor: Option<(u16, u16)>,
    /// Inline IME composition overlay supplied by the application.
    preedit: Option<Preedit>,
    /// Cells laid out for the previous frame's overlay, sorted by position.
    preedit_cells: Vec<PreeditCell>,
    /// Tab titles supplied by the application, in display order.
    tabs: Vec<String>,
    /// Index of the active tab in `tabs`.
    active_tab: usize,
    /// Whether the tab bar needs rebuilding on the next frame.
    tabs_dirty: bool,
    /// Instance buffers for the tab bar strip.
    tab_bar: Option<RowInstances>,

    mask_atlas: Atlas,
    color_atlas: Atlas,
    simple_glyphs: [HashMap<char, AtlasGlyph>; 4],
    cluster_glyphs: [HashMap<String, AtlasGlyph>; 4],

    fonts: FontSystem,
    base_font_size: f32,
    palette: Palette,
    scale_factor: f64,
    /// Whether the swapchain format is sRGB, so palette colors must be
    /// converted to linear light before reaching the shaders/clear value.
    srgb_target: bool,
    backgrounds: Vec<BackgroundInstance>,
    glyphs: Vec<GlyphInstance>,
    color_glyphs: Vec<GlyphInstance>,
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
        settings: RendererConfig,
    ) -> Result<Self, RenderError> {
        let Gpu {
            surface,
            device,
            queue,
            format,
            srgb_target,
            config,
        } = create_gpu(target, width, height)?;

        let background_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("background shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("background.wgsl").into()),
        });
        let glyph_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("glyph shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("glyph.wgsl").into()),
        });
        let color_glyph_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("color glyph shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("color_glyph.wgsl").into()),
        });
        let background_pipeline = build_background_pipeline(&device, &background_shader, format);
        let atlas_layout = create_atlas_layout(&device);
        let mask_atlas = Atlas::new(
            &device,
            &atlas_layout,
            "mask glyph atlas",
            wgpu::TextureFormat::R8Unorm,
            1,
        );
        let color_atlas = Atlas::new(
            &device,
            &atlas_layout,
            "color glyph atlas",
            wgpu::TextureFormat::Rgba8Unorm,
            4,
        );
        let glyph_pipeline = build_glyph_pipeline(
            &device,
            &glyph_shader,
            format,
            &atlas_layout,
            "glyph pipeline",
        );
        let color_glyph_pipeline = build_glyph_pipeline(
            &device,
            &color_glyph_shader,
            format,
            &atlas_layout,
            "color glyph pipeline",
        );

        let scale_factor = clamp_scale(scale_factor);
        let RendererConfig {
            font_size,
            font_family,
            palette,
        } = settings;
        Ok(Self {
            surface,
            background_pipeline,
            glyph_pipeline,
            color_glyph_pipeline,
            rows: Vec::new(),
            device,
            queue,
            config,
            last_cursor: None,
            preedit: None,
            preedit_cells: Vec::new(),
            tabs: Vec::new(),
            active_tab: 0,
            tabs_dirty: false,
            tab_bar: None,
            mask_atlas,
            color_atlas,
            simple_glyphs: empty_glyph_cache(),
            cluster_glyphs: empty_glyph_cache(),
            fonts: FontSystem::with_family(
                font_size_for(font_size, scale_factor),
                font_family.as_deref(),
            ),
            base_font_size: font_size,
            palette,
            scale_factor,
            srgb_target,
            backgrounds: Vec::new(),
            glyphs: Vec::new(),
            color_glyphs: Vec::new(),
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
        self.fonts
            .set_size(font_size_for(self.base_font_size, scale_factor));
        self.evict_glyph_caches();
        self.invalidate_all_rows();
        true
    }

    /// Replaces the color palette. Returns `true` when it changed; the next
    /// draw rebuilds every row.
    pub fn set_palette(&mut self, palette: Palette) -> bool {
        if palette == self.palette {
            return false;
        }
        self.palette = palette;
        self.invalidate_all_rows();
        true
    }

    /// Replaces the base font size and family override. Returns `true` when
    /// either changed; metrics are re-measured and the next draw rebuilds
    /// every row. The caller should re-sync the grid/PTY size afterwards.
    pub fn set_font(&mut self, font_size: f32, font_family: Option<&str>) -> bool {
        let family_changed = self.fonts.set_family(font_family);
        let size_changed = self
            .fonts
            .set_size(font_size_for(font_size, self.scale_factor));
        let base_changed = font_size.to_bits() != self.base_font_size.to_bits();
        self.base_font_size = font_size;
        if !family_changed && !size_changed && !base_changed {
            return false;
        }
        self.evict_glyph_caches();
        self.invalidate_all_rows();
        true
    }

    /// Replaces the inline IME composition overlay. The next draw repaints
    /// the rows occupied by the old or new overlay and restores the cells
    /// underneath when it is cleared.
    pub fn set_preedit(&mut self, preedit: Option<Preedit>) -> bool {
        if self.preedit == preedit {
            return false;
        }
        self.preedit = preedit;
        true
    }

    /// Replaces the tab bar titles and active tab index. Returns `true` when
    /// the tab bar needs to be redrawn.
    pub fn set_tabs(&mut self, titles: &[String], active: usize) -> bool {
        if self.tabs == titles && self.active_tab == active {
            return false;
        }
        self.tabs.clear();
        self.tabs.extend_from_slice(titles);
        self.active_tab = active;
        self.tabs_dirty = true;
        true
    }

    /// Drops cached row layouts so the next draw rebuilds every row. Used
    /// when the displayed terminal changes (for example, on a tab switch).
    pub fn invalidate(&mut self) {
        self.invalidate_all_rows();
    }

    /// Drops cached layouts and row instance lists so the next draw rebuilds
    /// every row.
    fn invalidate_all_rows(&mut self) {
        self.layout = None;
        self.rows.clear();
        self.last_cursor = None;
    }

    /// Evicts every cached glyph: both atlases go back to empty shelves and
    /// the glyph lookup caches are cleared. The caller must rebuild every row
    /// so no instance still points at a stale atlas location.
    fn evict_glyph_caches(&mut self) {
        self.mask_atlas.reset();
        self.color_atlas.reset();
        self.fonts.clear_cache();
        self.simple_glyphs = empty_glyph_cache();
        self.cluster_glyphs = empty_glyph_cache();
    }

    /// Cell size in physical pixels, derived from the font metrics.
    pub fn cell_size(&self) -> (u32, u32) {
        let metrics = self.fonts.metrics();
        (
            metrics.cell_width.ceil().max(1.0) as u32,
            metrics.cell_height.ceil().max(1.0) as u32,
        )
    }

    /// Number of text columns and rows the window fits below the tab bar.
    pub fn grid_size(&self) -> (u16, u16) {
        let (cell_width, cell_height) = self.cell_size();
        (
            u16::try_from(self.config.width / cell_width)
                .unwrap_or(u16::MAX)
                .max(1),
            u16::try_from(self.config.height / cell_height)
                .unwrap_or(u16::MAX)
                .saturating_sub(1)
                .max(1),
        )
    }

    /// Height of the tab bar in physical pixels (one text row).
    pub fn tab_bar_height(&self) -> u32 {
        self.cell_size().1
    }

    /// Tab index under a point in physical window pixels, if the point is
    /// inside the tab bar.
    pub fn tab_at(&self, x: f64, y: f64) -> Option<usize> {
        let count = self.tabs.len();
        if count == 0 || !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return None;
        }
        let (cell_width, cell_height) = self.cell_size();
        if y >= f64::from(cell_height) {
            return None;
        }
        let cols = u16::try_from(self.config.width / cell_width)
            .unwrap_or(u16::MAX)
            .max(1);
        let col = u16::try_from((x / f64::from(cell_width)).floor() as u32).ok()?;
        if col >= cols {
            return None;
        }
        hit_tab(cols, count, col)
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

    /// Draws the visible terminal viewport and presents one frame.
    ///
    /// `cursor_visible` is the effective cursor visibility for this frame
    /// (the screen's cursor mode combined with the blink phase). Only rows
    /// reported by [`au_core::Viewport::damage`], plus the rows the cursor
    /// moved between or toggled on, are rebuilt; a layout change, scrollback
    /// scroll or full damage rebuilds every row. Returns `true` if a frame
    /// was presented; the caller can then clear the screen's damage.
    pub fn draw(&mut self, terminal: &Terminal, cursor_visible: bool) -> bool {
        let Some(frame) = self.acquire_frame() else {
            return false;
        };
        let view = terminal.viewport();
        let layout = Layout::new(
            self.config.width,
            self.config.height,
            view.cols(),
            view.rows(),
            self.fonts.metrics(),
        );
        let layout_changed = self.layout != Some(layout);
        if layout_changed {
            self.rows = (0..layout.rows)
                .map(|_| RowInstances::new(&self.device, layout.cols))
                .collect();
            self.layout = Some(layout);
        }

        let cursor = if cursor_visible {
            view.cursor().map(|cursor| (cursor.row, cursor.col))
        } else {
            None
        };
        let preedit_dirty = self.update_preedit(&view);
        self.update_rows(&view, layout, layout_changed, cursor, &preedit_dirty);
        self.mask_atlas.upload(&self.queue);
        self.color_atlas.upload(&self.queue);

        let background = output_color(self.palette.background, self.srgb_target);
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
            for row in self.rows.iter().chain(self.tab_bar.iter()) {
                if row.background_count == 0 {
                    continue;
                }
                pass.set_vertex_buffer(0, row.background_buffer.slice(..));
                pass.draw(0..6, 0..row.background_count);
            }
            pass.set_pipeline(&self.glyph_pipeline);
            pass.set_bind_group(0, &self.mask_atlas.bind_group, &[]);
            for row in self.rows.iter().chain(self.tab_bar.iter()) {
                if row.glyph_count == 0 {
                    continue;
                }
                pass.set_vertex_buffer(0, row.glyph_buffer.slice(..));
                pass.draw(0..6, 0..row.glyph_count);
            }
            pass.set_pipeline(&self.color_glyph_pipeline);
            pass.set_bind_group(0, &self.color_atlas.bind_group, &[]);
            for row in self.rows.iter().chain(self.tab_bar.iter()) {
                if row.color_count == 0 {
                    continue;
                }
                pass.set_vertex_buffer(0, row.color_buffer.slice(..));
                pass.draw(0..6, 0..row.color_count);
            }
        }
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(frame);
        self.last_cursor = cursor;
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

    /// Lays out the composition overlay at the live cursor and returns the
    /// rows whose contents the overlay added, removed or moved.
    fn update_preedit(&mut self, view: &Viewport<'_>) -> Vec<u16> {
        let cells =
            self.preedit
                .as_ref()
                .zip(view.cursor())
                .map_or_else(Vec::new, |(preedit, origin)| {
                    layout_preedit(preedit, (origin.row, origin.col), view.cols(), view.rows())
                });
        let mut dirty = Vec::new();
        if cells != self.preedit_cells {
            dirty.extend(self.preedit_cells.iter().map(|cell| cell.row));
            dirty.extend(cells.iter().map(|cell| cell.row));
            dirty.sort_unstable();
            dirty.dedup();
            self.preedit_cells = cells;
        }
        dirty
    }

    /// Rebuilds and uploads the row buffers for the damaged rows.
    ///
    /// If either glyph atlas overflows while rasterizing, every cached glyph
    /// is evicted and all rows are rebuilt once with fresh allocations.
    fn update_rows(
        &mut self,
        view: &Viewport<'_>,
        layout: Layout,
        layout_changed: bool,
        cursor: Option<(u16, u16)>,
        preedit_dirty: &[u16],
    ) {
        let damage = view.damage();
        let mut rebuild_all = layout_changed || damage.is_full();
        let mut evicted = false;
        loop {
            if rebuild_all || self.tabs_dirty {
                self.rebuild_tab_bar();
                self.tabs_dirty = false;
            }
            if rebuild_all {
                for row in 0..layout.rows {
                    self.rebuild_row(view, cursor, row);
                }
            } else {
                for row in damage.changed_rows() {
                    if row < layout.rows {
                        self.rebuild_row(view, cursor, row);
                    }
                }
                // A blink or visibility toggle changes the cursor without
                // touching the grid, so rebuild the rows the cursor left or
                // arrived on.
                if cursor != self.last_cursor {
                    for (row, _) in self.last_cursor.into_iter().chain(cursor) {
                        if row < layout.rows && !damage.includes(row) {
                            self.rebuild_row(view, cursor, row);
                        }
                    }
                }
                // Composition overlay changes do not mark terminal damage;
                // repaint only the rows the old or new overlay covers.
                for &row in preedit_dirty {
                    if row < layout.rows && !damage.includes(row) {
                        self.rebuild_row(view, cursor, row);
                    }
                }
            }
            if !self.mask_atlas.overflowed && !self.color_atlas.overflowed {
                return;
            }
            if evicted {
                // A single frame needs more glyphs than the atlas can hold;
                // stop retrying and leave those glyphs unrasterized.
                tracing::warn!(
                    "glyph atlas cannot hold this frame's glyphs; some glyphs will not render"
                );
                return;
            }
            tracing::debug!("glyph atlas full; evicting cached glyphs and rebuilding the frame");
            evicted = true;
            self.evict_glyph_caches();
            rebuild_all = true;
        }
    }

    /// Rebuilds the instance lists of one row and uploads them.
    ///
    /// `cursor` is the effective cursor position for this frame (`None` when
    /// hidden, e.g. during the off phase of a blink).
    fn rebuild_row(&mut self, view: &Viewport<'_>, cursor: Option<(u16, u16)>, row: u16) {
        let Some(layout) = self.layout else {
            return;
        };
        let cell_width = layout.cell_width();
        let cell_height = layout.cell_height();
        let baseline = layout.baseline();
        let view_size = [layout.width as f32, layout.height as f32];
        let srgb_target = self.srgb_target;
        let palette = self.palette;
        let selection_color = output_color(palette.selection, srgb_target);
        let cursor_color = output_color(palette.cursor, srgb_target);
        // Bit patterns, not float equality: palette colors must match exactly
        // to skip a redundant background quad over the clear color.
        let default_background = output_color(palette.background, srgb_target).map(f32::to_bits);

        self.backgrounds.clear();
        self.glyphs.clear();
        self.color_glyphs.clear();
        let selection = view.selection_span(row);

        for col in 0..layout.cols {
            let overlay = self.preedit_cell(row, col);
            let cell = overlay.as_ref().unwrap_or_else(|| view.cell(row, col));
            let (mut fg, mut bg) = (
                color(cell.fg, palette.foreground, &palette.palette, srgb_target),
                color(cell.bg, palette.background, &palette.palette, srgb_target),
            );
            if cell.attrs.reverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.attrs.dim {
                fg = [fg[0] * 0.6, fg[1] * 0.6, fg[2] * 0.6, fg[3]];
            }
            let x = f32::from(col) * cell_width;
            let y = layout.top_offset as f32 + f32::from(row) * cell_height;
            let is_cursor = cursor == Some((row, col));
            if is_cursor {
                std::mem::swap(&mut fg, &mut bg);
                bg = cursor_color;
            }

            if bg.map(f32::to_bits) != default_background || is_cursor {
                push_background(
                    &mut self.backgrounds,
                    view_size,
                    x,
                    y,
                    cell_width,
                    cell_height,
                    bg,
                );
            }
            if selection.is_some_and(|(start, end)| col >= start && col <= end) {
                push_background(
                    &mut self.backgrounds,
                    view_size,
                    x,
                    y,
                    cell_width,
                    cell_height,
                    selection_color,
                );
            }
            push_decorations(
                &mut self.backgrounds,
                CellBox {
                    view: view_size,
                    x,
                    y,
                    width: cell_width,
                    height: cell_height,
                },
                baseline,
                cell.attrs,
                fg,
            );

            // The right half of a wide glyph carries the pen style (its
            // background and decorations are painted above) but its glyph is
            // drawn once from the leading cell.
            if cell.wide_tail {
                continue;
            }
            if cell.extra.is_none() && cell.ch == ' ' {
                continue;
            }
            let style = Style {
                bold: cell.attrs.bold,
                italic: cell.attrs.italic,
            };
            if let Some(glyph) = self.atlas_glyph(cell, style) {
                let instance = glyph_instance(glyph, x, y, view_size, fg);
                if glyph.color {
                    self.color_glyphs.push(instance);
                } else {
                    self.glyphs.push(instance);
                }
            }
        }

        self.upload_row(row);
    }

    /// The composition overlay cell at `(row, col)`, if any.
    fn preedit_cell(&self, row: u16, col: u16) -> Option<Cell> {
        self.preedit_cells
            .binary_search_by_key(&(row, col), |cell| (cell.row, cell.col))
            .ok()
            .map(|index| self.preedit_cells[index].cell.clone())
    }

    /// Rebuilds the tab bar strip from the supplied titles and active index.
    ///
    /// Tabs share the column span equally, each with its index and title
    /// clipped to its segment. The active tab uses the selection highlight
    /// and a bold label; inactive tabs sit on a faint foreground tint.
    fn rebuild_tab_bar(&mut self) {
        let Some(layout) = self.layout else {
            return;
        };
        let view_size = [layout.width as f32, layout.height as f32];
        let cell_width = layout.cell_width();
        let bar_height = layout.top_offset as f32;
        let srgb_target = self.srgb_target;
        let foreground = output_color(self.palette.foreground, srgb_target);
        let inactive = [foreground[0], foreground[1], foreground[2], 0.1];
        let active = output_color(self.palette.selection, srgb_target);
        let count = self.tabs.len();
        let cols = layout.cols;

        self.backgrounds.clear();
        self.glyphs.clear();
        self.color_glyphs.clear();
        if count > 0 && cols > 0 && bar_height > 0.0 {
            push_background(
                &mut self.backgrounds,
                view_size,
                0.0,
                0.0,
                layout.width as f32,
                bar_height,
                inactive,
            );
            for index in 0..count {
                let (start, end) = tab_span(cols, count, index);
                if start >= end {
                    continue;
                }
                let active_tab = index == self.active_tab;
                let x = f32::from(start) * cell_width;
                let width = f32::from(end - start) * cell_width;
                if active_tab {
                    push_background(
                        &mut self.backgrounds,
                        view_size,
                        x,
                        0.0,
                        width,
                        bar_height,
                        active,
                    );
                }
                let title = self.tabs[index].clone();
                let label = if end - start >= 4 {
                    format!(" {}: {title} ", index + 1)
                } else {
                    format!("{}:{title}", index + 1)
                };
                let style = Style {
                    bold: active_tab,
                    italic: false,
                };
                let mut col = start;
                for cluster in label.graphemes(true) {
                    let cells = cluster.width().clamp(1, 2);
                    let cells = u16::try_from(cells).unwrap_or(1);
                    if col.saturating_add(cells) > end {
                        break;
                    }
                    let mut cell = Cell::default();
                    let mut chars = cluster.chars();
                    cell.ch = chars.next().unwrap_or(' ');
                    let rest = chars.as_str();
                    if !rest.is_empty() {
                        cell.extra = Some(Box::new(rest.to_owned()));
                    }
                    cell.width = cells as u8;
                    let x = f32::from(col) * cell_width;
                    if let Some(glyph) = self.atlas_glyph(&cell, style) {
                        let instance = glyph_instance(glyph, x, 0.0, view_size, foreground);
                        if glyph.color {
                            self.color_glyphs.push(instance);
                        } else {
                            self.glyphs.push(instance);
                        }
                    }
                    col += cells;
                }
            }
        }

        if self.tab_bar.is_none() {
            self.tab_bar = Some(RowInstances::new(&self.device, cols.max(1)));
        }
        let Self {
            device,
            queue,
            tab_bar,
            backgrounds,
            glyphs,
            color_glyphs,
            ..
        } = self;
        if let Some(state) = tab_bar {
            upload_row_state(device, queue, state, backgrounds, glyphs, color_glyphs);
        }
    }

    /// Uploads the pending instance lists into one row's buffers.
    fn upload_row(&mut self, row: u16) {
        let Self {
            device,
            queue,
            rows,
            backgrounds,
            glyphs,
            color_glyphs,
            ..
        } = self;
        upload_row_state(
            device,
            queue,
            &mut rows[usize::from(row)],
            backgrounds,
            glyphs,
            color_glyphs,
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

    /// Rasterizes one glyph and allocates it in the mask or color atlas.
    fn place_glyph(&mut self, text: &str, style: Style) -> Option<AtlasGlyph> {
        let glyph = self.fonts.glyph(text, style)?;
        let width = glyph.width;
        let height = glyph.height;
        let left = glyph.left;
        let top = glyph.top;
        let is_color = glyph.is_color;
        let data = glyph.data.clone();
        let atlas = if is_color {
            &mut self.color_atlas
        } else {
            &mut self.mask_atlas
        };
        let (x, y) = atlas.allocate(width, height, data)?;

        Some(AtlasGlyph {
            uv_pos: [x as f32 / ATLAS_SIZE as f32, y as f32 / ATLAS_SIZE as f32],
            uv_size: [
                width as f32 / ATLAS_SIZE as f32,
                height as f32 / ATLAS_SIZE as f32,
            ],
            size: [width as f32, height as f32],
            left,
            top,
            color: is_color,
        })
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

/// Physical font size for a base size and display scale factor.
fn font_size_for(base_size: f32, scale_factor: f64) -> f32 {
    let scaled = base_size * scale_factor as f32;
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

/// The rectangle one cell occupies, in physical pixels.
#[derive(Clone, Copy)]
struct CellBox {
    view: [f32; 2],
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

/// Pushes underline and strikethrough quads for one cell.
///
/// Underline variants are all built from solid quads line by line: single and
/// double are one or two bars at the bottom of the cell, dotted and dashed
/// are runs of short segments, and curly is a stepped wave (axis-aligned
/// pieces alternating between two heights, the closest a quad list gets to a
/// zigzag).
fn push_decorations(
    out: &mut Vec<BackgroundInstance>,
    bounds: CellBox,
    baseline: f32,
    attrs: Attrs,
    color: [f32; 4],
) {
    let CellBox {
        view,
        x,
        y,
        width,
        height,
    } = bounds;
    let thickness = (height * 0.1).round().clamp(1.0, 4.0);
    let bottom = y + height - thickness;

    if attrs.strikethrough {
        let strike_y = (y + baseline - height * 0.2).clamp(y, bottom);
        push_background(out, view, x, strike_y, width, thickness, color);
    }

    match attrs.underline {
        Underline::None => {}
        Underline::Single => {
            push_background(out, view, x, bottom, width, thickness, color);
        }
        Underline::Double => {
            push_background(out, view, x, bottom, width, thickness, color);
            let upper = (bottom - 2.0 * thickness).max(y);
            push_background(out, view, x, upper, width, thickness, color);
        }
        Underline::Dotted => {
            let period = (thickness * 3.0).max(2.0);
            let mut seg_x = x;
            while seg_x < x + width - 0.5 {
                let seg_width = thickness.min(x + width - seg_x);
                push_background(out, view, seg_x, bottom, seg_width, thickness, color);
                seg_x += period;
            }
        }
        Underline::Dashed => {
            let segment = thickness * 3.0;
            let period = thickness * 4.5;
            let mut seg_x = x;
            while seg_x < x + width - 0.5 {
                let seg_width = segment.min(x + width - seg_x);
                push_background(out, view, seg_x, bottom, seg_width, thickness, color);
                seg_x += period;
            }
        }
        Underline::Curly => {
            let step = thickness.max(1.0);
            let upper = (bottom - thickness).max(y);
            let mut index = 0u32;
            let mut seg_x = x;
            while seg_x < x + width - 0.5 {
                let seg_width = step.min(x + width - seg_x);
                let seg_y = if index.is_multiple_of(2) {
                    bottom
                } else {
                    upper
                };
                push_background(out, view, seg_x, seg_y, seg_width, thickness, color);
                seg_x += step;
                index += 1;
            }
        }
    }
}

/// Builds the instance for one glyph placed at the cell origin `(x, y)`.
fn glyph_instance(
    glyph: AtlasGlyph,
    x: f32,
    y: f32,
    view: [f32; 2],
    fg: [f32; 4],
) -> GlyphInstance {
    let [view_width, view_height] = view;
    GlyphInstance {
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
        // Color glyphs sample their own RGBA; the tint is unused.
        color: if glyph.color { [1.0; 4] } else { fg },
    }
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

/// Creates the bind-group layout shared by both glyph atlases.
fn create_atlas_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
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
    })
}

/// Builds the glyph pipeline.
fn build_glyph_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    bind_group_layout: &wgpu::BindGroupLayout,
    label: &str,
) -> wgpu::RenderPipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(bind_group_layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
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
fn color(value: Color, default: [f32; 4], palette: &[[f32; 4]; 16], srgb_target: bool) -> [f32; 4] {
    let srgb = match value {
        Color::Default => default,
        Color::Indexed(index) => indexed(index, palette),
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
fn indexed(index: u8, palette: &[[f32; 4]; 16]) -> [f32; 4] {
    if let Some(color) = palette.get(usize::from(index)) {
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

/// Half-open column range `[start, end)` of one tab in the tab bar.
///
/// Tabs divide the visible columns equally; empty ranges occur when there
/// are more tabs than columns and are skipped when drawing and hit-testing.
fn tab_span(cols: u16, tabs: usize, index: usize) -> (u16, u16) {
    if cols == 0 || tabs == 0 || index >= tabs {
        return (0, 0);
    }
    let cols = u32::from(cols);
    let tabs = u32::try_from(tabs).unwrap_or(u32::MAX);
    let index = u32::try_from(index).unwrap_or(u32::MAX);
    let start = (cols * index) / tabs;
    let end = (cols * (index + 1)) / tabs;
    (
        u16::try_from(start).unwrap_or(u16::MAX),
        u16::try_from(end).unwrap_or(u16::MAX),
    )
}

/// Tab whose segment contains `col`, if any.
fn hit_tab(cols: u16, tabs: usize, col: u16) -> Option<usize> {
    if cols == 0 || tabs == 0 || col >= cols {
        return None;
    }
    (0..tabs).find(|&index| {
        let (start, end) = tab_span(cols, tabs, index);
        col >= start && col < end
    })
}

/// Pixel x to clip-space x.
fn clip_x(x: f32, width: f32) -> f32 {
    x / width * 2.0 - 1.0
}

/// Pixel y (top-down) to clip-space y.
fn clip_y(y: f32, height: f32) -> f32 {
    1.0 - y / height * 2.0
}

/// Lays out the composition overlay starting at `origin`, wrapping at the
/// right edge and clipping at the bottom. Grapheme clusters become cells
/// (wide clusters occupy two cells, with a wide-tail cell for the second)
/// styled with a single underline; the IME cursor byte range is reversed.
fn layout_preedit(preedit: &Preedit, origin: (u16, u16), cols: u16, rows: u16) -> Vec<PreeditCell> {
    if preedit.text.is_empty() || cols == 0 || rows == 0 {
        return Vec::new();
    }
    let (cursor_start, cursor_end) = preedit.cursor.unwrap_or((usize::MAX, usize::MAX));
    let mut cells = Vec::new();
    let mut row = origin.0;
    let mut col = origin.1;
    for (offset, cluster) in preedit.text.grapheme_indices(true) {
        let width = cluster.width().min(2);
        if width == 0 {
            continue;
        }
        let width = u16::try_from(width).unwrap_or(1);
        if col >= cols || u32::from(col) + u32::from(width) > u32::from(cols) {
            row = row.saturating_add(1);
            col = 0;
        }
        if row >= rows {
            break;
        }
        let width = width.min(cols - col);
        let highlighted = cursor_end > cursor_start
            && offset < cursor_end
            && offset + cluster.len() > cursor_start;
        let attrs = Attrs {
            underline: Underline::Single,
            reverse: highlighted,
            ..Attrs::default()
        };
        let mut chars = cluster.chars();
        let ch = chars.next().unwrap_or(' ');
        let rest = chars.as_str();
        cells.push(PreeditCell {
            row,
            col,
            cell: Cell {
                ch,
                fg: Color::Default,
                bg: Color::Default,
                attrs,
                wide_tail: false,
                extra: (!rest.is_empty()).then(|| Box::new(rest.to_owned())),
                width: u8::try_from(width).unwrap_or(1),
                link: None,
            },
        });
        for tail in 1..width {
            cells.push(PreeditCell {
                row,
                col: col + tail,
                cell: Cell {
                    ch: ' ',
                    fg: Color::Default,
                    bg: Color::Default,
                    attrs,
                    wide_tail: true,
                    extra: None,
                    width: 1,
                    link: None,
                },
            });
        }
        col += width;
    }
    cells
}

#[cfg(test)]
mod tests {
    use au_core::Screen;
    use au_text::Metrics;

    use super::{
        ATLAS_SIZE, Attrs, BASIC_COLORS, CellBox, DEFAULT_FONT_SIZE, Layout, Palette, Preedit,
        Shelf, Underline, clamp_scale, font_size_for, hit_tab, indexed, is_srgb_format,
        output_color, preferred_format, push_decorations, srgb_to_linear, tab_span,
        visible_cell_count,
    };

    #[test]
    fn palette_expansion() {
        assert_eq!(indexed(1, &BASIC_COLORS), BASIC_COLORS[1]);
        // 232 is the first grayscale step.
        assert_eq!(
            indexed(232, &BASIC_COLORS),
            [8.0 / 255.0, 8.0 / 255.0, 8.0 / 255.0, 1.0]
        );
        // 16 starts the 6x6x6 cube at black.
        assert_eq!(indexed(16, &BASIC_COLORS), [0.0, 0.0, 0.0, 1.0]);
        // A custom theme swaps the 16 base entries but keeps cube/gray math.
        let mut custom = BASIC_COLORS;
        custom[1] = [0.5, 0.25, 0.125, 1.0];
        assert_eq!(indexed(1, &custom), [0.5, 0.25, 0.125, 1.0]);
        assert_eq!(indexed(232, &custom), indexed(232, &BASIC_COLORS));
    }

    #[test]
    fn preedit_lays_out_clusters_and_wraps_at_the_edge() {
        let preedit = Preedit {
            text: "abあe\u{301}".to_owned(),
            cursor: None,
        };
        // Start at the second-to-last cell of a 4-column row: "a" and "b"
        // fill the row, then the wide kana wraps and occupies two cells.
        let cells = super::layout_preedit(&preedit, (0, 2), 4, 2);
        let positions: Vec<_> = cells.iter().map(|cell| (cell.row, cell.col)).collect();
        assert_eq!(positions, [(0, 2), (0, 3), (1, 0), (1, 1), (1, 2)]);
        assert!(
            cells
                .iter()
                .all(|cell| cell.cell.attrs.underline == Underline::Single)
        );
        assert!(!cells[2].cell.wide_tail && cells[2].cell.width == 2);
        assert!(cells[3].cell.wide_tail);
        // The combining sequence stays one cluster in the last cell.
        assert_eq!(cells[4].cell.ch, 'e');
        assert_eq!(
            cells[4].cell.extra.as_deref().map(String::as_str),
            Some("\u{301}")
        );
        assert!(!cells[2].cell.attrs.reverse);
    }

    #[test]
    fn preedit_highlights_cursor_bytes_and_clips_at_bottom() {
        let preedit = Preedit {
            text: "あい".to_owned(),
            cursor: Some((3, 6)),
        };
        let cells = super::layout_preedit(&preedit, (0, 0), 4, 2);
        assert_eq!(cells.len(), 4);
        assert!(!cells[0].cell.attrs.reverse);
        assert!(!cells[1].cell.attrs.reverse);
        assert!(cells[2].cell.attrs.reverse);
        assert!(cells[3].cell.attrs.reverse);

        // Starting at the last two columns of the bottom row, "い" would wrap
        // onto the row below the bottom edge and is clipped.
        let clipped = super::layout_preedit(&preedit, (0, 2), 4, 1);
        assert_eq!(clipped.len(), 2);
        assert!(clipped.iter().all(|cell| cell.row == 0));
        let empty = Preedit::default();
        assert_eq!(
            super::layout_preedit(&empty, (0, 0), 4, 2),
            Vec::<super::PreeditCell>::new()
        );
    }

    #[test]
    fn default_palette_uses_the_documented_constants() {
        let palette = Palette::default();
        assert_eq!(palette.foreground, super::FOREGROUND);
        assert_eq!(palette.background, super::BACKGROUND);
        assert_eq!(palette.cursor, super::FOREGROUND);
        assert_eq!(palette.selection, super::SELECTION);
        assert_eq!(palette.palette, BASIC_COLORS);
    }

    #[test]
    fn scale_factor_scales_font_size() {
        assert_eq!(font_size_for(DEFAULT_FONT_SIZE, 1.0), DEFAULT_FONT_SIZE);
        assert_eq!(font_size_for(DEFAULT_FONT_SIZE, 1.25), 20.0);
        assert_eq!(font_size_for(DEFAULT_FONT_SIZE, 1.5), 24.0);
        assert_eq!(font_size_for(DEFAULT_FONT_SIZE, 1.75), 28.0);
        assert!(font_size_for(DEFAULT_FONT_SIZE, 2.0) > DEFAULT_FONT_SIZE);
        assert!(font_size_for(24.0, 1.0) > font_size_for(16.0, 1.0));
        assert_eq!(font_size_for(0.0, 1.0), 1.0);
        assert_eq!(clamp_scale(f64::NAN), 1.0);
        assert_eq!(clamp_scale(0.0), 0.25);
        assert_eq!(clamp_scale(100.0), 8.0);
        assert_eq!(clamp_scale(1.25), 1.25);
        assert_eq!(clamp_scale(1.5), 1.5);
        assert_eq!(clamp_scale(1.75), 1.75);
    }

    #[test]
    fn visible_cells_fit_and_clamp() {
        assert_eq!(visible_cell_count(100, 10.0, 80), 10);
        assert_eq!(visible_cell_count(100, 10.0, 5), 5);
        assert_eq!(visible_cell_count(0, 10.0, 80), 0);
        assert_eq!(visible_cell_count(100, 0.0, 80), 80);
    }

    #[test]
    fn shelf_allocates_rows_and_reports_full() {
        let mut shelf = Shelf {
            x: 0,
            y: 0,
            height: 0,
        };
        assert_eq!(shelf.allocate(10, 16), Some((0, 0)));
        assert_eq!(shelf.allocate(10, 20), Some((10, 0)));
        // A full-width glyph wraps to a new row below the tallest glyph.
        let wide = shelf.allocate(ATLAS_SIZE, 12);
        assert_eq!(wide, Some((0, 20)));
        assert_eq!(shelf.allocate(10, 16), Some((0, 32)));
        // A glyph taller or wider than the atlas never fits.
        let mut empty = Shelf {
            x: 0,
            y: 0,
            height: 0,
        };
        assert_eq!(empty.allocate(ATLAS_SIZE + 1, 16), None);
        assert_eq!(empty.allocate(ATLAS_SIZE, ATLAS_SIZE), Some((0, 0)));
        // After filling the atlas there is no room left at any origin.
        assert_eq!(empty.allocate(1, 1), None);
        // Resetting the shelf makes room again (atlas eviction).
        empty.x = 0;
        empty.y = 0;
        empty.height = 0;
        assert_eq!(empty.allocate(10, 16), Some((0, 0)));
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
        let grid = (screen.cols(), screen.rows());
        let base = Layout::new(800, 600, grid.0, grid.1, metrics);
        assert_eq!((base.cols, base.rows), (80, 24));
        // Identical inputs produce an equal layout (no row rebuild).
        assert_eq!(base, Layout::new(800, 600, grid.0, grid.1, metrics));
        // A narrower surface shrinks the grid.
        let narrower = Layout::new(790, 600, grid.0, grid.1, metrics);
        assert_ne!(base, narrower);
        assert_eq!((narrower.cols, narrower.rows), (79, 24));
        // A DPI-driven metric change invalidates the layout too.
        let scaled = Layout::new(
            800,
            600,
            grid.0,
            grid.1,
            Metrics {
                cell_width: 15.0,
                cell_height: 30.0,
                baseline: 22.0,
            },
        );
        assert_ne!(base, scaled);
        // One row is reserved for the tab bar: 600 - 30 = 570 / 30 = 19.
        assert_eq!((scaled.cols, scaled.rows), (53, 19));
        // The layout is clamped to the terminal grid, not the window.
        let tiny = Screen::new(4, 2);
        let clamped = Layout::new(800, 600, tiny.cols(), tiny.rows(), metrics);
        assert_eq!((clamped.cols, clamped.rows), (4, 2));
        // The baseline is part of the layout: changing it rebuilds rows.
        let shifted = Layout::new(
            800,
            600,
            grid.0,
            grid.1,
            Metrics {
                baseline: 16.0,
                ..metrics
            },
        );
        assert_ne!(base, shifted);
        assert_eq!(shifted.baseline(), 16.0);
    }

    #[test]
    fn tab_spans_partition_columns_and_hit_test_segments() {
        let cols = 10;
        assert_eq!(tab_span(cols, 3, 0), (0, 3));
        assert_eq!(tab_span(cols, 3, 1), (3, 6));
        assert_eq!(tab_span(cols, 3, 2), (6, 10));
        assert_eq!(tab_span(cols, 3, 3), (0, 0));
        assert_eq!(hit_tab(cols, 3, 0), Some(0));
        assert_eq!(hit_tab(cols, 3, 2), Some(0));
        assert_eq!(hit_tab(cols, 3, 3), Some(1));
        assert_eq!(hit_tab(cols, 3, 9), Some(2));
        assert_eq!(hit_tab(cols, 0, 0), None);
        assert_eq!(hit_tab(cols, 3, 10), None);
        // More tabs than columns: empty segments are skipped, never hit.
        assert_eq!(tab_span(2, 4, 0), (0, 0));
        assert_eq!(hit_tab(2, 4, 0), Some(1));
        assert_eq!(hit_tab(2, 4, 1), Some(3));
    }

    fn decoration_bounds(attrs: Attrs) -> (Vec<super::BackgroundInstance>, CellBox) {
        let bounds = CellBox {
            view: [800.0, 600.0],
            x: 20.0,
            y: 40.0,
            width: 10.0,
            height: 20.0,
        };
        let mut out = Vec::new();
        push_decorations(&mut out, bounds, 13.5, attrs, [1.0; 4]);
        (out, bounds)
    }

    #[test]
    fn decoration_quads_stay_inside_the_cell() {
        let cases = [
            (Attrs::default(), 0),
            (
                Attrs {
                    underline: Underline::Single,
                    strikethrough: true,
                    ..Attrs::default()
                },
                2,
            ),
            (
                Attrs {
                    underline: Underline::Double,
                    ..Attrs::default()
                },
                2,
            ),
            (
                Attrs {
                    underline: Underline::Dotted,
                    ..Attrs::default()
                },
                2,
            ),
            (
                Attrs {
                    underline: Underline::Dashed,
                    ..Attrs::default()
                },
                2,
            ),
            (
                Attrs {
                    underline: Underline::Curly,
                    ..Attrs::default()
                },
                5,
            ),
            (
                Attrs {
                    strikethrough: true,
                    ..Attrs::default()
                },
                1,
            ),
        ];
        for (attrs, expected) in cases {
            let (quads, bounds) = decoration_bounds(attrs);
            assert_eq!(quads.len(), expected, "unexpected quad count for {attrs:?}");
            for quad in &quads {
                // Undo the clip-space transform to recover pixel bounds.
                let left = quad.pos[0].midpoint(1.0) * bounds.view[0];
                let top = (1.0 - quad.pos[1]) / 2.0 * bounds.view[1];
                let right = left + quad.size[0] / 2.0 * bounds.view[0];
                let bottom = top - quad.size[1] / 2.0 * bounds.view[1];
                assert!(quad.size[0] > 0.0 && quad.size[1] < 0.0, "clockwise quad");
                assert!(
                    left >= bounds.x - 0.01
                        && right <= bounds.x + bounds.width + 0.01
                        && top >= bounds.y - 0.01
                        && bottom <= bounds.y + bounds.height + 0.01,
                    "{attrs:?} quad outside cell: {left},{top}..{right},{bottom}"
                );
            }
        }
    }
}
