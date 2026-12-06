use base64::Engine as _;
use keel_dom::{Dom, NodeId, NodeKind, Rect};
use resvg::{tiny_skia, usvg};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::sync::{Arc, OnceLock};
use style::color::{AbsoluteColor, ColorSpace};
use style::context::QuirksMode;
use style::properties::{
    ComputedValues, LonghandId, LonghandIdSet, PropertyDeclaration, PropertyDeclarationId,
    parse_style_attribute,
};
use style::rule_tree::CascadeOrigin;
use style::shared_lock::StylesheetGuards;
use style::stylesheets::{CssRuleType, UrlExtraData};
use style::url::ComputedUrl;
use style::values::computed::image::Image as ComputedImage;
use style::values::computed::{Length, Position};
use style::values::generics::background::GenericBackgroundSize;
use style::values::generics::length::GenericLengthPercentageOrAuto;
use style::values::generics::svg::{
    GenericSVGLength, GenericSVGOpacity, GenericSVGPaintFallback, GenericSVGPaintKind,
    GenericSVGStrokeDashArray,
};
use style::values::generics::transform::{
    GenericRotate, GenericScale, GenericTransformOperation, GenericTranslate,
};
use style::values::specified::box_::Overflow;
use style::values::specified::position::ObjectFit;

const MAX_RASTER_CACHE_ENTRIES: usize = 128;
const MAX_SVG_CACHE_ENTRIES: usize = 256;
const MAX_SVG_RASTER_DIM: u32 = 4096;

/// Source of pixels for a textured quad emitted into `DisplayList`.
#[derive(Clone, Debug)]
pub enum TextureSource {
    /// CPU-backed RGBA8 bitmap uploaded lazily and LRU-cached on GPU by `(key, width, height)`.
    Bitmap {
        key: u64,
        width: u32,
        height: u32,
        rgba: Arc<[u8]>,
    },
    /// Zero-copy external GPU `wgpu::TextureView` registered on `GpuRenderer`
    /// via `register_external_texture(id, view)`.
    External(u64),
}

/// Decoded/rasterized CPU RGBA8 bitmap returned by `SurfaceCache`.
#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub key: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
    /// `true` for premultiplied RGBA8 (`tiny_skia::Pixmap` from `resvg`),
    /// `false` for straight/unpremultiplied RGBA8 (decoded PNG/JPEG/WebP/GIF).
    pub premultiplied: bool,
}

/// Rasterized inline `<svg>` paired with its destination quad offset/size relative to
/// the element's content-box origin `(content_rect.x, content_rect.y)` in CSS pixels.
#[derive(Clone, Debug)]
pub struct RasterizedSvg {
    pub image: DecodedImage,
    /// Offset X from `content_rect.x` in CSS pixels (0.0 for normal non-overflowing SVGs).
    pub offset_x: f32,
    /// Offset Y from `content_rect.y` in CSS pixels (0.0 for normal non-overflowing SVGs).
    pub offset_y: f32,
    /// Destination quad width in CSS pixels.
    pub width: f32,
    /// Destination quad height in CSS pixels.
    pub height: f32,
    /// `true` when rasterized from content bounding box (`0x0` or overflowing `overflow: visible` SVG),
    /// indicating the textured quad should clip to its expanded destination box instead of `content_rect`.
    pub overflowed: bool,
}

struct CachedBitmap {
    image: DecodedImage,
    last_used: u64,
}

struct CachedOverflowSvg {
    result: RasterizedSvg,
    last_used: u64,
}

/// Global lazy-initialized font database shared by all `resvg`/`usvg` renders
/// so `<svg><text>` (e.g. Recharts axis labels) renders crisp system fonts without
/// eagerly scanning hundreds of unused OS fonts.
pub fn global_svg_fontdb() -> &'static Arc<usvg::fontdb::Database> {
    static FONTDB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    FONTDB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        for path in keel_layout::fonts::curated_os_font_paths() {
            if std::path::Path::new(path).exists() {
                let _ = db.load_font_file(path);
            }
        }
        if db.is_empty() {
            db.load_system_fonts();
        }
        // Ensure generic families resolve to real installed system faces (especially on macOS).
        for candidate in ["Helvetica Neue", "Helvetica", "Arial", "SF Pro", "DejaVu Sans"] {
            if db
                .faces()
                .any(|f| f.families.iter().any(|(name, _)| name.eq_ignore_ascii_case(candidate)))
            {
                db.set_sans_serif_family(candidate);
                break;
            }
        }
        for candidate in ["Times New Roman", "Georgia", "Times", "DejaVu Serif"] {
            if db
                .faces()
                .any(|f| f.families.iter().any(|(name, _)| name.eq_ignore_ascii_case(candidate)))
            {
                db.set_serif_family(candidate);
                break;
            }
        }
        for candidate in ["Menlo", "Monaco", "Courier New", "DejaVu Sans Mono"] {
            if db
                .faces()
                .any(|f| f.families.iter().any(|(name, _)| name.eq_ignore_ascii_case(candidate)))
            {
                db.set_monospace_family(candidate);
                break;
            }
        }
        Arc::new(db)
    })
}

/// CPU-side decoded image & rasterized SVG cache owned by `SceneBuilder`.
pub struct SurfaceCache {
    raster_cache: HashMap<u64, CachedBitmap>,
    svg_cache: HashMap<(u64, u32, u32), CachedBitmap>,
    overflow_svg_cache: HashMap<(u64, u32, u32, u32, bool), CachedOverflowSvg>,
    tick: u64,
}

impl Default for SurfaceCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SurfaceCache {
    pub fn new() -> Self {
        Self {
            raster_cache: HashMap::new(),
            svg_cache: HashMap::new(),
            overflow_svg_cache: HashMap::new(),
            tick: 0,
        }
    }

    #[inline]
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn evict_raster_if_full(&mut self) {
        if self.raster_cache.len() < MAX_RASTER_CACHE_ENTRIES {
            return;
        }
        if let Some((&oldest_key, _)) = self.raster_cache.iter().min_by_key(|(_, v)| v.last_used) {
            self.raster_cache.remove(&oldest_key);
        }
    }

    fn evict_svg_if_full(&mut self) {
        if self.svg_cache.len() < MAX_SVG_CACHE_ENTRIES {
            return;
        }
        if let Some((&oldest_key, _)) = self.svg_cache.iter().min_by_key(|(_, v)| v.last_used) {
            self.svg_cache.remove(&oldest_key);
        }
    }

    fn evict_overflow_svg_if_full(&mut self) {
        if self.overflow_svg_cache.len() < MAX_SVG_CACHE_ENTRIES {
            return;
        }
        if let Some((&oldest_key, _)) = self
            .overflow_svg_cache
            .iter()
            .min_by_key(|(_, v)| v.last_used)
        {
            self.overflow_svg_cache.remove(&oldest_key);
        }
    }

    /// Resolves the intrinsic CSS dimensions `(nat_w, nat_h)` of an image `src` (raster or SVG),
    /// using `(fallback_w, fallback_h)` when an SVG has neither `width`/`height` nor `viewBox`.
    pub fn image_natural_size(
        &mut self,
        src: &str,
        fallback_w: f32,
        fallback_h: f32,
    ) -> Option<(f32, f32)> {
        let trimmed = src.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(xml) = extract_svg_xml_from_src(trimmed) {
            if let Some(sz) = keel_layout::probe_image_src_dimensions(trimmed) {
                // If SVG only had viewBox or explicit width/height, use it; otherwise fallback.
                if sz.width > 0.0 && sz.height > 0.0 {
                    return Some((sz.width, sz.height));
                }
            }
            let _ = xml;
            return Some((fallback_w.max(1.0), fallback_h.max(1.0)));
        }
        let decoded = self.decode_image_src(trimmed, 0, 0)?;
        Some((decoded.width as f32, decoded.height as f32))
    }

    /// Decodes an `<img>` `src` or CSS `background-image: url(...)` string into RGBA8 pixels.
    ///
    /// Supports:
    /// - `data:image/png;base64,...`, `image/jpeg`, `image/webp`, `image/gif`
    /// - `data:image/svg+xml,...` (both URL-encoded and `;base64,`)
    /// - Local file paths and `file://...` URLs (PNG/JPEG/WebP/GIF/SVG)
    pub fn decode_image_src(
        &mut self,
        src: &str,
        target_px_w: u32,
        target_px_h: u32,
    ) -> Option<DecodedImage> {
        let trimmed = src.trim();
        if trimmed.is_empty() {
            return None;
        }

        if let Some(xml) = extract_svg_xml_from_src(trimmed) {
            return self.rasterize_svg_xml(&xml, target_px_w, target_px_h, 16.0);
        }

        if let Some(rest) = trimmed
            .strip_prefix("data:")
            .or_else(|| trimmed.strip_prefix("DATA:"))
        {
            let (meta, payload) = rest.split_once(',')?;
            let meta_lower = meta.to_ascii_lowercase();
            let is_base64 = meta_lower.split(';').any(|p| p.trim() == "base64");
            if !is_base64 {
                return None;
            }
            let src_hash = hash_str(trimmed);
            let tick = self.next_tick();
            if let Some(entry) = self.raster_cache.get_mut(&src_hash) {
                entry.last_used = tick;
                return Some(entry.image.clone());
            }

            let bytes = decode_base64_str(payload)?;
            let decoded = decode_raster_bytes(&bytes, src_hash)?;
            self.evict_raster_if_full();
            self.raster_cache.insert(
                src_hash,
                CachedBitmap {
                    image: decoded.clone(),
                    last_used: tick,
                },
            );
            return Some(decoded);
        }

        // Reject network schemes (no blocking HTTP fetch on render path).
        if trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || trimmed.starts_with("blob:")
        {
            return None;
        }

        let local_path = if let Some(p) = trimmed.strip_prefix("file://") {
            percent_decode_str(p)
        } else {
            trimmed.to_string()
        };
        let path = std::path::Path::new(&local_path);
        if !path.is_file() {
            return None;
        }

        let src_hash = hash_str(&local_path);
        let tick = self.next_tick();
        if let Some(entry) = self.raster_cache.get_mut(&src_hash) {
            entry.last_used = tick;
            return Some(entry.image.clone());
        }
        let bytes = std::fs::read(path).ok()?;
        let decoded = decode_raster_bytes(&bytes, src_hash)?;
        self.evict_raster_if_full();
        self.raster_cache.insert(
            src_hash,
            CachedBitmap {
                image: decoded.clone(),
                last_used: tick,
            },
        );
        Some(decoded)
    }

