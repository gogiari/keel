use crate::resolve_stylo_calc_value;
use base64::Engine as _;
use keel_dom::{Dom, IntrinsicSize, NodeId, NodeKind};
use std::io::Cursor;
use taffy::prelude::*;
use taffy::{BoxSizing, LayoutInput, LayoutOutput, MaybeResolve, ResolveOrZero, compute_leaf_layout};

/// Default HTML/SVG replaced element width in CSS pixels (CSS 2.1 §10.3.2 / HTML `<canvas>`).
pub const DEFAULT_REPLACED_WIDTH: f32 = 300.0;
/// Default HTML/SVG replaced element height in CSS pixels (CSS 2.1 §10.6.2 / HTML `<canvas>`).
pub const DEFAULT_REPLACED_HEIGHT: f32 = 150.0;

/// Returns `true` for replaced elements (`<img>`, `<svg>`, `<canvas>`) that are laid out
/// atomically from intrinsic dimensions / HTML attributes rather than recursing into children.
#[inline]
pub fn is_replaced_element(dom: &Dom, id: NodeId) -> bool {
    dom.nodes
        .get(id)
        .and_then(|n| n.as_element())
        .is_some_and(|el| matches!(el.raw_tag.as_str(), "img" | "svg" | "canvas"))
}

/// Parses a non-negative HTML/SVG numeric or `px` length attribute (e.g. `"24"`, `"482px"`).
/// Returns `None` for percentages (`"100%"`), `"auto"`, negative, or unparseable values.
pub fn parse_html_length_attr(raw: &str) -> Option<f32> {
    let s = raw.trim();
    if s.is_empty() || s.ends_with('%') {
        return None;
    }
    let num_str = s
        .strip_suffix("px")
        .or_else(|| s.strip_suffix("PX"))
        .unwrap_or(s)
        .trim();
    let v = num_str.parse::<f32>().ok()?;
    if v.is_finite() && v >= 0.0 {
        Some(v)
    } else {
        None
    }
}

/// Parses an SVG `viewBox` attribute (`"min-x min-y width height"`, comma or whitespace separated).
pub fn parse_svg_viewbox(raw: &str) -> Option<[f32; 4]> {
    let mut vals = [0.0f32; 4];
    let mut count = 0usize;
    for tok in raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
    {
        if count >= 4 {
            return None;
        }
        let v = tok.parse::<f32>().ok()?;
        if !v.is_finite() {
            return None;
        }
        vals[count] = v;
        count += 1;
    }
    if count == 4 && vals[2] > 0.0 && vals[3] > 0.0 {
        Some(vals)
    } else {
        None
    }
}

/// Decodes percent-encoded bytes (e.g. from `data:image/svg+xml,...`) into a UTF-8 string.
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

/// Extracts an attribute value from an `<svg ...>` opening tag string (best-effort fast header parse).
fn extract_xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{}=", name.to_ascii_lowercase());
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let pos = search_from + rel;
        let boundary_ok = pos == 0
            || bytes[pos - 1].is_ascii_whitespace()
            || bytes[pos - 1] == b'<';
        if boundary_ok {
            let after_eq = pos + needle.len();
            let rest = tag[after_eq..].trim_start();
            if let Some(quote) = rest.as_bytes().first().copied()
                && (quote == b'"' || quote == b'\'')
            {
                let inner = &rest[1..];
                if let Some(end) = inner.find(quote as char) {
                    return Some(&inner[..end]);
                }
            }
        }
        search_from = pos + needle.len();
    }
    None
}

