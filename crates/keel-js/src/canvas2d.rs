//! HTML5 `<canvas>` 2D rendering engine (`tiny-skia` + `parley`/`swash` + `stylo` color parser)
//! and `HTMLImageElement` intrinsic dimension probing (`globalThis.__keelCanvas`).
//!
//! Architecture:
//! - Every `<canvas>` `NodeId` owns a `Canvas2dSurface` inside `HostSlot::canvas2d` with a
//!   premultiplied `tiny_skia::Pixmap`, save/restore state stack, clip mask, and path builder.
//! - After every mutating draw call, pixels are cleanly unpremultiplied to straight RGBA8 and
//!   published to `dom.surfaces.set_canvas_bitmap(node_id, SurfaceBitmap { ... })` so
//!   `keel-render` composites the canvas automatically via its Textured Quad pipeline.
//! - Zero JSON crosses the JS <-> Rust boundary: all V8 callbacks take raw primitives, strings,
//!   or direct `ArrayBufferView` (`Uint8ClampedArray`) slices.

use crate::HostSlot;
use base64::Engine as _;
use keel_dom::{Dom, IntrinsicSize, NodeId, SurfaceBitmap};
use keel_layout::{TextContext, probe_image_src_dimensions};
use parley::{
    FontFamily, FontFamilyName, FontStyle, FontWeight, GenericFamily, PositionedLayoutItem,
    StyleProperty,
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::f32::consts::{PI, TAU};
use std::io::Cursor;
use std::sync::{Arc, OnceLock};
use style::color::{AbsoluteColor, ColorSpace};
use style::context::QuirksMode;
use style::parser::{Parse, ParserContext};
use style::stylesheets::{CssRuleType, Namespaces, Origin, UrlExtraData};
use style::substitution::AttrTaint;
use style::values::specified::color::Color as SpecifiedColor;
use style_traits::ParsingMode;
use swash::FontRef;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Format, Verb};
use tiny_skia::{
    BlendMode, Color, ColorU8, FillRule, FilterQuality, GradientStop, LineCap, LineJoin,
    LinearGradient, Mask, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Point, RadialGradient,
    Shader, SpreadMode, Stroke, StrokeDash, Transform,
};
use url::Url;
use v8::{ExternalReference, MapFnTo};

/// Maximum allowed canvas backing dimension per axis (prevents accidental OOM).
const MAX_CANVAS_DIM: u32 = 8192;
/// Maximum cached decoded images for `drawImage(img, ...)`.
const MAX_DRAW_IMAGE_CACHE: usize = 64;

// ============================================================================
// CSS Color Parsing via Stylo (`stylo` + `cssparser`)
// ============================================================================

static CANVAS_CSS_URL_EXTRA: OnceLock<UrlExtraData> = OnceLock::new();

fn canvas_css_url_extra() -> &'static UrlExtraData {
    CANVAS_CSS_URL_EXTRA
        .get_or_init(|| UrlExtraData::from(Url::parse("http://localhost/").unwrap()))
}

/// Parses any CSS Color 4 string (hex, rgb/rgba, hsl/hsla, oklch, named colors, transparent, etc.)
/// into straight sRGB RGBA8 `[r, g, b, a]` using Stylo's real CSS parser.
pub(crate) fn parse_css_color(input: &str) -> Option<[u8; 4]> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let namespaces = Namespaces::default();
    let cx = ParserContext::new(
        Origin::Author,
        canvas_css_url_extra(),
        Some(CssRuleType::Style),
        ParsingMode::DEFAULT,
        QuirksMode::NoQuirks,
        Cow::Borrowed(&namespaces),
        None,
        None,
        AttrTaint::default(),
    );
    let mut parser = cssparser::Parser::new(trimmed);
    let parsed = parser
        .parse_entirely(|p| SpecifiedColor::parse(&cx, p))
        .ok()?;
    let abs = match parsed {
        SpecifiedColor::Absolute(c) => c.color,
        SpecifiedColor::CurrentColor => AbsoluteColor::BLACK,
        other => {
            // Resolve system/computed-like colors (e.g. color-mix) against opaque black.
            let _ = other;
            return parse_specified_fallback(trimmed);
        }
    };
    let srgb = abs.to_color_space(ColorSpace::Srgb);
    let r = (srgb.components.0.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (srgb.components.1.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (srgb.components.2.clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = (srgb.alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some([r, g, b, a])
}

fn parse_specified_fallback(trimmed: &str) -> Option<[u8; 4]> {
    if trimmed.eq_ignore_ascii_case("transparent") {
        return Some([0, 0, 0, 0]);
    }
    if trimmed.eq_ignore_ascii_case("currentcolor") {
        return Some([0, 0, 0, 255]);
    }
    None
}

/// Serializes RGBA8 color per HTML Canvas 2D spec (`#rrggbb` when opaque, `rgba(r, g, b, a)` otherwise).
pub(crate) fn serialize_canvas_color([r, g, b, a]: [u8; 4]) -> String {
    if a == 255 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        let alpha = (a as f64) / 255.0;
        if a == 0 {
            format!("rgba({r}, {g}, {b}, 0)")
        } else {
            let rounded = (alpha * 1000.0).round() / 1000.0;
            format!("rgba({r}, {g}, {b}, {rounded})")
        }
    }
}

// ============================================================================
// CSS `font` Shorthand Parser
// ============================================================================

#[derive(Clone, Debug)]
struct ParsedFont {
    size_px: f32,
    weight: f32,
    style: FontStyle,
    families: Vec<OwnedFontFamily>,
}

#[derive(Clone, Debug)]
enum OwnedFontFamily {
    Named(String),
    Generic(GenericFamily),
}

impl OwnedFontFamily {
    fn to_parley(&self) -> FontFamilyName<'_> {
        match self {
            Self::Named(name) => FontFamilyName::Named(Cow::Borrowed(name.as_str())),
            Self::Generic(g) => FontFamilyName::Generic(*g),
        }
    }
}

impl Default for ParsedFont {
    fn default() -> Self {
        Self {
            size_px: 10.0,
            weight: 400.0,
            style: FontStyle::Normal,
            families: vec![OwnedFontFamily::Generic(GenericFamily::SansSerif)],
        }
    }
}

fn parse_generic_family(name: &str) -> Option<GenericFamily> {
    match name.to_ascii_lowercase().as_str() {
        "sans-serif" | "ui-sans-serif" => Some(GenericFamily::SansSerif),
        "serif" | "ui-serif" => Some(GenericFamily::Serif),
        "monospace" | "ui-monospace" => Some(GenericFamily::Monospace),
        "cursive" => Some(GenericFamily::Cursive),
        "fantasy" => Some(GenericFamily::Fantasy),
        "system-ui" | "-apple-system" | "blinkmacsystemfont" => Some(GenericFamily::SystemUi),
        _ => None,
    }
}

fn parse_font_size_token(token: &str) -> Option<f32> {
    // Strip optional `/line-height` suffix.
    let size_part = token.split('/').next()?.trim();
    if size_part.is_empty() {
        return None;
    }
    let lower = size_part.to_ascii_lowercase();
    let keyword_px = match lower.as_str() {
        "xx-small" => Some(9.0),
        "x-small" => Some(10.0),
        "small" => Some(13.0),
        "medium" => Some(16.0),
        "large" => Some(18.0),
        "x-large" => Some(24.0),
        "xx-large" => Some(32.0),
        "xxx-large" => Some(48.0),
        _ => None,
    };
    if let Some(px) = keyword_px {
        return Some(px);
    }

    let (num_str, mult) = if let Some(s) = lower.strip_suffix("px") {
        (s, 1.0)
    } else if let Some(s) = lower.strip_suffix("pt") {
        (s, 96.0 / 72.0)
    } else if let Some(s) = lower.strip_suffix("rem") {
        (s, 16.0)
    } else if let Some(s) = lower.strip_suffix("em") {
        (s, 16.0)
    } else if let Some(s) = lower.strip_suffix("pc") {
        (s, 16.0)
    } else if let Some(s) = lower.strip_suffix("in") {
        (s, 96.0)
    } else if let Some(s) = lower.strip_suffix("cm") {
        (s, 96.0 / 2.54)
    } else if let Some(s) = lower.strip_suffix("mm") {
        (s, 96.0 / 25.4)
    } else if let Some(s) = lower.strip_suffix('%') {
        (s, 0.16)
    } else {
        return None;
    };

    let val = num_str.trim().parse::<f32>().ok()?;
    if val.is_finite() && val > 0.0 {
        Some(val * mult)
    } else {
        None
    }
}

/// Parses a CSS `font` shorthand string (e.g. `"italic bold 16px/1.4 'Helvetica Neue', sans-serif"`).
fn parse_css_font(input: &str) -> Option<ParsedFont> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Scan tokens until we hit the font-size token; everything after it is font-family list.
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut style = FontStyle::Normal;
    let mut weight = 400.0f32;
    let mut size_px: Option<f32> = None;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let tok = &trimmed[start..i];
        let lower = tok.to_ascii_lowercase();

        if let Some(px) = parse_font_size_token(tok) {
            size_px = Some(px);
            // Handle separated `/ line-height` syntax if next non-ws token starts with '/'.
            let mut look = i;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && bytes[look] == b'/' {
                look += 1;
                while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                    look += 1;
                }
                while look < bytes.len() && !bytes[look].is_ascii_whitespace() {
                    look += 1;
                }
                i = look;
            }
            break;
        }

        match lower.as_str() {
            "italic" => style = FontStyle::Italic,
            "oblique" => style = FontStyle::Oblique(None),
            "bold" | "bolder" => weight = 700.0,
            "lighter" => weight = 300.0,
            "normal" | "small-caps" | "ultra-condensed" | "extra-condensed" | "condensed"
            | "semi-condensed" | "semi-expanded" | "expanded" | "extra-expanded"
            | "ultra-expanded" => {}
            _ => {
                if let Ok(w) = lower.parse::<f32>()
                    && (1.0..=1000.0).contains(&w)
                {
                    weight = w;
                } else {
                    // Unrecognized token before font-size -> invalid shorthand.
                    return None;
                }
            }
        }
    }

    let size_px = size_px?;
    let rest = trimmed[i..].trim();
    if rest.is_empty() {
        return None;
    }

    let mut families = Vec::new();
    for part in rest.split(',') {
        let name = part
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim();
        if name.is_empty() {
            continue;
        }
        if let Some(gen_fam) = parse_generic_family(name) {
            families.push(OwnedFontFamily::Generic(gen_fam));
        } else {
            families.push(OwnedFontFamily::Named(name.to_string()));
        }
    }
    if families.is_empty() {
        return None;
    }

    Some(ParsedFont {
        size_px,
        weight,
        style,
        families,
    })
}

// ============================================================================
// Reusable Path Representation (supports Path2D + non-destructive fill/stroke)
// ============================================================================

#[derive(Clone, Debug)]
enum PathOp {
    MoveTo(f32, f32),
    LineTo(f32, f32),
    QuadTo(f32, f32, f32, f32),
    CubicTo(f32, f32, f32, f32, f32, f32),
    Close,
}

#[derive(Clone, Debug, Default)]
struct ReusablePath {
    ops: Vec<PathOp>,
    current: Option<(f32, f32)>,
    subpath_start: Option<(f32, f32)>,
}

impl ReusablePath {
    fn clear(&mut self) {
        self.ops.clear();
        self.current = None;
        self.subpath_start = None;
    }

    #[inline]
    fn map_pt(t: Transform, x: f32, y: f32) -> (f32, f32) {
        let mut p = Point::from_xy(x, y);
        t.map_point(&mut p);
        (p.x, p.y)
    }

    fn move_to(&mut self, t: Transform, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let (px, py) = Self::map_pt(t, x, y);
        self.ops.push(PathOp::MoveTo(px, py));
        self.current = Some((px, py));
        self.subpath_start = Some((px, py));
    }

    fn line_to(&mut self, t: Transform, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let (px, py) = Self::map_pt(t, x, y);
        if self.current.is_none() {
            self.ops.push(PathOp::MoveTo(px, py));
            self.subpath_start = Some((px, py));
        } else {
            self.ops.push(PathOp::LineTo(px, py));
        }
        self.current = Some((px, py));
    }

    fn quad_to(&mut self, t: Transform, cpx: f32, cpy: f32, x: f32, y: f32) {
        if ![cpx, cpy, x, y].iter().all(|v| v.is_finite()) {
            return;
        }
        let (pcpx, pcpy) = Self::map_pt(t, cpx, cpy);
        let (px, py) = Self::map_pt(t, x, y);
        if self.current.is_none() {
            self.ops.push(PathOp::MoveTo(pcpx, pcpy));
            self.subpath_start = Some((pcpx, pcpy));
        }
        self.ops.push(PathOp::QuadTo(pcpx, pcpy, px, py));
        self.current = Some((px, py));
    }

    fn cubic_to(
        &mut self,
        t: Transform,
        cp1x: f32,
        cp1y: f32,
        cp2x: f32,
        cp2y: f32,
        x: f32,
        y: f32,
    ) {
        if ![cp1x, cp1y, cp2x, cp2y, x, y].iter().all(|v| v.is_finite()) {
            return;
        }
        let (p1x, p1y) = Self::map_pt(t, cp1x, cp1y);
        let (p2x, p2y) = Self::map_pt(t, cp2x, cp2y);
        let (px, py) = Self::map_pt(t, x, y);
        if self.current.is_none() {
            self.ops.push(PathOp::MoveTo(p1x, p1y));
            self.subpath_start = Some((p1x, p1y));
        }
        self.ops.push(PathOp::CubicTo(p1x, p1y, p2x, p2y, px, py));
        self.current = Some((px, py));
    }

    fn close_path(&mut self) {
        if let Some(start) = self.subpath_start {
            self.ops.push(PathOp::Close);
            self.current = Some(start);
        }
    }

