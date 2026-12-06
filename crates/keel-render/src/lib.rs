pub mod compositor;
pub mod ime_overlay;
pub mod surfaces;

use bytemuck::{Pod, Zeroable};
pub use compositor::{CompositorLayer, GpuLayer, MAX_COMPOSITOR_LAYERS, pack_gpu_layers};
pub use ime_overlay::{ImeOverlayStyle, append_ime_overlay, build_ime_overlay_quads};
pub use surfaces::{
    DecodedImage, PositionedImage, RasterizedSvg, SurfaceCache, TextureSource,
    compute_background_image_geometry, compute_object_fit_geometry, extract_background_image_urls,
    global_svg_fontdb, serialize_svg_subtree,
};
use keel_dom::{Dom, NodeId, NodeKind, Rect};
use keel_layout::{TextContext, rgba_from_background};
use parley::PositionedLayoutItem;
use std::cell::Cell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use style::color::ColorSpace;
use style::values::computed::image::{Image as ComputedImage, LineDirection};
use style::values::generics::image::{
    GenericCircle, GenericEllipse, GenericEndingShape, GenericGradient, GenericGradientItem,
    GradientFlags, ShapeExtent,
};
use style::values::specified::position::{HorizontalPositionKeyword, VerticalPositionKeyword};
use swash::FontRef;
use swash::scale::{Render, ScaleContext, Source, StrikeWith, image::Content};
use swash::zeno::Format;
use wgpu::util::DeviceExt;

/// Fixed glyph atlas width in texels (multiple of wgpu's 256-byte row copy alignment).
const ATLAS_WIDTH: u32 = 1024;
/// Initial glyph atlas height in texels (256 KiB instead of 4 MiB; grows dynamically up to `ATLAS_MAX_HEIGHT`).
const ATLAS_INITIAL_HEIGHT: u32 = 256;
/// Maximum glyph atlas height in texels (4 MiB max — identical capacity to 2048x2048).
const ATLAS_MAX_HEIGHT: u32 = 4096;

/// Fixed RGBA8 color glyph atlas width in texels (`1024 * 4 = 4096` bytes/row, 256-byte aligned).
const COLOR_ATLAS_WIDTH: u32 = 1024;
/// Initial RGBA8 color glyph atlas height in texels (`1024 * 64 * 4 = 256 KiB`), lazily allocated
/// ONLY when the first color glyph (`sbix`/`COLR`/`CBDT`) is rasterized (0 bytes until needed).
const COLOR_ATLAS_INITIAL_HEIGHT: u32 = 64;
/// Maximum RGBA8 color glyph atlas height in texels (`1024 * 2048 * 4 = 8 MiB`).
const COLOR_ATLAS_MAX_HEIGHT: u32 = 2048;
/// High bit in `GlyphInstance::layer_id` signaling that the glyph samples `color_atlas_tex` (RGBA8)
/// rather than the monochrome `atlas_tex` (R8Unorm).
pub const GLYPH_FLAG_COLOR: u32 = 1u32 << 31;

/// Maximum number of color stops supported per GPU linear gradient.
pub const MAX_GRADIENT_STOPS: usize = 8;
/// Initial GPU gradient storage buffer capacity (grows dynamically if exceeded).
const INITIAL_GRADIENT_CAPACITY: usize = 64;
/// Sentinel `gradient_id` indicating a solid-fill quad with no CSS gradient.
pub const NO_GRADIENT: u32 = u32::MAX;
/// Normal box quad (`quad_kind == 0`).
pub const QUAD_KIND_NORMAL: u32 = 0;
/// Analytic Gaussian-blurred rounded-rect outer `box-shadow` quad (`quad_kind == 1`).
pub const QUAD_KIND_SHADOW: u32 = 1;
/// Analytic Gaussian-blurred rounded-rect `inset` `box-shadow` quad (`quad_kind == 2`).
pub const QUAD_KIND_INSET_SHADOW: u32 = 2;
/// Crisp SDF checkmark quad for native checked `<input type="checkbox">` (`quad_kind == 3`).
pub const QUAD_KIND_CHECKMARK: u32 = 3;
/// Flag bit in `TexturedQuadInstance::meta[1]` indicating premultiplied RGBA8 input pixels
/// (e.g. `tiny_skia::Pixmap` from `resvg`).
pub const TEXTURE_FLAG_PREMULTIPLIED: u32 = 1;
/// Maximum number of GPU-uploaded bitmap textures retained in `GpuRenderer`'s LRU cache.
const MAX_GPU_TEXTURE_CACHE: usize = 256;

