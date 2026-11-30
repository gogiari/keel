//! Decoupled Main/Compositor Thread <-> Engine Thread protocol and 120-240Hz compositor state.
//!
//! Architecture:
//! - **Main Thread** owns `winit::Window`, `wgpu::Surface`/`Device`/`Queue`, `GpuRenderer`,
//!   `CompositorState` (`ScrollController` + `TransitionController` + latest `Arc<DisplayList>`),
//!   `ImeState`, and `accesskit_winit::Adapter`. It NEVER blocks on V8, Stylo, Taffy, or Parley!
//! - **Engine Thread** owns `KeelEngine` (V8 + Dom + StyleEngine + TextContext), `SceneBuilder`,
//!   and HMR/DevTools state. It receives `EngineMsg` via `mpsc`, builds immutable `Arc<DisplayList>`
//!   plus incremental `AtlasUpdate`, and wakes the Main Thread via `ShellSink` (`EventLoopProxy`).

use crate::a11y::A11yAction;
use crate::devtools::DevRequest;
use crate::ime::ImeAction;
use crate::scroll_physics::{
    LINE_SCROLL_PX, ScrollController, ScrollDelta, ScrollPhase, TransitionController,
};
use keel_dom::{NodeId, Rect};
use keel_js::{DragEventKind, FileDialogOptions, MenuItemSpec, OpenWindowRequest};
use keel_layout::ImeVisualMetrics;
use keel_render::{AtlasUpdate, CompositorLayer, DisplayList, pack_gpu_layers};
use std::collections::HashSet;
use std::sync::{Arc, mpsc};
use std::time::Instant;
use winit::event::{MouseScrollDelta, TouchPhase};
use winit::event_loop::EventLoopProxy;

/// Events waking the Main / Compositor `winit` event loop (or an integration-test receiver).
pub enum ShellEvent {
    ManifestChanged,
    Devtools(DevRequest),
    #[allow(dead_code)]
    OffscreenFrame,
    AccessKit(accesskit_winit::Event),
    SceneReady {
        window_id: u64,
        frame: SceneFrame,
    },
    A11yTreeReady {
        window_id: u64,
        tree: accesskit::TreeUpdate,
    },
    CaptureScreenshot {
        window_id: u64,
        display_list: Arc<DisplayList>,
        atlas_update: Option<AtlasUpdate>,
        width: u32,
        height: u32,
        dpr: f32,
        path: String,
        reply: mpsc::Sender<serde_json::Value>,
    },
    /// Native OS file open dialog dispatched to the Main Thread (`NSOpenPanel` requires main thread on macOS).
    OpenFileDialog {
        #[allow(dead_code)]
        window_id: u64,
        opts: FileDialogOptions,
        reply: mpsc::SyncSender<Vec<String>>,
    },
    /// Native OS file save dialog dispatched to the Main Thread (`NSSavePanel` requires main thread on macOS).
    SaveFileDialog {
        #[allow(dead_code)]
        window_id: u64,
        opts: FileDialogOptions,
        reply: mpsc::SyncSender<Option<String>>,
    },
    /// Native OS application menu bar update dispatched to the Main Thread (`muda` requires main thread on macOS).
    SetNativeMenu {
        #[allow(dead_code)]
        window_id: u64,
        items: Vec<MenuItemSpec>,
    },
    /// Native OS menu bar item activation forwarded from `muda::MenuEvent`.
    MenuEvent(String),
    /// Request from JS (`window.open` / `__keelNative.openWindow`) to spawn a secondary/popover window.
    OpenWindow {
        opener_window_id: u64,
        req: OpenWindowRequest,
        reply: mpsc::SyncSender<Result<u64, String>>,
    },
    /// Request from JS (`win.close()`) to close a window by logical `KeelWindowId`.
    CloseWindow {
        window_id: u64,
    },
    /// Request from JS (`win.focus()`) to focus a window by logical `KeelWindowId`.
    FocusWindow {
        window_id: u64,
    },
    /// Cross-window `postMessage` routed via Main Thread / multi-window router.
    PostWindowMessage {
        source_window_id: u64,
        target_window_id: u64,
        payload: String,
    },
    EngineError {
        window_id: u64,
        error: String,
    },
    #[allow(dead_code)]
    Shutdown,
}

impl From<accesskit_winit::Event> for ShellEvent {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::AccessKit(event)
    }
}

/// Sink used by the Engine Thread and background watchers to wake the Main Thread or a test harness.
#[derive(Clone)]
pub enum ShellSink {
    EventLoop(EventLoopProxy<ShellEvent>),
    #[cfg_attr(not(test), allow(dead_code))]
    Channel(mpsc::Sender<ShellEvent>),
}