    fn rect(&mut self, t: Transform, x: f32, y: f32, w: f32, h: f32) {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) {
            return;
        }
        self.move_to(t, x, y);
        self.line_to(t, x + w, y);
        self.line_to(t, x + w, y + h);
        self.line_to(t, x, y + h);
        self.close_path();
    }

    #[allow(clippy::too_many_arguments)]
    fn round_rect(
        &mut self,
        t: Transform,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        mut radii: [[f32; 2]; 4],
    ) {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) {
            return;
        }
        for r in &mut radii {
            r[0] = r[0].max(0.0);
            r[1] = r[1].max(0.0);
        }
        let aw = w.abs();
        let ah = h.abs();
        if aw == 0.0 || ah == 0.0 {
            self.rect(t, x, y, w, h);
            return;
        }

        // Normalize negative width/height while flipping corner radii per HTML Canvas spec.
        let (rx0, ry0) = (if w < 0.0 { x + w } else { x }, if h < 0.0 { y + h } else { y });
        if w < 0.0 {
            radii.swap(0, 1);
            radii.swap(2, 3);
        }
        if h < 0.0 {
            radii.swap(0, 3);
            radii.swap(1, 2);
        }

        // Scale overlapping corner radii proportionally (CSS Backgrounds & Borders §5.5).
        let mut scale = 1.0f32;
        let checks = [
            (radii[0][0] + radii[1][0], aw),
            (radii[3][0] + radii[2][0], aw),
            (radii[0][1] + radii[3][1], ah),
            (radii[1][1] + radii[2][1], ah),
        ];
        for (sum, limit) in checks {
            if sum > limit && sum > 0.0 {
                scale = scale.min(limit / sum);
            }
        }
        if scale < 1.0 {
            for r in &mut radii {
                r[0] *= scale;
                r[1] *= scale;
            }
        }

        let [tl, tr, br, bl] = radii;
        let k = 0.552_284_8f32; // 4/3 * (sqrt(2) - 1)
        let x0 = rx0;
        let y0 = ry0;
        let x1 = rx0 + aw;
        let y1 = ry0 + ah;

        self.move_to(t, x0 + tl[0], y0);
        self.line_to(t, x1 - tr[0], y0);
        if tr[0] > 0.0 || tr[1] > 0.0 {
            self.cubic_to(
                t,
                x1 - tr[0] * (1.0 - k),
                y0,
                x1,
                y0 + tr[1] * (1.0 - k),
                x1,
                y0 + tr[1],
            );
        }
        self.line_to(t, x1, y1 - br[1]);
        if br[0] > 0.0 || br[1] > 0.0 {
            self.cubic_to(
                t,
                x1,
                y1 - br[1] * (1.0 - k),
                x1 - br[0] * (1.0 - k),
                y1,
                x1 - br[0],
                y1,
            );
        }
        self.line_to(t, x0 + bl[0], y1);
        if bl[0] > 0.0 || bl[1] > 0.0 {
            self.cubic_to(
                t,
                x0 + bl[0] * (1.0 - k),
                y1,
                x0,
                y1 - bl[1] * (1.0 - k),
                x0,
                y1 - bl[1],
            );
        }
        self.line_to(t, x0, y0 + tl[1]);
        if tl[0] > 0.0 || tl[1] > 0.0 {
            self.cubic_to(
                t,
                x0,
                y0 + tl[1] * (1.0 - k),
                x0 + tl[0] * (1.0 - k),
                y0,
                x0 + tl[0],
                y0,
            );
        }
        self.close_path();
    }

    #[allow(clippy::too_many_arguments)]
    fn ellipse(
        &mut self,
        t: Transform,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        rotation: f32,
        start_angle: f32,
        end_angle: f32,
        counterclockwise: bool,
    ) {
        if ![cx, cy, rx, ry, rotation, start_angle, end_angle]
            .iter()
            .all(|v| v.is_finite())
            || rx < 0.0
            || ry < 0.0
        {
            return;
        }

        // Normalize sweep per HTML Canvas 2D spec §4.12.5.1.11.
        let mut sweep = end_angle - start_angle;
        if !counterclockwise {
            if sweep >= TAU {
                sweep = TAU;
            } else {
                sweep %= TAU;
                if sweep < 0.0 {
                    sweep += TAU;
                }
            }
        } else if -sweep >= TAU {
            sweep = -TAU;
        } else {
            sweep %= TAU;
            if sweep > 0.0 {
                sweep -= TAU;
            }
        }

        let (sin_r, cos_r) = rotation.sin_cos();
        let eval_pt = |theta: f32| -> (f32, f32) {
            let (st, ct) = theta.sin_cos();
            let lx = rx * ct;
            let ly = ry * st;
            (cx + lx * cos_r - ly * sin_r, cy + lx * sin_r + ly * cos_r)
        };
        let eval_tan = |theta: f32| -> (f32, f32) {
            let (st, ct) = theta.sin_cos();
            let dx = -rx * st;
            let dy = ry * ct;
            (dx * cos_r - dy * sin_r, dx * sin_r + dy * cos_r)
        };

        let (sx, sy) = eval_pt(start_angle);
        if self.current.is_none() {
            self.move_to(t, sx, sy);
        } else {
            self.line_to(t, sx, sy);
        }

        if sweep.abs() < 1e-7 || (rx == 0.0 && ry == 0.0) {
            return;
        }

        // Subdivide into cubic Bezier segments of at most PI/2 radians.
        let segs = ((sweep.abs() / (PI * 0.5)).ceil() as usize).max(1);
        let step = sweep / (segs as f32);
        let alpha = (4.0 / 3.0) * (step * 0.25).tan();

        let mut theta = start_angle;
        for _ in 0..segs {
            let next = theta + step;
            let (p0x, p0y) = eval_pt(theta);
            let (t0x, t0y) = eval_tan(theta);
            let (p1x, p1y) = eval_pt(next);
            let (t1x, t1y) = eval_tan(next);

            let cp1x = p0x + alpha * t0x;
            let cp1y = p0y + alpha * t0y;
            let cp2x = p1x - alpha * t1x;
            let cp2y = p1y - alpha * t1y;
            self.cubic_to(t, cp1x, cp1y, cp2x, cp2y, p1x, p1y);
            theta = next;
        }
    }

    fn arc_to(&mut self, t: Transform, x1: f32, y1: f32, x2: f32, y2: f32, radius: f32) {
        if ![x1, y1, x2, y2, radius].iter().all(|v| v.is_finite()) || radius < 0.0 {
            return;
        }
        // Compute current point in user space so tangent math is accurate under transforms.
        let (x0, y0) = match self.current {
            Some((cx, cy)) => {
                if let Some(inv) = t.invert() {
                    let mut p = Point::from_xy(cx, cy);
                    inv.map_point(&mut p);
                    (p.x, p.y)
                } else {
                    (cx, cy)
                }
            }
            None => {
                self.move_to(t, x1, y1);
                return;
            }
        };

        let dx1 = x0 - x1;
        let dy1 = y0 - y1;
        let dx2 = x2 - x1;
        let dy2 = y2 - y1;
        let len1 = dx1.hypot(dy1);
        let len2 = dx2.hypot(dy2);
        if len1 < 1e-6 || len2 < 1e-6 || radius == 0.0 {
            self.line_to(t, x1, y1);
            return;
        }

        let ux1 = dx1 / len1;
        let uy1 = dy1 / len1;
        let ux2 = dx2 / len2;
        let uy2 = dy2 / len2;
        let cross = ux1 * uy2 - uy1 * ux2;
        if cross.abs() < 1e-6 {
            self.line_to(t, x1, y1);
            return;
        }

        let dot = (ux1 * ux2 + uy1 * uy2).clamp(-1.0, 1.0);
        let half_angle = dot.acos() * 0.5;
        let tangent_dist = radius / half_angle.tan();

        let t1x = x1 + ux1 * tangent_dist;
        let t1y = y1 + uy1 * tangent_dist;
        let t2x = x1 + ux2 * tangent_dist;
        let t2y = y1 + uy2 * tangent_dist;

        // Center lies along angle bisector at distance radius / sin(half_angle).
        let bx = ux1 + ux2;
        let by = uy1 + uy2;
        let blen = bx.hypot(by);
        if blen < 1e-6 {
            self.line_to(t, x1, y1);
            return;
        }
        let center_dist = radius / half_angle.sin();
        let cx = x1 + (bx / blen) * center_dist;
        let cy = y1 + (by / blen) * center_dist;

        let start_angle = (t1y - cy).atan2(t1x - cx);
        let end_angle = (t2y - cy).atan2(t2x - cx);
        // Orientation: cross > 0 means vector1 -> vector2 turns clockwise in Y-down, so arc is CCW.
        let ccw = cross > 0.0;

        self.line_to(t, t1x, t1y);
        self.ellipse(t, cx, cy, radius, radius, 0.0, start_angle, end_angle, ccw);
    }

    fn append_transformed(&mut self, other: &ReusablePath, t: Transform) {
        for op in &other.ops {
            match *op {
                PathOp::MoveTo(x, y) => self.move_to(t, x, y),
                PathOp::LineTo(x, y) => self.line_to(t, x, y),
                PathOp::QuadTo(cpx, cpy, x, y) => self.quad_to(t, cpx, cpy, x, y),
                PathOp::CubicTo(c1x, c1y, c2x, c2y, x, y) => {
                    self.cubic_to(t, c1x, c1y, c2x, c2y, x, y)
                }
                PathOp::Close => self.close_path(),
            }
        }
    }

    fn to_skia_path(&self) -> Option<Path> {
        if self.ops.is_empty() {
            return None;
        }
        let mut pb = PathBuilder::new();
        for op in &self.ops {
            match *op {
                PathOp::MoveTo(x, y) => pb.move_to(x, y),
                PathOp::LineTo(x, y) => pb.line_to(x, y),
                PathOp::QuadTo(cpx, cpy, x, y) => pb.quad_to(cpx, cpy, x, y),
                PathOp::CubicTo(c1x, c1y, c2x, c2y, x, y) => {
                    pb.cubic_to(c1x, c1y, c2x, c2y, x, y)
                }
                PathOp::Close => pb.close(),
            }
        }
        pb.finish()
    }

    /// Point-in-path test in the path's own coordinate space using flattened edges.
    fn contains_point(&self, px: f32, py: f32, even_odd: bool) -> bool {
        if self.ops.is_empty() || !px.is_finite() || !py.is_finite() {
            return false;
        }
        let mut edges: Vec<((f32, f32), (f32, f32))> = Vec::new();
        let mut cur = (0.0f32, 0.0f32);
        let mut start = (0.0f32, 0.0f32);
        let mut has_subpath = false;

        let close_subpath = |edges: &mut Vec<((f32, f32), (f32, f32))>,
                             cur: (f32, f32),
                             start: (f32, f32),
                             has_subpath: bool| {
            if has_subpath && (cur.0 != start.0 || cur.1 != start.1) {
                edges.push((cur, start));
            }
        };

        for op in &self.ops {
            match *op {
                PathOp::MoveTo(x, y) => {
                    close_subpath(&mut edges, cur, start, has_subpath);
                    cur = (x, y);
                    start = (x, y);
                    has_subpath = true;
                }
                PathOp::LineTo(x, y) => {
                    edges.push((cur, (x, y)));
                    cur = (x, y);
                }
                PathOp::QuadTo(cpx, cpy, x, y) => {
                    let steps = 16;
                    let p0 = cur;
                    let mut prev = p0;
                    for s in 1..=steps {
                        let t = s as f32 / steps as f32;
                        let mt = 1.0 - t;
                        let nx = mt * mt * p0.0 + 2.0 * mt * t * cpx + t * t * x;
                        let ny = mt * mt * p0.1 + 2.0 * mt * t * cpy + t * t * y;
                        edges.push((prev, (nx, ny)));
                        prev = (nx, ny);
                    }
                    cur = (x, y);
                }
                PathOp::CubicTo(c1x, c1y, c2x, c2y, x, y) => {
                    let steps = 20;
                    let p0 = cur;
                    let mut prev = p0;
                    for s in 1..=steps {
                        let t = s as f32 / steps as f32;
                        let mt = 1.0 - t;
                        let nx = mt * mt * mt * p0.0
                            + 3.0 * mt * mt * t * c1x
                            + 3.0 * mt * t * t * c2x
                            + t * t * t * x;
                        let ny = mt * mt * mt * p0.1
                            + 3.0 * mt * mt * t * c1y
                            + 3.0 * mt * t * t * c2y
                            + t * t * t * y;
                        edges.push((prev, (nx, ny)));
                        prev = (nx, ny);
                    }
                    cur = (x, y);
                }
                PathOp::Close => {
                    close_subpath(&mut edges, cur, start, has_subpath);
                    cur = start;
                    has_subpath = false;
                }
            }
        }
        close_subpath(&mut edges, cur, start, has_subpath);

        let mut winding = 0i32;
        for ((x0, y0), (x1, y1)) in edges {
            if y0 <= py {
                if y1 > py && ((x1 - x0) * (py - y0) - (px - x0) * (y1 - y0)) > 0.0 {
                    winding += 1;
                }
            } else if y1 <= py && ((x1 - x0) * (py - y0) - (px - x0) * (y1 - y0)) < 0.0 {
                winding -= 1;
            }
        }

        if even_odd {
            (winding & 1) != 0
        } else {
            winding != 0
        }
    }
}

// ============================================================================
// Gradients, Paint Styles & Canvas State
// ============================================================================

#[derive(Clone, Debug)]
enum GradientKind {
    Linear {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Radial {
        x0: f32,
        y0: f32,
        r0: f32,
        x1: f32,
        y1: f32,
        r1: f32,
    },
}

#[derive(Clone, Debug)]
struct GradientDef {
    kind: GradientKind,
    stops: Vec<(f32, [u8; 4])>,
}

impl GradientDef {
    fn to_shader(&self, global_alpha: f32, transform: Transform) -> Option<Shader<'static>> {
        if self.stops.is_empty() {
            return None;
        }
        let mut sorted = self.stops.clone();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0));

        let make_color = |[r, g, b, a]: [u8; 4]| -> Color {
            let alpha = ((a as f32 / 255.0) * global_alpha).clamp(0.0, 1.0);
            Color::from_rgba(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, alpha)
                .unwrap_or(Color::TRANSPARENT)
        };

        if sorted.len() == 1 {
            return Some(Shader::SolidColor(make_color(sorted[0].1)));
        }

        match self.kind {
            GradientKind::Linear { x0, y0, x1, y1 } => {
                let stops: Vec<GradientStop> = sorted
                    .iter()
                    .map(|&(pos, rgba)| GradientStop::new(pos.clamp(0.0, 1.0), make_color(rgba)))
                    .collect();
                LinearGradient::new(
                    Point::from_xy(x0, y0),
                    Point::from_xy(x1, y1),
                    stops,
                    SpreadMode::Pad,
                    transform,
                )
            }
            GradientKind::Radial {
                x0,
                y0,
                r0,
                x1,
                y1,
                r1,
            } => {
                let max_r = r0.max(r1);
                if max_r <= 0.0 {
                    return Some(Shader::SolidColor(make_color(sorted.last().unwrap().1)));
                }
                // Remap stop positions for non-zero inner radius r0 (exact for concentric circles).
                let stops: Vec<GradientStop> = if r1 >= r0 {
                    let ratio = r0 / r1;
                    sorted
                        .iter()
                        .map(|&(pos, rgba)| {
                            let remapped = (ratio + pos.clamp(0.0, 1.0) * (1.0 - ratio))
                                .clamp(0.0, 1.0);
                            GradientStop::new(remapped, make_color(rgba))
                        })
                        .collect()
                } else {
                    let ratio = r1 / r0;
                    sorted
                        .iter()
                        .rev()
                        .map(|&(pos, rgba)| {
                            let remapped = (ratio + (1.0 - pos.clamp(0.0, 1.0)) * (1.0 - ratio))
                                .clamp(0.0, 1.0);
                            GradientStop::new(remapped, make_color(rgba))
                        })
                        .collect()
                };
                RadialGradient::new(
                    Point::from_xy(x0, y0),
                    Point::from_xy(x1, y1),
                    max_r,
                    stops,
                    SpreadMode::Pad,
                    transform,
                )
            }
        }
    }
}

#[derive(Clone, Debug)]
enum PaintStyle {
    Solid([u8; 4]),
    Gradient(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextAlign {
    Start,
    End,
    Left,
    Right,
    Center,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextBaseline {
    Top,
    Hanging,
    Middle,
    Alphabetic,
    Ideographic,
    Bottom,
}

#[derive(Clone)]
struct CanvasDrawState {
    transform: Transform,
    fill_style: PaintStyle,
    stroke_style: PaintStyle,
    line_width: f32,
    line_cap: LineCap,
    line_join: LineJoin,
    miter_limit: f32,
    line_dash: Vec<f32>,
    line_dash_offset: f32,
    global_alpha: f32,
    blend_mode: BlendMode,
    font_raw: String,
    font_parsed: ParsedFont,
    text_align: TextAlign,
    text_baseline: TextBaseline,
    shadow_color: [u8; 4],
    shadow_blur: f32,
    shadow_offset_x: f32,
    shadow_offset_y: f32,
    image_smoothing_enabled: bool,
    clip_mask: Option<Mask>,
}

impl Default for CanvasDrawState {
    fn default() -> Self {
        Self {
            transform: Transform::identity(),
            fill_style: PaintStyle::Solid([0, 0, 0, 255]),
            stroke_style: PaintStyle::Solid([0, 0, 0, 255]),
            line_width: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 10.0,
            line_dash: Vec::new(),
            line_dash_offset: 0.0,
            global_alpha: 1.0,
            blend_mode: BlendMode::SourceOver,
            font_raw: "10px sans-serif".to_string(),
            font_parsed: ParsedFont::default(),
            text_align: TextAlign::Start,
            text_baseline: TextBaseline::Alphabetic,
            shadow_color: [0, 0, 0, 0],
            shadow_blur: 0.0,
            shadow_offset_x: 0.0,
            shadow_offset_y: 0.0,
            image_smoothing_enabled: true,
            clip_mask: None,
        }
    }
}

impl CanvasDrawState {
    fn has_shadow(&self) -> bool {
        self.shadow_color[3] > 0
            && (self.shadow_blur > 0.0
                || self.shadow_offset_x != 0.0
                || self.shadow_offset_y != 0.0)
    }

    fn build_stroke(&self) -> Stroke {
        let dash = if !self.line_dash.is_empty() && self.line_dash.iter().any(|&v| v > 0.0) {
            let pattern = if self.line_dash.len() % 2 == 1 {
                let mut doubled = Vec::with_capacity(self.line_dash.len() * 2);
                doubled.extend_from_slice(&self.line_dash);
                doubled.extend_from_slice(&self.line_dash);
                doubled
            } else {
                self.line_dash.clone()
            };
            StrokeDash::new(pattern, self.line_dash_offset)
        } else {
            None
        };
        Stroke {
            width: self.line_width,
            miter_limit: self.miter_limit,
            line_cap: self.line_cap,
            line_join: self.line_join,
            dash,
        }
    }

    fn build_paint(
        &self,
        style: &PaintStyle,
        gradients: &HashMap<u32, GradientDef>,
        shader_transform: Transform,
    ) -> Option<Paint<'static>> {
        let shader = match style {
            PaintStyle::Solid([r, g, b, a]) => {
                let alpha = ((*a as f32 / 255.0) * self.global_alpha).clamp(0.0, 1.0);
                Shader::SolidColor(
                    Color::from_rgba(
                        *r as f32 / 255.0,
                        *g as f32 / 255.0,
                        *b as f32 / 255.0,
                        alpha,
                    )
                    .unwrap_or(Color::TRANSPARENT),
                )
            }
            PaintStyle::Gradient(gid) => {
                gradients
                    .get(gid)?
                    .to_shader(self.global_alpha, shader_transform)?
            }
        };
        Some(Paint {
            shader,
            blend_mode: self.blend_mode,
            anti_alias: true,
            force_hq_pipeline: false,
        })
    }
}

fn parse_blend_mode(s: &str) -> Option<BlendMode> {
    match s.trim() {
        "source-over" => Some(BlendMode::SourceOver),
        "source-in" => Some(BlendMode::SourceIn),
        "source-out" => Some(BlendMode::SourceOut),
        "source-atop" => Some(BlendMode::SourceAtop),
        "destination-over" => Some(BlendMode::DestinationOver),
        "destination-in" => Some(BlendMode::DestinationIn),
        "destination-out" => Some(BlendMode::DestinationOut),
        "destination-atop" => Some(BlendMode::DestinationAtop),
        "lighter" => Some(BlendMode::Plus),
        "copy" => Some(BlendMode::Source),
        "xor" => Some(BlendMode::Xor),
        "multiply" => Some(BlendMode::Multiply),
        "screen" => Some(BlendMode::Screen),
        "overlay" => Some(BlendMode::Overlay),
        "darken" => Some(BlendMode::Darken),
        "lighten" => Some(BlendMode::Lighten),
        "color-dodge" => Some(BlendMode::ColorDodge),
        "color-burn" => Some(BlendMode::ColorBurn),
        "hard-light" => Some(BlendMode::HardLight),
        "soft-light" => Some(BlendMode::SoftLight),
        "difference" => Some(BlendMode::Difference),
        "exclusion" => Some(BlendMode::Exclusion),
        "hue" => Some(BlendMode::Hue),
        "saturation" => Some(BlendMode::Saturation),
        "color" => Some(BlendMode::Color),
        "luminosity" => Some(BlendMode::Luminosity),
        _ => None,
    }
}

// ============================================================================
// Per-Node Canvas 2D Surface
// ============================================================================

struct Canvas2dSurface {
    width: u32,
    height: u32,
    pixmap: Option<Pixmap>,
    state: CanvasDrawState,
    stack: Vec<CanvasDrawState>,
    current_path: ReusablePath,
    generation: u64,
}

impl Canvas2dSurface {
    fn new(width: u32, height: u32) -> Self {
        let w = width.min(MAX_CANVAS_DIM);
        let h = height.min(MAX_CANVAS_DIM);
        let pixmap = if w > 0 && h > 0 {
            Pixmap::new(w, h)
        } else {
            None
        };
        Self {
            width: w,
            height: h,
            pixmap,
            state: CanvasDrawState::default(),
            stack: Vec::new(),
            current_path: ReusablePath::default(),
            generation: 0,
        }
    }

    fn reset_with_size(&mut self, width: u32, height: u32) {
        let w = width.min(MAX_CANVAS_DIM);
        let h = height.min(MAX_CANVAS_DIM);
        self.width = w;
        self.height = h;
        self.pixmap = if w > 0 && h > 0 {
            Pixmap::new(w, h)
        } else {
            None
        };
        self.state = CanvasDrawState::default();
        self.stack.clear();
        self.current_path.clear();
    }

    /// Converts premultiplied `tiny_skia::Pixmap` pixels cleanly to straight RGBA8
    /// and publishes them to `dom.surfaces.canvas_bitmaps`.
    fn flush_to_dom(&mut self, dom: &mut Dom, node_id: NodeId) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(ref pixmap) = self.pixmap {
            let rgba = unpremultiply_rgba8(pixmap.data());
            dom.surfaces.set_canvas_bitmap(
                node_id,
                SurfaceBitmap::new(self.width, self.height, Arc::from(rgba), self.generation),
            );
        } else {
            dom.surfaces.remove_canvas_bitmap(node_id);
        }
        dom.mark_dirty_up(node_id);
        dom.bump();
    }

    /// Renders a shadow pass for `draw_shape` into a scratch pixmap, blurs if needed,
    /// and composites onto `self.pixmap` honoring `self.state.clip_mask`.
    fn draw_shadow_if_needed(&mut self, draw_into: impl FnOnce(&mut Pixmap, &Paint<'static>)) {
        if !self.state.has_shadow() {
            return;
        }
        let Some(ref mut target) = self.pixmap else {
            return;
        };
        let Some(mut scratch) = Pixmap::new(self.width, self.height) else {
            return;
        };
        let [sr, sg, sb, sa] = self.state.shadow_color;
        let alpha = ((sa as f32 / 255.0) * self.state.global_alpha).clamp(0.0, 1.0);
        let mut paint = Paint::default();
        paint.set_color(
            Color::from_rgba(
                sr as f32 / 255.0,
                sg as f32 / 255.0,
                sb as f32 / 255.0,
                alpha,
            )
            .unwrap_or(Color::TRANSPARENT),
        );
        paint.anti_alias = true;
        draw_into(&mut scratch, &paint);

        if self.state.shadow_blur > 0.0 {
            box_blur_pixmap(&mut scratch, self.state.shadow_blur * 0.5);
        }

        let pp = PixmapPaint {
            opacity: 1.0,
            blend_mode: self.state.blend_mode,
            quality: FilterQuality::Bilinear,
        };
        let offset = Transform::from_translate(
            self.state.shadow_offset_x,
            self.state.shadow_offset_y,
        );
        target.draw_pixmap(
            0,
            0,
            scratch.as_ref(),
            &pp,
            offset,
            self.state.clip_mask.as_ref(),
        );
    }
}

/// Converts premultiplied RGBA8 bytes (from `tiny_skia::Pixmap`) to straight RGBA8 bytes.
pub(crate) fn unpremultiply_rgba8(premul: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; premul.len()];
    for (src, dst) in premul.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        let a = src[3];
        if a == 0 {
            dst[0] = 0;
            dst[1] = 0;
            dst[2] = 0;
            dst[3] = 0;
        } else if a == 255 {
            dst.copy_from_slice(src);
        } else {
            let a_u32 = a as u32;
            let half = a_u32 / 2;
            dst[0] = (((src[0] as u32) * 255 + half) / a_u32).min(255) as u8;
            dst[1] = (((src[1] as u32) * 255 + half) / a_u32).min(255) as u8;
            dst[2] = (((src[2] as u32) * 255 + half) / a_u32).min(255) as u8;
            dst[3] = a;
        }
    }
    out
}

