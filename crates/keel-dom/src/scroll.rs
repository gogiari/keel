use crate::{Dom, Node, NodeId, Rect};
use style::values::specified::box_::Overflow as StyloOverflow;

impl Rect {
    /// Returns the axis-aligned intersection of `self` and `other` (with non-negative width/height).
    #[inline]
    pub fn intersect(&self, other: Rect) -> Rect {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.width).min(other.x + other.width);
        let y1 = (self.y + self.height).min(other.y + other.height);
        Rect {
            x: x0,
            y: y0,
            width: (x1 - x0).max(0.0),
            height: (y1 - y0).max(0.0),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }
}

#[inline]
fn sanitize_scroll(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

impl Node {
    /// Returns the node's inner client (padding-box) `[width, height]` in CSS pixels.
    pub fn client_size(&self) -> [f32; 2] {
        let l = self.final_layout;
        if l.size.width > 0.0 || l.size.height > 0.0 {
            let w = (l.size.width - l.border.left - l.border.right - l.scrollbar_size.width).max(0.0);
            let h = (l.size.height - l.border.top - l.border.bottom - l.scrollbar_size.height).max(0.0);
            [w, h]
        } else {
            [self.abs_rect.width.max(0.0), self.abs_rect.height.max(0.0)]
        }
    }

    /// Returns the node's padding-box rectangle in viewport CSS pixels (used for overflow clipping).
    pub fn padding_box_rect(&self) -> Rect {
        let b = self.final_layout.border;
        let sb = self.final_layout.scrollbar_size;
        Rect {
            x: self.abs_rect.x + b.left,
            y: self.abs_rect.y + b.top,
            width: (self.abs_rect.width - b.left - b.right - sb.width).max(0.0),
            height: (self.abs_rect.height - b.top - b.bottom - sb.height).max(0.0),
        }
    }

    /// Returns `(clips_x, clips_y)` based on computed/Taffy CSS `overflow`.
    pub fn overflow_clip_axes(&self) -> (bool, bool) {
        let tx = self.taffy_style.overflow.x != taffy::Overflow::Visible;
        let ty = self.taffy_style.overflow.y != taffy::Overflow::Visible;
        if tx || ty {
            return (tx, ty);
        }
        if let Some(cv) = self.computed_values() {
            let b = cv.get_box();
            return (
                b.overflow_x != StyloOverflow::Visible,
                b.overflow_y != StyloOverflow::Visible,
            );
        }
        (false, false)
    }

    /// True if either axis clips overflowing descendants (`hidden`, `clip`, `scroll`, or `auto`).
    #[inline]
    pub fn is_overflow_clipped(&self) -> bool {
        let (cx, cy) = self.overflow_clip_axes();
        cx || cy
    }

    /// Returns `(scroll_x, scroll_y)` indicating which axes allow user/programmatic scrolling
    /// (`overflow: scroll` or `overflow: auto`).
    pub fn scroll_container_axes(&self) -> (bool, bool) {
        if let Some(cv) = self.computed_values() {
            let b = cv.get_box();
            let sx = matches!(b.overflow_x, StyloOverflow::Scroll | StyloOverflow::Auto);
            let sy = matches!(b.overflow_y, StyloOverflow::Scroll | StyloOverflow::Auto);
            if sx || sy {
                return (sx, sy);
            }
        }
        (
            self.taffy_style.overflow.x == taffy::Overflow::Scroll,
            self.taffy_style.overflow.y == taffy::Overflow::Scroll,
        )
    }
}

impl Dom {
    /// Returns `[clientWidth, clientHeight]` in CSS pixels for `id`.
    #[inline]
    pub fn client_size(&self, id: NodeId) -> [f32; 2] {
        self.nodes.get(id).map(Node::client_size).unwrap_or([0.0, 0.0])
    }

    /// Returns `[scrollWidth, scrollHeight]` in CSS pixels (always at least `client_size`).
    #[inline]
    pub fn scroll_size(&self, id: NodeId) -> [f32; 2] {
        let Some(node) = self.nodes.get(id) else {
            return [0.0, 0.0];
        };
        let client = node.client_size();
        [
            node.scroll_size[0].max(client[0]),
            node.scroll_size[1].max(client[1]),
        ]
    }

    /// Returns the current `[scrollLeft, scrollTop]` offset in CSS pixels for `id`.
    #[inline]
    pub fn scroll_offset(&self, id: NodeId) -> [f32; 2] {
        self.nodes
            .get(id)
            .map(|n| n.scroll_offset)
            .unwrap_or([0.0, 0.0])
    }

    /// Returns the maximum valid scroll offset `[max_x, max_y]` (`>= 0.0`) for `id`.
    #[inline]
    pub fn max_scroll_offset(&self, id: NodeId) -> [f32; 2] {
        let Some(node) = self.nodes.get(id) else {
            return [0.0, 0.0];
        };
        let client = node.client_size();
        let scroll = [
            node.scroll_size[0].max(client[0]),
            node.scroll_size[1].max(client[1]),
        ];
        [(scroll[0] - client[0]).max(0.0), (scroll[1] - client[1]).max(0.0)]
    }

    /// True if `id` is a scroll container (`overflow: auto | scroll`) with overflowing content
    /// on at least one scrollable axis (or root scrolling element with overflow).
    pub fn is_scrollable(&self, id: NodeId) -> bool {
        let Some(node) = self.nodes.get(id) else {
            return false;
        };
        let (sx, sy) = node.scroll_container_axes();
        let max = self.max_scroll_offset(id);
        let is_root = id == self.html_id || id == self.body_id;
        ((sx || is_root) && max[0] > 0.5) || ((sy || is_root) && max[1] > 0.5)
    }

    /// True if `id` has CSS `overflow-x` or `overflow-y` set to `auto` or `scroll`.
    pub fn is_scroll_container(&self, id: NodeId) -> bool {
        let Some(node) = self.nodes.get(id) else {
            return false;
        };
        let (sx, sy) = node.scroll_container_axes();
        sx || sy
    }

    /// Sets `scroll_offset` on `id`, clamped to `[0.0..=max_scroll_offset(id)]`.
    /// Returns `(clamped_offset, changed)`.
    pub fn set_scroll_offset(&mut self, id: NodeId, x: f32, y: f32) -> ([f32; 2], bool) {
        let max = self.max_scroll_offset(id);
        let nx = sanitize_scroll(x).clamp(0.0, max[0]);
        let ny = sanitize_scroll(y).clamp(0.0, max[1]);
        let Some(node) = self.nodes.get_mut(id) else {
            return ([0.0, 0.0], false);
        };
        let prev = node.scroll_offset;
        let changed = (prev[0] - nx).abs() > 1e-4 || (prev[1] - ny).abs() > 1e-4;
        if changed {
            node.scroll_offset = [nx, ny];
            self.bump();
        }
        ([nx, ny], changed)
    }

    /// Adjusts `scroll_offset` on `id` by `(dx, dy)`, clamped to `[0.0..=max_scroll_offset(id)]`.
    pub fn scroll_by(&mut self, id: NodeId, dx: f32, dy: f32) -> ([f32; 2], bool) {
        let cur = self.scroll_offset(id);
        self.set_scroll_offset(id, cur[0] + sanitize_scroll(dx), cur[1] + sanitize_scroll(dy))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_offset_clamps_to_max_scroll_and_detects_scrollability() {
        let mut dom = Dom::new();
        let scroller = dom.create_element("div");
        dom.append_child(dom.body_id, scroller);

        {
            let node = dom.node_mut(scroller).unwrap();
            node.taffy_style.overflow.y = taffy::Overflow::Scroll;
            node.final_layout.size = taffy::Size {
                width: 300.0,
                height: 200.0,
            };
            node.abs_rect = Rect {
                x: 0.0,
                y: 0.0,
                width: 300.0,
                height: 200.0,
            };
            node.scroll_size = [300.0, 650.0];
        }

        assert!(dom.is_scrollable(scroller));
        assert_eq!(dom.max_scroll_offset(scroller), [0.0, 450.0]);

        let (off, changed) = dom.set_scroll_offset(scroller, 120.0, 999.0);
        assert!(changed);
        assert_eq!(off, [0.0, 450.0]);
        assert_eq!(dom.scroll_offset(scroller), [0.0, 450.0]);

        let (off2, changed2) = dom.set_scroll_offset(scroller, -50.0, -20.0);
        assert!(changed2);
        assert_eq!(off2, [0.0, 0.0]);

        let (off3, changed3) = dom.scroll_by(scroller, 0.0, 125.5);
        assert!(changed3);
        assert_eq!(off3, [0.0, 125.5]);
    }
}
