//! wgpu renderer for au-terminal: instanced background quads, a glyph atlas
//! and the cursor.
//!
//! The renderer reads [`au_core::Screen`] snapshots and owns no terminal
//! semantics. Glyph rasterization is delegated to [`au_text::FontSystem`],
//! which is cached, and the resulting bitmaps are packed into one R8 atlas
//! texture.
//!
//! First slice notes: the whole screen is redrawn every frame (damage
//! tracking comes later), the atlas never evicts (it is 2048x2048 and logs
//! when full), and DPI changes simply resize the surface.

// GPU math is all about small pixel coordinates: converting between
// integer dimensions and f32 clip space is intentional everywhere below.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::collections::HashMap;

use au_core::{Cell, Color, Screen};
use au_text::{FontSystem, Style};
use bytemuck::{Pod, Zeroable};

/// Atlas texture edge length in pixels.
const ATLAS_SIZE: u32 = 2048;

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
    #[error("could not create a GPU device: {0}")]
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

/// A growable instance buffer.
struct InstanceBuffer {
    buffer: wgpu::Buffer,
    capacity: u64,
}

impl InstanceBuffer {
    const INITIAL_CAPACITY: u64 = 64 * 1024;

    fn new(device: &wgpu::Device, label: &str) -> Self {
        Self {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: Self::INITIAL_CAPACITY,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            capacity: Self::INITIAL_CAPACITY,
        }
    }

    fn upload<T: Pod>(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, data: &[T]) {
        let bytes = bytemuck::cast_slice(data);
        if bytes.is_empty() {
            return;
        }
        let needed = bytes.len() as u64;
        if needed > self.capacity {
            let capacity = needed.next_power_of_two();
            self.buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("instances"),
                size: capacity,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.capacity = capacity;
        }
        queue.write_buffer(&self.buffer, 0, bytes);
    }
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

/// Where a rasterized glyph lives in the atlas.
#[derive(Clone, PartialEq, Eq, Hash)]
struct GlyphKey {
    text: String,
    style: Style,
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

/// The GPU renderer.
pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,

    background_pipeline: wgpu::RenderPipeline,
    glyph_pipeline: wgpu::RenderPipeline,
    background_buffer: InstanceBuffer,
    glyph_buffer: InstanceBuffer,

    atlas_texture: wgpu::Texture,
    atlas_bind_group: wgpu::BindGroup,
    shelf: Shelf,
    uploads: Vec<Upload>,
    glyph_cache: HashMap<GlyphKey, Option<AtlasGlyph>>,
    atlas_full_logged: bool,

    fonts: FontSystem,
    backgrounds: Vec<BackgroundInstance>,
    glyphs: Vec<GlyphInstance>,
}

impl Renderer {
    /// Creates the GPU state for `target` (usually `Arc<winit::Window>`) with
    /// an initial surface size.
    ///
    /// # Errors
    /// Returns an error when the surface, adapter or device cannot be created.
    pub fn new(
        target: impl Into<wgpu::SurfaceTarget<'static>>,
        width: u32,
        height: u32,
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
        let format = capabilities.formats[0];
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

        Ok(Self {
            surface,
            background_pipeline,
            glyph_pipeline,
            background_buffer: InstanceBuffer::new(&device, "backgrounds"),
            glyph_buffer: InstanceBuffer::new(&device, "glyphs"),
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
            glyph_cache: HashMap::new(),
            atlas_full_logged: false,
            fonts: FontSystem::new(),
            backgrounds: Vec::new(),
            glyphs: Vec::new(),
        })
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

    /// Updates the surface for a new window size.
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    /// Draws one screen and presents it.
    pub fn draw(&mut self, screen: &Screen) {
        self.build_instances(screen);
        self.upload_atlas();

        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            other => {
                tracing::debug!(?other, "skipping frame: surface unavailable");
                return;
            }
        };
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
                            r: f64::from(BACKGROUND[0]),
                            g: f64::from(BACKGROUND[1]),
                            b: f64::from(BACKGROUND[2]),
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
            if !self.backgrounds.is_empty() {
                pass.set_pipeline(&self.background_pipeline);
                pass.set_vertex_buffer(0, self.background_buffer.buffer.slice(..));
                pass.draw(0..6, 0..self.backgrounds.len() as u32);
            }
            if !self.glyphs.is_empty() {
                pass.set_pipeline(&self.glyph_pipeline);
                pass.set_bind_group(0, &self.atlas_bind_group, &[]);
                pass.set_vertex_buffer(0, self.glyph_buffer.buffer.slice(..));
                pass.draw(0..6, 0..self.glyphs.len() as u32);
            }
        }
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(frame);
    }