/// Fast intrinsic dimension probe for an SVG XML document string (no full rasterization).
fn probe_svg_xml_dimensions(svg_xml: &str) -> Option<IntrinsicSize> {
    let lower = svg_xml.to_ascii_lowercase();
    let start = lower.find("<svg")?;
    let rest = &svg_xml[start..];
    let end = rest.find('>')?;
    let open_tag = &rest[..=end];

    let w_attr = extract_xml_attr(open_tag, "width").and_then(parse_html_length_attr);
    let h_attr = extract_xml_attr(open_tag, "height").and_then(parse_html_length_attr);
    let vb = extract_xml_attr(open_tag, "viewBox").and_then(parse_svg_viewbox);

    match (w_attr, h_attr, vb) {
        (Some(w), Some(h), _) if w > 0.0 && h > 0.0 => Some(IntrinsicSize::new(w, h)),
        (Some(w), None, Some([_, _, vw, vh])) if w > 0.0 => {
            Some(IntrinsicSize::new(w, w * (vh / vw)))
        }
        (None, Some(h), Some([_, _, vw, vh])) if h > 0.0 => {
            Some(IntrinsicSize::new(h * (vw / vh), h))
        }
        (None, None, Some([_, _, vw, vh])) => Some(IntrinsicSize::new(vw, vh)),
        (Some(w), None, None) if w > 0.0 => Some(IntrinsicSize::new(w, DEFAULT_REPLACED_HEIGHT)),
        (None, Some(h), None) if h > 0.0 => Some(IntrinsicSize::new(DEFAULT_REPLACED_WIDTH, h)),
        _ => Some(IntrinsicSize::new(
            DEFAULT_REPLACED_WIDTH,
            DEFAULT_REPLACED_HEIGHT,
        )),
    }
}

/// Probes natural `(width, height)` for an `<img>` `src` string (data URI or local file)
/// by reading only the image header (or `<svg>` opening tag) without full pixel decode.
pub fn probe_image_src_dimensions(src: &str) -> Option<IntrinsicSize> {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed
        .strip_prefix("data:")
        .or_else(|| trimmed.strip_prefix("DATA:"))
    {
        let (meta, payload) = rest.split_once(',')?;
        let meta_lower = meta.to_ascii_lowercase();
        let is_base64 = meta_lower.split(';').any(|p| p.trim() == "base64");
        let is_svg = meta_lower.contains("image/svg+xml");

        if is_svg {
            let xml = if is_base64 {
                let cleaned: String = payload
                    .chars()
                    .filter(|c| !c.is_ascii_whitespace())
                    .collect();
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(cleaned)
                    .ok()?;
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                percent_decode_str(payload)
            };
            return probe_svg_xml_dimensions(&xml);
        }

        if is_base64 {
            let cleaned: String = payload
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(cleaned)
                .ok()?;
            let reader = image::ImageReader::new(Cursor::new(&bytes))
                .with_guessed_format()
                .ok()?;
            let (w, h) = reader.into_dimensions().ok()?;
            if w > 0 && h > 0 {
                return Some(IntrinsicSize::new(w as f32, h as f32));
            }
        }
        return None;
    }

    // Local path or `file://` URL (ignore http(s):// / blob: here).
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
    let is_svg_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"));
    if is_svg_ext {
        let xml = std::fs::read_to_string(path).ok()?;
        return probe_svg_xml_dimensions(&xml);
    }
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    if w > 0 && h > 0 {
        Some(IntrinsicSize::new(w as f32, h as f32))
    } else {
        None
    }
}

/// Populates `dom.surfaces.image_sizes` for any visible `<img>` node with a `src` attribute
/// that does not yet have a cached intrinsic size.
pub(crate) fn probe_dom_image_sizes(dom: &mut Dom) {
    let mut pending: Vec<(NodeId, String)> = Vec::new();
    for (id, node) in dom.nodes.iter() {
        if let NodeKind::Element(el) = &node.kind
            && el.raw_tag == "img"
            && !dom.surfaces.image_sizes.contains_key(&id)
            && let Some(src) = el.get_attr("src")
            && !src.trim().is_empty()
        {
            pending.push((id, src.to_string()));
        }
    }
    for (id, src) in pending {
        if let Some(size) = probe_image_src_dimensions(&src) {
            dom.surfaces.set_image_size(id, size);
        }
    }
}

