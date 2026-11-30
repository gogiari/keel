pub mod stylo_impl;

use serde::Serialize;
use servo_arc::Arc as ServoArc;
use slab::Slab;
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};
use style::data::ElementDataWrapper;
use style::properties::{PropertyDeclarationBlock, parse_style_attribute};
use style::shared_lock::{Locked, SharedRwLock};
use style::stylesheets::UrlExtraData;
use style::values::AtomIdent;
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
}

pub struct Dom {
    pub nodes: Slab<Node>,
    pub doc_id: NodeId,
    pub html_id: NodeId,
    pub head_id: NodeId,
    pub body_id: NodeId,
    pub shared_lock: SharedRwLock,
    pub url_extra_data: UrlExtraData,
    pub generation: u64,
    pub pending_stylesheets: Vec<String>,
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
            shared_lock,
            url_extra_data,
            generation: 1,
            pending_stylesheets: Vec::new(),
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
        let entry = self.nodes.vacant_entry();
        let id = entry.key();
        entry.insert(Node::new(id, NodeKind::Element(ElementNode::new(tag))));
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
            }
            _ => {}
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
            _ => {}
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

    pub fn set_text(&mut self, id: NodeId, text: &str) {
        let Some(node) = self.nodes.get_mut(id) else {
            return;
        };
        let parent = node.parent;
        match &mut node.kind {
            NodeKind::Text(s) => {
                *s = text.to_string();
            }
            NodeKind::Element(_) => {
                // Element.textContent = ... replaces children with a single text node.
                let old_children = std::mem::take(&mut node.children);
                for c in old_children {
                    if let Some(cn) = self.nodes.get_mut(c) {
                        cn.parent = None;
                        cn.prev_sibling = None;
                        cn.next_sibling = None;
                    }
                    self.set_in_document_recursive(c, false);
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

    /// Refresh node -> Dom back-pointers before running Stylo traversal.
    pub fn prepare_for_stylo(&self) {
        let ptr = self as *const Dom;
        for (_, node) in self.nodes.iter() {
            node.dom_ptr.set(ptr);
        }
    }
}
