use crate::{
    Attr, Dom, ElementNode, FLAG_DIRTY_DESCENDANTS, FLAG_HAS_STYLO_DATA, FLAG_IN_DOCUMENT,
    FLAG_IS_SVG, Node, NodeId, NodeKind,
};
use slab::Slab;
use std::collections::HashMap;
use style::invalidation::element::restyle_hints::RestyleHint;
use style::properties::parse_style_attribute;
use style::shared_lock::SharedRwLock;
use style::stylesheets::UrlExtraData;
use style::values::AtomIdent;
use style_dom::ElementState;
use web_atoms::LocalName;

/// Declarative compile-time template node materialized directly into `Dom`'s `Slab<Node>`.
#[derive(Debug, Clone)]
pub enum TemplateNode {
    Element {
        tag: String,
        is_svg: bool,
        attrs: Vec<(String, String)>,
        class: Option<String>,
        aot_style_id: Option<u32>,
        slot_idx: Option<u16>,
        children: Vec<TemplateNode>,
    },
    Text {
        initial: String,
        slot_idx: Option<u16>,
    },
    Comment {
        initial: String,
        slot_idx: Option<u16>,
    },
}

impl TemplateNode {
    pub fn element(tag: impl Into<String>) -> Self {
        Self::Element {
            tag: tag.into(),
            is_svg: false,
            attrs: Vec::new(),
            class: None,
            aot_style_id: None,
            slot_idx: None,
            children: Vec::new(),
        }
    }

    pub fn text(initial: impl Into<String>, slot_idx: Option<u16>) -> Self {
        Self::Text {
            initial: initial.into(),
            slot_idx,
        }
    }

    pub fn comment(initial: impl Into<String>, slot_idx: Option<u16>) -> Self {
        Self::Comment {
            initial: initial.into(),
            slot_idx,
        }
    }

    fn max_slot_plus_one(&self) -> usize {
        match self {
            TemplateNode::Element {
                slot_idx, children, ..
            } => {
                let mut m = slot_idx.map(|s| s as usize + 1).unwrap_or(0);
                for c in children {
                    m = m.max(c.max_slot_plus_one());
                }
                m
            }
            TemplateNode::Text { slot_idx, .. } | TemplateNode::Comment { slot_idx, .. } => {
                slot_idx.map(|s| s as usize + 1).unwrap_or(0)
            }
        }
    }
}

/// A declarative static DOM subtree template with dense dynamic slot indices.
#[derive(Debug, Clone)]
pub struct AotTemplate {
    pub root: TemplateNode,
    pub slot_count: usize,
}

impl AotTemplate {
    pub fn new(root: TemplateNode) -> Self {
        let slot_count = root.max_slot_plus_one();
        Self { root, slot_count }
    }
}

/// Pre-registered `(tag, class_name)` entry resolved into real Stylo `ComputedValues` by `StyleEngine`.
#[derive(Debug, Clone)]
pub struct AotStyleSpec {
    pub tag: String,
    pub class_name: String,
    pub classes: Vec<AtomIdent>,
}

/// Live instantiated template recorded in `Dom::aot.instances`.
#[derive(Debug)]
pub struct AotInstance {
    pub root_node: NodeId,
    pub slots: Vec<NodeId>,
}

#[derive(Debug, Clone)]
enum CompiledNodeKind {
    Element {
        tag: LocalName,
        raw_tag: String,
        is_svg: bool,
        attrs: Vec<Attr>,
        id_attr: Option<AtomIdent>,
        classes: Vec<AtomIdent>,
        inline_style_raw: Option<String>,
        state: ElementState,
        input_value: String,
        aot_style_id: Option<u32>,
    },
    Text(String),
    Comment(String),
}

#[derive(Debug, Clone)]
struct CompiledNode {
    /// Index of parent node within `CompiledTemplate::nodes`, or `None` for the template root.
    parent_rel: Option<usize>,
    slot_idx: Option<u16>,
    kind: CompiledNodeKind,
}

