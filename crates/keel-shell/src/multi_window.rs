//! Multi-Window Architecture: shared `wgpu` GPU context, per-window `WindowSlot`,
//! logical `KeelWindowId` <-> `winit::window::WindowId` registry, and headless-testable
//! `MultiWindowRouter`.

use crate::compositor_loop::{CompositorState, EngineMsg};
use crate::ime::ImeState;
use keel_js::{OpenWindowRequest, WebGpuBackend};
use keel_render::GpuRenderer;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::Modifiers;
use winit::window::{Window, WindowAttributes};

pub type KeelWindowId = u64;
pub const PRIMARY_WINDOW_ID: KeelWindowId = 1;

/// Single GPU context (`Instance`, `Adapter`, `Device`, `Queue`) shared across every window
/// in the process. Each `WindowSlot` creates its own `wgpu::Surface` and `GpuRenderer` on this
/// shared `Device`/`Queue`.
pub struct SharedGpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub webgpu: WebGpuBackend,
    pub adapter_info: String,
}

impl SharedGpuContext {
    pub fn init_with_window(
        window: Arc<Window>,
    ) -> (
        Self,
        wgpu::Surface<'static>,
        wgpu::SurfaceConfiguration,
        GpuRenderer,
    ) {
        let phys = window.inner_size();
        #[cfg(target_os = "macos")]
        let backends = wgpu::Backends::METAL;
        #[cfg(not(target_os = "macos"))]
        let backends = wgpu::Backends::PRIMARY;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance
            .create_surface(window)
            .expect("create primary wgpu surface");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .expect("request wgpu adapter");
        let info = adapter.get_info();
        let adapter_info = format!("{} ({:?})", info.name, info.backend);
        let required_features = WebGpuBackend::recommended_features(&adapter);
        let required_limits = adapter.limits();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("keel-shared-gpu"),
            required_features,
            required_limits,
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .expect("request wgpu device");

        let config = configure_surface(&surface, &adapter, &device, phys.width, phys.height)
            .expect("configure primary wgpu surface");
        let renderer = GpuRenderer::new(&device, config.format);
        let webgpu = WebGpuBackend::new_from_shared(
            Arc::new(adapter.clone()),
            Arc::new(device.clone()),
            Arc::new(queue.clone()),
            wgpu::TextureFormat::Bgra8Unorm,
        );

        (
            Self {
                instance,
                adapter,
                device,
                queue,
                webgpu,
                adapter_info,
            },
            surface,
            config,
            renderer,
        )
    }

    pub fn create_surface_for_window(
        &self,
        window: Arc<Window>,
    ) -> Result<(wgpu::Surface<'static>, wgpu::SurfaceConfiguration, GpuRenderer), String> {
        let phys = window.inner_size();
        let surface = self
            .instance
            .create_surface(window)
            .map_err(|e| format!("create secondary surface failed: {e}"))?;
        let config = configure_surface(
            &surface,
            &self.adapter,
            &self.device,
            phys.width,
            phys.height,
        )?;
        let renderer = GpuRenderer::new(&self.device, config.format);
        Ok((surface, config, renderer))
    }
}

fn configure_surface(
    surface: &wgpu::Surface<'static>,
    adapter: &wgpu::Adapter,
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> Result<wgpu::SurfaceConfiguration, String> {
    let mut config = surface
        .get_default_config(adapter, width.max(1), height.max(1))
        .ok_or_else(|| "surface has no compatible default config".to_string())?;
    let caps = surface.get_capabilities(adapter);
    if let Some(f) = caps.formats.iter().copied().find(|f| !f.is_srgb()) {
        config.format = f;
    }
    config.desired_maximum_frame_latency = 1;
    surface.configure(device, &config);
    Ok(config)
}

/// Builds `winit::window::WindowAttributes` for a secondary or popover window.
/// Always starts with `.with_visible(false)` so AccessKit can attach before showing!
pub fn build_secondary_window_attributes(
    req: &OpenWindowRequest,
    default_title: &str,
) -> WindowAttributes {
    let title = if req.title.trim().is_empty() {
        if req.name.trim().is_empty() {
            default_title.to_string()
        } else {
            req.name.clone()
        }
    } else {
        req.title.clone()
    };
    let width = req.width.clamp(120.0, 4096.0).round() as u32;
    let height = req.height.clamp(80.0, 4096.0).round() as u32;
    let decorations = if req.is_popover {
        false
    } else {
        req.decorations
    };

    let mut attrs = Window::default_attributes()
        .with_title(title)
        .with_inner_size(LogicalSize::new(width, height))
        .with_decorations(decorations)
        .with_visible(false);

    if let (Some(x), Some(y)) = (req.x, req.y) {
        attrs = attrs.with_position(LogicalPosition::new(x as f64, y as f64));
    }
    attrs
}

/// Metadata tracked for each logical Keel window (independent of `winit` so tests can inspect it).
#[derive(Debug, Clone)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct WindowMeta {
    pub keel_id: KeelWindowId,
    pub opener_id: Option<KeelWindowId>,
    pub is_primary: bool,
    pub is_popover: bool,
    pub title: String,
    pub url: String,
}

