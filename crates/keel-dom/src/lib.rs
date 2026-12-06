pub mod aot;
pub mod ime;
pub mod reclaim;
pub mod scroll;
pub mod stylo_impl;
pub mod surfaces;

pub use aot::{AotInstance, AotRegistry, AotStyleSpec, AotTemplate, TemplateNode};
pub use ime::{PreeditState, char_index_to_byte_index};
pub use surfaces::{IntrinsicSize, SurfaceBitmap, SurfaceStore};

use serde::Serialize;
use servo_arc::Arc as ServoArc;
use slab::Slab;
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};
use style::data::ElementDataWrapper;
use style::properties::{
    PropertyDeclarationBlock, PropertyDeclarationId, PropertyId, parse_style_attribute,
};
use style::shared_lock::{Locked, SharedRwLock};
use style::stylesheets::UrlExtraData;
use style::values::AtomIdent;
use style::values::specified::box_::DisplayInside;
use style_dom::ElementState;
use url::Url;
use web_atoms::LocalName;

pub type NodeId = usize;

pub const FLAG_DIRTY_DESCENDANTS: u32 = 1 << 0;
pub const FLAG_HAS_SNAPSHOT: u32 = 1 << 1;
pub const FLAG_HANDLED_SNAPSHOT: u32 = 1 << 2;
pub const FLAG_IN_DOCUMENT: u32 = 1 << 3;
pub const FLAG_MAY_HAVE_ANIMATIONS: u32 = 1 << 4;
pub const FLAG_HAS_STYLO_DATA: u32 = 1 << 5;
pub const FLAG_HAS_JS_WRAPPER: u32 = 1 << 6;
pub const FLAG_IS_SVG: u32 = 1 << 7;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

#[derive(Debug, Clone)]
pub struct Attr {
    pub name: LocalName,
    pub raw_name: String,
    pub value: String,
}

#[derive(Debug)]
pub struct ElementNode {
    pub tag: LocalName,
    pub raw_tag: String,
    pub attrs: Vec<Attr>,
    pub id_attr: Option<AtomIdent>,
    pub classes: Vec<AtomIdent>,
    pub inline_style: Option<ServoArc<Locked<PropertyDeclarationBlock>>>,
    pub inline_style_raw: String,
    pub state: ElementState,
    pub input_value: String,
}

impl ElementNode {
    pub fn new(tag: &str) -> Self {
        let lower = tag.to_ascii_lowercase();
        Self {
            tag: LocalName::from(lower.as_str()),
            raw_tag: lower,
            attrs: Vec::new(),
            id_attr: None,
            classes: Vec::new(),
            inline_style: None,
            inline_style_raw: String::new(),
            state: ElementState::empty(),
            input_value: String::new(),
        }
    }

    pub fn get_attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.raw_name.eq_ignore_ascii_case(name))
            .map(|a| a.value.as_str())
    }

    #[inline]
    pub fn is_checked(&self) -> bool {
        self.state.contains(ElementState::CHECKED) || self.get_attr("checked").is_some()
    }
}

#[derive(Debug)]
pub enum NodeKind {
    Document,
    Element(ElementNode),
    Text(String),
    Comment(String),
}

pub struct Node {
    pub id: NodeId,
    /// Pointer back to owning Dom, refreshed right before Stylo traversal so
    /// `DomNode<'a>(&'a Node)` stays pointer-sized (8 bytes) as Stylo's StyleSharingCache requires.
    pub dom_ptr: Cell<*const Dom>,
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    pub prev_sibling: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
    pub kind: NodeKind,
    pub stylo_data: ElementDataWrapper,
    pub selector_flags: AtomicUsize,
    pub flags: AtomicU32,
    pub children_to_process: AtomicIsize,
    pub taffy_style: taffy::Style<stylo_taffy::Atom>,
    pub taffy_cache: taffy::Cache,
    pub unrounded_layout: taffy::Layout,
    pub final_layout: taffy::Layout,
    pub hoisted_children: Vec<taffy::NodeId>,
    pub abs_rect: Rect,
    pub scroll_offset: [f32; 2],
    pub scroll_size: [f32; 2],
    pub clip_rect: Option<Rect>,
    /// Optional precompiled AOT Style ID resolved by `StyleEngine` in O(1).
    /// Cleared automatically when `class` or `style` is mutated externally.
    pub aot_style_id: Option<u32>,
}

// SAFETY: `dom_ptr` is only written sequentially before traversal and read-only during traversal.
unsafe impl Sync for Node {}
unsafe impl Send for Node {}