#[derive(Debug, Clone)]
struct CompiledTemplate {
    nodes: Vec<CompiledNode>,
    slot_count: usize,
}

/// Arena-owned AOT registry storing compiled static templates, live instances, and style specs.
#[derive(Default)]
pub struct AotRegistry {
    templates: Vec<CompiledTemplate>,
    instances: Slab<AotInstance>,
    styles: Vec<AotStyleSpec>,
    style_lookup: HashMap<(String, String), u32>,
}

impl AotRegistry {
    pub fn template_count(&self) -> usize {
        self.templates.len()
    }

    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }

    pub fn style_count(&self) -> usize {
        self.styles.len()
    }
}

fn compile_node(
    node: &TemplateNode,
    parent_rel: Option<usize>,
    styles: &[AotStyleSpec],
    out: &mut Vec<CompiledNode>,
) {
    let my_idx = out.len();
    match node {
        TemplateNode::Element {
            tag,
            is_svg,
            attrs,
            class,
            aot_style_id,
            slot_idx,
            children,
        } => {
            let lower_tag = tag.to_ascii_lowercase();
            let mut compiled_attrs: Vec<Attr> = Vec::with_capacity(attrs.len() + 1);
            let mut id_attr = None;
            let mut class_raw: Option<String> = class.clone();
            let mut inline_style_raw: Option<String> = None;
            let mut state = ElementState::empty();
            let mut input_value = String::new();

            for (raw_k, v) in attrs {
                let lower_k = raw_k.to_ascii_lowercase();
                match lower_k.as_str() {
                    "id" => {
                        id_attr = if v.is_empty() {
                            None
                        } else {
                            Some(AtomIdent::from(v.as_str()))
                        };
                    }
                    "class" => {
                        if class_raw.is_none() {
                            class_raw = Some(v.clone());
                        }
                    }
                    "style" => {
                        inline_style_raw = Some(v.clone());
                    }
                    "value" => {
                        input_value = v.clone();
                    }
                    "disabled" => {
                        state.insert(ElementState::DISABLED);
                    }
                    "checked" => {
                        state.insert(ElementState::CHECKED);
                    }
                    _ => {}
                }
                if let Some(existing) = compiled_attrs.iter_mut().find(|a| a.raw_name == lower_k) {
                    existing.value = v.clone();
                } else {
                    compiled_attrs.push(Attr {
                        name: LocalName::from(lower_k.as_str()),
                        raw_name: lower_k,
                        value: v.clone(),
                    });
                }
            }

            // If a precompiled style ID is attached and no explicit class was supplied,
            // inherit the spec's class string so fallback Stylo / :hover / DevTools match 1:1.
            let effective_style_id = if inline_style_raw.is_some() {
                None
            } else {
                *aot_style_id
            };
            if class_raw.is_none() {
                if let Some(sid) = effective_style_id {
                    if let Some(spec) = styles.get(sid as usize) {
                        if !spec.class_name.is_empty() {
                            class_raw = Some(spec.class_name.clone());
                        }
                    }
                }
            }

            let classes: Vec<AtomIdent> = if let Some(ref cls) = class_raw {
                if !compiled_attrs.iter().any(|a| a.raw_name == "class") {
                    compiled_attrs.push(Attr {
                        name: LocalName::from("class"),
                        raw_name: "class".to_string(),
                        value: cls.clone(),
                    });
                }
                cls.split_ascii_whitespace().map(AtomIdent::from).collect()
            } else {
                Vec::new()
            };

            out.push(CompiledNode {
                parent_rel,
                slot_idx: *slot_idx,
                kind: CompiledNodeKind::Element {
                    tag: LocalName::from(lower_tag.as_str()),
                    raw_tag: lower_tag,
                    is_svg: *is_svg,
                    attrs: compiled_attrs,
                    id_attr,
                    classes,
                    inline_style_raw,
                    state,
                    input_value,
                    aot_style_id: effective_style_id,
                },
            });

            for child in children {
                compile_node(child, Some(my_idx), styles, out);
            }
        }
        TemplateNode::Text { initial, slot_idx } => {
            out.push(CompiledNode {
                parent_rel,
                slot_idx: *slot_idx,
                kind: CompiledNodeKind::Text(initial.clone()),
            });
        }
        TemplateNode::Comment { initial, slot_idx } => {
            out.push(CompiledNode {
                parent_rel,
                slot_idx: *slot_idx,
                kind: CompiledNodeKind::Comment(initial.clone()),
            });
        }
    }
}