/// Converts straight RGBA8 bytes into a premultiplied `tiny_skia::Pixmap`.
fn straight_rgba_to_pixmap(width: u32, height: u32, straight: &[u8]) -> Option<Pixmap> {
    let mut pm = Pixmap::new(width, height)?;
    let dst_data = pm.data_mut();
    for (src, dst) in straight.chunks_exact(4).zip(dst_data.chunks_exact_mut(4)) {
        let c = ColorU8::from_rgba(src[0], src[1], src[2], src[3]).premultiply();
        dst[0] = c.red();
        dst[1] = c.green();
        dst[2] = c.blue();
        dst[3] = c.alpha();
    }
    Some(pm)
}

/// Fast 3-pass separable box blur approximating a Gaussian blur of standard deviation `sigma`.
fn box_blur_pixmap(pixmap: &mut Pixmap, sigma: f32) {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    let radius = (sigma * 1.5).round().clamp(1.0, 48.0) as usize;
    if w == 0 || h == 0 {
        return;
    }
    let mut tmp = vec![0u8; w * h * 4];
    for _ in 0..3 {
        let src = pixmap.data();
        // Horizontal pass
        let denom = (2 * radius + 1) as u32;
        for y in 0..h {
            let row = y * w * 4;
            let mut sum = [0u32; 4];
            for k in 0..=radius {
                let x = k.min(w - 1);
                let idx = row + x * 4;
                for c in 0..4 {
                    sum[c] += src[idx + c] as u32;
                }
            }
            for _ in 0..radius {
                for c in 0..4 {
                    sum[c] += src[row + c] as u32;
                }
            }
            for x in 0..w {
                let dst_idx = row + x * 4;
                for c in 0..4 {
                    tmp[dst_idx + c] = (sum[c] / denom).min(255) as u8;
                }
                let old_x = x.saturating_sub(radius);
                let new_x = (x + radius + 1).min(w - 1);
                let old_idx = row + old_x * 4;
                let new_idx = row + new_x * 4;
                for c in 0..4 {
                    sum[c] = sum[c] + src[new_idx + c] as u32 - src[old_idx + c] as u32;
                }
            }
        }
        // Vertical pass
        let dst = pixmap.data_mut();
        for x in 0..w {
            let mut sum = [0u32; 4];
            for k in 0..=radius {
                let y = k.min(h - 1);
                let idx = (y * w + x) * 4;
                for c in 0..4 {
                    sum[c] += tmp[idx + c] as u32;
                }
            }
            for _ in 0..radius {
                let idx = x * 4;
                for c in 0..4 {
                    sum[c] += tmp[idx + c] as u32;
                }
            }
            for y in 0..h {
                let dst_idx = (y * w + x) * 4;
                for c in 0..4 {
                    dst[dst_idx + c] = (sum[c] / denom).min(255) as u8;
                }
                let old_y = y.saturating_sub(radius);
                let new_y = (y + radius + 1).min(h - 1);
                let old_idx = (old_y * w + x) * 4;
                let new_idx = (new_y * w + x) * 4;
                for c in 0..4 {
                    sum[c] = sum[c] + tmp[new_idx + c] as u32 - tmp[old_idx + c] as u32;
                }
            }
        }
    }
}

// ============================================================================
// Decoded Image Cache for `drawImage(HTMLImageElement, ...)`
// ============================================================================

struct CachedDrawImage {
    pixmap: Pixmap,
    last_used: u64,
}

pub(crate) fn decode_bytes_to_pixmap(bytes: &[u8]) -> Option<Pixmap> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let dyn_img = reader.decode().ok()?;
    let rgba = dyn_img.to_rgba8();
    straight_rgba_to_pixmap(rgba.width(), rgba.height(), rgba.as_raw())
}

fn decode_image_src_to_pixmap(src: &str) -> Option<Pixmap> {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return None;
    }

    let bytes: Vec<u8> = if let Some(rest) = trimmed
        .strip_prefix("data:")
        .or_else(|| trimmed.strip_prefix("DATA:"))
    {
        let (meta, payload) = rest.split_once(',')?;
        let meta_lower = meta.to_ascii_lowercase();
        let is_base64 = meta_lower.split(';').any(|p| p.trim() == "base64");
        if !is_base64 || meta_lower.contains("image/svg+xml") {
            return None;
        }
        let cleaned: String = payload
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(cleaned)
            .ok()?
    } else if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("blob:")
    {
        return None;
    } else {
        let local_path = trimmed.strip_prefix("file://").unwrap_or(trimmed);
        let path = std::path::Path::new(local_path);
        if !path.is_file() {
            return None;
        }
        std::fs::read(path).ok()?
    };

    decode_bytes_to_pixmap(&bytes)
}

// ============================================================================
// Parley + Swash Text Shaping, Measurement & Vector/Bitmap Rendering
// ============================================================================

struct MeasuredText {
    width: f32,
    actual_left: f32,
    actual_right: f32,
    actual_ascent: f32,
    actual_descent: f32,
    font_ascent: f32,
    font_descent: f32,
}

fn shape_canvas_text(
    text_ctx: &mut TextContext,
    text: &str,
    font: &ParsedFont,
) -> parley::Layout<[u8; 4]> {
    let parley_families: Vec<FontFamilyName<'_>> =
        font.families.iter().map(|f| f.to_parley()).collect();
    let mut builder = text_ctx
        .layout_cx
        .ranged_builder(&mut text_ctx.font_cx, text, 1.0, false);
    builder.push_default(StyleProperty::FontSize(font.size_px));
    builder.push_default(StyleProperty::FontWeight(FontWeight::new(font.weight)));
    builder.push_default(StyleProperty::FontStyle(font.style));
    builder.push_default(StyleProperty::Brush([0, 0, 0, 255]));
    if !parley_families.is_empty() {
        builder.push_default(StyleProperty::FontFamily(FontFamily::from(
            parley_families.as_slice(),
        )));
    }
    let mut layout = builder.build(text);
    layout.break_all_lines(None);
    layout
}

fn measure_canvas_text(
    text_ctx: &mut TextContext,
    scale_cx: &mut ScaleContext,
    text: &str,
    font: &ParsedFont,
    align: TextAlign,
    baseline: TextBaseline,
) -> MeasuredText {
    let layout = shape_canvas_text(text_ctx, text, font);
    let mut width = 0.0f32;
    let mut font_ascent = 0.0f32;
    let mut font_descent = 0.0f32;
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_up = 0.0f32;
    let mut max_down = 0.0f32;

    if let Some(line) = layout.lines().next() {
        let lm = line.metrics();
        width = lm.advance.max(0.0);
        for item in line.items() {
            if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                let run = glyph_run.run();
                let fm = run.font_metrics();
                if fm.ascent > 0.0 {
                    font_ascent = font_ascent.max(fm.ascent);
                }
                if fm.descent > 0.0 {
                    font_descent = font_descent.max(fm.descent);
                }
                let font_data = run.font().data.as_ref();
                let font_index = run.font().index as usize;
                let font_size = run.font_size();
                let coords: Vec<i16> = run
                    .normalized_coords()
                    .iter()
                    .map(|c| c.to_bits())
                    .collect();
                let mut pen_x = glyph_run.offset();

                if let Some(font_ref) = FontRef::from_index(font_data, font_index) {
                    let mut scaler_builder = scale_cx.builder(font_ref).size(font_size).hint(false);
                    if !coords.is_empty() {
                        scaler_builder = scaler_builder.normalized_coords(&coords);
                    }
                    let mut scaler = scaler_builder.build();
                    for glyph in glyph_run.glyphs() {
                        let gx = pen_x + glyph.x;
                        let gy = glyph.y;
                        if let Some(outline) = scaler.scale_outline(glyph.id as u16) {
                            for pt in outline.points() {
                                min_x = min_x.min(gx + pt.x);
                                max_x = max_x.max(gx + pt.x);
                                // Swash outline Y is positive upwards from baseline.
                                let up = pt.y + gy;
                                if up > max_up {
                                    max_up = up;
                                }
                                if -up > max_down {
                                    max_down = -up;
                                }
                            }
                        }
                        pen_x += glyph.advance;
                    }
                }
            }
        }
    }

    if font_ascent <= 0.0 {
        font_ascent = font.size_px * 0.8;
    }
    if font_descent <= 0.0 {
        font_descent = font.size_px * 0.2;
    }

    let align_dx = match align {
        TextAlign::Left | TextAlign::Start => 0.0,
        TextAlign::Center => -width * 0.5,
        TextAlign::Right | TextAlign::End => -width,
    };
    let baseline_dy = baseline_offset(baseline, font_ascent, font_descent);

    let (actual_left, actual_right) = if min_x.is_finite() && max_x.is_finite() {
        (-(min_x + align_dx), max_x + align_dx)
    } else {
        (-align_dx, width + align_dx)
    };
    // Convert baseline-relative ascent/descent to anchor-relative per Canvas TextMetrics spec.
    let actual_ascent = max_up - baseline_dy;
    let actual_descent = max_down + baseline_dy;

    MeasuredText {
        width,
        actual_left,
        actual_right,
        actual_ascent,
        actual_descent,
        font_ascent: font_ascent - baseline_dy,
        font_descent: font_descent + baseline_dy,
    }
}

/// Returns `baseline_y - anchor_y` for a given `TextBaseline`.
#[inline]
fn baseline_offset(baseline: TextBaseline, font_ascent: f32, font_descent: f32) -> f32 {
    match baseline {
        TextBaseline::Alphabetic => 0.0,
        TextBaseline::Top => font_ascent,
        TextBaseline::Hanging => font_ascent * 0.8,
        TextBaseline::Middle => (font_ascent - font_descent) * 0.5,
        TextBaseline::Ideographic | TextBaseline::Bottom => -font_descent,
    }
}

/// Builds a vector `tiny_skia::Path` (in local user space relative to `(x, y)`) for all
/// outline glyphs in `text`, plus any fallback bitmap glyphs (e.g. color emoji).
struct ShapedCanvasTextOutlines {
    vector_path: Option<Path>,
    bitmap_glyphs: Vec<BitmapGlyph>,
    text_transform: Transform,
}

struct BitmapGlyph {
    x: f32,
    y: f32,
    width: u32,
    height: u32,
    alpha: Vec<u8>,
}

fn build_text_geometry(
    text_ctx: &mut TextContext,
    scale_cx: &mut ScaleContext,
    text: &str,
    font: &ParsedFont,
    align: TextAlign,
    baseline: TextBaseline,
    x: f32,
    y: f32,
    max_width: Option<f32>,
) -> Option<ShapedCanvasTextOutlines> {
    if text.is_empty() || !x.is_finite() || !y.is_finite() {
        return None;
    }
    if let Some(mw) = max_width
        && (!mw.is_finite() || mw <= 0.0)
    {
        return None;
    }

    let layout = shape_canvas_text(text_ctx, text, font);
    let line = layout.lines().next()?;
    let lm = line.metrics();
    let natural_width = lm.advance.max(0.0);
    let scale_x = match max_width {
        Some(mw) if natural_width > mw && natural_width > 0.0 => mw / natural_width,
        _ => 1.0,
    };
    let effective_width = natural_width * scale_x;

    let mut font_ascent = 0.0f32;
    let mut font_descent = 0.0f32;

    for item in line.items() {
        if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
            let fm = glyph_run.run().font_metrics();
            if fm.ascent > 0.0 {
                font_ascent = font_ascent.max(fm.ascent);
            }
            if fm.descent > 0.0 {
                font_descent = font_descent.max(fm.descent);
            }
        }
    }
    if font_ascent <= 0.0 {
        font_ascent = font.size_px * 0.8;
    }
    if font_descent <= 0.0 {
        font_descent = font.size_px * 0.2;
    }

    let start_x = match align {
        TextAlign::Left | TextAlign::Start => x,
        TextAlign::Center => x - effective_width * 0.5,
        TextAlign::Right | TextAlign::End => x - effective_width,
    };
    let baseline_y = y + baseline_offset(baseline, font_ascent, font_descent);

    let mut pb = PathBuilder::new();
    let mut has_vector = false;
    let mut bitmap_glyphs = Vec::new();

    for item in line.items() {
        if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
            let run = glyph_run.run();
            let font_data = run.font().data.as_ref();
            let font_index = run.font().index as usize;
            let font_size = run.font_size();
            let coords: Vec<i16> = run
                .normalized_coords()
                .iter()
                .map(|c| c.to_bits())
                .collect();
            let mut pen_x = glyph_run.offset();

            let Some(font_ref) = FontRef::from_index(font_data, font_index) else {
                continue;
            };
            let mut scaler_builder = scale_cx.builder(font_ref).size(font_size).hint(false);
            if !coords.is_empty() {
                scaler_builder = scaler_builder.normalized_coords(&coords);
            }
            let mut scaler = scaler_builder.build();

            for glyph in glyph_run.glyphs() {
                let gx = pen_x + glyph.x;
                let gy = glyph.y;
                if let Some(outline) = scaler.scale_outline(glyph.id as u16) {
                    let pts = outline.points();
                    let mut pi = 0usize;
                    for verb in outline.verbs() {
                        match verb {
                            Verb::MoveTo => {
                                if pi < pts.len() {
                                    pb.move_to(gx + pts[pi].x, -(gy + pts[pi].y));
                                    pi += 1;
                                    has_vector = true;
                                }
                            }
                            Verb::LineTo => {
                                if pi < pts.len() {
                                    pb.line_to(gx + pts[pi].x, -(gy + pts[pi].y));
                                    pi += 1;
                                }
                            }
                            Verb::QuadTo => {
                                if pi + 1 < pts.len() {
                                    pb.quad_to(
                                        gx + pts[pi].x,
                                        -(gy + pts[pi].y),
                                        gx + pts[pi + 1].x,
                                        -(gy + pts[pi + 1].y),
                                    );
                                    pi += 2;
                                }
                            }
                            Verb::CurveTo => {
                                if pi + 2 < pts.len() {
                                    pb.cubic_to(
                                        gx + pts[pi].x,
                                        -(gy + pts[pi].y),
                                        gx + pts[pi + 1].x,
                                        -(gy + pts[pi + 1].y),
                                        gx + pts[pi + 2].x,
                                        -(gy + pts[pi + 2].y),
                                    );
                                    pi += 3;
                                }
                            }
                            Verb::Close => {
                                pb.close();
                            }
                        }
                    }
                } else if let Some(img) = Render::new(&[
                    Source::ColorOutline(0),
                    Source::ColorBitmap(StrikeWith::BestFit),
                    Source::Outline,
                ])
                .format(Format::Alpha)
                .render(&mut scaler, glyph.id as u16)
                {
                    if img.placement.width > 0 && img.placement.height > 0 {
                        bitmap_glyphs.push(BitmapGlyph {
                            x: gx + img.placement.left as f32,
                            y: -(gy + img.placement.top as f32),
                            width: img.placement.width,
                            height: img.placement.height,
                            alpha: img.data,
                        });
                    }
                }
                pen_x += glyph.advance;
            }
        }
    }

    let vector_path = if has_vector { pb.finish() } else { None };
    let text_transform = Transform::from_translate(start_x, baseline_y).pre_scale(scale_x, 1.0);
    Some(ShapedCanvasTextOutlines {
        vector_path,
        bitmap_glyphs,
        text_transform,
    })
}

// ============================================================================
// Top-Level Isolate Canvas2dState (owned by `HostSlot`)
// ============================================================================

#[derive(Default)]
pub(crate) struct Canvas2dState {
    surfaces: HashMap<NodeId, Canvas2dSurface>,
    paths: HashMap<u32, ReusablePath>,
    gradients: HashMap<u32, GradientDef>,
    next_id: u32,
    draw_image_cache: HashMap<String, CachedDrawImage>,
    draw_image_tick: u64,
    text_ctx: Option<TextContext>,
    scale_cx: ScaleContext,
}

