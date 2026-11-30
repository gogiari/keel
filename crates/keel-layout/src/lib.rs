use keel_dom::{Dom, NodeId, NodeKind, Rect};
use parley::{
    FontContext, FontFamily, FontWeight, GenericFamily, Layout as ParleyLayout, LayoutContext,
    LineHeight, StyleProperty,
};
use std::collections::HashMap;
use style::color::ColorSpace;
use style::properties::ComputedValues;
use stylo_taffy::Atom;
use taffy::prelude::*;
use taffy::{
    CacheTree, LayoutBlockContainer, LayoutContainingBlock, LayoutFlexboxContainer,
    LayoutGridContainer, LayoutInput, LayoutOutput, LayoutPartialTree, RoundTree, RunMode,
    SizingMode, TraversePartialTree, TraverseTree, compute_block_layout, compute_cached_layout,
    compute_flexbox_layout, compute_grid_layout, compute_hidden_layout, compute_leaf_layout,
    compute_root_layout, round_layout,
};

pub type TextBrush = [u8; 4];

pub struct TextContext {
    pub font_cx: FontContext,
    pub layout_cx: LayoutContext<TextBrush>,
    pub layouts: HashMap<NodeId, ParleyLayout<TextBrush>>,
}

impl Default for TextContext {
    fn default() -> Self {
        Self::new()
    }
}

impl TextContext {
    pub fn new() -> Self {
        Self {
            font_cx: FontContext::new(),
            layout_cx: LayoutContext::new(),
            layouts: HashMap::new(),
        }
    }

    pub fn clear_layouts(&mut self) {
        self.layouts.clear();
    }

    pub fn shape_text(
        &mut self,
        text: &str,
        font_size: f32,
        font_weight: f32,
        line_height: f32,
        color: [u8; 4],
        max_width: Option<f32>,
    ) -> ParleyLayout<TextBrush> {
        let mut builder = self
            .layout_cx
            .ranged_builder(&mut self.font_cx, text, 1.0, true);
        builder.push_default(StyleProperty::FontSize(font_size));
        builder.push_default(StyleProperty::FontWeight(FontWeight::new(font_weight)));
        builder.push_default(StyleProperty::LineHeight(LineHeight::Absolute(line_height)));
        builder.push_default(StyleProperty::Brush(color));
        builder.push_default(StyleProperty::FontFamily(FontFamily::from(
            GenericFamily::SansSerif,
        )));
        let mut layout = builder.build(text);
        layout.break_all_lines(max_width);
        layout
    }
}