    /// Rasterizes an inline `<svg>` DOM subtree via `resvg`/`usvg`, caching by
    /// `(svg_xml_hash, px_w, px_h)`.
    pub fn rasterize_svg_element(
        &mut self,
        dom: &Dom,
        id: NodeId,
        content_w: f32,
        content_h: f32,
        dpr: f32,
    ) -> Option<DecodedImage> {
        let px_w = (content_w * dpr).round().clamp(1.0, MAX_SVG_RASTER_DIM as f32) as u32;
        let px_h = (content_h * dpr).round().clamp(1.0, MAX_SVG_RASTER_DIM as f32) as u32;
        let font_size = dom
            .nodes
            .get(id)
            .and_then(|n| n.computed_values())
            .map(|cv| cv.get_font().font_size.computed_size().px())
            .unwrap_or(16.0);
        let xml = serialize_svg_subtree(dom, id, content_w, content_h)?;
        self.rasterize_svg_xml(&xml, px_w, px_h, font_size)
    }

    /// Rasterizes an inline `<svg>` DOM subtree while supporting `0x0` and overflowing
    /// `overflow: visible` SVGs (e.g. `@xyflow/react` connecting edges).
    ///
    /// - For normal positive-sized SVGs without authored `overflow: visible`, preserves the
    ///   exact fast path (`offset = (0, 0)`, `size = (content_w, content_h)`, `overflowed = false`).
    /// - For zero-sized (`width <= 0 || height <= 0`) SVGs with `overflow: visible`, or
    ///   positive-sized SVGs with explicitly authored `overflow: visible` whose geometry extends
    ///   outside `[0, 0, content_w, content_h]`, inspects the parsed `usvg::Tree`'s actual content
    ///   bounding box, computes a padded & memory-bounded raster target, translates the
    ///   `tiny_skia::Transform`, and returns the relative CSS destination bounds.
    pub fn rasterize_svg_element_with_bounds(
        &mut self,
        dom: &Dom,
        id: NodeId,
        content_w: f32,
        content_h: f32,
        dpr: f32,
        overflow_visible: bool,
    ) -> Option<RasterizedSvg> {
        let zero_sized = content_w <= 0.0 || content_h <= 0.0;
        if zero_sized && !overflow_visible {
            return None;
        }
        let dpr = dpr.max(0.5);
        let font_size = dom
            .nodes
            .get(id)
            .and_then(|n| n.computed_values())
            .map(|cv| cv.get_font().font_size.computed_size().px())
            .unwrap_or(16.0);

        let allow_overflow_expand =
            overflow_visible && (zero_sized || has_explicit_overflow_visible(dom, id));

        if !allow_overflow_expand {
            let image = self.rasterize_svg_element(dom, id, content_w, content_h, dpr)?;
            return Some(RasterizedSvg {
                image,
                offset_x: 0.0,
                offset_y: 0.0,
                width: content_w,
                height: content_h,
                overflowed: false,
            });
        }

        // For zero-sized SVGs (`width: 0; height: 0; overflow: visible`), serialize with a
        // positive synthetic viewport size (100x100) so `usvg` parses user-space coordinates
        // 1:1 with CSS pixels instead of failing with `InvalidSize`.
        let (parse_w, parse_h) = if zero_sized {
            (100.0f32, 100.0f32)
        } else {
            (content_w, content_h)
        };
        let xml = serialize_svg_subtree_inner(dom, id, Some((parse_w, parse_h)), zero_sized)?;
        let xml_hash = hash_str(&xml);
        let cw_q = (content_w.max(0.0) * 4.0).round() as u32;
        let ch_q = (content_h.max(0.0) * 4.0).round() as u32;
        let dpr_q = (dpr * 16.0).round() as u32;
        let cache_key = (xml_hash, cw_q, ch_q, dpr_q, zero_sized);
        let tick = self.next_tick();
        if let Some(entry) = self.overflow_svg_cache.get_mut(&cache_key) {
            entry.last_used = tick;
            return Some(entry.result.clone());
        }

        let mut opts = usvg::Options::default();
        opts.fontdb = Arc::clone(global_svg_fontdb());
        opts.font_family = "sans-serif".to_string();
        opts.font_size = font_size.max(1.0);
        if let Some(sz) = usvg::Size::from_wh(parse_w.max(1.0), parse_h.max(1.0)) {
            opts.default_size = sz;
        }

        let tree = usvg::Tree::from_str(&xml, &opts).ok()?;
        let tree_size = tree.size();

        if !tree.root().has_children() {
            if zero_sized {
                return None;
            }
            // Non-zero empty SVG: nothing visible to draw.
            return None;
        }

        // `abs_layer_bounding_box()` covers all children's fills, strokes, and filters in
        // tree canvas coordinates. Combine with `abs_stroke_bounding_box()` to guarantee
        // stroked paths (including 0-height horizontal/vertical lines) are fully enclosed.
        let layer_bb = tree.root().abs_layer_bounding_box();
        let stroke_bb = tree.root().abs_stroke_bounding_box();
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (
            layer_bb.left(),
            layer_bb.top(),
            layer_bb.right(),
            layer_bb.bottom(),
        );
        if stroke_bb.left().is_finite()
            && stroke_bb.top().is_finite()
            && stroke_bb.right().is_finite()
            && stroke_bb.bottom().is_finite()
        {
            min_x = min_x.min(stroke_bb.left());
            min_y = min_y.min(stroke_bb.top());
            max_x = max_x.max(stroke_bb.right());
            max_y = max_y.max(stroke_bb.bottom());
        }

        let (tree_to_css_x, tree_to_css_y) = if zero_sized {
            (1.0f32, 1.0f32)
        } else {
            (
                content_w / tree_size.width().max(1e-4),
                content_h / tree_size.height().max(1e-4),
            )
        };

        let css_left = min_x * tree_to_css_x;
        let css_top = min_y * tree_to_css_y;
        let css_right = max_x * tree_to_css_x;
        let css_bottom = max_y * tree_to_css_y;

        let needs_overflow_box = zero_sized
            || css_left < -0.5
            || css_top < -0.5
            || css_right > content_w + 0.5
            || css_bottom > content_h + 0.5;

        let result = if needs_overflow_box {
            // Pad by 1 CSS px on every side for stroke anti-aliasing.
            let pad_css = 1.0f32;
            let dest_left = css_left - pad_css;
            let dest_top = css_top - pad_css;
            let dest_w = (css_right - css_left) + 2.0 * pad_css;
            let dest_h = (css_bottom - css_top) + 2.0 * pad_css;
            if !dest_left.is_finite()
                || !dest_top.is_finite()
                || !dest_w.is_finite()
                || !dest_h.is_finite()
                || dest_w <= 0.0
                || dest_h <= 0.0
            {
                return None;
            }

            // Clamp raster dimensions to MAX_SVG_RASTER_DIM while preserving aspect ratio
            // so oversized off-canvas coordinates never blow up memory.
            let max_dim = MAX_SVG_RASTER_DIM as f32;
            let max_css = dest_w.max(dest_h).max(1.0);
            let eff_dpr = dpr.min(max_dim / max_css);
            let out_w = (dest_w * eff_dpr).ceil().clamp(1.0, max_dim) as u32;
            let out_h = (dest_h * eff_dpr).ceil().clamp(1.0, max_dim) as u32;

            let tree_left = dest_left / tree_to_css_x.max(1e-4);
            let tree_top = dest_top / tree_to_css_y.max(1e-4);
            let tree_w = dest_w / tree_to_css_x.max(1e-4);
            let tree_h = dest_h / tree_to_css_y.max(1e-4);

            let mut pixmap = tiny_skia::Pixmap::new(out_w, out_h)?;
            let sx = out_w as f32 / tree_w.max(1e-4);
            let sy = out_h as f32 / tree_h.max(1e-4);
            let transform = tiny_skia::Transform::from_scale(sx, sy)
                .pre_translate(-tree_left, -tree_top);
            resvg::render(&tree, transform, &mut pixmap.as_mut());

            let gpu_key = hash_tuple(
                xml_hash ^ (dest_left.to_bits() as u64) ^ ((dest_top.to_bits() as u64) << 16),
                out_w,
                out_h,
            );
            RasterizedSvg {
                image: DecodedImage {
                    key: gpu_key,
                    width: out_w,
                    height: out_h,
                    rgba: Arc::from(pixmap.take().into_boxed_slice()),
                    premultiplied: true,
                },
                offset_x: dest_left,
                offset_y: dest_top,
                width: dest_w,
                height: dest_h,
                overflowed: true,
            }
        } else {
            let out_w = (content_w * dpr)
                .round()
                .clamp(1.0, MAX_SVG_RASTER_DIM as f32) as u32;
            let out_h = (content_h * dpr)
                .round()
                .clamp(1.0, MAX_SVG_RASTER_DIM as f32) as u32;
            let mut pixmap = tiny_skia::Pixmap::new(out_w, out_h)?;
            let sx = out_w as f32 / tree_size.width().max(1e-4);
            let sy = out_h as f32 / tree_size.height().max(1e-4);
            resvg::render(
                &tree,
                tiny_skia::Transform::from_scale(sx, sy),
                &mut pixmap.as_mut(),
            );
            let gpu_key = hash_tuple(xml_hash, out_w, out_h);
            RasterizedSvg {
                image: DecodedImage {
                    key: gpu_key,
                    width: out_w,
                    height: out_h,
                    rgba: Arc::from(pixmap.take().into_boxed_slice()),
                    premultiplied: true,
                },
                offset_x: 0.0,
                offset_y: 0.0,
                width: content_w,
                height: content_h,
                overflowed: false,
            }
        };

        self.evict_overflow_svg_if_full();
        self.overflow_svg_cache.insert(
            cache_key,
            CachedOverflowSvg {
                result: result.clone(),
                last_used: tick,
            },
        );
        Some(result)
    }

