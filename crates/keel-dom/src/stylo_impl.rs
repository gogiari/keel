use crate::{
    Dom, ElementNode, FLAG_DIRTY_DESCENDANTS, FLAG_HANDLED_SNAPSHOT, FLAG_HAS_SNAPSHOT,
    FLAG_HAS_STYLO_DATA, FLAG_IN_DOCUMENT, FLAG_MAY_HAVE_ANIMATIONS, Node, NodeId, NodeKind,
};
use selectors::attr::{AttrSelectorOperation, CaseSensitivity, NamespaceConstraint};
use selectors::bloom::BloomFilter;
use selectors::context::QuirksMode;
use selectors::matching::{ElementSelectorFlags, MatchingContext};
use selectors::sink::Push;
use selectors::{Element as SelectorsElement, OpaqueElement};
use servo_arc::{Arc as ServoArc, ArcBorrow};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::Ordering;
use style::applicable_declarations::ApplicableDeclarationBlock;
use style::context::SharedStyleContext;
use style::data::{ElementData, ElementDataMut, ElementDataRef};
use style::dom::{
    LayoutIterator, NodeInfo, OpaqueNode, TDocument, TElement, TNode, TShadowRoot,
};
use style::properties::PropertyDeclarationBlock;
use style::selector_parser::{
    AttrValue, Lang, NonTSPseudoClass, PseudoElement, SelectorImpl,
};
use style::shared_lock::{Locked, SharedRwLock};
use style::stylist::CascadeData;
use style::values::AtomIdent;
use style::{CaseSensitivityExt, LocalName as StyloLocalName, Namespace as StyloNamespace};
use style_atoms::Atom as WeakAtom;
use style_dom::ElementState;
use web_atoms::{LocalName, Namespace, ns};

#[derive(Clone, Copy)]
pub struct DomDocument<'a>(pub &'a Dom);

/// Pointer-sized (8-byte) Stylo node handle, required by Stylo's `StyleSharingCache`.
#[derive(Clone, Copy)]
pub struct DomNode<'a>(pub &'a Node);

#[derive(Clone, Copy)]
pub struct DomElement<'a>(pub DomNode<'a>);

#[derive(Clone, Copy)]
pub struct DomShadowRoot<'a>(pub &'a Node);

impl<'a> PartialEq for DomShadowRoot<'a> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}
impl<'a> Eq for DomShadowRoot<'a> {}
impl<'a> fmt::Debug for DomShadowRoot<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShadowRoot({})", self.0.id)
    }
}

impl<'a> DomNode<'a> {
    #[inline]
    pub fn node(&self) -> &'a Node {
        self.0
    }

    #[inline]
    pub fn dom(&self) -> &'a Dom {
        // SAFETY: `Dom::prepare_for_stylo` sets `dom_ptr` to the live `&'a Dom` before traversal.
        unsafe { &*self.0.dom_ptr.get() }
    }

    #[inline]
    pub fn from_id(dom: &'a Dom, id: NodeId) -> Self {
        Self(&dom.nodes[id])
    }
}

impl<'a> PartialEq for DomNode<'a> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}
impl<'a> Eq for DomNode<'a> {}

impl<'a> Hash for DomNode<'a> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.id.hash(state);
    }
}

impl<'a> fmt::Debug for DomNode<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.node().kind {
            NodeKind::Document => write!(f, "Document({})", self.0.id),
            NodeKind::Element(e) => write!(f, "<{}#{}>", e.raw_tag, self.0.id),
            NodeKind::Text(t) => write!(f, "Text({}: {:?})", self.0.id, t),
            NodeKind::Comment(_) => write!(f, "Comment({})", self.0.id),
        }
    }
}

impl<'a> PartialEq for DomElement<'a> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl<'a> Eq for DomElement<'a> {}

impl<'a> Hash for DomElement<'a> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<'a> fmt::Debug for DomElement<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl<'a> DomElement<'a> {
    #[inline]
    pub fn node(&self) -> &'a Node {
        self.0.node()
    }

    #[inline]
    pub fn element(&self) -> &'a ElementNode {
        self.0
            .node()
            .as_element()
            .expect("DomElement must reference an Element node")
    }
}

