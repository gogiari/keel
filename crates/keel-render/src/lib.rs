pub mod compositor;
pub mod ime_overlay;

use bytemuck::{Pod, Zeroable};
pub use compositor::{CompositorLayer, GpuLayer, MAX_COMPOSITOR_LAYERS, pack_gpu_layers};
pub use ime_overlay::{ImeOverlayStyle, append_ime_overlay, build_ime_overlay_quads};
use keel_dom::{Dom, NodeId, NodeKind, Rect};
use keel_layout::{TextContext, rgba_from_background};
use parley::PositionedLayoutItem;
use std::cell::Cell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use style::color::ColorSpace;
use swash::FontRef;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::Format;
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
    pub layer_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct GlyphInstance {
    pub bounds: [f32; 4],
    pub uv: [f32; 4],
    pub color: [f32; 4],
    pub layer_id: u32,
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct GlyphKey {
    font_blob_id: u64,
    font_index: u32,
    glyph_id: u16,
    size_q4: u32,
    coords_hash: u64,
}

#[inline]
fn hash_normalized_coords(coords: &[i16]) -> u64 {
    if coords.is_empty() {
        return 0;
    }
    let mut hasher = DefaultHasher::new();
    coords.hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone, Copy)]
struct CachedGlyph {
    uv: [f32; 4],
    left: f32,
    top: f32,
    width: f32,
    height: f32,
}