    /// Rasterizes raw SVG XML into a cached premultiplied RGBA8 `DecodedImage`.
    pub fn rasterize_svg_xml(
        &mut self,
        xml: &str,
        target_px_w: u32,
        target_px_h: u32,
        default_font_size: f32,
    ) -> Option<DecodedImage> {
        let xml_hash = hash_str(xml);
        let req_w = target_px_w.min(MAX_SVG_RASTER_DIM);
        let req_h = target_px_h.min(MAX_SVG_RASTER_DIM);
        let cache_key = (xml_hash, req_w, req_h);
        let tick = self.next_tick();
        if let Some(entry) = self.svg_cache.get_mut(&cache_key) {
            entry.last_used = tick;
            return Some(entry.image.clone());
        }

        let mut opts = usvg::Options::default();
        opts.fontdb = Arc::clone(global_svg_fontdb());
        opts.font_family = "sans-serif".to_string();
        opts.font_size = default_font_size.max(1.0);
        if req_w > 0 && req_h > 0
            && let Some(sz) = usvg::Size::from_wh(req_w as f32, req_h as f32)
        {
            opts.default_size = sz;
        }

        let tree = usvg::Tree::from_str(xml, &opts).ok()?;
        let tree_size = tree.size();
        let out_w = if req_w > 0 {
            req_w
        } else {
            (tree_size.width().round() as u32).clamp(1, MAX_SVG_RASTER_DIM)
        };
        let out_h = if req_h > 0 {
            req_h
        } else {
            (tree_size.height().round() as u32).clamp(1, MAX_SVG_RASTER_DIM)
        };

        let mut pixmap = tiny_skia::Pixmap::new(out_w, out_h)?;
        let sx = out_w as f32 / tree_size.width().max(1e-4);
        let sy = out_h as f32 / tree_size.height().max(1e-4);
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(sx, sy),
            &mut pixmap.as_mut(),
        );

        let gpu_key = hash_tuple(xml_hash, out_w, out_h);
        let decoded = DecodedImage {
            key: gpu_key,
            width: out_w,
            height: out_h,
            rgba: Arc::from(pixmap.take().into_boxed_slice()),
            premultiplied: true,
        };
        self.evict_svg_if_full();
        self.svg_cache.insert(
            cache_key,
            CachedBitmap {
                image: decoded.clone(),
                last_used: tick,
            },
        );
        Some(decoded)
    }
}

/// Result of positioning and clipping an image inside a target CSS box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionedImage {
    /// Clipped destination quad in CSS pixels.
    pub dest: Rect,
    /// Texture UV sub-rectangle `[u0, v0, u1, v1]`.
    pub uv: [f32; 4],
    /// Unclipped rendered width of the image in CSS pixels (used to pick crisp SVG raster size).
    pub draw_width: f32,
    /// Unclipped rendered height of the image in CSS pixels.
    pub draw_height: f32,
}

/// Computes destination rect and UVs for a replaced element (`<img>`) applying CSS `object-fit`
/// (`fill`, `contain`, `cover`, `none`, `scale-down`) and `object-position`, clipped cleanly
/// to `box_rect`.
pub fn compute_object_fit_geometry(
    box_rect: Rect,
    nat_w: f32,
    nat_h: f32,
    object_fit: ObjectFit,
    object_pos: &Position,
) -> Option<PositionedImage> {
    if box_rect.width <= 0.0 || box_rect.height <= 0.0 || nat_w <= 0.0 || nat_h <= 0.0 {
        return None;
    }
    let bw = box_rect.width;
    let bh = box_rect.height;
    let (draw_w, draw_h) = match object_fit {
        ObjectFit::Fill => (bw, bh),
        ObjectFit::Contain => {
            let s = (bw / nat_w).min(bh / nat_h);
            (nat_w * s, nat_h * s)
        }
        ObjectFit::Cover => {
            let s = (bw / nat_w).max(bh / nat_h);
            (nat_w * s, nat_h * s)
        }
        ObjectFit::None => (nat_w, nat_h),
        ObjectFit::ScaleDown => {
            if nat_w <= bw && nat_h <= bh {
                (nat_w, nat_h)
            } else {
                let s = (bw / nat_w).min(bh / nat_h);
                (nat_w * s, nat_h * s)
            }
        }
    };

    if draw_w <= 1e-4 || draw_h <= 1e-4 {
        return None;
    }

    let off_x = object_pos
        .horizontal
        .resolve(Length::new(bw - draw_w))
        .px();
    let off_y = object_pos
        .vertical
        .resolve(Length::new(bh - draw_h))
        .px();

    clip_positioned_image(box_rect, off_x, off_y, draw_w, draw_h)
}

/// Extracts all CSS `background-image: url(...)` layers in bottom-to-top paint order
/// along with their layer index (for matching `background-size` / `background-position`).
pub fn extract_background_image_urls(cv: &ComputedValues) -> Vec<(usize, String)> {
    let images = &cv.get_background().background_image.0;
    if images.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // CSS Backgrounds §3.2: first layer in the list paints on top; iterate in reverse.
    for (idx, img) in images.iter().enumerate().rev() {
        if let ComputedImage::Url(url) = img {
            let raw = match url {
                ComputedUrl::Valid(u) => u.as_str(),
                ComputedUrl::Invalid(s) => s.as_str(),
            };
            if !raw.is_empty() {
                out.push((idx, raw.to_string()));
            }
        }
    }
    out
}

/// Computes destination rect and UVs for a CSS `background-image: url(...)` layer inside
/// `paint_box`, respecting `background-size` and `background-position-x/y`.
pub fn compute_background_image_geometry(
    cv: &ComputedValues,
    layer_idx: usize,
    paint_box: Rect,
    nat_w: f32,
    nat_h: f32,
) -> Option<PositionedImage> {
    if paint_box.width <= 0.0 || paint_box.height <= 0.0 || nat_w <= 0.0 || nat_h <= 0.0 {
        return None;
    }
    let bg = cv.get_background();
    let bw = paint_box.width;
    let bh = paint_box.height;

    let size_list = &bg.background_size.0;
    let (draw_w, draw_h) = if size_list.is_empty() {
        (nat_w, nat_h)
    } else {
        match &size_list[layer_idx % size_list.len()] {
            GenericBackgroundSize::Cover => {
                let s = (bw / nat_w).max(bh / nat_h);
                (nat_w * s, nat_h * s)
            }
            GenericBackgroundSize::Contain => {
                let s = (bw / nat_w).min(bh / nat_h);
                (nat_w * s, nat_h * s)
            }
            GenericBackgroundSize::ExplicitSize { width, height } => {
                let rw = match width {
                    GenericLengthPercentageOrAuto::LengthPercentage(lp) => {
                        Some(lp.0.resolve(Length::new(bw)).px().max(0.0))
                    }
                    GenericLengthPercentageOrAuto::Auto => None,
                };
                let rh = match height {
                    GenericLengthPercentageOrAuto::LengthPercentage(lp) => {
                        Some(lp.0.resolve(Length::new(bh)).px().max(0.0))
                    }
                    GenericLengthPercentageOrAuto::Auto => None,
                };
                match (rw, rh) {
                    (Some(w), Some(h)) => (w, h),
                    (Some(w), None) => (w, w * (nat_h / nat_w)),
                    (None, Some(h)) => (h * (nat_w / nat_h), h),
                    (None, None) => (nat_w, nat_h),
                }
            }
        }
    };

    if draw_w <= 1e-4 || draw_h <= 1e-4 {
        return None;
    }

    let pos_x_list = &bg.background_position_x.0;
    let off_x = if pos_x_list.is_empty() {
        0.0
    } else {
        pos_x_list[layer_idx % pos_x_list.len()]
            .resolve(Length::new(bw - draw_w))
            .px()
    };

    let pos_y_list = &bg.background_position_y.0;
    let off_y = if pos_y_list.is_empty() {
        0.0
    } else {
        pos_y_list[layer_idx % pos_y_list.len()]
            .resolve(Length::new(bh - draw_h))
            .px()
    };

    clip_positioned_image(paint_box, off_x, off_y, draw_w, draw_h)
}

fn clip_positioned_image(
    box_rect: Rect,
    off_x: f32,
    off_y: f32,
    draw_w: f32,
    draw_h: f32,
) -> Option<PositionedImage> {
    let img_x0 = box_rect.x + off_x;
    let img_y0 = box_rect.y + off_y;
    let img_x1 = img_x0 + draw_w;
    let img_y1 = img_y0 + draw_h;

    let clip_x0 = img_x0.max(box_rect.x);
    let clip_y0 = img_y0.max(box_rect.y);
    let clip_x1 = img_x1.min(box_rect.x + box_rect.width);
    let clip_y1 = img_y1.min(box_rect.y + box_rect.height);

    if clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
        return None;
    }

    let u0 = ((clip_x0 - img_x0) / draw_w).clamp(0.0, 1.0);
    let v0 = ((clip_y0 - img_y0) / draw_h).clamp(0.0, 1.0);
    let u1 = ((clip_x1 - img_x0) / draw_w).clamp(0.0, 1.0);
    let v1 = ((clip_y1 - img_y0) / draw_h).clamp(0.0, 1.0);

    Some(PositionedImage {
        dest: Rect {
            x: clip_x0,
            y: clip_y0,
            width: clip_x1 - clip_x0,
            height: clip_y1 - clip_y0,
        },
        uv: [u0, v0, u1, v1],
        draw_width: draw_w,
        draw_height: draw_h,
    })
}

