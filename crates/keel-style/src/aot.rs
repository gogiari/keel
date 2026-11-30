use crate::{DummyPainters, StyleEngine};
use keel_dom::stylo_impl::{DomElement, DomNode};
use keel_dom::{Dom, FLAG_DIRTY_DESCENDANTS, NodeId};
use servo_arc::Arc as ServoArc;
use std::sync::atomic::{AtomicU64, Ordering};
use style::context::{SharedStyleContext, StyleContext, StyleSystemOptions};
use style::data::ElementDataMut;
use style::dom::{TElement, TNode};
use style::invalidation::element::restyle_hints::RestyleHint;
use style::properties::ComputedValues;
use style::shared_lock::StylesheetGuards;
use style::traversal::{DomTraversal, recalc_style_at};
use style::traversal_flags::TraversalFlags;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style_dom::ElementState;

/// Dynamic interactive pseudo-states that require full Stylo selector matching instead of
/// the static precompiled AOT Style ID fast path.
pub(crate) const AOT_FALLBACK_STATES: ElementState = ElementState::from_bits_truncate(
    ElementState::HOVER.bits()
        | ElementState::ACTIVE.bits()
        | ElementState::FOCUS.bits()
        | ElementState::FOCUSRING.bits()
        | ElementState::FOCUS_WITHIN.bits()
        | ElementState::DISABLED.bits()
        | ElementState::CHECKED.bits(),
);

/// Real Stylo 0.24 `ComputedValues` and pre-converted `taffy::Style` cached for a
/// `(tag, class_name)` style ID at a specific author stylesheet generation.
#[derive(Clone)]
pub struct PrecompiledStyleEntry {
    pub tag: String,
    pub class_name: String,
    pub computed: ServoArc<ComputedValues>,
    pub pseudos: style::data::EagerPseudoStyles,
    pub taffy_style_block: taffy::Style<stylo_taffy::Atom>,
    pub taffy_style_flex_item: taffy::Style<stylo_taffy::Atom>,
    pub is_flex_or_grid: bool,
    pub has_animations: bool,
    pub stylesheet_generation: u64,
}

// SAFETY: `PrecompiledStyleEntry` is immutable after construction and read-only during
// Stylo traversal (matching `keel_dom::Node`'s `Sync`/`Send` contract for `taffy::Style`).
unsafe impl Sync for PrecompiledStyleEntry {}
unsafe impl Send for PrecompiledStyleEntry {}

impl PrecompiledStyleEntry {
    pub(crate) fn from_computed(
        tag: String,
        class_name: String,
        computed: ServoArc<ComputedValues>,
        pseudos: style::data::EagerPseudoStyles,
        has_animations: bool,
        stylesheet_generation: u64,
    ) -> Self {
        let taffy_style_flex_item = stylo_taffy::to_taffy_style(&computed);
        let display = computed.get_box().display;
        let is_flex_or_grid = matches!(display.inside(), DisplayInside::Flex | DisplayInside::Grid);
        let mut taffy_style_block = taffy_style_flex_item.clone();
        if !taffy_style_block.position.is_out_of_flow()
            && display.outside() == DisplayOutside::Inline
            && taffy_style_block.size.width.is_auto()
        {
            taffy_style_block.size.width = taffy::Dimension::fit_content();
        }
        Self {
            tag,
            class_name,
            computed,
            pseudos,
            taffy_style_block,
            taffy_style_flex_item,
            is_flex_or_grid,
            has_animations,
            stylesheet_generation,
        }
    }
}

#[derive(Default)]
pub(crate) struct AotStyleCache {
    pub(crate) entries: Vec<Option<PrecompiledStyleEntry>>,
    pub(crate) compiled_generation: u64,
    pub(crate) hits: AtomicU64,
}

impl AotStyleCache {
    pub(crate) fn invalidate_if_stale(&mut self, current_gen: u64) {
        if self.compiled_generation != current_gen {
            self.entries.clear();
            self.compiled_generation = current_gen;
        }
    }

    pub(crate) fn precompiled_count(&self) -> usize {
        self.entries.iter().filter(|e| e.is_some()).count()
    }

    pub(crate) fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
}

/// Minimal Stylo traversal that resolves only `html -> body -> probe_ids` so precompiling
/// AOT style IDs uses 100% real Stylo 0.24 without traversing unrelated user DOM nodes.
struct ProbeTraversal<'a> {
    shared: SharedStyleContext<'a>,
    html_id: NodeId,
    body_id: NodeId,
    probe_ids: &'a [NodeId],
}

