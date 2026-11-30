use bytemuck::{Pod, Zeroable};
use keel_dom::{NodeId, Rect};

/// Maximum number of compositor layers uploaded into the GPU layer storage buffer.
/// 256 layers * 48 bytes = 12 KiB, trivially updated at 120-240Hz without rebuilding geometry.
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
    /// Corner radii `[tl, tr, br, bl]` in CSS px for rounded `overflow: hidden` SDF clipping.
    pub clip_radii: [f32; 4],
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
            clip_radii: [0.0; 4],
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
            clip_radii: [0.0; 4],
            translate: [0.0, 0.0],
            opacity: 1.0,
            viewport_rect,
            parent_layer: 0,
            base_scroll_offset: [0.0, 0.0],
        }
    }

    /// Constructs an unclipped 2D affine transform layer (`[m00, m01, m10, m11, tx, ty]`).
    ///
    /// For unclipped transform layers (`clip_rect == None`), the 2x2 linear matrix is stored
    /// in `clip_radii` (`[m00, m01, m10, m11]`) and translation in `translate` (`[tx, ty]`),
    /// keeping `CompositorLayer`'s field layout backward-compatible across crates.
    pub fn with_affine(
        node_id: NodeId,
        viewport_rect: Rect,
        parent_layer: u32,
        affine: [f32; 6],
    ) -> Self {
        let is_zero_scale = affine[0].abs() < 1e-6
            && affine[1].abs() < 1e-6
            && affine[2].abs() < 1e-6
            && affine[3].abs() < 1e-6;
        Self {
            node_id,
            scroll_offset: [0.0, 0.0],
            max_scroll: [0.0, 0.0],
            clip_rect: None,
            clip_radii: if is_zero_scale {
                [0.0; 4]
            } else {
                [affine[0], affine[1], affine[2], affine[3]]
            },
            translate: [affine[4], affine[5]],
            opacity: if is_zero_scale { 0.0 } else { 1.0 },
            viewport_rect,
            parent_layer,
            base_scroll_offset: [0.0, 0.0],
        }
    }

    /// Returns this layer's local 2x2 linear matrix `[m00, m01, m10, m11]`.
    #[inline]
    pub fn local_linear_matrix(&self) -> [f32; 4] {
        if self.clip_rect.is_none()
            && (self.clip_radii[0] != 0.0
                || self.clip_radii[1] != 0.0
                || self.clip_radii[2] != 0.0
                || self.clip_radii[3] != 0.0)
        {
            self.clip_radii
        } else {
            [1.0, 0.0, 0.0, 1.0]
        }
    }
}

/// 64-byte GPU storage buffer element matching `struct GpuLayer` in `quad.wgsl` and `glyph.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable, PartialEq)]
pub struct GpuLayer {
    /// `[dx, dy, opacity, clip_enabled (1.0 or 0.0)]`
    pub transform_opacity: [f32; 4],
    /// `[min_x, min_y, max_x, max_y]` in CSS pixels.
    pub clip_rect: [f32; 4],
    /// `[tl, tr, br, bl]` corner radii of `clip_rect` in CSS pixels.
    pub clip_radii: [f32; 4],
    /// 2x2 affine linear part `[m00, m01, m10, m11]` (identity `[1.0, 0.0, 0.0, 1.0]`).
    pub affine: [f32; 4],
}

impl GpuLayer {
    pub const IDENTITY: Self = Self {
        transform_opacity: [0.0, 0.0, 1.0, 0.0],
        clip_rect: [0.0, 0.0, 0.0, 0.0],
        clip_radii: [0.0, 0.0, 0.0, 0.0],
        affine: [1.0, 0.0, 0.0, 1.0],
    };
}