fn extract_svg_xml_from_src(trimmed: &str) -> Option<String> {
    if let Some(rest) = trimmed
        .strip_prefix("data:")
        .or_else(|| trimmed.strip_prefix("DATA:"))
    {
        let (meta, payload) = rest.split_once(',')?;
        let meta_lower = meta.to_ascii_lowercase();
        if !meta_lower.contains("image/svg+xml") {
            return None;
        }
        let is_base64 = meta_lower.split(';').any(|p| p.trim() == "base64");
        return if is_base64 {
            let bytes = decode_base64_str(payload)?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        } else {
            Some(percent_decode_str(payload))
        };
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("blob:")
    {
        return None;
    }
    let local_path = if let Some(p) = trimmed.strip_prefix("file://") {
        percent_decode_str(p)
    } else {
        trimmed.to_string()
    };
    let path = std::path::Path::new(&local_path);
    if path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
    {
        std::fs::read_to_string(path).ok()
    } else {
        None
    }
}

/// Serializes an inline `<svg>` DOM subtree into a self-contained SVG XML document suitable
/// for `usvg::Tree::from_str`.
///
/// - Restores canonical XML camelCase for SVG elements and attributes that were lowercased
///   by HTML/DOM attribute normalization (`viewBox`, `preserveAspectRatio`, `linearGradient`,
///   `clipPath`, `stroke-width`, `fill-rule`, `stroke-linecap`, `stroke-linejoin`, etc.).
/// - Applies Stylo's computed CSS stylesheet rules and inline styles (including `fill`,
///   `stroke`, `stroke-width`, `stroke-dasharray`, `stroke-dashoffset`, `stroke-linecap`,
///   `stroke-linejoin`, `stroke-miterlimit`, `stroke-opacity`, `fill-opacity`, `fill-rule`,
///   `opacity`, `color`, `visibility`, `display`, `font-*`, `letter-spacing`, `word-spacing`,
///   `mix-blend-mode`, `transform`, etc.) onto `<svg>` and its descendants without clobbering
///   SVG presentation attributes when no CSS rule overrides them.
/// - Recursively resolves CSS custom properties `var(--name)` / `var(--name, fallback)` in
///   SVG presentation attributes and inline `style` attributes against Stylo's computed custom
///   properties, normalizes CSS Color 4 values (`oklch(...)`, space-separated `rgb(...)`, etc.)
///   to CSS3 `rgb()`/`rgba()`, and resolves `currentColor` to the element's computed `color`.
/// - Sets root `width`/`height` to the element's laid-out CSS dimensions.
pub fn serialize_svg_subtree(
    dom: &Dom,
    root_id: NodeId,
    content_w: f32,
    content_h: f32,
) -> Option<String> {
    serialize_svg_subtree_inner(dom, root_id, Some((content_w, content_h)), false)
}

fn serialize_svg_subtree_inner(
    dom: &Dom,
    root_id: NodeId,
    root_size: Option<(f32, f32)>,
    _zero_sized: bool,
) -> Option<String> {
    let root = dom.nodes.get(root_id)?;
    let NodeKind::Element(el) = &root.kind else {
        return None;
    };
    if el.raw_tag != "svg" {
        return None;
    }

    let mut xml = String::with_capacity(512);
    write_svg_node(dom, root_id, true, root_size, &mut xml);
    Some(xml)
}

/// Returns `true` if `overflow: visible` was explicitly authored via CSS rules / inline style
/// or via the SVG `overflow="visible"` attribute (as opposed to merely inheriting the initial
/// `visible` value when UA CSS does not set `svg { overflow: hidden }`).
fn has_explicit_overflow_visible(dom: &Dom, id: NodeId) -> bool {
    let Some(node) = dom.nodes.get(id) else {
        return false;
    };
    let Some(el) = node.as_element() else {
        return false;
    };
    if el
        .get_attr("overflow")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("visible"))
    {
        return true;
    }
    let Some(cv) = node.computed_values() else {
        return false;
    };
    let box_style = cv.get_box();
    if box_style.overflow_x != Overflow::Visible || box_style.overflow_y != Overflow::Visible {
        return false;
    }
    let guard = dom.shared_lock.read();
    let guards = StylesheetGuards::same(&guard);
    for rule_node in cv.rules().self_and_ancestors() {
        if rule_node.cascade_level().origin() == CascadeOrigin::UA {
            continue;
        }
        let Some(source) = rule_node.style_source() else {
            continue;
        };
        let level_important = rule_node.cascade_level().is_important();
        for (decl, importance) in source
            .read(rule_node.cascade_level().guard(&guards))
            .declaration_importance_iter()
        {
            if importance.important() != level_important {
                continue;
            }
            if let PropertyDeclarationId::Longhand(lh) = decl.id()
                && matches!(lh, LonghandId::OverflowX | LonghandId::OverflowY)
            {
                return true;
            }
        }
    }
    false
}

/// Author/inline CSS declarations matched by Stylo on a single SVG element.
struct AuthorRuleInfo {
    declared: LonghandIdSet,
    /// Winning raw `WithVariables` text for SVG length/dasharray properties in case
    /// unitless `calc(var(--progress) * 1)` was rejected by strict CSS length parsing.
    raw_dasharray: Option<String>,
    raw_dashoffset: Option<String>,
    raw_stroke_width: Option<String>,
}