impl<'a> NodeInfo for DomNode<'a> {
    fn is_element(&self) -> bool {
        matches!(self.node().kind, NodeKind::Element(_))
    }

    fn is_text_node(&self) -> bool {
        matches!(self.node().kind, NodeKind::Text(_))
    }
}

impl<'a> TDocument for DomDocument<'a> {
    type ConcreteNode = DomNode<'a>;

    fn as_node(&self) -> Self::ConcreteNode {
        DomNode::from_id(self.0, self.0.doc_id)
    }

    fn is_html_document(&self) -> bool {
        true
    }

    fn quirks_mode(&self) -> QuirksMode {
        QuirksMode::NoQuirks
    }

    fn shared_lock(&self) -> &SharedRwLock {
        &self.0.shared_lock
    }
}

impl<'a> TShadowRoot for DomShadowRoot<'a> {
    type ConcreteNode = DomNode<'a>;

    fn as_node(&self) -> Self::ConcreteNode {
        DomNode(self.0)
    }

    fn host(&self) -> DomElement<'a> {
        DomElement(DomNode(self.0))
    }

    fn style_data<'b>(&self) -> Option<&'b CascadeData>
    where
        Self: 'b,
    {
        None
    }
}

impl<'a> TNode for DomNode<'a> {
    type ConcreteElement = DomElement<'a>;
    type ConcreteDocument = DomDocument<'a>;
    type ConcreteShadowRoot = DomShadowRoot<'a>;

    fn parent_node(&self) -> Option<Self> {
        let dom = self.dom();
        self.node().parent.map(|id| DomNode::from_id(dom, id))
    }

    fn first_child(&self) -> Option<Self> {
        let dom = self.dom();
        self.node()
            .children
            .first()
            .copied()
            .map(|id| DomNode::from_id(dom, id))
    }

    fn last_child(&self) -> Option<Self> {
        let dom = self.dom();
        self.node()
            .children
            .last()
            .copied()
            .map(|id| DomNode::from_id(dom, id))
    }

    fn prev_sibling(&self) -> Option<Self> {
        let dom = self.dom();
        self.node().prev_sibling.map(|id| DomNode::from_id(dom, id))
    }

    fn next_sibling(&self) -> Option<Self> {
        let dom = self.dom();
        self.node().next_sibling.map(|id| DomNode::from_id(dom, id))
    }

    fn owner_doc(&self) -> Self::ConcreteDocument {
        DomDocument(self.dom())
    }

    fn is_in_document(&self) -> bool {
        self.node().flag(FLAG_IN_DOCUMENT)
    }

    fn traversal_parent(&self) -> Option<Self::ConcreteElement> {
        self.parent_node().and_then(|p| p.as_element())
    }

    fn opaque(&self) -> OpaqueNode {
        OpaqueNode(self.node() as *const Node as usize)
    }

    fn debug_id(self) -> usize {
        self.0.id
    }

    fn as_element(&self) -> Option<Self::ConcreteElement> {
        if self.is_element() {
            Some(DomElement(*self))
        } else {
            None
        }
    }

    fn as_document(&self) -> Option<Self::ConcreteDocument> {
        if matches!(self.node().kind, NodeKind::Document) {
            Some(DomDocument(self.dom()))
        } else {
            None
        }
    }

    fn as_shadow_root(&self) -> Option<Self::ConcreteShadowRoot> {
        None
    }
}

pub struct ChildrenIter<'a> {
    dom: &'a Dom,
    children: &'a [NodeId],
    index: usize,
}

impl<'a> Iterator for ChildrenIter<'a> {
    type Item = DomNode<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let &id = self.children.get(self.index)?;
        self.index += 1;
        Some(DomNode::from_id(self.dom, id))
    }
}

impl<'a> SelectorsElement for DomElement<'a> {
    type Impl = SelectorImpl;

    fn opaque(&self) -> OpaqueElement {
        OpaqueElement::new(self.node())
    }

    fn parent_element(&self) -> Option<Self> {
        self.0.parent_element()
    }