/// Computes the effective corner radii `[tl, tr, br, bl]` of the intersection `eff = a ∩ b`
/// of two axis-aligned rounded clip rects.
fn intersect_clip_radii(a: Rect, a_radii: [f32; 4], b: Rect, b_radii: [f32; 4], eff: Rect) -> [f32; 4] {
    if eff.width <= 0.0 || eff.height <= 0.0 {
        return [0.0; 4];
    }
    const EPS: f32 = 0.01;
    let a_l = (eff.x - a.x).abs() < EPS;
    let a_t = (eff.y - a.y).abs() < EPS;
    let a_r = ((eff.x + eff.width) - (a.x + a.width)).abs() < EPS;
    let a_b = ((eff.y + eff.height) - (a.y + a.height)).abs() < EPS;

    let b_l = (eff.x - b.x).abs() < EPS;
    let b_t = (eff.y - b.y).abs() < EPS;
    let b_r = ((eff.x + eff.width) - (b.x + b.width)).abs() < EPS;
    let b_b = ((eff.y + eff.height) - (b.y + b.height)).abs() < EPS;

    let corner = |from_a: bool, ra: f32, from_b: bool, rb: f32| -> f32 {
        match (from_a, from_b) {
            (true, true) => ra.max(rb),
            (false, true) => rb,
            (true, false) => ra,
            (false, false) => 0.0,
        }
    };

    [
        corner(a_l && a_t, a_radii[0], b_l && b_t, b_radii[0]),
        corner(a_r && a_t, a_radii[1], b_r && b_t, b_radii[1]),
        corner(a_r && a_b, a_radii[2], b_r && b_b, b_radii[2]),
        corner(a_l && a_b, a_radii[3], b_l && b_b, b_radii[3]),
    ]
}