pub fn rgba_from_computed_color(cv: &ComputedValues) -> [u8; 4] {
    let abs = cv.slow_clone_color();
    let srgb = abs.to_color_space(ColorSpace::Srgb);
    let r = (srgb.components.0.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (srgb.components.1.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (srgb.components.2.clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = (srgb.alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    [r, g, b, a]
}

pub fn rgba_from_background(cv: &ComputedValues) -> [u8; 4] {
    let current = cv.slow_clone_color();
    let abs = cv
        .slow_clone_background_color()
        .resolve_to_absolute(&current);
    let srgb = abs.to_color_space(ColorSpace::Srgb);
    let r = (srgb.components.0.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (srgb.components.1.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (srgb.components.2.clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = (srgb.alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    [r, g, b, a]
}

fn is_input_leaf(dom: &Dom, id: NodeId) -> bool {
    dom.nodes
        .get(id)
        .and_then(|n| n.as_element())
        .is_some_and(|el| matches!(el.raw_tag.as_str(), "input" | "textarea"))
}

fn input_display_text(dom: &Dom, id: NodeId) -> (String, bool) {
    let Some(el) = dom.nodes.get(id).and_then(|n| n.as_element()) else {
        return (String::new(), false);
    };
    if !el.input_value.is_empty() {
        return (el.input_value.clone(), false);
    }
    if let Some(ph) = el.get_attr("placeholder") {
        if !ph.is_empty() {
            return (ph.to_string(), true);
        }
    }
    (String::new(), false)
}

fn is_text_only_container(dom: &Dom, id: NodeId) -> bool {
    let node = &dom.nodes[id];
    if !matches!(node.kind, NodeKind::Element(_)) || node.children.is_empty() {
        return false;
    }
    let mut has_text = false;
    for &c in &node.children {
        match &dom.nodes[c].kind {
            NodeKind::Text(_) => has_text = true,
            NodeKind::Comment(_) => {}
            _ => return false,
        }
    }
    has_text
}

fn text_style_for_node(dom: &Dom, node_id: NodeId) -> (f32, f32, f32, [u8; 4]) {
    let mut cur = Some(node_id);
    while let Some(pid) = cur {
        if let Some(cv) = dom.nodes[pid].computed_values() {
            let font = cv.get_font();
            let font_size = font.font_size.computed_size().px();
            let weight = font.font_weight.value();
            let line_height = match font.line_height {
                style::values::computed::font::LineHeight::Normal => font_size * 1.4,
                style::values::computed::font::LineHeight::Number(n) => font_size * n.0,
                style::values::computed::font::LineHeight::Length(l) => l.0.px(),
            };
            let color = rgba_from_computed_color(&cv);
            return (font_size, weight, line_height, color);
        }
        cur = dom.nodes[pid].parent;
    }
    (16.0, 400.0, 22.4, [15, 23, 42, 255])
}

struct KeelLayoutTree<'a> {
    dom: &'a mut Dom,
    text: &'a mut TextContext,
}

impl<'a> KeelLayoutTree<'a> {
    #[inline]
    fn to_dom_id(id: taffy::NodeId) -> NodeId {
        usize::from(id)
    }

    #[inline]
    fn to_taffy_id(id: NodeId) -> taffy::NodeId {
        taffy::NodeId::from(id)
    }
}

pub struct ChildIter<'a> {
    slice: &'a [NodeId],
    idx: usize,
}

impl<'a> Iterator for ChildIter<'a> {
    type Item = taffy::NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        let &id = self.slice.get(self.idx)?;
        self.idx += 1;
        Some(taffy::NodeId::from(id))
    }
}

impl<'a> TraversePartialTree for KeelLayoutTree<'a> {
    type ChildIter<'b>
        = ChildIter<'b>
    where
        Self: 'b;

    fn child_ids(&self, parent_node_id: taffy::NodeId) -> Self::ChildIter<'_> {
        let id = Self::to_dom_id(parent_node_id);
        ChildIter {
            slice: &self.dom.nodes[id].children,
            idx: 0,
        }
    }

    fn child_count(&self, parent_node_id: taffy::NodeId) -> usize {
        self.dom.nodes[Self::to_dom_id(parent_node_id)]
            .children
            .len()
    }

    fn get_child_id(&self, parent_node_id: taffy::NodeId, child_index: usize) -> taffy::NodeId {
        let cid = self.dom.nodes[Self::to_dom_id(parent_node_id)].children[child_index];
        Self::to_taffy_id(cid)
    }
}

impl<'a> TraverseTree for KeelLayoutTree<'a> {}

impl<'a> CacheTree for KeelLayoutTree<'a> {
    fn cache_get(&self, node_id: taffy::NodeId, input: &LayoutInput) -> Option<LayoutOutput> {
        self.dom.nodes[Self::to_dom_id(node_id)]
            .taffy_cache
            .get(input)
    }

    fn cache_store(
        &mut self,
        node_id: taffy::NodeId,
        input: &LayoutInput,
        layout_output: LayoutOutput,
    ) {
        self.dom.nodes[Self::to_dom_id(node_id)]
            .taffy_cache
            .store(input, layout_output);
    }

    fn cache_clear(&mut self, node_id: taffy::NodeId) {
        self.dom.nodes[Self::to_dom_id(node_id)]
            .taffy_cache
            .clear();
    }
}

impl<'a> LayoutPartialTree for KeelLayoutTree<'a> {
    type CoreContainerStyle<'b>
        = &'b taffy::Style<Atom>
    where
        Self: 'b;
    type CustomIdent = Atom;

    fn get_core_container_style(&self, node_id: taffy::NodeId) -> Self::CoreContainerStyle<'_> {
        &self.dom.nodes[Self::to_dom_id(node_id)].taffy_style
    }

    fn set_unrounded_layout(&mut self, node_id: taffy::NodeId, layout: &taffy::Layout) {
        self.dom.nodes[Self::to_dom_id(node_id)].unrounded_layout = *layout;
    }

    fn compute_child_layout(
        &mut self,
        node_id: taffy::NodeId,
        inputs: LayoutInput,
    ) -> LayoutOutput {
        compute_cached_layout(self, node_id, inputs, |tree, node_id, inputs| {
            let id = Self::to_dom_id(node_id);
            if inputs.run_mode == RunMode::PerformHiddenLayout
                || tree.dom.nodes[id].taffy_style.display == Display::None
            {
                return compute_hidden_layout(tree, node_id);
            }
            let is_text = matches!(tree.dom.nodes[id].kind, NodeKind::Text(_));
            let is_comment = matches!(tree.dom.nodes[id].kind, NodeKind::Comment(_));
            if is_comment {
                return compute_hidden_layout(tree, node_id);
            }
            if is_text || is_text_only_container(tree.dom, id) || is_input_leaf(tree.dom, id) {
                let (text, is_placeholder) = if is_text {
                    (tree.dom.nodes[id].as_text().unwrap_or("").to_string(), false)
                } else if is_input_leaf(tree.dom, id) {
                    input_display_text(tree.dom, id)
                } else {
                    (tree.dom.collect_text(id), false)
                };
                let (font_size, weight, line_height, mut color) = text_style_for_node(tree.dom, id);
                if is_placeholder {
                    color = [148, 163, 184, 200];
                }
                let is_input = is_input_leaf(tree.dom, id);
                let style = tree.dom.nodes[id].taffy_style.clone();
                return compute_leaf_layout(
                    inputs,
                    &style,
                    |_val, _basis| 0.0,
                    |known_dimensions, available_space| {
                        if text.trim().is_empty() {
                            if is_input {
                                return Size {
                                    width: known_dimensions.width.unwrap_or(180.0),
                                    height: known_dimensions.height.unwrap_or(line_height.ceil()),
                                };
                            }
                            return Size::ZERO;
                        }
                        let max_width = match (known_dimensions.width, available_space.width) {
                            (Some(w), _) => Some(w),
                            (None, AvailableSpace::Definite(w)) => Some(w.max(1.0)),
                            (None, AvailableSpace::MinContent) => Some(0.0),
                            (None, AvailableSpace::MaxContent) => None,
                        };
                        let layout = tree.text.shape_text(
                            &text,
                            font_size,
                            weight,
                            line_height,
                            color,
                            max_width,
                        );
                        let measured = Size {
                            width: known_dimensions
                                .width
                                .unwrap_or_else(|| {
                                    let w = (layout.width() + 1.0).ceil();
                                    if is_input { w.max(180.0) } else { w }
                                }),
                            height: known_dimensions
                                .height
                                .unwrap_or_else(|| layout.height().ceil().max(if is_input { line_height.ceil() } else { 0.0 })),
                        };
                        if inputs.run_mode == RunMode::PerformLayout
                            || inputs.sizing_mode == SizingMode::ContentSize
                        {
                            tree.text.layouts.insert(id, layout);
                        }
                        measured
                    },
                );
            }

            let display = tree.dom.nodes[id].taffy_style.display;
            let has_children = !tree.dom.nodes[id].children.is_empty();
            match display {
                Display::None => compute_hidden_layout(tree, node_id),
                Display::Flex => compute_flexbox_layout(tree, node_id, inputs),
                Display::Grid => compute_grid_layout(tree, node_id, inputs),
                Display::Block | Display::FlowRoot => {
                    if has_children {
                        compute_block_layout(tree, node_id, inputs, None)
                    } else {
                        let style = tree.dom.nodes[id].taffy_style.clone();
                        compute_leaf_layout(inputs, &style, |_, _| 0.0, |known, _| Size {
                            width: known.width.unwrap_or(0.0),
                            height: known.height.unwrap_or(0.0),
                        })
                    }
                }
            }
        })
    }
}

impl<'a> LayoutContainingBlock for KeelLayoutTree<'a> {
    type OofItemStyle<'b>
        = &'b taffy::Style<Atom>
    where
        Self: 'b;

    fn get_oof_item_style(&self, node_id: taffy::NodeId) -> Self::OofItemStyle<'_> {
        &self.dom.nodes[Self::to_dom_id(node_id)].taffy_style
    }

    fn clear_hoisted_children(&mut self, node_id: taffy::NodeId) {
        self.dom.nodes[Self::to_dom_id(node_id)]
            .hoisted_children
            .clear();
    }

    fn add_hoisted_children(&mut self, node_id: taffy::NodeId, hoisted: &[taffy::NodeId]) {
        self.dom.nodes[Self::to_dom_id(node_id)]
            .hoisted_children
            .extend_from_slice(hoisted);
    }
}

impl<'a> LayoutFlexboxContainer for KeelLayoutTree<'a> {
    type FlexboxContainerStyle<'b>
        = &'b taffy::Style<Atom>
    where
        Self: 'b;
    type FlexboxItemStyle<'b>
        = &'b taffy::Style<Atom>
    where
        Self: 'b;

    fn get_flexbox_container_style(
        &self,
        node_id: taffy::NodeId,
    ) -> Self::FlexboxContainerStyle<'_> {
        &self.dom.nodes[Self::to_dom_id(node_id)].taffy_style
    }

    fn get_flexbox_child_style(&self, child_node_id: taffy::NodeId) -> Self::FlexboxItemStyle<'_> {
        &self.dom.nodes[Self::to_dom_id(child_node_id)].taffy_style
    }
}

