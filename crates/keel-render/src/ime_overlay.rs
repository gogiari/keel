use crate::{DisplayList, DrawBatch, QuadInstance};
use keel_layout::ImeVisualMetrics;

/// Styling configuration for the GPU IME overlay (Hangul/CJK preedit underline and caret).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImeOverlayStyle {
    /// RGBA (`0.0..=1.0`) color of the 1.5px preedit composition underline.
    pub underline_color: [f32; 4],
    /// Thickness of the preedit underline in CSS pixels (default `1.5`).
    pub underline_thickness: f32,
    /// RGBA (`0.0..=1.0`) color of the text insertion caret.
    pub caret_color: [f32; 4],
    /// Width of the caret quad in CSS pixels (default `1.5`).
    pub caret_width: f32,
}

impl Default for ImeOverlayStyle {
    fn default() -> Self {
        Self {
            // Crisp accent blue for active Korean/CJK composition underline
            underline_color: [0.145, 0.388, 0.922, 1.0],
            underline_thickness: 1.5,
            // High-contrast slate caret
            caret_color: [0.059, 0.090, 0.165, 1.0],
            caret_width: 1.5,
        }
    }
}

/// Builds GPU `QuadInstance`s for an active IME composition underline (1.5px) and caret
/// from `ImeVisualMetrics`.
pub fn build_ime_overlay_quads(
    metrics: &ImeVisualMetrics,
    layer_id: u32,
    style: &ImeOverlayStyle,
) -> Vec<QuadInstance> {
    let mut out = Vec::with_capacity(2);

    if let Some(preedit) = metrics.preedit_rect
        && preedit.width > 0.0
        && preedit.height > 0.0
    {
        let thickness = style.underline_thickness.max(1.0);
        let underline_y = preedit.y + (preedit.height - thickness).max(0.0);
        out.push(QuadInstance {
            bounds: [preedit.x, underline_y, preedit.width, thickness],
            bg_color: style.underline_color,
            border_color: [0.0; 4],
            radii: [0.0; 4],
            border_width: [0.0; 4],
            layer_id,
        });
    }

    if metrics.caret_rect.height > 0.0 {
        let caret_w = style.caret_width.max(metrics.caret_rect.width).max(1.0);
        out.push(QuadInstance {
            bounds: [
                metrics.caret_rect.x,
                metrics.caret_rect.y,
                caret_w,
                metrics.caret_rect.height,
            ],
            bg_color: style.caret_color,
            border_color: [0.0; 4],
            radii: [0.0; 4],
            border_width: [0.0; 4],
            layer_id,
        });
    }

    out
}

/// Appends the IME preedit underline and caret overlay quads onto `scene` in a dedicated
/// top-most `DrawBatch` so they always render cleanly above input backgrounds and text glyphs.
pub fn append_ime_overlay(
    scene: &mut DisplayList,
    metrics: &ImeVisualMetrics,
    layer_id: u32,
    style: &ImeOverlayStyle,
) {
    let overlay_quads = build_ime_overlay_quads(metrics, layer_id, style);
    if overlay_quads.is_empty() {
        return;
    }
    let quad_start = scene.quads.len() as u32;
    scene.quads.extend(overlay_quads);
    let quad_end = scene.quads.len() as u32;
    let glyph_pos = scene.glyphs.len() as u32;
    scene.batches.push(DrawBatch {
        quad_start,
        quad_end,
        glyph_start: glyph_pos,
        glyph_end: glyph_pos,
    });
}
