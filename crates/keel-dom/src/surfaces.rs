use crate::NodeId;
use std::collections::HashMap;
use std::sync::Arc;

/// CPU-backed RGBA8 bitmap surface attached to a DOM node (e.g. Canvas 2D backing store).
///
/// Pixel layout is **straight (unpremultiplied) RGBA8** (`[r, g, b, a]` per pixel in sRGB,
/// row-major top-to-bottom, `rgba.len() == (width * height * 4) as usize`), matching
/// `keel-render`'s `texture.wgsl` straight-alpha upload path (`TEXTURE_FLAG_PREMULTIPLIED == 0`).
#[derive(Debug, Clone)]
pub struct SurfaceBitmap {
    pub width: u32,
    pub height: u32,
    /// Straight (unpremultiplied) RGBA8 pixels (`width * height * 4` bytes).
    pub rgba: Arc<[u8]>,
    /// Monotonically incremented whenever pixel contents change so GPU texture caches
    /// can skip redundant uploads when unchanged.
    pub generation: u64,
}

impl SurfaceBitmap {
    /// Creates a new straight RGBA8 `SurfaceBitmap`.
    pub fn new(width: u32, height: u32, rgba: Arc<[u8]>, generation: u64) -> Self {
        Self {
            width,
            height,
            rgba,
            generation,
        }
    }

    #[inline]
    pub fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && (self.width as usize)
                .checked_mul(self.height as usize)
                .and_then(|n| n.checked_mul(4))
                == Some(self.rgba.len())
    }
}

/// Decoded intrinsic CSS-pixel dimensions for a replaced element (e.g. `<img>`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IntrinsicSize {
    pub width: f32,
    pub height: f32,
}

impl IntrinsicSize {
    #[inline]
    pub fn new(width: f32, height: f32) -> Self {
        Self { width, height }
    }

    #[inline]
    pub fn aspect_ratio(&self) -> Option<f32> {
        if self.width > 0.0 && self.height > 0.0 {
            Some(self.width / self.height)
        } else {
            None
        }
    }
}

/// Shared per-DOM registry of pixel/GPU surfaces and decoded intrinsic sizes for replaced
/// elements (`<img>`, `<canvas>`).
///
/// Entries are automatically reclaimed when their owning `NodeId` is removed in
/// `Dom::reclaim_if_detached`.
#[derive(Debug, Default)]
pub struct SurfaceStore {
    /// Canvas 2D CPU RGBA8 backing bitmaps (written by Canvas 2D in Wave 2B).
    pub canvas_bitmaps: HashMap<NodeId, SurfaceBitmap>,
    /// External GPU texture handles (written by WebGPU `GPUCanvasContext` in Wave 3 and
    /// resolved via `GpuRenderer::register_external_texture` for zero-copy compositing).
    pub external_textures: HashMap<NodeId, u64>,
    /// Decoded natural dimensions for `<img>` nodes so `keel-layout` and
    /// `HTMLImageElement.naturalWidth`/`naturalHeight` share exact dimensions.
    pub image_sizes: HashMap<NodeId, IntrinsicSize>,
}

impl SurfaceStore {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn set_canvas_bitmap(&mut self, id: NodeId, bitmap: SurfaceBitmap) {
        self.canvas_bitmaps.insert(id, bitmap);
    }

    #[inline]
    pub fn get_canvas_bitmap(&self, id: NodeId) -> Option<&SurfaceBitmap> {
        self.canvas_bitmaps.get(&id)
    }

    #[inline]
    pub fn remove_canvas_bitmap(&mut self, id: NodeId) -> Option<SurfaceBitmap> {
        self.canvas_bitmaps.remove(&id)
    }

    #[inline]
    pub fn set_external_texture(&mut self, id: NodeId, handle: u64) {
        self.external_textures.insert(id, handle);
    }

    #[inline]
    pub fn get_external_texture(&self, id: NodeId) -> Option<u64> {
        self.external_textures.get(&id).copied()
    }

    #[inline]
    pub fn remove_external_texture(&mut self, id: NodeId) -> Option<u64> {
        self.external_textures.remove(&id)
    }

    #[inline]
    pub fn set_image_size(&mut self, id: NodeId, size: IntrinsicSize) {
        self.image_sizes.insert(id, size);
    }

    #[inline]
    pub fn get_image_size(&self, id: NodeId) -> Option<IntrinsicSize> {
        self.image_sizes.get(&id).copied()
    }

    #[inline]
    pub fn remove_image_size(&mut self, id: NodeId) -> Option<IntrinsicSize> {
        self.image_sizes.remove(&id)
    }

    /// Removes all surface entries associated with `id` (called when reclaiming a DOM node).
    #[inline]
    pub fn remove_node(&mut self, id: NodeId) {
        self.canvas_bitmaps.remove(&id);
        self.external_textures.remove(&id);
        self.image_sizes.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Dom;

    #[test]
    fn surface_store_cleans_up_on_reclaim() {
        let mut dom = Dom::new();
        let img = dom.create_element("img");
        let canvas = dom.create_element("canvas");

        dom.surfaces
            .set_image_size(img, IntrinsicSize::new(320.0, 200.0));
        dom.surfaces.set_canvas_bitmap(
            canvas,
            SurfaceBitmap::new(2, 2, Arc::from(vec![255u8; 16]), 1),
        );
        dom.surfaces.set_external_texture(canvas, 42);

        assert_eq!(
            dom.surfaces.get_image_size(img),
            Some(IntrinsicSize::new(320.0, 200.0))
        );
        assert_eq!(dom.surfaces.get_external_texture(canvas), Some(42));
        assert!(dom.surfaces.get_canvas_bitmap(canvas).is_some());

        // Reclaim detached nodes and verify all surface entries are removed
        assert_eq!(dom.reclaim_if_detached(img), 1);
        assert_eq!(dom.reclaim_if_detached(canvas), 1);
        assert!(dom.surfaces.get_image_size(img).is_none());
        assert!(dom.surfaces.get_canvas_bitmap(canvas).is_none());
        assert!(dom.surfaces.get_external_texture(canvas).is_none());
    }

    #[test]
    fn changing_img_src_invalidates_cached_image_size() {
        let mut dom = Dom::new();
        let img = dom.create_element("img");
        dom.append_child(dom.body_id, img);
        dom.surfaces
            .set_image_size(img, IntrinsicSize::new(100.0, 50.0));
        dom.set_attribute(img, "src", "data:image/png;base64,AAAA");
        assert!(dom.surfaces.get_image_size(img).is_none());
    }
}