fn parse_inline_style(
    raw: &str,
    url_extra: &UrlExtraData,
    shared_lock: &SharedRwLock,
) -> servo_arc::Arc<style::shared_lock::Locked<style::properties::PropertyDeclarationBlock>> {
    let block = parse_style_attribute(
        raw,
        url_extra,
        None,
        style::context::QuirksMode::NoQuirks,
        style::stylesheets::CssRuleType::Style,
    );
    servo_arc::Arc::new(shared_lock.wrap(block))
}

impl Dom {
    /// Registers or deduplicates a `(tag, class_name)` pair in the DOM's AOT style table.
    /// `StyleEngine` lazily (or eagerly via `precompile_style`) resolves each ID through real Stylo 0.24.
    pub fn register_aot_style(&mut self, tag: &str, class_name: &str) -> u32 {
        let lower_tag = tag.to_ascii_lowercase();
        let key = (lower_tag.clone(), class_name.to_string());
        if let Some(&existing) = self.aot.style_lookup.get(&key) {
            return existing;
        }
        let id = self.aot.styles.len() as u32;
        let classes = class_name
            .split_ascii_whitespace()
            .map(AtomIdent::from)
            .collect();
        self.aot.styles.push(AotStyleSpec {
            tag: lower_tag,
            class_name: class_name.to_string(),
            classes,
        });
        self.aot.style_lookup.insert(key, id);
        id
    }

    #[inline]
    pub fn aot_style_spec(&self, style_id: u32) -> Option<&AotStyleSpec> {
        self.aot.styles.get(style_id as usize)
    }

    #[inline]
    pub fn aot_style_specs(&self) -> &[AotStyleSpec] {
        &self.aot.styles
    }

    /// Registers a static AOT template and returns its compact `TemplateId`.
    pub fn register_template(&mut self, template: AotTemplate) -> u32 {
        let computed_slots = template.root.max_slot_plus_one();
        let slot_count = template.slot_count.max(computed_slots);
        let mut nodes = Vec::new();
        compile_node(&template.root, None, &self.aot.styles, &mut nodes);
        let id = self.aot.templates.len() as u32;
        self.aot.templates.push(CompiledTemplate { nodes, slot_count });
        id
    }

