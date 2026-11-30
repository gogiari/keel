use bytemuck::{Pod, Zeroable};
use keel_dom::{Dom, NodeId, NodeKind};
use keel_layout::{TextContext, rgba_from_background};
use parley::PositionedLayoutItem;
use std::collections::HashMap;
use std::path::Path;
use style::color::ColorSpace;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::Format;
use swash::FontRef;
use wgpu::util::DeviceExt;

const ATLAS_SIZE: u32 = 2048;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    viewport: [f32; 2],
    _pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct QuadInstance {
    pub bounds: [f32; 4],
    pub bg_color: [f32; 4],
    pub border_color: [f32; 4],
    pub radii: [f32; 4],
    pub border_width: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct GlyphInstance {
    pub bounds: [f32; 4],
    pub uv: [f32; 4],
    pub color: [f32; 4],
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct GlyphKey {
    font_blob_id: u64,
    font_index: u32,
    glyph_id: u16,
    size_q4: u32,
}

#[derive(Clone, Copy)]
struct CachedGlyph {
    uv: [f32; 4],
    left: f32,
    top: f32,
    width: f32,
    height: f32,
}

struct GlyphAtlas {
    pixels: Vec<u8>,
    cursor_x: u32,
    cursor_y: u32,
    row_height: u32,
    cache: HashMap<GlyphKey, CachedGlyph>,
    scale_cx: ScaleContext,
    dirty: bool,
}

impl GlyphAtlas {
    fn new() -> Self {
        Self {
            pixels: vec![0u8; (ATLAS_SIZE * ATLAS_SIZE) as usize],
            cursor_x: 1,
            cursor_y: 1,
            row_height: 0,
            cache: HashMap::new(),
            scale_cx: ScaleContext::new(),
            dirty: true,
        }
    }

    fn get_or_rasterize(
        &mut self,
        font_data: &[u8],
        font_blob_id: u64,
        font_index: u32,
        glyph_id: u16,
        font_size_px: f32,
        dpr: f32,
    ) -> Option<CachedGlyph> {
        let physical_size = (font_size_px * dpr).max(1.0);
        let key = GlyphKey {
            font_blob_id,
            font_index,
            glyph_id,
            size_q4: (physical_size * 16.0).round() as u32,
        };
        if let Some(&cached) = self.cache.get(&key) {
            return Some(cached);
        }

        let font_ref = FontRef::from_index(font_data, font_index as usize)?;
        let mut scaler = self
            .scale_cx
            .builder(font_ref)
            .size(physical_size)
            .hint(true)
            .build();
        let img = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ])
        .format(Format::Alpha)
        .render(&mut scaler, glyph_id)?;

        let w = img.placement.width;
        let h = img.placement.height;
        if w == 0 || h == 0 {
            let empty = CachedGlyph {
                uv: [0.0; 4],
                left: 0.0,
                top: 0.0,
                width: 0.0,
                height: 0.0,
            };
            self.cache.insert(key, empty);
            return Some(empty);
        }

        if self.cursor_x + w + 1 >= ATLAS_SIZE {
            self.cursor_x = 1;
            self.cursor_y += self.row_height + 1;
            self.row_height = 0;
        }
        if self.cursor_y + h + 1 >= ATLAS_SIZE {
            // Atlas full: reset for v0
            self.pixels.fill(0);
            self.cache.clear();
            self.cursor_x = 1;
            self.cursor_y = 1;
            self.row_height = 0;
        }

        let x0 = self.cursor_x;
        let y0 = self.cursor_y;
        for row in 0..h {
            let dst = ((y0 + row) * ATLAS_SIZE + x0) as usize;
            let src = (row * w) as usize;
            if img.data.len() >= src + w as usize {
                self.pixels[dst..dst + w as usize]
                    .copy_from_slice(&img.data[src..src + w as usize]);
            }
        }
        self.cursor_x += w + 1;
        self.row_height = self.row_height.max(h);
        self.dirty = true;

        let inv = 1.0 / ATLAS_SIZE as f32;
        let cached = CachedGlyph {
            uv: [
                x0 as f32 * inv,
                y0 as f32 * inv,
                (x0 + w) as f32 * inv,
                (y0 + h) as f32 * inv,
            ],
            left: img.placement.left as f32 / dpr,
            top: img.placement.top as f32 / dpr,
            width: w as f32 / dpr,
            height: h as f32 / dpr,
        };
        self.cache.insert(key, cached);
        Some(cached)
    }
}

