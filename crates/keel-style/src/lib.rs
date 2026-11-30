pub mod aot;

pub use aot::PrecompiledStyleEntry;

use aot::{AotStyleCache, try_apply_aot_fast_path};
use euclid::{Scale, Size2D};
use keel_dom::stylo_impl::{DomElement, DomNode};
use keel_dom::{Dom, NodeId, NodeKind};
use servo_arc::Arc as ServoArc;
use std::sync::atomic::AtomicU64;
use style::animation::{AnimationState, DocumentAnimationSet, KeyframesIterationState};
use style::context::{
    QuirksMode, RegisteredSpeculativePainters, SharedStyleContext, StyleContext,
    StyleSystemOptions,
};
use style::device::Device;
use style::device::servo::{FontMetricsProvider, MediaData};
use style::dom::{TElement, TNode};
use style::font_metrics::FontMetrics;
use style::media_queries::{MediaList, MediaType};
use style::properties::ComputedValues;
use style::queries::values::PrefersColorScheme;
use style::selector_parser::SnapshotMap;
use style::servo::media_features::PointerCapabilities;
use style::shared_lock::{SharedRwLock, StylesheetGuards};
use style::stylesheets::{
    AllowImportRules, DocumentStyleSheet, Origin, Stylesheet, UrlExtraData,
};
use style::stylist::Stylist;
use style::traversal::{DomTraversal, recalc_style_at};
use style::traversal_flags::TraversalFlags;
use style::values::computed::font::GenericFontFamily;
use style::values::computed::Length;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style::values::specified::font::QueryFontMetricsFlags;
use url::Url;

const UA_CSS: &str = r#"
html, body {
    display: block;
    margin: 0;
    padding: 0;
    font-family: sans-serif;
    font-size: 16px;
    line-height: normal;
    color: #0f172a;
}
head, style, script, meta, link, title, template {
    display: none;
}
[hidden] {
    display: none !important;
}
div, section, main, header, footer, nav, article, aside, p, h1, h2, h3, h4, h5, h6, ul, ol, li, form, dialog, fieldset, hr, blockquote, pre, figure, figcaption, dl, dt, dd, address, details, summary {
    display: block;
}
span, a, strong, em, b, i, small, code, label, mark, sub, sup, abbr, cite, q, time, s, u, del, ins, kbd, samp, var, br {
    display: inline;
}
h1 {
    font-size: 2em;
    font-weight: 700;
    margin: 0.67em 0;
}
h2 {
    font-size: 1.5em;
    font-weight: 700;
    margin: 0.83em 0;
}
h3 {
    font-size: 1.17em;
    font-weight: 700;
    margin: 1em 0;
}
h4 {
    font-size: 1em;
    font-weight: 700;
    margin: 1.33em 0;
}
h5 {
    font-size: 0.83em;
    font-weight: 700;
    margin: 1.67em 0;
}
h6 {
    font-size: 0.67em;
    font-weight: 700;
    margin: 2.33em 0;
}
p {
    margin: 1em 0;
}
blockquote {
    margin: 1em 40px;
}
figure {
    margin: 1em 40px;
}
ul, ol {
    margin: 1em 0;
    padding-left: 40px;
}
ul {
    list-style-type: disc;
}
ul ul {
    list-style-type: circle;
}
ul ul ul {
    list-style-type: square;
}
ol {
    list-style-type: decimal;
}
strong, b {
    font-weight: 700;
}
em, i, cite, var, address {
    font-style: italic;
}
small {
    font-size: smaller;
}
code, kbd, samp, pre {
    font-family: monospace;
}
pre {
    white-space: pre;
    margin: 1em 0;
}
a, u, ins {
    text-decoration: underline;
}
s, del {
    text-decoration: line-through;
}
img, svg, canvas {
    display: inline-block;
}
button {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    text-align: center;
    cursor: pointer;
    box-sizing: border-box;
    border: 1px solid #cbd5e1;
    background-color: #f8fafc;
    color: #0f172a;
    padding: 1px 6px;
    font-family: sans-serif;
    font-size: 13.3333px;
}
input, textarea, select {
    display: inline-block;
    box-sizing: border-box;
    border: 1px solid #cbd5e1;
    background-color: #ffffff;
    color: #0f172a;
    padding: 1px 2px;
    font-family: sans-serif;
    font-size: 13.3333px;
}
input[type="checkbox"], input[type="radio"] {
    appearance: auto;
    width: 13px;
    height: 13px;
    padding: 0;
    margin: 3px 3px 3px 4px;
}
table {
    display: table;
    box-sizing: border-box;
    border-collapse: separate;
    border-spacing: 2px;
}
thead {
    display: table-header-group;
}
tbody {
    display: table-row-group;
}
tfoot {
    display: table-footer-group;
}
tr {
    display: table-row;
}
td, th {
    display: table-cell;
    padding: 1px;
}
th {
    font-weight: 700;
    text-align: center;
}
"#;