/// Dirty row band of the `R8Unorm` glyph atlas ready for GPU upload on the compositor thread.
#[derive(Clone)]
pub struct AtlasUpdate {
    pub y_offset: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

struct GlyphAtlas {
    pixels: Vec<u8>,
    cursor_x: u32,
    cursor_y: u32,
    row_height: u32,
    cache: HashMap<GlyphKey, CachedGlyph>,
    scale_cx: ScaleContext,
    dirty: bool,
    dirty_y_min: u32,
    dirty_y_max: u32,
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
            dirty: false,
            dirty_y_min: ATLAS_SIZE,
            dirty_y_max: 0,
        }
    }

    fn take_update(&mut self) -> Option<AtlasUpdate> {
        if !self.dirty || self.dirty_y_max <= self.dirty_y_min {
            self.dirty = false;
            return None;
        }
        let y_offset = self.dirty_y_min;
        let y_end = self.dirty_y_max.min(ATLAS_SIZE);
        let height = y_end - y_offset;
        let start = (y_offset * ATLAS_SIZE) as usize;
        let end = (y_end * ATLAS_SIZE) as usize;
        let pixels = self.pixels[start..end].to_vec();
        self.dirty = false;
        self.dirty_y_min = ATLAS_SIZE;
        self.dirty_y_max = 0;
        Some(AtlasUpdate {
            y_offset,
            height,
            pixels,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn get_or_rasterize(
        &mut self,
        font_data: &[u8],
        font_blob_id: u64,
        font_index: u32,
        glyph_id: u16,
        font_size_px: f32,
        dpr: f32,
        normalized_coords: &[i16],
    ) -> Option<CachedGlyph> {
        let physical_size = (font_size_px * dpr).max(1.0);
        let key = GlyphKey {
            font_blob_id,
            font_index,
            glyph_id,
            size_q4: (physical_size * 16.0).round() as u32,
            coords_hash: hash_normalized_coords(normalized_coords),
        };
        if let Some(&cached) = self.cache.get(&key) {
            return Some(cached);
        }

        let font_ref = FontRef::from_index(font_data, font_index as usize)?;
        let mut builder = self
            .scale_cx
            .builder(font_ref)
            .size(physical_size)
            .hint(true);
        if !normalized_coords.is_empty() {
            builder = builder.normalized_coords(normalized_coords);
        }
        let mut scaler = builder.build();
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
            self.dirty = true;
            self.dirty_y_min = 0;
            self.dirty_y_max = ATLAS_SIZE;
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
        self.dirty_y_min = self.dirty_y_min.min(y0);
        self.dirty_y_max = self.dirty_y_max.max((y0 + h).min(ATLAS_SIZE));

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

pub struct DisplayList {
    pub quads: Vec<QuadInstance>,
    pub glyphs: Vec<GlyphInstance>,
    pub batches: Vec<DrawBatch>,
    pub layers: Vec<CompositorLayer>,
    pub clear_color: [f64; 4],
}

impl DisplayList {
    /// Finds the compositor layer index and layer entry associated with `node_id`.
    pub fn layer_for_node(&self, node_id: NodeId) -> Option<(usize, &CompositorLayer)> {
        self.layers
            .iter()
            .enumerate()
            .find(|(_, layer)| layer.node_id == node_id)
    }
}

/// Backward-compatible alias for `DisplayList`.
pub type SceneList = DisplayList;

/// CPU-only scene builder & glyph rasterizer that can run on the Engine thread independently
/// of `wgpu::Device`/`Queue`/`Surface` on the Main/Compositor thread.
pub struct SceneBuilder {
    atlas: GlyphAtlas,
}

impl Default for SceneBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SceneBuilder {
    pub fn new() -> Self {
        Self {
            atlas: GlyphAtlas::new(),
        }
    }

    /// Returns any newly rasterized glyph atlas rows since the last upload, or `None` when
    /// all glyphs were served from cache (zero-copy steady state).
    pub fn take_atlas_update(&mut self) -> Option<AtlasUpdate> {
        self.atlas.take_update()
    }

    pub fn build_scene(&mut self, dom: &Dom, text: &TextContext, dpr: f32) -> DisplayList {
        let mut quads = Vec::with_capacity(128);
        let mut glyphs = Vec::with_capacity(512);
        let mut batches = vec![DrawBatch {
            quad_start: 0,
            quad_end: 0,
            glyph_start: 0,
            glyph_end: 0,
        }];
        let html_rect = dom
            .node(dom.html_id)
            .map(|n| n.abs_rect)
            .unwrap_or(Rect::default());
        let mut layers = vec![CompositorLayer::root(dom.html_id, html_rect)];
        let mut node_layers: HashMap<NodeId, u32> = HashMap::new();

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
            0,
            &mut quads,
            &mut glyphs,
            &mut batches,
            &mut layers,
            &mut node_layers,
        );
        if let Some(last) = batches.last_mut() {
            last.quad_end = quads.len() as u32;
            last.glyph_end = glyphs.len() as u32;
        }
        batches.retain(|b| b.quad_end > b.quad_start || b.glyph_end > b.glyph_start);
        let mut scene = DisplayList {
            quads,
            glyphs,
            batches,
            layers,
            clear_color: clear,
        };

        if let Some(metrics) = text.ime_visual_metrics() {
            let layer_id = node_layers.get(&metrics.node_id).copied().unwrap_or(0);
            append_ime_overlay(&mut scene, &metrics, layer_id, &ImeOverlayStyle::default());
        }

        scene
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_paint(
        &mut self,
        dom: &Dom,
        text: &TextContext,
        id: NodeId,
        dpr: f32,
        parent_opacity: f32,
        parent_layer_id: u32,
        quads: &mut Vec<QuadInstance>,
        glyphs: &mut Vec<GlyphInstance>,
        batches: &mut Vec<DrawBatch>,
        layers: &mut Vec<CompositorLayer>,
        node_layers: &mut HashMap<NodeId, u32>,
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
                let mut is_fixed = false;

                if let Some(ref cv) = cv {
                    opacity *= cv.get_effects().opacity.clamp(0.0, 1.0);
                    if opacity <= 0.001 {
                        return;
                    }
                    self_visible = cv.get_inherited_box().visibility
                        == style::values::specified::box_::Visibility::Visible;
                    is_fixed = cv.get_box().position
                        == style::properties::longhands::position::computed_value::T::Fixed;

                    // Suppress VisuallyHidden / sr-only 1x1 clipped subtrees (Radix FocusGuard, BubbleSelect, VisuallyHidden)
                    let overflow_clipped = cv.get_box().overflow_x
                        != style::values::specified::box_::Overflow::Visible
                        || cv.get_box().overflow_y
                            != style::values::specified::box_::Overflow::Visible;
                    if overflow_clipped && r.width <= 1.5 && r.height <= 1.5 {
                        return;
                    }
                }

                // Fixed-position elements escape ancestor overflow/scroll compositor layers.
                let active_layer_id = if is_fixed { 0 } else { parent_layer_id };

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
                                layer_id: active_layer_id,
                            });
                        }
                    }
                }

                // Allocate a child compositor layer for clipping or scrollable containers
                // (container's own border/background stays in `active_layer_id`, while its
                // inner text & descendants clip/scroll inside `child_layer_id`).
                let clips = node.is_overflow_clipped();
                let is_scroller = dom.is_scroll_container(id);
                let child_layer_id = if (clips || is_scroller)
                    && id != dom.html_id
                    && layers.len() < MAX_COMPOSITOR_LAYERS
                {
                    let layer_idx = layers.len() as u32;
                    let pad_box = node.padding_box_rect();
                    layers.push(CompositorLayer {
                        node_id: id,
                        scroll_offset: node.scroll_offset,
                        max_scroll: dom.max_scroll_offset(id),
                        clip_rect: if clips { Some(pad_box) } else { None },
                        translate: [0.0, 0.0],
                        opacity: 1.0,
                        viewport_rect: pad_box,
                        parent_layer: active_layer_id,
                        base_scroll_offset: node.scroll_offset,
                    });
                    layer_idx
                } else {
                    active_layer_id
                };
                node_layers.insert(id, child_layer_id);

                if let Some(layout) = text.layouts.get(&id) {
                    if self_visible {
                        let pad = node.final_layout.padding;
                        let bdr = node.final_layout.border;
                        let origin_x = r.x + pad.left + bdr.left - node.scroll_offset[0];
                        let origin_y = r.y + pad.top + bdr.top - node.scroll_offset[1];
                        self.emit_text_layout(
                            layout,
                            origin_x,
                            origin_y,
                            dpr,
                            opacity,
                            child_layer_id,
                            glyphs,
                        );
                    }
                } else {
                    for c in dom.paint_sorted_children(id) {
                        self.walk_paint(
                            dom,
                            text,
                            c,
                            dpr,
                            opacity,
                            child_layer_id,
                            quads,
                            glyphs,
                            batches,
                            layers,
                            node_layers,
                        );
                    }
                }
            }
            NodeKind::Text(_) => {
                if let Some(layout) = text.layouts.get(&id) {
                    let origin_x = node.abs_rect.x;
                    let origin_y = node.abs_rect.y;
                    self.emit_text_layout(
                        layout,
                        origin_x,
                        origin_y,
                        dpr,
                        parent_opacity,
                        parent_layer_id,
                        glyphs,
                    );
                }
            }
            NodeKind::Document => {
                for c in dom.paint_sorted_children(id) {
                    self.walk_paint(
                        dom,
                        text,
                        c,
                        dpr,
                        parent_opacity,
                        parent_layer_id,
                        quads,
                        glyphs,
                        batches,
                        layers,
                        node_layers,
                    );
                }
            }
            NodeKind::Comment(_) => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_text_layout(
        &mut self,
        layout: &parley::Layout<[u8; 4]>,
        origin_x: f32,
        origin_y: f32,
        dpr: f32,
        opacity: f32,
        layer_id: u32,
        glyphs: &mut Vec<GlyphInstance>,
    ) {
        for line in layout.lines() {
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                    let run = glyph_run.run();
                    let font = run.font();
                    let font_size = run.font_size();
                    let raw_coords = run.normalized_coords();
                    let mut stack_coords = [0i16; 8];
                    let heap_coords;
                    let normalized_coords: &[i16] = if raw_coords.len() <= stack_coords.len() {
                        for (dst, src) in stack_coords.iter_mut().zip(raw_coords.iter()) {
                            *dst = src.to_bits();
                        }
                        &stack_coords[..raw_coords.len()]
                    } else {
                        heap_coords = raw_coords.iter().map(|c| c.to_bits()).collect::<Vec<i16>>();
                        &heap_coords
                    };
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
                            normalized_coords,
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
                                    layer_id,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

pub struct GpuRenderer {
    format: wgpu::TextureFormat,
    quad_pipeline: wgpu::RenderPipeline,
    glyph_pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    layer_buf: wgpu::Buffer,
    layers_overridden: Cell<bool>,
    quad_bind_group: wgpu::BindGroup,
    glyph_bind_group: wgpu::BindGroup,
    atlas_tex: wgpu::Texture,
    scene_builder: SceneBuilder,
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

        let initial_layers = vec![GpuLayer::IDENTITY; MAX_COMPOSITOR_LAYERS];
        let layer_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("keel-compositor-layers"),
            contents: bytemuck::cast_slice(&initial_layers),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let quad_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("keel-quad-bgl"),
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
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let quad_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("keel-quad-bg"),
            layout: &quad_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: layer_buf.as_entire_binding(),
                },
            ],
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
                        5 => Uint32,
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
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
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
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: layer_buf.as_entire_binding(),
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
                        3 => Uint32,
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
            layer_buf,
            layers_overridden: Cell::new(false),
            quad_bind_group,
            glyph_bind_group,
            atlas_tex,
            scene_builder: SceneBuilder::new(),
        }
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// Uploads updated `CompositorLayer` transforms, scroll offsets, opacity, and clip rects
    /// into the GPU storage buffer without rebuilding quads/glyphs or touching V8.
    pub fn update_layers(&self, queue: &wgpu::Queue, layers: &[CompositorLayer]) {
        let packed = pack_gpu_layers(layers);
        queue.write_buffer(&self.layer_buf, 0, bytemuck::cast_slice(&packed));
        self.layers_overridden.set(true);
    }

    /// Uploads an incremental glyph atlas band produced by an Engine-thread `SceneBuilder`.
    pub fn apply_atlas_update(&mut self, queue: &wgpu::Queue, update: &AtlasUpdate) {
        if update.height == 0 || update.pixels.is_empty() {
            return;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.atlas_tex,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: 0,
                    y: update.y_offset,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &update.pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(ATLAS_SIZE),
                rows_per_image: Some(update.height),
            },
            wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: update.height,
                depth_or_array_layers: 1,
            },
        );
    }

    pub fn build_scene(&mut self, dom: &Dom, text: &TextContext, dpr: f32) -> DisplayList {
        self.scene_builder.build_scene(dom, text, dpr)
    }

    pub fn render_to_view(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        view: &wgpu::TextureView,
        scene: &DisplayList,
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

        if !self.layers_overridden.replace(false) {
            let packed = pack_gpu_layers(&scene.layers);
            queue.write_buffer(&self.layer_buf, 0, bytemuck::cast_slice(&packed));
        }

        if let Some(update) = self.scene_builder.take_atlas_update() {
            self.apply_atlas_update(queue, &update);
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
    use keel_layout::ImeVisualMetrics;

    fn try_create_headless_gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .ok()?;
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let idx = ((y * width + x) * 4) as usize;
        [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
    }

    #[test]
    fn swizzle_bgra_to_rgba_swaps_red_and_blue_channels() {
        let mut buf = vec![0x10, 0x20, 0x30, 0xff, 0xaa, 0xbb, 0xcc, 0x80];
        swizzle_bgra_to_rgba(&mut buf);
        assert_eq!(buf, vec![0x30, 0x20, 0x10, 0xff, 0xcc, 0xbb, 0xaa, 0x80]);
    }

    #[test]
    fn gpu_compositor_layer_update_clip_rect_and_ime_overlay_render() {
        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);

        // Layer 0: root unclipped; Layer 1: clipped scroll viewport [10..90, 10..60]
        let root_layer = CompositorLayer::root(
            0,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 120.0,
                height: 120.0,
            },
        );
        let clip_layer = CompositorLayer {
            node_id: 1,
            scroll_offset: [0.0, 0.0],
            max_scroll: [0.0, 100.0],
            clip_rect: Some(Rect {
                x: 10.0,
                y: 10.0,
                width: 80.0,
                height: 50.0,
            }),
            translate: [0.0, 0.0],
            opacity: 1.0,
            viewport_rect: Rect {
                x: 10.0,
                y: 10.0,
                width: 80.0,
                height: 50.0,
            },
            parent_layer: 0,
            base_scroll_offset: [0.0, 0.0],
        };

        // Red quad spans x=10..90, y=10..110 (bottom half y=60..110 MUST be discarded by clip_rect!)
        let mut scene = DisplayList {
            quads: vec![QuadInstance {
                bounds: [10.0, 10.0, 80.0, 100.0],
                bg_color: [1.0, 0.0, 0.0, 1.0],
                border_color: [0.0; 4],
                radii: [0.0; 4],
                border_width: [0.0; 4],
                layer_id: 1,
            }],
            glyphs: Vec::new(),
            batches: vec![DrawBatch {
                quad_start: 0,
                quad_end: 1,
                glyph_start: 0,
                glyph_end: 0,
            }],
            layers: vec![root_layer, clip_layer],
            clear_color: [1.0, 1.0, 1.0, 1.0],
        };

        // Append IME overlay on root layer (blue 1.5px underline at y=98..100 + dark caret at x=60, y=80..100)
        let ime_metrics = ImeVisualMetrics {
            node_id: 2,
            caret_rect: Rect {
                x: 60.0,
                y: 80.0,
                width: 2.0,
                height: 20.0,
            },
            preedit_rect: Some(Rect {
                x: 20.0,
                y: 80.0,
                width: 40.0,
                height: 20.0,
            }),
        };
        append_ime_overlay(&mut scene, &ime_metrics, 0, &ImeOverlayStyle::default());

        // Frame 1: render with initial layers
        let (w, h, rgba1) = renderer
            .capture_rgba(&device, &queue, &scene, 120, 120, 1.0)
            .expect("frame 1 offscreen capture");
        assert_eq!((w, h), (120, 120));

        // Inside clip rect (30, 30) -> solid red
        let inside = pixel_at(&rgba1, w, 30, 30);
        assert!(inside[0] > 240 && inside[1] < 20 && inside[2] < 20, "expected red inside clip, got {inside:?}");
        // Below clip rect (30, 70) -> clipped away to white background!
        let clipped = pixel_at(&rgba1, w, 30, 70);
        assert!(clipped[0] > 240 && clipped[1] > 240 && clipped[2] > 240, "expected white outside clip, got {clipped:?}");
        // IME preedit underline at (40, 99) -> blue accent
        let underline = pixel_at(&rgba1, w, 40, 99);
        assert!(underline[2] > 200 && underline[0] < 80, "expected blue IME underline, got {underline:?}");
        // IME caret at (61, 88) -> dark slate caret
        let caret = pixel_at(&rgba1, w, 61, 88);
        assert!(caret[0] < 40 && caret[1] < 45 && caret[2] < 60, "expected dark IME caret, got {caret:?}");

        // Frame 2: update ONLY the GPU layer buffer (scroll down 80px + opacity 0.5) WITHOUT rebuilding scene!
        let mut updated_layers = scene.layers.clone();
        updated_layers[1].scroll_offset = [0.0, 80.0];
        updated_layers[1].opacity = 0.5;
        renderer.update_layers(&queue, &updated_layers);

        let (_, _, rgba2) = renderer
            .capture_rgba(&device, &queue, &scene, 120, 120, 1.0)
            .expect("frame 2 offscreen capture after update_layers");

        // Quad [10..110] shifted by -80 becomes [-70..30], so y=20 is half-opacity red blended on white (~[255, 128, 128])
        let scrolled_in = pixel_at(&rgba2, w, 30, 20);
        assert!(
            scrolled_in[0] > 230 && scrolled_in[1] > 100 && scrolled_in[1] < 160,
            "expected 0.5-opacity red at (30, 20) after GPU layer scroll, got {scrolled_in:?}"
        );
        // y=45 is now below the shifted quad bottom (30), so it must be white!
        let scrolled_past = pixel_at(&rgba2, w, 30, 45);
        assert!(
            scrolled_past[0] > 240 && scrolled_past[1] > 240 && scrolled_past[2] > 240,
            "expected white at (30, 45) after GPU layer scroll, got {scrolled_past:?}"
        );
    }

    #[test]
    fn variable_font_normalized_coords_rasterize_distinct_glyph_weights() {
        let mut text = TextContext::new();
        let sfns = [parley::FontFamilyName::Named(std::borrow::Cow::Borrowed(".SF NS"))];
        let reg = text.shape_text_with_families(
            "H",
            32.0,
            400.0,
            40.0,
            [0, 0, 0, 255],
            None,
            &sfns,
        );
        let bold = text.shape_text_with_families(
            "H",
            32.0,
            700.0,
            40.0,
            [0, 0, 0, 255],
            None,
            &sfns,
        );

        struct SampledGlyph {
            data: Vec<u8>,
            blob_id: u64,
            index: u32,
            glyph_id: u16,
            coords: Vec<i16>,
        }

        let extract = |layout: &parley::Layout<[u8; 4]>| -> Option<SampledGlyph> {
            for line in layout.lines() {
                for item in line.items() {
                    if let PositionedLayoutItem::GlyphRun(gr) = item {
                        let run = gr.run();
                        let font = run.font();
                        let glyph = gr.glyphs().next()?;
                        let coords = run.normalized_coords().iter().map(|c| c.to_bits()).collect();
                        return Some(SampledGlyph {
                            data: font.data.as_ref().to_vec(),
                            blob_id: font.data.id(),
                            index: font.index,
                            glyph_id: glyph.id as u16,
                            coords,
                        });
                    }
                }
            }
            None
        };

        let Some(r) = extract(&reg) else {
            return;
        };
        let Some(b) = extract(&bold) else {
            return;
        };

        let mut atlas = GlyphAtlas::new();
        let r_glyph = atlas
            .get_or_rasterize(&r.data, r.blob_id, r.index, r.glyph_id, 32.0, 2.0, &r.coords)
            .expect("rasterize regular glyph");
        let b_glyph = atlas
            .get_or_rasterize(&b.data, b.blob_id, b.index, b.glyph_id, 32.0, 2.0, &b.coords)
            .expect("rasterize bold glyph");

        // When resolved to a variable font (e.g. macOS `.SF NS`), coords differ and must occupy distinct atlas entries.
        if r.blob_id == b.blob_id && r.index == b.index && r.coords != b.coords {
            assert_ne!(
                r_glyph.uv, b_glyph.uv,
                "variable font weights with distinct normalized_coords must not collide in GlyphAtlas"
            );
        }
    }
}
