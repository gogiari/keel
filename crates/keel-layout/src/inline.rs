use crate::fonts::font_families_from_computed;
use crate::{TextBrush, TextContext, f32_cache_bits, is_input_leaf, rgba_from_computed_color};
use keel_dom::{Dom, NodeId, NodeKind, Rect};
use parley::setting::Tag;
use parley::{
    Alignment, FontFamily, FontFamilyName, FontStyle, FontVariation, FontVariations, FontWeight,
    GenericFamily, InlineBox, InlineBoxKind, Layout as ParleyLayout, LineHeight,
    PositionedLayoutItem, StyleProperty, VerticalAlign,
};
use std::ops::Range;
use style::color::ColorSpace;
use style::properties::ComputedValues;
use style::values::computed::Length;
use style::values::computed::font::FontStyle as StyloFontStyle;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style::values::specified::font::FontOpticalSizing as StyloFontOpticalSizing;
use style::values::specified::text::{
    TextAlignKeyword, TextDecorationLine, TextTransformCase, WhiteSpaceCollapse,
};
use taffy::Display;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum KeelLineHeight {
    Normal,
    Number(f32),
    Absolute(f32),
}

impl KeelLineHeight {
    pub(crate) fn to_parley(self) -> LineHeight {
        match self {
            Self::Normal => LineHeight::MetricsRelative(1.0),
            Self::Number(n) => LineHeight::FontSizeRelative(n),
            Self::Absolute(px) => LineHeight::Absolute(px),
        }
    }

    pub(crate) fn approx_px(self, font_size: f32) -> f32 {
        match self {
            Self::Normal => font_size * 1.2,
            Self::Number(n) => font_size * n,
            Self::Absolute(px) => px,
        }
    }