#[derive(Debug)]
struct KeelFontMetricsProvider;

impl FontMetricsProvider for KeelFontMetricsProvider {
    fn query_font_metrics(
        &self,
        _vertical: bool,
        font: &style::properties::style_structs::Font,
        base_size: Length,
        _flags: QueryFontMetricsFlags,
    ) -> FontMetrics {
        let px = font.font_size.computed_size().px();
        FontMetrics {
            ascent: Length::new(px * 0.8),
            x_height: Some(Length::new(px * 0.5)),
            cap_height: Some(Length::new(px * 0.7)),
            zero_advance_measure: Some(Length::new(px * 0.55)),
            ic_width: Some(Length::new(base_size.px())),
            script_percent_scale_down: None,
            script_script_percent_scale_down: None,
        }
    }

    fn base_size_for_generic(&self, _generic: GenericFontFamily) -> Length {
        Length::new(16.0)
    }
}

pub(crate) struct DummyPainters;
impl RegisteredSpeculativePainters for DummyPainters {
    fn get(
        &self,
        _name: &style::Atom,
    ) -> Option<&dyn style::context::RegisteredSpeculativePainter> {
        None
    }
}

pub struct StyleEngine {
    pub stylist: Stylist,
    pub shared_lock: SharedRwLock,
    pub url_extra: UrlExtraData,
    pub snapshots: SnapshotMap,
    pub animations: DocumentAnimationSet,
    pub animation_time_secs: f64,
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub dpr: f32,
    dark_mode: bool,
    bundle_sheet: Option<DocumentStyleSheet>,
    pub(crate) stylesheet_generation: u64,
    pub(crate) aot_cache: AotStyleCache,
}

fn init_stylo_prefs() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        stylo_static_prefs::set_pref!("layout.css.text-overflow.enabled", true);
        stylo_static_prefs::set_pref!("layout.css.appearance.enabled", true);
        stylo_static_prefs::set_pref!("layout.css.has-selector.enabled", true);
        stylo_static_prefs::set_pref!("layout.css.font-variations.enabled", true);
        stylo_static_prefs::set_pref!("layout.css.word-break.break-word.enabled", true);
    });
}

impl StyleEngine {
    pub fn new(shared_lock: SharedRwLock, width: f32, height: f32, dpr: f32) -> Self {
        init_stylo_prefs();
        let media_data = MediaData {
            media_type: MediaType::screen(),
            viewport_size: Size2D::new(width, height),
            device_size: Size2D::new(width * dpr, height * dpr),
            device_pixel_ratio: Scale::new(dpr),
            quirks_mode: QuirksMode::NoQuirks,
            prefers_color_scheme: PrefersColorScheme::Light,
            primary_pointer_capabilities: PointerCapabilities::FINE | PointerCapabilities::HOVER,
            all_pointer_capabilities: PointerCapabilities::FINE | PointerCapabilities::HOVER,
        };
        let default_values = ComputedValues::initial_values_with_font_override(
            style::properties::style_structs::Font::initial_values(),
        );
        let device = Device::new(
            default_values,
            Box::new(KeelFontMetricsProvider),
            Box::from("Submit"),
            media_data,
        );
        let stylist = Stylist::new(device, QuirksMode::NoQuirks);
        let url_extra = UrlExtraData::from(Url::parse("keel://localhost/").unwrap());

        let mut engine = Self {
            stylist,
            shared_lock,
            url_extra,
            snapshots: SnapshotMap::new(),
            animations: DocumentAnimationSet::default(),
            animation_time_secs: 0.0,
            viewport_width: width,
            viewport_height: height,
            dpr,
            dark_mode: false,
            bundle_sheet: None,
            stylesheet_generation: 1,
            aot_cache: AotStyleCache::default(),
        };
        engine.add_stylesheet(UA_CSS, Origin::UserAgent);
        engine
    }

