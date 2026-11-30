use bytemuck::{Pod, Zeroable};
use keel_dom::{NodeId, Rect};

/// Maximum number of compositor layers uploaded into the GPU layer storage buffer.
/// 256 layers * 32 bytes = 8 KiB, trivially updated at 120-240Hz without rebuilding geometry.
pub const MAX_COMPOSITOR_LAYERS: usize = 256;

/// Per-layer compositor state stored on `DisplayList::layers`.
///
/// The compositor can mutate `scroll_offset`, `translate`, or `opacity` and call
/// `GpuRenderer::update_layers(&queue, &layers)` at 120-240Hz without rebuilding
/// quads/glyphs or blocking on V8.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompositorLayer {
    pub node_id: NodeId,
    /// Current compositor scroll offset `[x, y]` in CSS px.
    pub scroll_offset: [f32; 2],
    /// Maximum valid scroll offset `[max_x, max_y]` in CSS px.
    pub max_scroll: [f32; 2],
    /// Optional clip rectangle in CSS px (`None` = unclipped).
    pub clip_rect: Option<Rect>,
    /// Additional GPU compositor translation `[dx, dy]` in CSS px (e.g. CSS transitions / overscroll).
    pub translate: [f32; 2],
    /// Additional GPU compositor opacity multiplier (`0.0..=1.0`, default `1.0`).
    pub opacity: f32,
    /// Viewport / client rect of this layer in CSS px.
    pub viewport_rect: Rect,
    /// Index of the parent layer in `DisplayList::layers` (`0` for root-attached layers).
    pub parent_layer: u32,
    /// Layout-time `scroll_offset` already baked into vertex positions when the `DisplayList`
    /// was constructed. The GPU applies `-(scroll_offset - base_scroll_offset) + translate`.
    pub base_scroll_offset: [f32; 2],
}

impl Default for CompositorLayer {
    fn default() -> Self {
        Self {
            node_id: 0,
            scroll_offset: [0.0, 0.0],
            max_scroll: [0.0, 0.0],
            clip_rect: None,
            translate: [0.0, 0.0],
            opacity: 1.0,
            viewport_rect: Rect::default(),
            parent_layer: 0,
            base_scroll_offset: [0.0, 0.0],
        }
    }
}

impl CompositorLayer {
    /// Constructs the unclipped root identity layer (`layer_id == 0`).
    pub fn root(node_id: NodeId, viewport_rect: Rect) -> Self {
        Self {
            node_id,
            scroll_offset: [0.0, 0.0],
            max_scroll: [0.0, 0.0],
            clip_rect: None,
            translate: [0.0, 0.0],
            opacity: 1.0,
            viewport_rect,
            parent_layer: 0,
            base_scroll_offset: [0.0, 0.0],
        }
    }
}

/// 32-byte GPU storage buffer element matching `struct GpuLayer` in `quad.wgsl` and `glyph.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable, PartialEq)]
pub struct GpuLayer {
    /// `[dx, dy, opacity, clip_enabled (1.0 or 0.0)]`
    pub transform_opacity: [f32; 4],
    /// `[min_x, min_y, max_x, max_y]` in CSS pixels.
    pub clip_rect: [f32; 4],
}

impl GpuLayer {
    pub const IDENTITY: Self = Self {
        transform_opacity: [0.0, 0.0, 1.0, 0.0],
        clip_rect: [0.0, 0.0, 0.0, 0.0],
    };
}

