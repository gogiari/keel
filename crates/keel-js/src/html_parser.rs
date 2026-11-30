//! HTML/SVG Fragment Parser & Serializer directly over Keel's Rust Arena DOM (`keel_dom::Dom`).
//!
//! Builds real Arena DOM nodes (`create_element`, `create_element_ns`, `create_text`,
//! `create_comment`, `set_attribute`, `insert_before`) in a single host crossing with zero
//! JSON serialization. Powers `Element.prototype.innerHTML`, `outerHTML`, `insertAdjacentHTML`,
//! `DOMParser.prototype.parseFromString`, `HTMLTemplateElement.innerHTML`, and
//! `Range.prototype.createContextualFragment`.

use crate::HostSlot;
use keel_dom::{Dom, NodeId, NodeKind};
use v8::{ExternalReference, MapFnTo};

// ============================================================================
// Snapshot-safe ExternalReference & Binding Installation
// ============================================================================

pub(crate) fn push_html_parser_external_references(v: &mut Vec<ExternalReference>) {
    v.push(ExternalReference {
        function: cb_set_inner_html.map_fn_to(),
    });
    v.push(ExternalReference {
        function: cb_parse_html_fragment.map_fn_to(),
    });
    v.push(ExternalReference {
        function: cb_get_inner_html.map_fn_to(),
    });
    v.push(ExternalReference {
        function: cb_get_outer_html.map_fn_to(),
    });
}

fn set_fn(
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

pub(crate) fn install_html_parser_bindings(
    scope: &mut v8::PinScope<'_, '_>,
    web_obj: v8::Local<v8::Object>,
) {
    set_fn(scope, web_obj, "setInnerHtml", cb_set_inner_html);
    set_fn(scope, web_obj, "parseHtmlFragment", cb_parse_html_fragment);
    set_fn(scope, web_obj, "getInnerHtml", cb_get_inner_html);
    set_fn(scope, web_obj, "getOuterHtml", cb_get_outer_html);
}

// ============================================================================
// V8 Callbacks
// ============================================================================

pub(crate) fn cb_set_inner_html(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let parent_id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let html = args.get(1).to_rust_string_lossy(scope);
    let is_svg = args.get(2).boolean_value(scope);
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        // Remove all existing children cleanly.
        let existing: Vec<NodeId> = dom
            .node(parent_id)
            .map(|n| n.children.clone())
            .unwrap_or_default();
        for cid in existing {
            dom.remove_child(parent_id, cid);
        }
        if !html.is_empty() {
            let roots = parse_html_fragment(dom, &html, is_svg);
            for cid in roots {
                dom.insert_before(parent_id, cid, None);
            }
        }
    });
}

pub(crate) fn cb_parse_html_fragment(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let html = args.get(0).to_rust_string_lossy(scope);
    let is_svg = args.get(1).boolean_value(scope);
    let roots = scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        let ids = parse_html_fragment(dom, &html, is_svg);
        for &id in &ids {
            dom.mark_js_wrapped(id);
        }
        ids
    });
    let arr = v8::Array::new(scope, roots.len() as i32);
    for (i, id) in roots.iter().enumerate() {
        let v = v8::Integer::new_from_unsigned(scope, *id as u32);
        arr.set_index(scope, i as u32, v.into());
    }
    rv.set(arr.into());
}

pub(crate) fn cb_get_inner_html(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let out = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| serialize_inner_html(dom, id));
    let s = v8::String::new(scope, &out).unwrap();
    rv.set(s.into());
}

pub(crate) fn cb_get_outer_html(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let out = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| serialize_outer_html(dom, id));
    let s = v8::String::new(scope, &out).unwrap();
    rv.set(s.into());
}

// ============================================================================
// HTML Element Metadata & Entity Decoding
// ============================================================================