impl Node {
    fn new(id: NodeId, kind: NodeKind) -> Self {
        Self {
            id,
            dom_ptr: Cell::new(std::ptr::null()),
            parent: None,
            children: Vec::new(),
            prev_sibling: None,
            next_sibling: None,
            kind,
            stylo_data: ElementDataWrapper::default(),
            selector_flags: AtomicUsize::new(0),
            flags: AtomicU32::new(FLAG_DIRTY_DESCENDANTS),
            children_to_process: AtomicIsize::new(0),
            taffy_style: taffy::Style::default(),
            taffy_cache: taffy::Cache::new(),
            unrounded_layout: taffy::Layout::new(),
            final_layout: taffy::Layout::new(),
            hoisted_children: Vec::new(),
            abs_rect: Rect::default(),
            scroll_offset: [0.0, 0.0],
            scroll_size: [0.0, 0.0],
            clip_rect: None,
            aot_style_id: None,
        }
    }

    #[inline]
    pub fn flag(&self, bit: u32) -> bool {
        (self.flags.load(Ordering::Relaxed) & bit) != 0
    }

    #[inline]
    pub fn set_flag(&self, bit: u32) {
        self.flags.fetch_or(bit, Ordering::Relaxed);
    }

    #[inline]
    pub fn unset_flag(&self, bit: u32) {
        self.flags.fetch_and(!bit, Ordering::Relaxed);
    }

    pub fn as_element(&self) -> Option<&ElementNode> {
        match &self.kind {
            NodeKind::Element(el) => Some(el),
            _ => None,
        }
    }

    pub fn as_element_mut(&mut self) -> Option<&mut ElementNode> {
        match &mut self.kind {
            NodeKind::Element(el) => Some(el),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match &self.kind {
            NodeKind::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn computed_values(&self) -> Option<ServoArc<style::properties::ComputedValues>> {
        if !self.flag(FLAG_HAS_STYLO_DATA) {
            return None;
        }
        let borrow = self.stylo_data.borrow();
        borrow.styles.get_primary().cloned()
    }

    pub fn pseudo_computed_values(
        &self,
        pseudo: &style::selector_parser::PseudoElement,
    ) -> Option<ServoArc<style::properties::ComputedValues>> {
        if !self.flag(FLAG_HAS_STYLO_DATA) {
            return None;
        }
        let borrow = self.stylo_data.borrow();
        borrow.styles.pseudos.get(pseudo).cloned()
    }
}

pub struct Dom {
    pub nodes: Slab<Node>,
    pub doc_id: NodeId,
    pub html_id: NodeId,
    pub head_id: NodeId,
    pub body_id: NodeId,
    pub active_element: Option<NodeId>,
    pub preedit: Option<PreeditState>,
    pub ime_caret_chars: usize,
    pub shared_lock: SharedRwLock,
    pub url_extra_data: UrlExtraData,
    pub generation: u64,
    pub pending_stylesheets: Vec<String>,
    pub aot: AotRegistry,
    pub surfaces: SurfaceStore,
}

// SAFETY: Dom is only shared across threads during Stylo parallel traversal where
// mutation is exclusively confined to interior-mutable AtomicRefCell / AtomicU32 / AtomicIsize
// fields on disjoint DOM nodes, matching Servo/Blitz's threading contract.
unsafe impl Sync for Dom {}
unsafe impl Send for Dom {}

impl Default for Dom {
    fn default() -> Self {
        Self::new()
    }
}

impl Dom {
    pub fn new() -> Self {
        let mut nodes = Slab::with_capacity(256);
        let shared_lock = SharedRwLock::new();
        let url_extra_data = UrlExtraData::from(Url::parse("keel://localhost/").unwrap());

        let doc_entry = nodes.vacant_entry();
        let doc_id = doc_entry.key();
        let doc_node = Node::new(doc_id, NodeKind::Document);
        doc_node.set_flag(FLAG_IN_DOCUMENT);
        doc_entry.insert(doc_node);

        let mut dom = Self {
            nodes,
            doc_id,
            html_id: 0,
            head_id: 0,
            body_id: 0,
            active_element: None,
            preedit: None,
            ime_caret_chars: 0,
            shared_lock,
            url_extra_data,
            generation: 1,
            pending_stylesheets: Vec::new(),
            aot: AotRegistry::default(),
            surfaces: SurfaceStore::new(),
        };

        let html_id = dom.create_element("html");
        let head_id = dom.create_element("head");
        let body_id = dom.create_element("body");
        dom.append_child(doc_id, html_id);
        dom.append_child(html_id, head_id);
        dom.append_child(html_id, body_id);
        dom.html_id = html_id;
        dom.head_id = head_id;
        dom.body_id = body_id;
        dom
    }

    #[inline]
    pub fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id)
    }

    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.nodes.get_mut(id)
    }

    pub fn create_element(&mut self, tag: &str) -> NodeId {
        self.create_element_ns(tag, false)
    }

    pub fn create_element_ns(&mut self, tag: &str, is_svg: bool) -> NodeId {
        let entry = self.nodes.vacant_entry();
        let id = entry.key();
        let node = Node::new(id, NodeKind::Element(ElementNode::new(tag)));
        if is_svg {
            node.set_flag(FLAG_IS_SVG);
        }
        entry.insert(node);
        self.bump();
        id
    }

