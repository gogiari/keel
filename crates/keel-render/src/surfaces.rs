use base64::Engine as _;
use keel_dom::{Dom, NodeId, NodeKind, Rect};
use resvg::{tiny_skia, usvg};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::sync::{Arc, OnceLock};
use style::color::ColorSpace;
use style::properties::ComputedValues;
use style::url::ComputedUrl;
use style::values::computed::image::Image as ComputedImage;
use style::values::computed::{Length, Position};
use style::values::generics::background::GenericBackgroundSize;
use style::values::generics::length::GenericLengthPercentageOrAuto;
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

struct CachedBitmap {
    image: DecodedImage,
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
/// - Injects computed CSS `color` onto `<svg>` so `stroke="currentColor"` and
///   `fill="currentColor"` match Tailwind `text-*` classes.
/// - Sets root `width`/`height` to the element's laid-out CSS dimensions.
pub fn serialize_svg_subtree(
    dom: &Dom,
    root_id: NodeId,
    content_w: f32,
    content_h: f32,
) -> Option<String> {
    let root = dom.nodes.get(root_id)?;
    let NodeKind::Element(el) = &root.kind else {
        return None;
    };
    if el.raw_tag != "svg" {
        return None;
    }

    let mut xml = String::with_capacity(512);
    let root_color_css = root.computed_values().map(|cv| {
        let abs = cv.slow_clone_color().to_color_space(ColorSpace::Srgb);
        let r = (abs.components.0.clamp(0.0, 1.0) * 255.0).round() as u8;
        let g = (abs.components.1.clamp(0.0, 1.0) * 255.0).round() as u8;
        let b = (abs.components.2.clamp(0.0, 1.0) * 255.0).round() as u8;
        format!("rgb({r},{g},{b})")
    });

    write_svg_node(
        dom,
        root_id,
        true,
        Some((content_w, content_h)),
        root_color_css.as_deref(),
        &mut xml,
    );
    Some(xml)
}

fn write_svg_node(
    dom: &Dom,
    id: NodeId,
    is_root: bool,
    root_size: Option<(f32, f32)>,
    root_color: Option<&str>,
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
            if !is_root && node.taffy_style.display == taffy::Display::None {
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
                if let Some(col) = root_color {
                    let has_explicit_color = el.attrs.iter().any(|a| a.raw_name == "color");
                    if !has_explicit_color {
                        out.push_str(" color=\"");
                        out.push_str(col);
                        out.push('"');
                    }
                }
            }

            for attr in &el.attrs {
                let raw = attr.raw_name.as_str();
                if is_root && matches!(raw, "width" | "height") && root_size.is_some() {
                    continue;
                }
                let xml_name = canonical_svg_attr(raw);
                out.push(' ');
                out.push_str(xml_name);
                out.push_str("=\"");
                escape_xml_attr(&attr.value, out);
                out.push('"');
            }

            if node.children.is_empty() {
                out.push_str("/>");
            } else {
                out.push('>');
                for &child in &node.children {
                    write_svg_node(dom, child, false, None, None, out);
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