fn collect_author_rule_info(dom: &Dom, cv: &ComputedValues) -> AuthorRuleInfo {
    let mut info = AuthorRuleInfo {
        declared: LonghandIdSet::new(),
        raw_dasharray: None,
        raw_dashoffset: None,
        raw_stroke_width: None,
    };
    let guard = dom.shared_lock.read();
    let guards = StylesheetGuards::same(&guard);
    // `self_and_ancestors()` walks highest-precedence rules first.
    for rule_node in cv.rules().self_and_ancestors() {
        if rule_node.cascade_level().origin() == CascadeOrigin::UA {
            continue;
        }
        let Some(source) = rule_node.style_source() else {
            continue;
        };
        let level_important = rule_node.cascade_level().is_important();
        for (decl, importance) in source
            .read(rule_node.cascade_level().guard(&guards))
            .declaration_importance_iter()
        {
            if importance.important() != level_important {
                continue;
            }
            if let PropertyDeclarationId::Longhand(lh) = decl.id() {
                let first_seen = !info.declared.contains(lh);
                info.declared.insert(lh);
                if first_seen
                    && matches!(*decl, PropertyDeclaration::WithVariables(_))
                    && matches!(
                        lh,
                        LonghandId::StrokeDasharray
                            | LonghandId::StrokeDashoffset
                            | LonghandId::StrokeWidth
                    )
                {
                    let mut raw_buf = String::new();
                    if decl.to_css(&mut raw_buf).is_ok() {
                        let raw_css = raw_buf.trim();
                        if !raw_css.is_empty() {
                            match lh {
                                LonghandId::StrokeDasharray if info.raw_dasharray.is_none() => {
                                    info.raw_dasharray = Some(raw_css.to_string());
                                }
                                LonghandId::StrokeDashoffset if info.raw_dashoffset.is_none() => {
                                    info.raw_dashoffset = Some(raw_css.to_string());
                                }
                                LonghandId::StrokeWidth if info.raw_stroke_width.is_none() => {
                                    info.raw_stroke_width = Some(raw_css.to_string());
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }
    info
}

#[inline]
fn format_srgb_css(abs: &AbsoluteColor) -> String {
    let srgb = abs.to_color_space(ColorSpace::Srgb);
    let r = (srgb.components.0.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (srgb.components.1.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (srgb.components.2.clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = srgb.alpha.clamp(0.0, 1.0);
    if a >= 0.999 {
        format!("rgb({r},{g},{b})")
    } else {
        format!("rgba({r},{g},{b},{a:.4})")
    }
}

#[inline]
fn normalize_svg_fragment_url(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(idx) = trimmed.find('#') {
        if trimmed.starts_with('#') || trimmed.starts_with("keel://localhost/") {
            return &trimmed[idx..];
        }
    }
    trimmed
}

fn format_svg_paint(
    paint: &style::values::computed::SVGPaint,
    cur_color: &AbsoluteColor,
) -> String {
    let base = match &paint.kind {
        GenericSVGPaintKind::None => "none".to_string(),
        GenericSVGPaintKind::Color(c) => {
            if c.is_currentcolor() {
                "currentColor".to_string()
            } else {
                format_srgb_css(&c.resolve_to_absolute(cur_color))
            }
        }
        GenericSVGPaintKind::PaintServer(url) => {
            let raw = match url {
                ComputedUrl::Valid(u) => u.as_str(),
                ComputedUrl::Invalid(s) => s.as_str(),
            };
            format!("url({})", normalize_svg_fragment_url(raw))
        }
        GenericSVGPaintKind::ContextFill => "context-fill".to_string(),
        GenericSVGPaintKind::ContextStroke => "context-stroke".to_string(),
    };
    match &paint.fallback {
        GenericSVGPaintFallback::Unset => base,
        GenericSVGPaintFallback::None => format!("{base} none"),
        GenericSVGPaintFallback::Color(c) => {
            format!("{base} {}", format_srgb_css(&c.resolve_to_absolute(cur_color)))
        }
    }
}

/// Looks up a CSS custom property (`--name`) on Stylo's `ComputedValues`.
fn lookup_custom_property(cv: &ComputedValues, raw_name: &str) -> Option<String> {
    let stripped = raw_name.strip_prefix("--")?;
    if stripped.is_empty() {
        return None;
    }
    let atom = style::Atom::from(stripped);
    cv.custom_properties().get_for_cssom(&atom)?;
    let val = cv.computed_value_to_string(PropertyDeclarationId::Custom(&atom));
    let trimmed = val.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Finds the byte index of the closing `)` matching the opening `(` at `open_paren`,
/// respecting nested parentheses and single/double quoted strings.
fn find_matching_paren(s: &str, open_paren: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = open_paren;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'\'' | b'"' => quote = Some(b),
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Splits `inner` (contents inside `var(...)`) at the first top-level comma into
/// `(property_name, optional_fallback)`.
fn split_var_args(inner: &str) -> (&str, Option<&str>) {
    let bytes = inner.as_bytes();
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'\'' | b'"' => quote = Some(b),
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    return (inner[..i].trim(), Some(inner[i + 1..].trim()));
                }
                _ => {}
            }
        }
        i += 1;
    }
    (inner.trim(), None)
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() || hb.len() < nb.len() {
        return false;
    }
    hb.windows(nb.len())
        .any(|w| w.iter().zip(nb).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

/// Recursively resolves all CSS `var(--name)` and `var(--name, fallback)` references
/// against `cv`'s Stylo custom properties map (with cycle and depth guards).
fn resolve_css_vars(input: &str, cv: &ComputedValues) -> String {
    if !contains_ascii_ci(input, "var(") {
        return input.to_string();
    }
    let mut stack = Vec::new();
    resolve_css_vars_inner(input, cv, 0, &mut stack)
}

fn resolve_css_vars_inner(
    input: &str,
    cv: &ComputedValues,
    depth: usize,
    stack: &mut Vec<String>,
) -> String {
    if depth >= 16 || !contains_ascii_ci(input, "var(") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 4 <= bytes.len()
            && bytes[i].eq_ignore_ascii_case(&b'v')
            && bytes[i + 1].eq_ignore_ascii_case(&b'a')
            && bytes[i + 2].eq_ignore_ascii_case(&b'r')
            && bytes[i + 3] == b'('
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'-'
                    || bytes[i - 1] == b'_'))
            && let Some(close) = find_matching_paren(input, i + 3)
        {
            let inner = &input[i + 4..close];
            let (raw_name, fallback) = split_var_args(inner);
            let resolved = if !raw_name.is_empty()
                && !stack.iter().any(|s| s == raw_name)
                && let Some(val) = lookup_custom_property(cv, raw_name)
            {
                stack.push(raw_name.to_string());
                let sub = resolve_css_vars_inner(&val, cv, depth + 1, stack);
                stack.pop();
                Some(sub)
            } else {
                fallback.map(|fb| resolve_css_vars_inner(fb, cv, depth + 1, stack))
            };
            if let Some(r) = resolved {
                out.push_str(&r);
            }
            i = close + 1;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Evaluates simple arithmetic `calc(...)` expressions (including unitless SVG `<number>`
/// expressions like `calc(39 * 1)` used in `stroke-dasharray`) after `var()` substitution.
fn resolve_calc_expressions(input: &str) -> String {
    if !contains_ascii_ci(input, "calc(") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 5 <= bytes.len()
            && bytes[i..i + 5].eq_ignore_ascii_case(b"calc(")
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'-'
                    || bytes[i - 1] == b'_'))
            && let Some(close) = find_matching_paren(input, i + 4)
        {
            let inner = &input[i + 5..close];
            if let Some((val, unit)) = eval_simple_calc(inner) {
                if (val - val.round()).abs() < 1e-4 {
                    out.push_str(&format!("{}", val.round() as i64));
                } else {
                    out.push_str(&format!("{val:.4}"));
                }
                if let Some(u) = unit {
                    out.push_str(u);
                }
            } else {
                out.push_str(&input[i..=close]);
            }
            i = close + 1;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

struct CalcParser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl<'a> CalcParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.s.len() && self.s[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse_expr(&mut self) -> Option<(f32, Option<&'a str>)> {
        let (mut lhs, mut unit) = self.parse_term()?;
        loop {
            self.skip_ws();
            let op = match self.s.get(self.pos).copied() {
                Some(b'+') => b'+',
                Some(b'-') => b'-',
                _ => break,
            };
            self.pos += 1;
            let (rhs, rhs_unit) = self.parse_term()?;
            if unit.is_none() {
                unit = rhs_unit;
            } else if rhs_unit.is_some() && rhs_unit != unit {
                return None;
            }
            lhs = if op == b'+' { lhs + rhs } else { lhs - rhs };
        }
        Some((lhs, unit))
    }

    fn parse_term(&mut self) -> Option<(f32, Option<&'a str>)> {
        let (mut lhs, mut unit) = self.parse_factor()?;
        loop {
            self.skip_ws();
            let op = match self.s.get(self.pos).copied() {
                Some(b'*') => b'*',
                Some(b'/') => b'/',
                _ => break,
            };
            self.pos += 1;
            let (rhs, rhs_unit) = self.parse_factor()?;
            if op == b'*' {
                if unit.is_some() && rhs_unit.is_some() {
                    return None;
                }
                unit = unit.or(rhs_unit);
                lhs *= rhs;
            } else {
                if rhs.abs() < 1e-12 || rhs_unit.is_some() {
                    return None;
                }
                lhs /= rhs;
            }
        }
        Some((lhs, unit))
    }

    fn parse_factor(&mut self) -> Option<(f32, Option<&'a str>)> {
        self.skip_ws();
        if self.pos >= self.s.len() {
            return None;
        }
        if self.s[self.pos] == b'(' {
            self.pos += 1;
            let val = self.parse_expr()?;
            self.skip_ws();
            if self.s.get(self.pos) != Some(&b')') {
                return None;
            }
            self.pos += 1;
            return Some(val);
        }
        let start = self.pos;
        if matches!(self.s[self.pos], b'+' | b'-') {
            self.pos += 1;
        }
        let mut saw_digit = false;
        while self.pos < self.s.len() && self.s[self.pos].is_ascii_digit() {
            saw_digit = true;
            self.pos += 1;
        }
        if self.pos < self.s.len() && self.s[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < self.s.len() && self.s[self.pos].is_ascii_digit() {
                saw_digit = true;
                self.pos += 1;
            }
        }
        if !saw_digit {
            return None;
        }
        let num_str = std::str::from_utf8(&self.s[start..self.pos]).ok()?;
        let num = num_str.parse::<f32>().ok()?;
        let unit_start = self.pos;
        if self.pos < self.s.len() && self.s[self.pos] == b'%' {
            self.pos += 1;
        } else {
            while self.pos < self.s.len() && self.s[self.pos].is_ascii_alphabetic() {
                self.pos += 1;
            }
        }
        let unit = if self.pos > unit_start {
            Some(std::str::from_utf8(&self.s[unit_start..self.pos]).ok()?)
        } else {
            None
        };
        Some((num, unit))
    }
}

fn eval_simple_calc(inner: &str) -> Option<(f32, Option<&str>)> {
    let mut p = CalcParser {
        s: inner.as_bytes(),
        pos: 0,
    };
    let res = p.parse_expr()?;
    p.skip_ws();
    if p.pos == p.s.len() && res.0.is_finite() {
        Some(res)
    } else {
        None
    }
}

/// Normalizes an SVG color/paint value string for `usvg` (`svgtypes` only supports CSS3 colors):
/// - Resolves `currentColor` against Stylo's computed `color`.
/// - Converts CSS Color 4 syntax (`oklch(...)`, `lab(...)`, `color-mix(...)`, space-separated
///   `rgb(r g b / a)`, etc.) via Stylo's own CSS color parser into CSS3 `rgb()`/`rgba()`.
fn normalize_svg_color_value(raw: &str, cv: &ComputedValues, url_data: &UrlExtraData) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("context-fill")
        || trimmed.eq_ignore_ascii_case("context-stroke")
    {
        return trimmed.to_string();
    }
    if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("url(") {
        if let Some(close) = find_matching_paren(trimmed, 3) {
            let inside = trimmed[4..close].trim().trim_matches(|c| c == '"' || c == '\'');
            let norm = normalize_svg_fragment_url(inside);
            let rest = trimmed[close + 1..].trim();
            if rest.is_empty() {
                return format!("url({norm})");
            }
            let norm_rest = normalize_svg_color_value(rest, cv, url_data);
            return format!("url({norm}) {norm_rest}");
        }
        return trimmed.to_string();
    }
    if trimmed.eq_ignore_ascii_case("currentcolor") {
        return "currentColor".to_string();
    }
    // Check if the value uses modern CSS Color 4 syntax unsupported by `svgtypes`.
    let needs_stylo_color_norm = contains_ascii_ci(trimmed, "oklch(")
        || contains_ascii_ci(trimmed, "oklab(")
        || contains_ascii_ci(trimmed, "lab(")
        || contains_ascii_ci(trimmed, "lch(")
        || contains_ascii_ci(trimmed, "color-mix(")
        || contains_ascii_ci(trimmed, "color(")
        || contains_ascii_ci(trimmed, "hwb(")
        || contains_ascii_ci(trimmed, "light-dark(")
        || ((trimmed.contains('/') || !trimmed.contains(','))
            && (contains_ascii_ci(trimmed, "rgb(")
                || contains_ascii_ci(trimmed, "rgba(")
                || contains_ascii_ci(trimmed, "hsl(")
                || contains_ascii_ci(trimmed, "hsla(")));
    if !needs_stylo_color_norm {
        return trimmed.to_string();
    }
    let decl_str = format!("color: {trimmed}");
    let block = parse_style_attribute(
        &decl_str,
        url_data,
        None,
        QuirksMode::NoQuirks,
        CssRuleType::Style,
    );
    for decl in block.declarations() {
        if let PropertyDeclaration::Color(ref specified) = *decl
            && let Ok(computed) = specified.0.to_computed_color(None)
        {
            let cur_color = cv.slow_clone_color();
            let abs = computed.resolve_to_absolute(&cur_color);
            return format_srgb_css(&abs);
        }
    }
    trimmed.to_string()
}

#[inline]
fn is_svg_color_attr(xml_name: &str) -> bool {
    matches!(
        xml_name,
        "fill" | "stroke" | "color" | "stop-color" | "flood-color" | "lighting-color"
    )
}

#[inline]
fn is_root_compositor_owned_prop(prop_lower: &str) -> bool {
    matches!(
        prop_lower,
        "width"
            | "height"
            | "min-width"
            | "max-width"
            | "min-height"
            | "max-height"
            | "opacity"
            | "transform"
            | "transform-origin"
            | "translate"
            | "rotate"
            | "scale"
            | "display"
            | "visibility"
            | "overflow"
            | "overflow-x"
            | "overflow-y"
            | "position"
            | "left"
            | "top"
            | "right"
            | "bottom"
            | "z-index"
            | "pointer-events"
            | "margin"
            | "margin-top"
            | "margin-right"
            | "margin-bottom"
            | "margin-left"
            | "padding"
            | "padding-top"
            | "padding-right"
            | "padding-bottom"
            | "padding-left"
    )
}

/// Splits a CSS inline `style="..."` string into `(property, value)` pairs, respecting
/// parentheses and quoted strings.
fn split_inline_style_decls(style_str: &str) -> Vec<(&str, &str)> {
    let bytes = style_str.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = 0usize;
    while i <= bytes.len() {
        let at_end = i == bytes.len();
        let is_sep = if at_end {
            true
        } else {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                false
            } else {
                match b {
                    b'\'' | b'"' => {
                        quote = Some(b);
                        false
                    }
                    b'(' => {
                        depth += 1;
                        false
                    }
                    b')' => {
                        depth = depth.saturating_sub(1);
                        false
                    }
                    b';' if depth == 0 => true,
                    _ => false,
                }
            }
        };
        if is_sep {
            let chunk = style_str[start..i].trim();
            if let Some((k, v)) = chunk.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                if !k.is_empty() && !v.is_empty() {
                    out.push((k, v));
                }
            }
            start = i + 1;
        }
        i += 1;
    }
    out
}

/// Computes a 2D affine matrix `[m00, m01, m10, m11, tx, ty]` for an SVG descendant element's
/// CSS `translate`/`rotate`/`scale`/`transform` properties (in CSS Transforms Level 2 order).
fn extract_svg_child_css_transform(cv: &ComputedValues) -> Option<[f32; 6]> {
    let box_style = cv.get_box();
    let mul = |a: [f32; 6], b: [f32; 6]| -> [f32; 6] {
        [
            a[0] * b[0] + a[2] * b[1],
            a[1] * b[0] + a[3] * b[1],
            a[0] * b[2] + a[2] * b[3],
            a[1] * b[2] + a[3] * b[3],
            a[0] * b[4] + a[2] * b[5] + a[4],
            a[1] * b[4] + a[3] * b[5] + a[5],
        ]
    };
    let mut m = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut has_any = false;

    if let GenericTranslate::Translate(ref tx, ref ty, _) = box_style.translate {
        let dx = tx.resolve(Length::new(0.0)).px();
        let dy = ty.resolve(Length::new(0.0)).px();
        if dx.abs() > 1e-4 || dy.abs() > 1e-4 {
            m = mul(m, [1.0, 0.0, 0.0, 1.0, dx, dy]);
            has_any = true;
        }
    }
    match box_style.rotate {
        GenericRotate::Rotate(angle) => {
            let rad = angle.radians();
            if rad.abs() > 1e-6 {
                let (s, c) = rad.sin_cos();
                m = mul(m, [c, s, -s, c, 0.0, 0.0]);
                has_any = true;
            }
        }
        GenericRotate::Rotate3D(_, _, z, angle) if z.abs() > 1e-4 => {
            let rad = angle.radians() * z.signum();
            if rad.abs() > 1e-6 {
                let (s, c) = rad.sin_cos();
                m = mul(m, [c, s, -s, c, 0.0, 0.0]);
                has_any = true;
            }
        }
        _ => {}
    }
    if let GenericScale::Scale(sx, sy, _) = box_style.scale {
        if (sx - 1.0).abs() > 1e-4 || (sy - 1.0).abs() > 1e-4 {
            m = mul(m, [sx, 0.0, 0.0, sy, 0.0, 0.0]);
            has_any = true;
        }
    }
    for op in box_style.transform.0.iter() {
        let step = match op {
            GenericTransformOperation::Matrix(mat) => {
                [mat.a, mat.b, mat.c, mat.d, mat.e, mat.f]
            }
            GenericTransformOperation::Matrix3D(mat) => {
                [mat.m11, mat.m12, mat.m21, mat.m22, mat.m41, mat.m42]
            }
            GenericTransformOperation::Translate(tx, ty) => [
                1.0,
                0.0,
                0.0,
                1.0,
                tx.resolve(Length::new(0.0)).px(),
                ty.resolve(Length::new(0.0)).px(),
            ],
            GenericTransformOperation::TranslateX(tx) => {
                [1.0, 0.0, 0.0, 1.0, tx.resolve(Length::new(0.0)).px(), 0.0]
            }
            GenericTransformOperation::TranslateY(ty) => {
                [1.0, 0.0, 0.0, 1.0, 0.0, ty.resolve(Length::new(0.0)).px()]
            }
            GenericTransformOperation::Translate3D(tx, ty, _) => [
                1.0,
                0.0,
                0.0,
                1.0,
                tx.resolve(Length::new(0.0)).px(),
                ty.resolve(Length::new(0.0)).px(),
            ],
            GenericTransformOperation::Scale(sx, sy) => [*sx, 0.0, 0.0, *sy, 0.0, 0.0],
            GenericTransformOperation::ScaleX(sx) => [*sx, 0.0, 0.0, 1.0, 0.0, 0.0],
            GenericTransformOperation::ScaleY(sy) => [1.0, 0.0, 0.0, *sy, 0.0, 0.0],
            GenericTransformOperation::Scale3D(sx, sy, _) => [*sx, 0.0, 0.0, *sy, 0.0, 0.0],
            GenericTransformOperation::Rotate(angle)
            | GenericTransformOperation::RotateZ(angle) => {
                let (s, c) = angle.radians().sin_cos();
                [c, s, -s, c, 0.0, 0.0]
            }
            GenericTransformOperation::Rotate3D(_, _, z, angle) if z.abs() > 1e-4 => {
                let (s, c) = (angle.radians() * z.signum()).sin_cos();
                [c, s, -s, c, 0.0, 0.0]
            }
            GenericTransformOperation::Skew(ax, ay) => {
                [1.0, ay.radians().tan(), ax.radians().tan(), 1.0, 0.0, 0.0]
            }
            GenericTransformOperation::SkewX(ax) => {
                [1.0, 0.0, ax.radians().tan(), 1.0, 0.0, 0.0]
            }
            GenericTransformOperation::SkewY(ay) => {
                [1.0, ay.radians().tan(), 0.0, 1.0, 0.0, 0.0]
            }
            _ => continue,
        };
        m = mul(m, step);
        has_any = true;
    }

    if !has_any {
        return None;
    }
    let is_identity = (m[0] - 1.0).abs() < 1e-5
        && m[1].abs() < 1e-5
        && m[2].abs() < 1e-5
        && (m[3] - 1.0).abs() < 1e-5
        && m[4].abs() < 1e-4
        && m[5].abs() < 1e-4;
    if is_identity { None } else { Some(m) }
}

/// Appends Stylo's computed SVG/CSS properties onto `style_buf` for an element in an `<svg>` subtree.
///
/// - For any property explicitly declared by author/inline CSS rules (`info.declared`), emits
///   Stylo's cascaded & computed value (winning over presentation attributes per CSS/SVG rules).
/// - On the `<svg>` root (`is_root == true`), also forwards inherited SVG paint/stroke/color
///   properties coming from ancestor HTML elements outside `<svg>` when they differ from Stylo's
///   initial defaults and aren't set via presentation attributes, while omitting layout/compositor
///   properties (`transform`, `opacity`, `width`, `height`, `visibility`, `display`) already
///   handled by `keel-layout` + `CompositorLayer`.
fn append_stylo_svg_styles(
    dom: &Dom,
    el: &keel_dom::ElementNode,
    cv: &ComputedValues,
    is_root: bool,
    style_buf: &mut String,
) {
    let info = collect_author_rule_info(dom, cv);
    let d = &info.declared;
    let cur_color = cv.slow_clone_color();
    let svg_inh = cv.get_inherited_svg();

    let push_decl = |buf: &mut String, name: &str, val: &str| {
        if val.is_empty() {
            return;
        }
        if !buf.is_empty() && !buf.ends_with(';') {
            buf.push(';');
        }
        buf.push_str(name);
        buf.push(':');
        buf.push_str(val);
    };

    // `color`: always emit on `<svg>` root (unless author set explicit `color` attr without CSS
    // `color` rule), and on any descendant that declared `color` in CSS so `currentColor` matches.
    let has_color_attr = el.attrs.iter().any(|a| a.raw_name == "color");
    if d.contains(LonghandId::Color) || (is_root && !has_color_attr) {
        let c = format_srgb_css(&cur_color);
        push_decl(style_buf, "color", &c);
    }

    // `fill`
    let has_fill_attr = el.attrs.iter().any(|a| a.raw_name == "fill");
    let root_inherited_fill =
        is_root && !has_fill_attr && svg_inh.fill != style::values::computed::SVGPaint::BLACK;
    if d.contains(LonghandId::Fill) || root_inherited_fill {
        let v = format_svg_paint(&svg_inh.fill, &cur_color);
        push_decl(style_buf, "fill", &v);
    }

    // `fill-opacity`
    let has_fill_op_attr = el
        .attrs
        .iter()
        .any(|a| matches!(a.raw_name.as_str(), "fill-opacity" | "fillopacity"));
    let root_inherited_fill_op = is_root
        && !has_fill_op_attr
        && svg_inh.fill_opacity != GenericSVGOpacity::Opacity(1.0);
    if d.contains(LonghandId::FillOpacity) || root_inherited_fill_op {
        if let GenericSVGOpacity::Opacity(op) = svg_inh.fill_opacity {
            push_decl(style_buf, "fill-opacity", &format!("{}", op.clamp(0.0, 1.0)));
        }
    }

    // `fill-rule`
    let has_fill_rule_attr = el
        .attrs
        .iter()
        .any(|a| matches!(a.raw_name.as_str(), "fill-rule" | "fillrule"));
    if d.contains(LonghandId::FillRule)
        || (is_root
            && !has_fill_rule_attr
            && cv.computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::FillRule))
                != "nonzero")
    {
        let v = cv.computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::FillRule));
        push_decl(style_buf, "fill-rule", &v);
    }

    // `stroke`
    let has_stroke_attr = el.attrs.iter().any(|a| a.raw_name == "stroke");
    let root_inherited_stroke = is_root
        && !has_stroke_attr
        && svg_inh.stroke != style::values::computed::SVGPaint::default();
    if d.contains(LonghandId::Stroke) || root_inherited_stroke {
        let v = format_svg_paint(&svg_inh.stroke, &cur_color);
        push_decl(style_buf, "stroke", &v);
    }

    // `stroke-opacity`
    let has_stroke_op_attr = el
        .attrs
        .iter()
        .any(|a| matches!(a.raw_name.as_str(), "stroke-opacity" | "strokeopacity"));
    let root_inherited_stroke_op = is_root
        && !has_stroke_op_attr
        && svg_inh.stroke_opacity != GenericSVGOpacity::Opacity(1.0);
    if d.contains(LonghandId::StrokeOpacity) || root_inherited_stroke_op {
        if let GenericSVGOpacity::Opacity(op) = svg_inh.stroke_opacity {
            push_decl(
                style_buf,
                "stroke-opacity",
                &format!("{}", op.clamp(0.0, 1.0)),
            );
        }
    }

    // `stroke-width`
    let has_sw_attr = el
        .attrs
        .iter()
        .any(|a| matches!(a.raw_name.as_str(), "stroke-width" | "strokewidth"));
    let root_inherited_sw = is_root
        && !has_sw_attr
        && svg_inh.stroke_width != style::values::computed::SVGWidth::one();
    if d.contains(LonghandId::StrokeWidth) || root_inherited_sw {
        let mut val =
            cv.computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::StrokeWidth));
        if svg_inh.stroke_width == style::values::computed::SVGWidth::one()
            && let Some(ref raw) = info.raw_stroke_width
        {
            let resolved = resolve_calc_expressions(&resolve_css_vars(raw, cv));
            if !resolved.trim().is_empty() {
                val = resolved;
            }
        }
        push_decl(style_buf, "stroke-width", &val);
    }

    // `stroke-dasharray`
    let has_sd_attr = el
        .attrs
        .iter()
        .any(|a| matches!(a.raw_name.as_str(), "stroke-dasharray" | "strokedasharray"));
    let dasharray_is_empty = matches!(
        svg_inh.stroke_dasharray,
        GenericSVGStrokeDashArray::Values(ref slice) if slice.is_empty()
    );
    if d.contains(LonghandId::StrokeDasharray) || (is_root && !has_sd_attr && !dasharray_is_empty) {
        let mut val = cv.computed_value_to_string(PropertyDeclarationId::Longhand(
            LonghandId::StrokeDasharray,
        ));
        // If Stylo dropped a unitless `calc(var(--progress) * 1) 100` expression back to `none`,
        // resolve `var()` and evaluate the numeric `calc()` directly from the winning declaration.
        if dasharray_is_empty
            && let Some(ref raw) = info.raw_dasharray
            && !raw.eq_ignore_ascii_case("none")
        {
            let resolved = resolve_calc_expressions(&resolve_css_vars(raw, cv));
            if !resolved.trim().is_empty() {
                val = resolved;
            }
        }
        push_decl(style_buf, "stroke-dasharray", &val);
    }

    // `stroke-dashoffset`
    let has_sdo_attr = el
        .attrs
        .iter()
        .any(|a| matches!(a.raw_name.as_str(), "stroke-dashoffset" | "strokedashoffset"));
    let root_inherited_sdo = is_root
        && !has_sdo_attr
        && svg_inh.stroke_dashoffset != style::values::computed::SVGLength::zero();
    if d.contains(LonghandId::StrokeDashoffset) || root_inherited_sdo {
        let mut val = cv.computed_value_to_string(PropertyDeclarationId::Longhand(
            LonghandId::StrokeDashoffset,
        ));
        if matches!(
            svg_inh.stroke_dashoffset,
            GenericSVGLength::LengthPercentage(ref lp) if lp.resolve(Length::new(0.0)).px().abs() < 1e-6
        ) && let Some(ref raw) = info.raw_dashoffset
        {
            let resolved = resolve_calc_expressions(&resolve_css_vars(raw, cv));
            if !resolved.trim().is_empty() {
                val = resolved;
            }
        }
        push_decl(style_buf, "stroke-dashoffset", &val);
    }

    // `stroke-linecap`, `stroke-linejoin`, `stroke-miterlimit`
    let has_lc_attr = el
        .attrs
        .iter()
        .any(|a| matches!(a.raw_name.as_str(), "stroke-linecap" | "strokelinecap"));
    if d.contains(LonghandId::StrokeLinecap)
        || (is_root
            && !has_lc_attr
            && svg_inh.stroke_linecap != style::values::computed::StrokeLinecap::Butt)
    {
        let v =
            cv.computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::StrokeLinecap));
        push_decl(style_buf, "stroke-linecap", &v);
    }
    let has_lj_attr = el
        .attrs
        .iter()
        .any(|a| matches!(a.raw_name.as_str(), "stroke-linejoin" | "strokelinejoin"));
    if d.contains(LonghandId::StrokeLinejoin)
        || (is_root
            && !has_lj_attr
            && svg_inh.stroke_linejoin != style::values::computed::StrokeLinejoin::Miter)
    {
        let v = cv
            .computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::StrokeLinejoin));
        push_decl(style_buf, "stroke-linejoin", &v);
    }
    if d.contains(LonghandId::StrokeMiterlimit) {
        let v = cv.computed_value_to_string(PropertyDeclarationId::Longhand(
            LonghandId::StrokeMiterlimit,
        ));
        push_decl(style_buf, "stroke-miterlimit", &v);
    }

    // Typography properties (`font-size`, `font-family`, `font-weight`, `font-style`, spacing)
    if d.contains(LonghandId::FontSize) {
        let px = cv.get_font().font_size.computed_size().px();
        push_decl(style_buf, "font-size", &format!("{px}px"));
    }
    if d.contains(LonghandId::FontFamily) {
        let v =
            cv.computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::FontFamily));
        push_decl(style_buf, "font-family", &v);
    }
    if d.contains(LonghandId::FontWeight) {
        let v =
            cv.computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::FontWeight));
        push_decl(style_buf, "font-weight", &v);
    }
    if d.contains(LonghandId::FontStyle) {
        let v =
            cv.computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::FontStyle));
        push_decl(style_buf, "font-style", &v);
    }
    if d.contains(LonghandId::LetterSpacing) {
        let v = cv
            .computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::LetterSpacing));
        push_decl(style_buf, "letter-spacing", &v);
    }
    if d.contains(LonghandId::WordSpacing) {
        let v =
            cv.computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::WordSpacing));
        push_decl(style_buf, "word-spacing", &v);
    }

    // Descendant-only visual & geometry CSS properties (`opacity`, `visibility`, `mix-blend-mode`,
    // `transform`, `clip-path`, `cx`/`cy`/`r`/`rx`/`ry`/`x`/`y`/`d`). On `<svg>` root,
    // `opacity`, `visibility`, and `transform` are already handled by `SceneBuilder` / `CompositorLayer`.
    if !is_root {
        if d.contains(LonghandId::Opacity) {
            let op = cv.get_effects().opacity.clamp(0.0, 1.0);
            push_decl(style_buf, "opacity", &format!("{op}"));
        }
        if d.contains(LonghandId::Visibility) {
            let v = cv
                .computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::Visibility));
            push_decl(style_buf, "visibility", &v);
        }
        if d.contains(LonghandId::MixBlendMode) {
            let v = cv.computed_value_to_string(PropertyDeclarationId::Longhand(
                LonghandId::MixBlendMode,
            ));
            push_decl(style_buf, "mix-blend-mode", &v);
        }
        if d.contains(LonghandId::Transform)
            || d.contains(LonghandId::Translate)
            || d.contains(LonghandId::Rotate)
            || d.contains(LonghandId::Scale)
        {
            if let Some(m) = extract_svg_child_css_transform(cv) {
                push_decl(
                    style_buf,
                    "transform",
                    &format!(
                        "matrix({},{},{},{},{},{})",
                        m[0], m[1], m[2], m[3], m[4], m[5]
                    ),
                );
            }
        }
        if d.contains(LonghandId::TransformOrigin) {
            let v = cv.computed_value_to_string(PropertyDeclarationId::Longhand(
                LonghandId::TransformOrigin,
            ));
            push_decl(style_buf, "transform-origin", &v);
        }
        if d.contains(LonghandId::ClipPath) {
            let v =
                cv.computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::ClipPath));
            let norm = if v.starts_with("url(") && v.ends_with(')') {
                let inner = v[4..v.len() - 1].trim().trim_matches(|c| c == '"' || c == '\'');
                format!("url({})", normalize_svg_fragment_url(inner))
            } else {
                v
            };
            push_decl(style_buf, "clip-path", &norm);
        }
    }
}