impl Canvas2dState {
    fn alloc_id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    fn ensure_surface_with_dom(&mut self, dom: &Dom, node_id: NodeId) -> &mut Canvas2dSurface {
        if !self.surfaces.contains_key(&node_id) {
            let (w, h) = canvas_dimensions_from_dom(dom, node_id);
            self.surfaces.insert(node_id, Canvas2dSurface::new(w, h));
        }
        self.surfaces.get_mut(&node_id).unwrap()
    }

    /// Returns a cloned premultiplied RGBA8 `Pixmap` for a Canvas2D element (used by WebGPU
    /// `GPUQueue.copyExternalImageToTexture` without bouncing pixels through JS).
    pub(crate) fn canvas_pixmap_copy(&mut self, dom: &Dom, node_id: NodeId) -> Option<Pixmap> {
        self.ensure_surface_with_dom(dom, node_id).pixmap.clone()
    }

    /// Returns a cloned premultiplied RGBA8 `Pixmap` for an `<img>` `src` string via the
    /// Canvas2D decoded-image LRU cache.
    pub(crate) fn image_src_pixmap_copy(&mut self, src: &str) -> Option<Pixmap> {
        self.get_or_decode_image(src).cloned()
    }

    fn get_or_decode_image(&mut self, src: &str) -> Option<&Pixmap> {
        self.draw_image_tick = self.draw_image_tick.wrapping_add(1);
        let tick = self.draw_image_tick;
        if let Some(entry) = self.draw_image_cache.get_mut(src) {
            entry.last_used = tick;
            return Some(&self.draw_image_cache.get(src)?.pixmap);
        }
        let pm = decode_image_src_to_pixmap(src)?;
        if self.draw_image_cache.len() >= MAX_DRAW_IMAGE_CACHE
            && let Some(oldest) = self
                .draw_image_cache
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            self.draw_image_cache.remove(&oldest);
        }
        self.draw_image_cache.insert(
            src.to_string(),
            CachedDrawImage {
                pixmap: pm,
                last_used: tick,
            },
        );
        Some(&self.draw_image_cache.get(src)?.pixmap)
    }
}

fn canvas_dimensions_from_dom(dom: &Dom, node_id: NodeId) -> (u32, u32) {
    let Some(el) = dom.nodes.get(node_id).and_then(|n| n.as_element()) else {
        return (300, 150);
    };
    let w = el
        .get_attr("width")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(300);
    let h = el
        .get_attr("height")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(150);
    (w, h)
}

// ============================================================================
// Drawing Operations on `Canvas2dState`
// ============================================================================

fn make_rect_path(x: f32, y: f32, w: f32, h: f32) -> Option<Path> {
    if ![x, y, w, h].iter().all(|v| v.is_finite()) || w == 0.0 || h == 0.0 {
        return None;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(x, y);
    pb.line_to(x + w, y);
    pb.line_to(x + w, y + h);
    pb.line_to(x, y + h);
    pb.close();
    pb.finish()
}

fn encode_pixmap_to_data_url(pixmap: &Pixmap, mime_type: &str, quality: f32) -> String {
    let w = pixmap.width();
    let h = pixmap.height();
    if w == 0 || h == 0 {
        return "data:,".to_string();
    }
    let straight = unpremultiply_rgba8(pixmap.data());
    let mime_lower = mime_type.trim().to_ascii_lowercase();

    if mime_lower == "image/jpeg" || mime_lower == "image/jpg" {
        // JPEG has no alpha channel: composite over opaque black as per HTML Canvas spec.
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for px in pixmap.data().chunks_exact(4) {
            // Premultiplied over black is literally `(r_pre, g_pre, b_pre)`!
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
        let q = (quality.clamp(0.0, 1.0) * 100.0).round().clamp(1.0, 100.0) as u8;
        let mut buf = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, q);
        if enc
            .encode(&rgb, w, h, image::ExtendedColorType::Rgb8)
            .is_ok()
        {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
            return format!("data:image/jpeg;base64,{b64}");
        }
    }

    // Default (and spec fallback): lossless PNG via `png` crate.
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let Ok(mut writer) = encoder.write_header() else {
            return "data:,".to_string();
        };
        if writer.write_image_data(&straight).is_err() {
            return "data:,".to_string();
        }
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    format!("data:image/png;base64,{b64}")
}

impl Canvas2dState {
    fn clear_rect(&mut self, dom: &mut Dom, node_id: NodeId, x: f32, y: f32, w: f32, h: f32) {
        let surface = self.ensure_surface_with_dom(dom, node_id);
        let Some(path) = make_rect_path(x, y, w, h) else {
            return;
        };
        let ctm = surface.state.transform;
        let has_skew = ctm.kx != 0.0 || ctm.ky != 0.0;
        let paint = Paint {
            shader: Shader::SolidColor(Color::TRANSPARENT),
            blend_mode: BlendMode::Clear,
            anti_alias: has_skew,
            force_hq_pipeline: false,
        };
        if let Some(ref mut pm) = surface.pixmap {
            pm.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                ctm,
                surface.state.clip_mask.as_ref(),
            );
        }
        surface.flush_to_dom(dom, node_id);
    }

    fn fill_rect(&mut self, dom: &mut Dom, node_id: NodeId, x: f32, y: f32, w: f32, h: f32) {
        let Some(path) = make_rect_path(x, y, w, h) else {
            return;
        };
        let (w_dom, h_dom) = canvas_dimensions_from_dom(dom, node_id);
        let surface = self
            .surfaces
            .entry(node_id)
            .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom));
        let Some(paint) = surface.state.build_paint(
            &surface.state.fill_style,
            &self.gradients,
            Transform::identity(),
        ) else {
            return;
        };
        let ctm = surface.state.transform;
        surface.draw_shadow_if_needed(|scratch, sp| {
            scratch.fill_path(&path, sp, FillRule::Winding, ctm, None);
        });
        if let Some(ref mut pm) = surface.pixmap {
            pm.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                ctm,
                surface.state.clip_mask.as_ref(),
            );
        }
        surface.flush_to_dom(dom, node_id);
    }

    fn stroke_rect(&mut self, dom: &mut Dom, node_id: NodeId, x: f32, y: f32, w: f32, h: f32) {
        let Some(path) = make_rect_path(x, y, w, h) else {
            return;
        };
        let (w_dom, h_dom) = canvas_dimensions_from_dom(dom, node_id);
        let surface = self
            .surfaces
            .entry(node_id)
            .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom));
        let Some(paint) = surface.state.build_paint(
            &surface.state.stroke_style,
            &self.gradients,
            Transform::identity(),
        ) else {
            return;
        };
        let stroke = surface.state.build_stroke();
        let ctm = surface.state.transform;
        surface.draw_shadow_if_needed(|scratch, sp| {
            scratch.stroke_path(&path, sp, &stroke, ctm, None);
        });
        if let Some(ref mut pm) = surface.pixmap {
            pm.stroke_path(
                &path,
                &paint,
                &stroke,
                ctm,
                surface.state.clip_mask.as_ref(),
            );
        }
        surface.flush_to_dom(dom, node_id);
    }

    fn fill_path(&mut self, dom: &mut Dom, node_id: NodeId, even_odd: bool, path2d_id: u32) {
        let (w_dom, h_dom) = canvas_dimensions_from_dom(dom, node_id);
        let path_opt = if path2d_id == 0 {
            self.surfaces
                .entry(node_id)
                .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom))
                .current_path
                .to_skia_path()
        } else {
            self.paths.get(&path2d_id).and_then(|p| p.to_skia_path())
        };
        let Some(skia_path) = path_opt else {
            return;
        };
        let surface = self
            .surfaces
            .entry(node_id)
            .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom));
        let fill_rule = if even_odd {
            FillRule::EvenOdd
        } else {
            FillRule::Winding
        };
        let (draw_tf, shader_tf) = if path2d_id == 0 {
            // Default path is already in canvas space; bake CTM into gradient shader only.
            (Transform::identity(), surface.state.transform)
        } else {
            // Path2D is in local space; fill_path applies CTM to both path and gradient shader.
            (surface.state.transform, Transform::identity())
        };
        let Some(paint) =
            surface
                .state
                .build_paint(&surface.state.fill_style, &self.gradients, shader_tf)
        else {
            return;
        };
        surface.draw_shadow_if_needed(|scratch, sp| {
            scratch.fill_path(&skia_path, sp, fill_rule, draw_tf, None);
        });
        if let Some(ref mut pm) = surface.pixmap {
            pm.fill_path(
                &skia_path,
                &paint,
                fill_rule,
                draw_tf,
                surface.state.clip_mask.as_ref(),
            );
        }
        surface.flush_to_dom(dom, node_id);
    }

    fn stroke_path(&mut self, dom: &mut Dom, node_id: NodeId, path2d_id: u32) {
        let (w_dom, h_dom) = canvas_dimensions_from_dom(dom, node_id);
        let path_opt = if path2d_id == 0 {
            self.surfaces
                .entry(node_id)
                .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom))
                .current_path
                .to_skia_path()
        } else {
            self.paths.get(&path2d_id).and_then(|p| p.to_skia_path())
        };
        let Some(raw_path) = path_opt else {
            return;
        };
        let surface = self
            .surfaces
            .entry(node_id)
            .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom));
        let ctm = surface.state.transform;

        // For default canvas-space paths, un-transform into current user space so `lineWidth`
        // and gradient coordinates scale properly under the active CTM.
        let (stroke_path, draw_tf) = if path2d_id == 0 {
            let Some(inv) = ctm.invert() else {
                return;
            };
            let Some(user_path) = raw_path.transform(inv) else {
                return;
            };
            (user_path, ctm)
        } else {
            (raw_path, ctm)
        };

        let Some(paint) = surface.state.build_paint(
            &surface.state.stroke_style,
            &self.gradients,
            Transform::identity(),
        ) else {
            return;
        };
        let stroke = surface.state.build_stroke();
        surface.draw_shadow_if_needed(|scratch, sp| {
            scratch.stroke_path(&stroke_path, sp, &stroke, draw_tf, None);
        });
        if let Some(ref mut pm) = surface.pixmap {
            pm.stroke_path(
                &stroke_path,
                &paint,
                &stroke,
                draw_tf,
                surface.state.clip_mask.as_ref(),
            );
        }
        surface.flush_to_dom(dom, node_id);
    }

    fn clip_path(&mut self, dom: &Dom, node_id: NodeId, even_odd: bool, path2d_id: u32) {
        let (w_dom, h_dom) = canvas_dimensions_from_dom(dom, node_id);
        let path_opt = if path2d_id == 0 {
            self.surfaces
                .entry(node_id)
                .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom))
                .current_path
                .to_skia_path()
        } else {
            self.paths.get(&path2d_id).and_then(|p| p.to_skia_path())
        };
        let surface = self
            .surfaces
            .entry(node_id)
            .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom));
        if surface.width == 0 || surface.height == 0 {
            return;
        }
        let fill_rule = if even_odd {
            FillRule::EvenOdd
        } else {
            FillRule::Winding
        };
        let tf = if path2d_id == 0 {
            Transform::identity()
        } else {
            surface.state.transform
        };

        match path_opt {
            Some(skia_path) => {
                if let Some(ref mut existing) = surface.state.clip_mask {
                    existing.intersect_path(&skia_path, fill_rule, true, tf);
                } else if let Some(mut mask) = Mask::new(surface.width, surface.height) {
                    mask.fill_path(&skia_path, fill_rule, true, tf);
                    surface.state.clip_mask = Some(mask);
                }
            }
            None => {
                // Clipping to an empty path produces an empty clip mask.
                surface.state.clip_mask = Mask::new(surface.width, surface.height);
            }
        }
    }

    fn is_point_in_path(
        &mut self,
        dom: &Dom,
        node_id: NodeId,
        x: f32,
        y: f32,
        even_odd: bool,
        path2d_id: u32,
    ) -> bool {
        if path2d_id == 0 {
            let surface = self.ensure_surface_with_dom(dom, node_id);
            surface.current_path.contains_point(x, y, even_odd)
        } else {
            let ctm = self.ensure_surface_with_dom(dom, node_id).state.transform;
            let Some(path2d) = self.paths.get(&path2d_id) else {
                return false;
            };
            // Per Canvas 2D spec, `(x, y)` is in untransformed canvas space, while Path2D is in local space.
            let Some(inv) = ctm.invert() else {
                return false;
            };
            let mut pt = Point::from_xy(x, y);
            inv.map_point(&mut pt);
            path2d.contains_point(pt.x, pt.y, even_odd)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        dom: &mut Dom,
        node_id: NodeId,
        text: &str,
        x: f32,
        y: f32,
        max_width: Option<f32>,
        is_stroke: bool,
    ) {
        let (w_dom, h_dom) = canvas_dimensions_from_dom(dom, node_id);
        let (font, align, baseline) = {
            let surface = self
                .surfaces
                .entry(node_id)
                .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom));
            (
                surface.state.font_parsed.clone(),
                surface.state.text_align,
                surface.state.text_baseline,
            )
        };
        let text_ctx = self.text_ctx.get_or_insert_with(TextContext::new);
        let Some(geom) = build_text_geometry(
            text_ctx,
            &mut self.scale_cx,
            text,
            &font,
            align,
            baseline,
            x,
            y,
            max_width,
        ) else {
            return;
        };

        let surface = self
            .surfaces
            .entry(node_id)
            .or_insert_with(|| Canvas2dSurface::new(w_dom, h_dom));
        let style_val = if is_stroke {
            surface.state.stroke_style.clone()
        } else {
            surface.state.fill_style.clone()
        };
        let ctm = surface.state.transform;
        let combined_tf = ctm.pre_concat(geom.text_transform);

        if let Some(ref vector_path) = geom.vector_path {
            // Gradient shader coordinates are in CTM user space, while vector_path is in text-local space.
            let shader_tf = geom
                .text_transform
                .invert()
                .unwrap_or_else(Transform::identity);
            let Some(paint) = surface
                .state
                .build_paint(&style_val, &self.gradients, shader_tf)
            else {
                return;
            };
            if is_stroke {
                let stroke = surface.state.build_stroke();
                surface.draw_shadow_if_needed(|scratch, sp| {
                    scratch.stroke_path(vector_path, sp, &stroke, combined_tf, None);
                });
                if let Some(ref mut pm) = surface.pixmap {
                    pm.stroke_path(
                        vector_path,
                        &paint,
                        &stroke,
                        combined_tf,
                        surface.state.clip_mask.as_ref(),
                    );
                }
            } else {
                surface.draw_shadow_if_needed(|scratch, sp| {
                    scratch.fill_path(vector_path, sp, FillRule::Winding, combined_tf, None);
                });
                if let Some(ref mut pm) = surface.pixmap {
                    pm.fill_path(
                        vector_path,
                        &paint,
                        FillRule::Winding,
                        combined_tf,
                        surface.state.clip_mask.as_ref(),
                    );
                }
            }
        }

        // Fallback bitmap glyph blitting (e.g. bitmap/color fonts without vector outlines).
        if !geom.bitmap_glyphs.is_empty() {
            let color = match style_val {
                PaintStyle::Solid(c) => c,
                PaintStyle::Gradient(_) => [0, 0, 0, 255],
            };
            let global_alpha = surface.state.global_alpha;
            let blend_mode = surface.state.blend_mode;
            if let Some(ref mut pm) = surface.pixmap {
                for bg in &geom.bitmap_glyphs {
                    if let Some(mut gpm) = Pixmap::new(bg.width, bg.height) {
                        let dst = gpm.data_mut();
                        for (i, &cov) in bg.alpha.iter().enumerate() {
                            if i * 4 + 3 >= dst.len() {
                                break;
                            }
                            let a = (((cov as u32 * color[3] as u32) + 127) / 255) as u8;
                            let c = ColorU8::from_rgba(color[0], color[1], color[2], a).premultiply();
                            dst[i * 4] = c.red();
                            dst[i * 4 + 1] = c.green();
                            dst[i * 4 + 2] = c.blue();
                            dst[i * 4 + 3] = c.alpha();
                        }
                        let pp = PixmapPaint {
                            opacity: global_alpha,
                            blend_mode,
                            quality: FilterQuality::Bilinear,
                        };
                        let tf = combined_tf.pre_translate(bg.x, bg.y);
                        pm.draw_pixmap(0, 0, gpm.as_ref(), &pp, tf, surface.state.clip_mask.as_ref());
                    }
                }
            }
        }

        surface.flush_to_dom(dom, node_id);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_image_pixmap(
        &mut self,
        dom: &mut Dom,
        dst_node_id: NodeId,
        src_pm: &Pixmap,
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        dx: f32,
        dy: f32,
        dw: f32,
        dh: f32,
    ) {
        if ![sx, sy, sw, sh, dx, dy, dw, dh].iter().all(|v| v.is_finite()) {
            return;
        }
        if sw == 0.0 || sh == 0.0 || dw == 0.0 || dh == 0.0 {
            return;
        }
        let src_w = src_pm.width() as f32;
        let src_h = src_pm.height() as f32;
        if src_w <= 0.0 || src_h <= 0.0 {
            return;
        }

        // Normalize negative source/dest dimensions.
        let (nsx, nsw, flip_x) = if sw < 0.0 {
            (sx + sw, -sw, true)
        } else {
            (sx, sw, false)
        };
        let (nsy, nsh, flip_y) = if sh < 0.0 {
            (sy + sh, -sh, true)
        } else {
            (sy, sh, false)
        };
        let (ndx, ndw, dflip_x) = if dw < 0.0 {
            (dx + dw, -dw, true)
        } else {
            (dx, dw, false)
        };
        let (ndy, ndh, dflip_y) = if dh < 0.0 {
            (dy + dh, -dh, true)
        } else {
            (dy, dh, false)
        };

        // Clamp source rectangle to source pixmap bounds and adjust dest proportionally.
        let csx0 = nsx.clamp(0.0, src_w);
        let csy0 = nsy.clamp(0.0, src_h);
        let csx1 = (nsx + nsw).clamp(0.0, src_w);
        let csy1 = (nsy + nsh).clamp(0.0, src_h);
        let csw = csx1 - csx0;
        let csh = csy1 - csy0;
        if csw <= 0.0 || csh <= 0.0 {
            return;
        }

        let rx0 = (csx0 - nsx) / nsw;
        let ry0 = (csy0 - nsy) / nsh;
        let rw_ratio = csw / nsw;
        let rh_ratio = csh / nsh;
        let adj_dx = ndx + rx0 * ndw;
        let adj_dy = ndy + ry0 * ndh;
        let adj_dw = ndw * rw_ratio;
        let adj_dh = ndh * rh_ratio;

        // Crop integer sub-rectangle from source pixmap.
        let ix = (csx0.floor() as u32).min(src_pm.width().saturating_sub(1));
        let iy = (csy0.floor() as u32).min(src_pm.height().saturating_sub(1));
        let iw = ((csx1.ceil() as u32).saturating_sub(ix)).clamp(1, src_pm.width() - ix);
        let ih = ((csy1.ceil() as u32).saturating_sub(iy)).clamp(1, src_pm.height() - iy);

        let cropped_owned;
        let draw_ref = if ix == 0 && iy == 0 && iw == src_pm.width() && ih == src_pm.height() {
            src_pm.as_ref()
        } else {
            let Some(mut crop) = Pixmap::new(iw, ih) else {
                return;
            };
            let src_stride = (src_pm.width() * 4) as usize;
            let dst_stride = (iw * 4) as usize;
            let src_data = src_pm.data();
            let dst_data = crop.data_mut();
            for row in 0..ih as usize {
                let s_off = (iy as usize + row) * src_stride + (ix as usize) * 4;
                let d_off = row * dst_stride;
                dst_data[d_off..d_off + dst_stride]
                    .copy_from_slice(&src_data[s_off..s_off + dst_stride]);
            }
            cropped_owned = crop;
            cropped_owned.as_ref()
        };

        let surface = self.ensure_surface_with_dom(dom, dst_node_id);
        let quality = if surface.state.image_smoothing_enabled {
            FilterQuality::Bilinear
        } else {
            FilterQuality::Nearest
        };
        let pp = PixmapPaint {
            opacity: surface.state.global_alpha,
            blend_mode: surface.state.blend_mode,
            quality,
        };

        let mut scale_x = adj_dw / (iw as f32);
        let mut scale_y = adj_dh / (ih as f32);
        let mut tx = adj_dx;
        let mut ty = adj_dy;
        if flip_x ^ dflip_x {
            tx += adj_dw;
            scale_x = -scale_x;
        }
        if flip_y ^ dflip_y {
            ty += adj_dh;
            scale_y = -scale_y;
        }

        let draw_tf = surface
            .state
            .transform
            .pre_translate(tx, ty)
            .pre_scale(scale_x, scale_y);

        if let Some(ref mut pm) = surface.pixmap {
            pm.draw_pixmap(
                0,
                0,
                draw_ref,
                &pp,
                draw_tf,
                surface.state.clip_mask.as_ref(),
            );
        }
        surface.flush_to_dom(dom, dst_node_id);
    }
}