/// Packs a normalized RGBA color (`0.0..=1.0`) into a `u32` compatible with WGSL `unpack4x8unorm`.
#[inline]
pub fn pack_rgba8(c: [f32; 4]) -> u32 {
    let r = (c[0].clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (c[1].clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (c[2].clamp(0.0, 1.0) * 255.0).round() as u32;
    let a = (c[3].clamp(0.0, 1.0) * 255.0).round() as u32;
    r | (g << 8) | (b << 16) | (a << 24)
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    viewport: [f32; 2],
    atlas_size: [f32; 2],
    color_atlas_size: [f32; 2],
    _pad: [f32; 2],
}

/// 192-byte GPU linear/radial-gradient descriptor matching `struct GpuGradient` in `quad.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable, PartialEq)]
pub struct GpuGradient {
    /// `[angle_rad, stop_count_f32, flags (bit0=repeating, bit1=radial), opacity]`
    pub params: [f32; 4],
    /// Radial gradient geometry `[cx_from_center, cy_from_center, rx, ry]` in CSS px (unused for linear).
    pub extra: [f32; 4],
    /// Up to 8 RGBA color stops (`0.0..=1.0`).
    pub stop_colors: [[f32; 4]; MAX_GRADIENT_STOPS],
    /// Stop positions (`0.0..=1.0`), packed into two `vec4<f32>` for 16-byte WGSL alignment.
    pub stop_positions: [[f32; 4]; 2],
}

impl GpuGradient {
    pub const ZERO: Self = Self {
        params: [0.0; 4],
        extra: [0.0; 4],
        stop_colors: [[0.0; 4]; MAX_GRADIENT_STOPS],
        stop_positions: [[0.0; 4]; 2],
    };

    #[inline]
    pub fn is_radial(&self) -> bool {
        ((self.params[2].max(0.0) + 0.5) as u32 & 2) != 0
    }

    #[inline]
    pub fn stop_position(&self, idx: usize) -> f32 {
        self.stop_positions[idx / 4][idx % 4]
    }

    #[inline]
    pub fn set_stop_position(&mut self, idx: usize, pos: f32) {
        self.stop_positions[idx / 4][idx % 4] = pos;
    }
}

/// 96-byte instanced SDF quad matching `struct QuadInstance` in `quad.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable, PartialEq)]
pub struct QuadInstance {
    /// `[x, y, w, h]` in CSS px.
    pub bounds: [f32; 4],
    /// Fill RGBA (`0.0..=1.0`), or shadow RGBA when `meta[2] == QUAD_KIND_SHADOW`.
    pub bg_color: [f32; 4],
    /// Per-side border colors `[top, right, bottom, left]` packed as RGBA8 (`pack_rgba8`).
    pub border_colors: [u32; 4],
    /// Corner radii `[tl, tr, br, bl]` in CSS px.
    pub radii: [f32; 4],
    /// Per-side border widths `[top, right, bottom, left]` in CSS px,
    /// or `[shadow_half_w, shadow_half_h, blur_radius, 0.0]` for shadow quads.
    pub border_width: [f32; 4],
    /// `[layer_id, gradient_id, quad_kind, flags]`
    pub meta: [u32; 4],
}

impl QuadInstance {
    /// Constructs a plain unbordered, unrounded solid-color quad.
    #[inline]
    pub fn solid(bounds: [f32; 4], bg_color: [f32; 4], layer_id: u32) -> Self {
        Self {
            bounds,
            bg_color,
            border_colors: [0; 4],
            radii: [0.0; 4],
            border_width: [0.0; 4],
            meta: [layer_id, NO_GRADIENT, QUAD_KIND_NORMAL, 0],
        }
    }

    #[inline]
    pub fn layer_id(&self) -> u32 {
        self.meta[0]
    }

    #[inline]
    pub fn gradient_id(&self) -> u32 {
        self.meta[1]
    }

    #[inline]
    pub fn quad_kind(&self) -> u32 {
        self.meta[2]
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct GlyphInstance {
    pub bounds: [f32; 4],
    pub uv: [f32; 4],
    pub color: [f32; 4],
    pub layer_id: u32,
}

/// 96-byte instanced textured quad matching `struct TexturedQuadInstance` in `texture.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable, PartialEq)]
pub struct TexturedQuadInstance {
    /// Destination quad `[x, y, w, h]` in CSS px.
    pub bounds: [f32; 4],
    /// Texture UV sub-rectangle `[u0, v0, u1, v1]`.
    pub uv: [f32; 4],
    /// Element rounded-corner clip box `[x, y, w, h]` in CSS px.
    pub clip_box: [f32; 4],
    /// Corner radii `[tl, tr, br, bl]` in CSS px for rounded `<img>` / `<canvas>` SDF clipping.
    pub radii: [f32; 4],
    /// `[opacity, 0.0, 0.0, 0.0]`
    pub params: [f32; 4],
    /// `[layer_id, flags, 0, 0]` (`flags & TEXTURE_FLAG_PREMULTIPLIED` = premultiplied RGBA8).
    pub meta: [u32; 4],
}

/// A textured quad paired with its CPU bitmap or external GPU texture source.
#[derive(Clone, Debug)]
pub struct TexturedQuad {
    pub instance: TexturedQuadInstance,
    pub source: TextureSource,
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
    is_color: bool,
}

/// Dirty row band of the lazy `Rgba8Unorm` color glyph atlas (for `sbix`/`COLR`/`CBDT` emojis).
#[derive(Clone)]
pub struct ColorAtlasUpdate {
    pub atlas_width: u32,
    pub atlas_height: u32,
    pub y_offset: u32,
    pub height: u32,
    pub reset: bool,
    pub pixels: Vec<u8>,
}

/// Dirty row band of the `R8Unorm` glyph atlas (and optional lazy `Rgba8Unorm` color glyph atlas)
/// ready for GPU upload on the compositor thread.
#[derive(Clone)]
pub struct AtlasUpdate {
    pub atlas_width: u32,
    pub atlas_height: u32,
    pub y_offset: u32,
    pub height: u32,
    pub reset: bool,
    pub pixels: Vec<u8>,
    pub color: Option<ColorAtlasUpdate>,
}

/// Lazily-allocated `Rgba8Unorm` atlas for color bitmap (`sbix`/`CBDT`) and layered color (`COLR`)
/// glyphs. Allocates zero bytes until the first color glyph is rasterized.
struct ColorGlyphAtlas {
    height: u32,
    pixels: Vec<u8>,
    cursor_x: u32,
    cursor_y: u32,
    row_height: u32,
    dirty: bool,
    dirty_y_min: u32,
    dirty_y_max: u32,
    reset_pending: bool,
}

impl ColorGlyphAtlas {
    fn new() -> Self {
        Self {
            height: 0,
            pixels: Vec::new(),
            cursor_x: 1,
            cursor_y: 1,
            row_height: 0,
            dirty: false,
            dirty_y_min: 0,
            dirty_y_max: 0,
            reset_pending: false,
        }
    }

    /// Packs a straight-RGBA8 color glyph bitmap into the color atlas.
    /// Returns `(uv_texels, atlas_was_reset)`.
    fn pack_rgba(&mut self, w: u32, h: u32, rgba: &[u8]) -> ([f32; 4], bool) {
        let mut did_reset = false;
        if self.height == 0 {
            let init_h = COLOR_ATLAS_INITIAL_HEIGHT
                .max((h + 2).next_power_of_two())
                .min(COLOR_ATLAS_MAX_HEIGHT);
            self.height = init_h;
            self.pixels = vec![0u8; (COLOR_ATLAS_WIDTH * init_h * 4) as usize];
            self.dirty_y_min = init_h;
            self.dirty_y_max = 0;
        }

        if self.cursor_x + w + 1 >= COLOR_ATLAS_WIDTH {
            self.cursor_x = 1;
            self.cursor_y += self.row_height + 1;
            self.row_height = 0;
        }
        if self.cursor_y + h + 1 >= self.height {
            if self.height < COLOR_ATLAS_MAX_HEIGHT
                && self.cursor_y + h + 2 <= COLOR_ATLAS_MAX_HEIGHT
            {
                let needed = (self.cursor_y + h + 2).next_power_of_two();
                let new_height = (self.height * 2).max(needed).min(COLOR_ATLAS_MAX_HEIGHT);
                self.pixels
                    .resize((COLOR_ATLAS_WIDTH * new_height * 4) as usize, 0);
                self.height = new_height;
            } else {
                self.pixels.fill(0);
                self.cursor_x = 1;
                self.cursor_y = 1;
                self.row_height = 0;
                self.dirty = true;
                self.reset_pending = true;
                self.dirty_y_min = 0;
                self.dirty_y_max = self.height;
                did_reset = true;
            }
        }

        let x0 = self.cursor_x;
        let y0 = self.cursor_y;
        let row_bytes = (w * 4) as usize;
        for row in 0..h {
            let dst = (((y0 + row) * COLOR_ATLAS_WIDTH + x0) * 4) as usize;
            let src = (row as usize) * row_bytes;
            if rgba.len() >= src + row_bytes && self.pixels.len() >= dst + row_bytes {
                self.pixels[dst..dst + row_bytes].copy_from_slice(&rgba[src..src + row_bytes]);
            }
        }
        self.cursor_x += w + 1;
        self.row_height = self.row_height.max(h);
        self.dirty = true;
        self.dirty_y_min = self.dirty_y_min.min(y0);
        self.dirty_y_max = self.dirty_y_max.max((y0 + h).min(self.height));

        ([x0 as f32, y0 as f32, (x0 + w) as f32, (y0 + h) as f32], did_reset)
    }

    fn take_update(&mut self) -> Option<ColorAtlasUpdate> {
        if !self.dirty || self.height == 0 || self.dirty_y_max <= self.dirty_y_min {
            self.dirty = false;
            self.reset_pending = false;
            return None;
        }
        let y_offset = self.dirty_y_min;
        let y_end = self.dirty_y_max.min(self.height);
        let height = y_end - y_offset;
        let row_stride = (COLOR_ATLAS_WIDTH * 4) as usize;
        let start = (y_offset as usize) * row_stride;
        let end = (y_end as usize) * row_stride;
        let pixels = self.pixels[start..end].to_vec();
        let reset = self.reset_pending;
        self.dirty = false;
        self.reset_pending = false;
        self.dirty_y_min = self.height;
        self.dirty_y_max = 0;
        Some(ColorAtlasUpdate {
            atlas_width: COLOR_ATLAS_WIDTH,
            atlas_height: self.height,
            y_offset,
            height,
            reset,
            pixels,
        })
    }
}

struct GlyphAtlas {
    height: u32,
    pixels: Vec<u8>,
    cursor_x: u32,
    cursor_y: u32,
    row_height: u32,
    color_atlas: ColorGlyphAtlas,
    cache: HashMap<GlyphKey, CachedGlyph>,
    scale_cx: ScaleContext,
    dirty: bool,
    dirty_y_min: u32,
    dirty_y_max: u32,
    reset_pending: bool,
}

impl GlyphAtlas {
    fn new() -> Self {
        Self {
            height: ATLAS_INITIAL_HEIGHT,
            pixels: vec![0u8; (ATLAS_WIDTH * ATLAS_INITIAL_HEIGHT) as usize],
            cursor_x: 1,
            cursor_y: 1,
            row_height: 0,
            color_atlas: ColorGlyphAtlas::new(),
            cache: HashMap::new(),
            scale_cx: ScaleContext::new(),
            dirty: false,
            dirty_y_min: ATLAS_INITIAL_HEIGHT,
            dirty_y_max: 0,
            reset_pending: false,
        }
    }

    fn take_update(&mut self) -> Option<AtlasUpdate> {
        let color = self.color_atlas.take_update();
        let alpha_dirty = self.dirty && self.dirty_y_max > self.dirty_y_min;
        if !alpha_dirty {
            self.dirty = false;
            self.reset_pending = false;
            return color.map(|c| AtlasUpdate {
                atlas_width: ATLAS_WIDTH,
                atlas_height: self.height,
                y_offset: 0,
                height: 0,
                reset: false,
                pixels: Vec::new(),
                color: Some(c),
            });
        }
        let y_offset = self.dirty_y_min;
        let y_end = self.dirty_y_max.min(self.height);
        let height = y_end - y_offset;
        let start = (y_offset * ATLAS_WIDTH) as usize;
        let end = (y_end * ATLAS_WIDTH) as usize;
        let pixels = self.pixels[start..end].to_vec();
        let reset = self.reset_pending;
        self.dirty = false;
        self.reset_pending = false;
        self.dirty_y_min = self.height;
        self.dirty_y_max = 0;
        Some(AtlasUpdate {
            atlas_width: ATLAS_WIDTH,
            atlas_height: self.height,
            y_offset,
            height,
            reset,
            pixels,
            color,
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
            .hint(false);
        if !normalized_coords.is_empty() {
            builder = builder.normalized_coords(normalized_coords);
        }
        let mut scaler = builder.build();
        let img = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
            Source::Bitmap(StrikeWith::BestFit),
        ])
        .format(Format::Alpha)
        .render(&mut scaler, glyph_id)?;

        let w = img.placement.width;
        let h = img.placement.height;
        let is_color = matches!(img.content, Content::Color);
        let (max_w, max_h) = if is_color {
            (COLOR_ATLAS_WIDTH, COLOR_ATLAS_MAX_HEIGHT)
        } else {
            (ATLAS_WIDTH, ATLAS_MAX_HEIGHT)
        };
        if w == 0 || h == 0 || w + 2 > max_w || h + 2 > max_h {
            let empty = CachedGlyph {
                uv: [0.0; 4],
                left: 0.0,
                top: 0.0,
                width: 0.0,
                height: 0.0,
                is_color,
            };
            self.cache.insert(key, empty);
            return Some(empty);
        }

        let uv = if is_color {
            let (uv, did_reset) = self.color_atlas.pack_rgba(w, h, &img.data);
            if did_reset {
                self.cache.retain(|_, g| !g.is_color);
            }
            uv
        } else {
            if self.cursor_x + w + 1 >= ATLAS_WIDTH {
                self.cursor_x = 1;
                self.cursor_y += self.row_height + 1;
                self.row_height = 0;
            }
            if self.cursor_y + h + 1 >= self.height {
                if self.height < ATLAS_MAX_HEIGHT && self.cursor_y + h + 2 <= ATLAS_MAX_HEIGHT {
                    // Grow atlas vertically in-place; existing glyphs keep identical texel coordinates.
                    let needed = (self.cursor_y + h + 2).next_power_of_two();
                    let new_height = (self.height * 2).max(needed).min(ATLAS_MAX_HEIGHT);
                    self.pixels.resize((ATLAS_WIDTH * new_height) as usize, 0);
                    self.height = new_height;
                } else {
                    // Atlas full at max height: reset monochrome entries only.
                    self.pixels.fill(0);
                    self.cache.retain(|_, g| g.is_color);
                    self.cursor_x = 1;
                    self.cursor_y = 1;
                    self.row_height = 0;
                    self.dirty = true;
                    self.reset_pending = true;
                    self.dirty_y_min = 0;
                    self.dirty_y_max = self.height;
                }
            }

            let x0 = self.cursor_x;
            let y0 = self.cursor_y;
            if matches!(img.content, Content::SubpixelMask) {
                for row in 0..h {
                    let dst = ((y0 + row) * ATLAS_WIDTH + x0) as usize;
                    for col in 0..w {
                        let src = ((row * w + col) * 4) as usize;
                        if img.data.len() >= src + 3 {
                            let avg = ((img.data[src] as u16
                                + img.data[src + 1] as u16
                                + img.data[src + 2] as u16)
                                / 3) as u8;
                            self.pixels[dst + col as usize] = avg;
                        }
                    }
                }
            } else {
                for row in 0..h {
                    let dst = ((y0 + row) * ATLAS_WIDTH + x0) as usize;
                    let src = (row * w) as usize;
                    if img.data.len() >= src + w as usize {
                        self.pixels[dst..dst + w as usize]
                            .copy_from_slice(&img.data[src..src + w as usize]);
                    }
                }
            }
            self.cursor_x += w + 1;
            self.row_height = self.row_height.max(h);
            self.dirty = true;
            self.dirty_y_min = self.dirty_y_min.min(y0);
            self.dirty_y_max = self.dirty_y_max.max((y0 + h).min(self.height));

            [x0 as f32, y0 as f32, (x0 + w) as f32, (y0 + h) as f32]
        };

        // Store texel coordinates so vertical atlas growth never invalidates cached glyphs.
        let cached = CachedGlyph {
            uv,
            left: img.placement.left as f32 / dpr,
            top: img.placement.top as f32 / dpr,
            width: w as f32 / dpr,
            height: h as f32 / dpr,
            is_color,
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
    pub textured_start: u32,
    pub textured_end: u32,
}

pub struct DisplayList {
    pub quads: Vec<QuadInstance>,
    pub glyphs: Vec<GlyphInstance>,
    pub textured_quads: Vec<TexturedQuad>,
    pub gradients: Vec<GpuGradient>,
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

#[inline]
fn resolve_style_color(
    color: &style::values::computed::Color,
    cur_color: &style::color::AbsoluteColor,
    opacity: f32,
) -> [f32; 4] {
    let abs = color
        .resolve_to_absolute(cur_color)
        .to_color_space(ColorSpace::Srgb);
    [
        abs.components.0.clamp(0.0, 1.0),
        abs.components.1.clamp(0.0, 1.0),
        abs.components.2.clamp(0.0, 1.0),
        abs.alpha.clamp(0.0, 1.0) * opacity,
    ]
}

fn extract_border_widths(border: &style::properties::style_structs::Border) -> [f32; 4] {
    [
        if border.border_top_style.none_or_hidden() {
            0.0
        } else {
            border.border_top_width.0.to_f32_px()
        },
        if border.border_right_style.none_or_hidden() {
            0.0
        } else {
            border.border_right_width.0.to_f32_px()
        },
        if border.border_bottom_style.none_or_hidden() {
            0.0
        } else {
            border.border_bottom_width.0.to_f32_px()
        },
        if border.border_left_style.none_or_hidden() {
            0.0
        } else {
            border.border_left_width.0.to_f32_px()
        },
    ]
}

fn extract_border_radii(border: &style::properties::style_structs::Border, r: Rect) -> [f32; 4] {
    let rad = |lp: &style::values::computed::BorderCornerRadius| -> f32 {
        let rx = lp
            .0
            .width
            .0
            .resolve(style::values::computed::Length::new(r.width))
            .px();
        let ry = lp
            .0
            .height
            .0
            .resolve(style::values::computed::Length::new(r.height))
            .px();
        rx.min(ry).max(0.0)
    };
    [
        rad(&border.border_top_left_radius),
        rad(&border.border_top_right_radius),
        rad(&border.border_bottom_right_radius),
        rad(&border.border_bottom_left_radius),
    ]
}

/// Resolves Stylo's `LineDirection` into a CSS gradient angle in radians
/// (`0` = `to top`, `PI/2` = `to right`, `PI` = `to bottom`, `3*PI/2` = `to left`).
fn line_direction_to_radians(dir: &LineDirection, width: f32, height: f32) -> f32 {
    use std::f32::consts::{FRAC_PI_2, PI};
    match dir {
        LineDirection::Angle(angle) => angle.radians(),
        LineDirection::Horizontal(HorizontalPositionKeyword::Right) => FRAC_PI_2,
        LineDirection::Horizontal(HorizontalPositionKeyword::Left) => 3.0 * FRAC_PI_2,
        LineDirection::Vertical(VerticalPositionKeyword::Top) => 0.0,
        LineDirection::Vertical(VerticalPositionKeyword::Bottom) => PI,
        LineDirection::Corner(h, v) => {
            // CSS Images 3 §3.2.1 magic corner: gradient line is perpendicular to the diagonal
            // connecting the two adjacent corners.
            let dx = match h {
                HorizontalPositionKeyword::Right => height.max(1e-4),
                HorizontalPositionKeyword::Left => -height.max(1e-4),
            };
            let dy = match v {
                VerticalPositionKeyword::Bottom => width.max(1e-4),
                VerticalPositionKeyword::Top => -width.max(1e-4),
            };
            // Direction unit vector is (sin(a), -cos(a)) = (dx, dy) / len => a = atan2(dx, -dy).
            dx.atan2(-dy)
        }
    }
}

fn fixup_gradient_stops(
    items: &[GenericGradientItem<
        style::values::computed::Color,
        style::values::computed::LengthPercentage,
    >],
    safe_len: f32,
    cur_color: &style::color::AbsoluteColor,
) -> Vec<([f32; 4], f32)> {
    let mut stops: Vec<([f32; 4], Option<f32>)> = Vec::with_capacity(items.len());
    for item in items.iter() {
        match item {
            GenericGradientItem::SimpleColorStop(color) => {
                stops.push((resolve_style_color(color, cur_color, 1.0), None));
            }
            GenericGradientItem::ComplexColorStop { color, position } => {
                let pos_px = position
                    .resolve(style::values::computed::Length::new(safe_len))
                    .px();
                stops.push((
                    resolve_style_color(color, cur_color, 1.0),
                    Some(pos_px / safe_len),
                ));
            }
            GenericGradientItem::InterpolationHint(_) => {}
        }
    }
    if stops.is_empty() {
        return Vec::new();
    }

    // CSS Images 3 §3.4.3 color stop fixup:
    if stops[0].1.is_none() {
        stops[0].1 = Some(0.0);
    }
    let last_idx = stops.len() - 1;
    if stops[last_idx].1.is_none() {
        stops[last_idx].1 = Some(1.0);
    }

    let mut max_so_far = stops[0].1.unwrap_or(0.0);
    for stop in stops.iter_mut().skip(1) {
        if let Some(p) = stop.1 {
            let clamped = p.max(max_so_far);
            stop.1 = Some(clamped);
            max_so_far = clamped;
        }
    }

    let mut i = 0;
    while i < stops.len() {
        if stops[i].1.is_none() {
            let start = i - 1;
            let mut end = i + 1;
            while end < stops.len() && stops[end].1.is_none() {
                end += 1;
            }
            let p0 = stops[start].1.unwrap_or(0.0);
            let p1 = stops[end].1.unwrap_or(1.0);
            let steps = (end - start) as f32;
            for k in (start + 1)..end {
                let frac = (k - start) as f32 / steps;
                stops[k].1 = Some(p0 + (p1 - p0) * frac);
            }
            i = end;
        } else {
            i += 1;
        }
    }

    stops
        .into_iter()
        .map(|(col, pos)| (col, pos.unwrap_or(0.0)))
        .collect()
}

/// Extracts the topmost CSS `linear-gradient(...)` or `radial-gradient(...)` from
/// `cv.get_background().background_image` into a GPU-ready `GpuGradient` descriptor.
pub fn extract_gradient(
    cv: &style::properties::ComputedValues,
    r: Rect,
    opacity: f32,
) -> Option<GpuGradient> {
    let cur_color = cv.slow_clone_color();
    let images = &cv.get_background().background_image.0;

    for image in images.iter() {
        let ComputedImage::Gradient(grad) = image else {
            continue;
        };
        match grad.as_ref() {
            GenericGradient::Linear {
                direction,
                items,
                flags,
                ..
            } => {
                let angle_rad = line_direction_to_radians(direction, r.width, r.height);
                let grad_len =
                    (r.width * angle_rad.sin()).abs() + (r.height * angle_rad.cos()).abs();
                let safe_len = grad_len.max(1e-4);
                let stops = fixup_gradient_stops(items, safe_len, &cur_color);
                if stops.is_empty() {
                    continue;
                }
                let count = stops.len().min(MAX_GRADIENT_STOPS);
                let mut gpu = GpuGradient::ZERO;
                let repeating = if flags.contains(GradientFlags::REPEATING) {
                    1.0
                } else {
                    0.0
                };
                gpu.params = [angle_rad, count as f32, repeating, opacity.clamp(0.0, 1.0)];
                for (idx, (col, pos)) in stops.into_iter().take(count).enumerate() {
                    gpu.stop_colors[idx] = col;
                    gpu.set_stop_position(idx, pos);
                }
                return Some(gpu);
            }
            GenericGradient::Radial {
                shape,
                position,
                items,
                flags,
                ..
            } => {
                let cx = position
                    .horizontal
                    .resolve(style::values::computed::Length::new(r.width))
                    .px();
                let cy = position
                    .vertical
                    .resolve(style::values::computed::Length::new(r.height))
                    .px();
                let dx_near = cx.abs().min((r.width - cx).abs());
                let dy_near = cy.abs().min((r.height - cy).abs());
                let dx_far = cx.abs().max((r.width - cx).abs());
                let dy_far = cy.abs().max((r.height - cy).abs());

                let (rx, ry) = match shape {
                    GenericEndingShape::Circle(GenericCircle::Radius(len)) => {
                        let rad = len.0.px().max(0.0);
                        (rad, rad)
                    }
                    GenericEndingShape::Circle(GenericCircle::Extent(ext)) => {
                        let rad = match ext {
                            ShapeExtent::ClosestSide | ShapeExtent::Contain => dx_near.min(dy_near),
                            ShapeExtent::FarthestSide => dx_far.max(dy_far),
                            ShapeExtent::ClosestCorner => dx_near.hypot(dy_near),
                            ShapeExtent::FarthestCorner | ShapeExtent::Cover => {
                                dx_far.hypot(dy_far)
                            }
                        };
                        (rad, rad)
                    }
                    GenericEndingShape::Ellipse(GenericEllipse::Radii(rx_lp, ry_lp)) => (
                        rx_lp
                            .0
                            .resolve(style::values::computed::Length::new(r.width))
                            .px()
                            .max(0.0),
                        ry_lp
                            .0
                            .resolve(style::values::computed::Length::new(r.height))
                            .px()
                            .max(0.0),
                    ),
                    GenericEndingShape::Ellipse(GenericEllipse::Extent(ext)) => match ext {
                        ShapeExtent::ClosestSide | ShapeExtent::Contain => (dx_near, dy_near),
                        ShapeExtent::FarthestSide => (dx_far, dy_far),
                        ShapeExtent::ClosestCorner => {
                            (dx_near * std::f32::consts::SQRT_2, dy_near * std::f32::consts::SQRT_2)
                        }
                        ShapeExtent::FarthestCorner | ShapeExtent::Cover => {
                            (dx_far * std::f32::consts::SQRT_2, dy_far * std::f32::consts::SQRT_2)
                        }
                    },
                };

                let safe_rx = rx.max(1e-4);
                let safe_ry = ry.max(1e-4);
                let stops = fixup_gradient_stops(items, safe_rx, &cur_color);
                if stops.is_empty() {
                    continue;
                }
                let count = stops.len().min(MAX_GRADIENT_STOPS);
                let mut gpu = GpuGradient::ZERO;
                let grad_flags = if flags.contains(GradientFlags::REPEATING) {
                    3.0
                } else {
                    2.0
                };
                gpu.params = [0.0, count as f32, grad_flags, opacity.clamp(0.0, 1.0)];
                gpu.extra = [cx - r.width * 0.5, cy - r.height * 0.5, safe_rx, safe_ry];
                for (idx, (col, pos)) in stops.into_iter().take(count).enumerate() {
                    gpu.stop_colors[idx] = col;
                    gpu.set_stop_position(idx, pos);
                }
                return Some(gpu);
            }
            GenericGradient::Conic { .. } => {}
        }
    }

    None
}

/// Backward-compatible alias for `extract_gradient`.
pub fn extract_linear_gradient(
    cv: &style::properties::ComputedValues,
    r: Rect,
    opacity: f32,
) -> Option<GpuGradient> {
    extract_gradient(cv, r, opacity)
}

#[inline]
fn pack_u8_radii(radii: [f32; 4]) -> u32 {
    let r0 = radii[0].clamp(0.0, 255.0).round() as u32;
    let r1 = radii[1].clamp(0.0, 255.0).round() as u32;
    let r2 = radii[2].clamp(0.0, 255.0).round() as u32;
    let r3 = radii[3].clamp(0.0, 255.0).round() as u32;
    r0 | (r1 << 8) | (r2 << 16) | (r3 << 24)
}

/// Emits analytic rounded-rect Gaussian `box-shadow` quads for all non-inset shadows
/// in CSS reverse paint order (so earlier shadows paint on top of later ones, all behind the box).
/// Outer shadows are masked outside the element's own border-box per CSS Backgrounds §7.1.
fn emit_box_shadows(
    r: Rect,
    radii: [f32; 4],
    cv: &style::properties::ComputedValues,
    cur_color: &style::color::AbsoluteColor,
    opacity: f32,
    layer_id: u32,
    quads: &mut Vec<QuadInstance>,
) {
    let shadows = &cv.get_effects().box_shadow.0;
    if shadows.is_empty() {
        return;
    }
    let packed_elem_radii = pack_u8_radii(radii);
    for shadow in shadows.iter().rev() {
        if shadow.inset {
            continue;
        }
        let color = resolve_style_color(&shadow.base.color, cur_color, opacity);
        if color[3] <= 0.001 {
            continue;
        }
        let ox = shadow.base.horizontal.px();
        let oy = shadow.base.vertical.px();
        let blur = shadow.base.blur.0.px().max(0.0);
        let spread = shadow.spread.px();

        let sw = (r.width + 2.0 * spread).max(0.0);
        let sh = (r.height + 2.0 * spread).max(0.0);
        if sw <= 0.0 || sh <= 0.0 {
            continue;
        }
        let sx = r.x + ox - spread;
        let sy = r.y + oy - spread;

        // CSS Backgrounds §7.1: positive spread expands non-zero radii; sharp corners stay sharp.
        let adjust_radius = |rad: f32| -> f32 {
            if spread >= 0.0 {
                if rad > 0.0 { rad + spread } else { 0.0 }
            } else {
                (rad + spread).max(0.0)
            }
        };
        let shadow_radii = [
            adjust_radius(radii[0]),
            adjust_radius(radii[1]),
            adjust_radius(radii[2]),
            adjust_radius(radii[3]),
        ];

        // CSS blur_radius corresponds to Gaussian sigma = blur_radius * 0.5;
        // 3 * sigma = 1.5 * blur_radius, so 2.5 * blur_radius + 2px covers the full tail cleanly.
        let expand = if blur > 0.5 {
            (blur * 2.5).ceil() + 2.0
        } else {
            2.0
        };

        // Pass un-offset element border-box center relative to shadow center (`(-ox, -oy)`) and
        // half-size so `quad.wgsl` masks out the interior for transparent-background elements.
        let box_mask = [
            (-ox).to_bits(),
            (-oy).to_bits(),
            (r.width * 0.5).to_bits(),
            (r.height * 0.5).to_bits(),
        ];

        quads.push(QuadInstance {
            bounds: [
                sx - expand,
                sy - expand,
                sw + 2.0 * expand,
                sh + 2.0 * expand,
            ],
            bg_color: color,
            border_colors: box_mask,
            radii: shadow_radii,
            border_width: [sw * 0.5, sh * 0.5, blur, spread],
            meta: [layer_id, NO_GRADIENT, QUAD_KIND_SHADOW, packed_elem_radii],
        });
    }
}

/// Emits analytic rounded-rect `inset` `box-shadow` quads clipped to the element's padding-box.
fn emit_inset_box_shadows(
    r: Rect,
    radii: [f32; 4],
    bw: [f32; 4],
    cv: &style::properties::ComputedValues,
    cur_color: &style::color::AbsoluteColor,
    opacity: f32,
    layer_id: u32,
    quads: &mut Vec<QuadInstance>,
) {
    let shadows = &cv.get_effects().box_shadow.0;
    if shadows.is_empty() {
        return;
    }
    let pw = (r.width - bw[3] - bw[1]).max(0.0);
    let ph = (r.height - bw[0] - bw[2]).max(0.0);
    if pw <= 0.0 || ph <= 0.0 {
        return;
    }
    let px = r.x + bw[3];
    let py = r.y + bw[0];
    let pad_radii = [
        (radii[0] - bw[0].max(bw[3])).max(0.0),
        (radii[1] - bw[0].max(bw[1])).max(0.0),
        (radii[2] - bw[2].max(bw[1])).max(0.0),
        (radii[3] - bw[2].max(bw[3])).max(0.0),
    ];

    for shadow in shadows.iter().rev() {
        if !shadow.inset {
            continue;
        }
        let color = resolve_style_color(&shadow.base.color, cur_color, opacity);
        if color[3] <= 0.001 {
            continue;
        }
        let ox = shadow.base.horizontal.px();
        let oy = shadow.base.vertical.px();
        let blur = shadow.base.blur.0.px().max(0.0);
        let spread = shadow.spread.px();

        let cutout_half_w = (pw * 0.5 - spread).max(0.0);
        let cutout_half_h = (ph * 0.5 - spread).max(0.0);

        quads.push(QuadInstance {
            bounds: [px, py, pw, ph],
            bg_color: color,
            border_colors: [
                ox.to_bits(),
                oy.to_bits(),
                cutout_half_w.to_bits(),
                cutout_half_h.to_bits(),
            ],
            radii: pad_radii,
            border_width: [pw * 0.5, ph * 0.5, blur, spread],
            meta: [layer_id, NO_GRADIENT, QUAD_KIND_INSET_SHADOW, 0],
        });
    }
}

/// Emits a CSS `outline` ring quad outside the element's border-box offset by `outline-offset`.
fn emit_outline(
    r: Rect,
    radii: [f32; 4],
    cv: &style::properties::ComputedValues,
    cur_color: &style::color::AbsoluteColor,
    opacity: f32,
    layer_id: u32,
    quads: &mut Vec<QuadInstance>,
) {
    let outline = cv.get_outline();
    if outline.outline_style.none_or_hidden() {
        return;
    }
    let ow = outline.outline_width.0.to_f32_px();
    if ow <= 0.0 {
        return;
    }
    let oc = resolve_style_color(&outline.outline_color, cur_color, opacity);
    if oc[3] <= 0.001 {
        return;
    }
    let offset = outline.outline_offset.to_f32_px();
    let expand = offset + ow;
    let out_w = r.width + 2.0 * expand;
    let out_h = r.height + 2.0 * expand;
    if out_w <= 0.0 || out_h <= 0.0 {
        return;
    }
    let outline_radii = [
        if radii[0] > 0.0 { (radii[0] + expand).max(0.0) } else { 0.0 },
        if radii[1] > 0.0 { (radii[1] + expand).max(0.0) } else { 0.0 },
        if radii[2] > 0.0 { (radii[2] + expand).max(0.0) } else { 0.0 },
        if radii[3] > 0.0 { (radii[3] + expand).max(0.0) } else { 0.0 },
    ];
    let packed = pack_rgba8(oc);
    quads.push(QuadInstance {
        bounds: [r.x - expand, r.y - expand, out_w, out_h],
        bg_color: [0.0; 4],
        border_colors: [packed; 4],
        radii: outline_radii,
        border_width: [ow, ow, ow, ow],
        meta: [layer_id, NO_GRADIENT, QUAD_KIND_NORMAL, 0],
    });
}

/// Extracts a full 2D affine matrix `[m00, m01, m10, m11, tx, ty]` in viewport CSS coordinates
/// around `transform-origin` when `cv` has a non-translation linear transform (rotate/scale/skew/matrix).
/// Returns `None` for identity or pure-translation transforms (already baked into `abs_rect`).
pub fn extract_2d_affine_transform(
    cv: &style::properties::ComputedValues,
    r: Rect,
) -> Option<[f32; 6]> {
    use style::values::computed::Length;
    use style::values::generics::transform::{
        GenericRotate, GenericScale, GenericTransformOperation, GenericTranslate,
    };

    if !keel_layout::has_non_translation_transform(cv) {
        return None;
    }

    let mul = |a: [f32; 6], b: [f32; 6]| -> [f32; 6] {
        [
            a[0] * b[0] + a[1] * b[2],
            a[0] * b[1] + a[1] * b[3],
            a[2] * b[0] + a[3] * b[2],
            a[2] * b[1] + a[3] * b[3],
            a[0] * b[4] + a[1] * b[5] + a[4],
            a[2] * b[4] + a[3] * b[5] + a[5],
        ]
    };

    let mut m = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
    let box_style = cv.get_box();

    // CSS Transforms Level 2 order: translate -> rotate -> scale -> transform list.
    if let GenericTranslate::Translate(ref x, ref y, _) = box_style.translate {
        let tx = x.resolve(Length::new(r.width)).px();
        let ty = y.resolve(Length::new(r.height)).px();
        m = mul(m, [1.0, 0.0, 0.0, 1.0, tx, ty]);
    }
    match box_style.rotate {
        GenericRotate::None => {}
        GenericRotate::Rotate(angle) => {
            let rad = angle.radians();
            let (s, c) = rad.sin_cos();
            m = mul(m, [c, -s, s, c, 0.0, 0.0]);
        }
        GenericRotate::Rotate3D(x, y, z, angle) => {
            if x.abs() < 1e-5 && y.abs() < 1e-5 && z.abs() > 1e-5 {
                let rad = angle.radians() * z.signum();
                let (s, c) = rad.sin_cos();
                m = mul(m, [c, -s, s, c, 0.0, 0.0]);
            }
        }
    }
    if let GenericScale::Scale(sx, sy, _) = box_style.scale {
        m = mul(m, [sx, 0.0, 0.0, sy, 0.0, 0.0]);
    }

    for op in box_style.transform.0.iter() {
        let op_m = match op {
            GenericTransformOperation::Translate(x, y)
            | GenericTransformOperation::Translate3D(x, y, _) => {
                let tx = x.resolve(Length::new(r.width)).px();
                let ty = y.resolve(Length::new(r.height)).px();
                [1.0, 0.0, 0.0, 1.0, tx, ty]
            }
            GenericTransformOperation::TranslateX(x) => {
                [1.0, 0.0, 0.0, 1.0, x.resolve(Length::new(r.width)).px(), 0.0]
            }
            GenericTransformOperation::TranslateY(y) => {
                [1.0, 0.0, 0.0, 1.0, 0.0, y.resolve(Length::new(r.height)).px()]
            }
            GenericTransformOperation::Scale(sx, sy)
            | GenericTransformOperation::Scale3D(sx, sy, _) => [*sx, 0.0, 0.0, *sy, 0.0, 0.0],
            GenericTransformOperation::ScaleX(sx) => [*sx, 0.0, 0.0, 1.0, 0.0, 0.0],
            GenericTransformOperation::ScaleY(sy) => [1.0, 0.0, 0.0, *sy, 0.0, 0.0],
            GenericTransformOperation::Rotate(angle)
            | GenericTransformOperation::RotateZ(angle) => {
                let (s, c) = angle.radians().sin_cos();
                [c, -s, s, c, 0.0, 0.0]
            }
            GenericTransformOperation::Rotate3D(x, y, z, angle) => {
                if x.abs() < 1e-5 && y.abs() < 1e-5 && z.abs() > 1e-5 {
                    let (s, c) = (angle.radians() * z.signum()).sin_cos();
                    [c, -s, s, c, 0.0, 0.0]
                } else {
                    [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
                }
            }
            GenericTransformOperation::Skew(ax, ay) => {
                [1.0, ax.radians().tan(), ay.radians().tan(), 1.0, 0.0, 0.0]
            }
            GenericTransformOperation::SkewX(ax) => {
                [1.0, ax.radians().tan(), 0.0, 1.0, 0.0, 0.0]
            }
            GenericTransformOperation::SkewY(ay) => {
                [1.0, 0.0, ay.radians().tan(), 1.0, 0.0, 0.0]
            }
            GenericTransformOperation::Matrix(mat) => {
                [mat.a, mat.c, mat.b, mat.d, mat.e, mat.f]
            }
            GenericTransformOperation::Matrix3D(mat) => {
                [mat.m11, mat.m21, mat.m12, mat.m22, mat.m41, mat.m42]
            }
            _ => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        };
        m = mul(m, op_m);
    }

    // Conjugate around CSS `transform-origin` in viewport coordinates: T(o) * M * T(-o).
    let ox = r.x + box_style.transform_origin.horizontal.resolve(Length::new(r.width)).px();
    let oy = r.y + box_style.transform_origin.vertical.resolve(Length::new(r.height)).px();
    let world_tx = m[4] + ox - (m[0] * ox + m[1] * oy);
    let world_ty = m[5] + oy - (m[2] * ox + m[3] * oy);
    Some([m[0], m[1], m[2], m[3], world_tx, world_ty])
}

/// Paints native-style `<input type="checkbox">` and `<input type="radio">` visuals
/// (unchecked border box/circle, checked `#2563eb` accent fill + crisp white checkmark or dot)
/// unless `appearance: none` is set by author CSS. Returns `true` if handled.
fn emit_native_checkbox_or_radio(
    el: &keel_dom::ElementNode,
    r: Rect,
    cv: &style::properties::ComputedValues,
    opacity: f32,
    layer_id: u32,
    quads: &mut Vec<QuadInstance>,
) -> bool {
    if el.raw_tag != "input" {
        return false;
    }
    let Some(ty) = el.get_attr("type") else {
        return false;
    };
    let is_checkbox = ty.eq_ignore_ascii_case("checkbox");
    let is_radio = !is_checkbox && ty.eq_ignore_ascii_case("radio");
    if !is_checkbox && !is_radio {
        return false;
    }
    if cv.get_box().appearance == style::values::specified::box_::Appearance::None {
        return false;
    }

    let checked = el.is_checked();
    let cur_color = cv.slow_clone_color();
    let min_dim = r.width.min(r.height).max(1.0);
    let radii = if is_radio {
        [min_dim * 0.5; 4]
    } else {
        [(min_dim * 0.22).clamp(2.0, 4.0); 4]
    };

    emit_box_shadows(r, radii, cv, &cur_color, opacity, layer_id, quads);

    if checked {
        let accent = [0.145, 0.388, 0.922, opacity]; // #2563eb
        quads.push(QuadInstance {
            bounds: [r.x, r.y, r.width, r.height],
            bg_color: accent,
            border_colors: [0; 4],
            radii,
            border_width: [0.0; 4],
            meta: [layer_id, NO_GRADIENT, QUAD_KIND_NORMAL, 0],
        });
        if is_checkbox {
            quads.push(QuadInstance {
                bounds: [r.x, r.y, r.width, r.height],
                bg_color: [1.0, 1.0, 1.0, opacity],
                border_colors: [0; 4],
                radii: [0.0; 4],
                border_width: [0.0; 4],
                meta: [layer_id, NO_GRADIENT, QUAD_KIND_CHECKMARK, 0],
            });
        } else {
            let dot = (min_dim * 0.42).max(3.0);
            let dx = r.x + (r.width - dot) * 0.5;
            let dy = r.y + (r.height - dot) * 0.5;
            quads.push(QuadInstance {
                bounds: [dx, dy, dot, dot],
                bg_color: [1.0, 1.0, 1.0, opacity],
                border_colors: [0; 4],
                radii: [dot * 0.5; 4],
                border_width: [0.0; 4],
                meta: [layer_id, NO_GRADIENT, QUAD_KIND_NORMAL, 0],
            });
        }
    } else {
        let border_col = pack_rgba8([0.580, 0.639, 0.722, opacity]); // #94a3b8
        quads.push(QuadInstance {
            bounds: [r.x, r.y, r.width, r.height],
            bg_color: [1.0, 1.0, 1.0, opacity],
            border_colors: [border_col; 4],
            radii,
            border_width: [1.0; 4],
            meta: [layer_id, NO_GRADIENT, QUAD_KIND_NORMAL, 0],
        });
    }

    emit_outline(r, radii, cv, &cur_color, opacity, layer_id, quads);
    true
}

/// Emits outer box-shadows, main background/gradient/per-side-border quad, inset box-shadows,
/// and CSS `outline` ring for an element.
fn emit_element_box_quads(
    r: Rect,
    cv: &style::properties::ComputedValues,
    opacity: f32,
    layer_id: u32,
    quads: &mut Vec<QuadInstance>,
    gradients: &mut Vec<GpuGradient>,
) {
    let border = cv.get_border();
    let radii = extract_border_radii(border, r);
    let cur_color = cv.slow_clone_color();

    let has_shadows = !cv.get_effects().box_shadow.0.is_empty();
    if has_shadows {
        emit_box_shadows(r, radii, cv, &cur_color, opacity, layer_id, quads);
    }

    let bg_u8 = rgba_from_background(cv);
    let bg = [
        bg_u8[0] as f32 / 255.0,
        bg_u8[1] as f32 / 255.0,
        bg_u8[2] as f32 / 255.0,
        (bg_u8[3] as f32 / 255.0) * opacity,
    ];
    let grad = if cv.get_background().background_image.0.is_empty() {
        None
    } else {
        extract_gradient(cv, r, opacity)
    };

    let bw = extract_border_widths(border);
    let has_any_bw = bw[0] > 0.0 || bw[1] > 0.0 || bw[2] > 0.0 || bw[3] > 0.0;
    let (has_border, border_colors) = if has_any_bw {
        let bc_sides = [
            resolve_style_color(&border.border_top_color, &cur_color, opacity),
            resolve_style_color(&border.border_right_color, &cur_color, opacity),
            resolve_style_color(&border.border_bottom_color, &cur_color, opacity),
            resolve_style_color(&border.border_left_color, &cur_color, opacity),
        ];
        let any_vis = (0..4).any(|i| bw[i] > 0.0 && bc_sides[i][3] > 0.001);
        (
            any_vis,
            [
                pack_rgba8(bc_sides[0]),
                pack_rgba8(bc_sides[1]),
                pack_rgba8(bc_sides[2]),
                pack_rgba8(bc_sides[3]),
            ],
        )
    } else {
        (false, [0; 4])
    };

    if bg[3] > 0.001 || grad.is_some() || has_border {
        let gradient_id = if let Some(g) = grad {
            let idx = gradients.len() as u32;
            gradients.push(g);
            idx
        } else {
            NO_GRADIENT
        };
        quads.push(QuadInstance {
            bounds: [r.x, r.y, r.width, r.height],
            bg_color: bg,
            border_colors,
            radii,
            border_width: bw,
            meta: [layer_id, gradient_id, QUAD_KIND_NORMAL, 0],
        });
    }

    if has_shadows {
        emit_inset_box_shadows(r, radii, bw, cv, &cur_color, opacity, layer_id, quads);
    }
    if !cv.get_outline().outline_style.none_or_hidden() {
        emit_outline(r, radii, cv, &cur_color, opacity, layer_id, quads);
    }
}

#[inline]
fn flush_and_push_batch(
    quads: &[QuadInstance],
    glyphs: &[GlyphInstance],
    textured_quads: &[TexturedQuad],
    batches: &mut Vec<DrawBatch>,
) {
    let q = quads.len() as u32;
    let g = glyphs.len() as u32;
    let t = textured_quads.len() as u32;
    if let Some(last) = batches.last_mut() {
        last.quad_end = q;
        last.glyph_end = g;
        last.textured_end = t;
    }
    batches.push(DrawBatch {
        quad_start: q,
        quad_end: q,
        glyph_start: g,
        glyph_end: g,
        textured_start: t,
        textured_end: t,
    });
}

#[inline]
fn inset_radii(radii: [f32; 4], top: f32, right: f32, bottom: f32, left: f32) -> [f32; 4] {
    [
        (radii[0] - top.max(left)).max(0.0),
        (radii[1] - top.max(right)).max(0.0),
        (radii[2] - bottom.max(right)).max(0.0),
        (radii[3] - bottom.max(left)).max(0.0),
    ]
}

#[inline]
fn hash_canvas_bitmap_key(node_id: NodeId, generation: u64, width: u32, height: u32) -> u64 {
    let mut h = DefaultHasher::new();
    0xCA11_BA5Eu64.hash(&mut h);
    node_id.hash(&mut h);
    generation.hash(&mut h);
    width.hash(&mut h);
    height.hash(&mut h);
    h.finish()
}

/// CPU-only scene builder & glyph rasterizer that can run on the Engine thread independently
/// of `wgpu::Device`/`Queue`/`Surface` on the Main/Compositor thread.
pub struct SceneBuilder {
    atlas: GlyphAtlas,
    surfaces: SurfaceCache,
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
            surfaces: SurfaceCache::new(),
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
        let mut textured_quads = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = vec![DrawBatch {
            quad_start: 0,
            quad_end: 0,
            glyph_start: 0,
            glyph_end: 0,
            textured_start: 0,
            textured_end: 0,
        }];
        let html_rect = dom
            .node(dom.html_id)
            .map(|n| n.abs_rect)
            .unwrap_or(Rect::default());
        let mut layers = vec![CompositorLayer::root(dom.html_id, html_rect)];
        let mut node_layers: HashMap<NodeId, u32> = HashMap::new();

        // CSS Backgrounds & Borders §2.11.2: canvas background propagates from `<html>`, or from
        // `<body>` when `<html>`'s background is transparent, falling back to opaque white.
        let canvas_bg_from = |node_id: NodeId| -> Option<[f64; 4]> {
            let cv = dom.node(node_id).and_then(|n| n.computed_values())?;
            let c = rgba_from_background(&cv);
            if c[3] == 0 {
                return None;
            }
            let a = c[3] as f64 / 255.0;
            let inv = 1.0 - a;
            Some([
                (c[0] as f64 / 255.0) * a + inv,
                (c[1] as f64 / 255.0) * a + inv,
                (c[2] as f64 / 255.0) * a + inv,
                1.0,
            ])
        };
        let clear = canvas_bg_from(dom.html_id)
            .or_else(|| canvas_bg_from(dom.body_id))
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
            &mut textured_quads,
            &mut gradients,
            &mut batches,
            &mut layers,
            &mut node_layers,
        );
        if let Some(last) = batches.last_mut() {
            last.quad_end = quads.len() as u32;
            last.glyph_end = glyphs.len() as u32;
            last.textured_end = textured_quads.len() as u32;
        }
        batches.retain(|b| {
            b.quad_end > b.quad_start
                || b.glyph_end > b.glyph_start
                || b.textured_end > b.textured_start
        });
        let mut scene = DisplayList {
            quads,
            glyphs,
            textured_quads,
            gradients,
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
    fn emit_background_image_urls(
        &mut self,
        r: Rect,
        cv: &style::properties::ComputedValues,
        dpr: f32,
        opacity: f32,
        layer_id: u32,
        quads: &[QuadInstance],
        glyphs: &[GlyphInstance],
        textured_quads: &mut Vec<TexturedQuad>,
        batches: &mut Vec<DrawBatch>,
    ) {
        if cv.get_background().background_image.0.is_empty() {
            return;
        }
        let urls = extract_background_image_urls(cv);
        if urls.is_empty() {
            return;
        }
        let border = cv.get_border();
        let bw = extract_border_widths(border);
        let pad_box = Rect {
            x: r.x + bw[3],
            y: r.y + bw[0],
            width: (r.width - bw[3] - bw[1]).max(0.0),
            height: (r.height - bw[0] - bw[2]).max(0.0),
        };
        if pad_box.width <= 0.0 || pad_box.height <= 0.0 {
            return;
        }
        let outer_radii = extract_border_radii(border, r);
        let pad_radii = inset_radii(outer_radii, bw[0], bw[1], bw[2], bw[3]);

        for (layer_idx, url) in urls {
            let Some((nat_w, nat_h)) =
                self.surfaces
                    .image_natural_size(&url, pad_box.width, pad_box.height)
            else {
                continue;
            };
            let Some(pos) =
                compute_background_image_geometry(cv, layer_idx, pad_box, nat_w, nat_h)
            else {
                continue;
            };
            let target_px_w = (pos.draw_width * dpr).round().max(1.0) as u32;
            let target_px_h = (pos.draw_height * dpr).round().max(1.0) as u32;
            let Some(decoded) = self.surfaces.decode_image_src(&url, target_px_w, target_px_h)
            else {
                continue;
            };
            if let Some(last) = batches.last()
                && glyphs.len() as u32 > last.glyph_start
            {
                flush_and_push_batch(quads, glyphs, textured_quads, batches);
            }
            let flags = if decoded.premultiplied {
                TEXTURE_FLAG_PREMULTIPLIED
            } else {
                0
            };
            textured_quads.push(TexturedQuad {
                instance: TexturedQuadInstance {
                    bounds: [pos.dest.x, pos.dest.y, pos.dest.width, pos.dest.height],
                    uv: pos.uv,
                    clip_box: [pad_box.x, pad_box.y, pad_box.width, pad_box.height],
                    radii: pad_radii,
                    params: [opacity, 0.0, 0.0, 0.0],
                    meta: [layer_id, flags, 0, 0],
                },
                source: TextureSource::Bitmap {
                    key: decoded.key,
                    width: decoded.width,
                    height: decoded.height,
                    rgba: decoded.rgba,
                },
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_replaced_element_surface(
        &mut self,
        dom: &Dom,
        id: NodeId,
        el: &keel_dom::ElementNode,
        node: &keel_dom::Node,
        r: Rect,
        cv: Option<&style::properties::ComputedValues>,
        dpr: f32,
        opacity: f32,
        layer_id: u32,
        quads: &[QuadInstance],
        glyphs: &[GlyphInstance],
        textured_quads: &mut Vec<TexturedQuad>,
        batches: &mut Vec<DrawBatch>,
    ) {
        let pad = node.final_layout.padding;
        let bdr = node.final_layout.border;
        let content_rect = Rect {
            x: r.x + bdr.left + pad.left,
            y: r.y + bdr.top + pad.top,
            width: (r.width - bdr.left - bdr.right - pad.left - pad.right).max(0.0),
            height: (r.height - bdr.top - bdr.bottom - pad.top - pad.bottom).max(0.0),
        };
        let svg_overflow_visible = el.raw_tag == "svg"
            && cv.is_none_or(|c| {
                let b = c.get_box();
                b.overflow_x == style::values::specified::box_::Overflow::Visible
                    && b.overflow_y == style::values::specified::box_::Overflow::Visible
            });
        if (content_rect.width <= 0.0 || content_rect.height <= 0.0) && !svg_overflow_visible {
            return;
        }
        let content_radii = cv
            .map(|c| {
                let outer = extract_border_radii(c.get_border(), r);
                inset_radii(
                    outer,
                    bdr.top + pad.top,
                    bdr.right + pad.right,
                    bdr.bottom + pad.bottom,
                    bdr.left + pad.left,
                )
            })
            .unwrap_or([0.0; 4]);

        let push_textured_clipped = |dest: Rect,
                                     uv: [f32; 4],
                                     clip_box: [f32; 4],
                                     radii: [f32; 4],
                                     flags: u32,
                                     source: TextureSource,
                                     textured_quads: &mut Vec<TexturedQuad>,
                                     batches: &mut Vec<DrawBatch>| {
            if let Some(last) = batches.last()
                && glyphs.len() as u32 > last.glyph_start
            {
                flush_and_push_batch(quads, glyphs, textured_quads, batches);
            }
            textured_quads.push(TexturedQuad {
                instance: TexturedQuadInstance {
                    bounds: [dest.x, dest.y, dest.width, dest.height],
                    uv,
                    clip_box,
                    radii,
                    params: [opacity, 0.0, 0.0, 0.0],
                    meta: [layer_id, flags, 0, 0],
                },
                source,
            });
        };
        let push_textured = |dest: Rect,
                             uv: [f32; 4],
                             flags: u32,
                             source: TextureSource,
                             textured_quads: &mut Vec<TexturedQuad>,
                             batches: &mut Vec<DrawBatch>| {
            push_textured_clipped(
                dest,
                uv,
                [
                    content_rect.x,
                    content_rect.y,
                    content_rect.width,
                    content_rect.height,
                ],
                content_radii,
                flags,
                source,
                textured_quads,
                batches,
            );
        };

        match el.raw_tag.as_str() {
            "img" => {
                let Some(src) = el.get_attr("src") else {
                    return;
                };
                let Some((nat_w, nat_h)) = self.surfaces.image_natural_size(
                    src,
                    content_rect.width,
                    content_rect.height,
                ) else {
                    return;
                };
                let (object_fit, object_pos) = cv
                    .map(|c| {
                        let p = c.get_position();
                        (p.object_fit, p.object_position.clone())
                    })
                    .unwrap_or_else(|| {
                        (
                            style::values::specified::position::ObjectFit::Fill,
                            style::values::computed::Position::center(),
                        )
                    });
                let Some(pos) = compute_object_fit_geometry(
                    content_rect,
                    nat_w,
                    nat_h,
                    object_fit,
                    &object_pos,
                ) else {
                    return;
                };
                let target_px_w = (pos.draw_width * dpr).round().max(1.0) as u32;
                let target_px_h = (pos.draw_height * dpr).round().max(1.0) as u32;
                let Some(decoded) = self.surfaces.decode_image_src(src, target_px_w, target_px_h)
                else {
                    return;
                };
                let flags = if decoded.premultiplied {
                    TEXTURE_FLAG_PREMULTIPLIED
                } else {
                    0
                };
                push_textured(
                    pos.dest,
                    pos.uv,
                    flags,
                    TextureSource::Bitmap {
                        key: decoded.key,
                        width: decoded.width,
                        height: decoded.height,
                        rgba: decoded.rgba,
                    },
                    textured_quads,
                    batches,
                );
            }
            "svg" => {
                let Some(rasterized) = self.surfaces.rasterize_svg_element_with_bounds(
                    dom,
                    id,
                    content_rect.width,
                    content_rect.height,
                    dpr,
                    svg_overflow_visible,
                ) else {
                    return;
                };
                let dest = Rect {
                    x: content_rect.x + rasterized.offset_x,
                    y: content_rect.y + rasterized.offset_y,
                    width: rasterized.width,
                    height: rasterized.height,
                };
                let (clip_box, radii) = if rasterized.overflowed {
                    ([dest.x, dest.y, dest.width, dest.height], [0.0; 4])
                } else {
                    (
                        [
                            content_rect.x,
                            content_rect.y,
                            content_rect.width,
                            content_rect.height,
                        ],
                        content_radii,
                    )
                };
                let decoded = rasterized.image;
                push_textured_clipped(
                    dest,
                    [0.0, 0.0, 1.0, 1.0],
                    clip_box,
                    radii,
                    TEXTURE_FLAG_PREMULTIPLIED,
                    TextureSource::Bitmap {
                        key: decoded.key,
                        width: decoded.width,
                        height: decoded.height,
                        rgba: decoded.rgba,
                    },
                    textured_quads,
                    batches,
                );
            }
            "canvas" => {
                if let Some(handle) = dom.surfaces.get_external_texture(id) {
                    push_textured(
                        content_rect,
                        [0.0, 0.0, 1.0, 1.0],
                        0,
                        TextureSource::External(handle),
                        textured_quads,
                        batches,
                    );
                } else if let Some(bmp) = dom.surfaces.get_canvas_bitmap(id)
                    && bmp.is_valid()
                {
                    let key = hash_canvas_bitmap_key(id, bmp.generation, bmp.width, bmp.height);
                    push_textured(
                        content_rect,
                        [0.0, 0.0, 1.0, 1.0],
                        0,
                        TextureSource::Bitmap {
                            key,
                            width: bmp.width,
                            height: bmp.height,
                            rgba: Arc::clone(&bmp.rgba),
                        },
                        textured_quads,
                        batches,
                    );
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_paint_inline_boxes(
        &self,
        dom: &Dom,
        text: &TextContext,
        container_id: NodeId,
        id: NodeId,
        parent_opacity: f32,
        layer_id: u32,
        quads: &mut Vec<QuadInstance>,
        gradients: &mut Vec<GpuGradient>,
    ) {
        let Some(node) = dom.nodes.get(id) else {
            return;
        };
        if node.taffy_style.display == taffy::Display::None {
            return;
        }
        let NodeKind::Element(_) = &node.kind else {
            return;
        };
        // Skip descendants that own their own text layout or are atomic inline elements
        // (atomic inline children are painted in full via `walk_paint_ifc_atomics`).
        if text.layouts.contains_key(&id) || text.is_ifc_atomic_child(container_id, id) {
            return;
        }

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
        }

        if self_visible && r.width > 0.0 && r.height > 0.0 {
            if let Some(ref cv) = cv {
                emit_element_box_quads(r, cv, opacity, layer_id, quads, gradients);
            }
        }

        for c in dom.paint_sorted_children(id) {
            self.walk_paint_inline_boxes(
                dom,
                text,
                container_id,
                c,
                opacity,
                layer_id,
                quads,
                gradients,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_paint_ifc_atomics(
        &mut self,
        dom: &Dom,
        text: &TextContext,
        container_id: NodeId,
        id: NodeId,
        dpr: f32,
        parent_opacity: f32,
        layer_id: u32,
        quads: &mut Vec<QuadInstance>,
        glyphs: &mut Vec<GlyphInstance>,
        textured_quads: &mut Vec<TexturedQuad>,
        gradients: &mut Vec<GpuGradient>,
        batches: &mut Vec<DrawBatch>,
        layers: &mut Vec<CompositorLayer>,
        node_layers: &mut HashMap<NodeId, u32>,
    ) {
        let Some(node) = dom.nodes.get(id) else {
            return;
        };
        if node.taffy_style.display == taffy::Display::None
            || !matches!(node.kind, NodeKind::Element(_))
        {
            return;
        }
        if text.is_ifc_atomic_child(container_id, id) {
            self.walk_paint(
                dom,
                text,
                id,
                dpr,
                parent_opacity,
                layer_id,
                quads,
                glyphs,
                textured_quads,
                gradients,
                batches,
                layers,
                node_layers,
            );
            return;
        }
        let mut opacity = parent_opacity;
        if let Some(cv) = node.computed_values() {
            opacity *= cv.get_effects().opacity.clamp(0.0, 1.0);
            if opacity <= 0.001 {
                return;
            }
        }
        for c in dom.paint_sorted_children(id) {
            self.walk_paint_ifc_atomics(
                dom,
                text,
                container_id,
                c,
                dpr,
                opacity,
                layer_id,
                quads,
                glyphs,
                textured_quads,
                gradients,
                batches,
                layers,
                node_layers,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_pseudo_element(
        &mut self,
        node: &keel_dom::Node,
        id: NodeId,
        is_after: bool,
        text: &TextContext,
        dpr: f32,
        parent_opacity: f32,
        parent_layer_id: u32,
        quads: &mut Vec<QuadInstance>,
        glyphs: &mut Vec<GlyphInstance>,
        textured_quads: &mut Vec<TexturedQuad>,
        gradients: &mut Vec<GpuGradient>,
        batches: &mut Vec<DrawBatch>,
        layers: &mut Vec<CompositorLayer>,
    ) {
        if text.pseudo_elements.is_empty() {
            return;
        }
        let Some(pl) = text.pseudo_elements.get(&(id, is_after)) else {
            return;
        };
        let pseudo = if is_after {
            style::selector_parser::PseudoElement::After
        } else {
            style::selector_parser::PseudoElement::Before
        };
        let Some(pcv) = node.pseudo_computed_values(&pseudo) else {
            return;
        };
        let p_opacity = parent_opacity * pcv.get_effects().opacity.clamp(0.0, 1.0);
        if p_opacity <= 0.001 {
            return;
        }
        if pcv.get_inherited_box().visibility
            != style::values::specified::box_::Visibility::Visible
        {
            return;
        }
        let p_layer_id = if let Some(affine) = extract_2d_affine_transform(&pcv, pl.rect)
            && layers.len() < MAX_COMPOSITOR_LAYERS
        {
            let idx = layers.len() as u32;
            layers.push(CompositorLayer::with_affine(
                id,
                pl.rect,
                parent_layer_id,
                affine,
            ));
            idx
        } else {
            parent_layer_id
        };

        if pl.rect.width > 0.0 && pl.rect.height > 0.0 {
            if let Some(last) = batches.last()
                && textured_quads.len() as u32 > last.textured_start
            {
                flush_and_push_batch(quads, glyphs, textured_quads, batches);
            }
            emit_element_box_quads(pl.rect, &pcv, p_opacity, p_layer_id, quads, gradients);
            self.emit_background_image_urls(
                pl.rect,
                &pcv,
                dpr,
                p_opacity,
                p_layer_id,
                quads,
                glyphs,
                textured_quads,
                batches,
            );
        }
        if let Some(ref layout) = pl.layout {
            self.emit_text_layout(
                layout,
                pl.text_origin_x,
                pl.text_origin_y,
                dpr,
                p_opacity,
                p_layer_id,
                quads,
                glyphs,
            );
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
        parent_layer_id: u32,
        quads: &mut Vec<QuadInstance>,
        glyphs: &mut Vec<GlyphInstance>,
        textured_quads: &mut Vec<TexturedQuad>,
        gradients: &mut Vec<GpuGradient>,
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
            NodeKind::Element(el) => {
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
                let base_layer_id = if is_fixed { 0 } else { parent_layer_id };

                // Allocate a 2D affine transform layer when the element uses rotate/scale/skew/matrix
                // so the element's own box, text, and descendants all transform around transform-origin.
                let active_layer_id = if let Some(ref cv) = cv
                    && let Some(affine) = extract_2d_affine_transform(cv, r)
                    && id != dom.html_id
                    && layers.len() < MAX_COMPOSITOR_LAYERS
                {
                    let layer_idx = layers.len() as u32;
                    layers.push(CompositorLayer::with_affine(id, r, base_layer_id, affine));
                    layer_idx
                } else {
                    base_layer_id
                };

                // Start a fresh draw batch when entering a positioned overlay / stacking layer
                // if the current batch already has glyphs or textured quads (so overlay quads cover
                // underlying text and images).
                let is_overlay_layer = dom.stacking_order_key(id).0 >= 2;
                if is_overlay_layer {
                    if let Some(last) = batches.last()
                        && (glyphs.len() as u32 > last.glyph_start
                            || textured_quads.len() as u32 > last.textured_start)
                    {
                        flush_and_push_batch(quads, glyphs, textured_quads, batches);
                    }
                }

                if self_visible && r.width > 0.0 && r.height > 0.0 {
                    if let Some(ref cv) = cv {
                        // If the current batch already emitted a textured quad, split before emitting
                        // a subsequent element's box quads so later elements stack above earlier images/SVGs.
                        let has_prev_textured = batches
                            .last()
                            .is_some_and(|last| textured_quads.len() as u32 > last.textured_start);
                        let quad_before = quads.len();
                        if has_prev_textured {
                            flush_and_push_batch(quads, glyphs, textured_quads, batches);
                        }
                        if !emit_native_checkbox_or_radio(el, r, cv, opacity, active_layer_id, quads)
                        {
                            emit_element_box_quads(
                                r,
                                cv,
                                opacity,
                                active_layer_id,
                                quads,
                                gradients,
                            );
                        }
                        let _ = quad_before;
                        self.emit_background_image_urls(
                            r,
                            cv,
                            dpr,
                            opacity,
                            active_layer_id,
                            quads,
                            glyphs,
                            textured_quads,
                            batches,
                        );
                    }
                }

                let is_replaced = matches!(el.raw_tag.as_str(), "img" | "svg" | "canvas");
                let is_overflow_visible_svg = el.raw_tag == "svg"
                    && cv.as_deref().is_none_or(|c| {
                        let b = c.get_box();
                        b.overflow_x == style::values::specified::box_::Overflow::Visible
                            && b.overflow_y == style::values::specified::box_::Overflow::Visible
                    });
                if is_replaced
                    && self_visible
                    && ((r.width > 0.0 && r.height > 0.0) || is_overflow_visible_svg)
                {
                    self.emit_replaced_element_surface(
                        dom,
                        id,
                        el,
                        node,
                        r,
                        cv.as_deref(),
                        dpr,
                        opacity,
                        active_layer_id,
                        quads,
                        glyphs,
                        textured_quads,
                        batches,
                    );
                }

                // Paint `<ul>`/`<ol>` `<li>` list marker outside/beside the list item box.
                if self_visible
                    && !text.list_markers.is_empty()
                    && let Some(marker) = text.list_markers.get(&id)
                {
                    self.emit_text_layout(
                        &marker.layout,
                        marker.origin_x,
                        marker.origin_y,
                        dpr,
                        opacity,
                        active_layer_id,
                        quads,
                        glyphs,
                    );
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
                    // Compute padding-box clip corner radii inset by adjacent border widths.
                    let clip_radii = if clips {
                        if let Some(ref cv) = cv {
                            let border = cv.get_border();
                            let outer_r = extract_border_radii(border, r);
                            let bw = extract_border_widths(border);
                            [
                                (outer_r[0] - bw[0].max(bw[3])).max(0.0),
                                (outer_r[1] - bw[0].max(bw[1])).max(0.0),
                                (outer_r[2] - bw[2].max(bw[1])).max(0.0),
                                (outer_r[3] - bw[2].max(bw[3])).max(0.0),
                            ]
                        } else {
                            [0.0; 4]
                        }
                    } else {
                        [0.0; 4]
                    };
                    layers.push(CompositorLayer {
                        node_id: id,
                        scroll_offset: node.scroll_offset,
                        max_scroll: dom.max_scroll_offset(id),
                        clip_rect: if clips { Some(pad_box) } else { None },
                        clip_radii,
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

                // Paint `::before` pseudo-element before normal children/text.
                self.emit_pseudo_element(
                    node,
                    id,
                    false,
                    text,
                    dpr,
                    opacity,
                    child_layer_id,
                    quads,
                    glyphs,
                    textured_quads,
                    gradients,
                    batches,
                    layers,
                );

                // Atomic replaced elements (`<img>`, `<svg>`, `<canvas>`) own their entire visual
                // subtree (e.g. `<svg><text>` is rendered by `resvg`, never as raw HTML text runs).
                if !is_replaced {
                    if let Some(layout) = text.layouts.get(&id) {
                        if self_visible {
                            // Paint inline element children's boxes (e.g. <span>, <code>, <mark>
                            // backgrounds/borders/shadows) BEFORE the ranged text glyphs.
                            let sorted = dom.paint_sorted_children(id);
                            for &c in &sorted {
                                self.walk_paint_inline_boxes(
                                    dom,
                                    text,
                                    id,
                                    c,
                                    opacity,
                                    child_layer_id,
                                    quads,
                                    gradients,
                                );
                            }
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
                                quads,
                                glyphs,
                            );
                            // Paint atomic inline descendants (`inline-block`, `<input>`, `<button>`, `<img>`, `<svg>`, `<canvas>`) in full.
                            for &c in &sorted {
                                self.walk_paint_ifc_atomics(
                                    dom,
                                    text,
                                    id,
                                    c,
                                    dpr,
                                    opacity,
                                    child_layer_id,
                                    quads,
                                    glyphs,
                                    textured_quads,
                                    gradients,
                                    batches,
                                    layers,
                                    node_layers,
                                );
                            }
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
                                textured_quads,
                                gradients,
                                batches,
                                layers,
                                node_layers,
                            );
                        }
                    }
                }

                // Paint `::after` pseudo-element after normal children/text.
                self.emit_pseudo_element(
                    node,
                    id,
                    true,
                    text,
                    dpr,
                    opacity,
                    child_layer_id,
                    quads,
                    glyphs,
                    textured_quads,
                    gradients,
                    batches,
                    layers,
                );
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
                        quads,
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
                        textured_quads,
                        gradients,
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
        quads: &mut Vec<QuadInstance>,
        glyphs: &mut Vec<GlyphInstance>,
    ) {
        for line in layout.lines() {
            let lm = line.metrics();
            let line_non_hanging_end =
                lm.inline_min_coord + lm.offset + (lm.advance - lm.hanging_advance).max(0.0);
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                    let run = glyph_run.run();
                    let font = run.font();
                    let font_size = run.font_size();
                    let font_metrics = run.font_metrics();
                    let style = glyph_run.style();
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
                    let color_u8 = style.brush;
                    let color = [
                        color_u8[0] as f32 / 255.0,
                        color_u8[1] as f32 / 255.0,
                        color_u8[2] as f32 / 255.0,
                        (color_u8[3] as f32 / 255.0) * opacity,
                    ];

                    let run_offset_x = glyph_run.offset();
                    let run_baseline = glyph_run.baseline();
                    let run_advance = glyph_run.advance();
                    let dec_advance =
                        ((run_offset_x + run_advance).min(line_non_hanging_end) - run_offset_x)
                            .max(0.0);

                    // Emit text-decoration quads (underline & line-through) into the current batch,
                    // excluding hanging end-of-line whitespace per CSS Text Decoration §3.
                    if dec_advance > 0.0 {
                        let dec_x = origin_x + run_offset_x;
                        let baseline_y = origin_y + run_baseline;
                        if let Some(ref underline) = style.underline {
                            let raw_size = underline.size.unwrap_or(font_metrics.underline_size);
                            let thickness = if raw_size > 0.0 {
                                raw_size
                            } else {
                                font_size / 18.0
                            }
                            .max(1.0);
                            let default_offset = if font_metrics.underline_offset != 0.0
                                || font_metrics.underline_size != 0.0
                            {
                                font_metrics.underline_offset
                            } else {
                                -(font_size / 10.0)
                            };
                            let offset = underline.offset.unwrap_or(default_offset);
                            let dec_color = [
                                underline.brush[0] as f32 / 255.0,
                                underline.brush[1] as f32 / 255.0,
                                underline.brush[2] as f32 / 255.0,
                                (underline.brush[3] as f32 / 255.0) * opacity,
                            ];
                            if dec_color[3] > 0.001 {
                                quads.push(QuadInstance::solid(
                                    [dec_x, baseline_y - offset, dec_advance, thickness],
                                    dec_color,
                                    layer_id,
                                ));
                            }
                        }
                        if let Some(ref strike) = style.strikethrough {
                            let raw_size = strike.size.unwrap_or(font_metrics.strikethrough_size);
                            let thickness = if raw_size > 0.0 {
                                raw_size
                            } else {
                                font_size / 18.0
                            }
                            .max(1.0);
                            let default_offset = if font_metrics.strikethrough_offset != 0.0
                                || font_metrics.strikethrough_size != 0.0
                            {
                                font_metrics.strikethrough_offset
                            } else {
                                font_metrics.ascent * 0.4
                            };
                            let offset = strike.offset.unwrap_or(default_offset);
                            let dec_color = [
                                strike.brush[0] as f32 / 255.0,
                                strike.brush[1] as f32 / 255.0,
                                strike.brush[2] as f32 / 255.0,
                                (strike.brush[3] as f32 / 255.0) * opacity,
                            ];
                            if dec_color[3] > 0.001 {
                                quads.push(QuadInstance::solid(
                                    [dec_x, baseline_y - offset, dec_advance, thickness],
                                    dec_color,
                                    layer_id,
                                ));
                            }
                        }
                    }

                    let mut run_x = run_offset_x;
                    let run_y = run_baseline;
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
                                // Snap glyph quad origin to the physical pixel grid so integer-pixel
                                // atlas bitmaps sample 1:1 without bilinear blur.
                                let inv_dpr = 1.0 / dpr;
                                let snap_x = ((gx + cached.left) * dpr).round() * inv_dpr;
                                let snap_y = ((gy - cached.top) * dpr).round() * inv_dpr;
                                let (glyph_color, glyph_layer_id) = if cached.is_color {
                                    ([1.0, 1.0, 1.0, opacity], layer_id | GLYPH_FLAG_COLOR)
                                } else {
                                    (color, layer_id)
                                };
                                glyphs.push(GlyphInstance {
                                    bounds: [snap_x, snap_y, cached.width, cached.height],
                                    uv: cached.uv,
                                    color: glyph_color,
                                    layer_id: glyph_layer_id,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

struct GpuCachedTexture {
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
    last_used: u64,
}

struct ExternalTextureEntry {
    view: wgpu::TextureView,
    bind_group: Option<wgpu::BindGroup>,
}

struct TexturePipeline {
    pipeline: wgpu::RenderPipeline,
    common_bg: wgpu::BindGroup,
    sample_bgl: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

struct GrowableVertexBuffer {
    buf: Option<wgpu::Buffer>,
    capacity: u64,
    label: &'static str,
}

impl GrowableVertexBuffer {
    fn new(label: &'static str) -> Self {
        Self {
            buf: None,
            capacity: 0,
            label,
        }
    }

    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, bytes: &[u8]) -> Option<&wgpu::Buffer> {
        if bytes.is_empty() {
            return None;
        }
        let needed = bytes.len() as u64;
        if self.buf.is_none() || needed > self.capacity {
            let new_cap = needed.max(256).next_power_of_two();
            self.buf = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(self.label),
                size: new_cap,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.capacity = new_cap;
        }
        let buf = self.buf.as_ref().expect("buffer allocated above");
        queue.write_buffer(buf, 0, bytes);
        Some(buf)
    }

    #[inline]
    fn buffer(&self) -> Option<&wgpu::Buffer> {
        self.buf.as_ref()
    }
}

pub struct GpuRenderer {
    format: wgpu::TextureFormat,
    quad_pipeline: wgpu::RenderPipeline,
    glyph_pipeline: wgpu::RenderPipeline,
    texture_pipeline: Option<TexturePipeline>,
    uniform_buf: wgpu::Buffer,
    layer_buf: wgpu::Buffer,
    gradient_buf: wgpu::Buffer,
    gradient_buf_cap: usize,
    quad_vbuf: GrowableVertexBuffer,
    glyph_vbuf: GrowableVertexBuffer,
    textured_vbuf: GrowableVertexBuffer,
    layers_overridden: Cell<bool>,
    quad_bgl: wgpu::BindGroupLayout,
    quad_bind_group: wgpu::BindGroup,
    glyph_bgl: wgpu::BindGroupLayout,
    glyph_bind_group: wgpu::BindGroup,
    atlas_sampler: wgpu::Sampler,
    gpu_textures: HashMap<u64, GpuCachedTexture>,
    gpu_texture_tick: u64,
    external_textures: HashMap<u64, ExternalTextureEntry>,
    atlas_tex: wgpu::Texture,
    atlas_width: u32,
    atlas_height: u32,
    color_atlas_tex: wgpu::Texture,
    color_atlas_width: u32,
    color_atlas_height: u32,
    scene_builder: Option<SceneBuilder>,
}

impl GpuRenderer {
    fn create_quad_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform_buf: &wgpu::Buffer,
        layer_buf: &wgpu::Buffer,
        gradient_buf: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("keel-quad-bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: layer_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: gradient_buf.as_entire_binding(),
                },
            ],
        })
    }

    fn create_glyph_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform_buf: &wgpu::Buffer,
        atlas_tex: &wgpu::Texture,
        atlas_sampler: &wgpu::Sampler,
        layer_buf: &wgpu::Buffer,
        color_atlas_tex: &wgpu::Texture,
    ) -> wgpu::BindGroup {
        let atlas_view = atlas_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let color_atlas_view =
            color_atlas_tex.create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("keel-glyph-bg"),
            layout,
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
                    resource: wgpu::BindingResource::Sampler(atlas_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: layer_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&color_atlas_view),
                },
            ],
        })
    }

    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("keel-uniforms"),
            contents: bytemuck::bytes_of(&Uniforms {
                viewport: [1280.0, 800.0],
                atlas_size: [ATLAS_WIDTH as f32, ATLAS_INITIAL_HEIGHT as f32],
                color_atlas_size: [1.0, 1.0],
                _pad: [0.0, 0.0],
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let initial_layers = vec![GpuLayer::IDENTITY; MAX_COMPOSITOR_LAYERS];
        let layer_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("keel-compositor-layers"),
            contents: bytemuck::cast_slice(&initial_layers),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let initial_gradients = vec![GpuGradient::ZERO; INITIAL_GRADIENT_CAPACITY];
        let gradient_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("keel-gradients"),
            contents: bytemuck::cast_slice(&initial_gradients),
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
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let quad_bind_group = Self::create_quad_bind_group(
            device,
            &quad_bgl,
            &uniform_buf,
            &layer_buf,
            &gradient_buf,
        );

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
                        2 => Uint32x4,
                        3 => Float32x4,
                        4 => Float32x4,
                        5 => Uint32x4,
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

        // Glyph atlas texture (starts at 1024x256 = 256 KiB and grows vertically on demand).
        let atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("keel-glyph-atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_WIDTH,
                height: ATLAS_INITIAL_HEIGHT,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        // Color glyph atlas starts as a 1x1 dummy Rgba8Unorm texture (4 bytes) and grows lazily
        // on the first color emoji (`sbix`/`COLR`/`CBDT`) upload per D-017 memory discipline.
        let color_atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("keel-color-glyph-atlas"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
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
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });

        let glyph_bind_group = Self::create_glyph_bind_group(
            device,
            &glyph_bgl,
            &uniform_buf,
            &atlas_tex,
            &atlas_sampler,
            &layer_buf,
            &color_atlas_tex,
        );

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
            texture_pipeline: None,
            uniform_buf,
            layer_buf,
            gradient_buf,
            gradient_buf_cap: INITIAL_GRADIENT_CAPACITY,
            quad_vbuf: GrowableVertexBuffer::new("keel-quad-instances"),
            glyph_vbuf: GrowableVertexBuffer::new("keel-glyph-instances"),
            textured_vbuf: GrowableVertexBuffer::new("keel-textured-instances"),
            layers_overridden: Cell::new(false),
            quad_bgl,
            quad_bind_group,
            glyph_bgl,
            glyph_bind_group,
            atlas_sampler,
            gpu_textures: HashMap::new(),
            gpu_texture_tick: 0,
            external_textures: HashMap::new(),
            atlas_tex,
            atlas_width: ATLAS_WIDTH,
            atlas_height: ATLAS_INITIAL_HEIGHT,
            color_atlas_tex,
            color_atlas_width: 1,
            color_atlas_height: 1,
            scene_builder: None,
        }
    }

    fn create_texture_pipeline(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        uniform_buf: &wgpu::Buffer,
        layer_buf: &wgpu::Buffer,
    ) -> TexturePipeline {
        let texture_common_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("keel-texture-common-bgl"),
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

        let common_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("keel-texture-common-bg"),
            layout: &texture_common_bgl,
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

        let sample_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("keel-texture-sample-bgl"),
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

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("keel-texture-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let texture_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("keel-texture-wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("texture.wgsl").into()),
        });

        let texture_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("keel-texture-pl"),
            bind_group_layouts: &[Some(&texture_common_bgl), Some(&sample_bgl)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("keel-texture-pipeline"),
            layout: Some(&texture_layout),
            vertex: wgpu::VertexState {
                module: &texture_shader,
                entry_point: Some("vs_main"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<TexturedQuadInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x4,
                        1 => Float32x4,
                        2 => Float32x4,
                        3 => Float32x4,
                        4 => Float32x4,
                        5 => Uint32x4,
                    ],
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &texture_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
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

        TexturePipeline {
            pipeline,
            common_bg,
            sample_bgl,
            sampler,
        }
    }

    fn ensure_texture_pipeline(&mut self, device: &wgpu::Device) -> &TexturePipeline {
        if self.texture_pipeline.is_none() {
            self.texture_pipeline = Some(Self::create_texture_pipeline(
                device,
                self.format,
                &self.uniform_buf,
                &self.layer_buf,
            ));
        }
        self.texture_pipeline.as_ref().expect("texture pipeline initialized")
    }

    /// Registers an external GPU `wgpu::TextureView` under `id` for zero-copy GPU-to-GPU
    /// compositing (e.g. WebGPU `GPUCanvasContext` / `three.js` canvases).
    pub fn register_external_texture(&mut self, id: u64, view: wgpu::TextureView) {
        self.external_textures.insert(
            id,
            ExternalTextureEntry {
                view,
                bind_group: None,
            },
        );
    }

    /// Unregisters an external GPU texture handle previously registered via
    /// `register_external_texture`.
    pub fn unregister_external_texture(&mut self, id: u64) -> bool {
        self.external_textures.remove(&id).is_some()
    }

    /// Returns the number of currently cached uploaded GPU bitmap textures.
    pub fn cached_texture_count(&self) -> usize {
        self.gpu_textures.len()
    }

    fn ensure_cached_gpu_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: u64,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
        if width == 0 || height == 0 || rgba.len() < (width as usize * height as usize * 4) {
            return;
        }
        self.gpu_texture_tick = self.gpu_texture_tick.wrapping_add(1);
        let tick = self.gpu_texture_tick;
        if let Some(entry) = self.gpu_textures.get_mut(&key) {
            if entry.width == width && entry.height == height {
                entry.last_used = tick;
                return;
            }
        }

        if self.gpu_textures.len() >= MAX_GPU_TEXTURE_CACHE && !self.gpu_textures.contains_key(&key)
        {
            if let Some((&oldest_key, _)) =
                self.gpu_textures.iter().min_by_key(|(_, e)| e.last_used)
            {
                self.gpu_textures.remove(&oldest_key);
            }
        }

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("keel-surface-tex"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &rgba[..(width as usize * height as usize * 4)],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = {
            let tp = self.ensure_texture_pipeline(device);
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("keel-surface-bg"),
                layout: &tp.sample_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&tp.sampler),
                    },
                ],
            })
        };
        self.gpu_textures.insert(
            key,
            GpuCachedTexture {
                _texture: texture,
                bind_group,
                width,
                height,
                last_used: tick,
            },
        );
    }

    fn ensure_external_texture_bind_group(&mut self, device: &wgpu::Device, id: u64) {
        let needs_bg = self
            .external_textures
            .get(&id)
            .is_some_and(|e| e.bind_group.is_none());
        if !needs_bg {
            return;
        }
        let _ = self.ensure_texture_pipeline(device);
        let tp = self.texture_pipeline.as_ref().expect("texture pipeline initialized");
        if let Some(entry) = self.external_textures.get_mut(&id) {
            entry.bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("keel-external-tex-bg"),
                layout: &tp.sample_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&entry.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&tp.sampler),
                    },
                ],
            }));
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

    /// Uploads an incremental glyph atlas band (monochrome `R8Unorm` and/or lazy color `Rgba8Unorm`)
    /// produced by an Engine-thread `SceneBuilder`, transparently growing GPU textures vertically
    /// when `atlas_height` expands.
    pub fn apply_atlas_update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        update: &AtlasUpdate,
    ) {
        let mut rebind_glyph_bg = false;

        if update.height > 0 && !update.pixels.is_empty() {
            let target_w = update.atlas_width.max(1);
            let target_h = update.atlas_height.max(1);
            if target_w != self.atlas_width || target_h != self.atlas_height {
                let new_tex = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("keel-glyph-atlas"),
                    size: wgpu::Extent3d {
                        width: target_w,
                        height: target_h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::R8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_DST
                        | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                });
                if !update.reset && target_w == self.atlas_width && target_h > self.atlas_height {
                    let mut encoder =
                        device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("keel-atlas-grow-copy"),
                        });
                    encoder.copy_texture_to_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &self.atlas_tex,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::TexelCopyTextureInfo {
                            texture: &new_tex,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::Extent3d {
                            width: self.atlas_width,
                            height: self.atlas_height,
                            depth_or_array_layers: 1,
                        },
                    );
                    queue.submit(Some(encoder.finish()));
                }
                self.atlas_tex = new_tex;
                self.atlas_width = target_w;
                self.atlas_height = target_h;
                rebind_glyph_bg = true;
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
                    bytes_per_row: Some(target_w),
                    rows_per_image: Some(update.height),
                },
                wgpu::Extent3d {
                    width: target_w,
                    height: update.height,
                    depth_or_array_layers: 1,
                },
            );
        }

        if let Some(ref color_upd) = update.color
            && color_upd.height > 0
            && !color_upd.pixels.is_empty()
        {
            let target_w = color_upd.atlas_width.max(1);
            let target_h = color_upd.atlas_height.max(1);
            if target_w != self.color_atlas_width || target_h != self.color_atlas_height {
                let new_tex = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("keel-color-glyph-atlas"),
                    size: wgpu::Extent3d {
                        width: target_w,
                        height: target_h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_DST
                        | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                });
                if !color_upd.reset
                    && target_w == self.color_atlas_width
                    && target_h > self.color_atlas_height
                {
                    let mut encoder =
                        device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("keel-color-atlas-grow-copy"),
                        });
                    encoder.copy_texture_to_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &self.color_atlas_tex,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::TexelCopyTextureInfo {
                            texture: &new_tex,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::Extent3d {
                            width: self.color_atlas_width,
                            height: self.color_atlas_height,
                            depth_or_array_layers: 1,
                        },
                    );
                    queue.submit(Some(encoder.finish()));
                }
                self.color_atlas_tex = new_tex;
                self.color_atlas_width = target_w;
                self.color_atlas_height = target_h;
                rebind_glyph_bg = true;
            }
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.color_atlas_tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: color_upd.y_offset,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &color_upd.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target_w * 4),
                    rows_per_image: Some(color_upd.height),
                },
                wgpu::Extent3d {
                    width: target_w,
                    height: color_upd.height,
                    depth_or_array_layers: 1,
                },
            );
        }

        if rebind_glyph_bg {
            self.glyph_bind_group = Self::create_glyph_bind_group(
                device,
                &self.glyph_bgl,
                &self.uniform_buf,
                &self.atlas_tex,
                &self.atlas_sampler,
                &self.layer_buf,
                &self.color_atlas_tex,
            );
        }
    }

    pub fn build_scene(&mut self, dom: &Dom, text: &TextContext, dpr: f32) -> DisplayList {
        self.scene_builder
            .get_or_insert_with(SceneBuilder::new)
            .build_scene(dom, text, dpr)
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
        if let Some(update) = self
            .scene_builder
            .as_mut()
            .and_then(SceneBuilder::take_atlas_update)
        {
            self.apply_atlas_update(device, queue, &update);
        }

        queue.write_buffer(
            &self.uniform_buf,
            0,
            bytemuck::bytes_of(&Uniforms {
                viewport: [width, height],
                atlas_size: [self.atlas_width as f32, self.atlas_height as f32],
                color_atlas_size: [
                    self.color_atlas_width as f32,
                    self.color_atlas_height as f32,
                ],
                _pad: [0.0, 0.0],
            }),
        );

        if !self.layers_overridden.replace(false) {
            let packed = pack_gpu_layers(&scene.layers);
            queue.write_buffer(&self.layer_buf, 0, bytemuck::cast_slice(&packed));
        }

        if !scene.gradients.is_empty() {
            if scene.gradients.len() > self.gradient_buf_cap {
                let new_cap = scene.gradients.len().next_power_of_two();
                let mut padded = vec![GpuGradient::ZERO; new_cap];
                padded[..scene.gradients.len()].copy_from_slice(&scene.gradients);
                self.gradient_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("keel-gradients"),
                    contents: bytemuck::cast_slice(&padded),
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                });
                self.gradient_buf_cap = new_cap;
                self.quad_bind_group = Self::create_quad_bind_group(
                    device,
                    &self.quad_bgl,
                    &self.uniform_buf,
                    &self.layer_buf,
                    &self.gradient_buf,
                );
            } else {
                queue.write_buffer(
                    &self.gradient_buf,
                    0,
                    bytemuck::cast_slice(&scene.gradients),
                );
            }
        }

        let has_quads = !scene.quads.is_empty();
        if has_quads {
            self.quad_vbuf
                .upload(device, queue, bytemuck::cast_slice(&scene.quads));
        }

        let has_glyphs = !scene.glyphs.is_empty();
        if has_glyphs {
            self.glyph_vbuf
                .upload(device, queue, bytemuck::cast_slice(&scene.glyphs));
        }

        let has_textured = !scene.textured_quads.is_empty();
        if has_textured {
            let _ = self.ensure_texture_pipeline(device);
            let mut instances = Vec::with_capacity(scene.textured_quads.len());
            for tq in &scene.textured_quads {
                instances.push(tq.instance);
                match &tq.source {
                    TextureSource::Bitmap {
                        key,
                        width,
                        height,
                        rgba,
                    } => {
                        self.ensure_cached_gpu_texture(device, queue, *key, *width, *height, rgba);
                    }
                    TextureSource::External(id) => {
                        self.ensure_external_texture_bind_group(device, *id);
                    }
                }
            }
            self.textured_vbuf
                .upload(device, queue, bytemuck::cast_slice(&instances));
        }

        let quad_buf = if has_quads { self.quad_vbuf.buffer() } else { None };
        let glyph_buf = if has_glyphs { self.glyph_vbuf.buffer() } else { None };
        let textured_buf = if has_textured { self.textured_vbuf.buffer() } else { None };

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

            #[derive(PartialEq, Eq, Clone, Copy)]
            enum TexKey {
                Bitmap(u64),
                External(u64),
            }

            for batch in &scene.batches {
                if batch.quad_end > batch.quad_start {
                    if let Some(qb) = quad_buf {
                        pass.set_pipeline(&self.quad_pipeline);
                        pass.set_bind_group(0, &self.quad_bind_group, &[]);
                        pass.set_vertex_buffer(0, qb.slice(..));
                        pass.draw(0..6, batch.quad_start..batch.quad_end);
                    }
                }
                if batch.textured_end > batch.textured_start {
                    if let (Some(tb), Some(tp)) = (textured_buf, self.texture_pipeline.as_ref()) {
                        pass.set_pipeline(&tp.pipeline);
                        pass.set_bind_group(0, &tp.common_bg, &[]);
                        pass.set_vertex_buffer(0, tb.slice(..));
                        let mut i = batch.textured_start;
                        while i < batch.textured_end {
                            let cur_key = match &scene.textured_quads[i as usize].source {
                                TextureSource::Bitmap { key, .. } => TexKey::Bitmap(*key),
                                TextureSource::External(id) => TexKey::External(*id),
                            };
                            let mut run_end = i + 1;
                            while run_end < batch.textured_end {
                                let next_key = match &scene.textured_quads[run_end as usize].source
                                {
                                    TextureSource::Bitmap { key, .. } => TexKey::Bitmap(*key),
                                    TextureSource::External(id) => TexKey::External(*id),
                                };
                                if next_key == cur_key {
                                    run_end += 1;
                                } else {
                                    break;
                                }
                            }
                            let bg = match cur_key {
                                TexKey::Bitmap(k) => self.gpu_textures.get(&k).map(|e| &e.bind_group),
                                TexKey::External(id) => self
                                    .external_textures
                                    .get(&id)
                                    .and_then(|e| e.bind_group.as_ref()),
                            };
                            if let Some(bg) = bg {
                                pass.set_bind_group(1, bg, &[]);
                                pass.draw(0..6, i..run_end);
                            }
                            i = run_end;
                        }
                    }
                }
                if batch.glyph_end > batch.glyph_start {
                    if let Some(gb) = glyph_buf {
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

    fn render_offscreen_readback(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: &SceneList,
        width: u32,
        height: u32,
        dpr: f32,
    ) -> Result<(u32, u32, u32, wgpu::Buffer), String> {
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

        Ok((phys_w, phys_h, bytes_per_row, buf))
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
        let (phys_w, phys_h, bytes_per_row, buf) =
            self.render_offscreen_readback(device, queue, scene, width, height, dpr)?;
        let slice = buf.slice(..);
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

    /// Renders `scene` offscreen and streams rows directly from the mapped GPU readback buffer
    /// into a PNG file without allocating a duplicate full-frame RGBA `Vec<u8>`.
    #[allow(clippy::too_many_arguments)]
    pub fn render_offscreen_png_with_dims(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: &SceneList,
        width: u32,
        height: u32,
        dpr: f32,
        path: &Path,
    ) -> Result<(u32, u32), String> {
        use std::io::Write as _;
        let (phys_w, phys_h, bytes_per_row, buf) =
            self.render_offscreen_readback(device, queue, scene, width, height, dpr)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), phys_w, phys_h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        let mut stream = writer.stream_writer().map_err(|e| e.to_string())?;

        let slice = buf.slice(..);
        let data = slice.get_mapped_range().map_err(|e| format!("{e:?}"))?;
        let is_bgra = matches!(
            self.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let row_bytes = (phys_w * 4) as usize;
        if is_bgra {
            let mut row_scratch = vec![0u8; row_bytes];
            for y in 0..phys_h {
                let row_start = (y * bytes_per_row) as usize;
                row_scratch.copy_from_slice(&data[row_start..row_start + row_bytes]);
                swizzle_bgra_to_rgba(&mut row_scratch);
                stream.write_all(&row_scratch).map_err(|e| e.to_string())?;
            }
        } else {
            for y in 0..phys_h {
                let row_start = (y * bytes_per_row) as usize;
                stream
                    .write_all(&data[row_start..row_start + row_bytes])
                    .map_err(|e| e.to_string())?;
            }
        }
        stream.finish().map_err(|e| e.to_string())?;
        drop(data);
        buf.unmap();
        Ok((phys_w, phys_h))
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
        let _ = self.render_offscreen_png_with_dims(device, queue, scene, width, height, dpr, path)?;
        Ok(())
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
            clip_radii: [0.0; 4],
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
            quads: vec![QuadInstance::solid(
                [10.0, 10.0, 80.0, 100.0],
                [1.0, 0.0, 0.0, 1.0],
                1,
            )],
            glyphs: Vec::new(),
            textured_quads: Vec::new(),
            gradients: Vec::new(),
            batches: vec![DrawBatch {
                quad_start: 0,
                quad_end: 1,
                glyph_start: 0,
                glyph_end: 0,
                textured_start: 0,
                textured_end: 0,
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

    fn style_and_layout(css: &str, build_dom: impl FnOnce(&mut Dom)) -> (Dom, TextContext) {
        let mut dom = Dom::new();
        build_dom(&mut dom);
        let mut styles = keel_style::StyleEngine::new(dom.shared_lock.clone(), 400.0, 300.0, 1.0);
        styles.add_author_stylesheet(css);
        styles.resolve(&mut dom);
        let mut text = TextContext::new();
        keel_layout::layout_document(&mut dom, &mut text, 400.0, 300.0);
        (dom, text)
    }

    #[test]
    fn gpu_struct_alignments_match_wgsl_layouts() {
        assert_eq!(std::mem::size_of::<QuadInstance>(), 96);
        assert_eq!(std::mem::size_of::<QuadInstance>() % 16, 0);
        assert_eq!(std::mem::size_of::<GpuGradient>(), 192);
        assert_eq!(std::mem::size_of::<GpuGradient>() % 16, 0);
        assert_eq!(std::mem::size_of::<GpuLayer>(), 64);
        assert_eq!(std::mem::size_of::<GpuLayer>() % 16, 0);
    }

    #[test]
    fn per_side_border_widths_and_colors_extract_and_render_accurately() {
        let css = r#"
            * { box-sizing: border-box; }
            body { margin: 0; background: #ffffff; }
            .single-left {
                width: 100px; height: 60px; background: #ffffff;
                border-radius: 8px; border-left: 4px solid #22c55e;
            }
            .four-sides {
                width: 80px; height: 80px; background: #ffffff;
                border-top: 4px solid #ff0000;
                border-right: 4px solid #00ff00;
                border-bottom: 4px solid #0000ff;
                border-left: 4px solid #ffff00;
            }
            .currentcolor {
                width: 60px; height: 40px; color: #ff00ff;
                border-bottom: 2px solid;
            }
        "#;
        let (dom, text) = style_and_layout(css, |dom| {
            let a = dom.create_element("div");
            dom.set_attribute(a, "class", "single-left");
            dom.append_child(dom.body_id, a);

            let b = dom.create_element("div");
            dom.set_attribute(b, "class", "four-sides");
            dom.append_child(dom.body_id, b);

            let c = dom.create_element("div");
            dom.set_attribute(c, "class", "currentcolor");
            dom.append_child(dom.body_id, c);
        });

        let mut builder = SceneBuilder::new();
        let scene = builder.build_scene(&dom, &text, 1.0);

        let single = scene
            .quads
            .iter()
            .find(|q| (q.bounds[2] - 100.0).abs() < 1.0 && (q.bounds[3] - 60.0).abs() < 1.0)
            .expect("single-left quad");
        assert_eq!(single.border_width, [0.0, 0.0, 0.0, 4.0]);
        assert_eq!(
            single.border_colors[3],
            pack_rgba8([0x22 as f32 / 255.0, 0xc5 as f32 / 255.0, 0x5e as f32 / 255.0, 1.0])
        );

        let four = scene
            .quads
            .iter()
            .find(|q| (q.bounds[2] - 80.0).abs() < 1.0 && (q.bounds[3] - 80.0).abs() < 1.0)
            .expect("four-sides quad");
        assert_eq!(four.border_width, [4.0, 4.0, 4.0, 4.0]);
        assert_eq!(four.border_colors[0], pack_rgba8([1.0, 0.0, 0.0, 1.0]));
        assert_eq!(four.border_colors[1], pack_rgba8([0.0, 1.0, 0.0, 1.0]));
        assert_eq!(four.border_colors[2], pack_rgba8([0.0, 0.0, 1.0, 1.0]));
        assert_eq!(four.border_colors[3], pack_rgba8([1.0, 1.0, 0.0, 1.0]));

        let cc = scene
            .quads
            .iter()
            .find(|q| (q.bounds[2] - 60.0).abs() < 1.0 && (q.bounds[3] - 40.0).abs() < 1.0)
            .expect("currentcolor border quad");
        assert_eq!(cc.border_width, [0.0, 0.0, 2.0, 0.0]);
        assert_eq!(cc.border_colors[2], pack_rgba8([1.0, 0.0, 1.0, 1.0]));

        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 400, 300, 1.0)
            .expect("render per-side borders");

        // .single-left at (0..100, 0..60): left edge green, right edge white (no phantom border!)
        let left_px = pixel_at(&rgba, w, 2, 30);
        assert!(left_px[1] > 180 && left_px[0] < 60, "expected green left border, got {left_px:?}");
        let right_px = pixel_at(&rgba, w, 98, 30);
        assert!(right_px[0] > 240 && right_px[1] > 240 && right_px[2] > 240, "expected white right edge, got {right_px:?}");

        // .four-sides at (0..80, 60..140): top=red, right=green, bottom=blue, left=yellow, center=white
        let fy = four.bounds[1].round() as u32;
        let top_px = pixel_at(&rgba, w, 40, fy + 1);
        assert!(top_px[0] > 240 && top_px[1] < 20 && top_px[2] < 20, "expected red top border, got {top_px:?}");
        let right_px = pixel_at(&rgba, w, 78, fy + 40);
        assert!(right_px[1] > 240 && right_px[0] < 20 && right_px[2] < 20, "expected green right border, got {right_px:?}");
        let bottom_px = pixel_at(&rgba, w, 40, fy + 78);
        assert!(bottom_px[2] > 240 && bottom_px[0] < 20 && bottom_px[1] < 20, "expected blue bottom border, got {bottom_px:?}");
        let left_px = pixel_at(&rgba, w, 1, fy + 40);
        assert!(left_px[0] > 240 && left_px[1] > 240 && left_px[2] < 20, "expected yellow left border, got {left_px:?}");
        let center_px = pixel_at(&rgba, w, 40, fy + 40);
        assert!(center_px[0] > 240 && center_px[1] > 240 && center_px[2] > 240, "expected white interior, got {center_px:?}");
    }

    #[test]
    fn linear_gradient_extraction_and_gpu_rendering() {
        let css = r#"
            body { margin: 0; }
            .hero {
                width: 200px; height: 200px;
                background: linear-gradient(135deg, #1e1b4b 0%, #4c1d95 50%, #be185d 100%);
            }
            .auto-stops {
                width: 100px; height: 40px;
                background: linear-gradient(to right, #ff0000, #00ff00, #0000ff);
            }
            .corner-dir {
                width: 100px; height: 50px;
                background: linear-gradient(to bottom right, #000000, #ffffff);
            }
        "#;
        let (dom, text) = style_and_layout(css, |dom| {
            for cls in ["hero", "auto-stops", "corner-dir"] {
                let d = dom.create_element("div");
                dom.set_attribute(d, "class", cls);
                dom.append_child(dom.body_id, d);
            }
        });

        let mut builder = SceneBuilder::new();
        let scene = builder.build_scene(&dom, &text, 1.0);
        assert_eq!(scene.gradients.len(), 3);

        // 1. hero 135deg 3-stop gradient
        let g_hero = scene.gradients[0];
        assert!((g_hero.params[0] - 135.0_f32.to_radians()).abs() < 1e-4);
        assert_eq!(g_hero.params[1] as u32, 3);
        assert!((g_hero.stop_position(0) - 0.0).abs() < 1e-4);
        assert!((g_hero.stop_position(1) - 0.5).abs() < 1e-4);
        assert!((g_hero.stop_position(2) - 1.0).abs() < 1e-4);

        // 2. to right auto-distributed stops (0.0, 0.5, 1.0)
        let g_auto = scene.gradients[1];
        assert!((g_auto.params[0] - std::f32::consts::FRAC_PI_2).abs() < 1e-4);
        assert_eq!(g_auto.params[1] as u32, 3);
        assert!((g_auto.stop_position(0) - 0.0).abs() < 1e-4);
        assert!((g_auto.stop_position(1) - 0.5).abs() < 1e-4);
        assert!((g_auto.stop_position(2) - 1.0).abs() < 1e-4);

        // 3. to bottom right on 100x50 box: magic corner angle atan2(50, -100)
        let g_corner = scene.gradients[2];
        let expected_corner_rad = 50.0_f32.atan2(-100.0);
        assert!((g_corner.params[0] - expected_corner_rad).abs() < 1e-4);

        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 400, 300, 1.0)
            .expect("render linear gradients");

        // Hero (0..200, 0..200): top-left ~#1e1b4b (30,27,75), center ~#4c1d95 (76,29,149), bottom-right ~#be185d (190,24,93)
        let tl = pixel_at(&rgba, w, 2, 2);
        assert!(
            (tl[0] as i32 - 30).abs() <= 10 && (tl[1] as i32 - 27).abs() <= 10 && (tl[2] as i32 - 75).abs() <= 10,
            "expected top-left #1e1b4b, got {tl:?}"
        );
        let mid = pixel_at(&rgba, w, 100, 100);
        assert!(
            (mid[0] as i32 - 76).abs() <= 8 && (mid[1] as i32 - 29).abs() <= 8 && (mid[2] as i32 - 149).abs() <= 8,
            "expected center #4c1d95, got {mid:?}"
        );
        let br = pixel_at(&rgba, w, 198, 198);
        assert!(
            (br[0] as i32 - 190).abs() <= 10 && (br[1] as i32 - 24).abs() <= 10 && (br[2] as i32 - 93).abs() <= 10,
            "expected bottom-right #be185d, got {br:?}"
        );
    }

    #[test]
    fn box_shadow_quad_emission_and_gpu_gaussian_rendering() {
        let css = r#"
            * { box-sizing: border-box; }
            body { margin: 0; background: #ffffff; }
            .card {
                position: absolute; left: 60px; top: 40px;
                width: 120px; height: 80px;
                background: #ffffff;
                border-radius: 12px;
                box-shadow: 0 0 0 2px #8b5cf6, 0 12px 24px rgba(0, 0, 0, 0.5), inset 0 2px 4px rgba(0, 0, 0, 0.4);
            }
        "#;
        let (dom, text) = style_and_layout(css, |dom| {
            let d = dom.create_element("div");
            dom.set_attribute(d, "class", "card");
            dom.append_child(dom.body_id, d);
        });

        let mut builder = SceneBuilder::new();
        let scene = builder.build_scene(&dom, &text, 1.0);

        let shadow_quads: Vec<&QuadInstance> = scene
            .quads
            .iter()
            .filter(|q| q.quad_kind() == QUAD_KIND_SHADOW)
            .collect();
        // Inset shadow is skipped -> exactly 2 outer shadow quads in reverse CSS order!
        assert_eq!(shadow_quads.len(), 2);
        // First emitted (furthest back) is the blurred shadow (blur=24px), second is crisp ring (blur=0px).
        assert!((shadow_quads[0].border_width[2] - 24.0).abs() < 0.01);
        assert!((shadow_quads[1].border_width[2] - 0.0).abs() < 0.01);
        // Both shadow quads must precede the card's own normal quad.
        let card_idx = scene
            .quads
            .iter()
            .position(|q| {
                q.quad_kind() == QUAD_KIND_NORMAL
                    && (q.bounds[0] - 60.0).abs() < 1.0
                    && (q.bounds[2] - 120.0).abs() < 1.0
            })
            .expect("card normal quad");
        let last_shadow_idx = scene
            .quads
            .iter()
            .rposition(|q| q.quad_kind() == QUAD_KIND_SHADOW)
            .unwrap();
        assert!(last_shadow_idx < card_idx);

        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 400, 300, 1.0)
            .expect("render box shadows");

        // Center of card (120, 80) is solid white (covers shadow interior).
        let center = pixel_at(&rgba, w, 120, 80);
        assert!(center[0] > 250 && center[1] > 250 && center[2] > 250, "expected white card center, got {center:?}");

        // 1px outside top edge (120, 39): crisp #8b5cf6 purple spread ring!
        let ring = pixel_at(&rgba, w, 120, 39);
        assert!(ring[2] > 200 && ring[0] > 100 && ring[1] < 130, "expected purple crisp spread shadow at (120,39), got {ring:?}");

        // Below card at (120, 132) (in the Gaussian blur zone): darker than white, lighter than pure black.
        let near_blur = pixel_at(&rgba, w, 120, 132);
        let far_blur = pixel_at(&rgba, w, 120, 148);
        assert!(
            near_blur[0] < 220 && near_blur[0] > 100,
            "expected smooth Gaussian drop shadow at (120,132), got {near_blur:?}"
        );
        assert!(
            far_blur[0] > near_blur[0],
            "expected shadow to fade monotonically with distance: near={near_blur:?} far={far_blur:?}"
        );
    }

    #[test]
    fn rounded_overflow_hidden_sdf_clip_on_gpu() {
        let css = r#"
            * { box-sizing: border-box; }
            body { margin: 0; background: #ffffff; }
            .clip-box {
                width: 100px; height: 100px;
                border-radius: 24px;
                border: 2px solid #000000;
                overflow: hidden;
                background: #ffffff;
            }
            .fill {
                width: 100px; height: 100px;
                background: #ff0000;
            }
        "#;
        let (dom, text) = style_and_layout(css, |dom| {
            let wrap = dom.create_element("div");
            dom.set_attribute(wrap, "class", "clip-box");
            let fill = dom.create_element("div");
            dom.set_attribute(fill, "class", "fill");
            let label = dom.create_text("CLIP");
            dom.append_child(fill, label);
            dom.append_child(wrap, fill);
            dom.append_child(dom.body_id, wrap);
        });

        let mut builder = SceneBuilder::new();
        let scene = builder.build_scene(&dom, &text, 1.0);
        // Layer 1 is the clipped container; its clip_radii must be inset by 2px border -> 22px!
        assert!(scene.layers.len() >= 2);
        assert_eq!(scene.layers[1].clip_radii, [22.0, 22.0, 22.0, 22.0]);
        assert!(!scene.glyphs.is_empty(), "expected glyphs inside rounded clip layer");
        assert!(scene.glyphs.iter().all(|g| g.layer_id == 1));

        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 400, 300, 1.0)
            .expect("render rounded overflow clip");

        // Center (50, 50) -> red child visible inside rounded clip
        let inside = pixel_at(&rgba, w, 50, 50);
        assert!(inside[0] > 240 && inside[1] < 20 && inside[2] < 20, "expected red inside clip, got {inside:?}");

        // Outer top-left corner (2, 2) -> OUTSIDE the r=24 rounded corner, must be white (NOT red)!
        let corner = pixel_at(&rgba, w, 2, 2);
        assert!(corner[0] > 240 && corner[1] > 240 && corner[2] > 240, "expected white clipped corner at (2,2), got {corner:?}");
    }

    #[test]
    fn text_decoration_underline_and_strikethrough_emission_and_inline_box_paint() {
        let css = r#"
            * { box-sizing: border-box; }
            body { margin: 0; background: #ffffff; }
            .para { width: 300px; height: 40px; }
            .mark { background: #fde047; }
        "#;
        let mut dom = Dom::new();
        let para = dom.create_element("p");
        dom.set_attribute(para, "class", "para");
        let mark = dom.create_element("span");
        dom.set_attribute(mark, "class", "mark");
        dom.append_child(para, mark);
        dom.append_child(dom.body_id, para);

        let mut styles = keel_style::StyleEngine::new(dom.shared_lock.clone(), 400.0, 300.0, 1.0);
        styles.add_author_stylesheet(css);
        styles.resolve(&mut dom);

        let mut text = TextContext::new();
        keel_layout::layout_document(&mut dom, &mut text, 400.0, 300.0);

        // Simulate ranged Parley layout on `para` with both underline and strikethrough spans,
        // and an inline `abs_rect` populated on `<span class="mark">`.
        dom.node_mut(mark).unwrap().abs_rect = Rect {
            x: 10.0,
            y: 4.0,
            width: 80.0,
            height: 20.0,
        };
        let mut builder_p = text
            .layout_cx
            .ranged_builder(&mut text.font_cx, "Link Done", 1.0, true);
        builder_p.push_default(parley::StyleProperty::FontSize(16.0));
        builder_p.push_default(parley::StyleProperty::Brush([0, 0, 0, 255]));
        builder_p.push(parley::StyleProperty::Underline(true), 0..4);
        builder_p.push(
            parley::StyleProperty::UnderlineBrush(Some([37, 99, 235, 255])),
            0..4,
        );
        builder_p.push(parley::StyleProperty::Strikethrough(true), 5..9);
        builder_p.push(
            parley::StyleProperty::StrikethroughBrush(Some([156, 163, 175, 255])),
            5..9,
        );
        let mut layout = builder_p.build("Link Done");
        layout.break_all_lines(Some(300.0));
        let baseline = layout
            .lines()
            .next()
            .and_then(|l| {
                l.items().find_map(|it| match it {
                    PositionedLayoutItem::GlyphRun(gr) => Some(gr.baseline()),
                    _ => None,
                })
            })
            .expect("baseline from shaped layout");
        text.layouts.insert(para, layout);

        let mut sb = SceneBuilder::new();
        let scene = sb.build_scene(&dom, &text, 1.0);

        // Inline `<span class="mark">` yellow background quad must be emitted!
        let mark_idx = scene
            .quads
            .iter()
            .position(|q| (q.bounds[0] - 10.0).abs() < 0.1 && (q.bounds[2] - 80.0).abs() < 0.1)
            .expect("inline mark background quad");
        assert!(scene.quads[mark_idx].bg_color[0] > 0.95 && scene.quads[mark_idx].bg_color[1] > 0.8);

        // Blue underline quad (y > baseline) and gray strikethrough quad (y < baseline) must be emitted AFTER mark!
        let underline_idx = scene
            .quads
            .iter()
            .position(|q| q.bg_color[2] > 0.9 && q.bg_color[0] < 0.2 && q.bounds[3] <= 3.0)
            .expect("blue underline decoration quad");
        let strike_idx = scene
            .quads
            .iter()
            .position(|q| {
                (q.bg_color[0] - 156.0 / 255.0).abs() < 0.02
                    && (q.bg_color[1] - 163.0 / 255.0).abs() < 0.02
                    && q.bounds[3] <= 3.0
            })
            .expect("gray strikethrough decoration quad");

        let origin_y = dom.node(para).unwrap().abs_rect.y;
        let abs_baseline = origin_y + baseline;
        assert!(mark_idx < underline_idx && mark_idx < strike_idx);
        assert!(scene.quads[underline_idx].bounds[1] > abs_baseline - 0.5);
        assert!(scene.quads[strike_idx].bounds[1] < abs_baseline);
        assert!(scene.quads[underline_idx].bounds[2] > 10.0);
        assert!(scene.quads[strike_idx].bounds[2] > 10.0);
        assert!(!scene.glyphs.is_empty());
        // Single DrawBatch — zero extra draw calls!
        assert_eq!(scene.batches.len(), 1);
    }

    #[test]
    fn canvas_clear_color_propagates_from_body_when_html_is_transparent() {
        let mut dom = Dom::new();
        let mut style = keel_style::StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            body { margin: 0; background: #f8fafc; }
            .card { margin: 32px auto; width: 320px; height: 120px; background: #ffffff; }
            "#,
        );
        let card = dom.create_element("div");
        dom.set_attribute(card, "class", "card");
        dom.append_child(dom.body_id, card);
        style.resolve(&mut dom);
        let mut text = TextContext::new();
        keel_layout::layout_document(&mut dom, &mut text, 800.0, 600.0);

        let mut sb = SceneBuilder::new();
        let scene = sb.build_scene(&dom, &text, 1.0);

        // `clear_color` must match `#f8fafc` (body background propagated to canvas), and `<html>`
        // must not emit an opaque white quad covering collapsed top margins.
        assert!((scene.clear_color[0] - 0xf8 as f64 / 255.0).abs() < 0.01);
        assert!((scene.clear_color[1] - 0xfa as f64 / 255.0).abs() < 0.01);
        assert!((scene.clear_color[2] - 0xfc as f64 / 255.0).abs() < 0.01);
        let html_white_quad = scene.quads.iter().any(|q| {
            q.bounds[0] == 0.0
                && q.bounds[1] == 0.0
                && q.bounds[2] >= 799.0
                && q.bg_color[0] > 0.99
                && q.bg_color[1] > 0.99
                && q.bg_color[2] > 0.99
        });
        assert!(
            !html_white_quad,
            "transparent <html> must not paint an opaque white quad over canvas clear_color"
        );
    }

    #[test]
    fn gpu_outer_shadow_masking_inset_shadow_outline_radial_gradient_and_2d_transforms() {
        let css = r#"
            * { box-sizing: border-box; }
            body { margin: 0; background: #ffffff; }
            .trans-shadow {
                position: absolute; left: 20px; top: 20px;
                width: 80px; height: 40px;
                background: transparent;
                box-shadow: 0 0 0 4px #cf7d7d;
            }
            .inset-box {
                position: absolute; left: 130px; top: 20px;
                width: 80px; height: 50px;
                background: #ffffff;
                box-shadow: inset 0 8px 0 0 #ff0000;
            }
            .outlined {
                position: absolute; left: 250px; top: 20px;
                width: 60px; height: 40px;
                background: #ffffff;
                outline: 4px solid #2563eb;
                outline-offset: 4px;
            }
            .radial {
                position: absolute; left: 20px; top: 100px;
                width: 100px; height: 100px;
                background: radial-gradient(circle at center, #ff0000 0%, #0000ff 100%);
            }
            .rot90 {
                position: absolute; left: 160px; top: 140px;
                width: 80px; height: 20px;
                background: #ff0000;
                transform: rotate(90deg);
            }
            .scaled {
                position: absolute; left: 290px; top: 130px;
                width: 40px; height: 40px;
                background: #00cc00;
                transform: scale(2);
            }
            .chk-checked { position: absolute; left: 20px; top: 230px; width: 20px; height: 20px; margin: 0; }
            .chk-unchecked { position: absolute; left: 50px; top: 230px; width: 20px; height: 20px; margin: 0; }
            .rad-checked { position: absolute; left: 80px; top: 230px; width: 20px; height: 20px; margin: 0; }
            .pseudo-el { position: absolute; left: 120px; top: 220px; width: 100px; height: 30px; }
            .pseudo-el::after { content: "SCORE"; position: absolute; top: 4px; left: 0; width: 100%; color: #000000; font-size: 14px; }
        "#;

        let (dom, text) = style_and_layout(css, |dom| {
            for cls in ["trans-shadow", "inset-box", "outlined", "radial", "rot90", "scaled", "pseudo-el"] {
                let d = dom.create_element("div");
                dom.set_attribute(d, "class", cls);
                dom.append_child(dom.body_id, d);
            }
            let c1 = dom.create_element("input");
            dom.set_attribute(c1, "type", "checkbox");
            dom.set_attribute(c1, "checked", "");
            dom.set_attribute(c1, "class", "chk-checked");
            dom.append_child(dom.body_id, c1);

            let c2 = dom.create_element("input");
            dom.set_attribute(c2, "type", "checkbox");
            dom.set_attribute(c2, "class", "chk-unchecked");
            dom.append_child(dom.body_id, c2);

            let r1 = dom.create_element("input");
            dom.set_attribute(r1, "type", "radio");
            dom.set_attribute(r1, "checked", "");
            dom.set_attribute(r1, "class", "rad-checked");
            dom.append_child(dom.body_id, r1);
        });

        let mut builder = SceneBuilder::new();
        let scene = builder.build_scene(&dom, &text, 1.0);

        // Verify inset shadow quad, radial gradient, checkmark quad, and ::after glyphs emitted.
        assert!(scene.quads.iter().any(|q| q.quad_kind() == QUAD_KIND_INSET_SHADOW));
        assert!(scene.quads.iter().any(|q| q.quad_kind() == QUAD_KIND_CHECKMARK));
        assert!(scene.gradients.iter().any(|g| g.is_radial()));
        assert!(!scene.glyphs.is_empty(), "::after SCORE must emit text glyphs");

        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 400, 300, 1.0)
            .expect("render wave 1b gpu features");

        // 1. Transparent box with outer shadow: interior (60, 40) MUST stay pure white, outside (60, 18) MUST be #cf7d7d!
        let ts_center = pixel_at(&rgba, w, 60, 40);
        assert!(
            ts_center[0] > 250 && ts_center[1] > 250 && ts_center[2] > 250,
            "outer shadow must not bleed inside transparent box, got {ts_center:?}"
        );
        let ts_ring = pixel_at(&rgba, w, 60, 18);
        assert!(
            ts_ring[0] > 180 && ts_ring[1] < 150 && ts_ring[2] < 150,
            "expected #cf7d7d shadow ring outside transparent box, got {ts_ring:?}"
        );

        // 2. Inset shadow on white box (130..210, 20..70): top interior (170, 24) is red, center (170, 50) is white, above (170, 17) is white!
        let inset_top = pixel_at(&rgba, w, 170, 24);
        assert!(inset_top[0] > 240 && inset_top[1] < 20 && inset_top[2] < 20, "expected red inset shadow, got {inset_top:?}");
        let inset_mid = pixel_at(&rgba, w, 170, 50);
        assert!(inset_mid[0] > 245 && inset_mid[1] > 245 && inset_mid[2] > 245, "expected white center inside inset box, got {inset_mid:?}");
        let inset_out = pixel_at(&rgba, w, 170, 17);
        assert!(inset_out[0] > 245 && inset_out[1] > 245 && inset_out[2] > 245, "inset shadow must not leak outside box, got {inset_out:?}");

        // 3. CSS outline (4px solid #2563eb, outline-offset: 4px) around (250..310, 20..60):
        // Gap at y=18 is white, outline ring at y=14 is #2563eb blue!
        let ol_gap = pixel_at(&rgba, w, 280, 18);
        assert!(ol_gap[0] > 245 && ol_gap[1] > 245 && ol_gap[2] > 245, "expected white outline-offset gap, got {ol_gap:?}");
        let ol_ring = pixel_at(&rgba, w, 280, 14);
        assert!(ol_ring[2] > 200 && ol_ring[0] < 60, "expected blue outline ring, got {ol_ring:?}");

        // 4. Radial gradient at (20..120, 100..200): center (70, 150) red, corner (22, 102) blue!
        let rad_center = pixel_at(&rgba, w, 70, 150);
        assert!(rad_center[0] > 240 && rad_center[2] < 20, "expected red radial center, got {rad_center:?}");
        let rad_edge = pixel_at(&rgba, w, 22, 102);
        assert!(rad_edge[2] > 240 && rad_edge[0] < 20, "expected blue radial edge, got {rad_edge:?}");

        // 5. 2D transform: rotate(90deg) on 80x20 bar centered at (200, 150) -> vertical 20x80 bar (190..210, 110..190)!
        let rot_top = pixel_at(&rgba, w, 200, 120);
        assert!(rot_top[0] > 240 && rot_top[1] < 20, "expected red rotated pixel at (200,120), got {rot_top:?}");
        let rot_old_left = pixel_at(&rgba, w, 170, 150);
        assert!(rot_old_left[0] > 245 && rot_old_left[1] > 245 && rot_old_left[2] > 245, "unrotated area (170,150) must be white, got {rot_old_left:?}");

        // 6. 2D transform: scale(2) on 40x40 green box at (290..330, 130..170) centered at (310, 150) -> expands to (270..350, 110..190)!
        let sc_ext = pixel_at(&rgba, w, 275, 150);
        assert!(sc_ext[1] > 180 && sc_ext[0] < 20, "expected green scaled pixel at (275,150), got {sc_ext:?}");

        // 7. Native checked checkbox (20..40, 230..250) has blue fill & white checkmark pixels; unchecked (50..70, 230..250) has white center!
        let chk_corner = pixel_at(&rgba, w, 23, 233);
        assert!(chk_corner[2] > 200 && chk_corner[0] < 60, "expected blue accent fill on checked checkbox, got {chk_corner:?}");
        let mut saw_white_tick = false;
        for py in 234..247 {
            for px in 24..37 {
                let p = pixel_at(&rgba, w, px, py);
                if p[0] > 220 && p[1] > 220 && p[2] > 220 {
                    saw_white_tick = true;
                }
            }
        }
        assert!(saw_white_tick, "checked checkbox must render bright white checkmark pixels");
        let unchk_center = pixel_at(&rgba, w, 60, 240);
        assert!(unchk_center[0] > 245 && unchk_center[1] > 245 && unchk_center[2] > 245, "unchecked checkbox center must be white, got {unchk_center:?}");

        // 8. Native checked radio (80..100, 230..250): center (90, 240) white dot, ring (83, 240) blue!
        let rad_dot = pixel_at(&rgba, w, 90, 240);
        assert!(rad_dot[0] > 240 && rad_dot[1] > 240 && rad_dot[2] > 240, "checked radio center must be white dot, got {rad_dot:?}");
        let rad_ring = pixel_at(&rgba, w, 83, 240);
        assert!(rad_ring[2] > 200 && rad_ring[0] < 60, "checked radio ring must be blue, got {rad_ring:?}");
    }

    fn make_two_tone_png_data_uri(width: u32, height: u32, left: [u8; 4], right: [u8; 4]) -> String {
        use base64::Engine as _;
        let mut img = image::RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let c = if x < width / 2 { left } else { right };
                img.put_pixel(x, y, image::Rgba(c));
            }
        }
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        format!("data:image/png;base64,{b64}")
    }

    #[test]
    fn gpu_img_object_fit_cover_contain_and_rounded_avatar_clip() {
        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };

        // 100x50 PNG: left half red, right half blue.
        let png_uri = make_two_tone_png_data_uri(100, 50, [255, 0, 0, 255], [0, 0, 255, 255]);
        let css = r#"
            body { margin: 0; background: #ffffff; }
            .cover-avatar {
                position: absolute;
                left: 10px; top: 10px;
                width: 60px; height: 60px;
                object-fit: cover;
                border-radius: 50%;
            }
            .contain-box {
                position: absolute;
                left: 90px; top: 10px;
                width: 60px; height: 60px;
                object-fit: contain;
            }
            .natural-img {
                position: absolute;
                left: 10px; top: 90px;
            }
            .overlay-badge {
                position: absolute;
                left: 25px; top: 25px;
                width: 30px; height: 30px;
                background: #16a34a;
                z-index: 10;
            }
        "#;

        let mut img_nat_id = 0;
        let (dom, text) = style_and_layout(css, |dom| {
            let cover = dom.create_element("img");
            dom.set_attribute(cover, "class", "cover-avatar");
            dom.set_attribute(cover, "src", &png_uri);
            dom.append_child(dom.body_id, cover);

            let contain = dom.create_element("img");
            dom.set_attribute(contain, "class", "contain-box");
            dom.set_attribute(contain, "src", &png_uri);
            dom.append_child(dom.body_id, contain);

            let nat = dom.create_element("img");
            dom.set_attribute(nat, "class", "natural-img");
            dom.set_attribute(nat, "src", &png_uri);
            dom.append_child(dom.body_id, nat);
            img_nat_id = nat;

            // Z-index overlay on top of the cover avatar center
            let badge = dom.create_element("div");
            dom.set_attribute(badge, "class", "overlay-badge");
            dom.append_child(dom.body_id, badge);
        });

        // Verify natural intrinsic sizing from PNG header
        assert_eq!(dom.node(img_nat_id).unwrap().abs_rect.width, 100.0);
        assert_eq!(dom.node(img_nat_id).unwrap().abs_rect.height, 50.0);

        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let scene = renderer.build_scene(&dom, &text, 1.0);
        assert_eq!(scene.textured_quads.len(), 3);

        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 200, 160, 1.0)
            .expect("render img scene");

        // All 3 <img> elements share the exact same data URI -> uploaded ONCE to GPU cache!
        assert_eq!(renderer.cached_texture_count(), 1);
        // Re-rendering the same scene reuses the GPU texture without growing cache.
        let _ = renderer
            .capture_rgba(&device, &queue, &scene, 200, 160, 1.0)
            .expect("re-render img scene");
        assert_eq!(renderer.cached_texture_count(), 1);

        // 1. Rounded avatar (10..70, 10..70):
        // Corner (12, 12) is outside the 30px circle -> MUST be clipped to white!
        let corner = pixel_at(&rgba, w, 12, 12);
        assert!(
            corner[0] > 245 && corner[1] > 245 && corner[2] > 245,
            "rounded avatar corner must be clipped to white, got {corner:?}"
        );
        // Inside left circle (20, 40) -> red from cover-cropped left half!
        let left_px = pixel_at(&rgba, w, 20, 40);
        assert!(
            left_px[0] > 230 && left_px[1] < 20 && left_px[2] < 20,
            "expected red on left of cover avatar, got {left_px:?}"
        );
        // Inside right circle (60, 40) -> blue from cover-cropped right half!
        let right_px = pixel_at(&rgba, w, 60, 40);
        assert!(
            right_px[2] > 230 && right_px[0] < 20 && right_px[1] < 20,
            "expected blue on right of cover avatar, got {right_px:?}"
        );
        // Overlay badge at (40, 40) (z-index: 10) MUST stack ABOVE the image -> green!
        let overlay_px = pixel_at(&rgba, w, 40, 40);
        assert!(
            overlay_px[1] > 140 && overlay_px[0] < 40,
            "z-index overlay div must paint above <img>, got {overlay_px:?}"
        );

        // 2. object-fit: contain (90..150, 10..70) for 100x50 image -> 60x30 strip at y=25..55!
        // Top letterbox (120, 15) MUST stay white!
        let letterbox_top = pixel_at(&rgba, w, 120, 15);
        assert!(
            letterbox_top[0] > 245 && letterbox_top[1] > 245 && letterbox_top[2] > 245,
            "contain top letterbox must stay white, got {letterbox_top:?}"
        );
        // Middle-left (105, 40) -> red; middle-right (135, 40) -> blue!
        let contain_l = pixel_at(&rgba, w, 105, 40);
        assert!(
            contain_l[0] > 230 && contain_l[2] < 20,
            "expected red in left half of contain image, got {contain_l:?}"
        );
        let contain_r = pixel_at(&rgba, w, 135, 40);
        assert!(
            contain_r[2] > 230 && contain_r[0] < 20,
            "expected blue in right half of contain image, got {contain_r:?}"
        );
    }

    #[test]
    fn gpu_inline_svg_lucide_current_color_and_recharts_text_no_html_leak() {
        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };

        let css = r#"
            body { margin: 0; background: #ffffff; }
            .icon {
                position: absolute;
                left: 10px; top: 10px;
                color: #2563eb;
            }
            .chart {
                position: absolute;
                left: 10px; top: 50px;
            }
        "#;

        let (dom, text) = style_and_layout(css, |dom| {
            // Lucide-style 24x24 icon using `stroke="currentColor"` and camelCase attrs
            let icon = dom.create_element_ns("svg", true);
            dom.set_attribute(icon, "class", "icon");
            dom.set_attribute(icon, "width", "24");
            dom.set_attribute(icon, "height", "24");
            dom.set_attribute(icon, "viewBox", "0 0 24 24");
            dom.set_attribute(icon, "fill", "none");
            let path = dom.create_element_ns("path", true);
            dom.set_attribute(path, "d", "M 2 12 L 22 12");
            dom.set_attribute(path, "stroke", "currentColor");
            dom.set_attribute(path, "strokeWidth", "6");
            dom.set_attribute(path, "strokeLinecap", "round");
            dom.append_child(icon, path);
            dom.append_child(dom.body_id, icon);

            // Recharts-style chart with colored <rect> bar AND <text> axis label
            let chart = dom.create_element_ns("svg", true);
            dom.set_attribute(chart, "class", "chart");
            dom.set_attribute(chart, "width", "200");
            dom.set_attribute(chart, "height", "80");
            dom.set_attribute(chart, "viewBox", "0 0 200 80");

            let bar = dom.create_element_ns("rect", true);
            dom.set_attribute(bar, "x", "10");
            dom.set_attribute(bar, "y", "10");
            dom.set_attribute(bar, "width", "40");
            dom.set_attribute(bar, "height", "50");
            dom.set_attribute(bar, "fill", "#16a34a");
            dom.append_child(chart, bar);

            let label = dom.create_element_ns("text", true);
            dom.set_attribute(label, "x", "70");
            dom.set_attribute(label, "y", "48");
            dom.set_attribute(label, "fontSize", "28");
            dom.set_attribute(label, "fontWeight", "700");
            dom.set_attribute(label, "fill", "#111827");
            let t = dom.create_text("REV");
            dom.append_child(label, t);
            dom.append_child(chart, label);

            dom.append_child(dom.body_id, chart);
        });

        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let scene = renderer.build_scene(&dom, &text, 1.0);

        // CRITICAL: `<svg><text>` must NEVER leak raw HTML text runs into `scene.glyphs`!
        assert!(
            scene.glyphs.is_empty(),
            "inline <svg><text> must be rendered by resvg, not leaked as HTML glyphs"
        );
        assert_eq!(scene.textured_quads.len(), 2);

        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 240, 150, 1.0)
            .expect("render inline svg scene");

        // 1. Lucide icon stroke at (10+12, 10+12) = (22, 22) must be #2563eb blue!
        let stroke_px = pixel_at(&rgba, w, 22, 22);
        assert!(
            stroke_px[2] > 200 && stroke_px[0] < 60,
            "expected #2563eb currentColor SVG stroke at (22,22), got {stroke_px:?}"
        );

        // 2. Recharts bar at (10+30, 50+35) = (40, 85) must be #16a34a green!
        let bar_px = pixel_at(&rgba, w, 40, 85);
        assert!(
            bar_px[1] > 140 && bar_px[0] < 40,
            "expected green Recharts <rect> bar at (40,85), got {bar_px:?}"
        );

        // 3. Recharts <text> "REV" around x=80..150, y=70..105 must render dark text pixels!
        let mut dark_text_pixels = 0usize;
        for py in 68..106 {
            for px in 75..160 {
                let p = pixel_at(&rgba, w, px, py);
                if p[0] < 80 && p[1] < 80 && p[2] < 80 {
                    dark_text_pixels += 1;
                }
            }
        }
        assert!(
            dark_text_pixels > 40,
            "expected crisp resvg <svg><text> pixels for 'REV', found only {dark_text_pixels}"
        );
    }

    #[test]
    fn gpu_css_background_image_svg_data_uri() {
        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };

        let css = r#"
            body { margin: 0; background: #ffffff; }
            .check-icon {
                position: absolute;
                left: 20px; top: 20px;
                width: 40px; height: 40px;
                background-image: url("data:image/svg+xml,%3Csvg%20xmlns%3D%22http%3A//www.w3.org/2000/svg%22%20width%3D%2240%22%20height%3D%2240%22%3E%3Ccircle%20cx%3D%2220%22%20cy%3D%2220%22%20r%3D%2218%22%20fill%3D%22%23dc2626%22/%3E%3C/svg%3E");
                background-position: center center;
            }
        "#;

        let (dom, text) = style_and_layout(css, |dom| {
            let el = dom.create_element("div");
            dom.set_attribute(el, "class", "check-icon");
            dom.append_child(dom.body_id, el);
        });

        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let scene = renderer.build_scene(&dom, &text, 1.0);
        assert_eq!(scene.textured_quads.len(), 1);

        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 100, 100, 1.0)
            .expect("render css background-image svg");

        // Center of circle at (40, 40) must be #dc2626 red; outside at (5, 5) stays white!
        let center = pixel_at(&rgba, w, 40, 40);
        assert!(
            center[0] > 200 && center[1] < 60 && center[2] < 60,
            "expected red SVG background-image circle at (40,40), got {center:?}"
        );
        let outside = pixel_at(&rgba, w, 5, 5);
        assert!(
            outside[0] > 245 && outside[1] > 245 && outside[2] > 245,
            "outside background-image box must remain white, got {outside:?}"
        );
    }

    #[test]
    fn gpu_canvas_bitmap_and_external_texture_compositing_with_rounded_clip_and_opacity() {
        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };

        let css = r#"
            body { margin: 0; background: #ffffff; }
            .c2d {
                position: absolute;
                left: 10px; top: 10px;
                width: 60px; height: 60px;
                border-radius: 50%;
                opacity: 0.5;
            }
            .wgpu-canvas {
                position: absolute;
                left: 90px; top: 10px;
                width: 60px; height: 60px;
                border-radius: 50%;
            }
        "#;

        let mut c2d_id = 0;
        let mut wgpu_id = 0;
        let (mut dom, text) = style_and_layout(css, |dom| {
            let c1 = dom.create_element("canvas");
            dom.set_attribute(c1, "class", "c2d");
            dom.set_attribute(c1, "width", "60");
            dom.set_attribute(c1, "height", "60");
            dom.append_child(dom.body_id, c1);
            c2d_id = c1;

            let c2 = dom.create_element("canvas");
            dom.set_attribute(c2, "class", "wgpu-canvas");
            dom.set_attribute(c2, "width", "60");
            dom.set_attribute(c2, "height", "60");
            dom.append_child(dom.body_id, c2);
            wgpu_id = c2;
        });

        // Populate Canvas 2D CPU SurfaceBitmap with solid red RGBA8
        let mut red_pixels = Vec::with_capacity(60 * 60 * 4);
        for _ in 0..(60 * 60) {
            red_pixels.extend_from_slice(&[255, 0, 0, 255]);
        }
        dom.surfaces.set_canvas_bitmap(
            c2d_id,
            keel_dom::SurfaceBitmap::new(60, 60, Arc::from(red_pixels.into_boxed_slice()), 1),
        );

        // Populate WebGPU external GPU texture handle (zero-copy TextureView!)
        const EXT_HANDLE: u64 = 777;
        dom.surfaces.set_external_texture(wgpu_id, EXT_HANDLE);

        let ext_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("test-webgpu-canvas"),
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let mut green_pixels = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..(4 * 4) {
            green_pixels.extend_from_slice(&[0, 220, 0, 255]);
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &ext_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &green_pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(16),
                rows_per_image: Some(4),
            },
            wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
        );
        let ext_view = ext_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        renderer.register_external_texture(EXT_HANDLE, ext_view);

        let scene = renderer.build_scene(&dom, &text, 1.0);
        assert_eq!(scene.textured_quads.len(), 2);

        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 180, 90, 1.0)
            .expect("render canvas surfaces");

        // 1. Canvas 2D bitmap at (40, 40): 50% opacity red over white -> ~(255, 128, 128)!
        let c2d_center = pixel_at(&rgba, w, 40, 40);
        assert!(
            c2d_center[0] > 245 && (110..=145).contains(&c2d_center[1]) && (110..=145).contains(&c2d_center[2]),
            "expected 50% opacity red canvas bitmap over white at (40,40), got {c2d_center:?}"
        );
        // Rounded corner outside circle (12, 12) must remain white!
        let c2d_corner = pixel_at(&rgba, w, 12, 12);
        assert!(
            c2d_corner[0] > 245 && c2d_corner[1] > 245 && c2d_corner[2] > 245,
            "rounded canvas 2d corner must be clipped to white, got {c2d_corner:?}"
        );

        // 2. External WebGPU texture at (120, 40): solid green ~(0, 220, 0)!
        let ext_center = pixel_at(&rgba, w, 120, 40);
        assert!(
            ext_center[1] > 200 && ext_center[0] < 20 && ext_center[2] < 20,
            "expected green external GPU texture at (120,40), got {ext_center:?}"
        );
        // Rounded corner outside circle (92, 12) must remain white!
        let ext_corner = pixel_at(&rgba, w, 92, 12);
        assert!(
            ext_corner[0] > 245 && ext_corner[1] > 245 && ext_corner[2] > 245,
            "rounded external canvas corner must be clipped to white, got {ext_corner:?}"
        );

        // Verify unregister_external_texture cleans up cleanly
        assert!(renderer.unregister_external_texture(EXT_HANDLE));
        assert!(!renderer.unregister_external_texture(EXT_HANDLE));
    }

    #[test]
    fn standard_quad_glyph_scene_stays_single_draw_batch() {
        let css = r#"
            body { margin: 0; background: #ffffff; }
            .card { width: 200px; padding: 12px; background: #f1f5f9; border-radius: 8px; }
        "#;
        let (dom, text) = style_and_layout(css, |dom| {
            let card = dom.create_element("div");
            dom.set_attribute(card, "class", "card");
            let t = dom.create_text("Hello Keel");
            dom.append_child(card, t);
            dom.append_child(dom.body_id, card);
        });
        let mut sb = SceneBuilder::new();
        let scene = sb.build_scene(&dom, &text, 1.0);
        assert!(scene.textured_quads.is_empty());
        assert_eq!(scene.batches.len(), 1, "standard quad+glyph scene must stay at 1 DrawBatch (2 draw calls)");
    }

    #[test]
    fn glyph_atlas_starts_compact_and_grows_vertically_preserving_uvs() {
        let mut atlas = GlyphAtlas::new();
        assert_eq!(atlas.height, ATLAS_INITIAL_HEIGHT);
        assert_eq!(atlas.pixels.len(), (ATLAS_WIDTH * ATLAS_INITIAL_HEIGHT) as usize);

        let mut text = TextContext::new();
        let layout = text.shape_text("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789", 48.0, 700.0, 56.0, [0, 0, 0, 255], None);
        let mut first_uv = None;
        for line in layout.lines() {
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(gr) = item {
                    let run = gr.run();
                    let font = run.font();
                    let coords: Vec<i16> = run.normalized_coords().iter().map(|c| c.to_bits()).collect();
                    // Rasterize across multiple sizes to force vertical growth beyond 256px.
                    for &sz in &[48.0f32, 64.0, 80.0, 96.0] {
                        for glyph in gr.glyphs() {
                            if let Some(cached) = atlas.get_or_rasterize(
                                font.data.as_ref(),
                                font.data.id(),
                                font.index,
                                glyph.id as u16,
                                sz,
                                2.0,
                                &coords,
                            ) {
                                if first_uv.is_none() && cached.width > 0.0 {
                                    first_uv = Some((font.data.id(), font.index, glyph.id as u16, sz, hash_normalized_coords(&coords), cached.uv));
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            atlas.height > ATLAS_INITIAL_HEIGHT,
            "expected atlas height to grow vertically beyond {ATLAS_INITIAL_HEIGHT}, got {}",
            atlas.height
        );
        let upd = atlas.take_update().expect("atlas update after rasterization");
        assert_eq!(upd.atlas_width, ATLAS_WIDTH);
        assert_eq!(upd.atlas_height, atlas.height);
        assert!(!upd.reset, "vertical growth must not reset existing glyphs");

        // Verify the very first glyph's cached texel UV remained identical after vertical growth.
        if let Some((blob_id, font_idx, gid, sz, coords_hash, orig_uv)) = first_uv {
            let key = GlyphKey {
                font_blob_id: blob_id,
                font_index: font_idx,
                glyph_id: gid,
                size_q4: (sz * 2.0 * 16.0).round() as u32,
                coords_hash,
            };
            let now = atlas.cache.get(&key).expect("original glyph must remain cached after vertical growth");
            assert_eq!(now.uv, orig_uv);
        }

        // Also verify GpuRenderer lazily defers SceneBuilder and TexturePipeline on init.
        if let Some((device, _queue)) = try_create_headless_gpu() {
            let renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
            assert!(renderer.scene_builder.is_none(), "GpuRenderer must not eagerly allocate 4MB SceneBuilder");
            assert!(renderer.texture_pipeline.is_none(), "GpuRenderer must lazily compile texture_pipeline");
            assert_eq!(renderer.atlas_width, ATLAS_WIDTH);
            assert_eq!(renderer.atlas_height, ATLAS_INITIAL_HEIGHT);
            assert_eq!(renderer.color_atlas_width, 1);
            assert_eq!(renderer.color_atlas_height, 1);
        }
    }

    #[test]
    fn inline_svg_stylesheet_ring_var_and_calc_renders_transparent_center() {
        // Covers `gagyeboo-platform` BudgetRing: external CSS `fill: none; stroke: var(--accent);
        // stroke-width: 8; stroke-dasharray: calc(var(--progress) * 1) 100` must produce a colored
        // ring with a transparent center (never falling back to solid black fill).
        let css = r#"
            :root { --accent: #2563eb; --track: #e2e8f0; }
            body { margin: 0; background: #ffffff; }
            .ring-svg {
                position: absolute;
                left: 10px;
                top: 10px;
                width: 120px;
                height: 120px;
                transform: rotate(-90deg);
            }
            .ring-track, .ring-value {
                fill: none;
                stroke-width: 8;
            }
            .ring-track {
                stroke: var(--track);
            }
            .ring-value {
                stroke: var(--accent);
                stroke-linecap: round;
                stroke-dasharray: calc(var(--progress) * 1) 100;
            }
        "#;

        let (dom, text) = style_and_layout(css, |dom| {
            let wrap = dom.create_element("div");
            dom.set_attribute(wrap, "style", "--progress: 60;");

            let svg = dom.create_element_ns("svg", true);
            dom.set_attribute(svg, "class", "ring-svg");
            dom.set_attribute(svg, "viewBox", "0 0 120 120");

            let track = dom.create_element_ns("circle", true);
            dom.set_attribute(track, "class", "ring-track");
            dom.set_attribute(track, "cx", "60");
            dom.set_attribute(track, "cy", "60");
            dom.set_attribute(track, "r", "48");
            dom.append_child(svg, track);

            let val = dom.create_element_ns("circle", true);
            dom.set_attribute(val, "class", "ring-value");
            dom.set_attribute(val, "cx", "60");
            dom.set_attribute(val, "cy", "60");
            dom.set_attribute(val, "r", "48");
            dom.append_child(svg, val);

            dom.append_child(wrap, svg);
            dom.append_child(dom.body_id, wrap);
        });

        let svg_id = dom
            .nodes
            .iter()
            .find_map(|(id, n)| n.as_element().filter(|e| e.raw_tag == "svg").map(|_| id))
            .expect("svg node");

        let xml = serialize_svg_subtree(&dom, svg_id, 120.0, 120.0).expect("serialize ring svg");
        assert!(
            xml.contains("fill:none"),
            "serialized SVG must carry Stylo `fill:none` from CSS stylesheet: {xml}"
        );
        assert!(
            xml.contains("stroke:rgb(37,99,235)"),
            "serialized SVG must resolve `stroke: var(--accent)` to #2563eb: {xml}"
        );
        assert!(
            xml.contains("stroke-dasharray:60 100") || xml.contains("stroke-dasharray:60px, 100px"),
            "serialized SVG must resolve `stroke-dasharray: calc(var(--progress) * 1) 100`: {xml}"
        );
        // Root `<svg>` must NOT emit CSS `transform` inside XML since CompositorLayer already rotates it.
        let root_open = &xml[..xml.find('>').unwrap()];
        assert!(
            !root_open.contains("transform:"),
            "root <svg> must not duplicate compositor transform in XML: {root_open}"
        );

        // Verify rasterized bitmap directly on CPU (works even without GPU).
        let mut cache = SurfaceCache::new();
        let img = cache
            .rasterize_svg_element(&dom, svg_id, 120.0, 120.0, 1.0)
            .expect("rasterize ring svg");
        assert_eq!((img.width, img.height), (120, 120));

        // Center (60, 60) MUST be transparent (alpha == 0), NOT solid black!
        let center = pixel_at(&img.rgba, img.width, 60, 60);
        assert_eq!(
            center[3], 0,
            "ring center at (60,60) must be transparent, got {center:?}"
        );

        // Stroke on the ring at (108, 60) (angle 0 in unrotated SVG) must be #2563eb blue!
        let stroke_px = pixel_at(&img.rgba, img.width, 108, 60);
        assert!(
            stroke_px[3] > 230 && stroke_px[2] > 200 && stroke_px[0] < 60,
            "expected #2563eb stroke on ring at (108,60), got {stroke_px:?}"
        );

        // Full GPU verification when headless GPU is available:
        if let Some((device, queue)) = try_create_headless_gpu() {
            let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
            let scene = renderer.build_scene(&dom, &text, 1.0);
            let (w, _, rgba) = renderer
                .capture_rgba(&device, &queue, &scene, 150, 150, 1.0)
                .expect("render ring svg on gpu");

            // Center (10+60, 10+60) = (70, 70) must show white background through transparent center!
            let gpu_center = pixel_at(&rgba, w, 70, 70);
            assert!(
                gpu_center[0] > 245 && gpu_center[1] > 245 && gpu_center[2] > 245,
                "expected white background visible through ring center (70,70), got {gpu_center:?}"
            );
            // Because `.ring-svg` has `transform: rotate(-90deg)`, SVG (108, 60) rotates to top (70, 22)!
            let gpu_top = pixel_at(&rgba, w, 70, 22);
            assert!(
                gpu_top[2] > 200 && gpu_top[0] < 60,
                "expected #2563eb rotated ring stroke at top (70,22), got {gpu_top:?}"
            );
        }
    }

    #[test]
    fn inline_svg_attr_and_inline_style_css_var_resolution_nested_fallback_and_color4() {
        // Covers Recharts 3 `<path fill="var(--chart-bar)">` / `<text fill="var(--text-soft)">`,
        // nested custom properties, fallback `var(--missing, #00ff00)`, and CSS Color 4 (`rgb(r g b / a)`).
        let css = r#"
            :root {
                --bar-base: #10b981;
                --bar: var(--bar-base);
                --modern: rgb(220 38 38 / 1);
                --cycle-a: var(--cycle-b);
                --cycle-b: var(--cycle-a);
            }
            body { margin: 0; background: #ffffff; }
            .chart {
                position: absolute;
                left: 0px;
                top: 0px;
            }
        "#;

        let (dom, text) = style_and_layout(css, |dom| {
            let svg = dom.create_element_ns("svg", true);
            dom.set_attribute(svg, "class", "chart");
            dom.set_attribute(svg, "width", "160");
            dom.set_attribute(svg, "height", "60");
            dom.set_attribute(svg, "viewBox", "0 0 160 60");

            // 1. Defined nested `:root` var: `--bar` -> `--bar-base` -> `#10b981` (16, 185, 129)
            let r1 = dom.create_element_ns("rect", true);
            dom.set_attribute(r1, "x", "0");
            dom.set_attribute(r1, "y", "0");
            dom.set_attribute(r1, "width", "40");
            dom.set_attribute(r1, "height", "60");
            dom.set_attribute(r1, "fill", "var(--bar, #00ff00)");
            dom.append_child(svg, r1);

            // 2. Undefined var with fallback `#00ff00` (0, 255, 0)
            let r2 = dom.create_element_ns("rect", true);
            dom.set_attribute(r2, "x", "40");
            dom.set_attribute(r2, "y", "0");
            dom.set_attribute(r2, "width", "40");
            dom.set_attribute(r2, "height", "60");
            dom.set_attribute(r2, "fill", "var(--not-defined, #00ff00)");
            dom.append_child(svg, r2);

            // 3. CSS Color 4 space-separated syntax inside var() -> normalized to rgb(220,38,38)
            let r3 = dom.create_element_ns("rect", true);
            dom.set_attribute(r3, "x", "80");
            dom.set_attribute(r3, "y", "0");
            dom.set_attribute(r3, "width", "40");
            dom.set_attribute(r3, "height", "60");
            dom.set_attribute(r3, "fill", "var(--modern)");
            dom.append_child(svg, r3);

            // 4. Inline `style` with var() + cyclic var fallback protection
            let r4 = dom.create_element_ns("rect", true);
            dom.set_attribute(r4, "x", "120");
            dom.set_attribute(r4, "y", "0");
            dom.set_attribute(r4, "width", "40");
            dom.set_attribute(r4, "height", "60");
            dom.set_attribute(r4, "style", "fill: var(--cycle-a, #2563eb);");
            dom.append_child(svg, r4);

            dom.append_child(dom.body_id, svg);
        });

        let svg_id = dom
            .nodes
            .iter()
            .find_map(|(id, n)| n.as_element().filter(|e| e.raw_tag == "svg").map(|_| id))
            .expect("svg node");

        let mut cache = SurfaceCache::new();
        let img = cache
            .rasterize_svg_element(&dom, svg_id, 160.0, 60.0, 1.0)
            .expect("rasterize var svg");

        // Rect 1: exact #10b981 = (16, 185, 129, 255)
        let p1 = pixel_at(&img.rgba, img.width, 20, 30);
        assert!(
            (p1[0] as i16 - 0x10).abs() <= 2
                && (p1[1] as i16 - 0xb9).abs() <= 2
                && (p1[2] as i16 - 0x81).abs() <= 2
                && p1[3] == 255,
            "expected #10b981 from var(--bar), got {p1:?}"
        );

        // Rect 2: fallback #00ff00 = (0, 255, 0, 255)
        let p2 = pixel_at(&img.rgba, img.width, 60, 30);
        assert!(
            p2[0] <= 2 && p2[1] >= 253 && p2[2] <= 2 && p2[3] == 255,
            "expected #00ff00 fallback from var(--not-defined, #00ff00), got {p2:?}"
        );

        // Rect 3: CSS Color 4 `rgb(220 38 38 / 1)` -> (220, 38, 38, 255)
        let p3 = pixel_at(&img.rgba, img.width, 100, 30);
        assert!(
            (p3[0] as i16 - 220).abs() <= 2
                && (p3[1] as i16 - 38).abs() <= 2
                && (p3[2] as i16 - 38).abs() <= 2
                && p3[3] == 255,
            "expected rgb(220,38,38) from CSS Color 4 var(--modern), got {p3:?}"
        );

        // Rect 4: cyclic var(--cycle-a, #2563eb) falls back cleanly to #2563eb (37, 99, 235)
        let p4 = pixel_at(&img.rgba, img.width, 140, 30);
        assert!(
            (p4[0] as i16 - 0x25).abs() <= 2
                && (p4[1] as i16 - 0x63).abs() <= 2
                && (p4[2] as i16 - 0xeb).abs() <= 2
                && p4[3] == 255,
            "expected #2563eb fallback from cyclic var(--cycle-a, #2563eb), got {p4:?}"
        );

        // Also verify full GPU render pipeline produces exact colors
        if let Some((device, queue)) = try_create_headless_gpu() {
            let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
            let scene = renderer.build_scene(&dom, &text, 1.0);
            assert_eq!(scene.textured_quads.len(), 1);
            let (w, _, rgba) = renderer
                .capture_rgba(&device, &queue, &scene, 160, 60, 1.0)
                .expect("render var svg on gpu");
            let gp1 = pixel_at(&rgba, w, 20, 30);
            assert!(
                (gp1[0] as i16 - 0x10).abs() <= 3
                    && (gp1[1] as i16 - 0xb9).abs() <= 3
                    && (gp1[2] as i16 - 0x81).abs() <= 3,
                "GPU expected #10b981 at (20,30), got {gp1:?}"
            );
            let gp2 = pixel_at(&rgba, w, 60, 30);
            assert!(
                gp2[0] <= 3 && gp2[1] >= 252 && gp2[2] <= 3,
                "GPU expected #00ff00 fallback at (60,30), got {gp2:?}"
            );
        }
    }

    #[test]
    fn inline_svg_zero_sized_and_overflow_visible_edges_render_at_expected_coords() {
        // Covers `@xyflow/react`:
        // 1) `<svg style="width:0;height:0;overflow:visible">` with a red stroke path at M10,10 L90,10
        //    must NOT be skipped and must render visible red pixels at (layout_x + 50, layout_y + 10).
        // 2) `<svg style="width:0;height:0;overflow:hidden">` MUST still be skipped.
        // 3) Positive-sized `<svg style="overflow:visible">` (e.g. default 300x150 or 40x40) with
        //    an edge path extending beyond its CSS box must expand and render unclipped.
        let css = r#"
            :root { --edge-color: #2563eb; }
            body { margin: 0; background: #ffffff; }
            .edges-zero {
                position: absolute;
                left: 20px;
                top: 30px;
                width: 0;
                height: 0;
                overflow: visible;
            }
            .edges-hidden {
                position: absolute;
                left: 20px;
                top: 80px;
                width: 0;
                height: 0;
                overflow: hidden;
            }
            .edges-expand {
                position: absolute;
                left: 10px;
                top: 10px;
                width: 40px;
                height: 40px;
                overflow: visible;
            }
            .edge-path {
                fill: none;
                stroke: var(--edge-color);
                stroke-width: 4;
            }
        "#;

        let (dom, text) = style_and_layout(css, |dom| {
            // 1. 0x0 overflow: visible -> red horizontal path from (10,10) to (90,10)
            //    Screen coords: (20+10..20+90, 30+10) = (30..110, 40)
            let svg_zero = dom.create_element_ns("svg", true);
            dom.set_attribute(svg_zero, "class", "edges-zero");
            let p1 = dom.create_element_ns("path", true);
            dom.set_attribute(p1, "d", "M10,10 L90,10");
            dom.set_attribute(p1, "stroke", "#ff0000");
            dom.set_attribute(p1, "stroke-width", "4");
            dom.set_attribute(p1, "fill", "none");
            dom.append_child(svg_zero, p1);
            dom.append_child(dom.body_id, svg_zero);

            // 2. 0x0 overflow: hidden -> must produce NO textured quad
            let svg_hidden = dom.create_element_ns("svg", true);
            dom.set_attribute(svg_hidden, "class", "edges-hidden");
            let p2 = dom.create_element_ns("path", true);
            dom.set_attribute(p2, "d", "M10,10 L90,10");
            dom.set_attribute(p2, "stroke", "#00ff00");
            dom.set_attribute(p2, "stroke-width", "4");
            dom.append_child(svg_hidden, p2);
            dom.append_child(dom.body_id, svg_hidden);

            // 3. 40x40 overflow: visible -> blue path styled via CSS extending to (140, 90)
            //    Screen coords: (10+100..10+140, 10+90) = (110..150, 100) — well outside 40x40!
            let svg_expand = dom.create_element_ns("svg", true);
            dom.set_attribute(svg_expand, "class", "edges-expand");
            let p3 = dom.create_element_ns("path", true);
            dom.set_attribute(p3, "class", "edge-path");
            dom.set_attribute(p3, "d", "M100,90 L140,90");
            dom.append_child(svg_expand, p3);
            dom.append_child(dom.body_id, svg_expand);
        });

        let mut sb = SceneBuilder::new();
        let scene = sb.build_scene(&dom, &text, 1.0);
        // Only the 2 visible SVGs should emit textured quads; the 0x0 overflow:hidden SVG is skipped.
        assert_eq!(
            scene.textured_quads.len(),
            2,
            "expected exactly 2 textured quads (0x0 overflow:visible + expanding overflow:visible)"
        );

        // Verify the 0x0 SVG quad covers screen x=30..110, y=38..42 (with AA padding)
        let q0 = &scene.textured_quads[0].instance;
        assert!(
            q0.bounds[0] <= 30.0
                && q0.bounds[0] + q0.bounds[2] >= 110.0
                && q0.bounds[1] <= 38.0
                && q0.bounds[1] + q0.bounds[3] >= 42.0,
            "0x0 overflow:visible SVG quad bounds should cover (30..110, 38..42), got {:?}",
            q0.bounds
        );
        // Its clip_box must match its expanded dest bounds (NOT 0x0!).
        assert_eq!(q0.clip_box, q0.bounds);

        // Full GPU pixel verification at 1x and 2x DPR when headless GPU is available:
        if let Some((device, queue)) = try_create_headless_gpu() {
            let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
            let scene_gpu = renderer.build_scene(&dom, &text, 1.0);
            let (w, _, rgba) = renderer
                .capture_rgba(&device, &queue, &scene_gpu, 180, 140, 1.0)
                .expect("render overflow-visible svgs on gpu");

            // 1. Midpoint of red path at (20+50, 30+10) = (70, 40) MUST be red (#ff0000)!
            let red_px = pixel_at(&rgba, w, 70, 40);
            assert!(
                red_px[0] > 230 && red_px[1] < 20 && red_px[2] < 20,
                "expected red stroke at (70,40) from 0x0 overflow:visible SVG, got {red_px:?}"
            );
            // Outside path at (70, 20) must remain white.
            let bg_px = pixel_at(&rgba, w, 70, 20);
            assert!(
                bg_px[0] > 245 && bg_px[1] > 245 && bg_px[2] > 245,
                "expected white background at (70,20), got {bg_px:?}"
            );

            // 2. Hidden 0x0 SVG at (20+50, 80+10) = (70, 90) must remain white!
            let hidden_px = pixel_at(&rgba, w, 70, 90);
            assert!(
                hidden_px[0] > 245 && hidden_px[1] > 245 && hidden_px[2] > 245,
                "0x0 overflow:hidden SVG must stay invisible at (70,90), got {hidden_px:?}"
            );

            // 3. Expanding 40x40 overflow:visible SVG blue path at (10+120, 10+90) = (130, 100) MUST be #2563eb!
            let blue_px = pixel_at(&rgba, w, 130, 100);
            assert!(
                blue_px[2] > 200 && blue_px[0] < 60,
                "expected #2563eb stroke at (130,100) from overflowing SVG, got {blue_px:?}"
            );

            // Also verify 2x DPR crispness & coordinate alignment for 0x0 overflow:visible SVG!
            let scene_2x = renderer.build_scene(&dom, &text, 2.0);
            let (w2, _, rgba2) = renderer
                .capture_rgba(&device, &queue, &scene_2x, 180, 140, 2.0)
                .expect("render overflow-visible svgs at 2x dpr");
            let red_2x = pixel_at(&rgba2, w2, 70 * 2, 40 * 2);
            assert!(
                red_2x[0] > 230 && red_2x[1] < 20 && red_2x[2] < 20,
                "expected crisp red stroke at 2x DPR (140,80), got {red_2x:?}"
            );
        }
    }

    #[test]
    fn inline_svg_negative_overflow_oklch_var_and_child_css_current_color_transform() {
        let css = r#"
            :root { --tw-green: oklch(0.696 0.17 162.48); }
            body { margin: 0; background: #ffffff; }
            .neg-edge {
                position: absolute;
                left: 60px;
                top: 40px;
                width: 0;
                height: 0;
                overflow: visible;
            }
            .box-svg {
                position: absolute;
                left: 10px;
                top: 70px;
                width: 80px;
                height: 60px;
            }
            .colored-group {
                color: #dc2626;
            }
            .shifted-rect {
                transform: translate(30px, 10px);
            }
        "#;

        let (dom, text) = style_and_layout(css, |dom| {
            // 1. 0x0 overflow:visible SVG with negative x coords (-40..+20) -> screen x=(20..80, 40)
            let neg = dom.create_element_ns("svg", true);
            dom.set_attribute(neg, "class", "neg-edge");
            let path = dom.create_element_ns("path", true);
            dom.set_attribute(path, "d", "M-40,0 L20,0");
            dom.set_attribute(path, "stroke", "var(--tw-green)");
            dom.set_attribute(path, "stroke-width", "6");
            dom.set_attribute(path, "fill", "none");
            dom.append_child(neg, path);
            dom.append_child(dom.body_id, neg);

            // 2. Child <g class="colored-group"> sets CSS `color: #dc2626`, child <rect> uses
            //    `fill="currentColor"` and CSS `transform: translate(30px, 10px)`
            let box_svg = dom.create_element_ns("svg", true);
            dom.set_attribute(box_svg, "class", "box-svg");
            dom.set_attribute(box_svg, "viewBox", "0 0 80 60");
            let g = dom.create_element_ns("g", true);
            dom.set_attribute(g, "class", "colored-group");
            let rect = dom.create_element_ns("rect", true);
            dom.set_attribute(rect, "class", "shifted-rect");
            dom.set_attribute(rect, "x", "0");
            dom.set_attribute(rect, "y", "0");
            dom.set_attribute(rect, "width", "20");
            dom.set_attribute(rect, "height", "20");
            dom.set_attribute(rect, "fill", "currentColor");
            dom.append_child(g, rect);
            dom.append_child(box_svg, g);
            dom.append_child(dom.body_id, box_svg);
        });

        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let scene = renderer.build_scene(&dom, &text, 1.0);
        assert_eq!(scene.textured_quads.len(), 2);

        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 140, 150, 1.0)
            .expect("render negative overflow & child css transform svg");

        // 1. Negative x coordinate stroke at (60 - 20, 40) = (40, 40) must be oklch green!
        let neg_px = pixel_at(&rgba, w, 40, 40);
        assert!(
            neg_px[1] > 150 && neg_px[0] < 60,
            "expected Tailwind oklch green stroke at negative SVG coord (40,40), got {neg_px:?}"
        );

        // 2. Shifted rect originally (0..20, 0..20) translated by (+30, +10) inside svg at (10, 70)
        //    lands at (40..60, 80..100) with #dc2626 red from <g class="colored-group">!
        let rect_px = pixel_at(&rgba, w, 50, 90);
        assert!(
            rect_px[0] > 200 && rect_px[1] < 60 && rect_px[2] < 60,
            "expected #dc2626 shifted rect at (50,90), got {rect_px:?}"
        );
        // Original unshifted spot (20, 80) must remain white!
        let orig_px = pixel_at(&rgba, w, 20, 80);
        assert!(
            orig_px[0] > 245 && orig_px[1] > 245 && orig_px[2] > 245,
            "unshifted rect position (20,80) must remain white, got {orig_px:?}"
        );
    }

    #[test]
    fn color_emoji_rasterizes_into_lazy_rgba_atlas_and_renders_full_color_on_gpu() {
        // 1. Verify D-017 laziness: monochrome text allocates zero bytes in color_atlas.
        let mut sb = SceneBuilder::new();
        let (mono_dom, mono_text) = style_and_layout(
            "body { margin: 0; background: #ffffff; color: #000000; font-size: 20px; }",
            |dom| {
                let p = dom.create_element("div");
                let t = dom.create_text("Hello \u{2715} \u{2304}");
                dom.append_child(p, t);
                dom.append_child(dom.body_id, p);
            },
        );
        let mono_scene = sb.build_scene(&mono_dom, &mono_text, 2.0);
        assert!(
            sb.atlas.color_atlas.pixels.is_empty(),
            "monochrome text + symbols must not allocate color_atlas pixels"
        );
        assert!(
            mono_scene
                .glyphs
                .iter()
                .all(|g| (g.layer_id & GLYPH_FLAG_COLOR) == 0),
            "monochrome text + symbols must not set GLYPH_FLAG_COLOR"
        );
        let mono_upd = sb.take_atlas_update().expect("alpha atlas update");
        assert!(mono_upd.color.is_none(), "no color atlas update for monochrome scene");

        // 2. Rasterize color emojis (`⚙️`, `🚀`, `🔥`) and verify RGBA color atlas + non-corrupted pixels.
        let (emoji_dom, emoji_text) = style_and_layout(
            "body { margin: 0; padding: 8px; background: #ffffff; color: #000000; font-size: 32px; }",
            |dom| {
                let p = dom.create_element("div");
                let t = dom.create_text("\u{2699}\u{FE0F} \u{1F680} \u{1F525}");
                dom.append_child(p, t);
                dom.append_child(dom.body_id, p);
            },
        );
        let emoji_scene = sb.build_scene(&emoji_dom, &emoji_text, 2.0);
        let color_glyphs: Vec<&GlyphInstance> = emoji_scene
            .glyphs
            .iter()
            .filter(|g| (g.layer_id & GLYPH_FLAG_COLOR) != 0)
            .collect();
        assert!(
            color_glyphs.len() >= 3,
            "expected >= 3 color emoji GlyphInstances (⚙️, 🚀, 🔥), got {}",
            color_glyphs.len()
        );
        assert!(
            !sb.atlas.color_atlas.pixels.is_empty(),
            "color_atlas must allocate RGBA8 pixels for color emojis"
        );
        let color_upd = sb
            .take_atlas_update()
            .and_then(|u| u.color)
            .expect("color atlas update must be emitted after rasterizing emojis");
        assert_eq!(color_upd.atlas_width, COLOR_ATLAS_WIDTH);
        assert_eq!(
            color_upd.pixels.len(),
            (COLOR_ATLAS_WIDTH * color_upd.height * 4) as usize
        );

        // Verify color atlas contains real chromatic RGBA pixels (not R8 grayscale garbage).
        let chromatic_atlas_px = color_upd
            .pixels
            .chunks_exact(4)
            .filter(|px| {
                let max_c = px[0].max(px[1]).max(px[2]);
                let min_c = px[0].min(px[1]).min(px[2]);
                px[3] > 200 && (max_c - min_c) > 40
            })
            .count();
        assert!(
            chromatic_atlas_px > 100,
            "expected >100 chromatic opaque RGBA pixels in color emoji atlas, got {chromatic_atlas_px}"
        );

        // 3. Full GPU render verification (Metal/wgpu): black CSS `color: #000000` must STILL produce
        // vivid chromatic pixels for 🚀/🔥 (proving color_atlas_tex RGBA sampling, not R8 tinting!).
        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let scene = renderer.build_scene(&emoji_dom, &emoji_text, 2.0);
        let (w, h, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 200, 64, 2.0)
            .expect("GPU render color emojis");
        assert_eq!(w, 400);
        assert_eq!(h, 128);
        let chromatic_gpu_px = rgba
            .chunks_exact(4)
            .filter(|px| {
                let max_c = px[0].max(px[1]).max(px[2]);
                let min_c = px[0].min(px[1]).min(px[2]);
                (max_c - min_c) > 40
            })
            .count();
        assert!(
            chromatic_gpu_px > 200,
            "expected >200 full-color chromatic pixels from GPU emoji render over white, got {chromatic_gpu_px}"
        );
        // Verify single draw batch is preserved even with mixed monochrome + color emojis!
        assert_eq!(
            scene.batches.len(),
            1,
            "color emojis must render inside the same DrawBatch with zero extra draw calls"
        );
    }

    #[test]
    fn symbol_fallback_glyphs_render_crisp_monochrome_color_on_gpu() {
        let Some((device, queue)) = try_create_headless_gpu() else {
            return;
        };
        let (dom, text) = style_and_layout(
            "body { margin: 0; padding: 8px; background: #ffffff; color: #dc2626; font-size: 28px; }",
            |dom| {
                let p = dom.create_element("div");
                let t = dom.create_text("\u{2715} \u{2304}");
                dom.append_child(p, t);
                dom.append_child(dom.body_id, p);
            },
        );
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let scene = renderer.build_scene(&dom, &text, 2.0);
        assert!(
            scene.glyphs.len() >= 2,
            "expected at least 2 symbol glyphs (✕ and ⌄), got {}",
            scene.glyphs.len()
        );
        assert!(
            scene.glyphs.iter().all(|g| (g.layer_id & GLYPH_FLAG_COLOR) == 0),
            "✕ and ⌄ must render via monochrome outline atlas (tinted by CSS color)"
        );

        let (_w, _h, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 120, 56, 2.0)
            .expect("GPU render symbol fallbacks");
        let red_px = rgba
            .chunks_exact(4)
            .filter(|px| px[0] > 180 && px[1] < 100 && px[2] < 100)
            .count();
        assert!(
            red_px > 30,
            "expected crisp red-tinted pixels for ✕ and ⌄, got {red_px}"
        );
    }
}
