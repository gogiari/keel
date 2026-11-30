//! Structured DOM, Taffy box model, and real Stylo ComputedValues inspection for `keel dt`.

use keel_dom::{Dom, NodeId, NodeKind, Rect};
use keel_layout::{rgba_from_background, rgba_from_computed_color};
use serde_json::{Map, Value, json};
use style::color::ColorSpace;

pub fn rect_json(r: Rect) -> Value {
    json!({
        "x": r.x,
        "y": r.y,
        "w": r.width,
        "h": r.height,
    })
}

fn rgba_to_hex(c: [u8; 4]) -> String {
    if c[3] == 255 {
        format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
    } else {
        format!("#{:02x}{:02x}{:02x}{:02x}", c[0], c[1], c[2], c[3])
    }
}

/// Resolves a DevTools `id` argument: either numeric `NodeId` or HTML `id` attribute string.
pub fn resolve_node_id(dom: &Dom, arg: Option<&Value>) -> Option<NodeId> {
    let v = arg?;
    if let Some(n) = v.as_u64() {
        let id = n as NodeId;
        return dom.node(id).map(|_| id);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if let Ok(id) = trimmed.parse::<NodeId>()
            && dom.node(id).is_some()
        {
            return Some(id);
        }
        let stripped = trimmed.strip_prefix('#').unwrap_or(trimmed);
        return dom.get_element_by_id(stripped);
    }
    None
}

/// Resolves optional `root` argument for `tree`: numeric `NodeId`, `#id` / `id`, or tag name.
pub fn resolve_tree_root(dom: &Dom, arg: Option<&Value>) -> Result<NodeId, String> {
    let Some(v) = arg else {
        return Ok(dom.body_id);
    };
    if v.is_null() {
        return Ok(dom.body_id);
    }
    if let Some(id) = resolve_node_id(dom, Some(v)) {
        return Ok(id);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "body" => return Ok(dom.body_id),
            "html" => return Ok(dom.html_id),
            "head" => return Ok(dom.head_id),
            tag => {
                if let Some(found) = find_first_by_tag(dom, dom.html_id, tag) {
                    return Ok(found);
                }
            }
        }
    }
    Err(format!("root {v} not found"))
}

fn find_first_by_tag(dom: &Dom, id: NodeId, tag: &str) -> Option<NodeId> {
    let node = dom.node(id)?;
    if let Some(el) = node.as_element()
        && el.raw_tag.eq_ignore_ascii_case(tag)
    {
        return Some(id);
    }
    for &c in &node.children {
        if let Some(found) = find_first_by_tag(dom, c, tag) {
            return Some(found);
        }
    }
    None
}

/// Direct recursive walk of `Dom.nodes` producing the DevTools tree JSON.
pub fn tree_json(dom: &Dom, id: NodeId) -> Value {
    let Some(node) = dom.node(id) else {
        return Value::Null;
    };
    match &node.kind {
        NodeKind::Text(text) => json!({ "id": node.id, "text": text }),
        NodeKind::Comment(_) => Value::Null,
        NodeKind::Document => {
            let children: Vec<Value> = node
                .children
                .iter()
                .map(|&c| tree_json(dom, c))
                .filter(|v| !v.is_null())
                .collect();
            json!({
                "id": node.id,
                "tag": "#document",
                "rect": rect_json(node.abs_rect),
                "children": children,
            })
        }
        NodeKind::Element(el) => {
            let children: Vec<Value> = node
                .children
                .iter()
                .map(|&c| tree_json(dom, c))
                .filter(|v| !v.is_null())
                .collect();
            let mut obj = json!({
                "id": node.id,
                "tag": el.raw_tag,
                "rect": rect_json(node.abs_rect),
                "children": children,
            });
            if let Some(cls) = el.get_attr("class")
                && !cls.is_empty()
            {
                obj["className"] = json!(cls);
            }
            if !el.attrs.is_empty() {
                let mut attrs = Map::new();
                for a in &el.attrs {
                    attrs.insert(a.raw_name.clone(), json!(a.value));
                }
                obj["attrs"] = Value::Object(attrs);
            }
            obj
        }
    }
}

/// Detailed Taffy 0.16 layout box metrics for a node.
pub fn box_json(dom: &Dom, id: NodeId) -> Option<Value> {
    let node = dom.node(id)?;
    let l = &node.final_layout;
    let tag = node
        .as_element()
        .map(|e| e.raw_tag.as_str())
        .unwrap_or("#text");
    let content_w = (l.size.width
        - l.padding.left
        - l.padding.right
        - l.border.left
        - l.border.right)
        .max(0.0);
    let content_h = (l.size.height
        - l.padding.top
        - l.padding.bottom
        - l.border.top
        - l.border.bottom)
        .max(0.0);
    Some(json!({
        "id": node.id,
        "tag": tag,
        "rect": rect_json(node.abs_rect),
        "layout": {
            "location": { "x": l.location.x, "y": l.location.y },
            "size": { "w": l.size.width, "h": l.size.height },
            "contentSize": { "w": content_w, "h": content_h },
            "padding": {
                "top": l.padding.top,
                "right": l.padding.right,
                "bottom": l.padding.bottom,
                "left": l.padding.left,
            },
            "border": {
                "top": l.border.top,
                "right": l.border.right,
                "bottom": l.border.bottom,
                "left": l.border.left,
            },
            "margin": {
                "top": l.margin.top,
                "right": l.margin.right,
                "bottom": l.margin.bottom,
                "left": l.margin.left,
            },
        }
    }))
}