impl ShellSink {
    pub fn send(&self, event: ShellEvent) -> bool {
        match self {
            Self::EventLoop(proxy) => proxy.send_event(event).is_ok(),
            Self::Channel(tx) => tx.send(event).is_ok(),
        }
    }
}

/// Immutable scene snapshot published by the Engine Thread to the Main/Compositor Thread.
pub struct SceneFrame {
    pub display_list: Arc<DisplayList>,
    pub atlas_update: Option<AtlasUpdate>,
    pub width: f32,
    pub height: f32,
    pub dpr: f32,
    pub ime_allowed: bool,
    pub ime_metrics: Option<ImeVisualMetrics>,
    pub a11y_tree: Option<accesskit::TreeUpdate>,
    pub scroll_overrides: Vec<(NodeId, [f32; 2])>,
    pub has_pending_present: bool,
}

/// Messages sent from the Main/Compositor Thread to the Engine Thread (non-blocking).
pub enum EngineMsg {
    BootInitial,
    ManifestChanged,
    Resize {
        width: f32,
        height: f32,
        dpr: f32,
    },
    ThemeChanged {
        dark: bool,
    },
    PointerDown {
        x: f32,
        y: f32,
        button: i32,
    },
    PointerUp {
        x: f32,
        y: f32,
        button: i32,
    },
    Key {
        event_type: &'static str,
        key: String,
        code: String,
        shift: bool,
        ctrl: bool,
        alt: bool,
        meta: bool,
        repeat: bool,
    },
    #[allow(dead_code)]
    ClipboardShortcut(String),
    FileDrag {
        kind: DragEventKind,
        paths: Vec<String>,
        x: f32,
        y: f32,
    },
    MenuAction(String),
    WindowMessage {
        source_window_id: u64,
        payload: String,
    },
    WindowClosed {
        window_id: u64,
    },
    Ime(ImeAction),
    ScrollSync(Vec<(NodeId, [f32; 2])>),
    A11yAction(A11yAction),
    RequestA11yTree,
    Devtools(DevRequest),
    SetGpuInfo(String),
    SetWebGpuBackend(keel_js::WebGpuBackend),
    MarkPresented {
        frame_ms: f64,
    },
    Shutdown,
}

/// Main-thread compositor state driving 120-240Hz scroll physics, CSS transitions, and GPU layers
/// with zero dependency on V8, Stylo, Taffy, or Parley.
pub struct CompositorState {
    pub latest_scene: Option<Arc<DisplayList>>,
    pub active_layers: Vec<CompositorLayer>,
    tracked_nodes: HashSet<NodeId>,
    pub scroll: ScrollController,
    pub transitions: TransitionController,
    pub viewport_w: f32,
    pub viewport_h: f32,
    pub dpr: f32,
    started: Instant,
    last_tick: Instant,
    pub layers_dirty: bool,
    pub has_pending_present: bool,
}

impl CompositorState {
    pub fn new(width: f32, height: f32, dpr: f32) -> Self {
        let now = Instant::now();
        Self {
            latest_scene: None,
            active_layers: Vec::new(),
            tracked_nodes: HashSet::new(),
            scroll: ScrollController::new(),
            transitions: TransitionController::new(),
            viewport_w: width,
            viewport_h: height,
            dpr,
            started: now,
            last_tick: now,
            layers_dirty: false,
            has_pending_present: false,
        }
    }

    pub fn now_ms(&self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1000.0
    }

    /// True while scroll springs/momentum or CSS transitions require high-refresh redraw pacing.
    /// When false, `winit` switches to `ControlFlow::Wait` (0% idle CPU/GPU).
    pub fn is_animating(&self) -> bool {
        self.scroll.is_animating() || self.transitions.is_animating()
    }

    /// Adopts a freshly built `SceneFrame` from the Engine Thread without losing in-flight
    /// compositor scroll offsets or transition state.
    pub fn apply_scene_frame(&mut self, frame: &SceneFrame) {
        self.viewport_w = frame.width;
        self.viewport_h = frame.height;
        self.dpr = frame.dpr;
        self.has_pending_present |= frame.has_pending_present;
        self.latest_scene = Some(Arc::clone(&frame.display_list));
        self.active_layers = frame.display_list.layers.clone();

        for layer in &mut self.active_layers {
            self.scroll.configure_layer(
                layer.node_id,
                layer.max_scroll,
                [
                    layer.viewport_rect.width.max(1.0),
                    layer.viewport_rect.height.max(1.0),
                ],
            );

            if let Some((_, forced)) = frame
                .scroll_overrides
                .iter()
                .find(|(nid, _)| *nid == layer.node_id)
            {
                self.scroll.set_offset(layer.node_id, *forced);
                self.tracked_nodes.insert(layer.node_id);
            } else if self.tracked_nodes.insert(layer.node_id) {
                self.scroll.set_offset(layer.node_id, layer.scroll_offset);
            }

            layer.scroll_offset = self.scroll.offset(layer.node_id);
            if let Some(sample) = self.transitions.sample_layer(layer.node_id) {
                if let Some(op) = sample.opacity {
                    layer.opacity = op;
                }
                if let Some(tr) = sample.translate {
                    layer.translate = tr;
                }
            }
        }

        self.layers_dirty = true;
    }