// ============================================================================
// Snapshot-safe V8 ExternalReference Registration & Binding Installation
// ============================================================================

pub(crate) fn push_canvas2d_external_references(v: &mut Vec<ExternalReference>) {
    let fns: &[v8::FunctionCallback] = &[
        cb_canvas_ensure_surface.map_fn_to(),
        cb_canvas_resize.map_fn_to(),
        cb_canvas_save.map_fn_to(),
        cb_canvas_restore.map_fn_to(),
        cb_canvas_reset.map_fn_to(),
        cb_canvas_set_transform.map_fn_to(),
        cb_canvas_transform.map_fn_to(),
        cb_canvas_translate.map_fn_to(),
        cb_canvas_rotate.map_fn_to(),
        cb_canvas_scale.map_fn_to(),
        cb_canvas_reset_transform.map_fn_to(),
        cb_canvas_get_transform.map_fn_to(),
        cb_canvas_set_state.map_fn_to(),
        cb_canvas_set_line_dash.map_fn_to(),
        cb_canvas_get_line_dash.map_fn_to(),
        cb_canvas_clear_rect.map_fn_to(),
        cb_canvas_fill_rect.map_fn_to(),
        cb_canvas_stroke_rect.map_fn_to(),
        cb_canvas_begin_path.map_fn_to(),
        cb_canvas_close_path.map_fn_to(),
        cb_canvas_move_to.map_fn_to(),
        cb_canvas_line_to.map_fn_to(),
        cb_canvas_quadratic_curve_to.map_fn_to(),
        cb_canvas_bezier_curve_to.map_fn_to(),
        cb_canvas_arc.map_fn_to(),
        cb_canvas_arc_to.map_fn_to(),
        cb_canvas_ellipse.map_fn_to(),
        cb_canvas_rect.map_fn_to(),
        cb_canvas_round_rect.map_fn_to(),
        cb_canvas_fill.map_fn_to(),
        cb_canvas_stroke.map_fn_to(),
        cb_canvas_clip.map_fn_to(),
        cb_canvas_is_point_in_path.map_fn_to(),
        cb_canvas_create_path2d.map_fn_to(),
        cb_canvas_path2d_op.map_fn_to(),
        cb_canvas_create_linear_gradient.map_fn_to(),
        cb_canvas_create_radial_gradient.map_fn_to(),
        cb_canvas_add_color_stop.map_fn_to(),
        cb_canvas_measure_text.map_fn_to(),
        cb_canvas_fill_text.map_fn_to(),
        cb_canvas_stroke_text.map_fn_to(),
        cb_canvas_get_image_data.map_fn_to(),
        cb_canvas_put_image_data.map_fn_to(),
        cb_canvas_draw_image_canvas.map_fn_to(),
        cb_canvas_draw_image_src.map_fn_to(),
        cb_canvas_to_data_url.map_fn_to(),
        cb_canvas_probe_image.map_fn_to(),
    ];
    for &function in fns {
        v.push(ExternalReference { function });
    }
}

fn set_canvas_fn(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<v8::Object>,
    name: &str,
    cb: impl v8::MapFnTo<v8::FunctionCallback>,
) {
    let key = v8::String::new(scope, name).unwrap();
    let tmpl = v8::FunctionTemplate::builder(cb).build(scope);
    let func = tmpl.get_function(scope).unwrap();
    obj.set(scope, key.into(), func.into());
}

/// Installs all snapshot-safe Canvas 2D & image-probing bindings onto `globalThis.__keelCanvas`.
pub(crate) fn install_canvas2d_bindings(scope: &mut v8::PinScope<'_, '_>) {
    let obj = v8::Object::new(scope);

    set_canvas_fn(scope, obj, "ensureSurface", cb_canvas_ensure_surface);
    set_canvas_fn(scope, obj, "resize", cb_canvas_resize);
    set_canvas_fn(scope, obj, "save", cb_canvas_save);
    set_canvas_fn(scope, obj, "restore", cb_canvas_restore);
    set_canvas_fn(scope, obj, "reset", cb_canvas_reset);
    set_canvas_fn(scope, obj, "setTransform", cb_canvas_set_transform);
    set_canvas_fn(scope, obj, "transform", cb_canvas_transform);
    set_canvas_fn(scope, obj, "translate", cb_canvas_translate);
    set_canvas_fn(scope, obj, "rotate", cb_canvas_rotate);
    set_canvas_fn(scope, obj, "scale", cb_canvas_scale);
    set_canvas_fn(scope, obj, "resetTransform", cb_canvas_reset_transform);
    set_canvas_fn(scope, obj, "getTransform", cb_canvas_get_transform);
    set_canvas_fn(scope, obj, "setState", cb_canvas_set_state);
    set_canvas_fn(scope, obj, "setLineDash", cb_canvas_set_line_dash);
    set_canvas_fn(scope, obj, "getLineDash", cb_canvas_get_line_dash);
    set_canvas_fn(scope, obj, "clearRect", cb_canvas_clear_rect);
    set_canvas_fn(scope, obj, "fillRect", cb_canvas_fill_rect);
    set_canvas_fn(scope, obj, "strokeRect", cb_canvas_stroke_rect);
    set_canvas_fn(scope, obj, "beginPath", cb_canvas_begin_path);
    set_canvas_fn(scope, obj, "closePath", cb_canvas_close_path);
    set_canvas_fn(scope, obj, "moveTo", cb_canvas_move_to);
    set_canvas_fn(scope, obj, "lineTo", cb_canvas_line_to);
    set_canvas_fn(scope, obj, "quadraticCurveTo", cb_canvas_quadratic_curve_to);
    set_canvas_fn(scope, obj, "bezierCurveTo", cb_canvas_bezier_curve_to);
    set_canvas_fn(scope, obj, "arc", cb_canvas_arc);
    set_canvas_fn(scope, obj, "arcTo", cb_canvas_arc_to);
    set_canvas_fn(scope, obj, "ellipse", cb_canvas_ellipse);
    set_canvas_fn(scope, obj, "rect", cb_canvas_rect);
    set_canvas_fn(scope, obj, "roundRect", cb_canvas_round_rect);
    set_canvas_fn(scope, obj, "fill", cb_canvas_fill);
    set_canvas_fn(scope, obj, "stroke", cb_canvas_stroke);
    set_canvas_fn(scope, obj, "clip", cb_canvas_clip);
    set_canvas_fn(scope, obj, "isPointInPath", cb_canvas_is_point_in_path);
    set_canvas_fn(scope, obj, "createPath2D", cb_canvas_create_path2d);
    set_canvas_fn(scope, obj, "path2dOp", cb_canvas_path2d_op);
    set_canvas_fn(scope, obj, "createLinearGradient", cb_canvas_create_linear_gradient);
    set_canvas_fn(scope, obj, "createRadialGradient", cb_canvas_create_radial_gradient);
    set_canvas_fn(scope, obj, "addColorStop", cb_canvas_add_color_stop);
    set_canvas_fn(scope, obj, "measureText", cb_canvas_measure_text);
    set_canvas_fn(scope, obj, "fillText", cb_canvas_fill_text);
    set_canvas_fn(scope, obj, "strokeText", cb_canvas_stroke_text);
    set_canvas_fn(scope, obj, "getImageData", cb_canvas_get_image_data);
    set_canvas_fn(scope, obj, "putImageData", cb_canvas_put_image_data);
    set_canvas_fn(scope, obj, "drawImageCanvas", cb_canvas_draw_image_canvas);
    set_canvas_fn(scope, obj, "drawImageSrc", cb_canvas_draw_image_src);
    set_canvas_fn(scope, obj, "toDataURL", cb_canvas_to_data_url);
    set_canvas_fn(scope, obj, "probeImage", cb_canvas_probe_image);

    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, "__keelCanvas").unwrap();
    global.set(scope, key.into(), obj.into());
}

// ============================================================================
// V8 Callback Helpers
// ============================================================================

#[inline]
fn arg_node_id(scope: &mut v8::PinScope<'_, '_>, args: &v8::FunctionCallbackArguments, idx: i32) -> NodeId {
    args.get(idx).uint32_value(scope).unwrap_or(0) as NodeId
}

#[inline]
fn arg_u32(scope: &mut v8::PinScope<'_, '_>, args: &v8::FunctionCallbackArguments, idx: i32) -> u32 {
    args.get(idx).uint32_value(scope).unwrap_or(0)
}

#[inline]
fn arg_f32(scope: &mut v8::PinScope<'_, '_>, args: &v8::FunctionCallbackArguments, idx: i32) -> f32 {
    args.get(idx).number_value(scope).unwrap_or(f64::NAN) as f32
}

#[inline]
fn arg_bool(scope: &mut v8::PinScope<'_, '_>, args: &v8::FunctionCallbackArguments, idx: i32) -> bool {
    args.get(idx).boolean_value(scope)
}

fn with_canvas_and_dom<R>(
    scope: &mut v8::PinScope<'_, '_>,
    f: impl FnOnce(&mut Canvas2dState, &mut Dom) -> R,
) -> Option<R> {
    let slot = scope.get_slot::<HostSlot>()?;
    let dom_ptr = slot.dom.get();
    if dom_ptr.is_null() {
        return None;
    }
    let mut c2d = slot.canvas2d.borrow_mut();
    // SAFETY: `V8Runtime::with_bound_dom` holds exclusive `&mut Dom` for this synchronous turn.
    let dom = unsafe { &mut *dom_ptr };
    Some(f(&mut c2d, dom))
}

fn with_canvas<R>(
    scope: &mut v8::PinScope<'_, '_>,
    f: impl FnOnce(&mut Canvas2dState) -> R,
) -> Option<R> {
    let slot = scope.get_slot::<HostSlot>()?;
    let mut c2d = slot.canvas2d.borrow_mut();
    Some(f(&mut c2d))
}

/// Safely reads/writes an `ArrayBufferView`'s underlying byte slice.
fn with_view_bytes<R>(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<v8::Value>,
    f: impl FnOnce(&mut [u8]) -> R,
) -> Option<R> {
    let view = v8::Local::<v8::ArrayBufferView>::try_from(val).ok()?;
    let byte_len = view.byte_length();
    let byte_off = view.byte_offset();
    let k_buffer = v8::String::new(scope, "buffer").unwrap();
    let store = if let Some(inner) = view.get(scope, k_buffer.into()) {
        if let Ok(ab) = v8::Local::<v8::ArrayBuffer>::try_from(inner) {
            if ab.was_detached() {
                return None;
            }
            ab.get_backing_store()
        } else if let Ok(sab) = v8::Local::<v8::SharedArrayBuffer>::try_from(inner) {
            sab.get_backing_store()
        } else {
            view.get_backing_store()?
        }
    } else {
        view.get_backing_store()?
    };
    if byte_off
        .checked_add(byte_len)
        .is_none_or(|end| end > store.byte_length())
    {
        return None;
    }
    if byte_len == 0 {
        return Some(f(&mut []));
    }
    let data_ptr = store.data()?;
    // SAFETY: Bounds validated above; V8 executes synchronously on this thread.
    let slice = unsafe {
        std::slice::from_raw_parts_mut((data_ptr.as_ptr() as *mut u8).add(byte_off), byte_len)
    };
    Some(f(slice))
}

// ============================================================================
// V8 Host Callbacks (`globalThis.__keelCanvas.*`)
// ============================================================================

fn cb_canvas_ensure_surface(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let w = arg_u32(scope, &args, 1);
    let h = arg_u32(scope, &args, 2);
    with_canvas(scope, |c2d| {
        c2d.surfaces
            .entry(id)
            .or_insert_with(|| Canvas2dSurface::new(w, h));
    });
}

fn cb_canvas_resize(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let w = arg_u32(scope, &args, 1);
    let h = arg_u32(scope, &args, 2);
    with_canvas_and_dom(scope, |c2d, dom| {
        let surface = c2d
            .surfaces
            .entry(id)
            .or_insert_with(|| Canvas2dSurface::new(w, h));
        surface.reset_with_size(w, h);
        surface.flush_to_dom(dom, id);
    });
}

fn cb_canvas_save(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let cloned = s.state.clone();
        s.stack.push(cloned);
    });
}

fn cb_canvas_restore(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        if let Some(prev) = s.stack.pop() {
            s.state = prev;
        }
    });
}

fn cb_canvas_reset(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let (w, h) = (s.width, s.height);
        s.reset_with_size(w, h);
        s.flush_to_dom(dom, id);
    });
}

fn cb_canvas_set_transform(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let a = arg_f32(scope, &args, 1);
    let b = arg_f32(scope, &args, 2);
    let c = arg_f32(scope, &args, 3);
    let d = arg_f32(scope, &args, 4);
    let e = arg_f32(scope, &args, 5);
    let f = arg_f32(scope, &args, 6);
    if ![a, b, c, d, e, f].iter().all(|v| v.is_finite()) {
        return;
    }
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        s.state.transform = Transform::from_row(a, b, c, d, e, f);
    });
}

fn cb_canvas_transform(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let a = arg_f32(scope, &args, 1);
    let b = arg_f32(scope, &args, 2);
    let c = arg_f32(scope, &args, 3);
    let d = arg_f32(scope, &args, 4);
    let e = arg_f32(scope, &args, 5);
    let f = arg_f32(scope, &args, 6);
    if ![a, b, c, d, e, f].iter().all(|v| v.is_finite()) {
        return;
    }
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        s.state.transform = s
            .state
            .transform
            .pre_concat(Transform::from_row(a, b, c, d, e, f));
    });
}

fn cb_canvas_translate(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    if !x.is_finite() || !y.is_finite() {
        return;
    }
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        s.state.transform = s.state.transform.pre_translate(x, y);
    });
}

fn cb_canvas_rotate(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let angle = arg_f32(scope, &args, 1);
    if !angle.is_finite() {
        return;
    }
    let (sin, cos) = angle.sin_cos();
    let rot = Transform::from_row(cos, sin, -sin, cos, 0.0, 0.0);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        s.state.transform = s.state.transform.pre_concat(rot);
    });
}

fn cb_canvas_scale(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let sx = arg_f32(scope, &args, 1);
    let sy = arg_f32(scope, &args, 2);
    if !sx.is_finite() || !sy.is_finite() {
        return;
    }
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        s.state.transform = s.state.transform.pre_scale(sx, sy);
    });
}

fn cb_canvas_reset_transform(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        s.state.transform = Transform::identity();
    });
}

fn cb_canvas_get_transform(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let t = with_canvas_and_dom(scope, |c2d, dom| {
        c2d.ensure_surface_with_dom(dom, id).state.transform
    })
    .unwrap_or_else(Transform::identity);

    let vals = [t.sx, t.ky, t.kx, t.sy, t.tx, t.ty];
    let arr = v8::Array::new(scope, 6);
    for (i, v) in vals.iter().enumerate() {
        let n = v8::Number::new(scope, *v as f64);
        arr.set_index(scope, i as u32, n.into());
    }
    rv.set(arr.into());
}