impl<'a> LayoutGridContainer for KeelLayoutTree<'a> {
    type GridContainerStyle<'b>
        = &'b taffy::Style<Atom>
    where
        Self: 'b;
    type GridItemStyle<'b>
        = &'b taffy::Style<Atom>
    where
        Self: 'b;

    fn get_grid_container_style(&self, node_id: taffy::NodeId) -> Self::GridContainerStyle<'_> {
        &self.dom.nodes[Self::to_dom_id(node_id)].taffy_style
    }

    fn get_grid_child_style(&self, child_node_id: taffy::NodeId) -> Self::GridItemStyle<'_> {
        &self.dom.nodes[Self::to_dom_id(child_node_id)].taffy_style
    }
}

impl<'a> LayoutBlockContainer for KeelLayoutTree<'a> {
    type BlockContainerStyle<'b>
        = &'b taffy::Style<Atom>
    where
        Self: 'b;
    type BlockItemStyle<'b>
        = &'b taffy::Style<Atom>
    where
        Self: 'b;

    fn get_block_container_style(&self, node_id: taffy::NodeId) -> Self::BlockContainerStyle<'_> {
        &self.dom.nodes[Self::to_dom_id(node_id)].taffy_style
    }

    fn get_block_child_style(&self, child_node_id: taffy::NodeId) -> Self::BlockItemStyle<'_> {
        &self.dom.nodes[Self::to_dom_id(child_node_id)].taffy_style
    }
}