    pub(crate) fn cache_key(self) -> (u8, u32) {
        match self {
            Self::Normal => (0, 0),
            Self::Number(n) => (1, f32_cache_bits(n)),
            Self::Absolute(px) => (2, f32_cache_bits(px)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CachedFontStyle {
    Normal,
    Italic,
    Oblique(u32),
}

impl CachedFontStyle {
    pub(crate) fn from_parley(style: FontStyle) -> Self {
        match style {
            FontStyle::Normal => Self::Normal,
            FontStyle::Italic => Self::Italic,
            FontStyle::Oblique(deg) => Self::Oblique(f32_cache_bits(deg.unwrap_or(14.0))),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TextStyleSpec {
    pub font_size: f32,
    pub weight: f32,
    pub font_style: FontStyle,
    pub line_height: KeelLineHeight,
    pub color: [u8; 4],
    pub letter_spacing: f32,
    pub text_transform: TextTransformCase,
    pub underline: bool,
    pub strikethrough: bool,
    pub deco_color: [u8; 4],
    pub collapse_whitespace: bool,
    pub families: Vec<FontFamilyName<'static>>,
    pub font_variations: Vec<FontVariation>,
}

impl Default for TextStyleSpec {
    fn default() -> Self {
        Self {
            font_size: 16.0,
            weight: 400.0,
            font_style: FontStyle::Normal,
            line_height: KeelLineHeight::Normal,
            color: [15, 23, 42, 255],
            letter_spacing: 0.0,
            text_transform: TextTransformCase::None,
            underline: false,
            strikethrough: false,
            deco_color: [15, 23, 42, 255],
            collapse_whitespace: true,
            families: vec![FontFamilyName::Generic(GenericFamily::SansSerif)],
            font_variations: vec![FontVariation::new(Tag::from_bytes(*b"opsz"), 16.0)],
        }
    }
}

pub(crate) fn parley_alignment_from_computed(cv: &ComputedValues) -> Alignment {
    match cv.get_inherited_text().text_align {
        TextAlignKeyword::Start => Alignment::Start,
        TextAlignKeyword::End => Alignment::End,
        TextAlignKeyword::Left | TextAlignKeyword::MozLeft => Alignment::Left,
        TextAlignKeyword::Right | TextAlignKeyword::MozRight => Alignment::Right,
        TextAlignKeyword::Center | TextAlignKeyword::MozCenter => Alignment::Center,
        TextAlignKeyword::Justify => Alignment::Justify,
    }
}

pub(crate) fn parley_font_style_from_computed(fs: StyloFontStyle) -> FontStyle {
    if fs == StyloFontStyle::NORMAL {
        FontStyle::Normal
    } else if fs == StyloFontStyle::ITALIC {
        FontStyle::Italic
    } else {
        FontStyle::Oblique(Some(fs.oblique_degrees()))
    }
}

fn rgba_from_decoration_color(cv: &ComputedValues) -> [u8; 4] {
    let current = cv.slow_clone_color();
    let abs = cv
        .get_text()
        .text_decoration_color
        .resolve_to_absolute(&current);
    let srgb = abs.to_color_space(ColorSpace::Srgb);
    let r = (srgb.components.0.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (srgb.components.1.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (srgb.components.2.clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = (srgb.alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    [r, g, b, a]
}

pub(crate) fn text_style_from_cv(cv: &ComputedValues) -> TextStyleSpec {
    let font = cv.get_font();
    let font_size = font.font_size.computed_size().px();
    let weight = font.font_weight.value();
    let font_style = parley_font_style_from_computed(font.font_style);
    let line_height = match font.line_height {
        style::values::computed::font::LineHeight::Normal => KeelLineHeight::Normal,
        style::values::computed::font::LineHeight::Number(n) => KeelLineHeight::Number(n.0),
        style::values::computed::font::LineHeight::Length(l) => KeelLineHeight::Absolute(l.0.px()),
    };
    let color = rgba_from_computed_color(cv);
    let inherited_text = cv.get_inherited_text();
    let letter_spacing = inherited_text
        .letter_spacing
        .0
        .resolve(Length::new(font_size))
        .px();
    let text_transform = inherited_text.text_transform.case();
    let collapse_whitespace = matches!(
        inherited_text.white_space_collapse,
        WhiteSpaceCollapse::Collapse
    );
    let deco_line = cv.get_text().text_decoration_line;
    let underline = deco_line.contains(TextDecorationLine::UNDERLINE);
    let strikethrough = deco_line.contains(TextDecorationLine::LINE_THROUGH);
    let deco_color = if underline || strikethrough {
        rgba_from_decoration_color(cv)
    } else {
        color
    };
    let families = font_families_from_computed(&font.font_family);
    let mut font_variations = Vec::with_capacity(font.font_variation_settings.0.len() + 1);
    let mut has_explicit_opsz = false;
    for v in font.font_variation_settings.0.iter() {
        let tag_bytes = v.tag.0.to_be_bytes();
        if &tag_bytes == b"opsz" {
            has_explicit_opsz = true;
        }
        font_variations.push(FontVariation::new(Tag::from_bytes(tag_bytes), v.value));
    }
    if font.font_optical_sizing == StyloFontOpticalSizing::Auto && !has_explicit_opsz {
        // CSS Fonts Level 4 §4.6: `font-optical-sizing: auto` maps OpenType `opsz` to used font-size.
        font_variations.push(FontVariation::new(Tag::from_bytes(*b"opsz"), font_size));
    }
    TextStyleSpec {
        font_size,
        weight,
        font_style,
        line_height,
        color,
        letter_spacing,
        text_transform,
        underline,
        strikethrough,
        deco_color,
        collapse_whitespace,
        families,
        font_variations,
    }
}

pub(crate) fn text_style_for_node(dom: &Dom, node_id: NodeId) -> TextStyleSpec {
    let mut cur = Some(node_id);
    while let Some(pid) = cur {
        if let Some(cv) = dom.nodes[pid].computed_values() {
            return text_style_from_cv(&cv);
        }
        cur = dom.nodes[pid].parent;
    }
    TextStyleSpec::default()
}

pub(crate) fn text_alignment_for_node(dom: &Dom, node_id: NodeId) -> Alignment {
    let mut cur = Some(node_id);
    while let Some(pid) = cur {
        if let Some(cv) = dom.nodes[pid].computed_values() {
            return parley_alignment_from_computed(&cv);
        }
        cur = dom.nodes[pid].parent;
    }
    Alignment::Start
}

pub(crate) fn apply_text_transform_with_state(
    input: &str,
    transform: TextTransformCase,
    at_word_start: &mut bool,
) -> String {
    match transform {
        TextTransformCase::None | TextTransformCase::MathAuto => {
            if let Some(last) = input.chars().last() {
                *at_word_start = last.is_whitespace();
            }
            input.to_string()
        }
        TextTransformCase::Uppercase => {
            if let Some(last) = input.chars().last() {
                *at_word_start = last.is_whitespace();
            }
            input.to_uppercase()
        }
        TextTransformCase::Lowercase => {
            if let Some(last) = input.chars().last() {
                *at_word_start = last.is_whitespace();
            }
            input.to_lowercase()
        }
        TextTransformCase::Capitalize => {
            let mut out = String::with_capacity(input.len());
            for ch in input.chars() {
                if ch.is_whitespace() {
                    *at_word_start = true;
                    out.push(ch);
                } else if *at_word_start && ch.is_alphabetic() {
                    for uc in ch.to_uppercase() {
                        out.push(uc);
                    }
                    *at_word_start = false;
                } else {
                    if ch.is_alphanumeric() {
                        *at_word_start = false;
                    }
                    out.push(ch);
                }
            }
            out
        }
    }
}

pub(crate) fn collapse_html_whitespace(input: &str, collapse: bool) -> String {
    if !collapse {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_ascii_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

pub(crate) fn prepare_leaf_text(raw: &str, spec: &TextStyleSpec, trim_edges: bool) -> String {
    let collapsed = if spec.collapse_whitespace && trim_edges {
        collapse_html_whitespace(raw, true)
    } else {
        raw.to_string()
    };
    let mut at_word_start = true;
    apply_text_transform_with_state(&collapsed, spec.text_transform, &mut at_word_start)
}

#[derive(Clone, Debug)]
pub(crate) struct InlineSpanRange {
    pub node_id: NodeId,
    pub byte_start: usize,
    pub byte_end: usize,
    pub is_br: bool,
    pub pad_l: f32,
    pub pad_r: f32,
    pub pad_t: f32,
    pub pad_b: f32,
    pub bdr_l: f32,
    pub bdr_r: f32,
    pub bdr_t: f32,
    pub bdr_b: f32,
}

#[derive(Clone, Debug)]
pub(crate) struct IfcBuildPlan {
    pub text: String,
    pub default_style: TextStyleSpec,
    pub style_ranges: Vec<(Range<usize>, TextStyleSpec)>,
    pub inline_boxes: Vec<InlineBox>,
    pub spans: Vec<InlineSpanRange>,
}

fn is_pure_inline_element(dom: &Dom, id: NodeId) -> bool {
    let Some(node) = dom.nodes.get(id) else {
        return false;
    };
    let Some(el) = node.as_element() else {
        return false;
    };
    if node.taffy_style.display == Display::None {
        return true; // display: none is ignored in IFC
    }
    if node.taffy_style.position.is_out_of_flow() {
        return false;
    }
    if el.raw_tag == "br" {
        return true;
    }
    if is_input_leaf(dom, id) || matches!(el.raw_tag.as_str(), "input" | "textarea" | "select" | "button" | "svg" | "img") {
        return false;
    }
    let Some(cv) = node.computed_values() else {
        return false;
    };
    let disp = cv.get_box().display;
    if disp.outside() != DisplayOutside::Inline || disp.inside() != DisplayInside::Flow {
        return false;
    }
    // Recursively ensure descendants are also pure inline / text / comment (no block/OOF inside).
    for &c in &node.children {
        match &dom.nodes[c].kind {
            NodeKind::Text(_) | NodeKind::Comment(_) => {}
            NodeKind::Element(_) => {
                if !is_pure_inline_element(dom, c) {
                    return false;
                }
            }
            NodeKind::Document => return false,
        }
    }
    true
}

/// Returns `true` when `id` is a block/table-cell container whose visible children form a
/// mixed Inline Formatting Context (at least one inline element such as `<span>`, `<strong>`,
/// `<a>`, or `<br>` alongside text/inline siblings, and no block or out-of-flow children).
pub(crate) fn is_inline_formatting_context(dom: &Dom, id: NodeId) -> bool {
    let Some(node) = dom.nodes.get(id) else {
        return false;
    };
    if !matches!(node.kind, NodeKind::Element(_)) || node.children.is_empty() {
        return false;
    }
    if !matches!(node.taffy_style.display, Display::Block | Display::FlowRoot) {
        return false;
    }
    if is_input_leaf(dom, id) {
        return false;
    }
    if let Some(cv) = node.computed_values() {
        if matches!(
            cv.get_box().display.inside(),
            DisplayInside::Table
                | DisplayInside::TableHeaderGroup
                | DisplayInside::TableRowGroup
                | DisplayInside::TableFooterGroup
                | DisplayInside::TableRow
        ) {
            return false;
        }
    }
    let mut has_inline_el = false;
    for &c in &node.children {
        match &dom.nodes[c].kind {
            NodeKind::Text(_) | NodeKind::Comment(_) => {}
            NodeKind::Element(_) => {
                if dom.nodes[c].taffy_style.display == Display::None {
                    continue;
                }
                if !is_pure_inline_element(dom, c) {
                    return false;
                }
                has_inline_el = true;
            }
            NodeKind::Document => return false,
        }
    }
    has_inline_el
}

fn resolve_inline_box_edges(cv: &ComputedValues) -> ([f32; 4], [f32; 4], [f32; 4]) {
    let pad_s = cv.get_padding();
    let pad = [
        pad_s.padding_left.0.resolve(Length::new(0.0)).px().max(0.0),
        pad_s.padding_right.0.resolve(Length::new(0.0)).px().max(0.0),
        pad_s.padding_top.0.resolve(Length::new(0.0)).px().max(0.0),
        pad_s.padding_bottom.0.resolve(Length::new(0.0)).px().max(0.0),
    ];
    let bdr_s = cv.get_border();
    let bdr = [
        if bdr_s.border_left_style.none_or_hidden() { 0.0 } else { bdr_s.border_left_width.0.to_f32_px() },
        if bdr_s.border_right_style.none_or_hidden() { 0.0 } else { bdr_s.border_right_width.0.to_f32_px() },
        if bdr_s.border_top_style.none_or_hidden() { 0.0 } else { bdr_s.border_top_width.0.to_f32_px() },
        if bdr_s.border_bottom_style.none_or_hidden() { 0.0 } else { bdr_s.border_bottom_width.0.to_f32_px() },
    ];
    let mar_s = cv.get_margin();
    let mar_px = |m: &style::values::computed::Margin| -> f32 {
        match m {
            style::values::generics::length::GenericMargin::LengthPercentage(lp) => {
                lp.resolve(Length::new(0.0)).px()
            }
            _ => 0.0,
        }
    };
    let mar = [
        mar_px(&mar_s.margin_left),
        mar_px(&mar_s.margin_right),
        0.0,
        0.0,
    ];
    (pad, bdr, mar)
}

pub(crate) fn build_ifc_plan(dom: &Dom, container_id: NodeId) -> IfcBuildPlan {
    let default_style = text_style_for_node(dom, container_id);
    let mut text = String::new();
    let mut style_ranges: Vec<(Range<usize>, TextStyleSpec)> = Vec::new();
    let mut inline_boxes: Vec<InlineBox> = Vec::new();
    let mut spans: Vec<InlineSpanRange> = Vec::new();
    let mut prev_was_space = true;
    let mut at_word_start = true;

    #[allow(clippy::too_many_arguments)]
    fn walk_inline(
        dom: &Dom,
        id: NodeId,
        inherited_style: &TextStyleSpec,
        text: &mut String,
        style_ranges: &mut Vec<(Range<usize>, TextStyleSpec)>,
        inline_boxes: &mut Vec<InlineBox>,
        spans: &mut Vec<InlineSpanRange>,
        prev_was_space: &mut bool,
        at_word_start: &mut bool,
    ) {
        let Some(node) = dom.nodes.get(id) else {
            return;
        };
        match &node.kind {
            NodeKind::Comment(_) | NodeKind::Document => {}
            NodeKind::Text(raw) => {
                if raw.is_empty() {
                    return;
                }
                let start = text.len();
                if inherited_style.collapse_whitespace {
                    let mut collapsed = String::with_capacity(raw.len());
                    for ch in raw.chars() {
                        if ch.is_ascii_whitespace() {
                            if !*prev_was_space {
                                collapsed.push(' ');
                                *prev_was_space = true;
                            }
                        } else {
                            collapsed.push(ch);
                            *prev_was_space = false;
                        }
                    }
                    let transformed = apply_text_transform_with_state(
                        &collapsed,
                        inherited_style.text_transform,
                        at_word_start,
                    );
                    text.push_str(&transformed);
                } else {
                    let transformed = apply_text_transform_with_state(
                        raw,
                        inherited_style.text_transform,
                        at_word_start,
                    );
                    text.push_str(&transformed);
                    if let Some(last) = transformed.chars().last() {
                        *prev_was_space = last.is_ascii_whitespace();
                    }
                }
                let end = text.len();
                if end > start {
                    style_ranges.push((start..end, inherited_style.clone()));
                }
            }
            NodeKind::Element(el) => {
                if node.taffy_style.display == Display::None {
                    return;
                }
                if el.raw_tag == "br" {
                    if inherited_style.collapse_whitespace && text.ends_with(' ') {
                        text.pop();
                        let new_len = text.len();
                        for (r, _) in style_ranges.iter_mut() {
                            r.end = r.end.min(new_len);
                            r.start = r.start.min(r.end);
                        }
                        for s in spans.iter_mut() {
                            s.byte_end = s.byte_end.min(new_len);
                            s.byte_start = s.byte_start.min(s.byte_end);
                        }
                    }
                    let br_start = text.len();
                    text.push('\n');
                    let br_end = text.len();
                    spans.push(InlineSpanRange {
                        node_id: id,
                        byte_start: br_start,
                        byte_end: br_end,
                        is_br: true,
                        pad_l: 0.0,
                        pad_r: 0.0,
                        pad_t: 0.0,
                        pad_b: 0.0,
                        bdr_l: 0.0,
                        bdr_r: 0.0,
                        bdr_t: 0.0,
                        bdr_b: 0.0,
                    });
                    *prev_was_space = true;
                    *at_word_start = true;
                    return;
                }

                let mut el_style = node
                    .computed_values()
                    .map(|cv| text_style_from_cv(&cv))
                    .unwrap_or_else(|| inherited_style.clone());
                // CSS text-decoration propagates visually down through inline descendants.
                if inherited_style.underline && !el_style.underline {
                    el_style.underline = true;
                    el_style.deco_color = inherited_style.deco_color;
                }
                if inherited_style.strikethrough && !el_style.strikethrough {
                    el_style.strikethrough = true;
                    el_style.deco_color = inherited_style.deco_color;
                }

                let (pad, bdr, mar) = node
                    .computed_values()
                    .map(|cv| resolve_inline_box_edges(&cv))
                    .unwrap_or(([0.0; 4], [0.0; 4], [0.0; 4]));

                let lead_space = (mar[0] + bdr[0] + pad[0]).max(0.0);
                let trail_space = (pad[1] + bdr[1] + mar[1]).max(0.0);

                if lead_space > 0.0 {
                    let idx = text.len();
                    text.push('\u{FFFC}');
                    inline_boxes.push(InlineBox {
                        id: (id as u64).wrapping_mul(2),
                        kind: InlineBoxKind::InFlow,
                        index: idx,
                        width: lead_space,
                        height: 0.0,
                        baseline: None,
                        vertical_align: VerticalAlign::BASELINE,
                    });
                }

                let span_idx = spans.len();
                let content_start = text.len();
                spans.push(InlineSpanRange {
                    node_id: id,
                    byte_start: content_start,
                    byte_end: content_start,
                    is_br: false,
                    pad_l: pad[0],
                    pad_r: pad[1],
                    pad_t: pad[2],
                    pad_b: pad[3],
                    bdr_l: bdr[0],
                    bdr_r: bdr[1],
                    bdr_t: bdr[2],
                    bdr_b: bdr[3],
                });

                for &c in &node.children {
                    walk_inline(
                        dom,
                        c,
                        &el_style,
                        text,
                        style_ranges,
                        inline_boxes,
                        spans,
                        prev_was_space,
                        at_word_start,
                    );
                }

                let content_end = text.len();
                spans[span_idx].byte_end = content_end;

                if trail_space > 0.0 {
                    let idx = text.len();
                    text.push('\u{FFFC}');
                    inline_boxes.push(InlineBox {
                        id: (id as u64).wrapping_mul(2).wrapping_add(1),
                        kind: InlineBoxKind::InFlow,
                        index: idx,
                        width: trail_space,
                        height: 0.0,
                        baseline: None,
                        vertical_align: VerticalAlign::BASELINE,
                    });
                }
            }
        }
    }

    let children = dom.nodes[container_id].children.clone();
    for c in children {
        walk_inline(
            dom,
            c,
            &default_style,
            &mut text,
            &mut style_ranges,
            &mut inline_boxes,
            &mut spans,
            &mut prev_was_space,
            &mut at_word_start,
        );
    }

    // Trim trailing collapsed space at the end of the IFC block.
    if default_style.collapse_whitespace && text.ends_with(' ') {
        text.pop();
        let new_len = text.len();
        for (r, _) in style_ranges.iter_mut() {
            r.end = r.end.min(new_len);
            r.start = r.start.min(r.end);
        }
        for s in spans.iter_mut() {
            s.byte_end = s.byte_end.min(new_len);
            s.byte_start = s.byte_start.min(s.byte_end);
        }
    }

    IfcBuildPlan {
        text,
        default_style,
        style_ranges,
        inline_boxes,
        spans,
    }
}

pub(crate) fn push_style_properties_default(
    builder: &mut parley::RangedBuilder<'_, TextBrush>,
    spec: &TextStyleSpec,
) {
    builder.push_default(StyleProperty::FontSize(spec.font_size));
    builder.push_default(StyleProperty::FontWeight(FontWeight::new(spec.weight)));
    builder.push_default(StyleProperty::FontStyle(spec.font_style));
    builder.push_default(StyleProperty::LineHeight(spec.line_height.to_parley()));
    builder.push_default(StyleProperty::Brush(spec.color));
    if spec.letter_spacing.abs() > 1e-4 {
        builder.push_default(StyleProperty::LetterSpacing(spec.letter_spacing));
    }
    if spec.underline {
        builder.push_default(StyleProperty::Underline(true));
        builder.push_default(StyleProperty::UnderlineBrush(Some(spec.deco_color)));
    }
    if spec.strikethrough {
        builder.push_default(StyleProperty::Strikethrough(true));
        builder.push_default(StyleProperty::StrikethroughBrush(Some(spec.deco_color)));
    }
    if !spec.font_variations.is_empty() {
        builder.push_default(StyleProperty::FontVariations(FontVariations::from(
            spec.font_variations.as_slice(),
        )));
    }
    if spec.families.is_empty() {
        builder.push_default(StyleProperty::FontFamily(FontFamily::from(
            GenericFamily::SansSerif,
        )));
    } else {
        builder.push_default(StyleProperty::FontFamily(FontFamily::from(
            spec.families.as_slice(),
        )));
    }
}

pub(crate) fn push_style_properties_range(
    builder: &mut parley::RangedBuilder<'_, TextBrush>,
    spec: &TextStyleSpec,
    range: Range<usize>,
) {
    if range.is_empty() {
        return;
    }
    builder.push(StyleProperty::FontSize(spec.font_size), range.clone());
    builder.push(
        StyleProperty::FontWeight(FontWeight::new(spec.weight)),
        range.clone(),
    );
    builder.push(StyleProperty::FontStyle(spec.font_style), range.clone());
    builder.push(
        StyleProperty::LineHeight(spec.line_height.to_parley()),
        range.clone(),
    );
    builder.push(StyleProperty::Brush(spec.color), range.clone());
    if spec.letter_spacing.abs() > 1e-4 {
        builder.push(StyleProperty::LetterSpacing(spec.letter_spacing), range.clone());
    }
    if spec.underline {
        builder.push(StyleProperty::Underline(true), range.clone());
        builder.push(
            StyleProperty::UnderlineBrush(Some(spec.deco_color)),
            range.clone(),
        );
    } else {
        builder.push(StyleProperty::Underline(false), range.clone());
    }
    if spec.strikethrough {
        builder.push(StyleProperty::Strikethrough(true), range.clone());
        builder.push(
            StyleProperty::StrikethroughBrush(Some(spec.deco_color)),
            range.clone(),
        );
    } else {
        builder.push(StyleProperty::Strikethrough(false), range.clone());
    }
    if !spec.font_variations.is_empty() {
        builder.push(
            StyleProperty::FontVariations(FontVariations::from(spec.font_variations.as_slice())),
            range.clone(),
        );
    } else {
        builder.push(
            StyleProperty::FontVariations(FontVariations::empty()),
            range.clone(),
        );
    }
    if spec.families.is_empty() {
        builder.push(
            StyleProperty::FontFamily(FontFamily::from(GenericFamily::SansSerif)),
            range,
        );
    } else {
        builder.push(
            StyleProperty::FontFamily(FontFamily::from(spec.families.as_slice())),
            range,
        );
    }
}

/// Computes and writes back `abs_rect`, `final_layout`, and `clip_rect` for every inline
/// descendant element inside laid-out Inline Formatting Context containers.
pub(crate) fn apply_ifc_span_rects(dom: &mut Dom, text: &TextContext) {
    let entries: Vec<(NodeId, Vec<InlineSpanRange>)> = text
        .ifc_spans
        .iter()
        .map(|(&id, spans)| (id, spans.clone()))
        .collect();

    for (container_id, spans) in entries {
        let Some(layout) = text.layouts.get(&container_id) else {
            continue;
        };
        let Some(container) = dom.nodes.get(container_id) else {
            continue;
        };
        if container.taffy_style.display == Display::None {
            continue;
        }
        let pad = container.final_layout.padding;
        let bdr = container.final_layout.border;
        let origin_x = container.abs_rect.x + pad.left + bdr.left - container.scroll_offset[0];
        let origin_y = container.abs_rect.y + pad.top + bdr.top - container.scroll_offset[1];
        let container_clip = if container.is_overflow_clipped() {
            let own = container.padding_box_rect();
            Some(match container.clip_rect {
                Some(anc) => anc.intersect(own),
                None => own,
            })
        } else {
            container.clip_rect
        };
        let container_x = container.abs_rect.x;
        let container_y = container.abs_rect.y;

        for span in spans {
            let rect_rel = compute_span_rect_in_layout(layout, &span);
            let abs = Rect {
                x: origin_x + rect_rel.x,
                y: origin_y + rect_rel.y,
                width: rect_rel.width,
                height: rect_rel.height,
            };
            if let Some(node) = dom.nodes.get_mut(span.node_id) {
                node.abs_rect = abs;
                node.clip_rect = container_clip;
                node.final_layout.location = taffy::Point {
                    x: abs.x - container_x,
                    y: abs.y - container_y,
                };
                node.final_layout.size = taffy::Size {
                    width: abs.width,
                    height: abs.height,
                };
                node.final_layout.padding = taffy::Rect {
                    left: span.pad_l,
                    right: span.pad_r,
                    top: span.pad_t,
                    bottom: span.pad_b,
                };
                node.final_layout.border = taffy::Rect {
                    left: span.bdr_l,
                    right: span.bdr_r,
                    top: span.bdr_t,
                    bottom: span.bdr_b,
                };
            }
        }
    }
}

fn compute_span_rect_in_layout(layout: &ParleyLayout<TextBrush>, span: &InlineSpanRange) -> Rect {
    if span.is_br {
        for line in layout.lines() {
            let lr = line.text_range();
            if lr.start <= span.byte_start && span.byte_start <= lr.end {
                let lm = line.metrics();
                let line_h = (lm.block_max_coord - lm.block_min_coord)
                    .max(lm.line_height)
                    .max(0.0);
                return Rect {
                    x: lm.offset + lm.advance,
                    y: lm.block_min_coord,
                    width: 0.0,
                    height: line_h,
                };
            }
        }
        return Rect::default();
    }

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;

    if span.byte_end > span.byte_start {
        for line in layout.lines() {
            let lm = line.metrics();
            // CSS Text Level 3 §4.1.3: hanging/collapsible whitespace at the end of a line is
            // trimmed and excluded from inline bounding geometry.
            let line_non_hanging_end =
                lm.inline_min_coord + lm.offset + (lm.advance - lm.hanging_advance).max(0.0);
            let mut last_run_idx: Option<usize> = None;
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                    let run = glyph_run.run();
                    let run_idx = run.index();
                    // Parley splits one shaping `Run` into multiple `GlyphRun`s whenever brush or
                    // decoration changes; `run.visual_clusters()` spans the whole `Run`, so walk
                    // each `Run` once starting from its first `GlyphRun`'s offset.
                    if last_run_idx == Some(run_idx) {
                        continue;
                    }
                    last_run_idx = Some(run_idx);
                    let run_range = run.text_range();
                    if run_range.end <= span.byte_start || run_range.start >= span.byte_end {
                        continue;
                    }
                    let fm = run.font_metrics();
                    let baseline = glyph_run.baseline();
                    let top = (baseline - fm.ascent).min(lm.block_max_coord);
                    let bottom = (baseline + fm.descent).max(top);
                    let mut cluster_x = glyph_run.offset();
                    for cluster in run.visual_clusters() {
                        let cr = cluster.text_range();
                        let adv = cluster.advance();
                        if cr.end > span.byte_start && cr.start < span.byte_end {
                            if cluster_x < line_non_hanging_end - 1e-3 {
                                let cluster_end = (cluster_x + adv).min(line_non_hanging_end);
                                min_x = min_x.min(cluster_x);
                                max_x = max_x.max(cluster_end);
                                min_y = min_y.min(top);
                                max_y = max_y.max(bottom);
                            }
                        }
                        cluster_x += adv;
                    }
                }
            }
        }
    }

    if !min_x.is_finite() || !min_y.is_finite() {
        // Fallback for empty inline span (e.g. empty <span></span> with padding/border).
        let w = span.pad_l + span.pad_r + span.bdr_l + span.bdr_r;
        let h = span.pad_t + span.pad_b + span.bdr_t + span.bdr_b;
        return Rect {
            x: 0.0,
            y: 0.0,
            width: w,
            height: h,
        };
    }

    let x = min_x - span.pad_l - span.bdr_l;
    let y = min_y - span.pad_t - span.bdr_t;
    let width = (max_x - min_x + span.pad_l + span.pad_r + span.bdr_l + span.bdr_r).max(0.0);
    let height = (max_y - min_y + span.pad_t + span.pad_b + span.bdr_t + span.bdr_b).max(0.0);
    Rect {
        x,
        y,
        width,
        height,
    }
}