/// Property opcodes for `cb_canvas_set_state`:
/// 0: fillStyle color -> returns normalized CSS color string or null
/// 1: fillStyle gradient id -> returns bool
/// 2: strokeStyle color -> returns normalized CSS color string or null
/// 3: strokeStyle gradient id -> returns bool
/// 4: lineWidth (f64) -> returns bool
/// 5: lineCap (string) -> returns bool
/// 6: lineJoin (string) -> returns bool
/// 7: miterLimit (f64) -> returns bool
/// 8: lineDashOffset (f64) -> returns bool
/// 9: globalAlpha (f64) -> returns bool
/// 10: globalCompositeOperation (string) -> returns bool
/// 11: font (string) -> returns bool
/// 12: textAlign (string) -> returns bool
/// 13: textBaseline (string) -> returns bool
/// 14: shadowColor (string) -> returns normalized CSS color string or null
/// 15: shadowBlur (f64) -> returns bool
/// 16: shadowOffsetX (f64) -> returns bool
/// 17: shadowOffsetY (f64) -> returns bool
/// 18: imageSmoothingEnabled (bool) -> returns bool
fn cb_canvas_set_state(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let prop = arg_u32(scope, &args, 1);

    match prop {
        0 | 2 | 14 => {
            let color_str = args.get(2).to_rust_string_lossy(scope);
            let Some(rgba) = parse_css_color(&color_str) else {
                rv.set_null();
                return;
            };
            with_canvas_and_dom(scope, |c2d, dom| {
                let s = c2d.ensure_surface_with_dom(dom, id);
                match prop {
                    0 => s.state.fill_style = PaintStyle::Solid(rgba),
                    2 => s.state.stroke_style = PaintStyle::Solid(rgba),
                    14 => s.state.shadow_color = rgba,
                    _ => {}
                }
            });
            let normalized = serialize_canvas_color(rgba);
            let v8s = v8::String::new(scope, &normalized).unwrap();
            rv.set(v8s.into());
        }
        1 | 3 => {
            let gid = arg_u32(scope, &args, 2);
            let ok = with_canvas_and_dom(scope, |c2d, dom| {
                if !c2d.gradients.contains_key(&gid) {
                    return false;
                }
                let s = c2d.ensure_surface_with_dom(dom, id);
                if prop == 1 {
                    s.state.fill_style = PaintStyle::Gradient(gid);
                } else {
                    s.state.stroke_style = PaintStyle::Gradient(gid);
                }
                true
            })
            .unwrap_or(false);
            rv.set_bool(ok);
        }
        4 => {
            let v = arg_f32(scope, &args, 2);
            if v.is_finite() && v > 0.0 {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.line_width = v;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        5 => {
            let s_val = args.get(2).to_rust_string_lossy(scope);
            let cap = match s_val.as_str() {
                "butt" => Some(LineCap::Butt),
                "round" => Some(LineCap::Round),
                "square" => Some(LineCap::Square),
                _ => None,
            };
            if let Some(c) = cap {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.line_cap = c;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        6 => {
            let s_val = args.get(2).to_rust_string_lossy(scope);
            let join = match s_val.as_str() {
                "miter" => Some(LineJoin::Miter),
                "round" => Some(LineJoin::Round),
                "bevel" => Some(LineJoin::Bevel),
                _ => None,
            };
            if let Some(j) = join {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.line_join = j;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        7 => {
            let v = arg_f32(scope, &args, 2);
            if v.is_finite() && v > 0.0 {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.miter_limit = v;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        8 => {
            let v = arg_f32(scope, &args, 2);
            if v.is_finite() {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.line_dash_offset = v;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        9 => {
            let v = arg_f32(scope, &args, 2);
            if v.is_finite() && (0.0..=1.0).contains(&v) {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.global_alpha = v;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        10 => {
            let s_val = args.get(2).to_rust_string_lossy(scope);
            if let Some(bm) = parse_blend_mode(&s_val) {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.blend_mode = bm;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        11 => {
            let s_val = args.get(2).to_rust_string_lossy(scope);
            if let Some(parsed) = parse_css_font(&s_val) {
                with_canvas_and_dom(scope, |c2d, dom| {
                    let s = c2d.ensure_surface_with_dom(dom, id);
                    s.state.font_raw = s_val;
                    s.state.font_parsed = parsed;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        12 => {
            let s_val = args.get(2).to_rust_string_lossy(scope);
            let align = match s_val.as_str() {
                "start" => Some(TextAlign::Start),
                "end" => Some(TextAlign::End),
                "left" => Some(TextAlign::Left),
                "right" => Some(TextAlign::Right),
                "center" => Some(TextAlign::Center),
                _ => None,
            };
            if let Some(a) = align {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.text_align = a;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        13 => {
            let s_val = args.get(2).to_rust_string_lossy(scope);
            let bl = match s_val.as_str() {
                "top" => Some(TextBaseline::Top),
                "hanging" => Some(TextBaseline::Hanging),
                "middle" => Some(TextBaseline::Middle),
                "alphabetic" => Some(TextBaseline::Alphabetic),
                "ideographic" => Some(TextBaseline::Ideographic),
                "bottom" => Some(TextBaseline::Bottom),
                _ => None,
            };
            if let Some(b) = bl {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.text_baseline = b;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        15 => {
            let v = arg_f32(scope, &args, 2);
            if v.is_finite() && v >= 0.0 {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.shadow_blur = v;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        16 => {
            let v = arg_f32(scope, &args, 2);
            if v.is_finite() {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.shadow_offset_x = v;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        17 => {
            let v = arg_f32(scope, &args, 2);
            if v.is_finite() {
                with_canvas_and_dom(scope, |c2d, dom| {
                    c2d.ensure_surface_with_dom(dom, id).state.shadow_offset_y = v;
                });
                rv.set_bool(true);
            } else {
                rv.set_bool(false);
            }
        }
        18 => {
            let b = arg_bool(scope, &args, 2);
            with_canvas_and_dom(scope, |c2d, dom| {
                c2d.ensure_surface_with_dom(dom, id)
                    .state
                    .image_smoothing_enabled = b;
            });
            rv.set_bool(true);
        }
        _ => rv.set_bool(false),
    }
}

fn cb_canvas_set_line_dash(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let Ok(arr) = v8::Local::<v8::Array>::try_from(args.get(1)) else {
        return;
    };
    let len = arr.length();
    let mut segs = Vec::with_capacity(len as usize);
    for i in 0..len {
        let Some(el) = arr.get_index(scope, i) else {
            return;
        };
        let Some(v) = el.number_value(scope) else {
            return;
        };
        let fv = v as f32;
        if !fv.is_finite() || fv < 0.0 {
            return;
        }
        segs.push(fv);
    }
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        if segs.len() % 2 == 1 {
            let copy = segs.clone();
            segs.extend_from_slice(&copy);
        }
        s.state.line_dash = segs;
    });
}

fn cb_canvas_get_line_dash(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let segs = with_canvas_and_dom(scope, |c2d, dom| {
        c2d.ensure_surface_with_dom(dom, id).state.line_dash.clone()
    })
    .unwrap_or_default();
    let arr = v8::Array::new(scope, segs.len() as i32);
    for (i, v) in segs.iter().enumerate() {
        let n = v8::Number::new(scope, *v as f64);
        arr.set_index(scope, i as u32, n.into());
    }
    rv.set(arr.into());
}

fn cb_canvas_clear_rect(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    let w = arg_f32(scope, &args, 3);
    let h = arg_f32(scope, &args, 4);
    with_canvas_and_dom(scope, |c2d, dom| c2d.clear_rect(dom, id, x, y, w, h));
}

fn cb_canvas_fill_rect(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    let w = arg_f32(scope, &args, 3);
    let h = arg_f32(scope, &args, 4);
    with_canvas_and_dom(scope, |c2d, dom| c2d.fill_rect(dom, id, x, y, w, h));
}

fn cb_canvas_stroke_rect(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    let w = arg_f32(scope, &args, 3);
    let h = arg_f32(scope, &args, 4);
    with_canvas_and_dom(scope, |c2d, dom| c2d.stroke_rect(dom, id, x, y, w, h));
}

fn cb_canvas_begin_path(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    with_canvas_and_dom(scope, |c2d, dom| {
        c2d.ensure_surface_with_dom(dom, id).current_path.clear();
    });
}

fn cb_canvas_close_path(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    with_canvas_and_dom(scope, |c2d, dom| {
        c2d.ensure_surface_with_dom(dom, id)
            .current_path
            .close_path();
    });
}

fn cb_canvas_move_to(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let t = s.state.transform;
        s.current_path.move_to(t, x, y);
    });
}

fn cb_canvas_line_to(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let t = s.state.transform;
        s.current_path.line_to(t, x, y);
    });
}

fn cb_canvas_quadratic_curve_to(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let cpx = arg_f32(scope, &args, 1);
    let cpy = arg_f32(scope, &args, 2);
    let x = arg_f32(scope, &args, 3);
    let y = arg_f32(scope, &args, 4);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let t = s.state.transform;
        s.current_path.quad_to(t, cpx, cpy, x, y);
    });
}

fn cb_canvas_bezier_curve_to(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let cp1x = arg_f32(scope, &args, 1);
    let cp1y = arg_f32(scope, &args, 2);
    let cp2x = arg_f32(scope, &args, 3);
    let cp2y = arg_f32(scope, &args, 4);
    let x = arg_f32(scope, &args, 5);
    let y = arg_f32(scope, &args, 6);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let t = s.state.transform;
        s.current_path
            .cubic_to(t, cp1x, cp1y, cp2x, cp2y, x, y);
    });
}

fn cb_canvas_arc(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    let r = arg_f32(scope, &args, 3);
    let start = arg_f32(scope, &args, 4);
    let end = arg_f32(scope, &args, 5);
    let ccw = arg_bool(scope, &args, 6);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let t = s.state.transform;
        s.current_path
            .ellipse(t, x, y, r, r, 0.0, start, end, ccw);
    });
}

fn cb_canvas_arc_to(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x1 = arg_f32(scope, &args, 1);
    let y1 = arg_f32(scope, &args, 2);
    let x2 = arg_f32(scope, &args, 3);
    let y2 = arg_f32(scope, &args, 4);
    let r = arg_f32(scope, &args, 5);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let t = s.state.transform;
        s.current_path.arc_to(t, x1, y1, x2, y2, r);
    });
}

fn cb_canvas_ellipse(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    let rx = arg_f32(scope, &args, 3);
    let ry = arg_f32(scope, &args, 4);
    let rot = arg_f32(scope, &args, 5);
    let start = arg_f32(scope, &args, 6);
    let end = arg_f32(scope, &args, 7);
    let ccw = arg_bool(scope, &args, 8);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let t = s.state.transform;
        s.current_path
            .ellipse(t, x, y, rx, ry, rot, start, end, ccw);
    });
}

fn cb_canvas_rect(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    let w = arg_f32(scope, &args, 3);
    let h = arg_f32(scope, &args, 4);
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let t = s.state.transform;
        s.current_path.rect(t, x, y, w, h);
    });
}

fn cb_canvas_round_rect(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    let w = arg_f32(scope, &args, 3);
    let h = arg_f32(scope, &args, 4);
    let radii = [
        [arg_f32(scope, &args, 5), arg_f32(scope, &args, 6)],
        [arg_f32(scope, &args, 7), arg_f32(scope, &args, 8)],
        [arg_f32(scope, &args, 9), arg_f32(scope, &args, 10)],
        [arg_f32(scope, &args, 11), arg_f32(scope, &args, 12)],
    ];
    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let t = s.state.transform;
        s.current_path.round_rect(t, x, y, w, h, radii);
    });
}

fn cb_canvas_fill(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let even_odd = arg_bool(scope, &args, 1);
    let path2d_id = arg_u32(scope, &args, 2);
    with_canvas_and_dom(scope, |c2d, dom| {
        c2d.fill_path(dom, id, even_odd, path2d_id);
    });
}

fn cb_canvas_stroke(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let path2d_id = arg_u32(scope, &args, 1);
    with_canvas_and_dom(scope, |c2d, dom| {
        c2d.stroke_path(dom, id, path2d_id);
    });
}

fn cb_canvas_clip(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let even_odd = arg_bool(scope, &args, 1);
    let path2d_id = arg_u32(scope, &args, 2);
    with_canvas_and_dom(scope, |c2d, dom| {
        c2d.clip_path(dom, id, even_odd, path2d_id);
    });
}

fn cb_canvas_is_point_in_path(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let x = arg_f32(scope, &args, 1);
    let y = arg_f32(scope, &args, 2);
    let even_odd = arg_bool(scope, &args, 3);
    let path2d_id = arg_u32(scope, &args, 4);
    let hit = with_canvas_and_dom(scope, |c2d, dom| {
        c2d.is_point_in_path(dom, id, x, y, even_odd, path2d_id)
    })
    .unwrap_or(false);
    rv.set_bool(hit);
}

fn cb_canvas_create_path2d(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let src_id = arg_u32(scope, &args, 0);
    let new_id = with_canvas(scope, |c2d| {
        let path = if src_id != 0 {
            c2d.paths.get(&src_id).cloned().unwrap_or_default()
        } else {
            ReusablePath::default()
        };
        let pid = c2d.alloc_id();
        c2d.paths.insert(pid, path);
        pid
    })
    .unwrap_or(0);
    rv.set_uint32(new_id);
}

/// Op codes for `Path2D` mutation:
/// 0: closePath()
/// 1: moveTo(x, y)
/// 2: lineTo(x, y)
/// 3: quadraticCurveTo(cpx, cpy, x, y)
/// 4: bezierCurveTo(cp1x, cp1y, cp2x, cp2y, x, y)
/// 5: arc(x, y, r, start, end, ccw)
/// 6: arcTo(x1, y1, x2, y2, r)
/// 7: ellipse(x, y, rx, ry, rot, start, end, ccw)
/// 8: rect(x, y, w, h)
/// 9: roundRect(x, y, w, h, tlx, tly, trx, try, brx, bry, blx, bly)
/// 10: addPath(otherPathId, a, b, c, d, e, f)
fn cb_canvas_path2d_op(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let pid = arg_u32(scope, &args, 0);
    let op = arg_u32(scope, &args, 1);
    let id_tf = Transform::identity();
    match op {
        0 => {
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.close_path();
                }
            });
        }
        1 => {
            let x = arg_f32(scope, &args, 2);
            let y = arg_f32(scope, &args, 3);
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.move_to(id_tf, x, y);
                }
            });
        }
        2 => {
            let x = arg_f32(scope, &args, 2);
            let y = arg_f32(scope, &args, 3);
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.line_to(id_tf, x, y);
                }
            });
        }
        3 => {
            let cpx = arg_f32(scope, &args, 2);
            let cpy = arg_f32(scope, &args, 3);
            let x = arg_f32(scope, &args, 4);
            let y = arg_f32(scope, &args, 5);
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.quad_to(id_tf, cpx, cpy, x, y);
                }
            });
        }
        4 => {
            let c1x = arg_f32(scope, &args, 2);
            let c1y = arg_f32(scope, &args, 3);
            let c2x = arg_f32(scope, &args, 4);
            let c2y = arg_f32(scope, &args, 5);
            let x = arg_f32(scope, &args, 6);
            let y = arg_f32(scope, &args, 7);
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.cubic_to(id_tf, c1x, c1y, c2x, c2y, x, y);
                }
            });
        }
        5 => {
            let x = arg_f32(scope, &args, 2);
            let y = arg_f32(scope, &args, 3);
            let r = arg_f32(scope, &args, 4);
            let start = arg_f32(scope, &args, 5);
            let end = arg_f32(scope, &args, 6);
            let ccw = arg_bool(scope, &args, 7);
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.ellipse(id_tf, x, y, r, r, 0.0, start, end, ccw);
                }
            });
        }
        6 => {
            let x1 = arg_f32(scope, &args, 2);
            let y1 = arg_f32(scope, &args, 3);
            let x2 = arg_f32(scope, &args, 4);
            let y2 = arg_f32(scope, &args, 5);
            let r = arg_f32(scope, &args, 6);
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.arc_to(id_tf, x1, y1, x2, y2, r);
                }
            });
        }
        7 => {
            let x = arg_f32(scope, &args, 2);
            let y = arg_f32(scope, &args, 3);
            let rx = arg_f32(scope, &args, 4);
            let ry = arg_f32(scope, &args, 5);
            let rot = arg_f32(scope, &args, 6);
            let start = arg_f32(scope, &args, 7);
            let end = arg_f32(scope, &args, 8);
            let ccw = arg_bool(scope, &args, 9);
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.ellipse(id_tf, x, y, rx, ry, rot, start, end, ccw);
                }
            });
        }
        8 => {
            let x = arg_f32(scope, &args, 2);
            let y = arg_f32(scope, &args, 3);
            let w = arg_f32(scope, &args, 4);
            let h = arg_f32(scope, &args, 5);
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.rect(id_tf, x, y, w, h);
                }
            });
        }
        9 => {
            let x = arg_f32(scope, &args, 2);
            let y = arg_f32(scope, &args, 3);
            let w = arg_f32(scope, &args, 4);
            let h = arg_f32(scope, &args, 5);
            let radii = [
                [arg_f32(scope, &args, 6), arg_f32(scope, &args, 7)],
                [arg_f32(scope, &args, 8), arg_f32(scope, &args, 9)],
                [arg_f32(scope, &args, 10), arg_f32(scope, &args, 11)],
                [arg_f32(scope, &args, 12), arg_f32(scope, &args, 13)],
            ];
            with_canvas(scope, |c2d| {
                if let Some(p) = c2d.paths.get_mut(&pid) {
                    p.round_rect(id_tf, x, y, w, h, radii);
                }
            });
        }
        10 => {
            let other_id = arg_u32(scope, &args, 2);
            let a = arg_f32(scope, &args, 3);
            let b = arg_f32(scope, &args, 4);
            let c = arg_f32(scope, &args, 5);
            let d = arg_f32(scope, &args, 6);
            let e = arg_f32(scope, &args, 7);
            let f = arg_f32(scope, &args, 8);
            let tf = if [a, b, c, d, e, f].iter().all(|v| v.is_finite()) {
                Transform::from_row(a, b, c, d, e, f)
            } else {
                Transform::identity()
            };
            with_canvas(scope, |c2d| {
                if let Some(other) = c2d.paths.get(&other_id).cloned()
                    && let Some(dst) = c2d.paths.get_mut(&pid)
                {
                    dst.append_transformed(&other, tf);
                }
            });
        }
        _ => {}
    }
}

fn cb_canvas_create_linear_gradient(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let x0 = arg_f32(scope, &args, 0);
    let y0 = arg_f32(scope, &args, 1);
    let x1 = arg_f32(scope, &args, 2);
    let y1 = arg_f32(scope, &args, 3);
    let gid = with_canvas(scope, |c2d| {
        let id = c2d.alloc_id();
        c2d.gradients.insert(
            id,
            GradientDef {
                kind: GradientKind::Linear { x0, y0, x1, y1 },
                stops: Vec::new(),
            },
        );
        id
    })
    .unwrap_or(0);
    rv.set_uint32(gid);
}