    pub fn add_author_stylesheet(&mut self, css: &str) {
        self.add_stylesheet(css, Origin::Author);
    }

    /// Replaces the tracked author bundle stylesheet in-place without touching JS or DOM state.
    pub fn set_bundle_stylesheet(&mut self, css: &str) {
        let guard = self.shared_lock.read();
        if let Some(old) = self.bundle_sheet.take() {
            self.stylist.remove_stylesheet(old, &guard);
        }
        if !css.is_empty() {
            let media = ServoArc::new(self.shared_lock.wrap(MediaList::empty()));
            let sheet = Stylesheet::from_str(
                css,
                self.url_extra.clone(),
                Origin::Author,
                media,
                self.shared_lock.clone(),
                None,
                None,
                QuirksMode::NoQuirks,
                AllowImportRules::No,
            );
            let doc_sheet = DocumentStyleSheet(ServoArc::new(sheet));
            self.stylist.append_stylesheet(doc_sheet.clone(), &guard);
            self.bundle_sheet = Some(doc_sheet);
        }
        self.stylist
            .force_stylesheet_origins_dirty(style::stylesheets::OriginSet::from(Origin::Author));
        self.stylesheet_generation = self.stylesheet_generation.wrapping_add(1);
    }

    pub fn add_stylesheet(&mut self, css: &str, origin: Origin) {
        let media = ServoArc::new(self.shared_lock.wrap(MediaList::empty()));
        let sheet = Stylesheet::from_str(
            css,
            self.url_extra.clone(),
            origin,
            media,
            self.shared_lock.clone(),
            None,
            None,
            QuirksMode::NoQuirks,
            AllowImportRules::No,
        );
        let guard = self.shared_lock.read();
        self.stylist
            .append_stylesheet(DocumentStyleSheet(ServoArc::new(sheet)), &guard);
        self.stylesheet_generation = self.stylesheet_generation.wrapping_add(1);
    }

    pub fn set_viewport(&mut self, width: f32, height: f32, dpr: f32) -> bool {
        if (self.viewport_width - width).abs() < 0.01
            && (self.viewport_height - height).abs() < 0.01
            && (self.dpr - dpr).abs() < 0.001
        {
            return false;
        }
        self.viewport_width = width;
        self.viewport_height = height;
        self.dpr = dpr;
        let guard = self.shared_lock.read();
        let _ = self
            .stylist
            .device_mut()
            .set_viewport_size(Size2D::new(width, height));
        self.stylist
            .force_stylesheet_origins_dirty(style::stylesheets::OriginSet::all());
        self.stylist.flush(&StylesheetGuards::same(&guard));
        self.stylesheet_generation = self.stylesheet_generation.wrapping_add(1);
        true
    }

    pub fn is_dark_mode(&self) -> bool {
        self.dark_mode
    }

    /// Updates Stylo's `prefers-color-scheme` media feature (`Light` / `Dark`), flushes
    /// affected stylesheets, and marks the DOM dirty for restyling.
    /// Returns `true` if the color scheme actually changed.
    pub fn set_color_scheme(&mut self, dom: &mut Dom, dark: bool) -> bool {
        if self.dark_mode == dark {
            return false;
        }
        self.dark_mode = dark;
        let scheme = if dark {
            PrefersColorScheme::Dark
        } else {
            PrefersColorScheme::Light
        };
        let guard = self.shared_lock.read();
        self.stylist.device_mut().set_color_scheme(scheme);
        self.stylist
            .force_stylesheet_origins_dirty(style::stylesheets::OriginSet::all());
        self.stylist.flush(&StylesheetGuards::same(&guard));
        self.stylesheet_generation = self.stylesheet_generation.wrapping_add(1);
        dom.mark_all_dirty();
        true
    }

    /// Advances the CSS animation/transition clock to `secs` (in seconds) and updates
    /// active `DocumentAnimationSet` states (`Pending -> Running -> Finished`).
    pub fn set_animation_time(&mut self, secs: f64) {
        self.animation_time_secs = secs;
        self.tick_animations_to(secs);
    }