    /// Materializes an entire static template subtree directly in `Slab<Node>` in ONE call,
    /// creating ZERO JS DOM wrappers and recording only dynamic slot `NodeId`s.
    pub fn instantiate_template(
        &mut self,
        template_id: u32,
        parent: NodeId,
    ) -> Result<u32, String> {
        if !self.nodes.contains(parent) {
            return Err(format!("instantiate_template: invalid parent node {parent}"));
        }
        let compiled = self
            .aot
            .templates
            .get(template_id as usize)
            .ok_or_else(|| format!("instantiate_template: unknown template_id {template_id}"))?
            .clone();

        if compiled.nodes.is_empty() {
            return Err(format!("instantiate_template: template {template_id} is empty"));
        }

        let parent_in_doc = self.nodes[parent].flag(FLAG_IN_DOCUMENT);
        self.nodes.reserve(compiled.nodes.len());

        let mut local_ids: Vec<NodeId> = Vec::with_capacity(compiled.nodes.len());
        let mut slots: Vec<NodeId> = vec![usize::MAX; compiled.slot_count];

        for cn in &compiled.nodes {
            let kind = match &cn.kind {
                CompiledNodeKind::Element {
                    tag,
                    raw_tag,
                    attrs,
                    id_attr,
                    classes,
                    inline_style_raw,
                    state,
                    input_value,
                    ..
                } => {
                    let inline_style = inline_style_raw
                        .as_deref()
                        .map(|raw| parse_inline_style(raw, &self.url_extra_data, &self.shared_lock));
                    NodeKind::Element(ElementNode {
                        tag: tag.clone(),
                        raw_tag: raw_tag.clone(),
                        attrs: attrs.clone(),
                        id_attr: id_attr.clone(),
                        classes: classes.clone(),
                        inline_style,
                        inline_style_raw: inline_style_raw.clone().unwrap_or_default(),
                        state: *state,
                        input_value: input_value.clone(),
                    })
                }
                CompiledNodeKind::Text(s) => NodeKind::Text(s.clone()),
                CompiledNodeKind::Comment(s) => NodeKind::Comment(s.clone()),
            };

            let entry = self.nodes.vacant_entry();
            let id = entry.key();
            let mut node = Node::new(id, kind);
            if let CompiledNodeKind::Element {
                is_svg,
                aot_style_id,
                ..
            } = &cn.kind
            {
                if *is_svg {
                    node.set_flag(FLAG_IS_SVG);
                }
                node.aot_style_id = *aot_style_id;
            }
            if parent_in_doc {
                node.set_flag(FLAG_IN_DOCUMENT);
            }
            node.set_flag(FLAG_DIRTY_DESCENDANTS);
            entry.insert(node);

            let parent_id = match cn.parent_rel {
                Some(rel) => local_ids[rel],
                None => parent,
            };

            // Link into parent's child list and sibling pointers in O(1).
            let prev = self.nodes[parent_id].children.last().copied();
            if let Some(prev_id) = prev {
                self.nodes[prev_id].next_sibling = Some(id);
            }
            self.nodes[parent_id].children.push(id);
            {
                let n = &mut self.nodes[id];
                n.parent = Some(parent_id);
                n.prev_sibling = prev;
                n.next_sibling = None;
            }

            if let Some(slot_idx) = cn.slot_idx {
                let s = slot_idx as usize;
                if s < slots.len() {
                    slots[s] = id;
                }
            }

            local_ids.push(id);
        }

        let root_node = local_ids[0];
        self.mark_dirty_up(parent);
        self.bump();

        let inst_id = self.aot.instances.insert(AotInstance { root_node, slots });
        Ok(inst_id as u32)
    }

    /// Detaches and reclaims an AOT template instance's subtree and frees its instance slot.
    pub fn dispose_template_instance(&mut self, instance_id: u32) {
        let Some(inst) = self.aot.instances.try_remove(instance_id as usize) else {
            return;
        };
        if self.nodes.contains(inst.root_node) {
            self.detach(inst.root_node);
            self.reclaim_if_detached(inst.root_node);
        }
    }

    /// Returns the arena `NodeId` backing `(instance_id, slot_idx)` so event listeners
    /// and React/Radix portals can attach directly to AOT slots on the same Arena DOM.
    #[inline]
    pub fn slot_node_id(&self, instance_id: u32, slot_idx: u32) -> Option<NodeId> {
        let inst = self.aot.instances.get(instance_id as usize)?;
        let &nid = inst.slots.get(slot_idx as usize)?;
        if nid == usize::MAX || !self.nodes.contains(nid) {
            return None;
        }
        Some(nid)
    }

    #[inline]
    pub fn aot_instance_root(&self, instance_id: u32) -> Option<NodeId> {
        let inst = self.aot.instances.get(instance_id as usize)?;
        self.nodes.contains(inst.root_node).then_some(inst.root_node)
    }

    #[inline]
    pub fn aot_instance_count(&self) -> usize {
        self.aot.instances.len()
    }