fn cb_canvas_create_radial_gradient(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let x0 = arg_f32(scope, &args, 0);
    let y0 = arg_f32(scope, &args, 1);
    let r0 = arg_f32(scope, &args, 2);
    let x1 = arg_f32(scope, &args, 3);
    let y1 = arg_f32(scope, &args, 4);
    let r1 = arg_f32(scope, &args, 5);
    let gid = with_canvas(scope, |c2d| {
        let id = c2d.alloc_id();
        c2d.gradients.insert(
            id,
            GradientDef {
                kind: GradientKind::Radial {
                    x0,
                    y0,
                    r0,
                    x1,
                    y1,
                    r1,
                },
                stops: Vec::new(),
            },
        );
        id
    })
    .unwrap_or(0);
    rv.set_uint32(gid);
}

fn cb_canvas_add_color_stop(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let gid = arg_u32(scope, &args, 0);
    let offset = arg_f32(scope, &args, 1);
    let color_str = args.get(2).to_rust_string_lossy(scope);
    if !offset.is_finite() || !(0.0..=1.0).contains(&offset) {
        rv.set_int32(-1); // IndexSizeError
        return;
    }
    let Some(rgba) = parse_css_color(&color_str) else {
        rv.set_int32(-2); // SyntaxError
        return;
    };
    with_canvas(scope, |c2d| {
        if let Some(g) = c2d.gradients.get_mut(&gid) {
            g.stops.push((offset, rgba));
        }
    });
    rv.set_int32(0);
}

fn cb_canvas_measure_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let text = args.get(1).to_rust_string_lossy(scope);
    let measured = with_canvas_and_dom(scope, |c2d, dom| {
        let (font, align, baseline) = {
            let s = c2d.ensure_surface_with_dom(dom, id);
            (
                s.state.font_parsed.clone(),
                s.state.text_align,
                s.state.text_baseline,
            )
        };
        let text_ctx = c2d.text_ctx.get_or_insert_with(TextContext::new);
        measure_canvas_text(text_ctx, &mut c2d.scale_cx, &text, &font, align, baseline)
    });

    let m = measured.unwrap_or(MeasuredText {
        width: 0.0,
        actual_left: 0.0,
        actual_right: 0.0,
        actual_ascent: 0.0,
        actual_descent: 0.0,
        font_ascent: 8.0,
        font_descent: 2.0,
    });
    let vals = [
        m.width,
        m.actual_left,
        m.actual_right,
        m.actual_ascent,
        m.actual_descent,
        m.font_ascent,
        m.font_descent,
    ];
    let arr = v8::Array::new(scope, vals.len() as i32);
    for (i, v) in vals.iter().enumerate() {
        let n = v8::Number::new(scope, *v as f64);
        arr.set_index(scope, i as u32, n.into());
    }
    rv.set(arr.into());
}

fn cb_canvas_fill_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let text = args.get(1).to_rust_string_lossy(scope);
    let x = arg_f32(scope, &args, 2);
    let y = arg_f32(scope, &args, 3);
    let mw_arg = args.get(4);
    let max_width = if mw_arg.is_undefined() || mw_arg.is_null() {
        None
    } else {
        Some(mw_arg.number_value(scope).unwrap_or(f64::NAN) as f32)
    };
    with_canvas_and_dom(scope, |c2d, dom| {
        c2d.draw_text(dom, id, &text, x, y, max_width, false);
    });
}

fn cb_canvas_stroke_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let text = args.get(1).to_rust_string_lossy(scope);
    let x = arg_f32(scope, &args, 2);
    let y = arg_f32(scope, &args, 3);
    let mw_arg = args.get(4);
    let max_width = if mw_arg.is_undefined() || mw_arg.is_null() {
        None
    } else {
        Some(mw_arg.number_value(scope).unwrap_or(f64::NAN) as f32)
    };
    with_canvas_and_dom(scope, |c2d, dom| {
        c2d.draw_text(dom, id, &text, x, y, max_width, true);
    });
}

/// Copies straight RGBA8 pixels from canvas `(sx, sy, sw, sh)` directly into `dstView` (`Uint8ClampedArray`).
fn cb_canvas_get_image_data(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let sx = args.get(1).int32_value(scope).unwrap_or(0);
    let sy = args.get(2).int32_value(scope).unwrap_or(0);
    let sw = args.get(3).uint32_value(scope).unwrap_or(0);
    let sh = args.get(4).uint32_value(scope).unwrap_or(0);
    let dst_val = args.get(5);
    if sw == 0 || sh == 0 {
        return;
    }

    // Snapshot straight pixels from the pixmap (only overlapping region).
    let extracted = with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        let Some(ref pm) = s.pixmap else {
            return None;
        };
        let pw = pm.width() as i32;
        let ph = pm.height() as i32;
        let src = pm.data();
        let mut out = vec![0u8; (sw as usize) * (sh as usize) * 4];
        for row in 0..sh as i32 {
            let py = sy + row;
            if py < 0 || py >= ph {
                continue;
            }
            for col in 0..sw as i32 {
                let px = sx + col;
                if px < 0 || px >= pw {
                    continue;
                }
                let s_idx = ((py * pw + px) * 4) as usize;
                let d_idx = ((row * sw as i32 + col) * 4) as usize;
                let a = src[s_idx + 3];
                if a == 0 {
                    // already zeroed
                } else if a == 255 {
                    out[d_idx..d_idx + 4].copy_from_slice(&src[s_idx..s_idx + 4]);
                } else {
                    let a_u32 = a as u32;
                    let half = a_u32 / 2;
                    out[d_idx] = (((src[s_idx] as u32) * 255 + half) / a_u32).min(255) as u8;
                    out[d_idx + 1] =
                        (((src[s_idx + 1] as u32) * 255 + half) / a_u32).min(255) as u8;
                    out[d_idx + 2] =
                        (((src[s_idx + 2] as u32) * 255 + half) / a_u32).min(255) as u8;
                    out[d_idx + 3] = a;
                }
            }
        }
        Some(out)
    })
    .flatten();

    if let Some(pixels) = extracted {
        with_view_bytes(scope, dst_val, |dst| {
            let n = dst.len().min(pixels.len());
            dst[..n].copy_from_slice(&pixels[..n]);
        });
    }
}

/// Writes straight RGBA8 pixels from `srcView` (`Uint8ClampedArray`) directly into canvas pixmap.
fn cb_canvas_put_image_data(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let src_val = args.get(1);
    let img_w = arg_u32(scope, &args, 2) as i32;
    let img_h = arg_u32(scope, &args, 3) as i32;
    let dx = args.get(4).int32_value(scope).unwrap_or(0);
    let dy = args.get(5).int32_value(scope).unwrap_or(0);
    let dirty_x = args.get(6).int32_value(scope).unwrap_or(0);
    let dirty_y = args.get(7).int32_value(scope).unwrap_or(0);
    let dirty_w = args.get(8).int32_value(scope).unwrap_or(img_w);
    let dirty_h = args.get(9).int32_value(scope).unwrap_or(img_h);
    if img_w <= 0 || img_h <= 0 {
        return;
    }

    // Normalize negative dirty width/height per HTML Canvas 2D spec.
    let (mut rx0, mut rw) = if dirty_w < 0 {
        (dirty_x + dirty_w, -dirty_w)
    } else {
        (dirty_x, dirty_w)
    };
    let (mut ry0, mut rh) = if dirty_h < 0 {
        (dirty_y + dirty_h, -dirty_h)
    } else {
        (dirty_y, dirty_h)
    };
    if rx0 < 0 {
        rw += rx0;
        rx0 = 0;
    }
    if ry0 < 0 {
        rh += ry0;
        ry0 = 0;
    }
    let rx1 = (rx0 + rw).min(img_w);
    let ry1 = (ry0 + rh).min(img_h);
    if rx1 <= rx0 || ry1 <= ry0 {
        return;
    }

    let Some(src_copy) = with_view_bytes(scope, src_val, |b| b.to_vec()) else {
        return;
    };
    if src_copy.len() < (img_w as usize) * (img_h as usize) * 4 {
        return;
    }

    with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        if let Some(ref mut pm) = s.pixmap {
            let pw = pm.width() as i32;
            let ph = pm.height() as i32;
            let dst = pm.data_mut();
            for iy in ry0..ry1 {
                let py = dy + iy;
                if py < 0 || py >= ph {
                    continue;
                }
                for ix in rx0..rx1 {
                    let px = dx + ix;
                    if px < 0 || px >= pw {
                        continue;
                    }
                    let s_idx = ((iy * img_w + ix) * 4) as usize;
                    let d_idx = ((py * pw + px) * 4) as usize;
                    let c = ColorU8::from_rgba(
                        src_copy[s_idx],
                        src_copy[s_idx + 1],
                        src_copy[s_idx + 2],
                        src_copy[s_idx + 3],
                    )
                    .premultiply();
                    dst[d_idx] = c.red();
                    dst[d_idx + 1] = c.green();
                    dst[d_idx + 2] = c.blue();
                    dst[d_idx + 3] = c.alpha();
                }
            }
        }
        s.flush_to_dom(dom, id);
    });
}

fn cb_canvas_draw_image_canvas(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let dst_id = arg_node_id(scope, &args, 0);
    let src_id = arg_node_id(scope, &args, 1);
    let sx = arg_f32(scope, &args, 2);
    let sy = arg_f32(scope, &args, 3);
    let sw = arg_f32(scope, &args, 4);
    let sh = arg_f32(scope, &args, 5);
    let dx = arg_f32(scope, &args, 6);
    let dy = arg_f32(scope, &args, 7);
    let dw = arg_f32(scope, &args, 8);
    let dh = arg_f32(scope, &args, 9);

    with_canvas_and_dom(scope, |c2d, dom| {
        // Clone source pixmap first so self-drawing `ctx.drawImage(canvas, ...)` is completely safe.
        let src_pm = c2d
            .ensure_surface_with_dom(dom, src_id)
            .pixmap
            .clone();
        if let Some(pm) = src_pm {
            c2d.draw_image_pixmap(dom, dst_id, &pm, sx, sy, sw, sh, dx, dy, dw, dh);
        }
    });
}

fn cb_canvas_draw_image_src(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let dst_id = arg_node_id(scope, &args, 0);
    let src_str = args.get(1).to_rust_string_lossy(scope);
    let sx = arg_f32(scope, &args, 2);
    let sy = arg_f32(scope, &args, 3);
    let sw = arg_f32(scope, &args, 4);
    let sh = arg_f32(scope, &args, 5);
    let dx = arg_f32(scope, &args, 6);
    let dy = arg_f32(scope, &args, 7);
    let dw = arg_f32(scope, &args, 8);
    let dh = arg_f32(scope, &args, 9);

    with_canvas_and_dom(scope, |c2d, dom| {
        let src_pm = c2d.get_or_decode_image(&src_str).cloned();
        if let Some(pm) = src_pm {
            c2d.draw_image_pixmap(dom, dst_id, &pm, sx, sy, sw, sh, dx, dy, dw, dh);
        }
    });
}

fn cb_canvas_to_data_url(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = arg_node_id(scope, &args, 0);
    let mime = if args.length() >= 2 && !args.get(1).is_undefined() && !args.get(1).is_null() {
        args.get(1).to_rust_string_lossy(scope)
    } else {
        "image/png".to_string()
    };
    let quality = if args.length() >= 3 && !args.get(2).is_undefined() && !args.get(2).is_null() {
        args.get(2).number_value(scope).unwrap_or(0.92) as f32
    } else {
        0.92
    };

    let data_url = with_canvas_and_dom(scope, |c2d, dom| {
        let s = c2d.ensure_surface_with_dom(dom, id);
        match s.pixmap {
            Some(ref pm) => encode_pixmap_to_data_url(pm, &mime, quality),
            None => "data:,".to_string(),
        }
    })
    .unwrap_or_else(|| "data:,".to_string());

    let v8s = v8::String::new(scope, &data_url).unwrap();
    rv.set(v8s.into());
}

