use crate::{Dom, FLAG_HAS_JS_WRAPPER, FLAG_IN_DOCUMENT, NodeId};

impl Dom {
    #[inline]
    pub fn is_core_root(&self, id: NodeId) -> bool {
        id == self.doc_id || id == self.html_id || id == self.head_id || id == self.body_id
    }

    /// Marks a node as currently referenced by a live JS wrapper.
    #[inline]
    pub fn mark_js_wrapped(&self, id: NodeId) {
        if let Some(node) = self.nodes.get(id) {
            node.set_flag(FLAG_HAS_JS_WRAPPER);
        }
    }

    /// Returns true if `root` or any descendant in its subtree currently has a live JS wrapper.
    pub fn subtree_has_js_wrapper(&self, root: NodeId) -> bool {
        let mut stack = vec![root];
        while let Some(cur) = stack.pop() {
            if let Some(node) = self.nodes.get(cur) {
                if node.flag(FLAG_HAS_JS_WRAPPER) {
                    return true;
                }
                stack.extend(node.children.iter().copied());
            }
        }
        false
    }

    /// Reclaims `id` (and its detached descendants) from `Slab<Node>` if and only if
    /// `id` is a detached root (`parent.is_none() && !FLAG_IN_DOCUMENT`), is not a core
    /// document root, and no node in its subtree still has a live JS wrapper.
    ///
    /// Returns the number of slab entries reclaimed.
    pub fn reclaim_if_detached(&mut self, id: NodeId) -> usize {
        if self.is_core_root(id) {
            return 0;
        }
        let Some(node) = self.nodes.get(id) else {
            return 0;
        };
        if node.parent.is_some() || node.flag(FLAG_IN_DOCUMENT) {
            return 0;
        }
        // Fast path: detached leaf node without wrapper.
        if node.children.is_empty() {
            if node.flag(FLAG_HAS_JS_WRAPPER) {
                return 0;
            }
            if self.active_element == Some(id) {
                self.active_element = None;
            }
            self.surfaces.remove_node(id);
            self.nodes.remove(id);
            return 1;
        }
        if self.subtree_has_js_wrapper(id) {
            return 0;
        }

        let mut stack = vec![id];
        let mut reclaimed = 0usize;
        while let Some(cur) = stack.pop() {
            if self.is_core_root(cur) || !self.nodes.contains(cur) {
                continue;
            }
            if self.active_element == Some(cur) {
                self.active_element = None;
            }
            self.surfaces.remove_node(cur);
            let removed = self.nodes.remove(cur);
            reclaimed += 1;
            stack.extend(removed.children);
        }
        reclaimed
    }

    /// Invoked by the JS runtime's `FinalizationRegistry` when the JS wrapper for `id`
    /// has been garbage-collected.
    ///
    /// Clears `FLAG_HAS_JS_WRAPPER` and walks up to the root of `id`'s detached tree
    /// (if detached), reclaiming the entire detached subtree once no live JS wrappers
    /// remain anywhere within it.
    pub fn on_wrapper_gc(&mut self, id: NodeId) -> usize {
        let Some(node) = self.nodes.get(id) else {
            return 0;
        };
        node.unset_flag(FLAG_HAS_JS_WRAPPER);
        if self.is_core_root(id) || node.flag(FLAG_IN_DOCUMENT) {
            return 0;
        }

        // Walk up to the top of the detached subtree so a detached parent whose wrapper
        // was collected earlier is reclaimed as soon as its last live child wrapper is GC'd.
        let mut root = id;
        while let Some(parent) = self.nodes.get(root).and_then(|n| n.parent) {
            root = parent;
        }
        self.reclaim_if_detached(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaims_detached_node_and_preserves_connected_and_roots() {
        let mut dom = Dom::new();
        let initial_len = dom.nodes.len();
        assert_eq!(dom.reclaim_if_detached(dom.doc_id), 0);
        assert_eq!(dom.reclaim_if_detached(dom.body_id), 0);

        let attached = dom.create_element("div");
        dom.append_child(dom.body_id, attached);
        assert_eq!(dom.reclaim_if_detached(attached), 0);
        assert_eq!(dom.nodes.len(), initial_len + 1);

        let detached = dom.create_element("span");
        assert_eq!(dom.nodes.len(), initial_len + 2);
        assert_eq!(dom.reclaim_if_detached(detached), 1);
        assert_eq!(dom.nodes.len(), initial_len + 1);
        assert!(dom.node(detached).is_none());

        // Detach `attached`, then reclaim
        dom.remove_child(dom.body_id, attached);
        assert_eq!(dom.reclaim_if_detached(attached), 1);
        assert_eq!(dom.nodes.len(), initial_len);
    }

    #[test]
    fn detached_subtree_waits_for_all_wrappers_then_reclaims_together() {
        let mut dom = Dom::new();
        let base_len = dom.nodes.len();

        let parent = dom.create_element("div");
        let child = dom.create_element("span");
        let text = dom.create_text("ephemeral");
        dom.mark_js_wrapped(parent);
        dom.mark_js_wrapped(child);
        // `text` has no JS wrapper

        dom.append_child(parent, child);
        dom.append_child(child, text);
        dom.append_child(dom.body_id, parent);
        assert_eq!(dom.nodes.len(), base_len + 3);

        // Detach subtree from document
        dom.remove_child(dom.body_id, parent);

        // Parent wrapper GC'd first while child wrapper is still alive -> must NOT reclaim
        assert_eq!(dom.on_wrapper_gc(parent), 0);
        assert_eq!(dom.nodes.len(), base_len + 3);
        assert!(dom.node(parent).is_some());
        assert!(dom.node(child).is_some());

        // Child wrapper GC'd -> entire detached subtree (parent + child + text) reclaimed
        assert_eq!(dom.on_wrapper_gc(child), 3);
        assert_eq!(dom.nodes.len(), base_len);
        assert!(dom.node(parent).is_none());
        assert!(dom.node(child).is_none());
        assert!(dom.node(text).is_none());
    }

    #[test]
    fn slab_slots_are_reused_after_reclamation() {
        let mut dom = Dom::new();
        let base_len = dom.nodes.len();
        for _ in 0..500 {
            let n = dom.create_element("div");
            let t = dom.create_text("hello");
            dom.mark_js_wrapped(n);
            dom.append_child(n, t);
            dom.append_child(dom.body_id, n);
            dom.remove_child(dom.body_id, n);
            assert_eq!(dom.on_wrapper_gc(n), 2);
        }
        assert_eq!(dom.nodes.len(), base_len);
        assert!(
            dom.nodes.capacity() < 512,
            "slab capacity grew unbounded: {}",
            dom.nodes.capacity()
        );
    }
}