    fn parent_node_is_shadow_root(&self) -> bool {
        false
    }

    fn containing_shadow_host(&self) -> Option<Self> {
        None
    }

    fn is_pseudo_element(&self) -> bool {
        false
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        let mut cur = self.0.prev_sibling();
        while let Some(n) = cur {
            if let Some(el) = n.as_element() {
                return Some(el);
            }
            cur = n.prev_sibling();
        }
        None
    }

    fn next_sibling_element(&self) -> Option<Self> {
        let mut cur = self.0.next_sibling();
        while let Some(n) = cur {
            if let Some(el) = n.as_element() {
                return Some(el);
            }
            cur = n.next_sibling();
        }
        None
    }

    fn first_element_child(&self) -> Option<Self> {
        let mut cur = self.0.first_child();
        while let Some(n) = cur {
            if let Some(el) = n.as_element() {
                return Some(el);
            }
            cur = n.next_sibling();
        }
        None
    }

    fn is_html_element_in_html_document(&self) -> bool {
        true
    }

    fn has_local_name(&self, local_name: &LocalName) -> bool {
        &self.element().tag == local_name
    }

    fn has_namespace(&self, ns: &Namespace) -> bool {
        ns == &ns!(html)
    }

    fn is_same_type(&self, other: &Self) -> bool {
        self.element().tag == other.element().tag
    }

    fn attr_matches(
        &self,
        ns: &NamespaceConstraint<&StyloNamespace>,
        local_name: &StyloLocalName,
        operation: &AttrSelectorOperation<&AttrValue>,
    ) -> bool {
        match ns {
            NamespaceConstraint::Specific(n) if n.0 != ns!() => return false,
            _ => {}
        }
        let target_name: &str = local_name.as_ref();
        match self.element().get_attr(target_name) {
            Some(val) => operation.eval_str(val),
            None => false,
        }
    }

    fn match_non_ts_pseudo_class(
        &self,
        pc: &NonTSPseudoClass,
        _context: &mut MatchingContext<Self::Impl>,
    ) -> bool {
        match *pc {
            NonTSPseudoClass::Active => self.element().state.contains(ElementState::ACTIVE),
            NonTSPseudoClass::Focus => self.element().state.contains(ElementState::FOCUS),
            NonTSPseudoClass::FocusWithin => {
                self.element().state.contains(ElementState::FOCUS_WITHIN)
            }
            NonTSPseudoClass::FocusVisible => {
                self.element().state.contains(ElementState::FOCUSRING)
            }
            NonTSPseudoClass::Hover => self.element().state.contains(ElementState::HOVER),
            NonTSPseudoClass::Enabled => self.element().get_attr("disabled").is_none(),
            NonTSPseudoClass::Disabled => self.element().get_attr("disabled").is_some(),
            NonTSPseudoClass::Checked => self.element().get_attr("checked").is_some(),
            NonTSPseudoClass::AnyLink | NonTSPseudoClass::Link => {
                self.element().raw_tag == "a" && self.element().get_attr("href").is_some()
            }
            NonTSPseudoClass::Visited => false,
            _ => false,
        }
    }

    fn match_pseudo_element(
        &self,
        _pe: &PseudoElement,
        _context: &mut MatchingContext<Self::Impl>,
    ) -> bool {
        false
    }

    fn apply_selector_flags(&self, flags: ElementSelectorFlags) {
        self.node()
            .selector_flags
            .fetch_or(flags.bits(), Ordering::Relaxed);
    }

    fn is_link(&self) -> bool {
        self.element().raw_tag == "a" && self.element().get_attr("href").is_some()
    }

    fn is_html_slot_element(&self) -> bool {
        false
    }

    fn has_id(&self, id: &AtomIdent, case_sensitivity: CaseSensitivity) -> bool {
        match &self.element().id_attr {
            Some(el_id) => case_sensitivity.eq_atom(&el_id.0, &id.0),
            None => false,
        }
    }

    fn has_class(&self, name: &AtomIdent, case_sensitivity: CaseSensitivity) -> bool {
        self.element()
            .classes
            .iter()
            .any(|c| case_sensitivity.eq_atom(&c.0, &name.0))
    }

