pub mod fonts;
mod inline;
pub mod replaced;
pub mod scroll;
mod table;

use fonts::{FontBootInfo, SystemFontManager, font_face_descriptor_key, register_font_face};
pub use inline::extract_pseudo_content_text;
pub use replaced::{
    DEFAULT_REPLACED_HEIGHT, DEFAULT_REPLACED_WIDTH, is_replaced_element, parse_html_length_attr,
    parse_svg_viewbox, probe_image_src_dimensions, replaced_intrinsic_sizing,
};
use inline::{
    AtomicInlineMetric, CachedFontStyle, IfcBuildPlan, InlineSpanRange, KeelLineHeight,
    TextStyleSpec, apply_ifc_span_rects, build_ifc_plan, collect_ifc_atomic_children,
    ellipsis_string_for_node, inline_inflow_pseudo_text, is_atomic_inline_element,
    is_inline_formatting_context, is_nowrap_for_node, parley_alignment_from_computed,
    prepare_leaf_text, push_style_properties_default, push_style_properties_range,
    text_alignment_for_node, text_style_for_node, text_style_from_cv,
};
use keel_dom::{Dom, NodeId, NodeKind, Rect, char_index_to_byte_index};
pub use scroll::{hit_test_nearest_scroll_container, hit_test_scroll_container, update_scroll_sizes};
use parley::layout::BreakReason;
use parley::{
    Alignment, AlignmentOptions, FontContext, FontFamilyName, FontStyle, GenericFamily,
    Layout as ParleyLayout, LayoutContext, PositionedLayoutItem,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use style::color::ColorSpace;
use style::properties::ComputedValues;
use style::values::specified::box_::DisplayInside;
use style::values::specified::text::{TextWrapMode, WhiteSpaceCollapse};
use stylo_taffy::Atom;
use taffy::prelude::*;
use taffy::{
    CacheTree, LayoutBlockContainer, LayoutContainingBlock, LayoutFlexboxContainer,
    LayoutGridContainer, LayoutInput, LayoutOutput, LayoutPartialTree, MaybeResolve, ResolveOrZero,
    RoundTree, RunMode, SizingMode, TraversePartialTree, TraverseTree, compute_block_layout,
    compute_cached_layout, compute_flexbox_layout, compute_grid_layout, compute_hidden_layout,
    compute_leaf_layout, compute_oof_layout, compute_root_layout, round_layout,
};

pub type TextBrush = [u8; 4];

const MAX_MEASURE_CACHE_ENTRIES: usize = 2048;

#[inline]
pub(crate) fn f32_cache_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CachedFontFamily {
    Named(String),
    Generic(u8),
}

impl CachedFontFamily {
    fn from_parley(family: &FontFamilyName<'_>) -> Self {
        match family {
            FontFamilyName::Named(name) => Self::Named(name.as_ref().to_string()),
            FontFamilyName::Generic(g) => Self::Generic(*g as u8),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct StyleCacheKey {
    font_size_bits: u32,
    font_weight_bits: u32,
    font_style: CachedFontStyle,
    line_height_key: (u8, u32),
    color: [u8; 4],
    letter_spacing_bits: u32,
    underline: bool,
    strikethrough: bool,
    deco_color: [u8; 4],
    families: Vec<CachedFontFamily>,
    font_variations: Vec<(u32, u32)>,
}

impl StyleCacheKey {
    fn from_spec(spec: &TextStyleSpec) -> Self {
        Self {
            font_size_bits: f32_cache_bits(spec.font_size),
            font_weight_bits: f32_cache_bits(spec.weight),
            font_style: CachedFontStyle::from_parley(spec.font_style),
            line_height_key: spec.line_height.cache_key(),
            color: spec.color,
            letter_spacing_bits: f32_cache_bits(spec.letter_spacing),
            underline: spec.underline,
            strikethrough: spec.strikethrough,
            deco_color: spec.deco_color,
            families: spec
                .families
                .iter()
                .map(CachedFontFamily::from_parley)
                .collect(),
            font_variations: spec
                .font_variations
                .iter()
                .map(|v| (u32::from_be_bytes(v.tag.to_bytes()), f32_cache_bits(v.value)))
                .collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TextShapeKey {
    text: String,
    style: StyleCacheKey,
    font_epoch: u64,
}

impl TextShapeKey {
    fn from_spec(text: &str, spec: &TextStyleSpec, font_epoch: u64) -> Self {
        Self {
            text: text.to_string(),
            style: StyleCacheKey::from_spec(spec),
            font_epoch,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct IfcShapeKey {
    text: String,
    default_style: StyleCacheKey,
    ranges: Vec<(usize, usize, StyleCacheKey)>,
    inline_boxes: Vec<(u64, usize, u32, u32)>,
    font_epoch: u64,
}

impl IfcShapeKey {
    fn from_plan(plan: &IfcBuildPlan, font_epoch: u64) -> Self {
        Self {
            text: plan.text.clone(),
            default_style: StyleCacheKey::from_spec(&plan.default_style),
            ranges: plan
                .style_ranges
                .iter()
                .map(|(r, s)| (r.start, r.end, StyleCacheKey::from_spec(s)))
                .collect(),
            inline_boxes: plan
                .inline_boxes
                .iter()
                .map(|b| (b.id, b.index, f32_cache_bits(b.width), f32_cache_bits(b.height)))
                .collect(),
            font_epoch,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TextMeasureKey {
    shape: TextShapeKey,
    max_width_bits: Option<u32>,
}

struct CachedLayoutMeta {
    shape_key: TextShapeKey,
    spec: TextStyleSpec,
    broken_max_width_bits: Option<u32>,
    alignment: Alignment,
    untruncated_dims: (f32, f32),
    ellipsis_width_bits: Option<u32>,
    last_pass: u64,
}

struct CachedIfcMeta {
    shape_key: IfcShapeKey,
    plan: IfcBuildPlan,
    broken_max_width_bits: Option<u32>,
    alignment: Alignment,
    untruncated_dims: (f32, f32),
    ellipsis_width_bits: Option<u32>,
    last_pass: u64,
}

/// Visual metrics in viewport CSS pixels for the currently focused editable node's
/// IME caret and active Hangul/CJK preedit span.
///
/// Used both for OS candidate popup placement (`winit::Window::set_ime_cursor_area`)
/// and GPU IME overlay rendering (preedit underline + caret quad).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ImeVisualMetrics {
    pub node_id: NodeId,
    pub caret_rect: Rect,
    pub preedit_rect: Option<Rect>,
}

/// Pre-shaped list marker (`•`, `◦`, `▪`, `1.`, etc.) positioned alongside an `<li>` element.
pub struct ListMarkerLayout {
    pub layout: ParleyLayout<TextBrush>,
    pub origin_x: f32,
    pub origin_y: f32,
}

/// Laid-out CSS `::before` or `::after` pseudo-element box and optional shaped text layout.
pub struct PseudoElementLayout {
    pub rect: Rect,
    pub text_origin_x: f32,
    pub text_origin_y: f32,
    pub layout: Option<ParleyLayout<TextBrush>>,
    pub is_absolute: bool,
}

pub struct TextContext {
    pub font_cx: FontContext,
    pub layout_cx: LayoutContext<TextBrush>,
    pub layouts: HashMap<NodeId, ParleyLayout<TextBrush>>,
    pub list_markers: HashMap<NodeId, ListMarkerLayout>,
    pub pseudo_elements: HashMap<(NodeId, bool), PseudoElementLayout>,
    pub ime_metrics: Option<ImeVisualMetrics>,
    pub(crate) ifc_spans: HashMap<NodeId, Vec<InlineSpanRange>>,
    pub(crate) ifc_atomics: HashMap<NodeId, HashMap<NodeId, AtomicInlineMetric>>,
    ifc_folded_pseudos: HashMap<NodeId, Vec<(NodeId, bool)>>,
    font_manager: SystemFontManager,
    font_base_dir: Option<PathBuf>,
    font_face_generation: u64,
    loaded_font_faces: HashSet<u64>,
    layout_meta: HashMap<NodeId, CachedLayoutMeta>,
    ifc_meta: HashMap<NodeId, CachedIfcMeta>,
    measure_cache: HashMap<TextMeasureKey, (f32, f32)>,
    layout_pass: u64,
    font_epoch: u64,
    shape_count: u64,
}

impl Default for TextContext {
    fn default() -> Self {
        Self::new()
    }
}

impl TextContext {
    pub fn new() -> Self {
        let (font_cx, font_manager) = SystemFontManager::new_fast_boot();
        Self {
            font_cx,
            layout_cx: LayoutContext::new(),
            layouts: HashMap::new(),
            list_markers: HashMap::new(),
            pseudo_elements: HashMap::new(),
            ime_metrics: None,
            ifc_spans: HashMap::new(),
            ifc_atomics: HashMap::new(),
            ifc_folded_pseudos: HashMap::new(),
            font_manager,
            font_base_dir: None,
            font_face_generation: 0,
            loaded_font_faces: HashSet::new(),
            layout_meta: HashMap::new(),
            ifc_meta: HashMap::new(),
            measure_cache: HashMap::new(),
            layout_pass: 0,
            font_epoch: 0,
            shape_count: 0,
        }
    }

    /// Creates a `TextContext` using an explicit list of curated candidate font paths.
    /// Falls back to full system font scanning if none of the paths yield any fonts.
    pub fn with_curated_paths(candidate_paths: &[&Path]) -> Self {
        let (font_cx, font_manager) = SystemFontManager::from_curated_paths(candidate_paths);
        Self {
            font_cx,
            layout_cx: LayoutContext::new(),
            layouts: HashMap::new(),
            list_markers: HashMap::new(),
            pseudo_elements: HashMap::new(),
            ime_metrics: None,
            ifc_spans: HashMap::new(),
            ifc_atomics: HashMap::new(),
            ifc_folded_pseudos: HashMap::new(),
            font_manager,
            font_base_dir: None,
            font_face_generation: 0,
            loaded_font_faces: HashSet::new(),
            layout_meta: HashMap::new(),
            ifc_meta: HashMap::new(),
            measure_cache: HashMap::new(),
            layout_pass: 0,
            font_epoch: 0,
            shape_count: 0,
        }
    }

    pub fn font_boot_info(&self) -> &FontBootInfo {
        self.font_manager.boot_info()
    }

    pub fn has_system_fonts(&self) -> bool {
        self.font_manager.has_system_fonts()
    }

    pub fn is_background_font_scan_running(&self) -> bool {
        self.font_manager.is_background_scan_running()
    }

    /// Starts a non-blocking background full system font scan if not already started/loaded.
    pub fn start_background_system_font_scan(&mut self) {
        self.font_manager
            .start_background_scan(&self.font_cx.collection);
    }

    /// Non-blocking check for completion of a background full system font scan.
    /// Returns `true` if newly merged system fonts resolved previously-missing families/glyphs.
    pub fn poll_system_fonts(&mut self) -> bool {
        let invalidated = self
            .font_manager
            .poll_background_scan(&mut self.font_cx.collection);
        if invalidated {
            self.font_epoch = self.font_epoch.wrapping_add(1);
            self.measure_cache.clear();
        }
        invalidated
    }

    /// Synchronously ensures full system fonts are loaded and merged into `font_cx`.
    /// Returns `true` if cached layouts were invalidated due to newly resolved fonts.
    pub fn ensure_system_fonts_loaded(&mut self) -> bool {
        let invalidated = self
            .font_manager
            .ensure_system_fonts_loaded(&mut self.font_cx.collection);
        if invalidated {
            self.font_epoch = self.font_epoch.wrapping_add(1);
            self.measure_cache.clear();
        }
        invalidated
    }

    /// Sets the base directory used to resolve relative/root-relative `@font-face` URLs
    /// (typically the parent directory of `--css` or the bundle root).
    pub fn set_font_base_dir(&mut self, dir: impl Into<PathBuf>) {
        self.font_base_dir = Some(dir.into());
        // Force re-evaluation on next `sync_font_faces` in case earlier relative URLs failed.
        self.font_face_generation = 0;
    }

    /// Registers a single CSS `@font-face` descriptor into `font_cx` if not already loaded.
    /// Returns `true` if a new font face was registered.
    pub fn register_font_face(&mut self, descriptor: &keel_style::FontFaceDescriptor) -> bool {
        let key = font_face_descriptor_key(descriptor);
        if self.loaded_font_faces.contains(&key) {
            return false;
        }
        let registered = register_font_face(
            &mut self.font_cx.collection,
            descriptor,
            self.font_base_dir.as_deref(),
        );
        if registered {
            self.loaded_font_faces.insert(key);
            self.font_epoch = self.font_epoch.wrapping_add(1);
            self.measure_cache.clear();
        }
        registered
    }

    /// Synchronizes all effective CSS `@font-face` rules from `style` into `font_cx`.
    ///
    /// Fast-paths in O(1) when `style.stylesheet_generation()` has not changed since the
    /// last sync. Returns the number of newly registered font faces.
    pub fn sync_font_faces(&mut self, style: &mut keel_style::StyleEngine) -> usize {
        let style_gen = style.stylesheet_generation();
        if style_gen == self.font_face_generation {
            return 0;
        }
        self.font_face_generation = style_gen;
        let descriptors = style.extract_font_faces();
        let mut loaded = 0usize;
        for desc in &descriptors {
            if self.register_font_face(desc) {
                loaded += 1;
            }
        }
        loaded
    }

    /// Total number of Parley shaping invocations performed by this context (useful for profiling/tests).
    pub fn shape_count(&self) -> u64 {
        self.shape_count
    }

    /// Returns the latest computed IME caret and preedit rectangles for the focused editable node.
    #[inline]
    pub fn ime_visual_metrics(&self) -> Option<ImeVisualMetrics> {
        self.ime_metrics
    }

    /// Returns `true` when `child_id` is an atomic inline element (`inline-block`, `<input>`, etc.)
    /// positioned inside `container_id`'s Inline Formatting Context.
    #[inline]
    pub fn is_ifc_atomic_child(&self, container_id: NodeId, child_id: NodeId) -> bool {
        self.ifc_atomics
            .get(&container_id)
            .is_some_and(|m| m.contains_key(&child_id))
    }

    pub fn clear_layouts(&mut self) {
        self.layouts.clear();
        self.list_markers.clear();
        self.pseudo_elements.clear();
        self.layout_meta.clear();
        self.ifc_meta.clear();
        self.ifc_spans.clear();
        self.ifc_atomics.clear();
        self.ifc_folded_pseudos.clear();
        self.measure_cache.clear();
        self.ime_metrics = None;
    }

    fn begin_layout_pass(&mut self) {
        self.poll_system_fonts();
        self.layout_pass = self.layout_pass.wrapping_add(1);
    }

    fn end_layout_pass(&mut self) {
        let pass = self.layout_pass;
        let layouts = &mut self.layouts;
        let ifc_meta = &self.ifc_meta;
        self.layout_meta.retain(|id, meta| {
            let keep = meta.last_pass == pass;
            if !keep && !ifc_meta.get(id).is_some_and(|m| m.last_pass == pass) {
                layouts.remove(id);
            }
            keep
        });
        let layout_meta = &self.layout_meta;
        let ifc_spans = &mut self.ifc_spans;
        let ifc_atomics = &mut self.ifc_atomics;
        let ifc_folded = &mut self.ifc_folded_pseudos;
        self.ifc_meta.retain(|id, meta| {
            let keep = meta.last_pass == pass;
            if !keep {
                ifc_spans.remove(id);
                ifc_atomics.remove(id);
                ifc_folded.remove(id);
                if !layout_meta.contains_key(id) {
                    layouts.remove(id);
                }
            }
            keep
        });
    }

    fn check_families_for_lazy_scan(&mut self, families: &[FontFamilyName<'_>]) {
        if self.font_manager.has_system_fonts() {
            return;
        }
        let mut missing_names: Vec<String> = Vec::new();
        for family in families {
            match family {
                FontFamilyName::Named(name) => {
                    if self.font_cx.collection.family_id(name.as_ref()).is_some() {
                        // A higher-priority named family resolved in the curated set;
                        // lower-priority fallback names are only needed if a glyph misses
                        // (which `note_missing_glyph` handles on demand).
                        break;
                    }
                    if !fonts::is_foreign_os_system_font(name.as_ref()) {
                        missing_names.push(name.as_ref().to_string());
                    }
                }
                FontFamilyName::Generic(_) => {
                    // Curated generic families (`system-ui`, `sans-serif`, `serif`, `monospace`)
                    // are pre-bound on boot; do not trigger a full OS font scan for trailing
                    // fallback names after a resolved generic (e.g. `-apple-system, Arial`).
                    break;
                }
            }
        }
        for name in missing_names {
            self.font_manager
                .note_unresolved_family(&self.font_cx.collection, &name);
        }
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
        let default_families = [FontFamilyName::Generic(GenericFamily::SansSerif)];
        self.shape_text_with_families(
            text,
            font_size,
            font_weight,
            line_height,
            color,
            max_width,
            &default_families,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn shape_text_with_families(
        &mut self,
        text: &str,
        font_size: f32,
        font_weight: f32,
        line_height: f32,
        color: [u8; 4],
        max_width: Option<f32>,
        families: &[FontFamilyName<'_>],
    ) -> ParleyLayout<TextBrush> {
        let owned_families: Vec<FontFamilyName<'static>> = families
            .iter()
            .map(|f| match f {
                FontFamilyName::Named(n) => {
                    FontFamilyName::Named(std::borrow::Cow::Owned(n.as_ref().to_string()))
                }
                FontFamilyName::Generic(g) => FontFamilyName::Generic(*g),
            })
            .collect();
        let spec = TextStyleSpec {
            font_size,
            weight: font_weight,
            font_style: FontStyle::Normal,
            line_height: KeelLineHeight::Absolute(line_height),
            color,
            deco_color: color,
            families: owned_families,
            ..TextStyleSpec::default()
        };
        self.shape_text_with_spec(text, &spec, max_width)
    }

    pub(crate) fn shape_text_with_spec(
        &mut self,
        text: &str,
        spec: &TextStyleSpec,
        max_width: Option<f32>,
    ) -> ParleyLayout<TextBrush> {
        self.check_families_for_lazy_scan(&spec.families);

        let mut builder = self
            .layout_cx
            .ranged_builder(&mut self.font_cx, text, 1.0, true);
        push_style_properties_default(&mut builder, spec);
        let mut layout = builder.build(text);
        layout.set_alignment(Alignment::Start, AlignmentOptions::default());
        layout.break_all_lines(max_width);
        self.shape_count = self.shape_count.wrapping_add(1);

        if !self.font_manager.has_system_fonts() && layout_has_missing_glyphs(&layout) {
            self.font_manager.note_missing_glyph(&self.font_cx.collection);
        }

        layout
    }

    pub(crate) fn shape_ifc_plan(
        &mut self,
        plan: &IfcBuildPlan,
        max_width: Option<f32>,
    ) -> ParleyLayout<TextBrush> {
        self.check_families_for_lazy_scan(&plan.default_style.families);
        for (_, spec) in &plan.style_ranges {
            self.check_families_for_lazy_scan(&spec.families);
        }

        let mut builder =
            self.layout_cx
                .ranged_builder(&mut self.font_cx, &plan.text, 1.0, true);
        push_style_properties_default(&mut builder, &plan.default_style);
        for (range, spec) in &plan.style_ranges {
            push_style_properties_range(&mut builder, spec, range.clone());
        }
        for ibox in &plan.inline_boxes {
            builder.push_inline_box(ibox.clone());
        }
        let mut layout = builder.build(&plan.text);
        layout.set_alignment(Alignment::Start, AlignmentOptions::default());
        layout.break_all_lines(max_width);
        self.shape_count = self.shape_count.wrapping_add(1);

        if !self.font_manager.has_system_fonts() && layout_has_missing_glyphs(&layout) {
            self.font_manager.note_missing_glyph(&self.font_cx.collection);
        }

        layout
    }

    fn measure_or_cache_layout(
        &mut self,
        id: NodeId,
        text: &str,
        spec: &TextStyleSpec,
        max_width: Option<f32>,
        available_width: AvailableSpace,
        run_mode: RunMode,
        sizing_mode: SizingMode,
    ) -> (f32, f32) {
        let shape_key = TextShapeKey::from_spec(text, spec, self.font_epoch);
        let max_width_bits = max_width.map(f32_cache_bits);
        let store_for_render =
            run_mode == RunMode::PerformLayout || sizing_mode == SizingMode::ContentSize;

        // Fast path 1: exact match against this node's existing shaped + broken Parley layout.
        if let Some(meta) = self.layout_meta.get_mut(&id)
            && meta.shape_key == shape_key
        {
            if meta.broken_max_width_bits == max_width_bits {
                if let Some(existing) = self.layouts.get(&id) {
                    if store_for_render {
                        meta.last_pass = self.layout_pass;
                    }
                    if meta.ellipsis_width_bits.is_some() {
                        return meta.untruncated_dims;
                    }
                    return layout_measured_dims(existing, available_width);
                }
            } else if meta.ellipsis_width_bits.is_none() {
                // Same shaped text, different `max_width`: check intrinsic measure cache first
                // for sizing probes so we don't disturb the final broken layout.
                if run_mode != RunMode::PerformLayout {
                    let measure_key = TextMeasureKey {
                        shape: shape_key.clone(),
                        max_width_bits,
                    };
                    if let Some(&dims) = self.measure_cache.get(&measure_key) {
                        if store_for_render && meta.last_pass == 0 {
                            meta.last_pass = self.layout_pass;
                        }
                        return dims;
                    }
                }

                // Reuse already-shaped `ParleyLayout` and only re-run fast line breaking
                // (avoids re-running HarfRust shaping during Taffy's multi-pass probes).
                if let Some(existing) = self.layouts.get_mut(&id) {
                    existing.set_alignment(Alignment::Start, AlignmentOptions::default());
                    existing.break_all_lines(max_width);
                    let dims = layout_measured_dims(existing, available_width);
                    meta.broken_max_width_bits = max_width_bits;
                    meta.alignment = Alignment::Start;
                    meta.untruncated_dims = dims;
                    if store_for_render {
                        meta.last_pass = self.layout_pass;
                    }
                    if self.measure_cache.len() >= MAX_MEASURE_CACHE_ENTRIES {
                        self.measure_cache.clear();
                    }
                    self.measure_cache.insert(
                        TextMeasureKey {
                            shape: shape_key,
                            max_width_bits,
                        },
                        dims,
                    );
                    return dims;
                }
            }
        }

        // Fast path 2: probe-only call where we don't need to build a layout for rendering.
        if !store_for_render && self.layouts.contains_key(&id) {
            let measure_key = TextMeasureKey {
                shape: shape_key.clone(),
                max_width_bits,
            };
            if let Some(&dims) = self.measure_cache.get(&measure_key) {
                return dims;
            }
        }

        // Cache miss: shape once with Parley and store so subsequent probes in the same pass
        // only call `break_all_lines` instead of re-shaping.
        let layout = self.shape_text_with_spec(text, spec, max_width);
        let dims = layout_measured_dims(&layout, available_width);

        if self.measure_cache.len() >= MAX_MEASURE_CACHE_ENTRIES {
            self.measure_cache.clear();
        }
        self.measure_cache.insert(
            TextMeasureKey {
                shape: shape_key.clone(),
                max_width_bits,
            },
            dims,
        );

        self.ifc_meta.remove(&id);
        self.ifc_spans.remove(&id);
        self.ifc_atomics.remove(&id);
        self.ifc_folded_pseudos.remove(&id);
        self.layouts.insert(id, layout);
        self.layout_meta.insert(
            id,
            CachedLayoutMeta {
                shape_key,
                spec: spec.clone(),
                broken_max_width_bits: max_width_bits,
                alignment: Alignment::Start,
                untruncated_dims: dims,
                ellipsis_width_bits: None,
                last_pass: if store_for_render {
                    self.layout_pass
                } else {
                    0
                },
            },
        );

        dims
    }

    fn measure_or_cache_ifc_layout(
        &mut self,
        id: NodeId,
        plan: IfcBuildPlan,
        max_width: Option<f32>,
        available_width: AvailableSpace,
        run_mode: RunMode,
        sizing_mode: SizingMode,
    ) -> (f32, f32) {
        let shape_key = IfcShapeKey::from_plan(&plan, self.font_epoch);
        let max_width_bits = max_width.map(f32_cache_bits);
        let store_for_render =
            run_mode == RunMode::PerformLayout || sizing_mode == SizingMode::ContentSize;

        if let Some(meta) = self.ifc_meta.get_mut(&id)
            && meta.shape_key == shape_key
            && let Some(existing) = self.layouts.get_mut(&id)
        {
            if meta.ellipsis_width_bits.is_some() && meta.broken_max_width_bits == max_width_bits {
                if store_for_render {
                    meta.last_pass = self.layout_pass;
                    self.ifc_spans.insert(id, plan.spans);
                    self.ifc_atomics.insert(id, plan.atomics);
                    self.ifc_folded_pseudos.insert(id, plan.folded_pseudos);
                }
                return meta.untruncated_dims;
            }
            if meta.ellipsis_width_bits.is_none() {
                if meta.broken_max_width_bits != max_width_bits {
                    existing.set_alignment(Alignment::Start, AlignmentOptions::default());
                    existing.break_all_lines(max_width);
                    meta.broken_max_width_bits = max_width_bits;
                    meta.alignment = Alignment::Start;
                    meta.untruncated_dims = layout_measured_dims(existing, available_width);
                }
                if store_for_render {
                    meta.last_pass = self.layout_pass;
                    self.ifc_spans.insert(id, plan.spans);
                    self.ifc_atomics.insert(id, plan.atomics);
                    self.ifc_folded_pseudos.insert(id, plan.folded_pseudos);
                }
                return layout_measured_dims(existing, available_width);
            }
        }

        let layout = self.shape_ifc_plan(&plan, max_width);
        let dims = layout_measured_dims(&layout, available_width);

        self.layout_meta.remove(&id);
        self.layouts.insert(id, layout);
        if store_for_render {
            self.ifc_spans.insert(id, plan.spans.clone());
            self.ifc_atomics.insert(id, plan.atomics.clone());
            self.ifc_folded_pseudos
                .insert(id, plan.folded_pseudos.clone());
        }
        self.ifc_meta.insert(
            id,
            CachedIfcMeta {
                shape_key,
                plan,
                broken_max_width_bits: max_width_bits,
                alignment: Alignment::Start,
                untruncated_dims: dims,
                ellipsis_width_bits: None,
                last_pass: if store_for_render {
                    self.layout_pass
                } else {
                    0
                },
            },
        );

        dims
    }
}

/// Computes the CSS intrinsic measured `(width, height)` for a broken Parley text layout.
///
/// Per CSS Box Sizing (`fit-content(available) = min(max-content, max(min-content, available))`),
/// when text soft-wraps against a definite available width (`BreakReason::Regular` / `Emergency`),
/// the box fills up to `available` rather than shrinking to the ragged right edge of wrapped lines.
fn layout_measured_dims(
    layout: &ParleyLayout<TextBrush>,
    available_width: AvailableSpace,
) -> (f32, f32) {
    let raw_w = layout.width();
    let w = match available_width {
        AvailableSpace::Definite(avail) => {
            let soft_wrapped = layout.lines().any(|l| {
                matches!(
                    l.break_reason(),
                    BreakReason::Regular | BreakReason::Emergency
                )
            });
            if soft_wrapped {
                avail.max(raw_w)
            } else {
                raw_w
            }
        }
        _ => raw_w,
    };
    (w, layout.height())
}

fn layout_has_missing_glyphs(layout: &ParleyLayout<TextBrush>) -> bool {
    for line in layout.lines() {
        for item in line.items() {
            if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                for glyph in glyph_run.glyphs() {
                    if glyph.id == 0 {
                        return true;
                    }
                }
            }
        }
    }
    false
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

pub(crate) fn is_input_leaf(dom: &Dom, id: NodeId) -> bool {
    let Some(el) = dom.nodes.get(id).and_then(|n| n.as_element()) else {
        return false;
    };
    match el.raw_tag.as_str() {
        "textarea" => true,
        "input" => !matches!(
            el.get_attr("type")
                .map(|t| t.to_ascii_lowercase())
                .as_deref(),
            Some("checkbox" | "radio" | "hidden" | "range" | "color" | "button" | "submit" | "reset")
        ),
        _ => false,
    }
}

fn input_display_text(dom: &Dom, id: NodeId) -> (String, bool) {
    let Some(el) = dom.nodes.get(id).and_then(|n| n.as_element()) else {
        return (String::new(), false);
    };
    let (visual, preedit_range) = dom.editable_visual_text(id);
    if !visual.is_empty() || preedit_range.is_some() {
        return (visual, false);
    }
    if let Some(ph) = el.get_attr("placeholder")
        && !ph.is_empty()
    {
        return (ph.to_string(), true);
    }
    (String::new(), false)
}

fn is_text_only_container(dom: &Dom, id: NodeId) -> bool {
    let node = &dom.nodes[id];
    if !matches!(node.kind, NodeKind::Element(_))
        || node.children.is_empty()
        || replaced::is_replaced_element(dom, id)
    {
        return false;
    }
    // Never short-circuit Flex or Grid containers into `compute_leaf_layout` so
    // `justify-content: center` / `align-items: center` center text children properly.
    if matches!(node.taffy_style.display, Display::Flex | Display::Grid) {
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
    // Defer containers with in-flow inline `::before`/`::after` text to IFC so generated
    // pseudo-element text shapes inline with its own style alongside child text.
    if inline_inflow_pseudo_text(dom, id, false).is_some()
        || inline_inflow_pseudo_text(dom, id, true).is_some()
    {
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

/// Precomputes effective child lists for Flex and Grid containers per CSS Flexbox §4 / Grid §4:
/// - Whitespace-only text runs between flex/grid items are omitted (do not generate anonymous items).
/// - Contiguous runs of `NodeKind::Text` siblings (e.g. React `Choose {name}`) are coalesced
///   into a single anonymous text item represented by the first text node in the run.
fn build_flex_grid_coalescing(dom: &Dom) -> (HashMap<NodeId, Vec<NodeId>>, HashMap<NodeId, String>) {
    let mut effective_children: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
    let mut coalesced_text: HashMap<NodeId, String> = HashMap::new();

    for (id, node) in dom.nodes.iter() {
        if !matches!(node.kind, NodeKind::Element(_))
            || !matches!(node.taffy_style.display, Display::Flex | Display::Grid)
            || node.children.is_empty()
            || table::is_table_element(dom, id)
        {
            continue;
        }
        let has_any_text_or_comment = node.children.iter().any(|&c| {
            matches!(
                dom.nodes[c].kind,
                NodeKind::Text(_) | NodeKind::Comment(_)
            )
        });
        if !has_any_text_or_comment {
            continue;
        }

        let mut out: Vec<NodeId> = Vec::with_capacity(node.children.len());
        let mut pending: Option<(NodeId, String)> = None;

        let flush = |pending: &mut Option<(NodeId, String)>,
                     out: &mut Vec<NodeId>,
                     coalesced: &mut HashMap<NodeId, String>| {
            if let Some((first_id, raw)) = pending.take() {
                if !raw.trim().is_empty() {
                    out.push(first_id);
                    coalesced.insert(first_id, raw);
                }
            }
        };

        for &c in &node.children {
            match &dom.nodes[c].kind {
                NodeKind::Comment(_) => {}
                NodeKind::Text(s) => match &mut pending {
                    Some((_, buf)) => buf.push_str(s),
                    None => pending = Some((c, s.clone())),
                },
                NodeKind::Element(_) | NodeKind::Document => {
                    flush(&mut pending, &mut out, &mut coalesced_text);
                    out.push(c);
                }
            }
        }
        flush(&mut pending, &mut out, &mut coalesced_text);

        if out != node.children {
            effective_children.insert(id, out);
        }
    }

    (effective_children, coalesced_text)
}

pub(crate) struct KeelLayoutTree<'a> {
    pub(crate) dom: &'a mut Dom,
    pub(crate) text: &'a mut TextContext,
    flex_grid_children: HashMap<NodeId, Vec<NodeId>>,
    coalesced_text: HashMap<NodeId, String>,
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

    #[inline]
    fn children_slice(&self, id: NodeId) -> &[NodeId] {
        self.flex_grid_children
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&self.dom.nodes[id].children)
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
            slice: self.children_slice(id),
            idx: 0,
        }
    }

    fn child_count(&self, parent_node_id: taffy::NodeId) -> usize {
        self.children_slice(Self::to_dom_id(parent_node_id)).len()
    }

    fn get_child_id(&self, parent_node_id: taffy::NodeId, child_index: usize) -> taffy::NodeId {
        let cid = self.children_slice(Self::to_dom_id(parent_node_id))[child_index];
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

#[inline]
pub(crate) fn resolve_stylo_calc_value(val: taffy::CalcHandle, basis: f32) -> f32 {
    if val.ptr().is_null() {
        return 0.0;
    }
    stylo_taffy::convert::resolve_calc_value(val, basis)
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

    fn resolve_calc_value(&self, val: taffy::CalcHandle, basis: f32) -> f32 {
        resolve_stylo_calc_value(val, basis)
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
            if replaced::is_replaced_element(tree.dom, id) {
                return replaced::compute_replaced_layout(tree.dom, id, inputs);
            }
            if is_text || is_text_only_container(tree.dom, id) || is_input_leaf(tree.dom, id) {
                let is_input = is_input_leaf(tree.dom, id);
                let (raw_text, is_placeholder) = if is_text {
                    let s = tree
                        .coalesced_text
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| tree.dom.nodes[id].as_text().unwrap_or("").to_string());
                    (s, false)
                } else if is_input {
                    input_display_text(tree.dom, id)
                } else {
                    (tree.dom.collect_text(id), false)
                };
                let mut text_style = text_style_for_node(tree.dom, id);
                if is_placeholder {
                    text_style.color = [148, 163, 184, 200];
                }
                let text = if is_input {
                    prepare_leaf_text(&raw_text, &text_style, false)
                } else {
                    prepare_leaf_text(&raw_text, &text_style, true)
                };
                let approx_lh = text_style.line_height.approx_px(text_style.font_size);
                let style = tree.dom.nodes[id].taffy_style.clone();
                return compute_leaf_layout(
                    inputs,
                    &style,
                    resolve_stylo_calc_value,
                    |known_dimensions, available_space| {
                        let is_empty_text = text.is_empty()
                            || (text_style.white_space_collapse == WhiteSpaceCollapse::Collapse
                                && text.trim().is_empty());
                        if is_empty_text {
                            if is_input {
                                return Size {
                                    width: known_dimensions.width.unwrap_or(180.0),
                                    height: known_dimensions
                                        .height
                                        .unwrap_or(approx_lh.ceil()),
                                };
                            }
                            return Size::ZERO;
                        }
                        let nowrap = text_style.text_wrap_mode == TextWrapMode::Nowrap;
                        let max_width = if nowrap {
                            None
                        } else {
                            match (known_dimensions.width, available_space.width) {
                                (Some(w), _) => Some(w),
                                (None, AvailableSpace::Definite(w)) => Some(w.max(1.0)),
                                (None, AvailableSpace::MinContent) => Some(0.0),
                                (None, AvailableSpace::MaxContent) => None,
                            }
                        };
                        let (layout_w, layout_h) = tree.text.measure_or_cache_layout(
                            id,
                            &text,
                            &text_style,
                            max_width,
                            available_space.width,
                            inputs.run_mode,
                            inputs.sizing_mode,
                        );
                        Size {
                            width: known_dimensions.width.unwrap_or_else(|| {
                                let w = match available_space.width {
                                    AvailableSpace::Definite(avail) if layout_w <= avail => {
                                        (layout_w + 0.05).min(avail)
                                    }
                                    _ => layout_w + 0.05,
                                };
                                if is_input { w.max(180.0) } else { w }
                            }),
                            height: known_dimensions.height.unwrap_or_else(|| {
                                if is_input {
                                    layout_h.max(approx_lh)
                                } else {
                                    layout_h
                                }
                            }),
                        }
                    },
                );
            }

            if is_inline_formatting_context(tree.dom, id) {
                let atomic_ids = collect_ifc_atomic_children(tree.dom, id);
                let style = tree.dom.nodes[id].taffy_style.clone();
                let mut atomics: HashMap<NodeId, AtomicInlineMetric> =
                    HashMap::with_capacity(atomic_ids.len());

                if !atomic_ids.is_empty() {
                    let parent_basis_w = inputs.parent_size.width.unwrap_or(0.0);
                    let pad_l = style.padding.left.resolve_or_zero(Some(parent_basis_w), resolve_stylo_calc_value);
                    let pad_r = style.padding.right.resolve_or_zero(Some(parent_basis_w), resolve_stylo_calc_value);
                    let bdr_l = style.border.left.resolve_or_zero(Some(parent_basis_w), resolve_stylo_calc_value);
                    let bdr_r = style.border.right.resolve_or_zero(Some(parent_basis_w), resolve_stylo_calc_value);
                    let pad_bdr_h = pad_l + pad_r + bdr_l + bdr_r;
                    let inner_avail_w = inputs
                        .known_dimensions
                        .width
                        .or_else(|| {
                            style
                                .size
                                .width
                                .maybe_resolve(inputs.parent_size.width, resolve_stylo_calc_value)
                        })
                        .or(match inputs.available_space.width {
                            AvailableSpace::Definite(w) => Some(w),
                            _ => None,
                        })
                        .map(|w| (w - pad_bdr_h).max(0.0));
                    let child_avail_w = match inner_avail_w {
                        Some(w) => AvailableSpace::Definite(w),
                        None => inputs.available_space.width,
                    };

                    for cid in atomic_ids {
                        let cid_tid = Self::to_taffy_id(cid);
                        let c_out = tree.compute_child_layout(
                            cid_tid,
                            LayoutInput {
                                run_mode: inputs.run_mode,
                                sizing_mode: SizingMode::InherentSize,
                                axis: taffy::RequestedAxis::Both,
                                known_dimensions: Size::NONE,
                                known_dimensions_are_definite: Size {
                                    width: false,
                                    height: false,
                                },
                                parent_size: Size {
                                    width: inner_avail_w,
                                    height: inputs.parent_size.height,
                                },
                                available_space: Size {
                                    width: child_avail_w,
                                    height: inputs.available_space.height,
                                },
                                vertical_margins_are_collapsible: Line::FALSE,
                            },
                        );
                        let c_style = tree.dom.nodes[cid].taffy_style.clone();
                        let basis = inner_avail_w.unwrap_or(0.0);
                        let ml = c_style.margin.left.resolve_or_zero(Some(basis), resolve_stylo_calc_value);
                        let mr = c_style.margin.right.resolve_or_zero(Some(basis), resolve_stylo_calc_value);
                        let mt = c_style.margin.top.resolve_or_zero(Some(basis), resolve_stylo_calc_value);
                        let mb = c_style.margin.bottom.resolve_or_zero(Some(basis), resolve_stylo_calc_value);
                        if inputs.run_mode == RunMode::PerformLayout {
                            let c_pad = taffy::Rect {
                                left: c_style.padding.left.resolve_or_zero(Some(basis), resolve_stylo_calc_value),
                                right: c_style.padding.right.resolve_or_zero(Some(basis), resolve_stylo_calc_value),
                                top: c_style.padding.top.resolve_or_zero(Some(basis), resolve_stylo_calc_value),
                                bottom: c_style.padding.bottom.resolve_or_zero(Some(basis), resolve_stylo_calc_value),
                            };
                            let c_bdr = taffy::Rect {
                                left: c_style.border.left.resolve_or_zero(Some(basis), resolve_stylo_calc_value),
                                right: c_style.border.right.resolve_or_zero(Some(basis), resolve_stylo_calc_value),
                                top: c_style.border.top.resolve_or_zero(Some(basis), resolve_stylo_calc_value),
                                bottom: c_style.border.bottom.resolve_or_zero(Some(basis), resolve_stylo_calc_value),
                            };
                            tree.set_unrounded_layout(
                                cid_tid,
                                &taffy::Layout {
                                    order: 0,
                                    location: taffy::Point::ZERO,
                                    size: c_out.size,
                                    scrollable_overflow_rect: c_out.scrollable_overflow_rect,
                                    padding: c_pad,
                                    border: c_bdr,
                                    margin: taffy::Rect {
                                        left: ml,
                                        right: mr,
                                        top: mt,
                                        bottom: mb,
                                    },
                                    ..taffy::Layout::new()
                                },
                            );
                        }
                        atomics.insert(
                            cid,
                            AtomicInlineMetric {
                                width: c_out.size.width,
                                height: c_out.size.height,
                                margin_left: ml,
                                margin_right: mr,
                                margin_top: mt,
                                margin_bottom: mb,
                            },
                        );
                    }
                }

                let plan = build_ifc_plan(tree.dom, id, atomics);
                return compute_leaf_layout(
                    inputs,
                    &style,
                    resolve_stylo_calc_value,
                    |known_dimensions, available_space| {
                        if plan.text.is_empty() && plan.inline_boxes.is_empty() {
                            return Size {
                                width: known_dimensions.width.unwrap_or(0.0),
                                height: known_dimensions.height.unwrap_or(0.0),
                            };
                        }
                        let nowrap = plan.default_style.text_wrap_mode == TextWrapMode::Nowrap;
                        let max_width = if nowrap {
                            None
                        } else {
                            match (known_dimensions.width, available_space.width) {
                                (Some(w), _) => Some(w),
                                (None, AvailableSpace::Definite(w)) => Some(w.max(1.0)),
                                (None, AvailableSpace::MinContent) => Some(0.0),
                                (None, AvailableSpace::MaxContent) => None,
                            }
                        };
                        let (layout_w, layout_h) = tree.text.measure_or_cache_ifc_layout(
                            id,
                            plan.clone(),
                            max_width,
                            available_space.width,
                            inputs.run_mode,
                            inputs.sizing_mode,
                        );
                        Size {
                            width: known_dimensions.width.unwrap_or_else(|| {
                                match available_space.width {
                                    AvailableSpace::Definite(avail) if layout_w <= avail => {
                                        (layout_w + 0.05).min(avail)
                                    }
                                    _ => layout_w + 0.05,
                                }
                            }),
                            height: known_dimensions.height.unwrap_or(layout_h),
                        }
                    },
                );
            }

            let mut output = if table::is_table_element(tree.dom, id) {
                table::compute_table_layout(tree, node_id, inputs)
            } else {
                let display = tree.dom.nodes[id].taffy_style.display;
                let has_children = !tree.children_slice(id).is_empty();
                match display {
                    Display::None => compute_hidden_layout(tree, node_id),
                    Display::Flex => compute_flexbox_layout(tree, node_id, inputs),
                    Display::Grid => compute_grid_layout(tree, node_id, inputs),
                    Display::Block | Display::FlowRoot => {
                        if has_children {
                            let mut blk_out = compute_block_layout(tree, node_id, inputs, None);
                            if inputs.run_mode == RunMode::PerformLayout {
                                flow_consecutive_inline_blocks(tree, id, &mut blk_out);
                            }
                            blk_out
                        } else {
                            let style = tree.dom.nodes[id].taffy_style.clone();
                            compute_leaf_layout(
                                inputs,
                                &style,
                                resolve_stylo_calc_value,
                                |known, _| Size {
                                    width: known.width.unwrap_or(0.0),
                                    height: known.height.unwrap_or(0.0),
                                },
                            )
                        }
                    }
                }
            };

            // Lay out out-of-flow (`position: absolute` / `fixed`) descendants claimed by this
            // containing block; unclaimed candidates bubble up to ancestor containing blocks / root.
            if inputs.run_mode == RunMode::PerformLayout {
                compute_oof_layout(tree, node_id, &mut output);
            }
            output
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
        style.display != Display::None && style.position.is_out_of_flow()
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
    replaced::probe_dom_image_sizes(dom);
    // Clear Taffy caches for clean recomputation while preserving unchanged Parley text layouts.
    for (_, node) in dom.nodes.iter_mut() {
        node.taffy_cache.clear();
        node.hoisted_children.clear();
    }
    text.begin_layout_pass();

    // Ensure root <html> and <body> cover at least viewport width/height so fixed overlays span full screen.
    let html_id = dom.html_id;
    dom.nodes[html_id].taffy_style.size.width = Dimension::length(width);
    dom.nodes[html_id].taffy_style.min_size.height = LengthPercentageAuto::length(height);
    let body_id = dom.body_id;
    if dom.nodes[body_id].taffy_style.min_size.height == LengthPercentageAuto::AUTO {
        dom.nodes[body_id].taffy_style.min_size.height = LengthPercentageAuto::length(height);
    }

    let (flex_grid_children, coalesced_text) = build_flex_grid_coalescing(dom);

    let root = taffy::NodeId::from(html_id);
    {
        let mut tree = KeelLayoutTree {
            dom,
            text,
            flex_grid_children,
            coalesced_text,
        };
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

    text.end_layout_pass();
    align_final_layouts(dom, text);
    update_scroll_sizes(dom, html_id);
    let viewport_rect = Rect {
        x: 0.0,
        y: 0.0,
        width,
        height,
    };
    compute_abs_rects(dom, html_id, 0.0, 0.0, None, true, viewport_rect, viewport_rect);
    apply_ifc_span_rects(dom, text, viewport_rect);
    compute_list_markers(dom, text);
    compute_pseudo_elements(dom, text, viewport_rect);
    text.ime_metrics = dom
        .active_element
        .filter(|&id| dom.is_ime_editable(id))
        .and_then(|id| compute_ime_visual_metrics(dom, text, id));
}

fn apply_ellipsis_for_leaf(
    text: &mut TextContext,
    id: NodeId,
    inner_w: f32,
    ellipsis: &str,
) {
    let inner_w_bits = f32_cache_bits(inner_w);
    let (orig_text, spec, untrunc_w) = match text.layout_meta.get(&id) {
        Some(meta) => {
            if meta.ellipsis_width_bits == Some(inner_w_bits) {
                return;
            }
            (meta.shape_key.text.clone(), meta.spec.clone(), meta.untruncated_dims.0)
        }
        None => return,
    };

    if untrunc_w <= inner_w + 0.5 {
        if let Some(meta) = text.layout_meta.get_mut(&id) {
            if meta.ellipsis_width_bits.is_some() {
                let restored = text.shape_text_with_spec(&orig_text, &spec, None);
                text.layouts.insert(id, restored);
                if let Some(m) = text.layout_meta.get_mut(&id) {
                    m.ellipsis_width_bits = None;
                    m.alignment = Alignment::Start;
                }
            }
        }
        return;
    }

    // Only truncate the first line (nowrap single-line text; if pre has newlines, truncate before first `\n`).
    let line_src = orig_text.split('\n').next().unwrap_or(&orig_text);
    let mut boundaries: Vec<usize> = line_src.char_indices().map(|(i, _)| i).collect();
    boundaries.push(line_src.len());

    let ellipsis_only = text.shape_text_with_spec(ellipsis, &spec, None);
    let mut best_layout = ellipsis_only;
    if best_layout.width() <= inner_w + 0.25 && boundaries.len() > 1 {
        let mut lo = 0usize;
        let mut hi = boundaries.len() - 1;
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let cut = boundaries[mid];
            let mut cand = String::with_capacity(cut + ellipsis.len());
            cand.push_str(&line_src[..cut]);
            cand.push_str(ellipsis);
            let cand_layout = text.shape_text_with_spec(&cand, &spec, None);
            if cand_layout.width() <= inner_w + 0.25 {
                best_layout = cand_layout;
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
    }

    text.layouts.insert(id, best_layout);
    if let Some(meta) = text.layout_meta.get_mut(&id) {
        meta.ellipsis_width_bits = Some(inner_w_bits);
        meta.alignment = Alignment::Start;
    }
}

fn apply_ellipsis_for_ifc(
    text: &mut TextContext,
    id: NodeId,
    inner_w: f32,
    ellipsis: &str,
) {
    let inner_w_bits = f32_cache_bits(inner_w);
    let (plan, untrunc_w) = match text.ifc_meta.get(&id) {
        Some(meta) => {
            if meta.ellipsis_width_bits == Some(inner_w_bits) {
                return;
            }
            (meta.plan.clone(), meta.untruncated_dims.0)
        }
        None => return,
    };

    if untrunc_w <= inner_w + 0.5 {
        if let Some(meta) = text.ifc_meta.get_mut(&id) {
            if meta.ellipsis_width_bits.is_some() {
                let restored = text.shape_ifc_plan(&plan, None);
                text.layouts.insert(id, restored);
                if let Some(m) = text.ifc_meta.get_mut(&id) {
                    m.ellipsis_width_bits = None;
                    m.alignment = Alignment::Start;
                }
            }
        }
        return;
    }

    let mut boundaries: Vec<usize> = plan.text.char_indices().map(|(i, _)| i).collect();
    boundaries.push(plan.text.len());

    let build_truncated_plan = |cut: usize| -> IfcBuildPlan {
        let mut trunc_text = String::with_capacity(cut + ellipsis.len());
        trunc_text.push_str(&plan.text[..cut]);
        let ell_start = trunc_text.len();
        trunc_text.push_str(ellipsis);
        let ell_end = trunc_text.len();

        let mut style_ranges = Vec::with_capacity(plan.style_ranges.len() + 1);
        let mut last_style = plan.default_style.clone();
        for (r, s) in &plan.style_ranges {
            if r.start >= cut {
                break;
            }
            let end = r.end.min(cut);
            if end > r.start {
                style_ranges.push((r.start..end, s.clone()));
                last_style = s.clone();
            }
        }
        style_ranges.push((ell_start..ell_end, last_style));

        let inline_boxes = plan
            .inline_boxes
            .iter()
            .filter(|b| b.index < cut)
            .cloned()
            .collect();

        IfcBuildPlan {
            text: trunc_text,
            default_style: plan.default_style.clone(),
            style_ranges,
            inline_boxes,
            spans: plan.spans.clone(),
            atomics: plan.atomics.clone(),
            folded_pseudos: plan.folded_pseudos.clone(),
        }
    };

    let mut best_layout = text.shape_ifc_plan(&build_truncated_plan(0), None);
    if best_layout.width() <= inner_w + 0.25 && boundaries.len() > 1 {
        let mut lo = 0usize;
        let mut hi = boundaries.len() - 1;
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let cand_plan = build_truncated_plan(boundaries[mid]);
            let cand_layout = text.shape_ifc_plan(&cand_plan, None);
            if cand_layout.width() <= inner_w + 0.25 {
                best_layout = cand_layout;
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
    }

    text.layouts.insert(id, best_layout);
    if let Some(meta) = text.ifc_meta.get_mut(&id) {
        meta.ellipsis_width_bits = Some(inner_w_bits);
        meta.alignment = Alignment::Start;
    }
}

/// Applies CSS `text-overflow: ellipsis` and `text-align` to every finalized Parley text layout
/// using its node's final inner content box width (`final_layout.size.width - padding - border`).
fn align_final_layouts(dom: &Dom, text: &mut TextContext) {
    let ids: Vec<NodeId> = text.layouts.keys().copied().collect();
    for id in ids {
        let Some(node) = dom.nodes.get(id) else {
            continue;
        };
        if node.taffy_style.display == Display::None {
            continue;
        }
        let l = node.final_layout;
        let inner_w = match node.kind {
            NodeKind::Element(_) => {
                (l.size.width - l.padding.left - l.padding.right - l.border.left - l.border.right)
                    .max(0.0)
            }
            NodeKind::Text(_) => l.size.width.max(0.0),
            _ => continue,
        };
        if inner_w <= 0.0 {
            continue;
        }

        if let Some(ellipsis) = ellipsis_string_for_node(dom, id) {
            if text.layout_meta.contains_key(&id) {
                apply_ellipsis_for_leaf(text, id, inner_w, &ellipsis);
            } else if text.ifc_meta.contains_key(&id) {
                apply_ellipsis_for_ifc(text, id, inner_w, &ellipsis);
            }
        }

        let alignment = text_alignment_for_node(dom, id);
        let nowrap = is_nowrap_for_node(dom, id);
        let needs_align = !matches!(alignment, Alignment::Start | Alignment::Left);
        let Some(layout) = text.layouts.get_mut(&id) else {
            continue;
        };
        let prev_align = layout.alignment().unwrap_or(Alignment::Start);
        // Never soft-wrap `white-space: nowrap` text when applying `text-align`.
        if nowrap && inner_w < layout.width() - 0.5 {
            continue;
        }
        let align_w = if nowrap || (layout.lines().count() <= 1 && inner_w >= layout.width() - 1.0) {
            inner_w.max(layout.width() + 0.5)
        } else {
            inner_w
        };
        let align_w_bits = Some(f32_cache_bits(align_w));
        let cur_broken = text
            .layout_meta
            .get(&id)
            .map(|m| m.broken_max_width_bits)
            .or_else(|| text.ifc_meta.get(&id).map(|m| m.broken_max_width_bits))
            .unwrap_or(None);

        if needs_align || prev_align != alignment {
            if prev_align != alignment || cur_broken != align_w_bits {
                layout.set_alignment(alignment, AlignmentOptions::default());
                layout.break_all_lines(Some(align_w));
                if let Some(m) = text.layout_meta.get_mut(&id) {
                    m.broken_max_width_bits = align_w_bits;
                    m.alignment = alignment;
                }
                if let Some(m) = text.ifc_meta.get_mut(&id) {
                    m.broken_max_width_bits = align_w_bits;
                    m.alignment = alignment;
                }
            }
        }
    }
}

/// Computes the exact caret rectangle and optional active preedit underline bounding box
/// for an editable DOM node from its shaped Parley layout.
pub fn compute_ime_visual_metrics(
    dom: &Dom,
    text: &TextContext,
    id: NodeId,
) -> Option<ImeVisualMetrics> {
    let node = dom.nodes.get(id)?;
    if node.taffy_style.display == Display::None || !dom.is_ime_editable(id) {
        return None;
    }

    let style_spec = text_style_for_node(dom, id);
    let pad = node.final_layout.padding;
    let bdr = node.final_layout.border;
    let origin_x = node.abs_rect.x + pad.left + bdr.left - node.scroll_offset[0];
    let origin_y = node.abs_rect.y + pad.top + bdr.top - node.scroll_offset[1];
    let default_line_h = style_spec
        .line_height
        .approx_px(style_spec.font_size)
        .max(style_spec.font_size)
        .max(14.0);
    const CARET_WIDTH: f32 = 1.5;

    let base_text = if dom.is_form_text_control(id) {
        dom.input_value(id).to_string()
    } else {
        dom.collect_text(id)
    };
    let preedit = dom.active_preedit_for(id);
    let caret_chars = preedit
        .map(|p| p.caret_chars)
        .unwrap_or(dom.ime_caret_chars())
        .min(base_text.chars().count());
    let base_caret_byte = char_index_to_byte_index(&base_text, caret_chars);

    let (preedit_range, cursor_byte) = match preedit {
        Some(p) if !p.text.is_empty() => {
            let start = base_caret_byte;
            let end = start + p.text.len();
            let rel_cursor = p
                .cursor_bytes
                .map(|(_, c_end)| c_end.min(p.text.len()))
                .unwrap_or(p.text.len());
            (Some((start, end)), start + rel_cursor)
        }
        _ => (None, base_caret_byte),
    };

    // If the node has no text and no preedit (empty or placeholder-only), place caret at start.
    let has_editable_content = !base_text.is_empty() || preedit_range.is_some();
    let Some(layout) = text.layouts.get(&id).filter(|_| has_editable_content) else {
        return Some(ImeVisualMetrics {
            node_id: id,
            caret_rect: Rect {
                x: origin_x,
                y: origin_y,
                width: CARET_WIDTH,
                height: default_line_h,
            },
            preedit_rect: None,
        });
    };

    let mut caret_x = 0.0f32;
    let mut caret_y = 0.0f32;
    let mut caret_h = default_line_h;
    let mut caret_found = false;

    let mut pre_min_x = f32::INFINITY;
    let mut pre_max_x = f32::NEG_INFINITY;
    let mut pre_y = 0.0f32;
    let mut pre_h = default_line_h;

    for line in layout.lines() {
        let lm = line.metrics();
        let line_top = lm.block_min_coord;
        let line_h = (lm.block_max_coord - lm.block_min_coord)
            .max(lm.line_height)
            .max(style_spec.font_size);

        if !caret_found && cursor_byte == 0 {
            caret_x = lm.offset;
            caret_y = line_top;
            caret_h = line_h;
            caret_found = true;
        }

        let mut last_run_idx: Option<usize> = None;
        for item in line.items() {
            if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                let run = glyph_run.run();
                let run_idx = run.index();
                if last_run_idx == Some(run_idx) {
                    continue;
                }
                last_run_idx = Some(run_idx);
                let mut cluster_x = glyph_run.offset();
                for cluster in run.visual_clusters() {
                    let range = cluster.text_range();
                    let adv = cluster.advance();

                    if !caret_found {
                        if cursor_byte <= range.start {
                            caret_x = cluster_x;
                            caret_y = line_top;
                            caret_h = line_h;
                            caret_found = true;
                        } else if cursor_byte <= range.end {
                            caret_x = cluster_x + adv;
                            caret_y = line_top;
                            caret_h = line_h;
                            caret_found = true;
                        }
                    }

                    if let Some((ps, pe)) = preedit_range
                        && range.end > ps
                        && range.start < pe
                    {
                        pre_min_x = pre_min_x.min(cluster_x);
                        pre_max_x = pre_max_x.max(cluster_x + adv);
                        pre_y = line_top;
                        pre_h = line_h;
                    }

                    cluster_x += adv;
                }
            }
        }

        if !caret_found {
            // Track the end of the last line as fallback when cursor_byte is at end of text.
            caret_x = lm.offset + lm.advance;
            caret_y = line_top;
            caret_h = line_h;
        }
    }

    let preedit_rect = preedit_range.and_then(|_| {
        if pre_min_x.is_finite() && pre_max_x.is_finite() {
            Some(Rect {
                x: origin_x + pre_min_x,
                y: origin_y + pre_y,
                width: (pre_max_x - pre_min_x).max(2.0),
                height: pre_h,
            })
        } else {
            None
        }
    });

    Some(ImeVisualMetrics {
        node_id: id,
        caret_rect: Rect {
            x: origin_x + caret_x,
            y: origin_y + caret_y,
            width: CARET_WIDTH,
            height: caret_h,
        },
        preedit_rect,
    })
}

/// Returns `true` when `cv` specifies any 2D/3D linear transform (rotate, scale, skew, or
/// non-identity matrix) that must be applied via GPU compositor layer rather than simple layout translation.
pub fn has_non_translation_transform(cv: &ComputedValues) -> bool {
    use style::values::generics::transform::{
        GenericRotate, GenericScale, GenericTransformOperation,
    };

    let box_style = cv.get_box();
    if !matches!(box_style.rotate, GenericRotate::None) {
        return true;
    }
    if !matches!(box_style.scale, GenericScale::None) {
        return true;
    }
    for op in box_style.transform.0.iter() {
        match op {
            GenericTransformOperation::Translate(_, _)
            | GenericTransformOperation::Translate3D(_, _, _)
            | GenericTransformOperation::TranslateX(_)
            | GenericTransformOperation::TranslateY(_)
            | GenericTransformOperation::TranslateZ(_) => {}
            GenericTransformOperation::Matrix(m) => {
                if (m.a - 1.0).abs() > 1e-5
                    || m.b.abs() > 1e-5
                    || m.c.abs() > 1e-5
                    || (m.d - 1.0).abs() > 1e-5
                {
                    return true;
                }
            }
            GenericTransformOperation::Matrix3D(m) => {
                if (m.m11 - 1.0).abs() > 1e-5
                    || m.m12.abs() > 1e-5
                    || m.m21.abs() > 1e-5
                    || (m.m22 - 1.0).abs() > 1e-5
                {
                    return true;
                }
            }
            _ => return true,
        }
    }
    false
}

fn transform_translation(cv: &ComputedValues, width: f32, height: f32) -> (f32, f32) {
    use style::values::computed::Length;
    use style::values::generics::transform::{GenericTransformOperation, GenericTranslate};

    // When a non-translation linear transform (rotate/scale/skew) is present, the GPU compositor
    // layer applies the complete ordered 2D affine matrix around `transform-origin`.
    if has_non_translation_transform(cv) {
        return (0.0, 0.0);
    }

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

fn is_node_out_of_flow(dom: &Dom, id: NodeId) -> bool {
    let style = &dom.nodes[id].taffy_style;
    style.display != Display::None && style.position.is_out_of_flow()
}

/// Flows contiguous runs of 2+ consecutive in-flow atomic inline children (`inline-block`,
/// `inline-flex`, `inline-grid`, `<input>`, `<button>`) horizontally inside a mixed block
/// container (wrapping at inner width and honoring `text-align`), adjusting subsequent siblings'
/// vertical offsets and the container's height when height is auto.
fn flow_consecutive_inline_blocks(
    tree: &mut KeelLayoutTree<'_>,
    container_id: NodeId,
    output: &mut LayoutOutput,
) {
    let children = tree.dom.nodes[container_id].children.clone();
    if children.len() < 2 {
        return;
    }

    // Quick check: do we have at least 2 consecutive atomic inline elements?
    let mut consecutive = 0usize;
    let mut has_run = false;
    for &c in &children {
        match &tree.dom.nodes[c].kind {
            NodeKind::Comment(_) => {}
            NodeKind::Text(s) if s.trim().is_empty() => {}
            NodeKind::Element(_) if tree.dom.nodes[c].taffy_style.display == Display::None => {}
            NodeKind::Element(_) if tree.dom.nodes[c].taffy_style.position.is_out_of_flow() => {}
            NodeKind::Element(_) if is_atomic_inline_element(tree.dom, c) => {
                consecutive += 1;
                if consecutive >= 2 {
                    has_run = true;
                    break;
                }
            }
            _ => consecutive = 0,
        }
    }
    if !has_run {
        return;
    }

    let c_style = tree.dom.nodes[container_id].taffy_style.clone();
    let outer_w = output.size.width;
    let pad_l = c_style.padding.left.resolve_or_zero(Some(outer_w), resolve_stylo_calc_value);
    let pad_r = c_style.padding.right.resolve_or_zero(Some(outer_w), resolve_stylo_calc_value);
    let bdr_l = c_style.border.left.resolve_or_zero(Some(outer_w), resolve_stylo_calc_value);
    let bdr_r = c_style.border.right.resolve_or_zero(Some(outer_w), resolve_stylo_calc_value);
    let content_left = pad_l + bdr_l;
    let inner_w = (outer_w - pad_l - pad_r - bdr_l - bdr_r).max(0.0);
    let align = text_alignment_for_node(tree.dom, container_id);

    let mut total_delta_y = 0.0f32;
    let mut i = 0usize;
    while i < children.len() {
        let cid = children[i];
        if !is_atomic_inline_element(tree.dom, cid) {
            if total_delta_y.abs() > 1e-4
                && tree.dom.nodes[cid].taffy_style.display != Display::None
                && !tree.dom.nodes[cid].taffy_style.position.is_out_of_flow()
            {
                tree.dom.nodes[cid].unrounded_layout.location.y += total_delta_y;
            }
            i += 1;
            continue;
        }

        // Gather contiguous run of atomic inline elements (skipping empty text/comments/display:none).
        let mut run = vec![cid];
        let mut j = i + 1;
        while j < children.len() {
            let nc = children[j];
            match &tree.dom.nodes[nc].kind {
                NodeKind::Comment(_) => j += 1,
                NodeKind::Text(s) if s.trim().is_empty() => j += 1,
                NodeKind::Element(_)
                    if tree.dom.nodes[nc].taffy_style.display == Display::None =>
                {
                    j += 1;
                }
                NodeKind::Element(_) if is_atomic_inline_element(tree.dom, nc) => {
                    run.push(nc);
                    j += 1;
                }
                _ => break,
            }
        }

        if run.len() >= 2 {
            let first_l = tree.dom.nodes[run[0]].unrounded_layout;
            let last_l = tree.dom.nodes[*run.last().unwrap()].unrounded_layout;
            let run_start_y = first_l.location.y - first_l.margin.top + total_delta_y;
            let old_end_y = last_l.location.y + last_l.size.height + last_l.margin.bottom + total_delta_y;

            // Break run into horizontal lines fitting within `inner_w`.
            let mut lines: Vec<(Vec<(NodeId, f32, f32, f32, f32)>, f32, f32)> = Vec::new();
            let mut cur_line: Vec<(NodeId, f32, f32, f32, f32)> = Vec::new();
            let mut cur_x = 0.0f32;
            let mut cur_h = 0.0f32;

            for &item_id in &run {
                let il = tree.dom.nodes[item_id].unrounded_layout;
                let item_w = il.margin.left + il.size.width + il.margin.right;
                let item_h = il.margin.top + il.size.height + il.margin.bottom;
                if !cur_line.is_empty() && inner_w > 0.0 && cur_x + item_w > inner_w + 0.5 {
                    lines.push((std::mem::take(&mut cur_line), cur_x, cur_h));
                    cur_x = 0.0;
                    cur_h = 0.0;
                }
                cur_line.push((item_id, cur_x, il.margin.left, il.margin.top, item_h));
                cur_x += item_w;
                cur_h = cur_h.max(item_h);
            }
            if !cur_line.is_empty() {
                lines.push((cur_line, cur_x, cur_h));
            }

            let mut line_y = run_start_y;
            for (items, line_w, line_h) in lines {
                let align_x = match align {
                    Alignment::Center => ((inner_w - line_w) * 0.5).max(0.0),
                    Alignment::End | Alignment::Right => (inner_w - line_w).max(0.0),
                    _ => 0.0,
                };
                for (item_id, rel_x, ml, mt, _item_h) in items {
                    tree.dom.nodes[item_id].unrounded_layout.location = taffy::Point {
                        x: content_left + align_x + rel_x + ml,
                        y: line_y + mt,
                    };
                }
                line_y += line_h;
            }
            total_delta_y += line_y - old_end_y;
        } else if total_delta_y.abs() > 1e-4 {
            tree.dom.nodes[cid].unrounded_layout.location.y += total_delta_y;
        }

        i = j;
    }

    if total_delta_y.abs() > 1e-4 && c_style.size.height.is_auto() {
        output.size.height = (output.size.height + total_delta_y).max(0.0);
    }
}

pub(crate) fn compute_abs_rects(
    dom: &mut Dom,
    id: NodeId,
    parent_x: f32,
    parent_y: f32,
    active_clip: Option<Rect>,
    parent_is_root: bool,
    scroll_viewport: Rect,
    containing_block: Rect,
) {
    let (
        x,
        y,
        w,
        h,
        scroll_off,
        is_viewport_fixed,
        clips_children,
        is_scroll,
        pad,
        bdr,
        scroll_size,
        client_size,
        children,
        hoisted,
    ) = {
        let n = &dom.nodes[id];
        if n.taffy_style.display == Display::None {
            (
                0.0,
                0.0,
                0.0,
                0.0,
                [0.0, 0.0],
                false,
                false,
                false,
                taffy::Rect::zero(),
                taffy::Rect::zero(),
                [0.0, 0.0],
                [0.0, 0.0],
                Vec::new(),
                Vec::new(),
            )
        } else {
            let l = n.final_layout;
            let (base_x, base_y, tx, ty, is_viewport_fixed, is_sticky) =
                if let Some(cv) = n.computed_values() {
                    let pos_kind = cv.get_box().position;
                    let fixed = pos_kind
                        == style::properties::longhands::position::computed_value::T::Fixed;
                    let sticky = pos_kind
                        == style::properties::longhands::position::computed_value::T::Sticky;
                    let (dx, dy) = transform_translation(&cv, l.size.width, l.size.height);
                    if fixed && parent_is_root {
                        (0.0, 0.0, dx, dy, true, false)
                    } else {
                        (parent_x, parent_y, dx, dy, false, sticky)
                    }
                } else {
                    (parent_x, parent_y, 0.0, 0.0, false, false)
                };

            let mut flow_x = base_x + l.location.x;
            let mut flow_y = base_y + l.location.y;

            if is_sticky && let Some(cv) = n.computed_values() {
                use style::values::computed::Length;
                use style::values::generics::position::GenericInset;
                let pos = cv.get_position();
                let resolve_v = |inset: &style::values::computed::Inset| -> Option<f32> {
                    match inset {
                        GenericInset::LengthPercentage(lp) => {
                            Some(lp.resolve(Length::new(scroll_viewport.height)).px())
                        }
                        _ => None,
                    }
                };
                let resolve_h = |inset: &style::values::computed::Inset| -> Option<f32> {
                    match inset {
                        GenericInset::LengthPercentage(lp) => {
                            Some(lp.resolve(Length::new(scroll_viewport.width)).px())
                        }
                        _ => None,
                    }
                };

                if let Some(t) = resolve_v(&pos.top) {
                    let min_y = scroll_viewport.y + t;
                    let max_y = (containing_block.y + containing_block.height - l.size.height)
                        .max(flow_y);
                    if min_y > flow_y {
                        flow_y = min_y.min(max_y);
                    }
                } else if let Some(b) = resolve_v(&pos.bottom) {
                    let max_y = scroll_viewport.y + scroll_viewport.height - b - l.size.height;
                    let min_y = containing_block.y.min(flow_y);
                    if max_y < flow_y {
                        flow_y = max_y.max(min_y);
                    }
                }

                if let Some(left) = resolve_h(&pos.left) {
                    let min_x = scroll_viewport.x + left;
                    let max_x = (containing_block.x + containing_block.width - l.size.width)
                        .max(flow_x);
                    if min_x > flow_x {
                        flow_x = min_x.min(max_x);
                    }
                } else if let Some(right) = resolve_h(&pos.right) {
                    let max_x = scroll_viewport.x + scroll_viewport.width - right - l.size.width;
                    let min_x = containing_block.x.min(flow_x);
                    if max_x < flow_x {
                        flow_x = max_x.max(min_x);
                    }
                }
            }

            (
                flow_x + tx,
                flow_y + ty,
                l.size.width,
                l.size.height,
                n.scroll_offset,
                is_viewport_fixed,
                n.is_overflow_clipped(),
                dom.is_scroll_container(id),
                l.padding,
                l.border,
                n.scroll_size,
                n.client_size(),
                n.children.clone(),
                n.hoisted_children
                    .iter()
                    .map(|&tid| usize::from(tid))
                    .collect::<Vec<_>>(),
            )
        }
    };

    let own_rect = Rect {
        x,
        y,
        width: w,
        height: h,
    };
    let node_clip = if is_viewport_fixed { None } else { active_clip };
    {
        let node = &mut dom.nodes[id];
        node.abs_rect = own_rect;
        node.clip_rect = node_clip;
    }

    if replaced::is_replaced_element(dom, id) {
        return;
    }

    let own_pad_box = dom.nodes[id].padding_box_rect();
    let child_clip = if clips_children {
        Some(match node_clip {
            Some(anc) => anc.intersect(own_pad_box),
            None => own_pad_box,
        })
    } else {
        node_clip
    };

    let is_root = id == dom.html_id;
    let next_scroll_viewport = if is_root {
        scroll_viewport
    } else if is_scroll {
        own_pad_box
    } else {
        scroll_viewport
    };

    let content_w = (w - bdr.left - bdr.right - pad.left - pad.right).max(0.0);
    let content_h = (h - bdr.top - bdr.bottom - pad.top - pad.bottom).max(0.0);
    let cb_w = if is_scroll || is_root {
        scroll_size[0].max(client_size[0]).max(content_w)
    } else {
        content_w
    };
    let cb_h = if is_scroll || is_root {
        scroll_size[1].max(client_size[1]).max(content_h)
    } else {
        content_h
    };
    let child_cb = Rect {
        x: x + bdr.left + pad.left - scroll_off[0],
        y: y + bdr.top + pad.top - scroll_off[1],
        width: cb_w,
        height: cb_h,
    };

    let child_origin_x = x - scroll_off[0];
    let child_origin_y = y - scroll_off[1];

    // Visit in-flow children relative to their DOM parent; out-of-flow (absolute/fixed)
    // children are visited below via their claiming containing block's `hoisted_children`.
    for c in children {
        if !is_node_out_of_flow(dom, c) {
            compute_abs_rects(
                dom,
                c,
                child_origin_x,
                child_origin_y,
                child_clip,
                is_root,
                next_scroll_viewport,
                child_cb,
            );
        }
    }
    for h_id in hoisted {
        compute_abs_rects(
            dom,
            h_id,
            child_origin_x,
            child_origin_y,
            child_clip,
            is_root,
            next_scroll_viewport,
            child_cb,
        );
    }
}

fn to_alpha_marker(mut n: i32, upper: bool) -> String {
    if n <= 0 {
        return n.to_string();
    }
    let base = if upper { b'A' } else { b'a' };
    let mut chars = Vec::new();
    while n > 0 {
        n -= 1;
        chars.push((base + (n % 26) as u8) as char);
        n /= 26;
    }
    chars.reverse();
    chars.into_iter().collect()
}

fn to_roman_marker(mut n: i32, upper: bool) -> String {
    if !(1..=3999).contains(&n) {
        return n.to_string();
    }
    const TABLE: &[(i32, &str)] = &[
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut out = String::new();
    for &(val, sym) in TABLE {
        while n >= val {
            out.push_str(sym);
            n -= val;
        }
    }
    if upper {
        out.to_ascii_uppercase()
    } else {
        out
    }
}

fn list_marker_text(cv: &ComputedValues, item_index: i32) -> Option<String> {
    use style::counter_style::CounterStyle;
    match &cv.get_list().list_style_type.0 {
        CounterStyle::None => None,
        CounterStyle::String(s) => Some(s.as_ref().to_string()),
        CounterStyle::Name(ident) => match ident.0.as_ref() {
            "disc" => Some("\u{2022}".to_string()),
            "circle" => Some("\u{25E6}".to_string()),
            "square" => Some("\u{25AA}".to_string()),
            "decimal" => Some(format!("{item_index}.")),
            "decimal-leading-zero" => Some(format!("{item_index:02}.")),
            "lower-alpha" | "lower-latin" => Some(format!("{}.", to_alpha_marker(item_index, false))),
            "upper-alpha" | "upper-latin" => Some(format!("{}.", to_alpha_marker(item_index, true))),
            "lower-roman" => Some(format!("{}.", to_roman_marker(item_index, false))),
            "upper-roman" => Some(format!("{}.", to_roman_marker(item_index, true))),
            _ => Some("\u{2022}".to_string()),
        },
        CounterStyle::Symbols { .. } => Some("\u{2022}".to_string()),
    }
}

/// Computes pre-shaped list markers (`•`, `◦`, `▪`, `1.`, `2.`, ...) for visible `<li>` /
/// `display: list-item` elements whose `list-style-type` is not `none`.
fn compute_list_markers(dom: &Dom, text: &mut TextContext) {
    text.list_markers.clear();

    fn walk(dom: &Dom, id: NodeId, text: &mut TextContext) {
        let Some(node) = dom.nodes.get(id) else {
            return;
        };
        if node.taffy_style.display == Display::None {
            return;
        }
        let start_index = node
            .as_element()
            .filter(|el| el.raw_tag == "ol")
            .and_then(|el| el.get_attr("start"))
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(1);
        let mut next_index = start_index;

        for &cid in &node.children {
            let Some(cn) = dom.nodes.get(cid) else {
                continue;
            };
            if cn.taffy_style.display == Display::None {
                continue;
            }
            if let Some(el) = cn.as_element()
                && let Some(cv) = cn.computed_values()
            {
                let disp = cv.get_box().display;
                let is_li = disp.is_list_item()
                    || (el.raw_tag == "li"
                        && disp.outside()
                            == style::values::specified::box_::DisplayOutside::Block
                        && matches!(disp.inside(), DisplayInside::Flow | DisplayInside::FlowRoot));
                if is_li {
                    if let Some(explicit) = el
                        .get_attr("value")
                        .and_then(|s| s.trim().parse::<i32>().ok())
                    {
                        next_index = explicit;
                    }
                    let idx = next_index;
                    next_index += 1;

                    if let Some(marker_str) = list_marker_text(&cv, idx)
                        && !marker_str.is_empty()
                    {
                        let spec = text_style_from_cv(&cv);
                        let marker_layout = text.shape_text_with_spec(&marker_str, &spec, None);
                        let r = cn.abs_rect;
                        let pad = cn.final_layout.padding;
                        let bdr = cn.final_layout.border;
                        let gap = (spec.font_size * 0.45).max(5.0);
                        let origin_x = r.x - marker_layout.width() - gap;
                        let origin_y = r.y + pad.top + bdr.top;
                        text.list_markers.insert(
                            cid,
                            ListMarkerLayout {
                                layout: marker_layout,
                                origin_x,
                                origin_y,
                            },
                        );
                    }
                }
            }
            walk(dom, cid, text);
        }
    }

    walk(dom, dom.body_id, text);
}

/// Computes layout rectangles and shaped text for CSS `::before` and `::after` pseudo-elements
/// that were not already folded inline into an IFC text run (covering `position: absolute`/`fixed`,
/// flex/block containers, and decorative `content: ""` pseudo-elements).
fn compute_pseudo_elements(dom: &Dom, text: &mut TextContext, viewport_rect: Rect) {
    text.pseudo_elements.clear();

    let mut folded: HashSet<(NodeId, bool)> = HashSet::new();
    for entries in text.ifc_folded_pseudos.values() {
        for &pair in entries {
            folded.insert(pair);
        }
    }

    fn nearest_positioned_cb(dom: &Dom, id: NodeId, viewport_rect: Rect) -> Rect {
        let mut cur = Some(id);
        while let Some(nid) = cur {
            if let Some(node) = dom.nodes.get(nid)
                && let Some(cv) = node.computed_values()
            {
                if cv.get_box().position
                    != style::properties::longhands::position::computed_value::T::Static
                {
                    return node.abs_rect;
                }
            }
            cur = dom.nodes.get(nid).and_then(|n| n.parent);
        }
        viewport_rect
    }

    fn walk(
        dom: &Dom,
        id: NodeId,
        text: &mut TextContext,
        folded: &HashSet<(NodeId, bool)>,
        viewport_rect: Rect,
    ) {
        let Some(node) = dom.nodes.get(id) else {
            return;
        };
        if node.taffy_style.display == Display::None {
            return;
        }
        if matches!(node.kind, NodeKind::Element(_)) {
            for (is_after, pseudo) in [
                (false, style::selector_parser::PseudoElement::Before),
                (true, style::selector_parser::PseudoElement::After),
            ] {
                if folded.contains(&(id, is_after)) {
                    continue;
                }
                let Some(pcv) = node.pseudo_computed_values(&pseudo) else {
                    continue;
                };
                let Some(raw_text) = extract_pseudo_content_text(&pcv) else {
                    continue;
                };

                let box_s = pcv.get_box();
                let pos_kind = box_s.position;
                let is_fixed = pos_kind
                    == style::properties::longhands::position::computed_value::T::Fixed;
                let is_abs = pos_kind
                    == style::properties::longhands::position::computed_value::T::Absolute;
                let is_oof = is_abs || is_fixed;

                let r = node.abs_rect;
                let parent_pad = node.final_layout.padding;
                let parent_bdr = node.final_layout.border;
                let content_box = Rect {
                    x: r.x + parent_bdr.left + parent_pad.left - node.scroll_offset[0],
                    y: r.y + parent_bdr.top + parent_pad.top - node.scroll_offset[1],
                    width: (r.width
                        - parent_bdr.left
                        - parent_bdr.right
                        - parent_pad.left
                        - parent_pad.right)
                        .max(0.0),
                    height: (r.height
                        - parent_bdr.top
                        - parent_bdr.bottom
                        - parent_pad.top
                        - parent_pad.bottom)
                        .max(0.0),
                };

                let cb = if is_fixed {
                    viewport_rect
                } else if is_abs {
                    nearest_positioned_cb(dom, id, viewport_rect)
                } else {
                    content_box
                };

                let p_taffy = stylo_taffy::to_taffy_style(&pcv);
                let pad_l = p_taffy
                    .padding
                    .left
                    .resolve_or_zero(Some(cb.width), resolve_stylo_calc_value);
                let pad_r = p_taffy
                    .padding
                    .right
                    .resolve_or_zero(Some(cb.width), resolve_stylo_calc_value);
                let pad_t = p_taffy
                    .padding
                    .top
                    .resolve_or_zero(Some(cb.width), resolve_stylo_calc_value);
                let pad_b = p_taffy
                    .padding
                    .bottom
                    .resolve_or_zero(Some(cb.width), resolve_stylo_calc_value);
                let bdr_l = p_taffy
                    .border
                    .left
                    .resolve_or_zero(Some(cb.width), resolve_stylo_calc_value);
                let bdr_r = p_taffy
                    .border
                    .right
                    .resolve_or_zero(Some(cb.width), resolve_stylo_calc_value);
                let bdr_t = p_taffy
                    .border
                    .top
                    .resolve_or_zero(Some(cb.width), resolve_stylo_calc_value);
                let bdr_b = p_taffy
                    .border
                    .bottom
                    .resolve_or_zero(Some(cb.width), resolve_stylo_calc_value);
                let pad_bdr_h = pad_l + pad_r + bdr_l + bdr_r;
                let pad_bdr_v = pad_t + pad_b + bdr_t + bdr_b;

                let explicit_w = p_taffy
                    .size
                    .width
                    .maybe_resolve(Some(cb.width), resolve_stylo_calc_value);
                let explicit_h = p_taffy
                    .size
                    .height
                    .maybe_resolve(Some(cb.height), resolve_stylo_calc_value);
                let ins_l = p_taffy
                    .inset
                    .left
                    .maybe_resolve(Some(cb.width), resolve_stylo_calc_value);
                let ins_r = p_taffy
                    .inset
                    .right
                    .maybe_resolve(Some(cb.width), resolve_stylo_calc_value);
                let ins_t = p_taffy
                    .inset
                    .top
                    .maybe_resolve(Some(cb.height), resolve_stylo_calc_value);
                let ins_b = p_taffy
                    .inset
                    .bottom
                    .maybe_resolve(Some(cb.height), resolve_stylo_calc_value);

                let is_border_box = p_taffy.box_sizing == taffy::BoxSizing::BorderBox;
                let resolved_explicit_w = explicit_w.map(|w| {
                    if is_border_box {
                        w.max(pad_bdr_h)
                    } else {
                        w + pad_bdr_h
                    }
                });
                let resolved_explicit_h = explicit_h.map(|h| {
                    if is_border_box {
                        h.max(pad_bdr_v)
                    } else {
                        h + pad_bdr_v
                    }
                });

                let spec = text_style_from_cv(&pcv);
                let prepared = prepare_leaf_text(&raw_text, &spec, true);
                let nowrap = spec.text_wrap_mode == TextWrapMode::Nowrap;

                let max_text_w = if nowrap {
                    None
                } else {
                    resolved_explicit_w
                        .or_else(|| match (is_oof, ins_l, ins_r) {
                            (true, Some(l), Some(ri)) => Some((cb.width - l - ri).max(0.0)),
                            _ => None,
                        })
                        .map(|w| (w - pad_bdr_h).max(1.0))
                };

                let mut shaped = if !prepared.is_empty() {
                    Some(text.shape_text_with_spec(&prepared, &spec, max_text_w))
                } else {
                    None
                };

                let text_w = shaped.as_ref().map(|l| l.width()).unwrap_or(0.0);
                let text_h = shaped.as_ref().map(|l| l.height()).unwrap_or(0.0);

                let pw = resolved_explicit_w.unwrap_or_else(|| {
                    if is_oof {
                        if let (Some(l), Some(ri)) = (ins_l, ins_r) {
                            (cb.width - l - ri).max(0.0)
                        } else {
                            text_w + pad_bdr_h
                        }
                    } else if box_s.display.outside()
                        == style::values::specified::box_::DisplayOutside::Block
                        && node.taffy_style.display != Display::Flex
                    {
                        cb.width.max(text_w + pad_bdr_h)
                    } else {
                        text_w + pad_bdr_h
                    }
                });

                let ph = resolved_explicit_h.unwrap_or_else(|| {
                    if is_oof {
                        if let (Some(t), Some(b)) = (ins_t, ins_b) {
                            (cb.height - t - b).max(0.0)
                        } else {
                            text_h + pad_bdr_v
                        }
                    } else {
                        text_h + pad_bdr_v
                    }
                });

                // Apply `text-align` to the pseudo-element's text layout within its inner width.
                let inner_pw = (pw - pad_bdr_h).max(0.0);
                let align = parley_alignment_from_computed(&pcv);
                if let Some(ref mut layout) = shaped
                    && inner_pw > 0.0
                    && !matches!(align, Alignment::Start | Alignment::Left)
                    && !(nowrap && inner_pw < layout.width() - 0.5)
                {
                    let align_w = inner_pw.max(layout.width() + 0.5);
                    layout.set_alignment(align, AlignmentOptions::default());
                    layout.break_all_lines(Some(align_w));
                }

                let (mut px, mut py) = if is_oof {
                    let x = if let Some(l) = ins_l {
                        cb.x + l
                    } else if let Some(ri) = ins_r {
                        cb.x + cb.width - ri - pw
                    } else {
                        cb.x
                    };
                    let y = if let Some(t) = ins_t {
                        cb.y + t
                    } else if let Some(b) = ins_b {
                        cb.y + cb.height - b - ph
                    } else {
                        cb.y
                    };
                    (x, y)
                } else if node.taffy_style.display == Display::Flex {
                    let jc = node.taffy_style.justify_content.keyword;
                    let ai = node.taffy_style.align_items.keyword;
                    let is_col = matches!(
                        node.taffy_style.flex_direction,
                        FlexDirection::Column | FlexDirection::ColumnReverse
                    );
                    let x = if !is_col {
                        match jc {
                            taffy::AlignContentKeyword::Center => cb.x + (cb.width - pw) * 0.5,
                            taffy::AlignContentKeyword::End
                            | taffy::AlignContentKeyword::FlexEnd => cb.x + cb.width - pw,
                            _ => cb.x,
                        }
                    } else {
                        match ai {
                            taffy::AlignItemsKeyword::Center => cb.x + (cb.width - pw) * 0.5,
                            taffy::AlignItemsKeyword::End | taffy::AlignItemsKeyword::FlexEnd => {
                                cb.x + cb.width - pw
                            }
                            _ => cb.x,
                        }
                    };
                    let y = if !is_col {
                        match ai {
                            taffy::AlignItemsKeyword::Center => cb.y + (cb.height - ph) * 0.5,
                            taffy::AlignItemsKeyword::End | taffy::AlignItemsKeyword::FlexEnd => {
                                cb.y + cb.height - ph
                            }
                            _ => cb.y,
                        }
                    } else {
                        match jc {
                            taffy::AlignContentKeyword::Center => cb.y + (cb.height - ph) * 0.5,
                            taffy::AlignContentKeyword::End
                            | taffy::AlignContentKeyword::FlexEnd => cb.y + cb.height - ph,
                            _ => cb.y,
                        }
                    };
                    (x, y)
                } else {
                    let parent_align = text_alignment_for_node(dom, id);
                    let x = match parent_align {
                        Alignment::Center => cb.x + ((cb.width - pw) * 0.5).max(0.0),
                        Alignment::End | Alignment::Right => cb.x + (cb.width - pw).max(0.0),
                        _ => cb.x,
                    };
                    let y = if is_after {
                        cb.y + (cb.height - ph).max(0.0)
                    } else {
                        cb.y
                    };
                    (x, y)
                };

                let (tx, ty) = transform_translation(&pcv, pw, ph);
                px += tx;
                py += ty;

                text.pseudo_elements.insert(
                    (id, is_after),
                    PseudoElementLayout {
                        rect: Rect {
                            x: px,
                            y: py,
                            width: pw,
                            height: ph,
                        },
                        text_origin_x: px + bdr_l + pad_l,
                        text_origin_y: py + bdr_t + pad_t,
                        layout: shaped,
                        is_absolute: is_oof,
                    },
                );
            }
        }

        for &cid in &node.children {
            walk(dom, cid, text, folded, viewport_rect);
        }
    }

    walk(dom, dom.body_id, text, &folded, viewport_rect);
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

    // Cull descendants outside a clipping ancestor's bounds (`overflow != visible`).
    let clips = node.is_overflow_clipped();
    let allow_children = !clips || node.abs_rect.contains(px, py);
    if allow_children {
        // Walk children in reverse stacking/paint order so top-most overlays win.
        let sorted = dom.paint_sorted_children(id);
        for &c in sorted.iter().rev() {
            if let Some(hit) = hit_test_node(dom, c, px, py) {
                return Some(hit);
            }
        }
    }

    let within_clip = node.clip_rect.is_none_or(|clip| clip.contains(px, py));
    if self_visible && self_pointer_enabled && within_clip && node.abs_rect.contains(px, py) {
        Some(id)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_style::StyleEngine;
    use std::time::Instant;

    fn collect_glyph_ids(layout: &ParleyLayout<TextBrush>) -> Vec<u32> {
        let mut ids = Vec::new();
        for line in layout.lines() {
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                    for glyph in glyph_run.glyphs() {
                        ids.push(glyph.id);
                    }
                }
            }
        }
        ids
    }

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
        assert!(
            (mr.x - 250.0).abs() < 2.0,
            "expected centered x~250, got {}",
            mr.x
        );
        assert!(
            (mr.y - 200.0).abs() < 2.0,
            "expected centered y~200, got {}",
            mr.y
        );
        assert_eq!(hit_test(&dom, 400.0, 300.0), Some(modal));
        assert_eq!(hit_test(&dom, 20.0, 20.0), Some(behind));
    }

    #[test]
    fn fast_boot_skips_eager_system_scan_and_resolves_generics() {
        let t0 = Instant::now();
        let mut text_ctx = TextContext::new();
        let boot_ms = t0.elapsed().as_secs_f64() * 1000.0;

        assert!(
            !text_ctx.font_boot_info().loaded_paths.is_empty(),
            "curated OS font paths should load on desktop"
        );
        assert!(
            !text_ctx.has_system_fonts(),
            "fast boot should not eagerly scan full system fonts"
        );
        // Generous ceiling for debug/CI variance; release is typically <3ms.
        assert!(
            boot_ms < 250.0,
            "fast boot TextContext::new() took unexpectedly long: {boot_ms:.2}ms"
        );

        for generic in [
            GenericFamily::SansSerif,
            GenericFamily::SystemUi,
            GenericFamily::Monospace,
            GenericFamily::Serif,
        ] {
            let count = text_ctx.font_cx.collection.generic_families(generic).count();
            assert!(
                count > 0,
                "generic family {generic:?} should have at least one curated font"
            );
        }

        // Verify monospace and serif actually resolve to distinct font metrics/faces.
        let mono_layout = text_ctx.shape_text_with_families(
            "iiiiMMMM",
            16.0,
            400.0,
            22.0,
            [255, 255, 255, 255],
            None,
            &[FontFamilyName::Generic(GenericFamily::Monospace)],
        );
        let sans_layout = text_ctx.shape_text_with_families(
            "iiiiMMMM",
            16.0,
            400.0,
            22.0,
            [255, 255, 255, 255],
            None,
            &[FontFamilyName::Generic(GenericFamily::SansSerif)],
        );
        assert!(mono_layout.width() > 0.0 && sans_layout.width() > 0.0);
        // In monospace, 'i' and 'M' have identical advances so "iiiiMMMM" differs in width from proportional sans.
        assert!(
            (mono_layout.width() - sans_layout.width()).abs() > 1.0,
            "expected monospace ({}) and sans-serif ({}) widths to differ",
            mono_layout.width(),
            sans_layout.width()
        );
    }

    #[test]
    fn system_ui_bold_weight_resolves_distinct_face_or_variation() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 2.0);
        style.add_author_stylesheet(
            r#"
            body { font-family: -apple-system, BlinkMacSystemFont, "Apple SD Gothic Neo", Helvetica, sans-serif; }
            .reg { font-weight: 400; font-size: 20px; }
            .bold { font-weight: 700; font-size: 20px; }
            "#,
        );
        let reg = dom.create_element("div");
        dom.set_attribute(reg, "class", "reg");
        let reg_txt = dom.create_text("Keel Native Web Engine");
        dom.append_child(reg, reg_txt);
        dom.append_child(dom.body_id, reg);

        let bold = dom.create_element("div");
        dom.set_attribute(bold, "class", "bold");
        let bold_txt = dom.create_text("Keel Native Web Engine");
        dom.append_child(bold, bold_txt);
        dom.append_child(dom.body_id, bold);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let first_face = |layout: &ParleyLayout<TextBrush>| -> Option<(u64, u32, Vec<i16>)> {
            for line in layout.lines() {
                for item in line.items() {
                    if let PositionedLayoutItem::GlyphRun(gr) = item {
                        let run = gr.run();
                        let f = run.font();
                        let coords = run
                            .normalized_coords()
                            .iter()
                            .map(|c| c.to_bits())
                            .collect();
                        return Some((f.data.id(), f.index, coords));
                    }
                }
            }
            None
        };

        let reg_face = first_face(&text_ctx.layouts[&reg]).expect("regular face");
        let bold_face = first_face(&text_ctx.layouts[&bold]).expect("bold face");
        assert_ne!(
            reg_face, bold_face,
            "font-weight 400 ({reg_face:?}) and 700 ({bold_face:?}) must resolve to distinct faces or variable-font coords"
        );
    }

    #[test]
    fn korean_hangul_shapes_from_frame_one_without_full_system_scan() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 2.0);
        style.add_author_stylesheet(
            r#"
            body { font-family: -apple-system, BlinkMacSystemFont, "Apple SD Gothic Neo", Helvetica, sans-serif; }
            .ko-generic { font-family: sans-serif; font-size: 16px; }
            .ko-explicit { font-family: "Apple SD Gothic Neo", sans-serif; font-size: 16px; }
            "#,
        );

        let generic_el = dom.create_element("div");
        dom.set_attribute(generic_el, "class", "ko-generic");
        let generic_txt = dom.create_text("안녕하세요 Keel 엔진");
        dom.append_child(generic_el, generic_txt);
        dom.append_child(dom.body_id, generic_el);

        let explicit_el = dom.create_element("div");
        dom.set_attribute(explicit_el, "class", "ko-explicit");
        let explicit_txt = dom.create_text("한글 렌더링 테스트");
        dom.append_child(explicit_el, explicit_txt);
        dom.append_child(dom.body_id, explicit_el);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        for (label, id) in [("generic", generic_el), ("explicit", explicit_el)] {
            let layout = text_ctx
                .layouts
                .get(&id)
                .expect("Korean node should have Parley layout");
            let glyphs = collect_glyph_ids(layout);
            assert!(
                !glyphs.is_empty(),
                "{label} Korean text should produce shaped glyphs"
            );
            assert!(
                glyphs.iter().all(|&gid| gid != 0),
                "{label} Korean text should not fall back to .notdef glyph 0: {glyphs:?}"
            );
            assert!(layout.width() > 40.0, "{label} Korean width should be positive");
        }

        // Neither `-apple-system`, `sans-serif`, nor `"Apple SD Gothic Neo"` should require full system scan.
        assert!(
            !text_ctx.has_system_fonts() && !text_ctx.is_background_font_scan_running(),
            "curated Korean + Latin stack should not trigger background full system scan"
        );
    }

    #[test]
    fn graceful_fallback_when_curated_paths_missing() {
        let nonexistent = [Path::new("/nonexistent/keel-font-test-does-not-exist.ttf")];
        let mut text_ctx = TextContext::with_curated_paths(&nonexistent);
        assert!(
            text_ctx.has_system_fonts(),
            "missing curated paths must gracefully fall back to full system scan"
        );
        let layout = text_ctx.shape_text("Fallback OK", 16.0, 400.0, 22.0, [0, 0, 0, 255], None);
        let glyphs = collect_glyph_ids(&layout);
        assert!(!glyphs.is_empty() && glyphs.iter().all(|&g| g != 0));
    }

    #[test]
    fn lazy_background_scan_triggers_on_unknown_family_and_merges_cleanly() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .custom { font-family: "Georgia", serif; font-size: 18px; }
            "#,
        );
        let el = dom.create_element("div");
        dom.set_attribute(el, "class", "custom");
        let txt = dom.create_text("Georgia fallback test");
        dom.append_child(el, txt);
        dom.append_child(dom.body_id, el);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        // Frame 1 renders immediately with serif fallback while background scan runs non-blockingly.
        let r1 = dom.get_bounding_client_rect(el);
        assert!(r1.width > 50.0 && r1.height > 15.0);
        assert!(
            text_ctx.is_background_font_scan_running() || text_ctx.has_system_fonts(),
            "unknown CSS family should trigger background full system scan"
        );

        // Waiting for background scan merges cleanly into collection without breaking layout.
        let _invalidated = text_ctx.ensure_system_fonts_loaded();
        assert!(text_ctx.has_system_fonts());
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        let r2 = dom.get_bounding_client_rect(el);
        assert!(r2.width > 50.0 && r2.height > 15.0);
    }

    #[test]
    fn trailing_fallback_names_after_resolved_system_stack_do_not_trigger_scan() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            body { font-family: -apple-system, BlinkMacSystemFont, Helvetica, Arial, sans-serif; font-size: 16px; }
            "#,
        );
        let el = dom.create_element("div");
        let txt = dom.create_text("System UI font stack");
        dom.append_child(el, txt);
        dom.append_child(dom.body_id, el);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        if text_ctx.has_system_fonts() {
            return;
        }
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        assert!(
            !text_ctx.is_background_font_scan_running() && !text_ctx.has_system_fonts(),
            "trailing fallback names like Arial after -apple-system must not trigger a full OS font scan"
        );
    }

    #[test]
    fn foreign_os_system_fonts_skip_scan_without_suppressing_later_unknown_families() {
        // 1. Cross-OS Korean + UI system stack must not trigger a full OS font scan on any OS.
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .cross-os {
                font-family: "Apple SD Gothic Neo", "Malgun Gothic", "Segoe UI", sans-serif;
                font-size: 16px;
            }
            "#,
        );
        let el = dom.create_element("div");
        dom.set_attribute(el, "class", "cross-os");
        let txt = dom.create_text("Cross-OS 한글 + Latin");
        dom.append_child(el, txt);
        dom.append_child(dom.body_id, el);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        if text_ctx.has_system_fonts() {
            return;
        }
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        assert!(
            !text_ctx.is_background_font_scan_running() && !text_ctx.has_system_fonts(),
            "foreign-OS-only system fonts ahead of sans-serif must not trigger a full OS font scan"
        );

        // 2. Skipping a foreign OS system font must NOT break early: a subsequent non-curated
        //    family (e.g. Georgia) ahead of the generic fallback must still trigger a lazy scan.
        let foreign_then_unknown = if cfg!(target_os = "macos") {
            r#".probe { font-family: "Malgun Gothic", "Segoe UI", "Georgia", serif; font-size: 16px; }"#
        } else if cfg!(target_os = "windows") {
            r#".probe { font-family: "Apple SD Gothic Neo", "Menlo", "Georgia", serif; font-size: 16px; }"#
        } else {
            r#".probe { font-family: "Apple SD Gothic Neo", "Malgun Gothic", "Georgia", serif; font-size: 16px; }"#
        };

        let mut dom2 = Dom::new();
        let mut style2 = StyleEngine::new(dom2.shared_lock.clone(), 800.0, 600.0, 1.0);
        style2.add_author_stylesheet(foreign_then_unknown);
        let probe = dom2.create_element("div");
        dom2.set_attribute(probe, "class", "probe");
        let probe_txt = dom2.create_text("Georgia after foreign OS font");
        dom2.append_child(probe, probe_txt);
        dom2.append_child(dom2.body_id, probe);

        style2.resolve(&mut dom2);
        let mut text_ctx2 = TextContext::new();
        layout_document(&mut dom2, &mut text_ctx2, 800.0, 600.0);
        assert!(
            text_ctx2.is_background_font_scan_running() || text_ctx2.has_system_fonts(),
            "non-curated family after skipped foreign OS fonts must still trigger background scan"
        );
    }

    #[test]
    fn parley_layout_cache_reuses_unchanged_nodes_and_prunes_removed() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .row { display: flex; gap: 12px; }
            .item { padding: 8px; font-family: sans-serif; font-size: 16px; }
            .mono { font-family: monospace; font-size: 16px; }
            "#,
        );
        let row = dom.create_element("div");
        dom.set_attribute(row, "class", "row");
        dom.append_child(dom.body_id, row);

        let a = dom.create_element("div");
        dom.set_attribute(a, "class", "item");
        let a_txt = dom.create_text("Static label");
        dom.append_child(a, a_txt);
        dom.append_child(row, a);

        let b = dom.create_element("div");
        dom.set_attribute(b, "class", "item");
        let b_txt = dom.create_text("Count: 0");
        dom.append_child(b, b_txt);
        dom.append_child(row, b);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        let shapes_frame1 = text_ctx.shape_count();
        assert!(shapes_frame1 >= 2);
        assert!(text_ctx.layouts.contains_key(&a));
        assert!(text_ctx.layouts.contains_key(&b));

        // Frame 2 with zero changes -> 0 Parley shapes!
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        assert_eq!(
            text_ctx.shape_count(),
            shapes_frame1,
            "unchanged frame should reuse cached Parley layouts without re-shaping"
        );

        // Frame 3: mutate only `b`'s text -> `a` stays cached, only `b` re-shapes.
        dom.set_text(b_txt, "Count: 1");
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        let shapes_frame3 = text_ctx.shape_count();
        assert!(
            shapes_frame3 > shapes_frame1,
            "mutated text node must re-shape"
        );
        assert!(
            shapes_frame3 - shapes_frame1 <= 2,
            "only mutated node should re-shape (got {} shapes)",
            shapes_frame3 - shapes_frame1
        );

        // Frame 4: change `a`'s CSS font-family -> `a` re-shapes with monospace.
        let prev_a_w = text_ctx.layouts[&a].width();
        dom.set_attribute(a, "class", "item mono");
        style.resolve(&mut dom);
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        let new_a_w = text_ctx.layouts[&a].width();
        assert!(
            (new_a_w - prev_a_w).abs() > 0.5,
            "changing font-family from sans-serif ({prev_a_w}) to monospace ({new_a_w}) must invalidate cache and re-shape"
        );

        // Frame 5: hide `b` -> pruned from `text_ctx.layouts`.
        dom.set_attribute(b, "style", "display: none");
        style.resolve(&mut dom);
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        assert!(
            !text_ctx.layouts.contains_key(&b),
            "hidden node must be pruned from active layouts"
        );
        assert!(text_ctx.layouts.contains_key(&a));
    }

    #[test]
    fn scroll_overflow_clipping_abs_rects_and_nested_scroll_chaining() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            body { margin: 0; padding: 0; }
            .outer { width: 300px; height: 200px; overflow-y: auto; display: flex; flex-direction: column; }
            .inner { width: 260px; height: 100px; overflow-y: scroll; flex-shrink: 0; display: flex; flex-direction: column; }
            .inner-item { width: 240px; height: 80px; flex-shrink: 0; }
            .outer-filler { width: 260px; height: 400px; flex-shrink: 0; }
            "#,
        );

        let outer = dom.create_element("div");
        dom.set_attribute(outer, "class", "outer");
        dom.append_child(dom.body_id, outer);

        let inner = dom.create_element("div");
        dom.set_attribute(inner, "class", "inner");
        dom.append_child(outer, inner);

        let item0 = dom.create_element("div");
        dom.set_attribute(item0, "class", "inner-item");
        let item1 = dom.create_element("div");
        dom.set_attribute(item1, "class", "inner-item");
        let item2 = dom.create_element("div");
        dom.set_attribute(item2, "class", "inner-item");
        dom.append_child(inner, item0);
        dom.append_child(inner, item1);
        dom.append_child(inner, item2);

        let filler = dom.create_element("div");
        dom.set_attribute(filler, "class", "outer-filler");
        dom.append_child(outer, filler);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        // Taffy overflow populates scroll_size & max_scroll_offset
        assert!(dom.is_scrollable(inner));
        assert!(dom.is_scrollable(outer));
        assert!(dom.scroll_size(inner)[1] >= 240.0);
        assert!(dom.max_scroll_offset(inner)[1] >= 140.0);
        assert!(dom.max_scroll_offset(outer)[1] >= 300.0);

        // item2 (y=160..240) is clipped outside inner (y=0..100), so hit_test must NOT hit item2
        let r2_before = dom.get_bounding_client_rect(item2);
        assert!(r2_before.y >= 159.0);
        assert_ne!(hit_test(&dom, 50.0, 180.0), Some(item2));
        // Inside inner (y=20), hit_test hits item0
        assert_eq!(hit_test(&dom, 50.0, 20.0), Some(item0));
        // Inside inner, scroll down -> inner consumes delta first
        assert_eq!(hit_test_scroll_container(&dom, 50.0, 50.0, 0.0, 30.0), Some(inner));

        // Scroll inner to bottom -> item2 moves into view and is hit-testable!
        let max_inner_y = dom.max_scroll_offset(inner)[1];
        dom.set_scroll_offset(inner, 0.0, max_inner_y);
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let r2_after = dom.get_bounding_client_rect(item2);
        assert!(
            (r2_after.y - (r2_before.y - max_inner_y)).abs() < 1.5,
            "expected item2 y shifted by -{max_inner_y}: before={r2_before:?}, after={r2_after:?}"
        );
        assert_eq!(hit_test(&dom, 50.0, 60.0), Some(item2));
        // Nested scroll chaining: inner is at bottom, so dy > 0 chains to outer!
        assert_eq!(hit_test_scroll_container(&dom, 50.0, 60.0, 0.0, 30.0), Some(outer));
        // Scrolling up (dy < 0) still goes to inner since inner offset > 0
        assert_eq!(hit_test_scroll_container(&dom, 50.0, 60.0, 0.0, -30.0), Some(inner));
    }

    #[test]
    fn korean_ime_preedit_shapes_in_input_and_computes_caret_and_preedit_rects() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 2.0);
        style.add_author_stylesheet(
            r#"
            body { margin: 0; padding: 20px; }
            input { width: 260px; height: 36px; padding: 6px 10px; font-size: 16px; font-family: sans-serif; }
            "#,
        );

        let input = dom.create_element("input");
        dom.set_attribute(input, "placeholder", "입력하세요");
        dom.append_child(dom.body_id, input);
        dom.set_focus(Some(input));

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let empty_metrics = text_ctx
            .ime_visual_metrics()
            .expect("focused input should report caret metrics");
        assert!(empty_metrics.preedit_rect.is_none());
        let start_x = empty_metrics.caret_rect.x;

        // Start Korean Hangul composition: "ㄱ" -> "가" -> "간"
        assert!(dom.ime_preedit("ㄱ", Some((0, "ㄱ".len()))));
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        let m_g = text_ctx.ime_visual_metrics().expect("metrics during ㄱ");
        let pre_g = m_g.preedit_rect.expect("preedit_rect during ㄱ");
        assert!(pre_g.width > 4.0 && pre_g.height >= 14.0);
        assert!(m_g.caret_rect.x > start_x + 4.0);

        // Verify Hangul glyph shaped with non-.notdef glyph IDs
        let layout = text_ctx.layouts.get(&input).expect("input parley layout");
        let glyphs = collect_glyph_ids(layout);
        assert!(!glyphs.is_empty() && glyphs.iter().all(|&gid| gid != 0));

        assert!(dom.ime_preedit("간", Some((0, "간".len()))));
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        let m_gan = text_ctx.ime_visual_metrics().expect("metrics during 간");
        let pre_gan = m_gan.preedit_rect.expect("preedit_rect during 간");
        assert!(pre_gan.width > 6.0);
        assert!(m_gan.caret_rect.x >= pre_gan.x + pre_gan.width - 1.0);

        // Commit "간" -> preedit_rect clears, caret stays past "간"
        assert_eq!(dom.ime_commit("간").as_deref(), Some("간"));
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        let m_committed = text_ctx.ime_visual_metrics().expect("metrics after commit");
        assert!(m_committed.preedit_rect.is_none());
        assert!(
            m_committed.caret_rect.x > start_x + 6.0,
            "caret should remain past committed syllable: start={start_x}, after={:?}",
            m_committed.caret_rect
        );
    }

    #[test]
    fn normal_line_height_uses_metrics_relative_and_checkbox_is_13x13() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .normal { font-size: 16px; line-height: normal; }
            .tall { font-size: 16px; line-height: 1.5; }
            "#,
        );
        let normal_el = dom.create_element("div");
        dom.set_attribute(normal_el, "class", "normal");
        let n_txt = dom.create_text("Single line");
        dom.append_child(normal_el, n_txt);
        dom.append_child(dom.body_id, normal_el);

        let tall_el = dom.create_element("div");
        dom.set_attribute(tall_el, "class", "tall");
        let t_txt = dom.create_text("Single line");
        dom.append_child(tall_el, t_txt);
        dom.append_child(dom.body_id, tall_el);

        let checkbox = dom.create_element("input");
        dom.set_attribute(checkbox, "type", "checkbox");
        dom.append_child(dom.body_id, checkbox);

        let text_input = dom.create_element("input");
        dom.set_attribute(text_input, "type", "text");
        dom.append_child(dom.body_id, text_input);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let nr = dom.get_bounding_client_rect(normal_el);
        let tr = dom.get_bounding_client_rect(tall_el);
        assert!(
            nr.height < tr.height,
            "line-height: normal ({}) should be shorter than line-height: 1.5 ({})",
            nr.height,
            tr.height
        );

        let cbr = dom.get_bounding_client_rect(checkbox);
        assert!(
            (cbr.width - 13.0).abs() <= 1.0 && (cbr.height - 13.0).abs() <= 1.0,
            "checkbox must be 13x13, got {cbr:?}"
        );
        let tir = dom.get_bounding_client_rect(text_input);
        assert!(tir.width >= 180.0, "text input should retain default width >= 180px, got {tir:?}");
    }

    #[test]
    fn text_align_center_and_right_offset_lines_within_inner_width() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .box { width: 400px; padding: 0 20px; font-size: 16px; }
            .left { text-align: left; }
            .center { text-align: center; }
            .right { text-align: right; }
            "#,
        );
        let make = |dom: &mut Dom, cls: &str| {
            let el = dom.create_element("div");
            dom.set_attribute(el, "class", cls);
            let t = dom.create_text("Hello");
            dom.append_child(el, t);
            dom.append_child(dom.body_id, el);
            el
        };
        let left_el = make(&mut dom, "box left");
        let center_el = make(&mut dom, "box center");
        let right_el = make(&mut dom, "box right");

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let first_offset = |id: NodeId| -> f32 {
            text_ctx.layouts[&id].lines().next().unwrap().metrics().offset
        };
        let off_l = first_offset(left_el);
        let off_c = first_offset(center_el);
        let off_r = first_offset(right_el);
        assert!(off_l.abs() < 1.0, "expected left offset ~0, got {off_l}");
        assert!(
            off_c > 120.0 && off_c < 220.0,
            "expected center offset near half of 400px box, got {off_c}"
        );
        assert!(
            off_r > off_c + 100.0,
            "expected right offset ({off_r}) > center offset ({off_c}) + 100"
        );
    }

    #[test]
    fn flex_text_only_container_centers_single_and_coalesced_text_children() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .avatar {
                width: 80px;
                height: 80px;
                display: flex;
                align-items: center;
                justify-content: center;
                font-size: 24px;
            }
            .choose {
                width: 240px;
                height: 44px;
                display: inline-flex;
                align-items: center;
                justify-content: center;
                font-size: 14px;
            }
            "#,
        );
        let avatar = dom.create_element("div");
        dom.set_attribute(avatar, "class", "avatar");
        let jd = dom.create_text("JD");
        dom.append_child(avatar, jd);
        dom.append_child(dom.body_id, avatar);

        // Simulate React multi-text-node button: `<button>Choose {plan}</button>`
        let btn = dom.create_element("button");
        dom.set_attribute(btn, "class", "choose");
        let t1 = dom.create_text("Choose ");
        let t2 = dom.create_text("Starter");
        dom.append_child(btn, t1);
        dom.append_child(btn, t2);
        dom.append_child(dom.body_id, btn);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let ar = dom.get_bounding_client_rect(avatar);
        let jdr = dom.get_bounding_client_rect(jd);
        assert!(text_ctx.layouts.contains_key(&jd));
        let cx_avatar = ar.x + ar.width * 0.5;
        let cy_avatar = ar.y + ar.height * 0.5;
        let cx_jd = jdr.x + jdr.width * 0.5;
        let cy_jd = jdr.y + jdr.height * 0.5;
        assert!(
            (cx_jd - cx_avatar).abs() < 3.0 && (cy_jd - cy_avatar).abs() < 3.0,
            "avatar text ({jdr:?}) should be centered inside avatar ({ar:?})"
        );

        let br = dom.get_bounding_client_rect(btn);
        let tr1 = dom.get_bounding_client_rect(t1);
        assert!(text_ctx.layouts.contains_key(&t1));
        assert!(!text_ctx.layouts.contains_key(&t2), "second contiguous text node should be coalesced");
        let cx_btn = br.x + br.width * 0.5;
        let cx_t1 = tr1.x + tr1.width * 0.5;
        assert!(
            (cx_t1 - cx_btn).abs() < 3.0,
            "coalesced button text ({tr1:?}) should be centered inside button ({br:?})"
        );
        // Coalesced text "Choose Starter" should be wider than just "Choose"
        assert!(tr1.width > 80.0, "expected coalesced width > 80, got {}", tr1.width);
    }

    #[test]
    fn oof_absolute_uses_nearest_positioned_ancestor_and_fixed_uses_viewport() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .plans { display: grid; grid-template-columns: repeat(3, 1fr); gap: 16px; padding: 24px; }
            .plan { position: relative; height: 200px; display: flex; flex-direction: column; }
            .badge { position: absolute; top: -10px; left: 50%; transform: translateX(-50%); width: 100px; height: 20px; }
            .fixed-bar { position: fixed; bottom: 0; right: 0; width: 120px; height: 30px; }
            "#,
        );
        let plans = dom.create_element("div");
        dom.set_attribute(plans, "class", "plans");
        dom.append_child(dom.body_id, plans);

        let p0 = dom.create_element("div");
        dom.set_attribute(p0, "class", "plan");
        let p1 = dom.create_element("div");
        dom.set_attribute(p1, "class", "plan");
        let p2 = dom.create_element("div");
        dom.set_attribute(p2, "class", "plan");
        dom.append_child(plans, p0);
        dom.append_child(plans, p1);
        dom.append_child(plans, p2);

        let badge = dom.create_element("span");
        dom.set_attribute(badge, "class", "badge");
        dom.append_child(p1, badge);

        let fixed_bar = dom.create_element("div");
        dom.set_attribute(fixed_bar, "class", "fixed-bar");
        dom.append_child(p1, fixed_bar);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let p1r = dom.get_bounding_client_rect(p1);
        let br = dom.get_bounding_client_rect(badge);
        let expected_bx = p1r.x + p1r.width * 0.5 - 50.0;
        let expected_by = p1r.y - 10.0;
        assert!(
            (br.x - expected_bx).abs() < 2.0 && (br.y - expected_by).abs() < 2.0,
            "badge ({br:?}) should center on middle card ({p1r:?}), expected ({expected_bx}, {expected_by})"
        );

        let fr = dom.get_bounding_client_rect(fixed_bar);
        assert!(
            (fr.x - 680.0).abs() < 2.0 && (fr.y - 570.0).abs() < 2.0,
            "position: fixed inside position: relative card must still align to viewport (680, 570), got {fr:?}"
        );
    }

    #[test]
    fn inline_formatting_context_handles_mixed_spans_br_and_inline_block_shrink_to_fit() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .card { width: 400px; padding: 16px; }
            .para { font-size: 16px; }
            .para a { color: #2563eb; text-decoration: underline; }
            .hero-title { text-align: center; font-size: 32px; }
            .price { font-size: 14px; }
            .amount { font-size: 34px; font-weight: 700; }
            .period { font-size: 14px; margin-left: 4px; }
            .kpi-delta { display: inline-block; padding: 2px 8px; font-size: 13px; }
            "#,
        );

        let card = dom.create_element("div");
        dom.set_attribute(card, "class", "card");
        dom.append_child(dom.body_id, card);

        // 1. Mixed inline paragraph: `Hello <strong>bold</strong> and <a href="#">link</a>`
        let p = dom.create_element("p");
        dom.set_attribute(p, "class", "para");
        let p_t0 = dom.create_text("Hello ");
        let strong = dom.create_element("strong");
        let s_t = dom.create_text("bold");
        dom.append_child(strong, s_t);
        let p_t1 = dom.create_text(" and ");
        let link = dom.create_element("a");
        dom.set_attribute(link, "href", "#");
        let l_t = dom.create_text("link");
        dom.append_child(link, l_t);
        for c in [p_t0, strong, p_t1, link] {
            dom.append_child(p, c);
        }
        dom.append_child(card, p);

        // 2. `<br>` line break in centered heading
        let h1 = dom.create_element("h1");
        dom.set_attribute(h1, "class", "hero-title");
        let h_t0 = dom.create_text("Line One");
        let br = dom.create_element("br");
        let h_t1 = dom.create_text("Line Two");
        for c in [h_t0, br, h_t1] {
            dom.append_child(h1, c);
        }
        dom.append_child(card, h1);

        // 3. Inline spans with margin-left spacer (`$29` + `/month`)
        let price = dom.create_element("div");
        dom.set_attribute(price, "class", "price");
        let amount = dom.create_element("span");
        dom.set_attribute(amount, "class", "amount");
        let amt_t = dom.create_text("$29");
        dom.append_child(amount, amt_t);
        let period = dom.create_element("span");
        dom.set_attribute(period, "class", "period");
        let per_t = dom.create_text("/month");
        dom.append_child(period, per_t);
        dom.append_child(price, amount);
        dom.append_child(price, period);
        dom.append_child(card, price);

        // 4. Standalone `display: inline-block` inside block container -> shrink-to-fit
        let delta = dom.create_element("span");
        dom.set_attribute(delta, "class", "kpi-delta");
        let d_t = dom.create_text("+12.4%");
        dom.append_child(delta, d_t);
        dom.append_child(card, delta);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        // Verify mixed inline children flow horizontally on the same line (not stacked)
        let sr = dom.get_bounding_client_rect(strong);
        let lr = dom.get_bounding_client_rect(link);
        assert!(sr.width > 10.0 && lr.width > 10.0);
        assert!(
            lr.x > sr.x + sr.width,
            "inline <a> ({lr:?}) should sit to the right of <strong> ({sr:?})"
        );
        assert!(
            (lr.y - sr.y).abs() < 4.0,
            "inline <a> and <strong> should share the same line: sr={sr:?}, lr={lr:?}"
        );

        // Verify `<br>` produces 2 lines in h1
        let h1_layout = text_ctx.layouts.get(&h1).expect("h1 ranged layout");
        assert_eq!(h1_layout.lines().count(), 2, "<br> must force 2 lines in h1");

        // Verify `$29` and `/month` flow horizontally with margin-left gap
        let amtr = dom.get_bounding_client_rect(amount);
        let perr = dom.get_bounding_client_rect(period);
        assert!(
            perr.x >= amtr.x + amtr.width + 3.0,
            "/month ({perr:?}) should sit >=4px right of $29 ({amtr:?})"
        );

        // Verify `inline-block` shrink-wraps instead of stretching to 400px card width
        let dr = dom.get_bounding_client_rect(delta);
        assert!(
            dr.width > 30.0 && dr.width < 140.0,
            "inline-block .kpi-delta should shrink-wrap, got {dr:?}"
        );
    }

    #[test]
    fn css_table_layout_aligns_columns_rows_and_colspan() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .wrap { width: 600px; }
            table { width: 100%; border-collapse: collapse; font-size: 14px; }
            th, td { padding: 10px 12px; border-bottom: 1px solid #e5e7eb; }
            .pill { padding: 2px 8px; font-size: 12px; }
            "#,
        );
        let wrap = dom.create_element("div");
        dom.set_attribute(wrap, "class", "wrap");
        dom.append_child(dom.body_id, wrap);

        let table = dom.create_element("table");
        dom.append_child(wrap, table);

        let thead = dom.create_element("thead");
        dom.append_child(table, thead);
        let hrow = dom.create_element("tr");
        dom.append_child(thead, hrow);
        let mut ths = Vec::new();
        for label in ["Name", "Email", "Status"] {
            let th = dom.create_element("th");
            let t = dom.create_text(label);
            dom.append_child(th, t);
            dom.append_child(hrow, th);
            ths.push(th);
        }

        let tbody = dom.create_element("tbody");
        dom.append_child(table, tbody);
        let r0 = dom.create_element("tr");
        dom.append_child(tbody, r0);
        let td0 = dom.create_element("td");
        let td0_t = dom.create_text("Olivia Martin");
        dom.append_child(td0, td0_t);
        let td1 = dom.create_element("td");
        let td1_t = dom.create_text("olivia@example.com");
        dom.append_child(td1, td1_t);
        let td2 = dom.create_element("td");
        let pill = dom.create_element("span");
        dom.set_attribute(pill, "class", "pill");
        let pill_t = dom.create_text("Active");
        dom.append_child(pill, pill_t);
        dom.append_child(td2, pill);
        for td in [td0, td1, td2] {
            dom.append_child(r0, td);
        }

        let r1 = dom.create_element("tr");
        dom.append_child(tbody, r1);
        let span_td = dom.create_element("td");
        dom.set_attribute(span_td, "colspan", "2");
        let span_td_t = dom.create_text("Combined cell");
        dom.append_child(span_td, span_td_t);
        let last_td = dom.create_element("td");
        let last_td_t = dom.create_text("Invited");
        dom.append_child(last_td, last_td_t);
        dom.append_child(r1, span_td);
        dom.append_child(r1, last_td);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let tr_table = dom.get_bounding_client_rect(table);
        assert!((tr_table.width - 600.0).abs() <= 2.0, "table should fill 600px, got {tr_table:?}");

        let th_rects: Vec<Rect> = ths.iter().map(|&id| dom.get_bounding_client_rect(id)).collect();
        let td_rects = [
            dom.get_bounding_client_rect(td0),
            dom.get_bounding_client_rect(td1),
            dom.get_bounding_client_rect(td2),
        ];

        // Columns align horizontally side-by-side and match header/body x & width.
        for i in 0..3 {
            assert!(
                (th_rects[i].x - td_rects[i].x).abs() <= 1.5,
                "col {i} x mismatch: th={:?} td={:?}",
                th_rects[i],
                td_rects[i]
            );
            assert!(
                (th_rects[i].width - td_rects[i].width).abs() <= 1.5,
                "col {i} width mismatch: th={:?} td={:?}",
                th_rects[i],
                td_rects[i]
            );
        }
        assert!(td_rects[1].x >= td_rects[0].x + td_rects[0].width - 1.0);
        assert!(td_rects[2].x >= td_rects[1].x + td_rects[1].width - 1.0);
        // Uniform row height across cells in r0
        assert!((td_rects[0].height - td_rects[2].height).abs() <= 1.0);

        // Inline pill inside td2 has shrink-wrapped pill rect inside td2
        let pill_r = dom.get_bounding_client_rect(pill);
        assert!(
            pill_r.width > 30.0 && pill_r.width < td_rects[2].width,
            "pill ({pill_r:?}) should shrink-wrap inside td2 ({:?})",
            td_rects[2]
        );

        // Colspan=2 cell spans columns 0 + 1
        let span_r = dom.get_bounding_client_rect(span_td);
        assert!(
            (span_r.width - (td_rects[0].width + td_rects[1].width)).abs() <= 2.0,
            "colspan=2 cell width ({}) should equal col0+col1 ({})",
            span_r.width,
            td_rects[0].width + td_rects[1].width
        );
    }

    #[test]
    fn parley_text_properties_apply_transform_letter_spacing_italic_and_decorations() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            .plain { font-size: 16px; }
            .upper { font-size: 16px; text-transform: uppercase; }
            .spaced { font-size: 16px; letter-spacing: 4px; }
            .ital { font-size: 16px; font-style: italic; }
            .under { font-size: 16px; text-decoration: underline; color: #2563eb; }
            .strike { font-size: 16px; text-decoration: line-through; color: #9ca3af; }
            "#,
        );
        let make = |dom: &mut Dom, cls: &str, text: &str| {
            let el = dom.create_element("div");
            dom.set_attribute(el, "class", cls);
            let t = dom.create_text(text);
            dom.append_child(el, t);
            dom.append_child(dom.body_id, el);
            el
        };
        let plain = make(&mut dom, "plain", "engineering");
        let upper = make(&mut dom, "upper", "engineering");
        let spaced = make(&mut dom, "spaced", "engineering");
        let ital = make(&mut dom, "ital", "italic quote");
        let under = make(&mut dom, "under", "underlined");
        let strike = make(&mut dom, "strike", "completed");

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        // Uppercase glyphs differ in width from lowercase "engineering"
        let w_plain = text_ctx.layouts[&plain].width();
        let w_upper = text_ctx.layouts[&upper].width();
        assert!(
            (w_upper - w_plain).abs() > 4.0,
            "text-transform: uppercase ({w_upper}) should differ in width from lowercase ({w_plain})"
        );

        // Letter spacing widens text noticeably (+10 * 4px = ~40px)
        let w_spaced = text_ctx.layouts[&spaced].width();
        assert!(
            w_spaced > w_plain + 30.0,
            "letter-spacing: 4px ({w_spaced}) should be > plain ({w_plain}) + 30px"
        );

        // Font style italic resolves italic face or synthesis
        let ital_has_glyphs = !collect_glyph_ids(&text_ctx.layouts[&ital]).is_empty();
        assert!(ital_has_glyphs);

        // Underline and strikethrough decorations populated with matching brushes
        let first_run_style = |id: NodeId| {
            let layout = &text_ctx.layouts[&id];
            let line = layout.lines().next().unwrap();
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(gr) = item {
                    return (gr.style().underline.clone(), gr.style().strikethrough.clone());
                }
            }
            (None, None)
        };
        let (u_deco, u_strike) = first_run_style(under);
        assert!(u_deco.is_some(), "underline decoration must be set");
        assert!(u_strike.is_none());
        assert_eq!(u_deco.unwrap().brush, [0x25, 0x63, 0xeb, 0xff]);

        let (s_under, s_deco) = first_run_style(strike);
        assert!(s_under.is_none());
        assert!(s_deco.is_some(), "strikethrough decoration must be set");
        assert_eq!(s_deco.unwrap().brush, [0x9c, 0xa3, 0xaf, 0xff]);
    }

    #[test]
    fn ifc_span_rect_deduplicates_color_split_runs_and_trims_hanging_space() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            body { margin: 0; font-family: system-ui, sans-serif; }
            .logo { font-size: 22px; font-weight: 800; }
            .dot { color: #2563eb; }
            .para { width: 220px; font-size: 16px; line-height: 1.5; }
            .link { color: #2563eb; text-decoration: underline; }
            "#,
        );

        // Case 1: "Acme<span class='dot'>.</span>" shares one shaping Run split into 2 GlyphRuns.
        let logo = dom.create_element("div");
        dom.set_attribute(logo, "class", "logo");
        let acme = dom.create_text("Acme");
        let dot_el = dom.create_element("span");
        dom.set_attribute(dot_el, "class", "dot");
        let dot_txt = dom.create_text(".");
        dom.append_child(dot_el, dot_txt);
        dom.append_child(logo, acme);
        dom.append_child(logo, dot_el);
        dom.append_child(dom.body_id, logo);

        // Case 2: inline link wrapping across lines must exclude hanging end-of-line whitespace.
        let para = dom.create_element("p");
        dom.set_attribute(para, "class", "para");
        let pre = dom.create_text("Move hot path to a ");
        let link = dom.create_element("a");
        dom.set_attribute(link, "class", "link");
        let link_txt = dom.create_text("retained-mode engine");
        dom.append_child(link, link_txt);
        let post = dom.create_text(" in Rust.");
        dom.append_child(para, pre);
        dom.append_child(para, link);
        dom.append_child(para, post);
        dom.append_child(dom.body_id, para);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let dot_r = dom.get_bounding_client_rect(dot_el);
        assert!(
            dot_r.x > 40.0,
            "dot span should sit after 'Acme', got x={}",
            dot_r.x
        );
        assert!(
            dot_r.width > 2.0 && dot_r.width < 15.0,
            "dot span width must match '.' only (not whole Run), got {}",
            dot_r.width
        );

        let link_r = dom.get_bounding_client_rect(link);
        assert!(
            link_r.width <= 220.5,
            "wrapped inline link rect must not exceed container width, got {}",
            link_r.width
        );
    }

    #[test]
    fn soft_wrapped_flex_item_fills_max_width_and_optical_sizing_updates_metrics() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            body { margin: 0; font-family: system-ui, sans-serif; }
            .hero { display: flex; flex-direction: column; align-items: center; padding: 0 24px; }
            .sub { max-width: 520px; font-size: 18px; }
            .small-opsz { font-size: 14px; }
            .large-opsz { font-size: 34px; }
            "#,
        );

        let hero = dom.create_element("section");
        dom.set_attribute(hero, "class", "hero");
        let sub = dom.create_element("p");
        dom.set_attribute(sub, "class", "sub");
        let sub_txt = dom.create_text(
            "Write React and CSS. Run natively everywhere with a GPU-accelerated Rust engine.",
        );
        dom.append_child(sub, sub_txt);
        dom.append_child(hero, sub);
        dom.append_child(dom.body_id, hero);

        let small_opsz = dom.create_element("div");
        dom.set_attribute(small_opsz, "class", "small-opsz");
        let t1 = dom.create_text("Receive a daily summary by email.");
        dom.append_child(small_opsz, t1);
        dom.append_child(dom.body_id, small_opsz);

        let large_opsz = dom.create_element("div");
        dom.set_attribute(large_opsz, "class", "large-opsz");
        let t2 = dom.create_text("Receive a daily summary by email.");
        dom.append_child(large_opsz, t2);
        dom.append_child(dom.body_id, large_opsz);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let sub_r = dom.get_bounding_client_rect(sub);
        assert!(
            (sub_r.width - 520.0).abs() <= 1.0,
            "soft-wrapped centered flex item must use fit-content max-width (520px), got {}",
            sub_r.width
        );
        assert!(
            (sub_r.x - 140.0).abs() <= 1.0,
            "centered 520px flex item in 800px viewport should be at x=140, got {}",
            sub_r.x
        );

        // On platforms with a variable `opsz` system font (macOS `.SF NS`), `font-optical-sizing: auto`
        // maps used `font-size` onto the `opsz` axis so 14px and 34px receive distinct coords.
        let first_coords = |id: NodeId| -> Vec<i16> {
            text_ctx.layouts[&id]
                .lines()
                .next()
                .and_then(|l| {
                    l.items().find_map(|item| match item {
                        PositionedLayoutItem::GlyphRun(gr) => Some(
                            gr.run()
                                .normalized_coords()
                                .iter()
                                .map(|c| c.to_bits())
                                .collect(),
                        ),
                        _ => None,
                    })
                })
                .unwrap_or_default()
        };
        let c_small = first_coords(small_opsz);
        let c_large = first_coords(large_opsz);
        #[cfg(target_os = "macos")]
        assert_ne!(
            c_small, c_large,
            "macOS .SF NS 14px ({c_small:?}) and 34px ({c_large:?}) must receive distinct opsz normalized coords"
        );
        #[cfg(not(target_os = "macos"))]
        let _ = (c_small, c_large);
    }

    #[test]
    fn mixed_percent_px_calc_clamp_min_max_resolve_exact_widths() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            * { box-sizing: border-box; }
            body { margin: 0; }
            .parent-400 { width: 400px; }
            .parent-200 { width: 200px; }
            .parent-100 { width: 100px; }
            .c-sub { width: calc(100% - 40px); height: 20px; }
            .c-clamp { width: clamp(80px, 50%, 150px); height: 20px; }
            .c-min { width: min(120px, 90%); height: 20px; }
            .c-max { width: max(140px, 30%); height: 20px; }
            .c-text-leaf { width: calc(100% - 60px); font-size: 16px; }
            "#,
        );

        let p400 = dom.create_element("div");
        dom.set_attribute(p400, "class", "parent-400");
        dom.append_child(dom.body_id, p400);

        let sub = dom.create_element("div");
        dom.set_attribute(sub, "class", "c-sub");
        let clamp_wide = dom.create_element("div");
        dom.set_attribute(clamp_wide, "class", "c-clamp");
        let min_wide = dom.create_element("div");
        dom.set_attribute(min_wide, "class", "c-min");
        let max_wide = dom.create_element("div");
        dom.set_attribute(max_wide, "class", "c-max");
        let leaf = dom.create_element("div");
        dom.set_attribute(leaf, "class", "c-text-leaf");
        let leaf_t = dom.create_text("Calc text leaf");
        dom.append_child(leaf, leaf_t);
        for c in [sub, clamp_wide, min_wide, max_wide, leaf] {
            dom.append_child(p400, c);
        }

        let p200 = dom.create_element("div");
        dom.set_attribute(p200, "class", "parent-200");
        dom.append_child(dom.body_id, p200);
        let clamp_mid = dom.create_element("div");
        dom.set_attribute(clamp_mid, "class", "c-clamp");
        dom.append_child(p200, clamp_mid);

        let p100 = dom.create_element("div");
        dom.set_attribute(p100, "class", "parent-100");
        dom.append_child(dom.body_id, p100);
        let clamp_narrow = dom.create_element("div");
        dom.set_attribute(clamp_narrow, "class", "c-clamp");
        let min_narrow = dom.create_element("div");
        dom.set_attribute(min_narrow, "class", "c-min");
        let max_narrow = dom.create_element("div");
        dom.set_attribute(max_narrow, "class", "c-max");
        for c in [clamp_narrow, min_narrow, max_narrow] {
            dom.append_child(p100, c);
        }

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        // In 400px parent:
        assert!((dom.get_bounding_client_rect(sub).width - 360.0).abs() <= 0.5);
        assert!((dom.get_bounding_client_rect(clamp_wide).width - 150.0).abs() <= 0.5); // 50%=200 clamped to 150
        assert!((dom.get_bounding_client_rect(min_wide).width - 120.0).abs() <= 0.5); // min(120, 360)=120
        assert!((dom.get_bounding_client_rect(max_wide).width - 140.0).abs() <= 0.5); // max(140, 120)=140
        assert!((dom.get_bounding_client_rect(leaf).width - 340.0).abs() <= 0.5); // calc(100%-60px)=340

        // In 200px parent: clamp(80, 100, 150) = 100
        assert!((dom.get_bounding_client_rect(clamp_mid).width - 100.0).abs() <= 0.5);

        // In 100px parent:
        assert!((dom.get_bounding_client_rect(clamp_narrow).width - 80.0).abs() <= 0.5); // 50%=50 clamped to 80
        assert!((dom.get_bounding_client_rect(min_narrow).width - 90.0).abs() <= 0.5); // min(120, 90)=90
        assert!((dom.get_bounding_client_rect(max_narrow).width - 140.0).abs() <= 0.5); // max(140, 30)=140
    }

    #[test]
    fn white_space_pre_nowrap_and_text_overflow_ellipsis() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            body { margin: 0; font-size: 16px; }
            .pre-box { width: 300px; }
            .pre-line { width: 300px; white-space: pre-line; }
            .nowrap { width: 80px; white-space: nowrap; }
            .truncate { width: 100px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
            "#,
        );

        let pre = dom.create_element("pre");
        dom.set_attribute(pre, "class", "pre-box");
        let pre_txt = dom.create_text("line1\n    indented\nline3");
        dom.append_child(pre, pre_txt);
        dom.append_child(dom.body_id, pre);

        let pre_line = dom.create_element("div");
        dom.set_attribute(pre_line, "class", "pre-line");
        let pl_txt = dom.create_text("first   word\n   second   line");
        dom.append_child(pre_line, pl_txt);
        dom.append_child(dom.body_id, pre_line);

        let nowrap = dom.create_element("div");
        dom.set_attribute(nowrap, "class", "nowrap");
        let nw_txt = dom.create_text("This very long sentence must stay on one single line");
        dom.append_child(nowrap, nw_txt);
        dom.append_child(dom.body_id, nowrap);

        let trunc = dom.create_element("div");
        dom.set_attribute(trunc, "class", "truncate");
        let tr_txt = dom.create_text("Long truncatable headline that exceeds one hundred pixels");
        dom.append_child(trunc, tr_txt);
        dom.append_child(dom.body_id, trunc);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        // `<pre>` preserves all 3 lines AND leading indentation spaces on line 2.
        let pre_layout = &text_ctx.layouts[&pre];
        assert_eq!(pre_layout.lines().count(), 3, "<pre> must preserve 3 lines");
        let l1_w = pre_layout.get(0).unwrap().metrics().advance;
        let l2_w = pre_layout.get(1).unwrap().metrics().advance;
        assert!(
            l2_w > l1_w + 20.0,
            "indented line2 ({l2_w}) should preserve leading spaces vs line1 ({l1_w})"
        );

        // `white-space: pre-line` preserves 2 lines while collapsing internal spaces.
        assert_eq!(
            text_ctx.layouts[&pre_line].lines().count(),
            2,
            "pre-line must preserve explicit newline"
        );

        // `white-space: nowrap` keeps strictly 1 line despite 80px box width.
        let nw_layout = &text_ctx.layouts[&nowrap];
        assert_eq!(nw_layout.lines().count(), 1, "nowrap must stay single-line");
        assert!(nw_layout.width() > 200.0);

        // `text-overflow: ellipsis` truncates to fit <= 100px on 1 line.
        let tr_layout = &text_ctx.layouts[&trunc];
        assert_eq!(tr_layout.lines().count(), 1);
        assert!(
            tr_layout.width() <= 100.5 && tr_layout.width() > 40.0,
            "truncated ellipsis layout must fit inside 100px box, got {}",
            tr_layout.width()
        );
        // Verify ellipsis glyph count is strictly fewer than untruncated nowrap text.
        assert!(collect_glyph_ids(tr_layout).len() < collect_glyph_ids(nw_layout).len());
    }

    #[test]
    fn inline_block_siblings_flow_horizontally_and_checkbox_stays_inline() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            * { box-sizing: border-box; }
            body { margin: 0; font-size: 16px; }
            .scores { width: 220px; }
            .chip { display: inline-block; width: 90px; height: 40px; margin-right: 10px; }
            .task-list { list-style-type: none; padding-left: 0; }
            "#,
        );

        // 3 inline-block chips (100px each including margin) in 220px container -> chip0 & chip1
        // sit side-by-side on row 1, chip2 wraps onto row 2!
        let scores = dom.create_element("div");
        dom.set_attribute(scores, "class", "scores");
        let c0 = dom.create_element("div");
        dom.set_attribute(c0, "class", "chip");
        let c0_t = dom.create_text("128");
        dom.append_child(c0, c0_t);
        let c1 = dom.create_element("div");
        dom.set_attribute(c1, "class", "chip");
        let c1_t = dom.create_text("512");
        dom.append_child(c1, c1_t);
        let c2 = dom.create_element("div");
        dom.set_attribute(c2, "class", "chip");
        let c2_t = dom.create_text("1024");
        dom.append_child(c2, c2_t);
        for c in [c0, c1, c2] {
            dom.append_child(scores, c);
        }
        dom.append_child(dom.body_id, scores);

        // GFM task list item: `<li><input type="checkbox" checked> Ship Wave 1B</li>`
        let ul = dom.create_element("ul");
        dom.set_attribute(ul, "class", "task-list");
        let li = dom.create_element("li");
        let cb = dom.create_element("input");
        dom.set_attribute(cb, "type", "checkbox");
        dom.set_attribute(cb, "checked", "");
        let task_txt = dom.create_text(" Ship Wave 1B");
        dom.append_child(li, cb);
        dom.append_child(li, task_txt);
        dom.append_child(ul, li);
        dom.append_child(dom.body_id, ul);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        let r0 = dom.get_bounding_client_rect(c0);
        let r1 = dom.get_bounding_client_rect(c1);
        let r2 = dom.get_bounding_client_rect(c2);
        assert!(
            r1.x >= r0.x + r0.width + 8.0,
            "chip1 ({r1:?}) must sit to the right of chip0 ({r0:?})"
        );
        assert!(
            (r1.y - r0.y).abs() <= 2.0,
            "chip0 and chip1 must share row 1: r0={r0:?}, r1={r1:?}"
        );
        assert!(
            r2.y >= r0.y + r0.height - 1.0 && r2.x < 10.0,
            "chip2 ({r2:?}) must wrap onto row 2 under chip0 ({r0:?})"
        );

        // Checkbox inside <li> stays inline beside text on a single line!
        let li_r = dom.get_bounding_client_rect(li);
        let cb_r = dom.get_bounding_client_rect(cb);
        assert_eq!(
            text_ctx.layouts[&li].lines().count(),
            1,
            "checkbox + task text must stay on a single inline row"
        );
        assert!(
            li_r.height < 35.0,
            "inline checkbox li height should be single line, got {}",
            li_r.height
        );
        assert!(
            (cb_r.width - 13.0).abs() <= 1.0 && (cb_r.height - 13.0).abs() <= 1.0,
            "checkbox should stay 13x13 inside IFC, got {cb_r:?}"
        );
    }

    #[test]
    fn list_markers_sticky_clamping_and_pseudo_elements_layout() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r##"
            * { box-sizing: border-box; }
            body { margin: 0; font-size: 16px; }
            .no-marker { list-style-type: none; }
            .scroller { width: 300px; height: 200px; overflow-y: auto; }
            .section { width: 280px; height: 300px; }
            .sticky-spacer { height: 50px; }
            .sticky-hdr { position: sticky; top: 10px; height: 40px; }
            .filler { height: 600px; }
            .score-box { position: relative; width: 120px; height: 55px; padding-top: 25px; text-align: center; }
            .score-box::after { content: "SCORE"; position: absolute; top: 8px; left: 0; width: 100%; font-size: 13px; text-align: center; }
            .badge::before { content: "#"; }
            "##,
        );

        // 1. Lists: <ul>, <ol>, and list-style-type: none
        let ul = dom.create_element("ul");
        let ul_li = dom.create_element("li");
        let ul_t = dom.create_text("Bullet");
        dom.append_child(ul_li, ul_t);
        dom.append_child(ul, ul_li);
        dom.append_child(dom.body_id, ul);

        let ol = dom.create_element("ol");
        let ol_li1 = dom.create_element("li");
        let ol_t1 = dom.create_text("First");
        dom.append_child(ol_li1, ol_t1);
        let ol_li2 = dom.create_element("li");
        let ol_t2 = dom.create_text("Second");
        dom.append_child(ol_li2, ol_t2);
        dom.append_child(ol, ol_li1);
        dom.append_child(ol, ol_li2);
        dom.append_child(dom.body_id, ol);

        let none_ul = dom.create_element("ul");
        dom.set_attribute(none_ul, "class", "no-marker");
        let none_li = dom.create_element("li");
        let none_t = dom.create_text("Plain");
        dom.append_child(none_li, none_t);
        dom.append_child(none_ul, none_li);
        dom.append_child(dom.body_id, none_ul);

        // 2. Sticky header inside section inside scroller (with 50px spacer above so scroll=0 is un-stuck)
        let scroller = dom.create_element("div");
        dom.set_attribute(scroller, "class", "scroller");
        let section = dom.create_element("div");
        dom.set_attribute(section, "class", "section");
        let spacer = dom.create_element("div");
        dom.set_attribute(spacer, "class", "sticky-spacer");
        dom.append_child(section, spacer);
        let sticky = dom.create_element("div");
        dom.set_attribute(sticky, "class", "sticky-hdr");
        let st_t = dom.create_text("Sticky");
        dom.append_child(sticky, st_t);
        dom.append_child(section, sticky);
        dom.append_child(scroller, section);
        let filler = dom.create_element("div");
        dom.set_attribute(filler, "class", "filler");
        dom.append_child(scroller, filler);
        dom.append_child(dom.body_id, scroller);

        // 3. ::after absolute (2048 SCORE) + ::before inline (#)
        let score = dom.create_element("div");
        dom.set_attribute(score, "class", "score-box");
        let sc_t = dom.create_text("2048");
        dom.append_child(score, sc_t);
        dom.append_child(dom.body_id, score);

        let badge = dom.create_element("div");
        dom.set_attribute(badge, "class", "badge");
        let b_t = dom.create_text("keel");
        dom.append_child(badge, b_t);
        dom.append_child(dom.body_id, badge);

        style.resolve(&mut dom);
        let mut text_ctx = TextContext::new();
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        // Verify list markers exist and sit to the left of <li>, skipped for list-style: none.
        let ul_m = text_ctx.list_markers.get(&ul_li).expect("ul li marker");
        assert!(ul_m.origin_x < dom.get_bounding_client_rect(ul_li).x);
        assert!(text_ctx.list_markers.contains_key(&ol_li1));
        assert!(text_ctx.list_markers.contains_key(&ol_li2));
        assert!(!text_ctx.list_markers.contains_key(&none_li));

        // Verify sticky clamping at scroll=0 (un-stuck at +50), scroll=120 (clamped at +10), and scroll=290 (pushed by section bottom).
        let scroller_r = dom.get_bounding_client_rect(scroller);
        let sticky_0 = dom.get_bounding_client_rect(sticky);
        assert!(
            (sticky_0.y - (scroller_r.y + 50.0)).abs() <= 1.5,
            "un-stuck sticky at scroll=0 should sit at scroller.y + 50 ({}), got {}",
            scroller_r.y + 50.0,
            sticky_0.y
        );

        dom.set_scroll_offset(scroller, 0.0, 120.0);
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        let sticky_120 = dom.get_bounding_client_rect(sticky);
        assert!(
            (sticky_120.y - (scroller_r.y + 10.0)).abs() <= 1.5,
            "sticky should clamp at scroller.y + 10 ({}), got {}",
            scroller_r.y + 10.0,
            sticky_120.y
        );

        // Section height=300, sticky height=40 -> at scroll=290, section bottom is scroller.y + 10,
        // so sticky must be pushed up to section_bottom - 40 = scroller.y - 30!
        dom.set_scroll_offset(scroller, 0.0, 290.0);
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);
        let sticky_290 = dom.get_bounding_client_rect(sticky);
        assert!(
            (sticky_290.y - (scroller_r.y - 30.0)).abs() <= 1.5,
            "sticky should be pushed out by section bottom ({}), got {}",
            scroller_r.y - 30.0,
            sticky_290.y
        );

        // Verify ::after absolute pseudo-element ("SCORE") positioned at score.y + 8 and full 120px width.
        let score_r = dom.get_bounding_client_rect(score);
        let after_pl = text_ctx
            .pseudo_elements
            .get(&(score, true))
            .expect("::after pseudo layout");
        assert!((after_pl.rect.y - (score_r.y + 8.0)).abs() <= 1.0);
        assert!((after_pl.rect.width - 120.0).abs() <= 1.0);
        assert!(after_pl.layout.is_some());

        // Verify ::before inline ("#") folded into `.badge` IFC layout (wider than "keel" alone).
        let badge_layout = &text_ctx.layouts[&badge];
        assert_eq!(collect_glyph_ids(badge_layout).len(), 5, "'#keel' should have 5 glyphs");
    }

    /// Builds a minimal, spec-valid TrueType font containing `.notdef` (glyph 0) and a filled
    /// square glyph (glyph 1) mapped to `pua_codepoint` (e.g. `0xE900`).
    fn build_minimal_pua_ttf(pua_codepoint: u16) -> Vec<u8> {
        let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();

        // `cmap`: format 4 subtable mapping `pua_codepoint` -> glyph 1.
        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes()); // version
        cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
        cmap.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
        cmap.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
        cmap.extend_from_slice(&12u32.to_be_bytes()); // subtable offset
        // Format 4 subtable (2 segments: [pua..pua] + [0xFFFF..0xFFFF])
        let delta = (1i32 - pua_codepoint as i32) as i16;
        let subtable_len: u16 = 14 + 2 * 2 + 2 + 2 * 2 + 2 * 2 + 2 * 2; // 32 bytes
        cmap.extend_from_slice(&4u16.to_be_bytes()); // format
        cmap.extend_from_slice(&subtable_len.to_be_bytes()); // length
        cmap.extend_from_slice(&0u16.to_be_bytes()); // language
        cmap.extend_from_slice(&4u16.to_be_bytes()); // segCountX2 = 2 * 2
        cmap.extend_from_slice(&4u16.to_be_bytes()); // searchRange
        cmap.extend_from_slice(&1u16.to_be_bytes()); // entrySelector
        cmap.extend_from_slice(&0u16.to_be_bytes()); // rangeShift
        cmap.extend_from_slice(&pua_codepoint.to_be_bytes()); // endCode[0]
        cmap.extend_from_slice(&0xFFFFu16.to_be_bytes()); // endCode[1]
        cmap.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
        cmap.extend_from_slice(&pua_codepoint.to_be_bytes()); // startCode[0]
        cmap.extend_from_slice(&0xFFFFu16.to_be_bytes()); // startCode[1]
        cmap.extend_from_slice(&delta.to_be_bytes()); // idDelta[0]
        cmap.extend_from_slice(&1i16.to_be_bytes()); // idDelta[1]
        cmap.extend_from_slice(&0u16.to_be_bytes()); // idRangeOffset[0]
        cmap.extend_from_slice(&0u16.to_be_bytes()); // idRangeOffset[1]
        tables.push((*b"cmap", cmap));

        // `glyf`: glyph 0 empty; glyph 1 is a 4-point clockwise square (100,100)-(900,900).
        let mut glyf = Vec::new();
        glyf.extend_from_slice(&1i16.to_be_bytes()); // numberOfContours = 1
        glyf.extend_from_slice(&100i16.to_be_bytes()); // xMin
        glyf.extend_from_slice(&100i16.to_be_bytes()); // yMin
        glyf.extend_from_slice(&900i16.to_be_bytes()); // xMax
        glyf.extend_from_slice(&900i16.to_be_bytes()); // yMax
        glyf.extend_from_slice(&3u16.to_be_bytes()); // endPtsOfContours[0] = 3
        glyf.extend_from_slice(&0u16.to_be_bytes()); // instructionLength = 0
        // 4 on-curve points using 16-bit signed deltas (flag = 0x01 = on-curve)
        glyf.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
        // x deltas: 100, +800, 0, -800
        for dx in [100i16, 800, 0, -800] {
            glyf.extend_from_slice(&dx.to_be_bytes());
        }
        // y deltas: 100, 0, +800, 0
        for dy in [100i16, 0, 800, 0] {
            glyf.extend_from_slice(&dy.to_be_bytes());
        }
        while glyf.len() % 4 != 0 {
            glyf.push(0);
        }
        let glyf_len = glyf.len() as u32;
        tables.push((*b"glyf", glyf));

        // `head` (54 bytes, indexToLocFormat = 1 for 32-bit `loca`)
        let mut head = vec![0u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // version 1.0
        head[4..8].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // fontRevision
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magicNumber
        head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm
        head[36..38].copy_from_slice(&100i16.to_be_bytes()); // xMin
        head[38..40].copy_from_slice(&100i16.to_be_bytes()); // yMin
        head[40..42].copy_from_slice(&900i16.to_be_bytes()); // xMax
        head[42..44].copy_from_slice(&900i16.to_be_bytes()); // yMax
        head[46..48].copy_from_slice(&8u16.to_be_bytes()); // lowestRecPPEM
        head[48..50].copy_from_slice(&2i16.to_be_bytes()); // fontDirectionHint
        head[50..52].copy_from_slice(&1i16.to_be_bytes()); // indexToLocFormat = long (32-bit)
        tables.push((*b"head", head));

        // `hhea` (36 bytes)
        let mut hhea = vec![0u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        hhea[4..6].copy_from_slice(&800i16.to_be_bytes()); // ascender
        hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes()); // descender
        hhea[10..12].copy_from_slice(&1000u16.to_be_bytes()); // advanceWidthMax
        hhea[34..36].copy_from_slice(&2u16.to_be_bytes()); // numberOfHMetrics = 2
        tables.push((*b"hhea", hhea));

        // `hmtx` (2 metrics * 4 bytes)
        let mut hmtx = Vec::new();
        hmtx.extend_from_slice(&500u16.to_be_bytes());
        hmtx.extend_from_slice(&0i16.to_be_bytes());
        hmtx.extend_from_slice(&1000u16.to_be_bytes());
        hmtx.extend_from_slice(&100i16.to_be_bytes());
        tables.push((*b"hmtx", hmtx));

        // `loca` (3 u32 offsets: glyph 0 [0..0], glyph 1 [0..glyf_len])
        let mut loca = Vec::new();
        loca.extend_from_slice(&0u32.to_be_bytes());
        loca.extend_from_slice(&0u32.to_be_bytes());
        loca.extend_from_slice(&glyf_len.to_be_bytes());
        tables.push((*b"loca", loca));

        // `maxp` (32 bytes, version 1.0, numGlyphs = 2)
        let mut maxp = vec![0u8; 32];
        maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&2u16.to_be_bytes()); // numGlyphs = 2
        maxp[6..8].copy_from_slice(&4u16.to_be_bytes()); // maxPoints = 4
        maxp[8..10].copy_from_slice(&1u16.to_be_bytes()); // maxContours = 1
        tables.push((*b"maxp", maxp));

        // `name` table (family "MinimalIcon")
        let fam_utf16: Vec<u8> = "MinimalIcon"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        let mut name = Vec::new();
        name.extend_from_slice(&0u16.to_be_bytes()); // format
        name.extend_from_slice(&1u16.to_be_bytes()); // count
        name.extend_from_slice(&18u16.to_be_bytes()); // stringOffset = 6 + 12
        name.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
        name.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
        name.extend_from_slice(&0x0409u16.to_be_bytes()); // languageID = en-US
        name.extend_from_slice(&1u16.to_be_bytes()); // nameID = Font Family
        name.extend_from_slice(&(fam_utf16.len() as u16).to_be_bytes());
        name.extend_from_slice(&0u16.to_be_bytes()); // offset
        name.extend_from_slice(&fam_utf16);
        tables.push((*b"name", name));

        // `OS/2` (version 1, 86 bytes)
        let mut os2 = vec![0u8; 86];
        os2[0..2].copy_from_slice(&1u16.to_be_bytes()); // version
        os2[4..6].copy_from_slice(&400u16.to_be_bytes()); // usWeightClass
        os2[6..8].copy_from_slice(&5u16.to_be_bytes()); // usWidthClass = Normal
        os2[62..64].copy_from_slice(&0x0040u16.to_be_bytes()); // fsSelection = REGULAR
        os2[68..70].copy_from_slice(&800i16.to_be_bytes()); // sTypoAscender
        os2[70..72].copy_from_slice(&(-200i16).to_be_bytes()); // sTypoDescender
        os2[74..76].copy_from_slice(&800u16.to_be_bytes()); // usWinAscent
        os2[76..78].copy_from_slice(&200u16.to_be_bytes()); // usWinDescent
        tables.push((*b"OS/2", os2));

        // `post` (version 3.0, 32 bytes)
        let mut post = vec![0u8; 32];
        post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
        tables.push((*b"post", post));

        tables.sort_by_key(|(tag, _)| *tag);
        let num_tables = tables.len() as u16;
        let mut max_pow2 = 0u16;
        while (1u32 << (max_pow2 + 1)) <= num_tables as u32 {
            max_pow2 += 1;
        }
        let search_range = (1u16 << max_pow2) * 16;
        let range_shift = num_tables * 16 - search_range;

        let mut sfnt = Vec::new();
        sfnt.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        sfnt.extend_from_slice(&num_tables.to_be_bytes());
        sfnt.extend_from_slice(&search_range.to_be_bytes());
        sfnt.extend_from_slice(&max_pow2.to_be_bytes());
        sfnt.extend_from_slice(&range_shift.to_be_bytes());

        let mut offset = 12usize + tables.len() * 16;
        let mut table_records = Vec::new();
        for (tag, data) in &tables {
            let mut sum = 0u32;
            for chunk in data.chunks(4) {
                let mut b = [0u8; 4];
                b[..chunk.len()].copy_from_slice(chunk);
                sum = sum.wrapping_add(u32::from_be_bytes(b));
            }
            table_records.push((*tag, sum, offset as u32, data.len() as u32));
            offset += (data.len() + 3) & !3;
        }
        for (tag, checksum, off, len) in table_records {
            sfnt.extend_from_slice(&tag);
            sfnt.extend_from_slice(&checksum.to_be_bytes());
            sfnt.extend_from_slice(&off.to_be_bytes());
            sfnt.extend_from_slice(&len.to_be_bytes());
        }
        for (_, data) in tables {
            sfnt.extend_from_slice(&data);
            while sfnt.len() % 4 != 0 {
                sfnt.push(0);
            }
        }
        sfnt
    }

    /// Wraps raw SFNT (`ttf`) bytes into a valid uncompressed WOFF1 container (`b"wOFF"`).
    fn wrap_sfnt_as_woff1(sfnt: &[u8]) -> Vec<u8> {
        let num_tables = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
        let header_size = 44usize;
        let dir_size = num_tables * 20;
        let mut data_offset = header_size + dir_size;
        let mut dir = Vec::with_capacity(dir_size);
        let mut body = Vec::new();
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            let tag = &sfnt[rec..rec + 4];
            let checksum = u32::from_be_bytes(sfnt[rec + 4..rec + 8].try_into().unwrap());
            let off = u32::from_be_bytes(sfnt[rec + 8..rec + 12].try_into().unwrap()) as usize;
            let len = u32::from_be_bytes(sfnt[rec + 12..rec + 16].try_into().unwrap()) as usize;
            dir.extend_from_slice(tag);
            dir.extend_from_slice(&(data_offset as u32).to_be_bytes());
            dir.extend_from_slice(&(len as u32).to_be_bytes()); // compLength == origLength (raw)
            dir.extend_from_slice(&(len as u32).to_be_bytes()); // origLength
            dir.extend_from_slice(&checksum.to_be_bytes());
            body.extend_from_slice(&sfnt[off..off + len]);
            while body.len() % 4 != 0 {
                body.push(0);
            }
            data_offset = header_size + dir_size + body.len();
        }
        let total_len = (header_size + dir_size + body.len()) as u32;
        let mut woff = Vec::with_capacity(total_len as usize);
        woff.extend_from_slice(b"wOFF");
        woff.extend_from_slice(&sfnt[0..4]); // flavor
        woff.extend_from_slice(&total_len.to_be_bytes());
        woff.extend_from_slice(&(num_tables as u16).to_be_bytes());
        woff.extend_from_slice(&0u16.to_be_bytes()); // reserved
        woff.extend_from_slice(&(sfnt.len() as u32).to_be_bytes()); // totalSfntSize
        woff.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
        woff.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
        woff.extend_from_slice(&[0u8; 20]); // meta + priv fields
        woff.extend_from_slice(&dir);
        woff.extend_from_slice(&body);
        woff
    }

    /// Encodes a small payload (< 65536 bytes) as a valid RFC 7932 Brotli uncompressed stream.
    fn brotli_store_uncompressed(data: &[u8]) -> Vec<u8> {
        // WBITS=16 (bit 0 = 0), ISLAST=0 (bit 1 = 0), MNIBBLES=4 (bits 2..4 = 00 -> 4 nibbles),
        // MLEN-1 (16 bits), ISUNCOMPRESSED=1 (1 bit), pad to byte boundary, raw bytes,
        // then final empty last block: ISLAST=1, ISLASTEMPTY=1.
        let mut out = Vec::with_capacity(data.len() + 8);
        let mlen_minus_1 = (data.len() - 1) as u32;
        // Pack header bits LSB-first:
        // bit 0: 0 (WBITS=16)
        // bit 1: 0 (ISLAST=0)
        // bits 2..4: 00 (MNIBBLES=4)
        // bits 4..20: mlen_minus_1 (16 bits)
        // bit 20: 1 (ISUNCOMPRESSED=1)
        // bits 21..24: 000 (pad to byte boundary = 3 bytes total)
        let header: u32 = (mlen_minus_1 << 4) | (1u32 << 20);
        out.push((header & 0xFF) as u8);
        out.push(((header >> 8) & 0xFF) as u8);
        out.push(((header >> 16) & 0xFF) as u8);
        out.extend_from_slice(data);
        // Empty last meta-block: ISLAST=1 (bit 0), ISLASTEMPTY=1 (bit 1) -> 0x03
        out.push(0x03);
        out
    }

    fn write_woff2_base128(out: &mut Vec<u8>, mut val: u32) {
        let mut buf = [0u8; 5];
        let mut n = 0;
        loop {
            buf[n] = (val & 0x7F) as u8;
            val >>= 7;
            n += 1;
            if val == 0 {
                break;
            }
        }
        for i in (0..n).rev() {
            let b = if i > 0 { buf[i] | 0x80 } else { buf[i] };
            out.push(b);
        }
    }

    /// Wraps raw SFNT (`ttf`) bytes into a valid WOFF2 container (`b"wOF2"`) using null table
    /// transforms and an uncompressed Brotli stream.
    fn wrap_sfnt_as_woff2(sfnt: &[u8]) -> Vec<u8> {
        const KNOWN_TAGS: [&[u8; 4]; 10] = [
            b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm",
        ];
        let known_idx = |tag: &[u8; 4]| -> Option<u8> {
            match tag {
                b"cmap" => Some(0),
                b"head" => Some(1),
                b"hhea" => Some(2),
                b"hmtx" => Some(3),
                b"maxp" => Some(4),
                b"name" => Some(5),
                b"OS/2" => Some(6),
                b"post" => Some(7),
                b"glyf" => Some(10),
                b"loca" => Some(11),
                _ => {
                    let _ = KNOWN_TAGS;
                    None
                }
            }
        };

        let num_tables = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
        let mut dir = Vec::new();
        let mut concat_tables = Vec::new();
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            let tag: [u8; 4] = sfnt[rec..rec + 4].try_into().unwrap();
            let off = u32::from_be_bytes(sfnt[rec + 8..rec + 12].try_into().unwrap()) as usize;
            let len = u32::from_be_bytes(sfnt[rec + 12..rec + 16].try_into().unwrap()) as usize;
            let idx = known_idx(&tag).expect("known tag in minimal ttf");
            // WOFF2: for `glyf` (10) and `loca` (11), transform version 3 means null transform!
            let flags = if idx == 10 || idx == 11 {
                (3u8 << 6) | idx
            } else {
                idx
            };
            dir.push(flags);
            write_woff2_base128(&mut dir, len as u32);
            concat_tables.extend_from_slice(&sfnt[off..off + len]);
        }

        let compressed = brotli_store_uncompressed(&concat_tables);
        let mut padded_compressed = compressed.clone();
        while (48 + dir.len() + padded_compressed.len()) % 4 != 0 {
            padded_compressed.push(0);
        }
        let total_len = (48 + dir.len() + padded_compressed.len()) as u32;

        let mut woff2 = Vec::with_capacity(total_len as usize);
        woff2.extend_from_slice(b"wOF2");
        woff2.extend_from_slice(&sfnt[0..4]); // flavor
        woff2.extend_from_slice(&total_len.to_be_bytes());
        woff2.extend_from_slice(&(num_tables as u16).to_be_bytes());
        woff2.extend_from_slice(&0u16.to_be_bytes()); // reserved
        woff2.extend_from_slice(&(sfnt.len() as u32).to_be_bytes()); // totalSfntSize
        woff2.extend_from_slice(&(compressed.len() as u32).to_be_bytes()); // totalCompressedSize
        woff2.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
        woff2.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
        woff2.extend_from_slice(&[0u8; 20]); // meta + priv fields
        woff2.extend_from_slice(&dir);
        woff2.extend_from_slice(&padded_compressed);
        woff2
    }

    #[test]
    fn symbol_fallbacks_resolve_multiplication_x_and_down_arrowhead_without_notdef() {
        let mut text_ctx = TextContext::new();
        for (label, sample) in [
            ("standalone U+2715", "\u{2715}"),
            ("standalone U+2304", "\u{2304}"),
            ("mixed Latin + symbols", "Close \u{2715} Store \u{2304}"),
            ("mixed Korean + symbols", "매장 선택 \u{2304} 닫기 \u{2715}"),
        ] {
            let layout = text_ctx.shape_text(sample, 16.0, 400.0, 22.0, [0, 0, 0, 255], None);
            let gids = collect_glyph_ids(&layout);
            assert!(
                !gids.is_empty(),
                "{label} must produce shaped glyphs"
            );
            assert!(
                gids.iter().all(|&gid| gid != 0),
                "{label} must resolve to real glyph IDs (not .notdef/0), got {gids:?}"
            );
        }
        assert!(
            !text_ctx.is_background_font_scan_running(),
            "curated OS symbol fallbacks should resolve U+2715 and U+2304 on frame 1 without triggering a full OS scan"
        );
    }

    #[test]
    fn color_emoji_shapes_to_nonzero_glyph_ids() {
        let mut text_ctx = TextContext::new();
        for emoji in ["\u{2699}\u{FE0F}", "\u{1F680}", "\u{1F9EA}", "\u{1F525}"] {
            let layout = text_ctx.shape_text(emoji, 24.0, 400.0, 30.0, [0, 0, 0, 255], None);
            let gids = collect_glyph_ids(&layout);
            assert!(
                !gids.is_empty() && gids.iter().all(|&gid| gid != 0),
                "emoji {emoji:?} must resolve to real glyph IDs (not .notdef/0), got {gids:?}"
            );
        }
    }

    #[test]
    fn css_font_face_loads_data_uri_ttf_woff_woff2_and_local_paths_into_font_context() {
        use base64::Engine as _;

        let ttf = build_minimal_pua_ttf(0xE900);
        let woff1 = wrap_sfnt_as_woff1(&ttf);
        let woff2 = wrap_sfnt_as_woff2(&ttf);

        // Verify wuff decodes both WOFF1 and WOFF2 cleanly into valid SFNT bytes.
        assert!(fonts::decode_font_bytes(&ttf).is_some());
        assert!(fonts::decode_font_bytes(&woff1).is_some(), "WOFF1 decode failed");
        assert!(fonts::decode_font_bytes(&woff2).is_some(), "WOFF2 decode failed");

        let ttf_b64 = base64::engine::general_purpose::STANDARD.encode(&ttf);
        let woff2_b64 = base64::engine::general_purpose::STANDARD.encode(&woff2);

        // Also write a local .woff2 file to a temp dir to verify relative & root-relative resolution.
        let tmp_dir = std::env::temp_dir().join(format!(
            "keel-font-face-test-{}",
            std::process::id()
        ));
        let assets_dir = tmp_dir.join("assets");
        let _ = std::fs::create_dir_all(&assets_dir);
        let local_woff2_path = assets_dir.join("local-icons.woff2");
        std::fs::write(&local_woff2_path, &woff2).expect("write temp woff2");

        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.set_base_path(&assets_dir.join("index.css"));
        style.set_bundle_stylesheet(&format!(
            r#"
            @font-face {{
                font-family: "DataTtfIcons";
                src: url("data:font/ttf;base64,{ttf_b64}") format("truetype");
                font-weight: 400;
                font-style: normal;
            }}
            @font-face {{
                font-family: "DataWoff2Icons";
                src: url("data:font/woff2;base64,{woff2_b64}") format("woff2");
            }}
            @font-face {{
                font-family: LocalRootIcons;
                src: url(/assets/local-icons.woff2?v=1#hash) format("woff2");
            }}
            .icon-ttf::before {{
                content: "\E900";
                font-family: "DataTtfIcons";
                font-size: 24px;
            }}
            .icon-woff2 {{
                font-family: "DataWoff2Icons";
                font-size: 24px;
            }}
            .icon-local {{
                font-family: "LocalRootIcons";
                font-size: 24px;
            }}
            "#
        ));

        let el_ttf = dom.create_element("div");
        dom.set_attribute(el_ttf, "class", "icon-ttf");
        let el_woff2 = dom.create_element("div");
        dom.set_attribute(el_woff2, "class", "icon-woff2");
        let t_woff2 = dom.create_text("\u{E900}");
        dom.append_child(el_woff2, t_woff2);
        let el_local = dom.create_element("div");
        dom.set_attribute(el_local, "class", "icon-local");
        let t_local = dom.create_text("\u{E900}");
        dom.append_child(el_local, t_local);
        for el in [el_ttf, el_woff2, el_local] {
            dom.append_child(dom.body_id, el);
        }

        let mut text_ctx = TextContext::new();
        text_ctx.set_font_base_dir(&assets_dir);
        let loaded = text_ctx.sync_font_faces(&mut style);
        assert_eq!(loaded, 3, "expected all 3 @font-face fonts (ttf data, woff2 data, local woff2) to register");
        // Second sync with unchanged stylesheet generation must fast-path to 0.
        assert_eq!(text_ctx.sync_font_faces(&mut style), 0);

        style.resolve(&mut dom);
        layout_document(&mut dom, &mut text_ctx, 800.0, 600.0);

        // Verify ::before icon shaped glyph ID 1 (NOT .notdef/0) from DataTtfIcons!
        let before_layout = text_ctx
            .layouts
            .get(&el_ttf)
            .or_else(|| {
                text_ctx
                    .pseudo_elements
                    .get(&(el_ttf, false))
                    .and_then(|pl| pl.layout.as_ref())
            })
            .expect("::before layout for DataTtfIcons");
        let before_gids = collect_glyph_ids(before_layout);
        assert_eq!(before_gids, vec![1], "DataTtfIcons ::before U+E900 must shape to glyph 1");

        // Verify DataWoff2Icons shaped glyph ID 1!
        let woff2_gids = collect_glyph_ids(&text_ctx.layouts[&el_woff2]);
        assert_eq!(woff2_gids, vec![1], "DataWoff2Icons U+E900 must shape to glyph 1");

        // Verify LocalRootIcons (/assets/local-icons.woff2?v=1#hash) shaped glyph ID 1!
        let local_gids = collect_glyph_ids(&text_ctx.layouts[&el_local]);
        assert_eq!(local_gids, vec![1], "LocalRootIcons U+E900 must shape to glyph 1");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