impl<'a> RoundTree for KeelLayoutTree<'a> {
    fn get_unrounded_layout(&self, node_id: taffy::NodeId) -> taffy::Layout {
        self.dom.nodes[Self::to_dom_id(node_id)].unrounded_layout
    }

    fn set_final_layout(&mut self, node_id: taffy::NodeId, layout: &taffy::Layout) {
        self.dom.nodes[Self::to_dom_id(node_id)].final_layout = *layout;
    }

    fn is_out_of_flow(&self, node_id: taffy::NodeId) -> bool {
        let style = &self.dom.nodes[Self::to_dom_id(node_id)].taffy_style;
        style.display != Display::None
            && matches!(style.position, Position::Absolute)
    }

    fn hoisted_child_count(&self, node_id: taffy::NodeId) -> usize {
        self.dom.nodes[Self::to_dom_id(node_id)]
            .hoisted_children
            .len()
    }

    fn get_hoisted_child_id(&self, node_id: taffy::NodeId, index: usize) -> taffy::NodeId {
        self.dom.nodes[Self::to_dom_id(node_id)].hoisted_children[index]
    }
}

pub fn layout_document(dom: &mut Dom, text: &mut TextContext, width: f32, height: f32) {
    // Clear caches for clean v0 recomputation (incremental dirty cache is v1).
    for (_, node) in dom.nodes.iter_mut() {
        node.taffy_cache.clear();
        node.hoisted_children.clear();
    }
    text.clear_layouts();

    // Ensure root <html> and <body> cover at least viewport width/height so fixed overlays span full screen.
    let html_id = dom.html_id;
    dom.nodes[html_id].taffy_style.size.width = Dimension::length(width);
    dom.nodes[html_id].taffy_style.min_size.height = LengthPercentageAuto::length(height);
    let body_id = dom.body_id;
    if dom.nodes[body_id].taffy_style.min_size.height == LengthPercentageAuto::AUTO {
        dom.nodes[body_id].taffy_style.min_size.height = LengthPercentageAuto::length(height);
    }

    let root = taffy::NodeId::from(html_id);
    {
        let mut tree = KeelLayoutTree { dom, text };
        compute_root_layout(
            &mut tree,
            root,
            Size {
                width: AvailableSpace::Definite(width),
                height: AvailableSpace::Definite(height),
            },
        );
        round_layout(&mut tree, root);
    }

    compute_abs_rects(dom, html_id, 0.0, 0.0);
}