    /// Rebuilds the instance lists for `screen`.
    fn build_instances(&mut self, screen: &Screen) {
        self.backgrounds.clear();
        self.glyphs.clear();

        let metrics = self.fonts.metrics();
        let (cell_width, cell_height) = (metrics.cell_width, metrics.cell_height);
        let (view_width, view_height) = (self.config.width as f32, self.config.height as f32);
        let cols = (view_width / cell_width) as u16;
        let rows = (view_height / cell_height) as u16;
        let cursor = screen.cursor();
        let cursor_visible = screen.modes().cursor_visible;

        for row in 0..rows.min(screen.rows()) {
            for col in 0..cols.min(screen.cols()) {
                let cell = screen.cell(row, col);
                if cell.wide_tail {
                    continue;
                }
                let (mut fg, mut bg) = (color(cell.fg, FOREGROUND), color(cell.bg, BACKGROUND));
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

                if bg != BACKGROUND || is_cursor {
                    self.push_background(x, y, cell_width, cell_height, bg);
                }
                if cell.attrs.underline {
                    self.push_background(x, y + cell_height - 2.0, cell_width, 2.0, fg);
                }

                let text = glyph_text(cell);
                if text == " " || text.is_empty() {
                    continue;
                }
                let style = Style {
                    bold: cell.attrs.bold,
                    italic: cell.attrs.italic,
                };
                if let Some(glyph) = self.atlas_glyph(&text, style) {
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
        }

        let device = &self.device;
        let queue = &self.queue;
        self.background_buffer
            .upload(device, queue, &self.backgrounds);
        self.glyph_buffer.upload(device, queue, &self.glyphs);
    }

    fn push_background(&mut self, x: f32, y: f32, width: f32, height: f32, color: [f32; 4]) {
        let (view_width, view_height) = (self.config.width as f32, self.config.height as f32);
        self.backgrounds.push(BackgroundInstance {
            pos: [clip_x(x, view_width), clip_y(y, view_height)],
            size: [width / view_width * 2.0, -height / view_height * 2.0],
            color,
        });
    }

    /// Returns the atlas placement for `text`, rasterizing if needed.
    fn atlas_glyph(&mut self, text: &str, style: Style) -> Option<AtlasGlyph> {
        let key = GlyphKey {
            text: text.to_string(),
            style,
        };
        if let Some(cached) = self.glyph_cache.get(&key) {
            return *cached;
        }

        let Some(glyph) = self.fonts.glyph(text, style) else {
            self.glyph_cache.insert(key, None);
            return None;
        };

        let (width, height) = (glyph.width, glyph.height);
        let Some((x, y)) = self.shelf.allocate(width, height) else {
            if !self.atlas_full_logged {
                tracing::warn!("glyph atlas is full; further glyphs will not render");
                self.atlas_full_logged = true;
            }
            self.glyph_cache.insert(key, None);
            return None;
        };

        let placed = AtlasGlyph {
            uv_pos: [x as f32 / ATLAS_SIZE as f32, y as f32 / ATLAS_SIZE as f32],
            uv_size: [
                width as f32 / ATLAS_SIZE as f32,
                height as f32 / ATLAS_SIZE as f32,
            ],
            size: [width as f32, height as f32],
            left: glyph.left,
            top: glyph.top,
        };
        self.uploads.push(Upload {
            x,
            y,
            width,
            height,
            data: glyph.data.clone(),
        });
        self.glyph_cache.insert(key, Some(placed));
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
                array_stride: std::mem::size_of::<BackgroundInstance>() as wgpu::BufferAddress,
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
                array_stride: std::mem::size_of::<GlyphInstance>() as wgpu::BufferAddress,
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

/// The text of one cell: the base character plus any combining marks.
fn glyph_text(cell: &Cell) -> String {
    let mut text = String::new();
    text.push(cell.ch);
    if let Some(extra) = &cell.extra {
        text.push_str(extra);
    }
    text
}

/// Converts a terminal color into RGBA floats.
fn color(value: Color, default: [f32; 4]) -> [f32; 4] {
    match value {
        Color::Default => default,
        Color::Indexed(index) => indexed(index),
        Color::Rgb(r, g, b) => [
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            1.0,
        ],
    }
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
    use super::{BASIC_COLORS, indexed};

    #[test]
    fn palette_expansion() {
        assert_eq!(indexed(1), BASIC_COLORS[1]);
        // 232 is the first grayscale step.
        assert_eq!(indexed(232), [8.0 / 255.0, 8.0 / 255.0, 8.0 / 255.0, 1.0]);
        // 16 starts the 6x6x6 cube at black.
        assert_eq!(indexed(16), [0.0, 0.0, 0.0, 1.0]);
    }
}