pub struct DrawBatch {
    pub quad_start: u32,
    pub quad_end: u32,
    pub glyph_start: u32,
    pub glyph_end: u32,
}

pub struct SceneList {
    pub quads: Vec<QuadInstance>,
    pub glyphs: Vec<GlyphInstance>,
    pub batches: Vec<DrawBatch>,
    pub clear_color: [f64; 4],
}

pub struct GpuRenderer {
    format: wgpu::TextureFormat,
    quad_pipeline: wgpu::RenderPipeline,
    glyph_pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    quad_bind_group: wgpu::BindGroup,
    glyph_bind_group: wgpu::BindGroup,
    atlas_tex: wgpu::Texture,
    atlas: GlyphAtlas,
}

impl GpuRenderer {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("keel-uniforms"),
            contents: bytemuck::bytes_of(&Uniforms {
                viewport: [1280.0, 800.0],
                _pad: [0.0; 2],
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let quad_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("keel-quad-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let quad_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("keel-quad-bg"),
            layout: &quad_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            }],
        });

        let quad_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("keel-quad-wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("quad.wgsl").into()),
        });

        let quad_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("keel-quad-pl"),
            bind_group_layouts: &[Some(&quad_bgl)],
            immediate_size: 0,
        });

        let quad_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("keel-quad-pipeline"),
            layout: Some(&quad_layout),
            vertex: wgpu::VertexState {
                module: &quad_shader,
                entry_point: Some("vs_main"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<QuadInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x4,
                        1 => Float32x4,
                        2 => Float32x4,
                        3 => Float32x4,
                        4 => Float32x4,
                    ],
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &quad_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        // Glyph atlas texture + pipeline
        let atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("keel-glyph-atlas"),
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
        });
        let atlas_view = atlas_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let atlas_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let glyph_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("keel-glyph-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let glyph_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("keel-glyph-bg"),
            layout: &glyph_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&atlas_sampler),
                },
            ],
        });

        let glyph_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("keel-glyph-wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("glyph.wgsl").into()),
        });

        let glyph_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("keel-glyph-pl"),
            bind_group_layouts: &[Some(&glyph_bgl)],
            immediate_size: 0,
        });

        let glyph_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("keel-glyph-pipeline"),
            layout: Some(&glyph_layout),
            vertex: wgpu::VertexState {
                module: &glyph_shader,
                entry_point: Some("vs_main"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<GlyphInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x4,
                        1 => Float32x4,
                        2 => Float32x4,
                    ],
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &glyph_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        Self {
            format,
            quad_pipeline,
            glyph_pipeline,
            uniform_buf,
            quad_bind_group,
            glyph_bind_group,
            atlas_tex,
            atlas: GlyphAtlas::new(),
        }
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    pub fn build_scene(&mut self, dom: &Dom, text: &TextContext, dpr: f32) -> SceneList {
        let mut quads = Vec::with_capacity(128);
        let mut glyphs = Vec::with_capacity(512);
        let mut batches = vec![DrawBatch {
            quad_start: 0,
            quad_end: 0,
            glyph_start: 0,
            glyph_end: 0,
        }];
        let clear = dom
            .node(dom.body_id)
            .and_then(|n| n.computed_values())
            .map(|cv| {
                let c = rgba_from_background(&cv);
                [
                    c[0] as f64 / 255.0,
                    c[1] as f64 / 255.0,
                    c[2] as f64 / 255.0,
                    1.0,
                ]
            })
            .unwrap_or([1.0, 1.0, 1.0, 1.0]);

        self.walk_paint(
            dom,
            text,
            dom.html_id,
            dpr,
            1.0,
            &mut quads,
            &mut glyphs,
            &mut batches,
        );
        if let Some(last) = batches.last_mut() {
            last.quad_end = quads.len() as u32;
            last.glyph_end = glyphs.len() as u32;
        }
        batches.retain(|b| b.quad_end > b.quad_start || b.glyph_end > b.glyph_start);
        SceneList {
            quads,
            glyphs,
            batches,
            clear_color: clear,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_paint(
        &mut self,
        dom: &Dom,
        text: &TextContext,
        id: NodeId,
        dpr: f32,
        parent_opacity: f32,
        quads: &mut Vec<QuadInstance>,
        glyphs: &mut Vec<GlyphInstance>,
        batches: &mut Vec<DrawBatch>,
    ) {
        let Some(node) = dom.nodes.get(id) else {
            return;
        };
        if node.taffy_style.display == taffy::Display::None {
            return;
        }
        match &node.kind {
            NodeKind::Element(_) => {
                let r = node.abs_rect;
                let cv = node.computed_values();
                let mut opacity = parent_opacity;
                let mut self_visible = true;

                if let Some(ref cv) = cv {
                    opacity *= cv.get_effects().opacity.clamp(0.0, 1.0);
                    if opacity <= 0.001 {
                        return;
                    }
                    self_visible = cv.get_inherited_box().visibility
                        == style::values::specified::box_::Visibility::Visible;

                    // Suppress VisuallyHidden / sr-only 1x1 clipped subtrees (Radix FocusGuard, BubbleSelect, VisuallyHidden)
                    let overflow_clipped = cv.get_box().overflow_x
                        != style::values::specified::box_::Overflow::Visible
                        || cv.get_box().overflow_y
                            != style::values::specified::box_::Overflow::Visible;
                    if overflow_clipped && r.width <= 1.5 && r.height <= 1.5 {
                        return;
                    }
                }

                // Start a fresh draw batch when entering a positioned overlay / stacking layer
                // if the current batch already has glyphs (so overlay quads cover underlying text).
                let is_overlay_layer = dom.stacking_order_key(id).0 >= 2;
                if is_overlay_layer {
                    if let Some(last) = batches.last_mut() {
                        if glyphs.len() as u32 > last.glyph_start {
                            last.quad_end = quads.len() as u32;
                            last.glyph_end = glyphs.len() as u32;
                            batches.push(DrawBatch {
                                quad_start: quads.len() as u32,
                                quad_end: quads.len() as u32,
                                glyph_start: glyphs.len() as u32,
                                glyph_end: glyphs.len() as u32,
                            });
                        }
                    }
                }

                if self_visible && r.width > 0.0 && r.height > 0.0 {
                    if let Some(ref cv) = cv {
                        let bg_u8 = rgba_from_background(cv);
                        let bg = [
                            bg_u8[0] as f32 / 255.0,
                            bg_u8[1] as f32 / 255.0,
                            bg_u8[2] as f32 / 255.0,
                            (bg_u8[3] as f32 / 255.0) * opacity,
                        ];
                        let border = cv.get_border();
                        let bw = [
                            if border.border_top_style.none_or_hidden() { 0.0 } else { border.border_top_width.0.to_f32_px() },
                            if border.border_right_style.none_or_hidden() { 0.0 } else { border.border_right_width.0.to_f32_px() },
                            if border.border_bottom_style.none_or_hidden() { 0.0 } else { border.border_bottom_width.0.to_f32_px() },
                            if border.border_left_style.none_or_hidden() { 0.0 } else { border.border_left_width.0.to_f32_px() },
                        ];
                        let cur_color = cv.slow_clone_color();
                        let bc_abs = border
                            .border_top_color
                            .resolve_to_absolute(&cur_color)
                            .to_color_space(ColorSpace::Srgb);
                        let bc = [
                            bc_abs.components.0.clamp(0.0, 1.0),
                            bc_abs.components.1.clamp(0.0, 1.0),
                            bc_abs.components.2.clamp(0.0, 1.0),
                            bc_abs.alpha.clamp(0.0, 1.0) * opacity,
                        ];
                        let rad = |lp: &style::values::computed::BorderCornerRadius| -> f32 {
                            lp.0.width.0.resolve(style::values::computed::Length::new(r.width)).px()
                        };
                        let radii = [
                            rad(&border.border_top_left_radius),
                            rad(&border.border_top_right_radius),
                            rad(&border.border_bottom_right_radius),
                            rad(&border.border_bottom_left_radius),
                        ];
                        let has_border = bw.iter().any(|&w| w > 0.0) && bc[3] > 0.001;
                        if bg[3] > 0.001 || has_border {
                            quads.push(QuadInstance {
                                bounds: [r.x, r.y, r.width, r.height],
                                bg_color: bg,
                                border_color: bc,
                                radii,
                                border_width: bw,
                            });
                        }
                    }
                }
                if let Some(layout) = text.layouts.get(&id) {
                    if self_visible {
                        let pad = node.final_layout.padding;
                        let bdr = node.final_layout.border;
                        let origin_x = r.x + pad.left + bdr.left;
                        let origin_y = r.y + pad.top + bdr.top;
                        self.emit_text_layout(layout, origin_x, origin_y, dpr, opacity, glyphs);
                    }
                } else {
                    for c in dom.paint_sorted_children(id) {
                        self.walk_paint(dom, text, c, dpr, opacity, quads, glyphs, batches);
                    }
                }
            }
            NodeKind::Text(_) => {
                if let Some(layout) = text.layouts.get(&id) {
                    let origin_x = node.abs_rect.x;
                    let origin_y = node.abs_rect.y;
                    self.emit_text_layout(layout, origin_x, origin_y, dpr, parent_opacity, glyphs);
                }
            }
            NodeKind::Document => {
                for c in dom.paint_sorted_children(id) {
                    self.walk_paint(dom, text, c, dpr, parent_opacity, quads, glyphs, batches);
                }
            }
            NodeKind::Comment(_) => {}
        }
    }

    fn emit_text_layout(
        &mut self,
        layout: &parley::Layout<[u8; 4]>,
        origin_x: f32,
        origin_y: f32,
        dpr: f32,
        opacity: f32,
        glyphs: &mut Vec<GlyphInstance>,
    ) {
        for line in layout.lines() {
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                    let run = glyph_run.run();
                    let font = run.font();
                    let font_size = run.font_size();
                    let color_u8 = glyph_run.style().brush;
                    let color = [
                        color_u8[0] as f32 / 255.0,
                        color_u8[1] as f32 / 255.0,
                        color_u8[2] as f32 / 255.0,
                        (color_u8[3] as f32 / 255.0) * opacity,
                    ];
                    let mut run_x = glyph_run.offset();
                    let run_y = glyph_run.baseline();
                    for glyph in glyph_run.glyphs() {
                        let gx = origin_x + run_x + glyph.x;
                        let gy = origin_y + run_y - glyph.y;
                        run_x += glyph.advance;
                        if let Some(cached) = self.atlas.get_or_rasterize(
                            font.data.as_ref(),
                            font.data.id(),
                            font.index,
                            glyph.id as u16,
                            font_size,
                            dpr,
                        ) {
                            if cached.width > 0.0 && cached.height > 0.0 {
                                glyphs.push(GlyphInstance {
                                    bounds: [
                                        gx + cached.left,
                                        gy - cached.top,
                                        cached.width,
                                        cached.height,
                                    ],
                                    uv: cached.uv,
                                    color,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn render_to_view(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        view: &wgpu::TextureView,
        scene: &SceneList,
        width: f32,
        height: f32,
    ) {
        queue.write_buffer(
            &self.uniform_buf,
            0,
            bytemuck::bytes_of(&Uniforms {
                viewport: [width, height],
                _pad: [0.0; 2],
            }),
        );

        if self.atlas.dirty {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.atlas_tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &self.atlas.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(ATLAS_SIZE),
                    rows_per_image: Some(ATLAS_SIZE),
                },
                wgpu::Extent3d {
                    width: ATLAS_SIZE,
                    height: ATLAS_SIZE,
                    depth_or_array_layers: 1,
                },
            );
            self.atlas.dirty = false;
        }

        let quad_buf = if !scene.quads.is_empty() {
            Some(device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("keel-quad-instances"),
                contents: bytemuck::cast_slice(&scene.quads),
                usage: wgpu::BufferUsages::VERTEX,
            }))
        } else {
            None
        };

        let glyph_buf = if !scene.glyphs.is_empty() {
            Some(device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("keel-glyph-instances"),
                contents: bytemuck::cast_slice(&scene.glyphs),
                usage: wgpu::BufferUsages::VERTEX,
            }))
        } else {
            None
        };

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("keel-frame-encoder"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("keel-main-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: scene.clear_color[0],
                            g: scene.clear_color[1],
                            b: scene.clear_color[2],
                            a: scene.clear_color[3],
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            for batch in &scene.batches {
                if batch.quad_end > batch.quad_start {
                    if let Some(ref qb) = quad_buf {
                        pass.set_pipeline(&self.quad_pipeline);
                        pass.set_bind_group(0, &self.quad_bind_group, &[]);
                        pass.set_vertex_buffer(0, qb.slice(..));
                        pass.draw(0..6, batch.quad_start..batch.quad_end);
                    }
                }
                if batch.glyph_end > batch.glyph_start {
                    if let Some(ref gb) = glyph_buf {
                        pass.set_pipeline(&self.glyph_pipeline);
                        pass.set_bind_group(0, &self.glyph_bind_group, &[]);
                        pass.set_vertex_buffer(0, gb.slice(..));
                        pass.draw(0..6, batch.glyph_start..batch.glyph_end);
                    }
                }
            }
        }
        queue.submit(Some(encoder.finish()));
    }

    pub fn capture_rgba(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: &SceneList,
        width: u32,
        height: u32,
        dpr: f32,
    ) -> Result<(u32, u32, Vec<u8>), String> {
        let phys_w = ((width as f32) * dpr).round().max(1.0) as u32;
        let phys_h = ((height as f32) * dpr).round().max(1.0) as u32;
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("keel-offscreen"),
            size: wgpu::Extent3d {
                width: phys_w,
                height: phys_h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        self.render_to_view(device, queue, &view, scene, width as f32, height as f32);

        let bytes_per_row = (phys_w * 4).div_ceil(256) * 256;
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("keel-readback"),
            size: (bytes_per_row * phys_h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(phys_h),
                },
            },
            wgpu::Extent3d {
                width: phys_w,
                height: phys_h,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(Some(encoder.finish()));

        let slice = buf.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        rx.recv()
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:?}"))?;

        let data = slice.get_mapped_range().map_err(|e| format!("{e:?}"))?;
        let is_bgra = matches!(
            self.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let mut rgba = Vec::with_capacity((phys_w * phys_h * 4) as usize);
        for y in 0..phys_h {
            let row_start = (y * bytes_per_row) as usize;
            rgba.extend_from_slice(&data[row_start..row_start + (phys_w * 4) as usize]);
        }
        drop(data);
        buf.unmap();

        if is_bgra {
            swizzle_bgra_to_rgba(&mut rgba);
        }
        Ok((phys_w, phys_h, rgba))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_offscreen_png(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: &SceneList,
        width: u32,
        height: u32,
        dpr: f32,
        path: &Path,
    ) -> Result<(), String> {
        let (phys_w, phys_h, rgba) = self.capture_rgba(device, queue, scene, width, height, dpr)?;
        write_png(path, phys_w, phys_h, &rgba)
    }
}

pub fn swizzle_bgra_to_rgba(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

pub fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swizzle_bgra_to_rgba_swaps_red_and_blue_channels() {
        let mut buf = vec![0x10, 0x20, 0x30, 0xff, 0xaa, 0xbb, 0xcc, 0x80];
        swizzle_bgra_to_rgba(&mut buf);
        assert_eq!(buf, vec![0x30, 0x20, 0x10, 0xff, 0xcc, 0xbb, 0xaa, 0x80]);
    }
}