fn transform_translation(cv: &ComputedValues, width: f32, height: f32) -> (f32, f32) {
    use style::values::computed::Length;
    use style::values::generics::transform::{GenericTransformOperation, GenericTranslate};

    let mut dx = 0.0f32;
    let mut dy = 0.0f32;
    let box_style = cv.get_box();

    if let GenericTranslate::Translate(ref x, ref y, _) = box_style.translate {
        dx += x.resolve(Length::new(width)).px();
        dy += y.resolve(Length::new(height)).px();
    }

    for op in box_style.transform.0.iter() {
        match op {
            GenericTransformOperation::Translate(x, y) => {
                dx += x.resolve(Length::new(width)).px();
                dy += y.resolve(Length::new(height)).px();
            }
            GenericTransformOperation::Translate3D(x, y, _) => {
                dx += x.resolve(Length::new(width)).px();
                dy += y.resolve(Length::new(height)).px();
            }
            GenericTransformOperation::TranslateX(x) => {
                dx += x.resolve(Length::new(width)).px();
            }
            GenericTransformOperation::TranslateY(y) => {
                dy += y.resolve(Length::new(height)).px();
            }
            GenericTransformOperation::Matrix(m) => {
                dx += m.e;
                dy += m.f;
            }
            GenericTransformOperation::Matrix3D(m) => {
                dx += m.m41;
                dy += m.m42;
            }
            _ => {}
        }
    }
    (dx, dy)
}

fn compute_abs_rects(dom: &mut Dom, id: NodeId, parent_x: f32, parent_y: f32) {
    let (x, y, w, h, children) = {
        let n = &dom.nodes[id];
        if n.taffy_style.display == Display::None {
            (0.0, 0.0, 0.0, 0.0, Vec::new())
        } else {
            let l = n.final_layout;
            let (base_x, base_y, tx, ty) = if let Some(cv) = n.computed_values() {
                let is_fixed = cv.get_box().position
                    == style::properties::longhands::position::computed_value::T::Fixed;
                let (dx, dy) = transform_translation(&cv, l.size.width, l.size.height);
                if is_fixed {
                    (0.0, 0.0, dx, dy)
                } else {
                    (parent_x, parent_y, dx, dy)
                }
            } else {
                (parent_x, parent_y, 0.0, 0.0)
            };
            (
                base_x + l.location.x + tx,
                base_y + l.location.y + ty,
                l.size.width,
                l.size.height,
                n.children.clone(),
            )
        }
    };
    dom.nodes[id].abs_rect = Rect {
        x,
        y,
        width: w,
        height: h,
    };
    for c in children {
        compute_abs_rects(dom, c, x, y);
    }
}