/// Per-window Main-Thread state inside `WindowedApp`.
/// Owns its `winit::Window`, `wgpu::Surface`, `GpuRenderer`, `CompositorState`, `ImeState`,
/// `accesskit_winit::Adapter`, drag-and-drop state, and decoupled Engine Thread handle.
pub struct WindowSlot {
    pub keel_id: KeelWindowId,
    pub opener_id: Option<KeelWindowId>,
    #[allow(dead_code)]
    pub is_primary: bool,
    #[allow(dead_code)]
    pub is_popover: bool,
    pub window: Arc<Window>,
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub renderer: GpuRenderer,
    pub last_ext_tex_gen: u64,
    pub compositor: CompositorState,
    pub ime: ImeState,
    pub a11y_active: Arc<AtomicBool>,
    pub a11y_adapter: accesskit_winit::Adapter,
    pub latest_a11y_tree: Option<accesskit::TreeUpdate>,
    pub cursor: (f32, f32),
    pub modifiers: Modifiers,
    pub hovered_files: Vec<String>,
    pub engine_tx: mpsc::Sender<EngineMsg>,
    pub engine_handle: Option<JoinHandle<()>>,
}

impl WindowSlot {
    pub fn sync_external_textures(&mut self, webgpu: &WebGpuBackend) {
        if webgpu.external_textures_generation() == self.last_ext_tex_gen {
            return;
        }
        let (gen_id, views) = webgpu.external_textures_snapshot();
        for (handle_id, view) in views {
            self.renderer.register_external_texture(handle_id, view);
        }
        self.last_ext_tex_gen = gen_id;
    }