    fn tick_animations_to(&self, now: f64) -> bool {
        let mut any_active_or_changed = false;
        let mut sets = self.animations.sets.write();
        for set in sets.values_mut() {
            for anim in &mut set.animations {
                if anim.state == AnimationState::Pending && now >= anim.started_at {
                    anim.state = AnimationState::Running;
                    set.dirty = true;
                    any_active_or_changed = true;
                }
                if anim.state == AnimationState::Running {
                    any_active_or_changed = true;
                    while anim.iterate_if_necessary(now) {}
                    if anim.has_ended(now) {
                        anim.state = AnimationState::Finished;
                        set.dirty = true;
                    }
                }
            }
            for tr in &mut set.transitions {
                if tr.state == AnimationState::Pending && now >= tr.start_time {
                    tr.state = AnimationState::Running;
                    set.dirty = true;
                    any_active_or_changed = true;
                }
                if tr.state == AnimationState::Running {
                    any_active_or_changed = true;
                    if tr.has_ended(now) {
                        tr.state = AnimationState::Finished;
                        set.dirty = true;
                    }
                }
            }
        }
        any_active_or_changed
    }

    /// Returns `true` if any element in the document has a running or pending CSS animation or transition.
    pub fn has_active_animations(&self) -> bool {
        let sets = self.animations.sets.read();
        sets.values().any(|s| s.needs_animation_ticks())
    }

    /// Advances all finite CSS animations/transitions past their completion time and re-resolves
    /// styles so static/offscreen renders capture settled end states (matching browsers waiting
    /// for `document.getAnimations()` to finish). Returns `true` if any styles were re-resolved.
    pub fn finish_finite_animations(&mut self, dom: &mut Dom) -> bool {
        let max_end = {
            let sets = self.animations.sets.read();
            let mut max_end: Option<f64> = None;
            for set in sets.values() {
                for anim in &set.animations {
                    if !matches!(anim.state, AnimationState::Running | AnimationState::Pending) {
                        continue;
                    }
                    if let KeyframesIterationState::Finite(current, max) = anim.iteration_state {
                        let remaining = (max - current).max(0.0);
                        let end = anim.started_at + anim.duration * remaining;
                        if end.is_finite() {
                            max_end = Some(max_end.map_or(end, |prev| prev.max(end)));
                        }
                    }
                }
                for tr in &set.transitions {
                    if !matches!(tr.state, AnimationState::Running | AnimationState::Pending) {
                        continue;
                    }
                    let end = tr.start_time + tr.property_animation.duration;
                    if end.is_finite() {
                        max_end = Some(max_end.map_or(end, |prev| prev.max(end)));
                    }
                }
            }
            max_end
        };

        let Some(end) = max_end else {
            return false;
        };
        let target = end.max(self.animation_time_secs) + 0.01;
        self.set_animation_time(target);
        dom.mark_all_dirty();
        self.resolve(dom);
        true
    }

    pub(crate) fn flush_pending_stylesheets(&mut self, dom: &mut Dom) {
        if !dom.pending_stylesheets.is_empty() {
            let pending = std::mem::take(&mut dom.pending_stylesheets);
            for css in pending {
                self.add_author_stylesheet(&css);
            }
            dom.mark_all_dirty();
        }
    }

    pub fn resolve(&mut self, dom: &mut Dom) {
        self.flush_pending_stylesheets(dom);
        self.ensure_aot_styles_compiled(dom);

        let guard = self.shared_lock.read();
        let guards = StylesheetGuards::same(&guard);
        let _invalidation = self.stylist.flush(&guards);

        let shared_context = SharedStyleContext {
            stylist: &self.stylist,
            visited_styles_enabled: false,
            options: StyleSystemOptions::default(),
            guards,
            current_time_for_animations: self.animation_time_secs,
            traversal_flags: TraversalFlags::empty(),
            snapshot_map: &self.snapshots,
            animations: self.animations.clone(),
            registered_speculative_painters: &DummyPainters,
        };

        dom.prepare_for_stylo();
        let root_el = DomElement(DomNode::from_id(dom, dom.html_id));
        let traversal = KeelTraversal {
            shared: shared_context,
            aot_entries: &self.aot_cache.entries,
            stylesheet_generation: self.stylesheet_generation,
            aot_hits: &self.aot_cache.hits,
        };
        style::thread_state::enter(style::thread_state::ThreadState::LAYOUT);
        let token = KeelTraversal::pre_traverse(root_el, traversal.shared_context());
        if token.should_traverse() {
            style::driver::traverse_dom(&traversal, token, None);
        }
        style::thread_state::exit(style::thread_state::ThreadState::LAYOUT);

        sync_taffy_styles(dom, dom.html_id, false, &self.aot_cache.entries);
    }
}