/// Elements whose text content contains `needle`, deepest matches only.
pub fn find_text(dom: &Dom, needle: &str) -> Vec<Value> {
    let mut out = Vec::new();
    find_text_rec(dom, dom.body_id, needle, &mut out);
    out
}

fn find_text_rec(dom: &Dom, id: NodeId, needle: &str, out: &mut Vec<Value>) -> bool {
    let Some(node) = dom.node(id) else {
        return false;
    };
    let Some(el) = node.as_element() else {
        return false;
    };
    let mut child_matched = false;
    for &c in &node.children {
        child_matched |= find_text_rec(dom, c, needle, out);
    }
    let text = dom.collect_text(id);
    if !child_matched && text.contains(needle) {
        out.push(json!({
            "id": id,
            "tag": el.raw_tag,
            "text": text,
            "rect": rect_json(node.abs_rect),
        }));
        return true;
    }
    child_matched || text.contains(needle)
}

/// Elements matching a simple selector (`#id`, `.class`, or `tag`).
pub fn find_selector(dom: &Dom, selector: &str) -> Vec<Value> {
    let s = selector.trim();
    let mut out = Vec::new();
    if let Some(id_attr) = s.strip_prefix('#') {
        if let Some(id) = dom.get_element_by_id(id_attr)
            && let Some(node) = dom.node(id)
            && let Some(el) = node.as_element()
        {
            out.push(json!({
                "id": id,
                "tag": el.raw_tag,
                "text": dom.collect_text(id),
                "rect": rect_json(node.abs_rect),
            }));
        }
        return out;
    }
    find_selector_rec(dom, dom.body_id, s, &mut out);
    out
}

fn find_selector_rec(dom: &Dom, id: NodeId, selector: &str, out: &mut Vec<Value>) {
    let Some(node) = dom.node(id) else {
        return;
    };
    if let Some(el) = node.as_element() {
        let matched = if let Some(cls) = selector.strip_prefix('.') {
            el.get_attr("class")
                .is_some_and(|c| c.split_ascii_whitespace().any(|tok| tok == cls))
        } else {
            el.raw_tag.eq_ignore_ascii_case(selector)
        };
        if matched {
            out.push(json!({
                "id": id,
                "tag": el.raw_tag,
                "text": dom.collect_text(id),
                "rect": rect_json(node.abs_rect),
            }));
        }
    }
    for &c in &node.children {
        find_selector_rec(dom, c, selector, out);
    }
}

/// Reads real Stylo 0.24 `ComputedValues` and Taffy style for an element without any custom CSS parser.
pub fn style_json(dom: &Dom, id: NodeId) -> Option<Value> {
    let node = dom.node(id)?;
    let cv = node.computed_values()?;
    let prop = |name: &str| dom.get_computed_style_property(id, name);

    let bg_hex = rgba_to_hex(rgba_from_background(&cv));
    let color_hex = rgba_to_hex(rgba_from_computed_color(&cv));

    let border = cv.get_border();
    let bw = [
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
    ];
    let cur_color = cv.slow_clone_color();
    let bc_srgb = border
        .border_top_color
        .resolve_to_absolute(&cur_color)
        .to_color_space(ColorSpace::Srgb);
    let bc_hex = rgba_to_hex([
        (bc_srgb.components.0.clamp(0.0, 1.0) * 255.0).round() as u8,
        (bc_srgb.components.1.clamp(0.0, 1.0) * 255.0).round() as u8,
        (bc_srgb.components.2.clamp(0.0, 1.0) * 255.0).round() as u8,
        (bc_srgb.alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]);

    let w_basis = style::values::computed::Length::new(node.abs_rect.width);
    let rad = |lp: &style::values::computed::BorderCornerRadius| -> f32 {
        lp.0.width.0.resolve(w_basis).px()
    };
    let border_radius = [
        rad(&border.border_top_left_radius),
        rad(&border.border_top_right_radius),
        rad(&border.border_bottom_right_radius),
        rad(&border.border_bottom_left_radius),
    ];

    let font = cv.get_font();
    let font_size = font.font_size.computed_size().px();
    let font_weight = font.font_weight.value();
    let line_height = match font.line_height {
        style::values::computed::font::LineHeight::Normal => font_size * 1.4,
        style::values::computed::font::LineHeight::Number(n) => font_size * n.0,
        style::values::computed::font::LineHeight::Length(l) => l.0.px(),
    };
    let opacity = cv.get_effects().opacity;

    Some(json!({
        "display": prop("display"),
        "position": prop("position"),
        "width": prop("width"),
        "height": prop("height"),
        "margin": [
            prop("margin-top"),
            prop("margin-right"),
            prop("margin-bottom"),
            prop("margin-left"),
        ],
        "padding": [
            prop("padding-top"),
            prop("padding-right"),
            prop("padding-bottom"),
            prop("padding-left"),
        ],
        "borderWidth": bw,
        "borderStyle": [
            prop("border-top-style"),
            prop("border-right-style"),
            prop("border-bottom-style"),
            prop("border-left-style"),
        ],
        "borderColor": bc_hex,
        "borderRadius": border_radius,
        "backgroundColor": bg_hex,
        "color": color_hex,
        "opacity": opacity,
        "fontSize": font_size,
        "fontWeight": font_weight,
        "fontFamily": prop("font-family"),
        "lineHeight": line_height,
        "textAlign": prop("text-align"),
        "flexDirection": prop("flex-direction"),
        "justifyContent": prop("justify-content"),
        "alignItems": prop("align-items"),
        "gap": [prop("row-gap"), prop("column-gap")],
        "cursor": prop("cursor"),
        "visibility": prop("visibility"),
        "zIndex": prop("z-index"),
        "taffyDisplay": format!("{:?}", node.taffy_style.display),
    }))
}