/// Probes natural `(width, height)` for an `<img>` `src` string (data URI PNG/JPEG/WebP/GIF/SVG
/// or local/`file://` path), records `IntrinsicSize` in `dom.surfaces.set_image_size(node_id, ...)`,
/// and returns `[width, height]` to JS (or `null` if decoding failed).
fn cb_canvas_probe_image(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let node_id = arg_node_id(scope, &args, 0);
    let src = args.get(1).to_rust_string_lossy(scope);

    let Some(size) = probe_image_src_dimensions(&src) else {
        with_canvas_and_dom(scope, |_c2d, dom| {
            dom.surfaces.remove_image_size(node_id);
        });
        rv.set_null();
        return;
    };

    with_canvas_and_dom(scope, |_c2d, dom| {
        dom.surfaces
            .set_image_size(node_id, IntrinsicSize::new(size.width, size.height));
        dom.mark_dirty_up(node_id);
        dom.bump();
    });

    let arr = v8::Array::new(scope, 2);
    let w = v8::Number::new(scope, size.width.round() as f64);
    let h = v8::Number::new(scope, size.height.round() as f64);
    arr.set_index(scope, 0, w.into());
    arr.set_index(scope, 1, h.into());
    rv.set(arr.into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsRuntime, V8Runtime, create_base_snapshot};
    use keel_layout::layout_document;
    use keel_style::StyleEngine;

    fn make_png_data_uri(width: u32, height: u32, rgba: [u8; 4]) -> String {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            pixels.extend_from_slice(&rgba);
        }
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, width, height);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&pixels).unwrap();
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        format!("data:image/png;base64,{b64}")
    }

    fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let idx = ((y * width + x) * 4) as usize;
        [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
    }

    #[test]
    fn canvas2d_color_font_parsing_and_unpremultiply() {
        assert_eq!(parse_css_color("#f00"), Some([255, 0, 0, 255]));
        assert_eq!(parse_css_color("#00ff80"), Some([0, 255, 128, 255]));
        assert_eq!(parse_css_color("rgb(10, 20, 30)"), Some([10, 20, 30, 255]));
        assert_eq!(parse_css_color("rgba(255, 0, 0, 0.5)"), Some([255, 0, 0, 128]));
        assert_eq!(parse_css_color("hsl(120, 100%, 50%)"), Some([0, 255, 0, 255]));
        assert_eq!(parse_css_color("rebeccapurple"), Some([102, 51, 153, 255]));
        assert_eq!(parse_css_color("transparent"), Some([0, 0, 0, 0]));
        assert_eq!(parse_css_color("not-a-color"), None);

        let f = parse_css_font("italic bold 24px/1.4 'Helvetica Neue', Arial, sans-serif")
            .expect("parse valid CSS font");
        assert_eq!(f.size_px, 24.0);
        assert_eq!(f.weight, 700.0);
        assert_eq!(f.style, FontStyle::Italic);
        assert_eq!(f.families.len(), 3);
        assert!(parse_css_font("nonsense-font").is_none());

        // Straight -> premultiplied -> straight round-trip
        let straight = [200u8, 100, 50, 128, 255, 0, 0, 255, 10, 20, 30, 0];
        let pm = straight_rgba_to_pixmap(3, 1, &straight).unwrap();
        let unpre = unpremultiply_rgba8(pm.data());
        assert!((unpre[0] as i32 - 200).abs() <= 2);
        assert!((unpre[1] as i32 - 100).abs() <= 2);
        assert!((unpre[2] as i32 - 50).abs() <= 2);
        assert_eq!(unpre[3], 128);
        assert_eq!(&unpre[4..8], &[255, 0, 0, 255]);
        assert_eq!(&unpre[8..12], &[0, 0, 0, 0]);
    }

    fn run_canvas2d_full_feature_check(rt: &mut V8Runtime, dom: &mut Dom) {
        let png_src = make_png_data_uri(16, 16, [255, 128, 0, 255]);
        let script = format!(
            r#"
            (() => {{
              // 1. Default dimensions & getContext('webgpu') delegation hook
              const c0 = document.createElement('canvas');
              if (c0.width !== 300 || c0.height !== 150) throw new Error('default size');
              let wgpuCalled = false;
              globalThis.__keelGetWebGpuContext = (el) => {{ wgpuCalled = (el === c0); return {{ __mock: true }}; }};
              const wg = c0.getContext('webgpu');
              delete globalThis.__keelGetWebGpuContext;
              if (!wgpuCalled || !wg || !wg.__mock) throw new Error('webgpu delegation failed');

              // 2. Main 2D canvas: fillRect, clearRect, alpha, transforms, save/restore, clip
              const canvas = document.createElement('canvas');
              canvas.id = 'main-canvas';
              canvas.width = 200;
              canvas.height = 120;
              document.body.appendChild(canvas);
              const ctx = canvas.getContext('2d');
              if (!(ctx instanceof CanvasRenderingContext2D)) throw new Error('ctx instanceof');

              // Solid red block at (0,0,40,40), then clear inner (10,10,10,10)
              ctx.fillStyle = '#ff0000';
              ctx.fillRect(0, 0, 40, 40);
              ctx.clearRect(10, 10, 10, 10);

              // Semi-transparent pure blue block at (40,0,20,20) to verify straight RGBA8 unpremultiply
              ctx.save();
              ctx.globalAlpha = 0.5;
              ctx.fillStyle = 'rgb(0, 0, 255)';
              ctx.fillRect(40, 0, 20, 20);
              ctx.restore();
              if (ctx.globalAlpha !== 1 || ctx.fillStyle !== '#ff0000') {{
                throw new Error('save/restore state mismatch: ' + ctx.globalAlpha + ' ' + ctx.fillStyle);
              }}

              // Linear gradient from red (60,0) to blue (120,0)
              const grad = ctx.createLinearGradient(60, 0, 120, 0);
              grad.addColorStop(0, '#ff0000');
              grad.addColorStop(1, '#0000ff');
              ctx.fillStyle = grad;
              ctx.fillRect(60, 0, 60, 20);

              // Arc circle at (150, 20), r=15, solid green
              ctx.beginPath();
              ctx.arc(150, 20, 15, 0, Math.PI * 2);
              ctx.fillStyle = 'rgb(0, 255, 0)';
              ctx.fill();
              if (!ctx.isPointInPath(150, 20) || ctx.isPointInPath(195, 20)) {{
                throw new Error('isPointInPath arc failed');
              }}

              // Transform (translate + rotate 90deg) + getTransform() -> DOMMatrix
              ctx.save();
              ctx.translate(20, 70);
              ctx.rotate(Math.PI / 2);
              const m = ctx.getTransform();
              if (!(m instanceof DOMMatrix) || Math.abs(m.e - 20) > 1e-3 || Math.abs(m.f - 70) > 1e-3) {{
                throw new Error('getTransform DOMMatrix mismatch');
              }}
              // Local (0, -10, 20, 10) rotated +90deg around (20,70) maps to canvas x=[20..30], y=[70..90]
              ctx.fillStyle = '#ffff00';
              ctx.fillRect(0, -10, 20, 10);
              ctx.restore();

              // Path2D + bezierCurveTo + lineDash
              const p2d = new Path2D();
              p2d.moveTo(40, 60);
              p2d.bezierCurveTo(50, 50, 70, 50, 80, 60);
              p2d.lineTo(80, 90);
              p2d.lineTo(40, 90);
              p2d.closePath();
              ctx.fillStyle = 'rebeccapurple';
              ctx.fill(p2d);
              if (!ctx.isPointInPath(p2d, 60, 75)) throw new Error('Path2D isPointInPath failed');
              ctx.setLineDash([4, 2]);
              const dash = ctx.getLineDash();
              if (dash.length !== 2 || dash[0] !== 4 || dash[1] !== 2) throw new Error('lineDash failed');

              // Text: measureText + fillText + strokeText
              ctx.font = 'bold 20px sans-serif';
              ctx.textAlign = 'left';
              ctx.textBaseline = 'alphabetic';
              const tm = ctx.measureText('HELLO');
              if (!(tm.width > 10 && tm.actualBoundingBoxAscent > 5 && tm.fontBoundingBoxAscent > 5)) {{
                throw new Error('measureText invalid: ' + JSON.stringify(tm));
              }}
              ctx.fillStyle = '#00ffff';
              ctx.fillText('H', 100, 85);

              // getImageData & putImageData roundtrip at (0, 100, 10, 10)
              const imgData = ctx.createImageData(10, 10);
              for (let i = 0; i < imgData.data.length; i += 4) {{
                imgData.data[i] = 12;
                imgData.data[i + 1] = 34;
                imgData.data[i + 2] = 56;
                imgData.data[i + 3] = 255;
              }}
              ctx.putImageData(imgData, 0, 100);
              const readBack = ctx.getImageData(2, 102, 2, 2);
              if (readBack.data[0] !== 12 || readBack.data[1] !== 34 || readBack.data[2] !== 56 || readBack.data[3] !== 255) {{
                throw new Error('getImageData/putImageData mismatch: ' + Array.from(readBack.data.slice(0, 4)));
              }}

              // drawImage from another canvas (5-arg overload) at (120, 90, 20, 20)
              const srcCanvas = document.createElement('canvas');
              srcCanvas.width = 10;
              srcCanvas.height = 10;
              const sctx = srcCanvas.getContext('2d');
              sctx.fillStyle = '#ff00ff';
              sctx.fillRect(0, 0, 10, 10);
              ctx.drawImage(srcCanvas, 120, 90, 20, 20);

              // drawImage from HTMLImageElement (9-arg crop overload) at (150, 90, 20, 20)
              const img = new Image();
              img.src = '{png_src}';
              ctx.drawImage(img, 0, 0, 16, 16, 150, 90, 20, 20);

              // toDataURL('image/png')
              globalThis.__dataUrl = canvas.toDataURL('image/png');
              return 'OK';
            }})()
            "#
        );

        let res = rt
            .eval_string(dom, &script, "canvas2d-test.js")
            .expect("canvas2d script should succeed");
        assert_eq!(res, "OK");

        // Verify straight RGBA8 SurfaceBitmap in dom.surfaces.canvas_bitmaps!
        let canvas_id = dom
            .get_element_by_id("main-canvas")
            .expect("main-canvas node exists");
        let bmp = dom
            .surfaces
            .get_canvas_bitmap(canvas_id)
            .expect("canvas bitmap must be populated");
        assert_eq!(bmp.width, 200);
        assert_eq!(bmp.height, 120);
        assert!(bmp.is_valid());
        assert!(bmp.generation > 0);

        // Solid red at (5, 5)
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 5, 5), [255, 0, 0, 255]);
        // Cleared hole at (15, 15)
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 15, 15), [0, 0, 0, 0]);
        // Straight RGBA8 50% blue at (50, 10) -> [0, 0, ~255, ~128] (NOT premultiplied [0, 0, 128, 128]!)
        let semi = pixel_at(&bmp.rgba, bmp.width, 50, 10);
        assert!(
            semi[0] == 0 && semi[1] == 0 && semi[2] >= 250 && (125..=131).contains(&semi[3]),
            "expected straight RGBA8 semi-transparent blue, got {semi:?}"
        );
        // Linear gradient: left red-ish, mid purple-ish, right blue-ish
        let g_left = pixel_at(&bmp.rgba, bmp.width, 62, 10);
        let g_mid = pixel_at(&bmp.rgba, bmp.width, 90, 10);
        let g_right = pixel_at(&bmp.rgba, bmp.width, 118, 10);
        assert!(g_left[0] > 220 && g_left[2] < 35, "gradient left {g_left:?}");
        assert!(
            (100..=155).contains(&g_mid[0]) && (100..=155).contains(&g_mid[2]),
            "gradient mid {g_mid:?}"
        );
        assert!(g_right[2] > 220 && g_right[0] < 35, "gradient right {g_right:?}");
        // Green circle center at (150, 20)
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 150, 20), [0, 255, 0, 255]);
        // Rotated yellow rect at (25, 80)
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 25, 80), [255, 255, 0, 255]);
        // Path2D rebeccapurple at (60, 75)
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 60, 75), [102, 51, 153, 255]);
        // fillText('H', 100, 85) painted cyan pixels in [100..120, 65..86]
        let mut text_cyan_pixels = 0usize;
        for y in 65..86 {
            for x in 98..122 {
                let p = pixel_at(&bmp.rgba, bmp.width, x, y);
                if p[1] > 180 && p[2] > 180 && p[3] > 128 {
                    text_cyan_pixels += 1;
                }
            }
        }
        assert!(
            text_cyan_pixels >= 10,
            "expected fillText('H') to rasterize visible cyan glyph pixels, got {text_cyan_pixels}"
        );
        // putImageData at (5, 105)
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 5, 105), [12, 34, 56, 255]);
        // drawImage(srcCanvas) magenta at (130, 100)
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 130, 100), [255, 0, 255, 255]);
        // drawImage(HTMLImageElement) orange at (160, 100)
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 160, 100), [255, 128, 0, 255]);

        // Verify toDataURL('image/png') decodes to a valid 200x120 PNG with matching pixels!
        let data_url = rt
            .eval_string(dom, "globalThis.__dataUrl", "get-data-url.js")
            .unwrap();
        let b64 = data_url
            .strip_prefix("data:image/png;base64,")
            .expect("toDataURL must return data:image/png;base64,...");
        let png_bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("valid base64 PNG");
        let decoded = image::ImageReader::new(Cursor::new(&png_bytes))
            .with_guessed_format()
            .unwrap()
            .decode()
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.width(), 200);
        assert_eq!(decoded.height(), 120);
        assert_eq!(decoded.get_pixel(5, 5).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(150, 20).0, [0, 255, 0, 255]);
    }

    #[test]
    fn canvas2d_full_api_works_on_fresh_and_snapshot_boot() {
        // 1. Fresh boot
        {
            let mut dom = Dom::new();
            let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).unwrap();
            run_canvas2d_full_feature_check(&mut rt, &mut dom);
        }
        // 2. V8 Snapshot boot
        {
            let snap = create_base_snapshot().expect("create base snapshot");
            let mut dom = Dom::new();
            let mut rt = V8Runtime::from_snapshot_owned(snap, &mut dom, 800.0, 600.0, 1.0).unwrap();
            run_canvas2d_full_feature_check(&mut rt, &mut dom);
        }
    }

    fn run_html_image_element_check(rt: &mut V8Runtime, dom: &mut Dom) {
        let png_src = make_png_data_uri(64, 32, [0, 128, 255, 255]);
        let svg_src = "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 48 24'><rect width='48' height='24' fill='red'/></svg>";

        let script = format!(
            r#"
            globalThis.__imgEvents = [];
            (() => {{
              // 1. Radix Avatar pattern: new Image() + onload + src = png
              const img1 = new Image();
              img1.id = 'png-img';
              img1.onload = () => globalThis.__imgEvents.push('png-onload:' + img1.naturalWidth + 'x' + img1.naturalHeight);
              img1.addEventListener('load', () => globalThis.__imgEvents.push('png-listener'));
              img1.src = '{png_src}';
              document.body.appendChild(img1);
              if (!img1.complete || img1.naturalWidth !== 64 || img1.naturalHeight !== 32) {{
                throw new Error('png natural dims mismatch: ' + img1.naturalWidth + 'x' + img1.naturalHeight);
              }}

              // 2. SVG data URI via setAttribute('src', ...)
              const img2 = document.createElement('img');
              img2.id = 'svg-img';
              img2.addEventListener('load', () => globalThis.__imgEvents.push('svg-load:' + img2.naturalWidth + 'x' + img2.naturalHeight));
              img2.setAttribute('src', "{svg_src}");
              document.body.appendChild(img2);
              if (!img2.complete || img2.naturalWidth !== 48 || img2.naturalHeight !== 24) {{
                throw new Error('svg natural dims mismatch: ' + img2.naturalWidth + 'x' + img2.naturalHeight);
              }}

              // 3. Invalid image triggers 'error' event
              const img3 = new Image();
              img3.onerror = () => globalThis.__imgEvents.push('bad-error');
              img3.src = 'data:image/png;base64,NOT_VALID_BASE64!!!';
              if (img3.naturalWidth !== 0 || img3.naturalHeight !== 0 || !img3.complete) {{
                throw new Error('invalid image state mismatch');
              }}
            }})();
            "#
        );

        rt.eval(dom, &script, "img-test.js")
            .expect("img script should succeed");
        let events = rt
            .eval_string(dom, "globalThis.__imgEvents.join(',')", "img-events.js")
            .unwrap();
        assert_eq!(events, "png-listener,png-onload:64x32,svg-load:48x24,bad-error");

        // Verify IntrinsicSize is stored in dom.surfaces.image_sizes for keel-layout!
        let png_id = dom.get_element_by_id("png-img").unwrap();
        let svg_id = dom.get_element_by_id("svg-img").unwrap();
        assert_eq!(
            dom.surfaces.get_image_size(png_id),
            Some(IntrinsicSize::new(64.0, 32.0))
        );
        assert_eq!(
            dom.surfaces.get_image_size(svg_id),
            Some(IntrinsicSize::new(48.0, 24.0))
        );
    }

    #[test]
    fn html_image_element_metadata_and_events_fresh_and_snapshot() {
        {
            let mut dom = Dom::new();
            let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).unwrap();
            run_html_image_element_check(&mut rt, &mut dom);
        }
        {
            let snap = create_base_snapshot().expect("create base snapshot");
            let mut dom = Dom::new();
            let mut rt = V8Runtime::from_snapshot_owned(snap, &mut dom, 800.0, 600.0, 1.0).unwrap();
            run_html_image_element_check(&mut rt, &mut dom);
        }
    }

    #[test]
    fn canvas2d_end_to_end_gpu_compositing() {
        let instance = wgpu::Instance::default();
        let Some(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .ok() else {
            return;
        };
        let Ok((device, queue)) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        else {
            return;
        };

        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 200.0, 120.0, 1.0).unwrap();
        rt.eval(
            &mut dom,
            r#"
            const c = document.createElement('canvas');
            c.width = 120;
            c.height = 80;
            c.setAttribute('style', 'position: absolute; left: 20px; top: 20px; width: 120px; height: 80px;');
            document.body.appendChild(c);
            const ctx = c.getContext('2d');
            ctx.fillStyle = '#00ff00';
            ctx.fillRect(0, 0, 60, 80);
            ctx.fillStyle = '#0000ff';
            ctx.fillRect(60, 0, 60, 80);
            ctx.beginPath();
            ctx.arc(60, 40, 18, 0, Math.PI * 2);
            ctx.fillStyle = '#ff0000';
            ctx.fill();
            "#,
            "gpu-canvas2d.js",
        )
        .unwrap();

        let mut styles = StyleEngine::new(dom.shared_lock.clone(), 200.0, 120.0, 1.0);
        styles.add_author_stylesheet("body { margin: 0; background: #ffffff; }");
        let mut text = TextContext::new();
        styles.resolve(&mut dom);
        layout_document(&mut dom, &mut text, 200.0, 120.0);

        let mut renderer = keel_render::GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let scene = renderer.build_scene(&dom, &text, 1.0);
        assert_eq!(scene.textured_quads.len(), 1);

        let (w, _, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 200, 120, 1.0)
            .expect("GPU offscreen render");

        // Outside canvas -> white background
        let bg = pixel_at(&rgba, w, 5, 5);
        assert!(bg[0] > 245 && bg[1] > 245 && bg[2] > 245, "bg {bg:?}");
        // Left half of canvas (20+15=35, 20+40=60) -> solid green
        let left = pixel_at(&rgba, w, 35, 60);
        assert!(left[1] > 240 && left[0] < 15 && left[2] < 15, "left {left:?}");
        // Center circle of canvas (20+60=80, 20+40=60) -> solid red
        let center = pixel_at(&rgba, w, 80, 60);
        assert!(center[0] > 240 && center[1] < 15 && center[2] < 15, "center {center:?}");
        // Right half of canvas (20+100=120, 20+40=60) -> solid blue
        let right = pixel_at(&rgba, w, 120, 60);
        assert!(right[2] > 240 && right[0] < 15 && right[1] < 15, "right {right:?}");
    }

    #[test]
    fn canvas2d_clip_radial_gradient_shadow_roundrect_and_semi_put_image_data() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 400.0, 300.0, 1.0).unwrap();
        let res = rt
            .eval_string(
                &mut dom,
                r#"
                (() => {
                  const c = document.createElement('canvas');
                  c.id = 'adv-canvas';
                  c.width = 160;
                  c.height = 100;
                  document.body.appendChild(c);
                  const ctx = c.getContext('2d');

                  // 1. Clip region + save/restore
                  ctx.save();
                  ctx.beginPath();
                  ctx.rect(10, 10, 20, 20);
                  ctx.clip();
                  ctx.fillStyle = '#ff0000';
                  ctx.fillRect(0, 0, 50, 50);
                  ctx.restore();
                  // Outside clip (5,5) must remain transparent, inside (20,20) red!

                  // 2. Radial gradient centered at (70, 25), r0=2, r1=20
                  const rg = ctx.createRadialGradient(70, 25, 2, 70, 25, 20);
                  rg.addColorStop(0, '#ffffff');
                  rg.addColorStop(1, '#0000ff');
                  ctx.fillStyle = rg;
                  ctx.beginPath();
                  ctx.arc(70, 25, 20, 0, Math.PI * 2);
                  ctx.fill();

                  // 3. roundRect + shadow
                  ctx.save();
                  ctx.shadowColor = 'rgba(0, 255, 0, 1)';
                  ctx.shadowOffsetX = 10;
                  ctx.shadowOffsetY = 0;
                  ctx.shadowBlur = 0;
                  ctx.beginPath();
                  ctx.roundRect(10, 55, 20, 20, 5);
                  ctx.fillStyle = '#0000ff';
                  ctx.fill();
                  ctx.restore();

                  // 4. strokeText & ellipse
                  ctx.font = 'bold 22px sans-serif';
                  ctx.strokeStyle = '#ff00ff';
                  ctx.lineWidth = 2;
                  ctx.strokeText('O', 55, 80);

                  ctx.beginPath();
                  ctx.ellipse(125, 25, 18, 10, 0, 0, Math.PI * 2);
                  ctx.fillStyle = '#00aa88';
                  ctx.fill();

                  // 5. Semi-transparent putImageData roundtrip
                  const id = new ImageData(new Uint8ClampedArray([220, 110, 40, 128]), 1, 1);
                  ctx.putImageData(id, 140, 80);
                  const got = ctx.getImageData(140, 80, 1, 1).data;
                  if (Math.abs(got[0] - 220) > 2 || Math.abs(got[1] - 110) > 2 || Math.abs(got[2] - 40) > 2 || got[3] !== 128) {
                    throw new Error('semi-transparent putImageData mismatch: ' + Array.from(got));
                  }

                  // 6. Canvas resize clears pixels & resets state
                  const c2 = document.createElement('canvas');
                  c2.width = 10;
                  c2.height = 10;
                  const ctx2 = c2.getContext('2d');
                  ctx2.fillStyle = '#ff0000';
                  ctx2.fillRect(0, 0, 10, 10);
                  c2.width = 12;
                  if (ctx2.fillStyle !== '#000000') throw new Error('resize must reset fillStyle');
                  const cleared = ctx2.getImageData(0, 0, 1, 1).data;
                  if (cleared[3] !== 0) throw new Error('resize must clear pixels');

                  return 'OK';
                })()
                "#,
                "adv-canvas2d.js",
            )
            .unwrap();
        assert_eq!(res, "OK");

        let cid = dom.get_element_by_id("adv-canvas").unwrap();
        let bmp = dom.surfaces.get_canvas_bitmap(cid).unwrap();
        // Clip test
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 5, 5), [0, 0, 0, 0]);
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 20, 20), [255, 0, 0, 255]);
        // Radial gradient: center white, outer ring blue
        let rg_center = pixel_at(&bmp.rgba, bmp.width, 70, 25);
        let rg_edge = pixel_at(&bmp.rgba, bmp.width, 88, 25);
        assert!(rg_center[0] > 240 && rg_center[1] > 240 && rg_center[2] > 240, "rg_center {rg_center:?}");
        assert!(rg_edge[2] > 230 && rg_edge[0] < 40, "rg_edge {rg_edge:?}");
        // Shadow offset +10px in X: at (35, 65) should be green shadow!
        let sh = pixel_at(&bmp.rgba, bmp.width, 35, 65);
        assert!(sh[1] > 240 && sh[0] < 15 && sh[2] < 15, "shadow {sh:?}");
        // Ellipse center (125, 25) -> #00aa88
        assert_eq!(pixel_at(&bmp.rgba, bmp.width, 125, 25), [0, 0xaa, 0x88, 255]);
        // strokeText('O', 55, 80) -> non-empty magenta stroke pixels
        let mut stroke_px = 0;
        for y in 55..85 {
            for x in 50..85 {
                let p = pixel_at(&bmp.rgba, bmp.width, x, y);
                if p[0] > 180 && p[2] > 180 && p[3] > 100 {
                    stroke_px += 1;
                }
            }
        }
        assert!(stroke_px >= 10, "expected strokeText pixels, got {stroke_px}");
    }
}