fn sync_taffy_styles(
    dom: &mut Dom,
    id: NodeId,
    parent_is_flex_or_grid: bool,
    aot_entries: &[Option<PrecompiledStyleEntry>],
) {
    let children: Vec<NodeId> = match dom.nodes.get(id) {
        Some(n) => n.children.clone(),
        None => return,
    };
    let mut is_flex_or_grid = false;
    if let Some(node) = dom.nodes.get_mut(id) {
        if matches!(node.kind, NodeKind::Element(_)) {
            if let Some(cv) = node.computed_values() {
                if let Some(entry) = node
                    .aot_style_id
                    .and_then(|sid| aot_entries.get(sid as usize))
                    .and_then(|e| e.as_ref())
                    .filter(|e| ServoArc::ptr_eq(&cv, &e.computed))
                {
                    is_flex_or_grid = entry.is_flex_or_grid;
                    node.taffy_style = if parent_is_flex_or_grid {
                        entry.taffy_style_flex_item.clone()
                    } else {
                        entry.taffy_style_block.clone()
                    };
                } else {
                    let mut taffy_style = stylo_taffy::to_taffy_style(&cv);
                    let display = cv.get_box().display;
                    is_flex_or_grid = matches!(
                        display.inside(),
                        DisplayInside::Flex | DisplayInside::Grid
                    );
                    // Inline-level elements (`inline`, `inline-block`, `inline-flex`, `inline-grid`)
                    // inside a block container shrink-wrap to their content when `width: auto`
                    // instead of stretching to 100% block width.
                    if !parent_is_flex_or_grid
                        && !taffy_style.position.is_out_of_flow()
                        && display.outside() == DisplayOutside::Inline
                        && taffy_style.size.width.is_auto()
                    {
                        taffy_style.size.width = taffy::Dimension::fit_content();
                    }
                    node.taffy_style = taffy_style;
                }
            }
        }
    }
    for c in children {
        sync_taffy_styles(dom, c, is_flex_or_grid, aot_entries);
    }
}

struct KeelTraversal<'a> {
    shared: SharedStyleContext<'a>,
    aot_entries: &'a [Option<PrecompiledStyleEntry>],
    stylesheet_generation: u64,
    aot_hits: &'a AtomicU64,
}