fn write_svg_node(
    dom: &Dom,
    id: NodeId,
    is_root: bool,
    root_size: Option<(f32, f32)>,
    out: &mut String,
) {
    let Some(node) = dom.nodes.get(id) else {
        return;
    };
    match &node.kind {
        NodeKind::Text(s) => {
            escape_xml_text(s, out);
        }
        NodeKind::Element(el) => {
            let cv = node.computed_values();
            if !is_root
                && (node.taffy_style.display == taffy::Display::None
                    || cv
                        .as_deref()
                        .is_some_and(|c| c.get_box().display.is_none()))
            {
                return;
            }
            let tag = canonical_svg_tag(&el.raw_tag);
            out.push('<');
            out.push_str(tag);

            if is_root {
                let has_xmlns = el.attrs.iter().any(|a| a.raw_name == "xmlns");
                if !has_xmlns {
                    out.push_str(" xmlns=\"http://www.w3.org/2000/svg\"");
                }
                let has_xlink = el.attrs.iter().any(|a| a.raw_name == "xmlns:xlink");
                if !has_xlink {
                    out.push_str(" xmlns:xlink=\"http://www.w3.org/1999/xlink\"");
                }
                if let Some((w, h)) = root_size {
                    out.push_str(&format!(" width=\"{w}\" height=\"{h}\""));
                }
            }

            let mut merged_style = String::new();
            for attr in &el.attrs {
                let raw = attr.raw_name.as_str();
                if is_root && matches!(raw, "width" | "height") && root_size.is_some() {
                    continue;
                }
                if raw == "style" {
                    // Process inline `style` declarations: resolve `var(--...)` / `calc(...)`
                    // and CSS Color 4 values, keeping SVG properties Stylo doesn't parse in Servo
                    // mode (like `text-anchor`, `stop-color`, `dominant-baseline`), while stripping
                    // root layout/compositor properties already handled by `CompositorLayer`.
                    for (prop, val) in split_inline_style_decls(&attr.value) {
                        let prop_lower = prop.to_ascii_lowercase();
                        if prop_lower.starts_with("--") {
                            continue;
                        }
                        if is_root && is_root_compositor_owned_prop(&prop_lower) {
                            continue;
                        }
                        let mut resolved = if let Some(ref c) = cv {
                            resolve_css_vars(val, c)
                        } else {
                            val.to_string()
                        };
                        if matches!(
                            prop_lower.as_str(),
                            "stroke-dasharray" | "stroke-dashoffset" | "stroke-width"
                        ) {
                            resolved = resolve_calc_expressions(&resolved);
                        }
                        if let Some(ref c) = cv
                            && is_svg_color_attr(&prop_lower)
                        {
                            resolved = normalize_svg_color_value(&resolved, c, &dom.url_extra_data);
                        }
                        let trimmed = resolved.trim();
                        if !trimmed.is_empty() {
                            if !merged_style.is_empty() {
                                merged_style.push(';');
                            }
                            merged_style.push_str(prop);
                            merged_style.push(':');
                            merged_style.push_str(trimmed);
                        }
                    }
                    continue;
                }

                let xml_name = canonical_svg_attr(raw);
                let val_cow: std::borrow::Cow<'_, str> = if let Some(ref c) = cv {
                    let needs_var = contains_ascii_ci(&attr.value, "var(");
                    let is_color = is_svg_color_attr(xml_name);
                    let needs_calc = matches!(
                        xml_name,
                        "stroke-dasharray" | "stroke-dashoffset" | "stroke-width"
                    ) && contains_ascii_ci(&attr.value, "calc(");
                    if needs_var || is_color || needs_calc {
                        let mut v = if needs_var {
                            resolve_css_vars(&attr.value, c)
                        } else {
                            attr.value.clone()
                        };
                        if matches!(
                            xml_name,
                            "stroke-dasharray" | "stroke-dashoffset" | "stroke-width"
                        ) && contains_ascii_ci(&v, "calc(")
                        {
                            v = resolve_calc_expressions(&v);
                        }
                        if is_color {
                            v = normalize_svg_color_value(&v, c, &dom.url_extra_data);
                        }
                        std::borrow::Cow::Owned(v)
                    } else {
                        std::borrow::Cow::Borrowed(&attr.value)
                    }
                } else {
                    std::borrow::Cow::Borrowed(&attr.value)
                };

                out.push(' ');
                out.push_str(xml_name);
                out.push_str("=\"");
                escape_xml_attr(&val_cow, out);
                out.push('"');
            }

            // Append Stylo's computed CSS stylesheet + inline declarations last so Stylo's full
            // cascade (selectors, @layer, specificity, !important, custom properties, calc) wins
            // over presentation attributes and uncomputed raw inline declarations.
            if let Some(ref c) = cv {
                append_stylo_svg_styles(dom, el, c, is_root, &mut merged_style);
            }

            if !merged_style.is_empty() {
                out.push_str(" style=\"");
                escape_xml_attr(&merged_style, out);
                out.push('"');
            }

            if node.children.is_empty() {
                out.push_str("/>");
            } else {
                out.push('>');
                for &child in &node.children {
                    write_svg_node(dom, child, false, None, out);
                }
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
        }
        NodeKind::Comment(_) | NodeKind::Document => {}
    }
}