    /// O(1) fine-grained text patch with zero wrapper allocation and no-op short-circuit.
    pub fn patch_slot_text(&mut self, instance_id: u32, slot_idx: u32, text: &str) -> bool {
        let Some(nid) = self.slot_node_id(instance_id, slot_idx) else {
            return false;
        };
        let parent_to_dirty = {
            let node = &mut self.nodes[nid];
            match &mut node.kind {
                NodeKind::Text(s) | NodeKind::Comment(s) => {
                    if s.as_str() == text {
                        return true;
                    }
                    s.clear();
                    s.push_str(text);
                    node.parent
                }
                NodeKind::Element(_) => {
                    // Fast path: element with a single text child -> mutate text in-place.
                    if node.children.len() == 1 {
                        let child_id = node.children[0];
                        if let Some(NodeKind::Text(s)) =
                            self.nodes.get_mut(child_id).map(|n| &mut n.kind)
                        {
                            if s.as_str() == text {
                                return true;
                            }
                            s.clear();
                            s.push_str(text);
                            Some(nid)
                        } else {
                            self.set_text(nid, text);
                            return true;
                        }
                    } else {
                        self.set_text(nid, text);
                        return true;
                    }
                }
                NodeKind::Document => return false,
            }
        };
        if let Some(p) = parent_to_dirty {
            self.mark_dirty_up(p);
        }
        self.bump();
        true
    }

    /// O(1) fine-grained attribute patch on a dynamic AOT slot.
    pub fn patch_slot_attr(
        &mut self,
        instance_id: u32,
        slot_idx: u32,
        name: &str,
        value: &str,
    ) -> bool {
        let Some(nid) = self.slot_node_id(instance_id, slot_idx) else {
            return false;
        };
        if self.get_attribute(nid, name) == Some(value) {
            return true;
        }
        self.set_attribute(nid, name, value);
        true
    }

    /// O(1) fine-grained `class` attribute patch on a dynamic AOT slot (clears `aot_style_id`).
    pub fn patch_slot_class(&mut self, instance_id: u32, slot_idx: u32, class: &str) -> bool {
        let Some(nid) = self.slot_node_id(instance_id, slot_idx) else {
            return false;
        };
        if self.get_attribute(nid, "class") == Some(class)
            && self.nodes[nid].aot_style_id.is_none()
        {
            return true;
        }
        self.set_attribute(nid, "class", class);
        true
    }