impl<'a, 'dom> DomTraversal<DomElement<'dom>> for KeelTraversal<'a> {
    fn process_preorder<F>(
        &self,
        context: &mut StyleContext<DomElement<'dom>>,
        node: DomNode<'dom>,
        mut note_child: F,
    ) where
        F: FnMut(DomNode<'dom>),
    {
        if let Some(el) = node.as_element() {
            let mut data = unsafe { el.ensure_data() };
            if try_apply_aot_fast_path(
                el,
                &mut data,
                self.aot_entries,
                self.stylesheet_generation,
                self.aot_hits,
                &mut note_child,
            ) {
                return;
            }
            recalc_style_at(self, context, el, &mut data, note_child);
        }
    }

    fn process_postorder(
        &self,
        _context: &mut StyleContext<DomElement<'dom>>,
        _node: DomNode<'dom>,
    ) {
    }

    fn shared_context(&self) -> &SharedStyleContext<'_> {
        &self.shared
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stylo_resolves_modern_css_layers_vars_and_taffy() {
        let mut dom = Dom::new();
        let mut engine = StyleEngine::new(dom.shared_lock.clone(), 1280.0, 800.0, 2.0);
        engine.add_author_stylesheet(
            r#"
            @layer theme, utilities;
            @layer theme {
                :root { --accent: #2563eb; --gap: 16px; }
            }
            @layer utilities {
                .flex { display: flex; }
                .gap-4 { gap: var(--gap); }
                .bg-accent { background-color: var(--accent); }
                .p-6 { padding: 24px; }
                .card:has(.badge) { border-radius: 12px; }
            }
            "#,
        );
        let card = dom.create_element("div");
        dom.set_attribute(card, "class", "flex gap-4 bg-accent p-6 card");
        let badge = dom.create_element("span");
        dom.set_attribute(badge, "class", "badge");
        dom.append_child(card, badge);
        dom.append_child(dom.body_id, card);

        engine.resolve(&mut dom);

        let node = dom.node(card).unwrap();
        assert_eq!(node.taffy_style.display, taffy::Display::Flex);
        assert_eq!(node.taffy_style.gap.width, taffy::LengthPercentage::length(16.0));
        assert_eq!(node.taffy_style.padding.left, taffy::LengthPercentage::length(24.0));
        let cv = node.computed_values().expect("computed values resolved");
        let bg = cv
            .slow_clone_background_color()
            .resolve_to_absolute(&cv.slow_clone_color());
        let srgb = bg.to_color_space(style::color::ColorSpace::Srgb);
        assert!((srgb.components.0 - (0x25 as f32 / 255.0)).abs() < 0.02);
        assert!((srgb.components.2 - (0xeb as f32 / 255.0)).abs() < 0.02);

        // Verify real Stylo computed style serialization
        assert_eq!(dom.get_computed_style_property(card, "display"), "flex");
        assert_eq!(dom.get_computed_style_property(card, "padding-left"), "24px");
        assert_eq!(dom.get_computed_style_property(card, "animation-name"), "none");
        assert_eq!(dom.get_computed_style_property(card, "visibility"), "visible");
        assert_eq!(dom.get_computed_style_property(card, "--gap").trim(), "16px");

        // Verify HTML [hidden] UA rule resolves to display: none
        let panel = dom.create_element("div");
        dom.set_attribute(panel, "hidden", "");
        dom.append_child(dom.body_id, panel);
        engine.resolve(&mut dom);
        assert_eq!(dom.get_computed_style_property(panel, "display"), "none");
        assert_eq!(dom.node(panel).unwrap().taffy_style.display, taffy::Display::None);
    }

    #[test]
    fn set_bundle_stylesheet_hot_swaps_author_css_without_recreating_dom() {
        let mut dom = Dom::new();
        let mut engine = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        let box_el = dom.create_element("div");
        dom.set_attribute(box_el, "class", "box");
        dom.append_child(dom.body_id, box_el);

        engine.set_bundle_stylesheet(
            ".box { display: flex; padding: 12px; background-color: #ff0000; }",
        );
        dom.mark_all_dirty();
        engine.resolve(&mut dom);

        assert_eq!(dom.get_computed_style_property(box_el, "display"), "flex");
        assert_eq!(dom.get_computed_style_property(box_el, "padding-left"), "12px");
        let cv1 = dom.node(box_el).unwrap().computed_values().unwrap();
        let bg1 = cv1
            .slow_clone_background_color()
            .resolve_to_absolute(&cv1.slow_clone_color())
            .to_color_space(style::color::ColorSpace::Srgb);
        assert!(bg1.components.0 > 0.9 && bg1.components.2 < 0.1);

        // Hot-swap CSS: remove `display: flex`, change padding and background color.
        engine.set_bundle_stylesheet(".box { padding: 24px; background-color: #0000ff; }");
        dom.mark_all_dirty();
        engine.resolve(&mut dom);

        assert_eq!(
            dom.get_computed_style_property(box_el, "display"),
            "block",
            "old bundle stylesheet rules should be removed on hot swap"
        );
        assert_eq!(dom.get_computed_style_property(box_el, "padding-left"), "24px");
        let cv2 = dom.node(box_el).unwrap().computed_values().unwrap();
        let bg2 = cv2
            .slow_clone_background_color()
            .resolve_to_absolute(&cv2.slow_clone_color())
            .to_color_space(style::color::ColorSpace::Srgb);
        assert!(bg2.components.0 < 0.1 && bg2.components.2 > 0.9);
    }

    #[test]
    fn ua_defaults_cover_headings_lists_forms_tables_and_normal_line_height() {
        let mut dom = Dom::new();
        let mut engine = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);

        let h1 = dom.create_element("h1");
        let h2 = dom.create_element("h2");
        let h3 = dom.create_element("h3");
        let p = dom.create_element("p");
        let ul = dom.create_element("ul");
        let bq = dom.create_element("blockquote");
        let strong = dom.create_element("strong");
        let em = dom.create_element("em");
        let a = dom.create_element("a");
        let btn = dom.create_element("button");
        let cb = dom.create_element("input");
        dom.set_attribute(cb, "type", "checkbox");
        let table = dom.create_element("table");
        let thead = dom.create_element("thead");
        let tr = dom.create_element("tr");
        let th = dom.create_element("th");
        let td = dom.create_element("td");

        for el in [h1, h2, h3, p, ul, bq, strong, em, a, btn, cb, table] {
            dom.append_child(dom.body_id, el);
        }
        dom.append_child(table, thead);
        dom.append_child(thead, tr);
        dom.append_child(tr, th);
        dom.append_child(tr, td);

        engine.resolve(&mut dom);

        // html/body use line-height: normal (not 1.5)
        assert_eq!(dom.get_computed_style_property(dom.body_id, "line-height"), "normal");

        // Headings
        assert_eq!(dom.get_computed_style_property(h1, "font-weight"), "700");
        assert_eq!(dom.get_computed_style_property(h1, "font-size"), "32px");
        assert_eq!(dom.get_computed_style_property(h2, "font-weight"), "700");
        assert_eq!(dom.get_computed_style_property(h2, "font-size"), "24px");
        assert_eq!(dom.get_computed_style_property(h3, "font-weight"), "700");

        // Block/inline typography & spacing
        assert_eq!(dom.get_computed_style_property(p, "margin-top"), "16px");
        assert_eq!(dom.get_computed_style_property(ul, "padding-left"), "40px");
        assert_eq!(dom.get_computed_style_property(bq, "margin-left"), "40px");
        assert_eq!(dom.get_computed_style_property(strong, "font-weight"), "700");
        assert_eq!(dom.get_computed_style_property(em, "font-style"), "italic");
        assert_eq!(dom.get_computed_style_property(a, "text-decoration-line"), "underline");

        // Compact button & 13x13 checkbox
        assert_eq!(dom.get_computed_style_property(btn, "padding-top"), "1px");
        assert_eq!(dom.get_computed_style_property(btn, "padding-left"), "6px");
        assert_eq!(dom.get_computed_style_property(btn, "text-align"), "center");
        assert_eq!(dom.get_computed_style_property(cb, "width"), "13px");
        assert_eq!(dom.get_computed_style_property(cb, "height"), "13px");

        // Tables
        assert_eq!(dom.get_computed_style_property(table, "display"), "table");
        assert_eq!(dom.get_computed_style_property(thead, "display"), "table-header-group");
        assert_eq!(dom.get_computed_style_property(tr, "display"), "table-row");
        assert_eq!(dom.get_computed_style_property(th, "display"), "table-cell");
        assert_eq!(dom.get_computed_style_property(th, "font-weight"), "700");
        assert_eq!(dom.get_computed_style_property(th, "text-align"), "center");
        assert_eq!(dom.get_computed_style_property(td, "display"), "table-cell");
    }

    #[test]
    fn keyframes_animation_advances_and_finishes_finite_animations() {
        let mut dom = Dom::new();
        let mut engine = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        engine.add_author_stylesheet(
            r#"
            @keyframes slide-in {
                from { transform: translateX(100%); opacity: 0; }
                to { transform: translateX(0); opacity: 1; }
            }
            .toast {
                width: 320px;
                height: 60px;
                animation: slide-in 0.3s ease-out;
            }
            "#,
        );
        let toast = dom.create_element("div");
        dom.set_attribute(toast, "class", "toast");
        dom.append_child(dom.body_id, toast);

        // At t = 0.0, entrance animation starts at `from` (opacity 0).
        engine.resolve(&mut dom);
        let op0 = dom.node(toast).unwrap().computed_values().unwrap().get_effects().opacity;
        assert!(op0 < 0.05, "expected toast opacity ~0 at t=0, got {op0}");
        assert!(engine.has_active_animations());

        // Mid-animation at t = 0.15s: opacity should interpolate between 0 and 1.
        engine.set_animation_time(0.15);
        dom.mark_all_dirty();
        engine.resolve(&mut dom);
        let op_mid = dom.node(toast).unwrap().computed_values().unwrap().get_effects().opacity;
        assert!(
            op_mid > 0.1 && op_mid < 0.99,
            "expected interpolated opacity at t=0.15s, got {op_mid}"
        );

        // Advancing past finite duration settles toast visibly at opacity 1.0.
        assert!(engine.finish_finite_animations(&mut dom));
        let op_end = dom.node(toast).unwrap().computed_values().unwrap().get_effects().opacity;
        assert!((op_end - 1.0).abs() < 0.01, "expected settled opacity 1.0, got {op_end}");
        assert!(!engine.has_active_animations());
    }

    #[test]
    fn set_color_scheme_switches_prefers_color_scheme_media_queries() {
        let mut dom = Dom::new();
        let mut engine = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        assert!(!engine.is_dark_mode());

        engine.add_author_stylesheet(
            r#"
            .surface {
                background-color: rgb(255, 255, 255);
                color: rgb(15, 23, 42);
            }
            @media (prefers-color-scheme: dark) {
                .surface {
                    background-color: rgb(15, 23, 42);
                    color: rgb(248, 250, 252);
                }
            }
            "#,
        );

        let surface = dom.create_element("div");
        dom.set_attribute(surface, "class", "surface");
        dom.append_child(dom.body_id, surface);

        engine.resolve(&mut dom);
        assert_eq!(
            dom.get_computed_style_property(surface, "background-color"),
            "rgb(255, 255, 255)"
        );
        assert_eq!(
            dom.get_computed_style_property(surface, "color"),
            "rgb(15, 23, 42)"
        );

        // No-op when already Light
        assert!(!engine.set_color_scheme(&mut dom, false));

        // Flip to Dark
        assert!(engine.set_color_scheme(&mut dom, true));
        assert!(engine.is_dark_mode());
        engine.resolve(&mut dom);
        assert_eq!(
            dom.get_computed_style_property(surface, "background-color"),
            "rgb(15, 23, 42)"
        );
        assert_eq!(
            dom.get_computed_style_property(surface, "color"),
            "rgb(248, 250, 252)"
        );

        // No-op when already Dark
        assert!(!engine.set_color_scheme(&mut dom, true));

        // Flip back to Light
        assert!(engine.set_color_scheme(&mut dom, false));
        assert!(!engine.is_dark_mode());
        engine.resolve(&mut dom);
        assert_eq!(
            dom.get_computed_style_property(surface, "background-color"),
            "rgb(255, 255, 255)"
        );
        assert_eq!(
            dom.get_computed_style_property(surface, "color"),
            "rgb(15, 23, 42)"
        );
    }

    #[test]
    fn ua_pre_list_style_and_pseudo_elements_resolve_via_stylo() {
        let mut dom = Dom::new();
        let mut engine = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        engine.add_author_stylesheet(
            r#"
            .score::after { content: "SCORE"; font-size: 13px; color: #eee4da; }
            .chevron::before { content: "❯"; font-size: 22px; }
            "#,
        );
        let pre = dom.create_element("pre");
        let ul = dom.create_element("ul");
        let ul_nested = dom.create_element("ul");
        let ol = dom.create_element("ol");
        let score = dom.create_element("div");
        dom.set_attribute(score, "class", "score");
        let chevron = dom.create_element("label");
        dom.set_attribute(chevron, "class", "chevron");

        dom.append_child(ul, ul_nested);
        for el in [pre, ul, ol, score, chevron] {
            dom.append_child(dom.body_id, el);
        }

        engine.resolve(&mut dom);

        assert_eq!(dom.get_computed_style_property(pre, "white-space-collapse"), "preserve");
        assert_eq!(dom.get_computed_style_property(pre, "text-wrap-mode"), "nowrap");
        assert_eq!(dom.get_computed_style_property(ul, "list-style-type"), "disc");
        assert_eq!(dom.get_computed_style_property(ul_nested, "list-style-type"), "circle");
        assert_eq!(dom.get_computed_style_property(ol, "list-style-type"), "decimal");

        let after_cv = dom
            .node(score)
            .unwrap()
            .pseudo_computed_values(&style::selector_parser::PseudoElement::After)
            .expect("::after pseudo style must resolve");
        assert_eq!(after_cv.get_font().font_size.computed_size().px(), 13.0);

        let before_cv = dom
            .node(chevron)
            .unwrap()
            .pseudo_computed_values(&style::selector_parser::PseudoElement::Before)
            .expect("::before pseudo style must resolve");
        assert_eq!(before_cv.get_font().font_size.computed_size().px(), 22.0);
    }
}