/// Flattens a hierarchical `CompositorLayer` slice (where `parent_layer < index`) into
/// resolved GPU layer uniforms with inherited 2D affine transforms, translation, opacity,
/// and intersected clip rects.
pub fn pack_gpu_layers(layers: &[CompositorLayer]) -> Vec<GpuLayer> {
    if layers.is_empty() {
        return vec![GpuLayer::IDENTITY];
    }

    let count = layers.len().min(MAX_COMPOSITOR_LAYERS);
    let mut resolved_matrices: Vec<[f32; 6]> = Vec::with_capacity(count);
    let mut resolved_opacity: Vec<f32> = Vec::with_capacity(count);
    let mut resolved_clips: Vec<Option<(Rect, [f32; 4])>> = Vec::with_capacity(count);
    let mut out = Vec::with_capacity(count);

    for (i, layer) in layers.iter().take(count).enumerate() {
        let own_dx = layer.translate[0] - (layer.scroll_offset[0] - layer.base_scroll_offset[0]);
        let own_dy = layer.translate[1] - (layer.scroll_offset[1] - layer.base_scroll_offset[1]);
        let own_lin = layer.local_linear_matrix();
        let own_op = layer.opacity.clamp(0.0, 1.0);

        let (total_m, total_op, eff_clip) =
            if i > 0 && (layer.parent_layer as usize) < i {
                let p = layer.parent_layer as usize;
                let pm = resolved_matrices[p];
                let pop = resolved_opacity[p];
                let pclip = resolved_clips[p];

                // Compose parent * own 2x3 affine matrices:
                // M = [pm00*om00 + pm01*om10, pm00*om01 + pm01*om11,
                //      pm10*om00 + pm11*om10, pm10*om01 + pm11*om11,
                //      pm00*odx  + pm01*ody + ptx, pm10*odx + pm11*ody + pty]
                let m00 = pm[0] * own_lin[0] + pm[1] * own_lin[2];
                let m01 = pm[0] * own_lin[1] + pm[1] * own_lin[3];
                let m10 = pm[2] * own_lin[0] + pm[3] * own_lin[2];
                let m11 = pm[2] * own_lin[1] + pm[3] * own_lin[3];
                let tx = pm[0] * own_dx + pm[1] * own_dy + pm[4];
                let ty = pm[2] * own_dx + pm[3] * own_dy + pm[5];

                let shifted_own_clip = layer.clip_rect.map(|r| {
                    // Transform clip rect axis-aligned bounding box by parent affine matrix.
                    let corners = [
                        (r.x, r.y),
                        (r.x + r.width, r.y),
                        (r.x, r.y + r.height),
                        (r.x + r.width, r.y + r.height),
                    ];
                    let mut min_x = f32::INFINITY;
                    let mut min_y = f32::INFINITY;
                    let mut max_x = f32::NEG_INFINITY;
                    let mut max_y = f32::NEG_INFINITY;
                    for (cx, cy) in corners {
                        let wx = pm[0] * cx + pm[1] * cy + pm[4];
                        let wy = pm[2] * cx + pm[3] * cy + pm[5];
                        min_x = min_x.min(wx);
                        min_y = min_y.min(wy);
                        max_x = max_x.max(wx);
                        max_y = max_y.max(wy);
                    }
                    (
                        Rect {
                            x: min_x,
                            y: min_y,
                            width: (max_x - min_x).max(0.0),
                            height: (max_y - min_y).max(0.0),
                        },
                        layer.clip_radii,
                    )
                });
                let eff_clip = match (pclip, shifted_own_clip) {
                    (Some((a, ar)), Some((b, br))) => {
                        let inter = a.intersect(b);
                        let ir = intersect_clip_radii(a, ar, b, br, inter);
                        Some((inter, ir))
                    }
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                ([m00, m01, m10, m11, tx, ty], (pop * own_op).clamp(0.0, 1.0), eff_clip)
            } else {
                (
                    [own_lin[0], own_lin[1], own_lin[2], own_lin[3], own_dx, own_dy],
                    own_op,
                    layer.clip_rect.map(|r| (r, layer.clip_radii)),
                )
            };

        resolved_matrices.push(total_m);
        resolved_opacity.push(total_op);
        resolved_clips.push(eff_clip);

        let (clip_enabled, clip_rect, clip_radii) = match eff_clip {
            Some((r, radii)) => (1.0, [r.x, r.y, r.x + r.width, r.y + r.height], radii),
            None => (0.0, [0.0, 0.0, 0.0, 0.0], [0.0; 4]),
        };
        out.push(GpuLayer {
            transform_opacity: [total_m[4], total_m[5], total_op, clip_enabled],
            clip_rect,
            clip_radii,
            affine: [total_m[0], total_m[1], total_m[2], total_m[3]],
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
            clip_radii: [12.0, 12.0, 12.0, 12.0],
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
            clip_radii: [6.0, 6.0, 6.0, 6.0],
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
        assert_eq!(packed[1].clip_radii, [12.0, 12.0, 12.0, 12.0]);
        // Child shifted by parent offset (+5, -40): own clip becomes (5, 10, 205, 160),
        // intersected with parent clip (10, 20, 410, 320) -> (10, 20, 205, 160).
        // TL corner comes from parent (12.0), BR comes from child (6.0), TR & BL are mixed edges (0.0).
        assert_eq!(packed[2].transform_opacity, [-5.0, -55.0, 0.4, 1.0]);
        assert_eq!(packed[2].clip_rect, [10.0, 20.0, 205.0, 160.0]);
        assert_eq!(packed[2].clip_radii, [12.0, 0.0, 6.0, 0.0]);
    }

    #[test]
    fn gpu_layer_alignment_and_nested_rounded_clip_preservation() {
        assert_eq!(std::mem::size_of::<GpuLayer>(), 64);
        assert_eq!(std::mem::size_of::<GpuLayer>() % 16, 0);

        let root = CompositorLayer::root(
            0,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
        );
        let rounded_parent = CompositorLayer {
            node_id: 1,
            clip_rect: Some(Rect {
                x: 20.0,
                y: 20.0,
                width: 300.0,
                height: 200.0,
            }),
            clip_radii: [10.0, 10.0, 10.0, 10.0],
            parent_layer: 0,
            ..Default::default()
        };
        // Unrounded child scroller with identical bounds inherits parent's rounded corners
        let unrounded_child = CompositorLayer {
            node_id: 2,
            clip_rect: Some(Rect {
                x: 20.0,
                y: 20.0,
                width: 300.0,
                height: 200.0,
            }),
            clip_radii: [0.0; 4],
            parent_layer: 1,
            ..Default::default()
        };
        // Strictly inset rounded child keeps its own radii
        let inner_rounded = CompositorLayer {
            node_id: 3,
            clip_rect: Some(Rect {
                x: 40.0,
                y: 40.0,
                width: 100.0,
                height: 80.0,
            }),
            clip_radii: [4.0, 8.0, 12.0, 16.0],
            parent_layer: 1,
            ..Default::default()
        };

        let packed = pack_gpu_layers(&[root, rounded_parent, unrounded_child, inner_rounded]);
        assert_eq!(packed[1].clip_radii, [10.0, 10.0, 10.0, 10.0]);
        assert_eq!(packed[2].clip_radii, [10.0, 10.0, 10.0, 10.0]);
        assert_eq!(packed[3].clip_radii, [4.0, 8.0, 12.0, 16.0]);
    }
}