    pub fn create_text(&mut self, text: &str) -> NodeId {
        let entry = self.nodes.vacant_entry();
        let id = entry.key();
        entry.insert(Node::new(id, NodeKind::Text(text.to_string())));
        self.bump();
        id
    }

    pub fn create_comment(&mut self, text: &str) -> NodeId {
        let entry = self.nodes.vacant_entry();
        let id = entry.key();
        entry.insert(Node::new(id, NodeKind::Comment(text.to_string())));
        self.bump();
        id
    }

    fn set_in_document_recursive(&self, id: NodeId, in_doc: bool) {
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if let Some(node) = self.nodes.get(cur) {
                if in_doc {
                    node.set_flag(FLAG_IN_DOCUMENT);
                    node.set_flag(FLAG_DIRTY_DESCENDANTS);
                } else {
                    node.unset_flag(FLAG_IN_DOCUMENT);
                }
                stack.extend(node.children.iter().copied());
            }
        }
    }

    pub fn detach(&mut self, child: NodeId) {
        let Some(parent) = self.nodes.get(child).and_then(|n| n.parent) else {
            return;
        };
        let prev = self.nodes[child].prev_sibling;
        let next = self.nodes[child].next_sibling;
        if let Some(p) = prev {
            if let Some(pn) = self.nodes.get_mut(p) {
                pn.next_sibling = next;
            }
        }
        if let Some(n) = next {
            if let Some(nn) = self.nodes.get_mut(n) {
                nn.prev_sibling = prev;
            }
        }
        if let Some(pnode) = self.nodes.get_mut(parent) {
            pnode.children.retain(|&c| c != child);
        }
        if let Some(cnode) = self.nodes.get_mut(child) {
            cnode.parent = None;
            cnode.prev_sibling = None;
            cnode.next_sibling = None;
        }
        if let Some(active) = self.active_element {
            if self.contains(child, active) {
                self.set_focus(None);
            }
        }
        self.set_in_document_recursive(child, false);
        self.mark_dirty_up(parent);
        self.bump();
    }

    pub fn append_child(&mut self, parent: NodeId, child: NodeId) -> bool {
        self.insert_before(parent, child, None)
    }

    pub fn insert_before(
        &mut self,
        parent: NodeId,
        child: NodeId,
        reference: Option<NodeId>,
    ) -> bool {
        if !self.nodes.contains(parent) || !self.nodes.contains(child) || parent == child {
            return false;
        }
        if self.nodes[child].parent.is_some() {
            self.detach(child);
        }

        let pos = match reference {
            Some(ref_id) => self.nodes[parent]
                .children
                .iter()
                .position(|&c| c == ref_id)
                .unwrap_or(self.nodes[parent].children.len()),
            None => self.nodes[parent].children.len(),
        };

        let prev = if pos > 0 {
            Some(self.nodes[parent].children[pos - 1])
        } else {
            None
        };
        let next = self.nodes[parent].children.get(pos).copied();

        self.nodes[parent].children.insert(pos, child);
        if let Some(p) = prev {
            self.nodes[p].next_sibling = Some(child);
        }
        if let Some(n) = next {
            self.nodes[n].prev_sibling = Some(child);
        }

        {
            let cnode = &mut self.nodes[child];
            cnode.parent = Some(parent);
            cnode.prev_sibling = prev;
            cnode.next_sibling = next;
        }

        let parent_in_doc = self.nodes[parent].flag(FLAG_IN_DOCUMENT);
        if parent_in_doc {
            self.set_in_document_recursive(child, true);
            // If a <style> node with text was attached to the document, register its CSS.
            if self.is_style_element(child) {
                let css = self.collect_text(child);
                if !css.trim().is_empty() {
                    self.pending_stylesheets.push(css);
                }
            } else if self.is_style_element(parent) {
                if let Some(css) = self.nodes[child].as_text() {
                    if !css.trim().is_empty() {
                        self.pending_stylesheets.push(css.to_string());
                    }
                }
            }
        }

        self.mark_dirty_up(parent);
        self.invalidate_subtree_styles(child);
        self.bump();
        true
    }

    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) -> bool {
        if self.nodes.get(child).and_then(|n| n.parent) != Some(parent) {
            return false;
        }
        self.detach(child);
        true
    }

    fn is_style_element(&self, id: NodeId) -> bool {
        self.nodes
            .get(id)
            .and_then(|n| n.as_element())
            .is_some_and(|e| e.raw_tag == "style")
    }

    pub fn set_attribute(&mut self, id: NodeId, name: &str, value: &str) {
        let lower = name.to_ascii_lowercase();
        let url_extra = self.url_extra_data.clone();
        let shared_lock = self.shared_lock.clone();

        let Some(node) = self.nodes.get_mut(id) else {
            return;
        };
        if matches!(lower.as_str(), "class" | "style") {
            node.aot_style_id = None;
        }
        let Some(el) = node.as_element_mut() else {
            return;
        };

        if let Some(existing) = el.attrs.iter_mut().find(|a| a.raw_name == lower) {
            existing.value = value.to_string();
        } else {
            el.attrs.push(Attr {
                name: LocalName::from(lower.as_str()),
                raw_name: lower.clone(),
                value: value.to_string(),
            });
        }

        let mut value_updated = false;
        match lower.as_str() {
            "id" => {
                el.id_attr = if value.is_empty() {
                    None
                } else {
                    Some(AtomIdent::from(value))
                };
            }
            "class" => {
                el.classes = value
                    .split_ascii_whitespace()
                    .map(AtomIdent::from)
                    .collect();
            }
            "style" => {
                el.inline_style_raw = value.to_string();
                let block = parse_style_attribute(
                    value,
                    &url_extra,
                    None,
                    style::context::QuirksMode::NoQuirks,
                    style::stylesheets::CssRuleType::Style,
                );
                el.inline_style = Some(ServoArc::new(shared_lock.wrap(block)));
            }
            "value" => {
                el.input_value = value.to_string();
                value_updated = true;
            }
            "disabled" => {
                el.state.insert(ElementState::DISABLED);
                el.state.remove(ElementState::ENABLED);
            }
            "checked" => {
                el.state.insert(ElementState::CHECKED);
            }
            _ => {}
        }

        if lower == "src" {
            self.surfaces.remove_image_size(id);
        }

        if value_updated && self.active_element == Some(id) {
            self.ime_caret_chars = value.chars().count();
        }

        self.invalidate_subtree_styles(id);
        self.mark_dirty_up(id);
        self.bump();
    }

    pub fn remove_attribute(&mut self, id: NodeId, name: &str) {
        let lower = name.to_ascii_lowercase();
        let Some(node) = self.nodes.get_mut(id) else {
            return;
        };
        if matches!(lower.as_str(), "class" | "style") {
            node.aot_style_id = None;
        }
        let Some(el) = node.as_element_mut() else {
            return;
        };
        el.attrs.retain(|a| a.raw_name != lower);
        match lower.as_str() {
            "id" => el.id_attr = None,
            "class" => el.classes.clear(),
            "style" => {
                el.inline_style = None;
                el.inline_style_raw.clear();
            }
            "value" => {
                el.input_value.clear();
            }
            "disabled" => {
                el.state.remove(ElementState::DISABLED);
                el.state.insert(ElementState::ENABLED);
            }
            "checked" => {
                el.state.remove(ElementState::CHECKED);
            }
            _ => {}
        }

        if lower == "src" {
            self.surfaces.remove_image_size(id);
        }
        self.invalidate_subtree_styles(id);
        self.mark_dirty_up(id);
        self.bump();
    }

    pub fn get_attribute(&self, id: NodeId, name: &str) -> Option<&str> {
        self.nodes
            .get(id)
            .and_then(|n| n.as_element())
            .and_then(|e| e.get_attr(name))
    }

    #[inline]
    pub fn has_attribute(&self, id: NodeId, name: &str) -> bool {
        self.get_attribute(id, name).is_some()
    }

    #[inline]
    pub fn has_attributes(&self, id: NodeId) -> bool {
        self.nodes
            .get(id)
            .and_then(|n| n.as_element())
            .is_some_and(|e| !e.attrs.is_empty())
    }

    pub fn attribute_names(&self, id: NodeId) -> Vec<&str> {
        self.nodes
            .get(id)
            .and_then(|n| n.as_element())
            .map(|e| e.attrs.iter().map(|a| a.raw_name.as_str()).collect())
            .unwrap_or_default()
    }

    #[inline]
    pub fn tag_name(&self, id: NodeId) -> Option<&str> {
        self.nodes
            .get(id)
            .and_then(|n| n.as_element())
            .map(|e| e.raw_tag.as_str())
    }

    #[inline]
    pub fn input_value(&self, id: NodeId) -> &str {
        self.nodes
            .get(id)
            .and_then(|n| n.as_element())
            .map(|e| e.input_value.as_str())
            .unwrap_or("")
    }

    #[inline]
    pub fn node_type(&self, id: NodeId) -> u32 {
        match self.nodes.get(id).map(|n| &n.kind) {
            Some(NodeKind::Element(_)) => 1,
            Some(NodeKind::Text(_)) => 3,
            Some(NodeKind::Comment(_)) => 8,
            Some(NodeKind::Document) => 9,
            None => 0,
        }
    }

    #[inline]
    pub fn parent_of(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id).and_then(|n| n.parent)
    }

    #[inline]
    pub fn first_child_of(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id).and_then(|n| n.children.first().copied())
    }

    #[inline]
    pub fn last_child_of(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id).and_then(|n| n.children.last().copied())
    }

    #[inline]
    pub fn prev_sibling_of(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id).and_then(|n| n.prev_sibling)
    }

    #[inline]
    pub fn next_sibling_of(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id).and_then(|n| n.next_sibling)
    }

    #[inline]
    pub fn child_count(&self, id: NodeId) -> usize {
        self.nodes.get(id).map(|n| n.children.len()).unwrap_or(0)
    }

    #[inline]
    pub fn child_at(&self, id: NodeId, index: usize) -> Option<NodeId> {
        self.nodes.get(id).and_then(|n| n.children.get(index).copied())
    }

    #[inline]
    pub fn is_connected(&self, id: NodeId) -> bool {
        self.nodes
            .get(id)
            .is_some_and(|n| n.flag(FLAG_IN_DOCUMENT))
    }

    #[inline]
    pub fn is_svg(&self, id: NodeId) -> bool {
        self.nodes.get(id).is_some_and(|n| n.flag(FLAG_IS_SVG))
    }

    pub fn node_text(&self, id: NodeId) -> String {
        let Some(node) = self.nodes.get(id) else {
            return String::new();
        };
        match &node.kind {
            NodeKind::Text(s) | NodeKind::Comment(s) => s.clone(),
            NodeKind::Element(_) | NodeKind::Document => self.collect_text(id),
        }
    }

    pub fn set_text(&mut self, id: NodeId, text: &str) {
        let Some(node) = self.nodes.get_mut(id) else {
            return;
        };
        let parent = node.parent;
        match &mut node.kind {
            NodeKind::Text(s) | NodeKind::Comment(s) => {
                *s = text.to_string();
            }
            NodeKind::Element(_) => {
                // Element.textContent = ... replaces children with a single text node.
                let old_children = std::mem::take(&mut node.children);
                for c in old_children {
                    if let Some(active) = self.active_element {
                        if self.contains(c, active) {
                            self.set_focus(None);
                        }
                    }
                    if let Some(cn) = self.nodes.get_mut(c) {
                        cn.parent = None;
                        cn.prev_sibling = None;
                        cn.next_sibling = None;
                    }
                    self.set_in_document_recursive(c, false);
                    self.reclaim_if_detached(c);
                }
                if !text.is_empty() {
                    let t = self.create_text(text);
                    self.append_child(id, t);
                }
                if self.is_style_element(id) && self.nodes[id].flag(FLAG_IN_DOCUMENT) {
                    if !text.trim().is_empty() {
                        self.pending_stylesheets.push(text.to_string());
                    }
                }
                self.mark_dirty_up(id);
                self.bump();
                return;
            }
            _ => return,
        }
        if let Some(p) = parent {
            if self.is_style_element(p) && self.nodes[p].flag(FLAG_IN_DOCUMENT) {
                let css = self.collect_text(p);
                if !css.trim().is_empty() {
                    self.pending_stylesheets.push(css);
                }
            }
            self.mark_dirty_up(p);
        }
        self.bump();
    }

    pub fn set_element_state(&mut self, id: NodeId, state: ElementState, enabled: bool) {
        let Some(node) = self.nodes.get_mut(id) else {
            return;
        };
        let Some(el) = node.as_element_mut() else {
            return;
        };
        let old = el.state;
        el.state.set(state, enabled);
        if el.state != old {
            self.invalidate_subtree_styles(id);
            self.mark_dirty_up(id);
            self.bump();
        }
    }

    pub fn invalidate_subtree_styles(&self, root: NodeId) {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if let Some(node) = self.nodes.get(id) {
                if node.flag(FLAG_HAS_STYLO_DATA) {
                    let mut data = node.stylo_data.borrow_mut();
                    data.hint.insert(
                        style::invalidation::element::restyle_hints::RestyleHint::restyle_subtree(),
                    );
                }
                node.set_flag(FLAG_DIRTY_DESCENDANTS);
                stack.extend(node.children.iter().copied());
            }
        }
    }

    pub fn mark_dirty_up(&self, start: NodeId) {
        let mut cur = Some(start);
        while let Some(id) = cur {
            if let Some(node) = self.nodes.get(id) {
                node.set_flag(FLAG_DIRTY_DESCENDANTS);
                cur = node.parent;
            } else {
                break;
            }
        }
    }

    pub fn mark_all_dirty(&self) {
        self.invalidate_subtree_styles(self.html_id);
        self.mark_dirty_up(self.html_id);
    }

    pub fn collect_text(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.collect_text_into(id, &mut out);
        out
    }

    fn collect_text_into(&self, id: NodeId, out: &mut String) {
        let Some(node) = self.nodes.get(id) else {
            return;
        };
        match &node.kind {
            NodeKind::Text(s) => out.push_str(s),
            NodeKind::Element(_) | NodeKind::Document => {
                for &c in &node.children {
                    self.collect_text_into(c, out);
                }
            }
            NodeKind::Comment(_) => {}
        }
    }

    pub fn ancestor_chain(&self, target: NodeId) -> Vec<NodeId> {
        let mut chain = Vec::new();
        let mut cur = Some(target);
        while let Some(id) = cur {
            chain.push(id);
            cur = self.nodes.get(id).and_then(|n| n.parent);
        }
        chain
    }

    pub fn get_element_by_id(&self, target_id: &str) -> Option<NodeId> {
        let mut stack = vec![self.html_id];
        while let Some(id) = stack.pop() {
            if let Some(node) = self.nodes.get(id) {
                if let Some(el) = node.as_element() {
                    if el.get_attr("id") == Some(target_id) {
                        return Some(id);
                    }
                }
                for &c in node.children.iter().rev() {
                    stack.push(c);
                }
            }
        }
        None
    }

    pub fn get_bounding_client_rect(&self, id: NodeId) -> Rect {
        self.nodes.get(id).map(|n| n.abs_rect).unwrap_or_default()
    }

    pub fn set_focus(&mut self, target: Option<NodeId>) {
        let valid_target = target.filter(|&id| self.nodes.contains(id));
        if self.active_element == valid_target {
            return;
        }
        if let Some(prev) = self.active_element {
            self.set_element_state(prev, ElementState::FOCUS | ElementState::FOCUSRING, false);
            for anc in self.ancestor_chain(prev) {
                self.set_element_state(anc, ElementState::FOCUS_WITHIN, false);
            }
        }
        self.active_element = valid_target;
        self.preedit = None;
        self.ime_caret_chars = valid_target
            .map(|next| self.editable_text_len_chars(next))
            .unwrap_or(0);
        if let Some(next) = valid_target {
            self.set_element_state(next, ElementState::FOCUS | ElementState::FOCUSRING, true);
            for anc in self.ancestor_chain(next) {
                self.set_element_state(anc, ElementState::FOCUS_WITHIN, true);
            }
        }
    }

    pub fn contains(&self, ancestor: NodeId, descendant: NodeId) -> bool {
        let mut cur = Some(descendant);
        while let Some(id) = cur {
            if id == ancestor {
                return true;
            }
            cur = self.nodes.get(id).and_then(|n| n.parent);
        }
        false
    }

    /// W3C `Node.compareDocumentPosition` bitmask.
    pub fn compare_document_position(&self, a: NodeId, b: NodeId) -> u16 {
        const DISCONNECTED: u16 = 1;
        const PRECEDING: u16 = 2;
        const FOLLOWING: u16 = 4;
        const CONTAINS: u16 = 8;
        const CONTAINED_BY: u16 = 16;
        const IMPLEMENTATION_SPECIFIC: u16 = 32;

        if a == b {
            return 0;
        }
        if !self.nodes.contains(a) || !self.nodes.contains(b) {
            return DISCONNECTED | IMPLEMENTATION_SPECIFIC | if a < b { FOLLOWING } else { PRECEDING };
        }
        if self.contains(a, b) {
            return CONTAINED_BY | FOLLOWING;
        }
        if self.contains(b, a) {
            return CONTAINS | PRECEDING;
        }

        let mut chain_a = self.ancestor_chain(a);
        let mut chain_b = self.ancestor_chain(b);
        chain_a.reverse();
        chain_b.reverse();

        if chain_a.first() != chain_b.first() {
            return DISCONNECTED | IMPLEMENTATION_SPECIFIC | if a < b { FOLLOWING } else { PRECEDING };
        }

        let mut i = 0;
        while i < chain_a.len() && i < chain_b.len() && chain_a[i] == chain_b[i] {
            i += 1;
        }
        if i == 0 {
            return DISCONNECTED | IMPLEMENTATION_SPECIFIC | if a < b { FOLLOWING } else { PRECEDING };
        }
        let common_parent = chain_a[i - 1];
        let child_a = chain_a[i];
        let child_b = chain_b[i];
        let children = &self.nodes[common_parent].children;
        let pos_a = children.iter().position(|&c| c == child_a);
        let pos_b = children.iter().position(|&c| c == child_b);
        match (pos_a, pos_b) {
            (Some(pa), Some(pb)) if pa < pb => FOLLOWING,
            (Some(_), Some(_)) => PRECEDING,
            _ => DISCONNECTED | IMPLEMENTATION_SPECIFIC,
        }
    }

    fn is_hidden_or_inert(&self, id: NodeId) -> bool {
        let mut cur = Some(id);
        while let Some(nid) = cur {
            let Some(node) = self.nodes.get(nid) else {
                return true;
            };
            if let Some(el) = node.as_element() {
                if el.get_attr("hidden").is_some() || el.get_attr("inert").is_some() {
                    return true;
                }
            }
            if node.taffy_style.display == taffy::Display::None {
                return true;
            }
            if let Some(cv) = node.computed_values() {
                if cv.get_box().display.is_none()
                    || cv.get_inherited_box().visibility
                        != style::values::specified::box_::Visibility::Visible
                {
                    return true;
                }
            }
            cur = node.parent;
        }
        false
    }

    pub fn is_focusable(&self, id: NodeId) -> bool {
        let Some(node) = self.nodes.get(id) else {
            return false;
        };
        let Some(el) = node.as_element() else {
            return false;
        };
        if !node.flag(FLAG_IN_DOCUMENT) || el.get_attr("disabled").is_some() {
            return false;
        }
        if self.is_hidden_or_inert(id) {
            return false;
        }
        if let Some(ti) = el.get_attr("tabindex") {
            return ti.trim().parse::<i32>().is_ok();
        }
        match el.raw_tag.as_str() {
            "button" | "input" | "select" | "textarea" => true,
            "a" => el.get_attr("href").is_some(),
            _ => false,
        }
    }

    /// Returns document elements reachable via Tab navigation in standard HTML tab order.
    pub fn tabbable_elements(&self) -> Vec<NodeId> {
        let mut positive: Vec<(i32, usize, NodeId)> = Vec::new();
        let mut normal: Vec<NodeId> = Vec::new();
        let mut order = 0usize;

        fn walk(
            dom: &Dom,
            id: NodeId,
            positive: &mut Vec<(i32, usize, NodeId)>,
            normal: &mut Vec<NodeId>,
            order: &mut usize,
        ) {
            let Some(node) = dom.nodes.get(id) else {
                return;
            };
            if let Some(el) = node.as_element() {
                if el.get_attr("hidden").is_some() || el.get_attr("inert").is_some() {
                    return;
                }
                if node.taffy_style.display == taffy::Display::None {
                    return;
                }
                if dom.is_focusable(id) {
                    let ti = el
                        .get_attr("tabindex")
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .unwrap_or(0);
                    if ti > 0 {
                        positive.push((ti, *order, id));
                        *order += 1;
                    } else if ti == 0 {
                        normal.push(id);
                    }
                }
            }
            for &c in &node.children {
                walk(dom, c, positive, normal, order);
            }
        }

        walk(self, self.body_id, &mut positive, &mut normal, &mut order);
        positive.sort_by_key(|&(ti, seq, _)| (ti, seq));
        let mut out: Vec<NodeId> = positive.into_iter().map(|(_, _, id)| id).collect();
        out.extend(normal);
        out
    }

    pub fn next_tab_target(&self, reverse: bool) -> Option<NodeId> {
        let list = self.tabbable_elements();
        if list.is_empty() {
            return None;
        }
        let cur = self.active_element.and_then(|a| list.iter().position(|&id| id == a));
        let idx = match cur {
            Some(i) if !reverse => (i + 1) % list.len(),
            Some(i) => (i + list.len() - 1) % list.len(),
            None if !reverse => 0,
            None => list.len() - 1,
        };
        Some(list[idx])
    }

    /// Reads a real Stylo computed CSS property value (longhands, `--custom`, and common shorthands).
    pub fn get_computed_style_property(&self, id: NodeId, property: &str) -> String {
        let Some(node) = self.nodes.get(id) else {
            return String::new();
        };
        let Some(cv) = node.computed_values() else {
            return String::new();
        };
        let prop = property.trim();
        let Ok(prop_id) = PropertyId::parse_enabled_for_all_content(prop) else {
            return String::new();
        };
        match prop_id.as_shorthand() {
            Err(decl_id) => {
                let val = cv.computed_value_to_string(decl_id);
                // CSSOM resolved width/height for laid-out non-inline boxes
                if val == "auto" && node.abs_rect.width > 0.0 && prop.eq_ignore_ascii_case("width")
                {
                    if cv.get_box().display.inside() != DisplayInside::Flow
                        || cv.get_box().display.outside()
                            == style::values::specified::box_::DisplayOutside::Block
                    {
                        return format!("{}px", node.abs_rect.width);
                    }
                }
                if val == "auto" && node.abs_rect.height > 0.0 && prop.eq_ignore_ascii_case("height")
                {
                    if cv.get_box().display.inside() != DisplayInside::Flow
                        || cv.get_box().display.outside()
                            == style::values::specified::box_::DisplayOutside::Block
                    {
                        return format!("{}px", node.abs_rect.height);
                    }
                }
                val
            }
            Ok(shorthand) => {
                let mut vals: Vec<String> = shorthand
                    .longhands()
                    .map(|lh| cv.computed_value_to_string(PropertyDeclarationId::Longhand(lh)))
                    .collect();
                if vals.is_empty() {
                    return String::new();
                }
                if vals.iter().all(|v| v == &vals[0]) {
                    return vals.swap_remove(0);
                }
                vals.join(" ")
            }
        }
    }

    /// Stacking order sort key `(bucket, z_index)` for paint and hit-test ordering.
    /// Bucket 0: positioned negative z-index; 1: static normal flow; 2: positioned auto/0; 3: positive z-index.
    pub fn stacking_order_key(&self, id: NodeId) -> (u8, i32) {
        let Some(node) = self.nodes.get(id) else {
            return (1, 0);
        };
        let Some(cv) = node.computed_values() else {
            return (1, 0);
        };
        let pos = cv.get_box().position;
        let is_positioned =
            pos != style::properties::longhands::position::computed_value::T::Static;
        let z = match cv.get_position().z_index {
            style::values::computed::ZIndex::Integer(n) => Some(n),
            style::values::computed::ZIndex::Auto => None,
        };
        match (is_positioned, z) {
            (true, Some(n)) if n < 0 => (0, n),
            (true, Some(n)) if n > 0 => (3, n),
            (true, _) => (2, 0),
            (false, _) => (1, 0),
        }
    }

    /// Returns direct children sorted stably by CSS stacking order.
    pub fn paint_sorted_children(&self, id: NodeId) -> Vec<NodeId> {
        let Some(node) = self.nodes.get(id) else {
            return Vec::new();
        };
        let mut children: Vec<(u8, i32, usize, NodeId)> = node
            .children
            .iter()
            .enumerate()
            .map(|(idx, &cid)| {
                let (bucket, z) = self.stacking_order_key(cid);
                (bucket, z, idx, cid)
            })
            .collect();
        children.sort_by_key(|&(bucket, z, idx, _)| (bucket, z, idx));
        children.into_iter().map(|(_, _, _, cid)| cid).collect()
    }

    /// Refresh node -> Dom back-pointers before running Stylo traversal.
    pub fn prepare_for_stylo(&self) {
        let ptr = self as *const Dom;
        for (_, node) in self.nodes.iter() {
            node.dom_ptr.set(ptr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_updates_focus_within_and_tab_order() {
        let mut dom = Dom::new();
        let container = dom.create_element("div");
        let btn1 = dom.create_element("button");
        let disabled_btn = dom.create_element("button");
        dom.set_attribute(disabled_btn, "disabled", "");
        let input = dom.create_element("input");
        let positive_tab = dom.create_element("div");
        dom.set_attribute(positive_tab, "tabindex", "2");
        let neg_tab = dom.create_element("div");
        dom.set_attribute(neg_tab, "tabindex", "-1");

        dom.append_child(container, btn1);
        dom.append_child(container, disabled_btn);
        dom.append_child(container, input);
        dom.append_child(container, positive_tab);
        dom.append_child(container, neg_tab);
        dom.append_child(dom.body_id, container);

        assert_eq!(dom.tabbable_elements(), vec![positive_tab, btn1, input]);
        assert!(dom.is_focusable(neg_tab));
        assert!(!dom.is_focusable(disabled_btn));

        dom.set_focus(Some(btn1));
        assert_eq!(dom.active_element, Some(btn1));
        assert!(dom.node(btn1).unwrap().as_element().unwrap().state.contains(ElementState::FOCUS));
        assert!(
            dom.node(container)
                .unwrap()
                .as_element()
                .unwrap()
                .state
                .contains(ElementState::FOCUS_WITHIN)
        );
        assert_eq!(dom.next_tab_target(false), Some(input));
        assert_eq!(dom.next_tab_target(true), Some(positive_tab));

        dom.remove_child(container, btn1);
        assert_eq!(dom.active_element, None);
    }

    #[test]
    fn contains_and_compare_document_position_follow_w3c_spec() {
        let mut dom = Dom::new();
        let parent = dom.create_element("div");
        let a = dom.create_element("span");
        let b = dom.create_element("span");
        let detached = dom.create_element("div");
        dom.append_child(parent, a);
        dom.append_child(parent, b);
        dom.append_child(dom.body_id, parent);

        assert!(dom.contains(parent, a));
        assert!(!dom.contains(a, parent));
        assert_eq!(dom.compare_document_position(a, a), 0);
        assert_eq!(dom.compare_document_position(a, b), 4); // FOLLOWING
        assert_eq!(dom.compare_document_position(b, a), 2); // PRECEDING
        assert_eq!(dom.compare_document_position(parent, a), 16 | 4); // CONTAINED_BY | FOLLOWING
        assert_eq!(dom.compare_document_position(a, parent), 8 | 2); // CONTAINS | PRECEDING
        assert_ne!(dom.compare_document_position(a, detached) & 1, 0); // DISCONNECTED
        assert_eq!(dom.child_at(parent, 0), Some(a));
        assert_eq!(dom.child_at(parent, 1), Some(b));
        assert_eq!(dom.child_at(parent, 2), None);
    }
}
