use crate::hit_test;
use keel_dom::{Dom, NodeId};
use taffy::Display;

/// Populates `node.scroll_size` across the laid-out subtree using Taffy's
/// `final_layout.scrollable_overflow_rect` and laid-out child content bounds,
/// and re-clamps `node.scroll_offset` so shrinking content never leaves an out-of-range offset.
pub fn update_scroll_sizes(dom: &mut Dom, id: NodeId) {
    let children = match dom.nodes.get(id) {
        Some(node) if node.taffy_style.display != Display::None => node.children.clone(),
        _ => {
            if let Some(node) = dom.nodes.get_mut(id) {
                node.scroll_size = [0.0, 0.0];
                node.scroll_offset = [0.0, 0.0];
            }
            return;
        }
    };

    for &c in &children {
        update_scroll_sizes(dom, c);
    }

    let (client, taffy_ov_w, taffy_ov_h, border_l, border_t, pad_r, pad_b) = {
        let node = &dom.nodes[id];
        let l = node.final_layout;
        let client = node.client_size();
        let ov_w = l.scrollable_overflow_rect.right().max(0.0);
        let ov_h = l.scrollable_overflow_rect.bottom().max(0.0);
        (
            client,
            ov_w,
            ov_h,
            l.border.left,
            l.border.top,
            l.padding.right,
            l.padding.bottom,
        )
    };

    // Fallback child content extent (in padding-box coordinates) so scroll_size is accurate
    // even for containers where Taffy's scrollable_overflow_rect excludes trailing padding or
    // manually placed children.
    let mut child_max_w = 0.0f32;
    let mut child_max_h = 0.0f32;
    for &c in &children {
        if let Some(cn) = dom.nodes.get(c) {
            if cn.taffy_style.display == Display::None
                || cn.taffy_style.position.is_out_of_flow()
            {
                continue;
            }
            let cl = cn.final_layout;
            let right = (cl.location.x + cl.size.width - border_l).max(0.0);
            let bottom = (cl.location.y + cl.size.height - border_t).max(0.0);
            if right > child_max_w {
                child_max_w = right;
            }
            if bottom > child_max_h {
                child_max_h = bottom;
            }
        }
    }
    if child_max_w > 0.0 {
        child_max_w += pad_r;
    }
    if child_max_h > 0.0 {
        child_max_h += pad_b;
    }

    let scroll_w = client[0].max(taffy_ov_w).max(child_max_w);
    let scroll_h = client[1].max(taffy_ov_h).max(child_max_h);

    if let Some(node) = dom.nodes.get_mut(id) {
        node.scroll_size = [scroll_w, scroll_h];
        let max_x = (scroll_w - client[0]).max(0.0);
        let max_y = (scroll_h - client[1]).max(0.0);
        node.scroll_offset[0] = node.scroll_offset[0].clamp(0.0, max_x);
        node.scroll_offset[1] = node.scroll_offset[1].clamp(0.0, max_y);
    }
}

/// Returns `true` if scroll container `id` has remaining scroll room in the direction `(dx, dy)`.
///
/// Sign convention matches CSS scroll offsets:
/// - `dx > 0.0` scrolls right (increases `scroll_offset[0]` toward `max_x`).
/// - `dx < 0.0` scrolls left (decreases `scroll_offset[0]` toward `0.0`).
/// - `dy > 0.0` scrolls down (increases `scroll_offset[1]` toward `max_y`).
/// - `dy < 0.0` scrolls up (decreases `scroll_offset[1]` toward `0.0`).
fn can_consume_scroll_delta(dom: &Dom, id: NodeId, dx: f32, dy: f32) -> bool {
    let Some(node) = dom.nodes.get(id) else {
        return false;
    };
    let (sx, sy) = node.scroll_container_axes();
    let is_root = id == dom.html_id || id == dom.body_id;
    let allow_x = sx || is_root;
    let allow_y = sy || is_root;
    let max = dom.max_scroll_offset(id);
    let off = node.scroll_offset;

    const EPS: f32 = 0.5;
    let can_x = allow_x
        && max[0] > EPS
        && ((dx > 0.0 && off[0] < max[0] - EPS) || (dx < 0.0 && off[0] > EPS));
    let can_y = allow_y
        && max[1] > EPS
        && ((dy > 0.0 && off[1] < max[1] - EPS) || (dy < 0.0 && off[1] > EPS));
    can_x || can_y
}

/// Finds the innermost scrollable ancestor under viewport point `(px, py)` that can consume
/// scroll delta `(dx, dy)`, supporting CSS nested scroll chaining.
///
/// - When `(dx, dy)` is non-zero, walks up from the hit-tested target: if an inner scroll
///   container has already reached its boundary in the requested direction, it chains upward
///   to the next ancestor that still has remaining scroll room.
/// - When `dx == 0.0 && dy == 0.0`, returns the innermost scrollable container under `(px, py)`.
pub fn hit_test_scroll_container(
    dom: &Dom,
    px: f32,
    py: f32,
    dx: f32,
    dy: f32,
) -> Option<NodeId> {
    let start = hit_test(dom, px, py)?;
    let has_delta = dx.abs() > 1e-4 || dy.abs() > 1e-4;
    let mut cur = Some(start);
    while let Some(id) = cur {
        if has_delta {
            if can_consume_scroll_delta(dom, id, dx, dy) {
                return Some(id);
            }
        } else if dom.is_scrollable(id) {
            return Some(id);
        }
        cur = dom.parent_of(id);
    }
    None
}

/// Returns the innermost scrollable container (regardless of boundary) under `(px, py)`,
/// useful for initiating overscroll rubber-banding when already at the top/bottom edge.
pub fn hit_test_nearest_scroll_container(dom: &Dom, px: f32, py: f32) -> Option<NodeId> {
    hit_test_scroll_container(dom, px, py, 0.0, 0.0)
}
