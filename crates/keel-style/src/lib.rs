use euclid::{Scale, Size2D};
use keel_dom::stylo_impl::{DomElement, DomNode};
use keel_dom::{Dom, NodeId, NodeKind};
use servo_arc::Arc as ServoArc;
use style::animation::DocumentAnimationSet;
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
use style::values::specified::font::QueryFontMetricsFlags;
use url::Url;

const UA_CSS: &str = r#"
html, body {
    display: block;
    margin: 0;
    padding: 0;
    font-family: sans-serif;
    font-size: 16px;
    line-height: 1.5;
    color: #0f172a;
    background-color: #ffffff;
}
head, style, script, meta, link, title, template {
    display: none;
}
[hidden] {
    display: none !important;
}
div, section, main, header, footer, nav, article, aside, p, h1, h2, h3, h4, h5, h6, ul, ol, li, form, dialog, fieldset, hr {
    display: block;
}
span, a, strong, em, b, i, small, code, label {
    display: inline;
}
svg {
    display: inline-block;
}
button {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
    box-sizing: border-box;
    border: 1px solid #cbd5e1;
    background-color: #f8fafc;
    color: #0f172a;
    padding: 6px 12px;
    font-size: 14px;
}
input, textarea, select {
    display: inline-block;
    box-sizing: border-box;
    border: 1px solid #cbd5e1;
    background-color: #ffffff;
    color: #0f172a;
    padding: 6px 10px;
    font-size: 14px;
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

struct DummyPainters;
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
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub dpr: f32,
    bundle_sheet: Option<DocumentStyleSheet>,
}

impl StyleEngine {
    pub fn new(shared_lock: SharedRwLock, width: f32, height: f32, dpr: f32) -> Self {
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
            viewport_width: width,
            viewport_height: height,
            dpr,
            bundle_sheet: None,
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
        true
    }

    pub fn resolve(&mut self, dom: &mut Dom) {
        if !dom.pending_stylesheets.is_empty() {
            let pending = std::mem::take(&mut dom.pending_stylesheets);
            for css in pending {
                self.add_author_stylesheet(&css);
            }
            dom.mark_all_dirty();
        }

        let guard = self.shared_lock.read();
        let guards = StylesheetGuards::same(&guard);
        let _invalidation = self.stylist.flush(&guards);

        let shared_context = SharedStyleContext {
            stylist: &self.stylist,
            visited_styles_enabled: false,
            options: StyleSystemOptions::default(),
            guards,
            current_time_for_animations: 0.0,
            traversal_flags: TraversalFlags::empty(),
            snapshot_map: &self.snapshots,
            animations: self.animations.clone(),
            registered_speculative_painters: &DummyPainters,
        };

        dom.prepare_for_stylo();
        let root_el = DomElement(DomNode::from_id(dom, dom.html_id));
        let traversal = KeelTraversal {
            shared: shared_context,
        };
        style::thread_state::enter(style::thread_state::ThreadState::LAYOUT);
        let token = KeelTraversal::pre_traverse(root_el, traversal.shared_context());
        if token.should_traverse() {
            style::driver::traverse_dom(&traversal, token, None);
        }
        style::thread_state::exit(style::thread_state::ThreadState::LAYOUT);

        sync_taffy_styles(dom, dom.html_id);
    }
}

fn sync_taffy_styles(dom: &mut Dom, id: NodeId) {
    let children: Vec<NodeId> = match dom.nodes.get(id) {
        Some(n) => n.children.clone(),
        None => return,
    };
    if let Some(node) = dom.nodes.get_mut(id) {
        if matches!(node.kind, NodeKind::Element(_)) {
            if let Some(cv) = node.computed_values() {
                node.taffy_style = stylo_taffy::to_taffy_style(&cv);
            }
        }
    }
    for c in children {
        sync_taffy_styles(dom, c);
    }
}

struct KeelTraversal<'a> {
    shared: SharedStyleContext<'a>,
}

impl<'a, 'dom> DomTraversal<DomElement<'dom>> for KeelTraversal<'a> {
    fn process_preorder<F>(
        &self,
        context: &mut StyleContext<DomElement<'dom>>,
        node: DomNode<'dom>,
        note_child: F,
    ) where
        F: FnMut(DomNode<'dom>),
    {
        if let Some(el) = node.as_element() {
            let mut data = unsafe { el.ensure_data() };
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
}