    pub fn shutdown_engine(&mut self) {
        let _ = self.engine_tx.send(EngineMsg::Shutdown);
        if let Some(handle) = self.engine_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Lightweight logical window entry managed by `MultiWindowRouter` (used directly in
/// multi-window integration tests and as the canonical lifecycle state machine).
#[cfg_attr(not(test), allow(dead_code))]
pub struct RoutedWindow {
    pub meta: WindowMeta,
    pub engine_tx: mpsc::Sender<EngineMsg>,
    pub engine_handle: Option<JoinHandle<()>>,
}

/// Pure-Rust multi-window lifecycle & message router decoupling `KeelWindowId` routing
/// from `winit` so multi-window engine-thread tests run deterministically on any machine.
#[cfg_attr(not(test), allow(dead_code))]
pub struct MultiWindowRouter {
    next_id: KeelWindowId,
    windows: HashMap<KeelWindowId, RoutedWindow>,
    focused: Option<KeelWindowId>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl MultiWindowRouter {
    pub fn new() -> Self {
        Self {
            next_id: PRIMARY_WINDOW_ID,
            windows: HashMap::new(),
            focused: None,
        }
    }

    pub fn allocate_id(&mut self) -> KeelWindowId {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    pub fn register(
        &mut self,
        meta: WindowMeta,
        engine_tx: mpsc::Sender<EngineMsg>,
        engine_handle: Option<JoinHandle<()>>,
    ) {
        let id = meta.keel_id;
        if self.next_id <= id {
            self.next_id = id.saturating_add(1);
        }
        self.windows.insert(
            id,
            RoutedWindow {
                meta,
                engine_tx,
                engine_handle,
            },
        );
        self.focused = Some(id);
    }

    pub fn focused_id(&self) -> Option<KeelWindowId> {
        if let Some(id) = self.focused
            && self.windows.contains_key(&id)
        {
            return Some(id);
        }
        if self.windows.contains_key(&PRIMARY_WINDOW_ID) {
            return Some(PRIMARY_WINDOW_ID);
        }
        self.windows.keys().copied().min()
    }

    pub fn set_focused(&mut self, id: KeelWindowId) -> bool {
        if self.windows.contains_key(&id) {
            self.focused = Some(id);
            true
        } else {
            false
        }
    }

    pub fn get(&self, id: KeelWindowId) -> Option<&RoutedWindow> {
        self.windows.get(&id)
    }

    pub fn send(&self, id: KeelWindowId, msg: EngineMsg) -> bool {
        self.windows
            .get(&id)
            .is_some_and(|w| w.engine_tx.send(msg).is_ok())
    }

    pub fn send_to_focused(&self, msg: EngineMsg) -> bool {
        self.focused_id().is_some_and(|id| self.send(id, msg))
    }

    pub fn broadcast_manifest_changed(&self) {
        for w in self.windows.values() {
            let _ = w.engine_tx.send(EngineMsg::ManifestChanged);
        }
    }

    pub fn route_window_message(
        &self,
        source_window_id: KeelWindowId,
        target_window_id: KeelWindowId,
        payload: String,
    ) -> bool {
        self.send(
            target_window_id,
            EngineMsg::WindowMessage {
                source_window_id,
                payload,
            },
        )
    }

    /// Closes a window by `KeelWindowId`, shuts down its engine thread, notifies its opener via
    /// `EngineMsg::WindowClosed`, and shifts focus cleanly while preserving all other windows.
    pub fn close_window(&mut self, id: KeelWindowId) -> Option<RoutedWindow> {
        let mut removed = self.windows.remove(&id)?;
        let _ = removed.engine_tx.send(EngineMsg::Shutdown);
        if let Some(handle) = removed.engine_handle.take() {
            let _ = handle.join();
        }
        if let Some(opener_id) = removed.meta.opener_id {
            let _ = self.send(opener_id, EngineMsg::WindowClosed { window_id: id });
        }
        if self.focused == Some(id) {
            self.focused = removed
                .meta
                .opener_id
                .filter(|oid| self.windows.contains_key(oid))
                .or_else(|| {
                    if self.windows.contains_key(&PRIMARY_WINDOW_ID) {
                        Some(PRIMARY_WINDOW_ID)
                    } else {
                        self.windows.keys().copied().min()
                    }
                });
        }
        Some(removed)
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    pub fn shutdown_all(&mut self) {
        let ids: Vec<KeelWindowId> = self.windows.keys().copied().collect();
        for id in ids {
            if let Some(mut w) = self.windows.remove(&id) {
                let _ = w.engine_tx.send(EngineMsg::Shutdown);
                if let Some(handle) = w.engine_handle.take() {
                    let _ = handle.join();
                }
            }
        }
        self.focused = None;
    }
}

impl Default for MultiWindowRouter {
    fn default() -> Self {
        Self::new()
    }
}

/// Generates a lightweight pre-bundle JS snippet that wires `window.__keelWindowId`,
/// `window.__keelWindowMeta`, `window.opener` (`WindowProxy`), and `location` for a window.
pub fn build_window_bootstrap_js(
    keel_id: KeelWindowId,
    opener_id: Option<KeelWindowId>,
    req: Option<&OpenWindowRequest>,
) -> String {
    let url_json = serde_json::to_string(req.map(|r| r.url.as_str()).unwrap_or(""))
        .unwrap_or_else(|_| "\"\"".to_string());
    let name_json = serde_json::to_string(req.map(|r| r.name.as_str()).unwrap_or(""))
        .unwrap_or_else(|_| "\"\"".to_string());
    let title_json = serde_json::to_string(req.map(|r| r.title.as_str()).unwrap_or(""))
        .unwrap_or_else(|_| "\"\"".to_string());
    let is_popover = req.is_some_and(|r| r.is_popover);
    let opener_js = match opener_id {
        Some(oid) => format!("globalThis.opener = new WindowProxy({oid}, 'opener');"),
        None => "globalThis.opener = null;".to_string(),
    };
    let location_js = match req.map(|r| r.url.as_str()).filter(|u| !u.is_empty() && *u != "about:blank") {
        Some(u) => {
            let u_json = serde_json::to_string(u).unwrap_or_else(|_| "\"/\"".to_string());
            format!(
                "if (globalThis.location) {{ const _u = {u_json}; globalThis.location.href = _u; if (_u.startsWith('/')) globalThis.location.pathname = _u; }}"
            )
        }
        None => String::new(),
    };

    format!(
        "globalThis.__keelWindowId = {keel_id};\n\
         globalThis.name = {name_json};\n\
         globalThis.__keelWindowMeta = {{ id: {keel_id}, openerId: {opener_val}, url: {url_json}, name: {name_json}, title: {title_json}, isPopover: {is_popover} }};\n\
         {opener_js}\n\
         {location_js}\n",
        opener_val = opener_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "null".to_string()),
    )
}

/// Fallback minimal JS document for secondary/popover windows opened with `"about:blank"`
/// or when no app bundle is attached.
pub fn build_blank_secondary_js(title: &str, url: &str) -> String {
    let title_json = serde_json::to_string(title).unwrap_or_else(|_| "\"Keel Window\"".to_string());
    let url_json = serde_json::to_string(url).unwrap_or_else(|_| "\"about:blank\"".to_string());
    format!(
        "document.title = {title_json};\n\
         const _wrap = document.createElement('div');\n\
         _wrap.id = 'keel-secondary-root';\n\
         _wrap.style.padding = '16px';\n\
         _wrap.style.fontFamily = 'sans-serif';\n\
         const _h = document.createElement('h2');\n\
         _h.id = 'keel-secondary-title';\n\
         _h.textContent = {title_json} || {url_json};\n\
         _wrap.appendChild(_h);\n\
         document.body.appendChild(_wrap);\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_lifecycle_focus_and_secondary_close_preserves_primary() {
        let mut router = MultiWindowRouter::new();
        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();

        let id1 = router.allocate_id();
        assert_eq!(id1, PRIMARY_WINDOW_ID);
        router.register(
            WindowMeta {
                keel_id: id1,
                opener_id: None,
                is_primary: true,
                is_popover: false,
                title: "Main".into(),
                url: String::new(),
            },
            tx1,
            None,
        );
        assert_eq!(router.focused_id(), Some(1));

        let id2 = router.allocate_id();
        assert_eq!(id2, 2);
        router.register(
            WindowMeta {
                keel_id: id2,
                opener_id: Some(id1),
                is_primary: false,
                is_popover: true,
                title: "Popover".into(),
                url: "about:blank".into(),
            },
            tx2,
            None,
        );
        assert_eq!(router.len(), 2);
        assert_eq!(router.focused_id(), Some(2));
        let m1 = &router.get(id1).unwrap().meta;
        assert!(m1.is_primary && !m1.is_popover && m1.title == "Main" && m1.url.is_empty());
        let m2 = &router.get(id2).unwrap().meta;
        assert!(!m2.is_primary && m2.is_popover && m2.title == "Popover" && m2.url == "about:blank");

        // Switch focus & send_to_focused + broadcast_manifest_changed
        assert!(router.set_focused(id1));
        assert_eq!(router.focused_id(), Some(id1));
        assert!(router.send_to_focused(EngineMsg::MenuAction("file.open".into())));
        assert!(matches!(rx1.try_recv().unwrap(), EngineMsg::MenuAction(ref s) if s == "file.open"));

        router.broadcast_manifest_changed();
        assert!(matches!(rx1.try_recv().unwrap(), EngineMsg::ManifestChanged));
        assert!(matches!(rx2.try_recv().unwrap(), EngineMsg::ManifestChanged));

        assert!(router.set_focused(id2));
        assert_eq!(router.focused_id(), Some(id2));

        // Route message from primary -> secondary
        assert!(router.route_window_message(id1, id2, "hello-child".into()));
        match rx2.try_recv().unwrap() {
            EngineMsg::WindowMessage {
                source_window_id,
                payload,
            } => {
                assert_eq!(source_window_id, id1);
                assert_eq!(payload, "hello-child");
            }
            _ => panic!("expected WindowMessage"),
        }

        // Closing secondary shuts down ONLY secondary, notifies opener (primary), and restores focus to primary!
        let closed = router.close_window(id2);
        assert!(closed.is_some());
        assert_eq!(router.len(), 1);
        assert_eq!(router.focused_id(), Some(id1));
        assert!(matches!(rx2.try_recv().unwrap(), EngineMsg::Shutdown));
        match rx1.try_recv().unwrap() {
            EngineMsg::WindowClosed { window_id } => assert_eq!(window_id, id2),
            _ => panic!("expected WindowClosed on opener"),
        }

        // Primary is still alive and accepts messages!
        assert!(router.send(id1, EngineMsg::ThemeChanged { dark: true }));
        assert!(matches!(
            rx1.try_recv().unwrap(),
            EngineMsg::ThemeChanged { dark: true }
        ));

        router.shutdown_all();
        assert!(router.is_empty());
        assert!(matches!(rx1.try_recv().unwrap(), EngineMsg::Shutdown));
    }
}