/// Computes `(intrinsic_width, intrinsic_height, intrinsic_aspect_ratio)` for an `<img>`,
/// `<svg>`, or `<canvas>` node.
pub fn replaced_intrinsic_sizing(dom: &Dom, id: NodeId) -> (f32, f32, Option<f32>) {
    let Some(el) = dom.nodes.get(id).and_then(|n| n.as_element()) else {
        return (0.0, 0.0, None);
    };
    let attr_w = el.get_attr("width").and_then(parse_html_length_attr);
    let attr_h = el.get_attr("height").and_then(parse_html_length_attr);

    match el.raw_tag.as_str() {
        "img" => {
            let natural = dom.surfaces.get_image_size(id).filter(|s| s.width > 0.0 && s.height > 0.0);
            match (attr_w, attr_h, natural) {
                (Some(w), Some(h), _) => {
                    let ratio = if w > 0.0 && h > 0.0 { Some(w / h) } else { None };
                    (w, h, ratio)
                }
                (Some(w), None, Some(nat)) => {
                    let ratio = nat.width / nat.height;
                    (w, w / ratio, Some(ratio))
                }
                (None, Some(h), Some(nat)) => {
                    let ratio = nat.width / nat.height;
                    (h * ratio, h, Some(ratio))
                }
                (None, None, Some(nat)) => {
                    let ratio = nat.width / nat.height;
                    (nat.width, nat.height, Some(ratio))
                }
                (Some(w), None, None) => (w, 0.0, None),
                (None, Some(h), None) => (0.0, h, None),
                (None, None, None) => (0.0, 0.0, None),
            }
        }
        "svg" => {
            let vb = el.get_attr("viewbox").and_then(parse_svg_viewbox);
            let vb_ratio = vb.map(|[_, _, vw, vh]| vw / vh);
            match (attr_w, attr_h, vb_ratio) {
                (Some(w), Some(h), _) => {
                    let ratio = if w > 0.0 && h > 0.0 { Some(w / h) } else { vb_ratio };
                    (w, h, ratio)
                }
                (Some(w), None, Some(r)) => (w, w / r, Some(r)),
                (None, Some(h), Some(r)) => (h * r, h, Some(r)),
                (Some(w), None, None) => (w, DEFAULT_REPLACED_HEIGHT, None),
                (None, Some(h), None) => (DEFAULT_REPLACED_WIDTH, h, None),
                (None, None, Some(r)) => {
                    // CSS/SVG default replaced object width 300px preserving viewBox aspect ratio.
                    (DEFAULT_REPLACED_WIDTH, DEFAULT_REPLACED_WIDTH / r, Some(r))
                }
                (None, None, None) => (
                    DEFAULT_REPLACED_WIDTH,
                    DEFAULT_REPLACED_HEIGHT,
                    Some(DEFAULT_REPLACED_WIDTH / DEFAULT_REPLACED_HEIGHT),
                ),
            }
        }
        "canvas" => {
            let w = attr_w.unwrap_or(DEFAULT_REPLACED_WIDTH);
            let h = attr_h.unwrap_or(DEFAULT_REPLACED_HEIGHT);
            let ratio = if w > 0.0 && h > 0.0 { Some(w / h) } else { None };
            (w, h, ratio)
        }
        _ => (0.0, 0.0, None),
    }
}