fn canonical_svg_tag(lower: &str) -> &str {
    match lower {
        "lineargradient" => "linearGradient",
        "radialgradient" => "radialGradient",
        "clippath" => "clipPath",
        "textpath" => "textPath",
        "foreignobject" => "foreignObject",
        "fegaussianblur" => "feGaussianBlur",
        "feoffset" => "feOffset",
        "feblend" => "feBlend",
        "fecolormatrix" => "feColorMatrix",
        "feflood" => "feFlood",
        "fecomposite" => "feComposite",
        "femerge" => "feMerge",
        "femergenode" => "feMergeNode",
        "fedropshadow" => "feDropShadow",
        "fecomponenttransfer" => "feComponentTransfer",
        "fefuncr" => "feFuncR",
        "fefuncg" => "feFuncG",
        "fefuncb" => "feFuncB",
        "fefunca" => "feFuncA",
        "feimage" => "feImage",
        "femorphology" => "feMorphology",
        "fetile" => "feTile",
        "feturbulence" => "feTurbulence",
        "fedisplacementmap" => "feDisplacementMap",
        "feconvolvematrix" => "feConvolveMatrix",
        "fediffuselighting" => "feDiffuseLighting",
        "fespecularlighting" => "feSpecularLighting",
        "fedistantlight" => "feDistantLight",
        "fepointlight" => "fePointLight",
        "fespotlight" => "feSpotLight",
        "animatetransform" => "animateTransform",
        "animatemotion" => "animateMotion",
        _ => lower,
    }
}