    /// Hit-tests `active_layers` entirely on the Main Thread (zero Engine/V8 lock) to find the
    /// innermost scroll container under `(x, y)` that can consume `(dx, dy)`, with nested scroll
    /// chaining up `parent_layer` and fallback to the innermost scrollable layer for overscroll.
    pub fn hit_test_scroll_layer(&self, x: f32, y: f32, dx: f32, dy: f32) -> Option<usize> {
        if self.active_layers.is_empty() {
            return None;
        }
        let packed = pack_gpu_layers(&self.active_layers);
        let has_delta = dx.abs() > 1e-4 || dy.abs() > 1e-4;
        const EPS: f32 = 0.5;

        let mut fallback: Option<usize> = None;

        // Layers are emitted in pre-order (children after parents), so reverse scan hits innermost first.
        for idx in (0..self.active_layers.len()).rev() {
            let layer = &self.active_layers[idx];
            let scrollable = layer.max_scroll[0] > EPS || layer.max_scroll[1] > EPS;
            if !scrollable {
                continue;
            }
            if !layer_contains_point(&self.active_layers, &packed, idx, x, y) {
                continue;
            }
            if fallback.is_none() {
                fallback = Some(idx);
            }
            if !has_delta {
                return Some(idx);
            }
            let off = self.scroll.offset(layer.node_id);
            let can_x = layer.max_scroll[0] > EPS
                && ((dx > 0.0 && off[0] < layer.max_scroll[0] - EPS) || (dx < 0.0 && off[0] > EPS));
            let can_y = layer.max_scroll[1] > EPS
                && ((dy > 0.0 && off[1] < layer.max_scroll[1] - EPS) || (dy < 0.0 && off[1] > EPS));
            if can_x || can_y {
                return Some(idx);
            }
        }

        fallback
    }

    /// Processes a `winit::event::WindowEvent::MouseWheel` directly on the Main/Compositor Thread.
    /// Returns `(needs_redraw, throttled_engine_scroll_commits)`.
    pub fn handle_mouse_wheel(
        &mut self,
        cursor: (f32, f32),
        delta: MouseScrollDelta,
        phase: TouchPhase,
    ) -> (bool, Vec<(NodeId, [f32; 2])>) {
        let scroll_delta = ScrollDelta::from_winit(delta, self.dpr);
        let scroll_phase = ScrollPhase::from(phase);
        let (probe_dx, probe_dy) = match scroll_delta {
            ScrollDelta::Pixel(dx, dy) => (dx, dy),
            ScrollDelta::Line(lx, ly) => (lx * LINE_SCROLL_PX, ly * LINE_SCROLL_PX),
        };
        let Some(layer_idx) = self.hit_test_scroll_layer(cursor.0, cursor.1, probe_dx, probe_dy)
        else {
            return (false, Vec::new());
        };

        let node_id = self.active_layers[layer_idx].node_id;
        self.scroll.apply_scroll(node_id, scroll_delta, scroll_phase);
        self.active_layers[layer_idx].scroll_offset = self.scroll.offset(node_id);
        self.layers_dirty = true;
        self.last_tick = Instant::now();

        let commits = self.scroll.take_dirty_commits_throttled(self.now_ms());
        (true, commits)
    }

    /// Advances scroll springs/momentum and CSS transitions on the Main/Compositor Thread.
    /// Returns `(layers_changed, throttled_engine_scroll_commits)`.
    pub fn step_animations(&mut self) -> (bool, Vec<(NodeId, [f32; 2])>) {
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;

        let scroll_updates = self.scroll.step(dt);
        let now_ms = self.now_ms();
        let trans_changed = self.transitions.step(now_ms);
        let changed = !scroll_updates.is_empty() || trans_changed;

        if changed {
            for layer in &mut self.active_layers {
                layer.scroll_offset = self.scroll.offset(layer.node_id);
                if let Some(sample) = self.transitions.sample_layer(layer.node_id) {
                    if let Some(op) = sample.opacity {
                        layer.opacity = op;
                    }
                    if let Some(tr) = sample.translate {
                        layer.translate = tr;
                    }
                }
            }
            self.layers_dirty = true;
        }

        let commits = self.scroll.take_dirty_commits_throttled(now_ms);
        (changed, commits)
    }
}