/// Computes Taffy leaf layout for a replaced element (`<img>`, `<svg>`, `<canvas>`),
/// honoring explicit CSS dimensions, HTML/SVG attributes, decoded natural sizes,
/// and aspect-ratio preservation when only one axis is constrained.
pub(crate) fn compute_replaced_layout(
    dom: &Dom,
    id: NodeId,
    inputs: LayoutInput,
) -> LayoutOutput {
    let (intrinsic_w, intrinsic_h, intrinsic_ratio) = replaced_intrinsic_sizing(dom, id);
    let mut style = dom.nodes[id].taffy_style.clone();

    let css_w = style
        .size
        .width
        .maybe_resolve(inputs.parent_size.width, resolve_stylo_calc_value);
    let css_h = style
        .size
        .height
        .maybe_resolve(inputs.parent_size.height, resolve_stylo_calc_value);
    let both_definite = (css_w.is_some() && css_h.is_some())
        || (inputs.known_dimensions.width.is_some() && inputs.known_dimensions.height.is_some());

    // Only inject the intrinsic aspect ratio into Taffy's style when at most one axis is
    // definite so explicit `width` + `height` (e.g. `w-16 h-16 object-cover`) are never overridden.
    if style.aspect_ratio.is_none() && !both_definite && let Some(ratio) = intrinsic_ratio {
        if css_w.is_some() ^ css_h.is_some() {
            style.aspect_ratio = Some(ratio);
        }
    }

    let padding = style
        .padding
        .resolve_or_zero(inputs.parent_size.width, resolve_stylo_calc_value);
    let border = style
        .border
        .resolve_or_zero(inputs.parent_size.width, resolve_stylo_calc_value);
    let pb_h = padding.left + padding.right + border.left + border.right;
    let pb_v = padding.top + padding.bottom + border.top + border.bottom;
    let border_box = style.box_sizing == BoxSizing::BorderBox;

    let max_content_w = style
        .max_size
        .width
        .maybe_resolve(inputs.parent_size.width, resolve_stylo_calc_value)
        .map(|v| if border_box { (v - pb_h).max(0.0) } else { v });
    let max_content_h = style
        .max_size
        .height
        .maybe_resolve(inputs.parent_size.height, resolve_stylo_calc_value)
        .map(|v| if border_box { (v - pb_v).max(0.0) } else { v });

    compute_leaf_layout(
        inputs,
        &style,
        resolve_stylo_calc_value,
        |known_dimensions, _available_space| {
            let eff_ratio = style.aspect_ratio.or(intrinsic_ratio);
            match (known_dimensions.width, known_dimensions.height) {
                (Some(w), Some(h)) => Size { width: w, height: h },
                (Some(w), None) => Size {
                    width: w,
                    height: eff_ratio.map(|r| w / r).unwrap_or(intrinsic_h),
                },
                (None, Some(h)) => Size {
                    width: eff_ratio.map(|r| h * r).unwrap_or(intrinsic_w),
                    height: h,
                },
                (None, None) => {
                    let mut w = intrinsic_w;
                    let mut h = intrinsic_h;
                    if let Some(ratio) = eff_ratio {
                        if let Some(mw) = max_content_w
                            && w > mw
                            && mw > 0.0
                        {
                            w = mw;
                            h = w / ratio;
                        }
                        if let Some(mh) = max_content_h
                            && h > mh
                            && mh > 0.0
                        {
                            h = mh;
                            w = h * ratio;
                        }
                    }
                    Size { width: w, height: h }
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TextContext, layout_document};
    use keel_style::StyleEngine;

    fn make_png_data_uri(width: u32, height: u32, rgba: [u8; 4]) -> String {
        let mut img = image::RgbaImage::new(width, height);
        for px in img.pixels_mut() {
            *px = image::Rgba(rgba);
        }
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        format!("data:image/png;base64,{b64}")
    }

    #[test]
    fn img_intrinsic_sizing_and_aspect_ratio_preservation() {
        let mut dom = Dom::new();
        let mut styles = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        let mut text = TextContext::new();

        let src = make_png_data_uri(100, 50, [255, 0, 0, 255]);

        // 1. Natural size (no CSS width/height)
        let img_nat = dom.create_element("img");
        dom.set_attribute(img_nat, "src", &src);
        dom.append_child(dom.body_id, img_nat);

        // 2. Only CSS width specified -> height preserves 2:1 natural aspect ratio
        let img_w = dom.create_element("img");
        dom.set_attribute(img_w, "src", &src);
        dom.set_attribute(img_w, "style", "width: 60px;");
        dom.append_child(dom.body_id, img_w);

        // 3. Explicit CSS width + height (e.g. avatar cover) -> exact 40x40, not forced to 40x20
        let img_cover = dom.create_element("img");
        dom.set_attribute(img_cover, "src", &src);
        dom.set_attribute(img_cover, "style", "width: 40px; height: 40px; object-fit: cover;");
        dom.append_child(dom.body_id, img_cover);

        styles.resolve(&mut dom);
        layout_document(&mut dom, &mut text, 800.0, 600.0);

        assert_eq!(
            dom.surfaces.get_image_size(img_nat),
            Some(IntrinsicSize::new(100.0, 50.0))
        );
        assert_eq!(dom.node(img_nat).unwrap().abs_rect.width, 100.0);
        assert_eq!(dom.node(img_nat).unwrap().abs_rect.height, 50.0);

        assert_eq!(dom.node(img_w).unwrap().abs_rect.width, 60.0);
        assert_eq!(dom.node(img_w).unwrap().abs_rect.height, 30.0);

        assert_eq!(dom.node(img_cover).unwrap().abs_rect.width, 40.0);
        assert_eq!(dom.node(img_cover).unwrap().abs_rect.height, 40.0);
    }

    #[test]
    fn svg_and_canvas_intrinsic_sizing_and_atomic_svg_text() {
        let mut dom = Dom::new();
        let mut styles = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        let mut text = TextContext::new();

        // Lucide 24x24
        let lucide = dom.create_element_ns("svg", true);
        dom.set_attribute(lucide, "width", "24");
        dom.set_attribute(lucide, "height", "24");
        dom.set_attribute(lucide, "viewBox", "0 0 24 24");
        dom.append_child(dom.body_id, lucide);

        // Recharts 482x220 with nested <text> child (must NOT create Parley layout!)
        let chart = dom.create_element_ns("svg", true);
        dom.set_attribute(chart, "width", "482");
        dom.set_attribute(chart, "height", "220");
        let svg_text = dom.create_element_ns("text", true);
        let label = dom.create_text("Jan 2026");
        dom.append_child(svg_text, label);
        dom.append_child(chart, svg_text);
        dom.append_child(dom.body_id, chart);

        // Default <svg> without attrs/CSS -> 300x150
        let default_svg = dom.create_element_ns("svg", true);
        dom.append_child(dom.body_id, default_svg);

        // Default <canvas> -> 300x150; custom <canvas width="400" height="200" style="width: 200px"> -> 200x100
        let default_canvas = dom.create_element("canvas");
        dom.append_child(dom.body_id, default_canvas);

        let scaled_canvas = dom.create_element("canvas");
        dom.set_attribute(scaled_canvas, "width", "400");
        dom.set_attribute(scaled_canvas, "height", "200");
        dom.set_attribute(scaled_canvas, "style", "width: 200px;");
        dom.append_child(dom.body_id, scaled_canvas);

        styles.resolve(&mut dom);
        layout_document(&mut dom, &mut text, 800.0, 600.0);

        assert_eq!(dom.node(lucide).unwrap().abs_rect.width, 24.0);
        assert_eq!(dom.node(lucide).unwrap().abs_rect.height, 24.0);

        assert_eq!(dom.node(chart).unwrap().abs_rect.width, 482.0);
        assert_eq!(dom.node(chart).unwrap().abs_rect.height, 220.0);
        // Critical: <svg> and its <text> descendants MUST NOT produce Parley HTML text layouts!
        assert!(!text.layouts.contains_key(&chart));
        assert!(!text.layouts.contains_key(&svg_text));
        assert!(!text.layouts.contains_key(&label));

        assert_eq!(dom.node(default_svg).unwrap().abs_rect.width, 300.0);
        assert_eq!(dom.node(default_svg).unwrap().abs_rect.height, 150.0);

        assert_eq!(dom.node(default_canvas).unwrap().abs_rect.width, 300.0);
        assert_eq!(dom.node(default_canvas).unwrap().abs_rect.height, 150.0);

        assert_eq!(dom.node(scaled_canvas).unwrap().abs_rect.width, 200.0);
        assert_eq!(dom.node(scaled_canvas).unwrap().abs_rect.height, 100.0);
    }
}