fn is_void_element(tag_lower: &str) -> bool {
    matches!(
        tag_lower,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_raw_text_element(tag_lower: &str) -> bool {
    matches!(tag_lower, "script" | "style" | "xmp")
}

fn is_rcdata_element(tag_lower: &str) -> bool {
    matches!(tag_lower, "textarea" | "title")
}

fn closes_open_p(tag_lower: &str) -> bool {
    matches!(
        tag_lower,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "details"
            | "dialog"
            | "div"
            | "dl"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "ul"
    )
}

fn adjust_svg_attr_name(name_lower: &str) -> &str {
    match name_lower {
        "viewbox" => "viewBox",
        "preserveaspectratio" => "preserveAspectRatio",
        "gradientunits" => "gradientUnits",
        "gradienttransform" => "gradientTransform",
        "patternunits" => "patternUnits",
        "patterncontentunits" => "patternContentUnits",
        "patterntransform" => "patternTransform",
        "spreadmethod" => "spreadMethod",
        "stddeviation" => "stdDeviation",
        "clippathunits" => "clipPathUnits",
        "maskunits" => "maskUnits",
        "maskcontentunits" => "maskContentUnits",
        "filterunits" => "filterUnits",
        "primitiveunits" => "primitiveUnits",
        "markerwidth" => "markerWidth",
        "markerheight" => "markerHeight",
        "markerunits" => "markerUnits",
        "refx" => "refX",
        "refy" => "refY",
        "textlength" => "textLength",
        "lengthadjust" => "lengthAdjust",
        "startoffset" => "startOffset",
        "basefrequency" => "baseFrequency",
        "numoctaves" => "numOctaves",
        "pathlength" => "pathLength",
        _ => name_lower,
    }
}

pub(crate) fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] == b'&'
            && let Some((decoded, next_i)) = try_decode_entity(input, i)
        {
            out.push_str(&decoded);
            i = next_i;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn try_decode_entity(input: &str, start: usize) -> Option<(String, usize)> {
    let rest = &input[start + 1..];
    let semi = rest.find(';')?;
    if semi == 0 || semi > 32 {
        return None;
    }
    let entity = &rest[..semi];
    let next_idx = start + 1 + semi + 1;

    if let Some(num_str) = entity.strip_prefix('#') {
        let code = if let Some(hex) = num_str
            .strip_prefix('x')
            .or_else(|| num_str.strip_prefix('X'))
        {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num_str.parse::<u32>().ok()?
        };
        let ch = decode_numeric_codepoint(code);
        return Some((ch.to_string(), next_idx));
    }

    let named = match entity {
        "amp" | "AMP" => "&",
        "lt" | "LT" => "<",
        "gt" | "GT" => ">",
        "quot" | "QUOT" => "\"",
        "apos" => "'",
        "nbsp" => "\u{00A0}",
        "copy" | "COPY" => "\u{00A9}",
        "reg" | "REG" => "\u{00AE}",
        "trade" => "\u{2122}",
        "mdash" => "\u{2014}",
        "ndash" => "\u{2013}",
        "hellip" => "\u{2026}",
        "times" => "\u{00D7}",
        "divide" => "\u{00F7}",
        "plusmn" => "\u{00B1}",
        "deg" => "\u{00B0}",
        "laquo" => "\u{00AB}",
        "raquo" => "\u{00BB}",
        "bull" => "\u{2022}",
        "middot" => "\u{00B7}",
        "euro" => "\u{20AC}",
        "pound" => "\u{00A3}",
        "yen" => "\u{00A5}",
        "cent" => "\u{00A2}",
        "sect" => "\u{00A7}",
        "para" => "\u{00B6}",
        "larr" => "\u{2190}",
        "uarr" => "\u{2191}",
        "rarr" => "\u{2192}",
        "darr" => "\u{2193}",
        "harr" => "\u{2194}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "ldquo" => "\u{201C}",
        "rdquo" => "\u{201D}",
        "check" => "\u{2713}",
        "cross" => "\u{2717}",
        "hearts" => "\u{2665}",
        "spades" => "\u{2660}",
        "clubs" => "\u{2663}",
        "diams" => "\u{2666}",
        _ => return None,
    };
    Some((named.to_string(), next_idx))
}

fn decode_numeric_codepoint(code: u32) -> char {
    if code == 0 || code > 0x10FFFF || (0xD800..=0xDFFF).contains(&code) {
        return '\u{FFFD}';
    }
    // HTML5 numeric character reference table for 0x80..=0x9F (Windows-1252).
    match code {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        _ => char::from_u32(code).unwrap_or('\u{FFFD}'),
    }
}

// ============================================================================
// HTML Fragment Tokenizer & Tree Builder
// ============================================================================

struct OpenElement {
    id: NodeId,
    tag_lower: String,
    is_svg: bool,
    children_are_svg: bool,
}

/// Parses an HTML (or SVG when `initial_svg` is `true`) fragment into detached
/// Arena DOM subtrees and returns the top-level `NodeId`s in document order.
pub(crate) fn parse_html_fragment(dom: &mut Dom, html: &str, initial_svg: bool) -> Vec<NodeId> {
    let mut roots: Vec<NodeId> = Vec::new();
    let mut stack: Vec<OpenElement> = Vec::new();

    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let attach_node = |dom: &mut Dom, stack: &[OpenElement], roots: &mut Vec<NodeId>, id: NodeId| {
        if let Some(parent) = stack.last() {
            dom.insert_before(parent.id, id, None);
        } else {
            roots.push(id);
        }
    };

    while i < len {
        // Check if we are inside a raw text / RCDATA element (`<script>`, `<style>`, `<textarea>`, `<title>`).
        if let Some(top) = stack.last()
            && !top.is_svg
            && (is_raw_text_element(&top.tag_lower) || is_rcdata_element(&top.tag_lower))
        {
            let close_tag = top.tag_lower.clone();
            let decode_entities = is_rcdata_element(&close_tag);
            let start = i;
            let mut end = len;
            let mut after_close = len;
            while i < len {
                if bytes[i] == b'<'
                    && i + 2 + close_tag.len() <= len
                    && bytes[i + 1] == b'/'
                    && html[i + 2..i + 2 + close_tag.len()].eq_ignore_ascii_case(&close_tag)
                {
                    let mut j = i + 2 + close_tag.len();
                    while j < len && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < len && bytes[j] == b'>' {
                        end = i;
                        after_close = j + 1;
                        break;
                    }
                }
                i += 1;
            }
            let raw_text = &html[start..end];
            let content = if decode_entities {
                decode_html_entities(raw_text)
            } else {
                raw_text.to_string()
            };
            if !content.is_empty() {
                let text_id = dom.create_text(&content);
                attach_node(dom, &stack, &mut roots, text_id);
            }
            if close_tag == "textarea"
                && let Some(popped) = stack.pop()
            {
                dom.set_input_value(popped.id, &content);
            } else if end < len {
                stack.pop();
            }
            i = after_close;
            continue;
        }

        if bytes[i] != b'<' {
            let start = i;
            while i < len && bytes[i] != b'<' {
                i += 1;
            }
            let raw = &html[start..i];
            if !raw.is_empty() {
                let decoded = decode_html_entities(raw);
                let text_id = dom.create_text(&decoded);
                attach_node(dom, &stack, &mut roots, text_id);
            }
            continue;
        }

        // Handle comments: <!-- ... -->
        if html[i..].starts_with("<!--") {
            let content_start = i + 4;
            if let Some(rel_end) = html[content_start..].find("-->") {
                let comment_text = &html[content_start..content_start + rel_end];
                let cid = dom.create_comment(comment_text);
                attach_node(dom, &stack, &mut roots, cid);
                i = content_start + rel_end + 3;
            } else {
                let cid = dom.create_comment(&html[content_start..]);
                attach_node(dom, &stack, &mut roots, cid);
                i = len;
            }
            continue;
        }

        // Handle CDATA: <![CDATA[ ... ]]>
        if html[i..].starts_with("<![CDATA[") {
            let content_start = i + 9;
            if let Some(rel_end) = html[content_start..].find("]]>") {
                let text = &html[content_start..content_start + rel_end];
                if !text.is_empty() {
                    let tid = dom.create_text(text);
                    attach_node(dom, &stack, &mut roots, tid);
                }
                i = content_start + rel_end + 3;
            } else {
                i = len;
            }
            continue;
        }

        // Handle DOCTYPE or bogus declaration: <!...> or <?...>
        if i + 1 < len && (bytes[i + 1] == b'!' || bytes[i + 1] == b'?') {
            if let Some(rel_gt) = html[i + 2..].find('>') {
                i = i + 2 + rel_gt + 1;
            } else {
                i = len;
            }
            continue;
        }

        // Handle closing tag: </tagname ...>
        if i + 1 < len && bytes[i + 1] == b'/' {
            let mut j = i + 2;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let name_start = j;
            while j < len && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' && bytes[j] != b'/'
            {
                j += 1;
            }
            let close_name = html[name_start..j].to_ascii_lowercase();
            while j < len && bytes[j] != b'>' {
                j += 1;
            }
            if j < len {
                j += 1;
            }
            i = j;

            if !close_name.is_empty()
                && let Some(pos) = stack.iter().rposition(|el| el.tag_lower == close_name)
            {
                stack.truncate(pos);
            }
            continue;
        }

        // Handle opening tag: <tagname ...>
        if i + 1 < len && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_') {
            let name_start = i + 1;
            let mut j = name_start;
            while j < len
                && !bytes[j].is_ascii_whitespace()
                && bytes[j] != b'>'
                && bytes[j] != b'/'
            {
                j += 1;
            }
            let raw_tag = &html[name_start..j];
            let tag_lower = raw_tag.to_ascii_lowercase();

            let (attrs, self_closing, next_i) = parse_tag_attributes(html, j);
            i = next_i;

            // Implicit tag closing rules for common HTML constructs.
            let in_svg = stack
                .last()
                .map(|el| el.children_are_svg)
                .unwrap_or(initial_svg);

            if !in_svg {
                if closes_open_p(&tag_lower)
                    && let Some(top) = stack.last()
                    && top.tag_lower == "p"
                {
                    stack.pop();
                } else if tag_lower == "li"
                    && let Some(top) = stack.last()
                    && top.tag_lower == "li"
                {
                    stack.pop();
                } else if (tag_lower == "dt" || tag_lower == "dd")
                    && let Some(top) = stack.last()
                    && (top.tag_lower == "dt" || top.tag_lower == "dd")
                {
                    stack.pop();
                } else if (tag_lower == "td" || tag_lower == "th")
                    && let Some(top) = stack.last()
                    && (top.tag_lower == "td" || top.tag_lower == "th")
                {
                    stack.pop();
                } else if tag_lower == "tr"
                    && let Some(top) = stack.last()
                    && top.tag_lower == "tr"
                {
                    stack.pop();
                } else if tag_lower == "option"
                    && let Some(top) = stack.last()
                    && top.tag_lower == "option"
                {
                    stack.pop();
                }
            }

            let elem_is_svg = in_svg || tag_lower == "svg";
            let children_are_svg = if elem_is_svg {
                // `<foreignObject>` switches its descendants back to HTML namespace.
                tag_lower != "foreignobject"
            } else {
                false
            };

            let el_id = if elem_is_svg {
                dom.create_element_ns(&tag_lower, true)
            } else {
                dom.create_element(&tag_lower)
            };

            for (attr_name_raw, attr_val_raw) in attrs {
                let attr_lower = attr_name_raw.to_ascii_lowercase();
                let attr_name = if elem_is_svg {
                    adjust_svg_attr_name(&attr_lower)
                } else {
                    attr_lower.as_str()
                };
                let attr_val = decode_html_entities(&attr_val_raw);
                dom.set_attribute(el_id, attr_name, &attr_val);
                if tag_lower == "input" && attr_lower == "value" {
                    dom.set_input_value(el_id, &attr_val);
                }
            }

            attach_node(dom, &stack, &mut roots, el_id);

            let should_push = if elem_is_svg {
                !self_closing
            } else {
                !is_void_element(&tag_lower) && !self_closing
            };
            if should_push {
                stack.push(OpenElement {
                    id: el_id,
                    tag_lower,
                    is_svg: elem_is_svg,
                    children_are_svg,
                });
            }
            continue;
        }

        // Lone '<' that does not start a valid tag — emit as literal text.
        let text_id = dom.create_text("<");
        attach_node(dom, &stack, &mut roots, text_id);
        i += 1;
    }

    roots
}

fn parse_tag_attributes(html: &str, mut i: usize) -> (Vec<(String, String)>, bool, usize) {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut attrs: Vec<(String, String)> = Vec::new();
    let mut self_closing = false;

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b'>' {
            i += 1;
            break;
        }
        if bytes[i] == b'/' {
            if i + 1 < len && bytes[i + 1] == b'>' {
                self_closing = true;
                i += 2;
                break;
            }
            i += 1;
            continue;
        }

        // Attribute name
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let attr_name = html[name_start..i].to_string();

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let attr_val = if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                let val = html[val_start..i].to_string();
                if i < len {
                    i += 1;
                }
                val
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'>' {
                        break;
                    }
                    i += 1;
                }
                html[val_start..i].to_string()
            }
        } else {
            // Boolean attribute (no `=...`)
            String::new()
        };

        // Per HTML spec, first duplicate attribute wins.
        if !attrs
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(&attr_name))
        {
            attrs.push((attr_name, attr_val));
        }
    }

    (attrs, self_closing, i)
}