impl<'a, 'dom> DomTraversal<DomElement<'dom>> for ProbeTraversal<'a> {
    fn process_preorder<F>(
        &self,
        context: &mut StyleContext<DomElement<'dom>>,
        node: DomNode<'dom>,
        mut note_child: F,
    ) where
        F: FnMut(DomNode<'dom>),
    {
        let Some(el) = node.as_element() else {
            return;
        };
        let nid = el.node().id;
        let mut data = unsafe { el.ensure_data() };
        if nid == self.html_id {
            let mut noted_body = false;
            recalc_style_at(self, context, el, &mut data, |child| {
                if child.node().id == self.body_id && !noted_body {
                    noted_body = true;
                    note_child(child);
                }
            });
            if !noted_body {
                note_child(DomNode::from_id(el.0.dom(), self.body_id));
            }
        } else if nid == self.body_id {
            let mut noted_probes: Vec<NodeId> = Vec::with_capacity(self.probe_ids.len());
            recalc_style_at(self, context, el, &mut data, |child| {
                let cid = child.node().id;
                if self.probe_ids.contains(&cid) && !noted_probes.contains(&cid) {
                    noted_probes.push(cid);
                    note_child(child);
                }
            });
            for &pid in self.probe_ids {
                if !noted_probes.contains(&pid) {
                    note_child(DomNode::from_id(el.0.dom(), pid));
                }
            }
        } else if self.probe_ids.contains(&nid) {
            recalc_style_at(self, context, el, &mut data, |_| {});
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

/// Attempts the O(1) precompiled AOT Style ID fast path for `el`.
/// Returns `true` if `el`'s `ComputedValues` were populated directly from the precompiled
/// Stylo cache (skipping selector matching and cascade), or `false` to fall through to
/// full Stylo `recalc_style_at`.
#[inline]
pub(crate) fn try_apply_aot_fast_path<'dom, F>(
    el: DomElement<'dom>,
    data: &mut ElementDataMut<'_>,
    aot_entries: &[Option<PrecompiledStyleEntry>],
    stylesheet_generation: u64,
    aot_hits: &AtomicU64,
    note_child: &mut F,
) -> bool
where
    F: FnMut(DomNode<'dom>),
{
    // If already styled and clean, let Stylo's standard traversal skip it without counting a hit.
    if data.has_styles() && data.hint.is_empty() {
        return false;
    }

    let node = el.node();
    let Some(sid) = node.aot_style_id else {
        return false;
    };
    let elem = el.element();
    if elem.inline_style.is_some()
        || elem.state.intersects(AOT_FALLBACK_STATES)
        || elem.get_attr("hidden").is_some()
    {
        return false;
    }

    let Some(entry) = aot_entries.get(sid as usize).and_then(|e| e.as_ref()) else {
        return false;
    };
    if entry.stylesheet_generation != stylesheet_generation || entry.has_animations {
        return false;
    }

    data.styles.primary = Some(ServoArc::clone(&entry.computed));
    data.styles.pseudos = entry.pseudos.clone();
    data.hint = RestyleHint::empty();
    aot_hits.fetch_add(1, Ordering::Relaxed);
    unsafe {
        el.unset_dirty_descendants();
    }

    for child in el.traversal_children() {
        if let Some(child_el) = child.as_element() {
            let needs_visit = !child_el.has_data()
                || child_el.has_dirty_descendants()
                || child_el
                    .borrow_data()
                    .is_some_and(|d| !d.has_styles() || !d.hint.is_empty());
            if needs_visit {
                note_child(child);
            }
        }
    }
    true
}

impl StyleEngine {
    /// Registers `(tag, class_name)` in `dom` and eagerly compiles its `ComputedValues`
    /// and `taffy::Style` through real Stylo 0.24, returning its `style_id`.
    pub fn precompile_style(&mut self, dom: &mut Dom, tag: &str, class_name: &str) -> u32 {
        let style_id = dom.register_aot_style(tag, class_name);
        self.flush_pending_stylesheets(dom);
        self.aot_cache.invalidate_if_stale(self.stylesheet_generation);

        let needs_compile = self
            .aot_cache
            .entries
            .get(style_id as usize)
            .and_then(|e| e.as_ref())
            .is_none_or(|e| e.stylesheet_generation != self.stylesheet_generation);
        if needs_compile {
            self.compile_aot_style_ids(dom, &[style_id]);
        }
        style_id
    }

    /// Number of valid precompiled AOT style entries cached for the current stylesheet generation.
    pub fn precompiled_style_count(&self) -> usize {
        if self.aot_cache.compiled_generation != self.stylesheet_generation {
            return 0;
        }
        self.aot_cache.precompiled_count()
    }

    /// Cumulative number of O(1) AOT style cache hits across `StyleEngine::resolve()` calls.
    pub fn aot_cache_hits(&self) -> u64 {
        self.aot_cache.hits()
    }

    /// Ensures every AOT style ID registered in `dom` is compiled for the current stylesheet
    /// generation using real Stylo 0.24. Automatically invalidates and re-compiles on HMR CSS swaps.
    pub(crate) fn ensure_aot_styles_compiled(&mut self, dom: &mut Dom) {
        let total = dom.aot_style_specs().len();
        if total == 0 {
            return;
        }
        self.aot_cache.invalidate_if_stale(self.stylesheet_generation);
        if self.aot_cache.entries.len() < total {
            self.aot_cache.entries.resize(total, None);
        }
        let mut missing = Vec::new();
        for sid in 0..total {
            if self.aot_cache.entries[sid]
                .as_ref()
                .is_none_or(|e| e.stylesheet_generation != self.stylesheet_generation)
            {
                missing.push(sid as u32);
            }
        }
        if !missing.is_empty() {
            self.compile_aot_style_ids(dom, &missing);
        }
    }

    fn compile_aot_style_ids(&mut self, dom: &mut Dom, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }

        let prev_gen = dom.generation;
        let html_was_dirty = dom.nodes[dom.html_id].flag(FLAG_DIRTY_DESCENDANTS);
        let body_was_dirty = dom.nodes[dom.body_id].flag(FLAG_DIRTY_DESCENDANTS);

        let mut probes: Vec<(u32, NodeId, String, String)> = Vec::with_capacity(ids.len());
        let mut probe_ids: Vec<NodeId> = Vec::with_capacity(ids.len());
        for &sid in ids {
            let Some(spec) = dom.aot_style_spec(sid).cloned() else {
                continue;
            };
            let probe_id = dom.create_element(&spec.tag);
            if !spec.class_name.is_empty() {
                dom.set_attribute(probe_id, "class", &spec.class_name);
            }
            dom.append_child(dom.body_id, probe_id);
            probe_ids.push(probe_id);
            probes.push((sid, probe_id, spec.tag, spec.class_name));
        }

        if probes.is_empty() {
            return;
        }

        {
            let guard = self.shared_lock.read();
            let guards = StylesheetGuards::same(&guard);
            let _ = self.stylist.flush(&guards);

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
            let traversal = ProbeTraversal {
                shared: shared_context,
                html_id: dom.html_id,
                body_id: dom.body_id,
                probe_ids: &probe_ids,
            };
            style::thread_state::enter(style::thread_state::ThreadState::LAYOUT);
            let token = ProbeTraversal::pre_traverse(root_el, traversal.shared_context());
            if token.should_traverse() {
                style::driver::traverse_dom(&traversal, token, None);
            }
            style::thread_state::exit(style::thread_state::ThreadState::LAYOUT);
        }

        let current_gen = self.stylesheet_generation;
        for (sid, probe_id, tag, class_name) in probes {
            let opaque = DomNode::from_id(dom, probe_id).opaque();
            let anim_key = style::animation::AnimationSetKey::new_for_non_pseudo(opaque);
            let has_animations = {
                let mut sets = self.animations.sets.write();
                sets.remove(&anim_key).is_some()
            };
            if let Some(node) = dom.node(probe_id)
                && let Some(cv) = node.computed_values()
            {
                let pseudos = node.stylo_data.borrow().styles.pseudos.clone();
                let idx = sid as usize;
                if self.aot_cache.entries.len() <= idx {
                    self.aot_cache.entries.resize(idx + 1, None);
                }
                self.aot_cache.entries[idx] = Some(PrecompiledStyleEntry::from_computed(
                    tag,
                    class_name,
                    cv,
                    pseudos,
                    has_animations,
                    current_gen,
                ));
            }
            dom.remove_child(dom.body_id, probe_id);
            dom.reclaim_if_detached(probe_id);
        }

        if html_was_dirty {
            dom.nodes[dom.html_id].set_flag(FLAG_DIRTY_DESCENDANTS);
        } else {
            dom.nodes[dom.html_id].unset_flag(FLAG_DIRTY_DESCENDANTS);
        }
        if body_was_dirty {
            dom.nodes[dom.body_id].set_flag(FLAG_DIRTY_DESCENDANTS);
        } else {
            dom.nodes[dom.body_id].unset_flag(FLAG_DIRTY_DESCENDANTS);
        }
        dom.generation = prev_gen;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_dom::{AotTemplate, TemplateNode};

    #[test]
    fn aot_precompiled_styles_resolve_through_real_stylo_with_cache_hits_and_fallbacks() {
        let mut dom = Dom::new();
        let mut engine = StyleEngine::new(dom.shared_lock.clone(), 1024.0, 768.0, 2.0);
        engine.set_bundle_stylesheet(
            r#"
            @layer theme, utilities;
            @layer theme { :root { --row-bg: #1e293b; --active-bg: #2563eb; } }
            @layer utilities {
                .row { display: flex; padding: 12px; background-color: var(--row-bg); }
                .row-active { display: flex; padding: 16px; background-color: var(--active-bg); }
                .row:hover { background-color: #ff0000; }
            }
            "#,
        );

        let sid_idle = engine.precompile_style(&mut dom, "div", "row");
        let sid_active = engine.precompile_style(&mut dom, "div", "row-active");
        assert_eq!(engine.precompiled_style_count(), 2);
        assert_eq!(engine.precompile_style(&mut dom, "div", "row"), sid_idle);

        let tmpl = AotTemplate::new(TemplateNode::Element {
            tag: "div".into(),
            is_svg: false,
            attrs: vec![],
            class: None,
            aot_style_id: Some(sid_idle),
            slot_idx: Some(0),
            children: vec![TemplateNode::text("Row", Some(1))],
        });
        let tid = dom.register_template(tmpl);

        // Instantiate 10 rows and resolve via O(1) AOT fast path.
        let mut insts = Vec::new();
        for _ in 0..10 {
            insts.push(dom.instantiate_template(tid, dom.body_id).unwrap());
        }
        engine.resolve(&mut dom);

        assert!(
            engine.aot_cache_hits() >= 10,
            "expected >= 10 AOT cache hits, got {}",
            engine.aot_cache_hits()
        );
        let row0 = dom.slot_node_id(insts[0], 0).unwrap();
        assert_eq!(dom.get_computed_style_property(row0, "display"), "flex");
        assert_eq!(dom.get_computed_style_property(row0, "padding-left"), "12px");
        assert_eq!(dom.node(row0).unwrap().taffy_style.display, taffy::Display::Flex);

        // Switching style_id hits O(1) cache for sid_active.
        let hits_before = engine.aot_cache_hits();
        assert!(dom.patch_slot_style_id(insts[0], 0, sid_active));
        engine.resolve(&mut dom);
        assert!(engine.aot_cache_hits() > hits_before);
        assert_eq!(dom.get_computed_style_property(row0, "padding-left"), "16px");

        // :hover falls through automatically to full Stylo cascade!
        let row1 = dom.slot_node_id(insts[1], 0).unwrap();
        dom.set_element_state(row1, ElementState::HOVER, true);
        engine.resolve(&mut dom);
        let cv_hover = dom.node(row1).unwrap().computed_values().unwrap();
        let bg_hover = cv_hover
            .slow_clone_background_color()
            .resolve_to_absolute(&cv_hover.slow_clone_color())
            .to_color_space(style::color::ColorSpace::Srgb);
        assert!(
            bg_hover.components.0 > 0.9 && bg_hover.components.2 < 0.1,
            "hovered AOT node must fall through to full Stylo :hover rule"
        );

        // Inline style also falls through to full Stylo cascade!
        let row2 = dom.slot_node_id(insts[2], 0).unwrap();
        dom.set_attribute(row2, "style", "padding: 40px;");
        engine.resolve(&mut dom);
        assert_eq!(dom.get_computed_style_property(row2, "padding-left"), "40px");

        // HMR CSS hot-swap (`set_bundle_stylesheet`) automatically invalidates and re-resolves!
        engine.set_bundle_stylesheet(
            ".row { display: block; padding: 28px; background-color: #00ff00; } .row-active { display: flex; padding: 32px; }",
        );
        dom.mark_all_dirty();
        engine.resolve(&mut dom);
        let row3 = dom.slot_node_id(insts[3], 0).unwrap();
        assert_eq!(dom.get_computed_style_property(row3, "display"), "block");
        assert_eq!(dom.get_computed_style_property(row3, "padding-left"), "28px");
        assert_eq!(dom.get_computed_style_property(row0, "padding-left"), "32px");
    }
}