    fn has_custom_state(&self, _name: &AtomIdent) -> bool {
        false
    }

    fn imported_part(&self, _name: &AtomIdent) -> Option<AtomIdent> {
        None
    }

    fn is_part(&self, _name: &AtomIdent) -> bool {
        false
    }

    fn is_empty(&self) -> bool {
        let dom = self.0.dom();
        self.node()
            .children
            .iter()
            .all(|&cid| match &dom.nodes[cid].kind {
                NodeKind::Text(s) => s.is_empty(),
                NodeKind::Comment(_) => true,
                _ => false,
            })
    }

    fn is_root(&self) -> bool {
        self.node().id == self.0.dom().html_id
    }

    fn add_element_unique_hashes(&self, _filter: &mut BloomFilter) -> bool {
        false
    }
}

impl<'a> TElement for DomElement<'a> {
    type ConcreteNode = DomNode<'a>;
    type TraversalChildrenIterator = ChildrenIter<'a>;

    fn as_node(&self) -> Self::ConcreteNode {
        self.0
    }

    fn traversal_children(&self) -> LayoutIterator<Self::TraversalChildrenIterator> {
        LayoutIterator(ChildrenIter {
            dom: self.0.dom(),
            children: &self.node().children,
            index: 0,
        })
    }

    fn is_html_element(&self) -> bool {
        true
    }

    fn is_mathml_element(&self) -> bool {
        false
    }

    fn is_svg_element(&self) -> bool {
        self.element().raw_tag == "svg"
    }

    fn is_xul_element(&self) -> bool {
        false
    }

    fn is_html_media_element(&self) -> bool {
        false
    }