/// Flattens a hierarchical `CompositorLayer` slice (where `parent_layer < index`) into
/// resolved GPU layer uniforms with inherited translation, opacity, and intersected clip rects.
pub fn pack_gpu_layers(layers: &[CompositorLayer]) -> Vec<GpuLayer> {
    if layers.is_empty() {
        return vec![GpuLayer::IDENTITY];
    }

    let count = layers.len().min(MAX_COMPOSITOR_LAYERS);
    let mut resolved_offsets: Vec<(f32, f32)> = Vec::with_capacity(count);
    let mut resolved_opacity: Vec<f32> = Vec::with_capacity(count);
    let mut resolved_clips: Vec<Option<Rect>> = Vec::with_capacity(count);
    let mut out = Vec::with_capacity(count);

    for (i, layer) in layers.iter().take(count).enumerate() {
        let own_dx = layer.translate[0] - (layer.scroll_offset[0] - layer.base_scroll_offset[0]);
        let own_dy = layer.translate[1] - (layer.scroll_offset[1] - layer.base_scroll_offset[1]);
        let own_op = layer.opacity.clamp(0.0, 1.0);

        let (total_dx, total_dy, total_op, eff_clip) =
            if i > 0 && (layer.parent_layer as usize) < i {
                let p = layer.parent_layer as usize;
                let (pdx, pdy) = resolved_offsets[p];
                let pop = resolved_opacity[p];
                let pclip = resolved_clips[p];

                let shifted_own_clip = layer.clip_rect.map(|r| Rect {
                    x: r.x + pdx,
                    y: r.y + pdy,
                    width: r.width,
                    height: r.height,
                });
                let eff_clip = match (pclip, shifted_own_clip) {
                    (Some(a), Some(b)) => Some(a.intersect(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                (
                    pdx + own_dx,
                    pdy + own_dy,
                    (pop * own_op).clamp(0.0, 1.0),
                    eff_clip,
                )
            } else {
                (own_dx, own_dy, own_op, layer.clip_rect)
            };

        resolved_offsets.push((total_dx, total_dy));
        resolved_opacity.push(total_op);
        resolved_clips.push(eff_clip);

        let (clip_enabled, clip_rect) = match eff_clip {
            Some(r) => (1.0, [r.x, r.y, r.x + r.width, r.y + r.height]),
            None => (0.0, [0.0, 0.0, 0.0, 0.0]),
        };
        out.push(GpuLayer {
            transform_opacity: [total_dx, total_dy, total_op, clip_enabled],
            clip_rect,
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_gpu_layers_inherits_parent_scroll_clip_and_opacity() {
        let root = CompositorLayer::root(
            1,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
        );
        let parent = CompositorLayer {
            node_id: 2,
            scroll_offset: [0.0, 40.0],
            max_scroll: [0.0, 300.0],
            clip_rect: Some(Rect {
                x: 10.0,
                y: 20.0,
                width: 400.0,
                height: 300.0,
            }),
            translate: [5.0, 0.0],
            opacity: 0.8,
            viewport_rect: Rect {
                x: 10.0,
                y: 20.0,
                width: 400.0,
                height: 300.0,
            },
            parent_layer: 0,
            base_scroll_offset: [0.0, 0.0],
        };
        let child = CompositorLayer {
            node_id: 3,
            scroll_offset: [10.0, 15.0],
            max_scroll: [100.0, 100.0],
            clip_rect: Some(Rect {
                x: 0.0,
                y: 50.0,
                width: 200.0,
                height: 150.0,
            }),
            translate: [0.0, 0.0],
            opacity: 0.5,
            viewport_rect: Rect {
                x: 0.0,
                y: 50.0,
                width: 200.0,
                height: 150.0,
            },
            parent_layer: 1,
            base_scroll_offset: [0.0, 0.0],
        };

        let packed = pack_gpu_layers(&[root, parent, child]);
        assert_eq!(packed.len(), 3);
        assert_eq!(packed[0], GpuLayer::IDENTITY);
        assert_eq!(packed[1].transform_opacity, [5.0, -40.0, 0.8, 1.0]);
        assert_eq!(packed[1].clip_rect, [10.0, 20.0, 410.0, 320.0]);
        // Child shifted by parent offset (+5, -40): own clip becomes (5, 10, 205, 160),
        // intersected with parent clip (10, 20, 410, 320) -> (10, 20, 205, 160).
        assert_eq!(packed[2].transform_opacity, [-5.0, -55.0, 0.4, 1.0]);
        assert_eq!(packed[2].clip_rect, [10.0, 20.0, 205.0, 160.0]);
    }
}