    /// O(1) fine-grained precompiled Style ID patch on a dynamic AOT slot.
    /// Avoids full Stylo selector matching on subsequent `StyleEngine::resolve()`.
    pub fn patch_slot_style_id(
        &mut self,
        instance_id: u32,
        slot_idx: u32,
        style_id: u32,
    ) -> bool {
        let Some(nid) = self.slot_node_id(instance_id, slot_idx) else {
            return false;
        };
        let Some(spec) = self.aot.styles.get(style_id as usize) else {
            return false;
        };
        if self.nodes[nid].aot_style_id == Some(style_id) {
            return true;
        }
        let class_name = spec.class_name.clone();
        let classes = spec.classes.clone();

        let has_element_children = {
            let node = &mut self.nodes[nid];
            let Some(el) = node.as_element_mut() else {
                return false;
            };
            el.classes = classes;
            if let Some(existing) = el.attrs.iter_mut().find(|a| a.raw_name == "class") {
                existing.value = class_name;
            } else if !class_name.is_empty() {
                el.attrs.push(Attr {
                    name: LocalName::from("class"),
                    raw_name: "class".to_string(),
                    value: class_name,
                });
            }
            node.aot_style_id = Some(style_id);
            !node.children.is_empty()
        };

        if has_element_children {
            // Check if any child is an element (text-only children don't hold Stylo ElementData).
            let any_el_child = self.nodes[nid]
                .children
                .iter()
                .any(|&c| matches!(self.nodes.get(c).map(|n| &n.kind), Some(NodeKind::Element(_))));
            if any_el_child {
                self.invalidate_subtree_styles(nid);
            } else if self.nodes[nid].flag(FLAG_HAS_STYLO_DATA) {
                self.nodes[nid]
                    .stylo_data
                    .borrow_mut()
                    .hint
                    .insert(RestyleHint::RESTYLE_SELF);
            }
        } else if self.nodes[nid].flag(FLAG_HAS_STYLO_DATA) {
            self.nodes[nid]
                .stylo_data
                .borrow_mut()
                .hint
                .insert(RestyleHint::RESTYLE_SELF);
        }

        self.mark_dirty_up(nid);
        self.bump();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_instantiate_patch_and_dispose_reclaims_slab() {
        let mut dom = Dom::new();
        let base_nodes = dom.nodes.len();
        let sid_idle = dom.register_aot_style("div", "row");
        let sid_active = dom.register_aot_style("div", "row active");
        assert_ne!(sid_idle, sid_active);
        assert_eq!(dom.register_aot_style("DIV", "row"), sid_idle);

        let tmpl = AotTemplate::new(TemplateNode::Element {
            tag: "div".into(),
            is_svg: false,
            attrs: vec![("data-role".into(), "row".into())],
            class: None,
            aot_style_id: Some(sid_idle),
            slot_idx: Some(0),
            children: vec![
                TemplateNode::Element {
                    tag: "span".into(),
                    is_svg: false,
                    attrs: vec![],
                    class: Some("label".into()),
                    aot_style_id: None,
                    slot_idx: None,
                    children: vec![TemplateNode::text("init", Some(1))],
                },
                TemplateNode::Element {
                    tag: "button".into(),
                    is_svg: false,
                    attrs: vec![("id".into(), "btn-0".into())],
                    class: Some("btn".into()),
                    aot_style_id: None,
                    slot_idx: Some(2),
                    children: vec![TemplateNode::text("Go", None)],
                },
            ],
        });

        let tid = dom.register_template(tmpl);
        let inst = dom.instantiate_template(tid, dom.body_id).unwrap();

        // 5 nodes materialized: div, span, text("init"), button, text("Go")
        assert_eq!(dom.nodes.len(), base_nodes + 5);
        assert_eq!(dom.aot_instance_count(), 1);

        let root_id = dom.slot_node_id(inst, 0).unwrap();
        let text_id = dom.slot_node_id(inst, 1).unwrap();
        let btn_id = dom.slot_node_id(inst, 2).unwrap();

        // Static & slot nodes have zero JS wrappers by default.
        assert!(!dom.node(root_id).unwrap().flag(crate::FLAG_HAS_JS_WRAPPER));
        assert!(!dom.node(text_id).unwrap().flag(crate::FLAG_HAS_JS_WRAPPER));
        assert_eq!(dom.node(root_id).unwrap().aot_style_id, Some(sid_idle));
        assert_eq!(dom.get_attribute(root_id, "class"), Some("row"));
        assert_eq!(dom.get_attribute(btn_id, "id"), Some("btn-0"));
        assert_eq!(dom.node_text(text_id), "init");

        // Fine-grained direct slot patches
        assert!(dom.patch_slot_text(inst, 1, "updated"));
        assert_eq!(dom.node_text(text_id), "updated");

        let gen_before = dom.generation;
        assert!(dom.patch_slot_text(inst, 1, "updated"));
        assert_eq!(dom.generation, gen_before, "identical text patch should be a no-op");

        assert!(dom.patch_slot_style_id(inst, 0, sid_active));
        assert_eq!(dom.node(root_id).unwrap().aot_style_id, Some(sid_active));
        assert_eq!(dom.get_attribute(root_id, "class"), Some("row active"));

        assert!(dom.patch_slot_attr(inst, 2, "aria-pressed", "true"));
        assert_eq!(dom.get_attribute(btn_id, "aria-pressed"), Some("true"));

        // External set_attribute("class") clears aot_style_id automatically.
        dom.set_attribute(root_id, "class", "custom-dynamic");
        assert_eq!(dom.node(root_id).unwrap().aot_style_id, None);

        // Dispose detaches and reclaims entire subtree.
        dom.dispose_template_instance(inst);
        assert_eq!(dom.aot_instance_count(), 0);
        assert_eq!(dom.nodes.len(), base_nodes);
        assert!(dom.slot_node_id(inst, 0).is_none());
    }
}