fn layer_contains_point(
    layers: &[CompositorLayer],
    packed: &[keel_render::GpuLayer],
    idx: usize,
    x: f32,
    y: f32,
) -> bool {
    let layer = &layers[idx];
    // Apply ancestor translation to this layer's viewport rect (a layer's own scroll moves its
    // children, not its own viewport box).
    let (pdx, pdy) = if idx > 0 && (layer.parent_layer as usize) < idx {
        let p = &packed[layer.parent_layer as usize];
        (p.transform_opacity[0], p.transform_opacity[1])
    } else {
        (0.0, 0.0)
    };
    let shifted = Rect {
        x: layer.viewport_rect.x + pdx,
        y: layer.viewport_rect.y + pdy,
        width: layer.viewport_rect.width,
        height: layer.viewport_rect.height,
    };
    if !shifted.contains(x, y) {
        return false;
    }
    // Also respect any ancestor clip rect from `packed`.
    if idx > 0 && (layer.parent_layer as usize) < idx {
        let p = &packed[layer.parent_layer as usize];
        if p.transform_opacity[3] > 0.5 {
            let [cx0, cy0, cx1, cy1] = p.clip_rect;
            if x < cx0 || x > cx1 || y < cy0 || y > cy1 {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::dpi::PhysicalPosition;

    fn make_layer(
        node_id: NodeId,
        viewport_rect: Rect,
        max_scroll: [f32; 2],
        parent_layer: u32,
    ) -> CompositorLayer {
        CompositorLayer {
            node_id,
            scroll_offset: [0.0, 0.0],
            max_scroll,
            clip_rect: Some(viewport_rect),
            clip_radii: [0.0; 4],
            translate: [0.0, 0.0],
            opacity: 1.0,
            viewport_rect,
            parent_layer,
            base_scroll_offset: [0.0, 0.0],
        }
    }

    #[test]
    fn compositor_wheel_hit_tests_nested_layers_chains_and_rubber_bands() {
        let root = CompositorLayer::root(
            1,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
        );
        let outer = make_layer(
            10,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 600.0,
                height: 500.0,
            },
            [0.0, 400.0],
            0,
        );
        let inner = make_layer(
            20,
            Rect {
                x: 20.0,
                y: 20.0,
                width: 300.0,
                height: 200.0,
            },
            [0.0, 100.0],
            1,
        );

        let dl = Arc::new(DisplayList {
            quads: Vec::new(),
            glyphs: Vec::new(),
            textured_quads: Vec::new(),
            gradients: Vec::new(),
            batches: Vec::new(),
            layers: vec![root, outer, inner],
            clear_color: [1.0; 4],
        });
        let frame = SceneFrame {
            display_list: dl,
            atlas_update: None,
            width: 800.0,
            height: 600.0,
            dpr: 1.0,
            ime_allowed: false,
            ime_metrics: None,
            a11y_tree: None,
            scroll_overrides: Vec::new(),
            has_pending_present: false,
        };

        let mut comp = CompositorState::new(800.0, 600.0, 1.0);
        comp.apply_scene_frame(&frame);
        assert!(!comp.is_animating());

        // Scroll down inside inner box (50, 50): winit negative PixelDelta.y scrolls down (+offset)
        let (dirty, commits) = comp.handle_mouse_wheel(
            (50.0, 50.0),
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -60.0)),
            TouchPhase::Started,
        );
        assert!(dirty);
        assert_eq!(comp.active_layers[2].scroll_offset[1], 60.0);
        assert_eq!(commits, vec![(20, [0.0, 60.0])]);

        // Scroll inner to bottom (100.0)
        let _ = comp.handle_mouse_wheel(
            (50.0, 50.0),
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -40.0)),
            TouchPhase::Ended,
        );
        assert_eq!(comp.active_layers[2].scroll_offset[1], 100.0);

        // Next scroll down at (50, 50) chains to outer container (layer 1, node 10)!
        let (dirty2, _) = comp.handle_mouse_wheel(
            (50.0, 50.0),
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -50.0)),
            TouchPhase::Started,
        );
        assert!(dirty2);
        assert_eq!(comp.active_layers[1].scroll_offset[1], 50.0);

        // LineDelta activates smooth critically-damped spring -> is_animating() becomes true
        let _ = comp.handle_mouse_wheel(
            (400.0, 100.0),
            MouseScrollDelta::LineDelta(0.0, -2.0),
            TouchPhase::Moved,
        );
        assert!(comp.is_animating());
    }
}