fn canonical_svg_attr(lower: &str) -> &str {
    match lower {
        // CamelCase SVG specification attributes
        "viewbox" => "viewBox",
        "preserveaspectratio" => "preserveAspectRatio",
        "gradientunits" => "gradientUnits",
        "gradienttransform" => "gradientTransform",
        "spreadmethod" => "spreadMethod",
        "clippathunits" => "clipPathUnits",
        "maskunits" => "maskUnits",
        "maskcontentunits" => "maskContentUnits",
        "patternunits" => "patternUnits",
        "patterncontentunits" => "patternContentUnits",
        "patterntransform" => "patternTransform",
        "markerwidth" => "markerWidth",
        "markerheight" => "markerHeight",
        "markerunits" => "markerUnits",
        "refx" => "refX",
        "refy" => "refY",
        "stddeviation" => "stdDeviation",
        "basefrequency" => "baseFrequency",
        "numoctaves" => "numOctaves",
        "startoffset" => "startOffset",
        "textlength" => "textLength",
        "lengthadjust" => "lengthAdjust",
        "pathlength" => "pathLength",
        "tablevalues" => "tableValues",
        "kernelmatrix" => "kernelMatrix",
        "kernelunitlength" => "kernelUnitLength",
        "surfacescale" => "surfaceScale",
        "specularconstant" => "specularConstant",
        "specularexponent" => "specularExponent",
        "limitingconeangle" => "limitingConeAngle",
        "pointsatx" => "pointsAtX",
        "pointsaty" => "pointsAtY",
        "pointsatz" => "pointsAtZ",
        "edgemode" => "edgeMode",
        "stitchtiles" => "stitchTiles",
        "xchannelselector" => "xChannelSelector",
        "ychannelselector" => "yChannelSelector",
        "filterunits" => "filterUnits",
        "primitiveunits" => "primitiveUnits",
        "xlinkhref" => "xlink:href",
        // React/JSX camelCase presentation attributes -> canonical SVG kebab-case
        "strokewidth" => "stroke-width",
        "strokelinecap" => "stroke-linecap",
        "strokelinejoin" => "stroke-linejoin",
        "strokedasharray" => "stroke-dasharray",
        "strokedashoffset" => "stroke-dashoffset",
        "strokemiterlimit" => "stroke-miterlimit",
        "strokeopacity" => "stroke-opacity",
        "fillrule" => "fill-rule",
        "fillopacity" => "fill-opacity",
        "cliprule" => "clip-rule",
        "clippath" => "clip-path",
        "stopcolor" => "stop-color",
        "stopopacity" => "stop-opacity",
        "textanchor" => "text-anchor",
        "dominantbaseline" => "dominant-baseline",
        "alignmentbaseline" => "alignment-baseline",
        "fontfamily" => "font-family",
        "fontsize" => "font-size",
        "fontweight" => "font-weight",
        "fontstyle" => "font-style",
        "letterspacing" => "letter-spacing",
        "wordspacing" => "word-spacing",
        "textdecoration" => "text-decoration",
        "vectoreffect" => "vector-effect",
        "shaperendering" => "shape-rendering",
        "paintorder" => "paint-order",
        "mixblendmode" => "mix-blend-mode",
        "floodcolor" => "flood-color",
        "floodopacity" => "flood-opacity",
        "lightingcolor" => "lighting-color",
        "colorinterpolation" => "color-interpolation",
        "colorinterpolationfilters" => "color-interpolation-filters",
        "markerstart" => "marker-start",
        "markermid" => "marker-mid",
        "markerend" => "marker-end",
        _ => lower,
    }
}

fn escape_xml_attr(val: &str, out: &mut String) {
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

fn escape_xml_text(val: &str, out: &mut String) {
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn decode_base64_str(payload: &str) -> Option<Vec<u8>> {
    let cleaned: String = payload
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .ok()
}

fn decode_raster_bytes(bytes: &[u8], key: u64) -> Option<DecodedImage> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let dyn_img = reader.decode().ok()?;
    let rgba_img = dyn_img.to_rgba8();
    let (width, height) = rgba_img.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some(DecodedImage {
        key,
        width,
        height,
        rgba: Arc::from(rgba_img.into_raw().into_boxed_slice()),
        premultiplied: false,
    })
}

fn percent_decode_str(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[inline]
fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

#[inline]
fn hash_tuple(a: u64, b: u32, c: u32) -> u64 {
    let mut h = DefaultHasher::new();
    a.hash(&mut h);
    b.hash(&mut h);
    c.hash(&mut h);
    h.finish()
}