// ============================================================================
// HTML Serializer (`innerHTML` & `outerHTML`)
// ============================================================================

fn escape_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{00A0}' => out.push_str("&nbsp;"),
            _ => out.push(ch),
        }
    }
}

fn escape_attr_value(out: &mut String, val: &str) {
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\u{00A0}' => out.push_str("&nbsp;"),
            _ => out.push(ch),
        }
    }
}

pub(crate) fn serialize_inner_html(dom: &Dom, id: NodeId) -> String {
    let mut out = String::new();
    let Some(node) = dom.node(id) else {
        return out;
    };
    let raw_parent = match &node.kind {
        NodeKind::Element(el) => is_raw_text_element(&el.raw_tag),
        _ => false,
    };
    for &cid in &node.children {
        serialize_node(dom, cid, raw_parent, &mut out);
    }
    out
}

pub(crate) fn serialize_outer_html(dom: &Dom, id: NodeId) -> String {
    let mut out = String::new();
    serialize_node(dom, id, false, &mut out);
    out
}

fn serialize_node(dom: &Dom, id: NodeId, parent_is_raw: bool, out: &mut String) {
    let Some(node) = dom.node(id) else {
        return;
    };
    match &node.kind {
        NodeKind::Element(el) => {
            out.push('<');
            out.push_str(&el.raw_tag);
            for attr in &el.attrs {
                out.push(' ');
                out.push_str(&attr.raw_name);
                out.push_str("=\"");
                escape_attr_value(out, &attr.value);
                out.push('"');
            }
            out.push('>');
            let is_svg = dom.is_svg(id);
            if !is_svg && is_void_element(&el.raw_tag) {
                return;
            }
            let child_raw = !is_svg && is_raw_text_element(&el.raw_tag);
            for &cid in &node.children {
                serialize_node(dom, cid, child_raw, out);
            }
            out.push_str("</");
            out.push_str(&el.raw_tag);
            out.push('>');
        }
        NodeKind::Text(t) => {
            if parent_is_raw {
                out.push_str(t);
            } else {
                escape_text(out, t);
            }
        }
        NodeKind::Comment(c) => {
            out.push_str("<!--");
            out.push_str(c);
            out.push_str("-->");
        }
        NodeKind::Document => {
            for &cid in &node.children {
                serialize_node(dom, cid, false, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{JsRuntime, V8Runtime, create_base_snapshot};
    use keel_dom::Dom;

    fn run_html_parser_suite(rt: &mut V8Runtime, dom: &mut Dom) {
        let out = rt
            .eval_string(
                dom,
                r#"
                // 1. innerHTML with nested elements, void tags, boolean/unquoted/quoted attrs, entities, comments, SVG
                const host = document.createElement('div');
                document.body.appendChild(host);
                host.innerHTML = `
                  <!-- header comment -->
                  <section id="sec" data-x=unquoted disabled>
                    <h1>Hello &amp; &lt;World&gt; &#x1F680; &#65;</h1>
                    <p>Line 1<br>Line 2<img src="a.png" alt="A &quot;quote&quot;"><input type="text" value="init-val"></p>
                    <svg viewBox="0 0 24 24" width="24" height="24"><path d="M0 0L24 24" /><circle cx="12" cy="12" r="5"></circle></svg>
                  </section>
                `;
                const sec = host.querySelector('#sec');
                if (!sec || sec.getAttribute('data-x') !== 'unquoted' || !sec.hasAttribute('disabled')) {
                  throw new Error('section attrs failed');
                }
                const h1 = sec.querySelector('h1');
                if (h1.textContent !== 'Hello & <World> 🚀 A') {
                  throw new Error('entity decode failed: ' + h1.textContent);
                }
                const p = sec.querySelector('p');
                if (!p.querySelector('br') || !p.querySelector('img') || p.querySelector('img').getAttribute('alt') !== 'A "quote"') {
                  throw new Error('void elements failed');
                }
                const inp = p.querySelector('input');
                if (inp.value !== 'init-val') throw new Error('input value attr failed: ' + inp.value);

                const svg = sec.querySelector('svg');
                const path = svg.querySelector('path');
                const circle = svg.querySelector('circle');
                if (svg.namespaceURI !== 'http://www.w3.org/2000/svg') throw new Error('svg ns failed');
                if (path.namespaceURI !== 'http://www.w3.org/2000/svg') throw new Error('path ns failed');
                if (circle.namespaceURI !== 'http://www.w3.org/2000/svg') throw new Error('circle ns failed');
                if (svg.getAttribute('viewBox') !== '0 0 24 24') throw new Error('svg viewBox attr failed');

                // innerHTML & outerHTML getter roundtrip
                const serialized = host.innerHTML;
                if (!serialized.includes('<section id="sec"') || !serialized.includes('&amp;') || !serialized.includes('<br>') || serialized.includes('</br>')) {
                  throw new Error('innerHTML serialization failed: ' + serialized);
                }
                if (!h1.outerHTML.startsWith('<h1>') || !h1.outerHTML.endsWith('</h1>')) {
                  throw new Error('outerHTML failed: ' + h1.outerHTML);
                }

                // insertAdjacentHTML
                h1.insertAdjacentHTML('afterend', '<span class="adj">Adjacent</span>');
                if (h1.nextElementSibling.className !== 'adj' || h1.nextElementSibling.textContent !== 'Adjacent') {
                  throw new Error('insertAdjacentHTML failed');
                }

                // 2. DOMParser (text/html & image/svg+xml)
                const parser = new DOMParser();
                const parsed = parser.parseFromString(
                  '<!DOCTYPE html><html><head><title>Doc Title</title></head><body><main><p class="lead">Parsed &mdash; OK</p></main></body></html>',
                  'text/html'
                );
                if (parsed.title !== 'Doc Title') throw new Error('DOMParser title: ' + parsed.title);
                if (parsed.body.querySelector('.lead').textContent !== 'Parsed — OK') throw new Error('DOMParser body');

                const svgDoc = parser.parseFromString('<svg viewBox="0 0 10 10"><rect width="10" height="10" /></svg>', 'image/svg+xml');
                if (svgDoc.documentElement.localName !== 'svg' || svgDoc.documentElement.namespaceURI !== 'http://www.w3.org/2000/svg') {
                  throw new Error('DOMParser svg failed');
                }

                // 3. Range & createContextualFragment
                const range = document.createRange();
                range.selectNodeContents(h1);
                if (range.toString() !== 'Hello & <World> 🚀 A') throw new Error('Range.toString: ' + range.toString());
                const rect = range.getBoundingClientRect();
                if (typeof rect.width !== 'number') throw new Error('Range.getBoundingClientRect');
                const frag = range.createContextualFragment('<em id="r-em">Frag</em><b>Bold</b>');
                if (!(frag instanceof DocumentFragment) || frag.children.length !== 2 || frag.querySelector('#r-em').textContent !== 'Frag') {
                  throw new Error('Range.createContextualFragment failed');
                }
                host.appendChild(frag);
                if (!host.querySelector('#r-em')) throw new Error('append contextual fragment failed');

                'OK';
                "#,
                "test://html-parser.js",
            )
            .expect("html parser suite failed");
        assert_eq!(out, "OK");
    }

    #[test]
    fn inner_html_dom_parser_and_range_fresh_and_snapshot() {
        let base = create_base_snapshot().expect("create base snapshot");
        for use_snap in [false, true] {
            let mut dom = Dom::new();
            let mut rt = if use_snap {
                V8Runtime::from_snapshot_owned(base.clone(), &mut dom, 800.0, 600.0, 1.0)
                    .expect("boot snapshot")
            } else {
                V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot fresh")
            };
            run_html_parser_suite(&mut rt, &mut dom);
        }
    }
}