pub fn hit_test(dom: &Dom, px: f32, py: f32) -> Option<NodeId> {
    hit_test_node(dom, dom.html_id, px, py)
}

fn hit_test_node(dom: &Dom, id: NodeId, px: f32, py: f32) -> Option<NodeId> {
    let node = dom.nodes.get(id)?;
    if node.taffy_style.display == Display::None {
        return None;
    }
    if matches!(node.kind, NodeKind::Text(_) | NodeKind::Comment(_)) {
        return None;
    }
    let (self_visible, self_pointer_enabled) = if let Some(cv) = node.computed_values() {
        let visible = cv.get_inherited_box().visibility
            == style::values::specified::box_::Visibility::Visible;
        let pe = cv.get_inherited_ui().pointer_events
            != style::values::specified::ui::PointerEvents::None;
        (visible, pe)
    } else {
        (true, true)
    };

    // Walk children in reverse stacking/paint order so top-most overlays win.
    let sorted = dom.paint_sorted_children(id);
    for &c in sorted.iter().rev() {
        if let Some(hit) = hit_test_node(dom, c, px, py) {
            return Some(hit);
        }
    }
    if self_visible && self_pointer_enabled && node.abs_rect.contains(px, py) {
        Some(id)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_style::StyleEngine;

    #[test]
    fn taffy_parley_layouts_grid_and_text_in_place() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 900.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .grid { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 12px; padding: 20px; }
            .card { padding: 16px; background: #1e293b; border-radius: 8px; }
            "#,
        );
        let grid = dom.create_element("div");
        dom.set_attribute(grid, "class", "grid");
        dom.append_child(dom.body_id, grid);

        let mut cards = Vec::new();
        for label in ["V8", "Stylo", "Taffy"] {
            let card = dom.create_element("div");
            dom.set_attribute(card, "class", "card");
            let t = dom.create_text(label);
            dom.append_child(card, t);
            dom.append_child(grid, card);
            cards.push(card);
        }

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 900.0, 600.0);

        let r0 = dom.get_bounding_client_rect(cards[0]);
        let r1 = dom.get_bounding_client_rect(cards[1]);
        let r2 = dom.get_bounding_client_rect(cards[2]);
        assert!(r0.width > 200.0 && (r0.width - r1.width).abs() < 2.0);
        assert!(r1.x > r0.x + r0.width);
        assert!(r2.x > r1.x + r1.width);
        assert!(r0.height > 32.0, "text inside card should give positive height");
        assert_eq!(hit_test(&dom, r1.x + 10.0, r1.y + 10.0), Some(cards[1]));
    }

    #[test]
    fn fixed_transform_overlay_and_pointer_events_hit_test() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            body { pointer-events: none; }
            .behind { width: 800px; height: 600px; pointer-events: auto; }
            .modal {
                position: fixed;
                left: 50%;
                top: 50%;
                transform: translate(-50%, -50%);
                width: 300px;
                height: 200px;
                z-index: 50;
                pointer-events: auto;
            }
            "#,
        );
        let behind = dom.create_element("div");
        dom.set_attribute(behind, "class", "behind");
        let modal = dom.create_element("div");
        dom.set_attribute(modal, "class", "modal");
        dom.append_child(dom.body_id, behind);
        dom.append_child(dom.body_id, modal);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let mr = dom.get_bounding_client_rect(modal);
        assert!((mr.x - 250.0).abs() < 2.0, "expected centered x~250, got {}", mr.x);
        assert!((mr.y - 200.0).abs() < 2.0, "expected centered y~200, got {}", mr.y);
        assert_eq!(hit_test(&dom, 400.0, 300.0), Some(modal));
        assert_eq!(hit_test(&dom, 20.0, 20.0), Some(behind));
    }
}