    fn style_attribute(&self) -> Option<ArcBorrow<'_, Locked<PropertyDeclarationBlock>>> {
        self.element().inline_style.as_ref().map(|a| a.borrow_arc())
    }

    fn animation_rule(
        &self,
        _context: &SharedStyleContext,
    ) -> Option<ServoArc<Locked<PropertyDeclarationBlock>>> {
        None
    }

    fn transition_rule(
        &self,
        _context: &SharedStyleContext,
    ) -> Option<ServoArc<Locked<PropertyDeclarationBlock>>> {
        None
    }

    fn state(&self) -> ElementState {
        self.element().state
    }

    fn has_part_attr(&self) -> bool {
        false
    }

    fn exports_any_part(&self) -> bool {
        false
    }

    fn id(&self) -> Option<&WeakAtom> {
        self.element().id_attr.as_ref().map(|id| &id.0)
    }

    fn each_class<F>(&self, mut callback: F)
    where
        F: FnMut(&AtomIdent),
    {
        for c in &self.element().classes {
            callback(c);
        }
    }

    fn each_custom_state<F>(&self, _callback: F)
    where
        F: FnMut(&AtomIdent),
    {
    }

    fn each_attr_name<F>(&self, mut callback: F)
    where
        F: FnMut(&StyloLocalName),
    {
        for a in &self.element().attrs {
            let local = StyloLocalName::from(a.raw_name.as_str());
            callback(&local);
        }
    }

    fn has_dirty_descendants(&self) -> bool {
        self.node().flag(FLAG_DIRTY_DESCENDANTS)
    }

    fn has_snapshot(&self) -> bool {
        self.node().flag(FLAG_HAS_SNAPSHOT)
    }

    fn handled_snapshot(&self) -> bool {
        self.node().flag(FLAG_HANDLED_SNAPSHOT)
    }

    unsafe fn set_handled_snapshot(&self) {
        self.node().set_flag(FLAG_HANDLED_SNAPSHOT);
    }

    unsafe fn set_dirty_descendants(&self) {
        self.node().set_flag(FLAG_DIRTY_DESCENDANTS);
    }

    unsafe fn unset_dirty_descendants(&self) {
        self.node().unset_flag(FLAG_DIRTY_DESCENDANTS);
    }

    fn store_children_to_process(&self, n: isize) {
        self.node().children_to_process.store(n, Ordering::Relaxed);
    }

    fn did_process_child(&self) -> isize {
        self.node()
            .children_to_process
            .fetch_sub(1, Ordering::AcqRel)
            - 1
    }

    unsafe fn ensure_data(&self) -> ElementDataMut<'_> {
        self.node().set_flag(FLAG_HAS_STYLO_DATA);
        self.node().stylo_data.borrow_mut()
    }

    unsafe fn clear_data(&self) {
        self.node().unset_flag(FLAG_HAS_STYLO_DATA);
        *self.node().stylo_data.borrow_mut() = ElementData::default();
    }

    fn has_data(&self) -> bool {
        self.node().flag(FLAG_HAS_STYLO_DATA)
    }

    fn borrow_data(&self) -> Option<ElementDataRef<'_>> {
        if self.has_data() {
            Some(self.node().stylo_data.borrow())
        } else {
            None
        }
    }

    fn mutate_data(&self) -> Option<ElementDataMut<'_>> {
        if self.has_data() {
            Some(self.node().stylo_data.borrow_mut())
        } else {
            None
        }
    }

    fn skip_item_display_fixup(&self) -> bool {
        false
    }

    fn may_have_animations(&self) -> bool {
        self.node().flag(FLAG_MAY_HAVE_ANIMATIONS)
    }

    fn set_may_have_animations(&self) {
        self.node().set_flag(FLAG_MAY_HAVE_ANIMATIONS);
    }

    fn has_animations(&self, _context: &SharedStyleContext) -> bool {
        false
    }

    fn has_css_animations(
        &self,
        _context: &SharedStyleContext,
        _pseudo_element: Option<PseudoElement>,
    ) -> bool {
        false
    }

    fn has_css_transitions(
        &self,
        _context: &SharedStyleContext,
        _pseudo_element: Option<PseudoElement>,
    ) -> bool {
        false
    }

    fn shadow_root(&self) -> Option<DomShadowRoot<'a>> {
        None
    }

    fn containing_shadow(&self) -> Option<DomShadowRoot<'a>> {
        None
    }

    fn lang_attr(&self) -> Option<AttrValue> {
        self.element()
            .get_attr("lang")
            .map(AttrValue::from)
    }

    fn match_element_lang(
        &self,
        _override_lang: Option<Option<AttrValue>>,
        _value: &Lang,
    ) -> bool {
        false
    }

    fn is_html_document_body_element(&self) -> bool {
        self.node().id == self.0.dom().body_id
    }

    fn synthesize_presentational_hints_for_legacy_attributes<'b, V>(
        &self,
        _visited_handling: selectors::matching::VisitedHandlingMode,
        _hints: &mut V,
    ) where
        V: Push<ApplicableDeclarationBlock<'b>>,
        Self: 'b,
    {
    }

    fn local_name(&self) -> &LocalName {
        &self.element().tag
    }

    fn namespace(&self) -> &Namespace {
        static HTML_NS: Namespace = ns!(html);
        &HTML_NS
    }

    fn query_container_size(
        &self,
        _display: &style::values::specified::box_::Display,
    ) -> euclid::Size2D<Option<app_units::Au>, euclid::UnknownUnit> {
        euclid::Size2D::new(None, None)
    }

    fn has_selector_flags(&self, flags: ElementSelectorFlags) -> bool {
        let cur = ElementSelectorFlags::from_bits_truncate(
            self.node().selector_flags.load(Ordering::Relaxed),
        );
        cur.contains(flags)
    }

    fn relative_selector_search_direction(&self) -> ElementSelectorFlags {
        let cur = ElementSelectorFlags::from_bits_truncate(
            self.node().selector_flags.load(Ordering::Relaxed),
        );
        cur.intersection(ElementSelectorFlags::RELATIVE_SELECTOR_SEARCH_DIRECTION_ANCESTOR_SIBLING)
    }

    fn get_attr(&self, attr: &StyloLocalName, _namespace: &StyloNamespace) -> Option<String> {
        let name: &str = attr.as_ref();
        self.element().get_attr(name).map(|s| s.to_string())
    }
}
