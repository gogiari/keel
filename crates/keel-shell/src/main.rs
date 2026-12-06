mod a11y;
mod compositor_loop;
mod devtools;
mod hmr;
mod ime;
mod inspect;
mod multi_window;
mod os_native;
mod platform;
mod scroll_physics;

use crate::a11y::A11yAction;
use crate::compositor_loop::{CompositorState, EngineMsg, SceneFrame, ShellEvent, ShellSink};
use crate::devtools::{DevRequest, DevtoolsSink};
use crate::hmr::{HmrRecord, Manifest, now_ms, refresh_error_message};
use crate::ime::{ImeAction, ImeState};
use crate::multi_window::{
    KeelWindowId, PRIMARY_WINDOW_ID, SharedGpuContext, WindowSlot, build_blank_secondary_js,
    build_secondary_window_attributes, build_window_bootstrap_js,
};
use crate::os_native::{
    ClipboardBackend, MENU_ID_APP_QUIT, MENU_ID_FILE_CLOSE_WINDOW, MENU_ID_FILE_NEW_WINDOW,
    MENU_ID_WINDOW_MINIMIZE, ShellNativeHostBridge, SystemClipboard, build_muda_menu,
    clipboard_action_for_menu_id, default_menu_specs, install_menu_event_handler,
    install_native_menu, merge_custom_menu_specs, run_rfd_open_dialog, run_rfd_save_dialog,
};
use accesskit::{Action as AkAction, ActionData as AkActionData, ActionRequest as AkActionRequest, TreeId as AkTreeId};
use keel_dom::{Dom, NodeId};
use keel_js::{
    DragEventKind, JsRuntime, KeyEventInit, NativeHostBridge, OpenWindowRequest, V8Runtime,
    WebGpuBackend,
};
use keel_layout::{
    ImeVisualMetrics, TextContext, hit_test, hit_test_nearest_scroll_container,
    hit_test_scroll_container, layout_document,
};
use keel_render::{AtlasUpdate, CompositorLayer, DisplayList, GpuRenderer, SceneBuilder};
use keel_style::StyleEngine;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Modifiers, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::window::{Theme, Window, WindowId};

#[derive(Clone)]
enum HeadlessAction {
    ClickId(String),
    Key(String),
}

#[derive(Clone)]
struct CliArgs {
    bundle_dir: Option<PathBuf>,
    bundle_js: Option<PathBuf>,
    bundle_css: Option<PathBuf>,
    snapshot: Option<PathBuf>,
    no_snapshot: bool,
    headless: bool,
    offscreen: Option<PathBuf>,
    devtools_port: Option<u16>,
    watch_stdin: bool,
    title: Option<String>,
    actions: Vec<HeadlessAction>,
    bench: bool,
    bench_present: Option<usize>,
    width: u32,
    height: u32,
    width_set: bool,
    height_set: bool,
    dpr: f32,
    dpr_set: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            bundle_dir: None,
            bundle_js: None,
            bundle_css: None,
            snapshot: None,
            no_snapshot: false,
            headless: false,
            offscreen: None,
            devtools_port: std::env::var("KEEL_DEVTOOLS_PORT")
                .ok()
                .and_then(|p| p.parse().ok()),
            watch_stdin: false,
            title: None,
            actions: Vec::new(),
            bench: false,
            bench_present: None,
            width: 1120,
            height: 740,
            width_set: false,
            height_set: false,
            dpr: 2.0,
            dpr_set: false,
        }
    }
}

fn parse_args() -> CliArgs {
    let mut args = std::env::args().skip(1);
    let mut out = CliArgs::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bundle-dir" => out.bundle_dir = args.next().map(PathBuf::from),
            "--bundle" => out.bundle_js = args.next().map(PathBuf::from),
            "--css" => out.bundle_css = args.next().map(PathBuf::from),
            "--snapshot" => out.snapshot = args.next().map(PathBuf::from),
            "--no-snapshot" => out.no_snapshot = true,
            "--headless" => out.headless = true,
            "--offscreen" => out.offscreen = args.next().map(PathBuf::from),
            "--devtools-port" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    out.devtools_port = Some(v);
                }
            }
            "--watch-stdin" => out.watch_stdin = true,
            "--title" => out.title = args.next(),
            "--click-id" => {
                if let Some(id) = args.next() {
                    out.actions.push(HeadlessAction::ClickId(id));
                }
            }
            "--key" => {
                if let Some(k) = args.next() {
                    out.actions.push(HeadlessAction::Key(k));
                }
            }
            "--bench" => out.bench = true,
            "--bench-present" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<usize>().ok()) {
                    out.bench_present = Some(v.max(1));
                } else {
                    out.bench_present = Some(60);
                }
            }
            "--width" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    out.width = v;
                    out.width_set = true;
                }
            }
            "--height" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    out.height = v;
                    out.height_set = true;
                }
            }
            "--dpr" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    out.dpr = v;
                    out.dpr_set = true;
                }
            }
            _ => {}
        }
    }
    if let Some(ref dir) = out.bundle_dir
        && let Ok(manifest) = Manifest::read(dir)
        && let Some(app) = manifest.app
    {
        if out.title.is_none() {
            out.title = app.title;
        }
        if !out.width_set
            && let Some(w) = app.width
        {
            out.width = (w.round() as u32).max(1);
        }
        if !out.height_set
            && let Some(h) = app.height
        {
            out.height = (h.round() as u32).max(1);
        }
    }
    out
}

struct KeelEngine {
    dom: Dom,
    style: StyleEngine,
    text: TextContext,
    js: V8Runtime,
    width: f32,
    height: f32,
    dpr: f32,
    last_gen: u64,
    last_restyle_ms: f64,
    last_layout_ms: f64,
    started_at: Instant,
}

impl KeelEngine {
    #[allow(dead_code)]
    fn boot(args: &CliArgs) -> Result<(Self, BootMetrics), String> {
        Self::boot_with_options(args, None, false, None, None, None)
    }

    fn boot_with_options(
        args: &CliArgs,
        native_host: Option<Arc<dyn NativeHostBridge>>,
        initial_dark: bool,
        bootstrap_js: Option<&str>,
        inline_js: Option<&str>,
        webgpu_backend: Option<WebGpuBackend>,
    ) -> Result<(Self, BootMetrics), String> {
        let mut js_path = args.bundle_js.clone();
        let mut css_path = args.bundle_css.clone();
        let mut vendor_path = None;

        if let Some(ref dir) = args.bundle_dir {
            if let Ok(m) = Manifest::read(dir) {
                if let Some(v) = m.vendor {
                    vendor_path = Some(dir.join(v));
                }
                if js_path.is_none() {
                    js_path = Some(dir.join(m.js.unwrap_or_else(|| "bundle.js".into())));
                }
                if css_path.is_none() {
                    css_path = m.css.map(|c| dir.join(c));
                }
            } else {
                if js_path.is_none() && dir.join("bundle.js").exists() {
                    js_path = Some(dir.join("bundle.js"));
                }
                if css_path.is_none() && dir.join("bundle.css").exists() {
                    css_path = Some(dir.join("bundle.css"));
                }
            }
        }

        let vendor_src = match vendor_path {
            Some(ref p) => Some(
                std::fs::read_to_string(p)
                    .map_err(|e| format!("failed to read {}: {e}", p.display()))?,
            ),
            None => None,
        };
        let (js_src, js_name) = if let Some(code) = inline_js {
            (Some(code.to_string()), "window.js".to_string())
        } else {
            match js_path {
                Some(ref p) => (
                    Some(
                        std::fs::read_to_string(p)
                            .map_err(|e| format!("failed to read {}: {e}", p.display()))?,
                    ),
                    p.to_string_lossy().into_owned(),
                ),
                None => (None, "bundle.js".to_string()),
            }
        };
        let css_src = match css_path {
            Some(ref p) => Some(
                std::fs::read_to_string(p)
                    .map_err(|e| format!("failed to read {}: {e}", p.display()))?,
            ),
            None => None,
        };

        let resolved_snapshot = if args.no_snapshot || vendor_src.is_some() {
            None
        } else if let Some(ref p) = args.snapshot {
            Some(p.clone())
        } else {
            js_path
                .as_ref()
                .and_then(|b| b.parent())
                .map(|dir| dir.join("snapshot.bin"))
                .filter(|p| p.exists())
                .or_else(|| {
                    std::env::current_exe()
                        .ok()
                        .and_then(|e| e.parent().map(|d| d.join("keel-base.snapshot")))
                        .filter(|p| p.exists())
                })
        };

        let css_base_path = css_path
            .clone()
            .or_else(|| args.bundle_dir.clone())
            .or_else(|| js_path.as_ref().and_then(|p| p.parent()).map(Path::to_path_buf));

        Self::boot_from_sources_with_options(
            vendor_src.as_deref(),
            js_src.as_deref(),
            &js_name,
            css_src.as_deref(),
            css_base_path.as_deref(),
            args.width as f32,
            args.height as f32,
            args.dpr,
            resolved_snapshot.as_deref(),
            native_host,
            initial_dark,
            bootstrap_js,
            webgpu_backend,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn boot_from_sources(
        vendor_js: Option<&str>,
        bundle_js: Option<&str>,
        js_filename: &str,
        css_src: Option<&str>,
        width: f32,
        height: f32,
        dpr: f32,
        snapshot_path: Option<&Path>,
    ) -> Result<(Self, BootMetrics), String> {
        Self::boot_from_sources_with_options(
            vendor_js,
            bundle_js,
            js_filename,
            css_src,
            None,
            width,
            height,
            dpr,
            snapshot_path,
            None,
            false,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn boot_from_sources_with_options(
        vendor_js: Option<&str>,
        bundle_js: Option<&str>,
        js_filename: &str,
        css_src: Option<&str>,
        css_base_path: Option<&Path>,
        width: f32,
        height: f32,
        dpr: f32,
        snapshot_path: Option<&Path>,
        native_host: Option<Arc<dyn NativeHostBridge>>,
        initial_dark: bool,
        bootstrap_js: Option<&str>,
        webgpu_backend: Option<WebGpuBackend>,
    ) -> Result<(Self, BootMetrics), String> {
        let t_total = Instant::now();
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), width, height, dpr);
        let mut text = TextContext::new();

        if let Some(base_path) = css_base_path {
            style.set_base_path(base_path);
            let font_dir = if base_path.is_dir() {
                base_path.to_path_buf()
            } else {
                base_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| base_path.to_path_buf())
            };
            text.set_font_base_dir(font_dir);
        }

        let t_css = Instant::now();
        if let Some(css) = css_src {
            style.set_bundle_stylesheet(css);
            text.sync_font_faces(&mut style);
        }
        let css_parse_ms = t_css.elapsed().as_secs_f64() * 1000.0;

        let t_v8 = Instant::now();
        let (mut js, used_snapshot) = if let Some(snap_path) = snapshot_path {
            match std::fs::read(snap_path) {
                Ok(bytes) => {
                    match V8Runtime::from_snapshot_owned(bytes, &mut dom, width, height, dpr) {
                        Ok(rt) => (rt, true),
                        Err(err) => {
                            eprintln!(
                                "[keel-shell] warning: ignoring incompatible snapshot {}: {err}; falling back to fresh boot",
                                snap_path.display()
                            );
                            (V8Runtime::new(&mut dom, width, height, dpr)?, false)
                        }
                    }
                }
                Err(e) => {
                    eprintln!(
                        "[keel-shell] warning: failed to read snapshot {}: {e}; falling back to fresh boot",
                        snap_path.display()
                    );
                    (V8Runtime::new(&mut dom, width, height, dpr)?, false)
                }
            }
        } else {
            (V8Runtime::new(&mut dom, width, height, dpr)?, false)
        };
        if let Some(host) = native_host {
            js.set_native_host(host);
        }
        if let Some(backend) = webgpu_backend {
            js.set_webgpu_backend(backend);
        }
        if initial_dark {
            style.set_color_scheme(&mut dom, true);
            let _ = js.set_color_scheme(&mut dom, true);
        }
        if let Some(boot_js) = bootstrap_js {
            let _ = js.eval(&mut dom, boot_js, "keel://window-bootstrap");
        }
        let v8_boot_ms = t_v8.elapsed().as_secs_f64() * 1000.0;

        let t_eval = Instant::now();
        if let Some(vendor) = vendor_js {
            js.with_layout_context(&mut style, &mut text, width, height, |rt| {
                rt.eval(&mut dom, vendor, "vendor.js")
            })
            .map_err(|e| format!("vendor bundle failed: {e}"))?;
        }
        if let Some(code) = bundle_js {
            js.with_layout_context(&mut style, &mut text, width, height, |rt| {
                rt.eval(&mut dom, code, js_filename)?;
                rt.tick(&mut dom)
            })?;
        }
        let js_eval_ms = t_eval.elapsed().as_secs_f64() * 1000.0;

        let t_style = Instant::now();
        style.resolve(&mut dom);
        text.sync_font_faces(&mut style);
        let style_ms = t_style.elapsed().as_secs_f64() * 1000.0;

        let t_layout = Instant::now();
        layout_document(&mut dom, &mut text, width, height);
        let layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;

        js.with_layout_context(&mut style, &mut text, width, height, |rt| {
            let _ = rt.notify_layout_updated(&mut dom);
            let _ = rt.tick(&mut dom);
        });
        if dom.generation != 0 {
            style.resolve(&mut dom);
            text.sync_font_faces(&mut style);
            layout_document(&mut dom, &mut text, width, height);
            js.mark_layout_generation(dom.generation);
        }

        let last_gen = dom.generation;
        let metrics = BootMetrics {
            css_parse_ms,
            v8_boot_ms,
            js_eval_ms,
            style_ms,
            layout_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
            used_snapshot,
        };
        Ok((
            Self {
                dom,
                style,
                text,
                js,
                width,
                height,
                dpr,
                last_gen,
                last_restyle_ms: style_ms,
                last_layout_ms: layout_ms,
                started_at: Instant::now(),
            },
            metrics,
        ))
    }

    /// Advances finite CSS `@keyframes` animations / transitions to their settled end state
    /// for static/offscreen captures.
    fn finish_finite_animations(&mut self) -> bool {
        if self.style.finish_finite_animations(&mut self.dom) {
            layout_document(&mut self.dom, &mut self.text, self.width, self.height);
            self.last_gen = self.dom.generation;
            self.js.mark_layout_generation(self.dom.generation);
            true
        } else {
            false
        }
    }

    /// Pumps pending microtasks, native async jobs, and `requestAnimationFrame` turns
    /// so async WebGPU initialization (`await renderer.init()` + `renderer.render(...)`)
    /// completes cleanly before capturing an offscreen PNG.
    fn pump_for_offscreen(&mut self) {
        let w = self.width;
        let h = self.height;
        for _ in 0..3 {
            let _ = self.js.poll_native_jobs(&mut self.dom);
            let dom = &mut self.dom;
            self.js
                .with_layout_context(&mut self.style, &mut self.text, w, h, |rt| {
                    let _ = rt.tick(dom);
                });
        }
        self.sync_if_dirty();
    }

    /// Waits for any in-flight lazy OS system font scan triggered by an uncurated CSS
    /// `font-family` (e.g. `Georgia`) so static/offscreen captures reflect `document.fonts.ready`.
    /// No-op when only curated fast-boot fonts were requested.
    fn finish_pending_fonts_for_offscreen(&mut self) -> bool {
        if !self.text.is_background_font_scan_running() {
            return false;
        }
        if self.text.ensure_system_fonts_loaded() {
            let t_layout = Instant::now();
            layout_document(&mut self.dom, &mut self.text, self.width, self.height);
            self.last_layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;
            true
        } else {
            false
        }
    }

    /// Advances active CSS `@keyframes` animations / transitions to wall-clock elapsed time.
    fn tick_animations(&mut self) -> bool {
        if !self.style.has_active_animations() {
            return false;
        }
        self.style
            .set_animation_time(self.started_at.elapsed().as_secs_f64());
        self.dom.mark_all_dirty();
        self.style.resolve(&mut self.dom);
        layout_document(&mut self.dom, &mut self.text, self.width, self.height);
        self.last_gen = self.dom.generation;
        self.js.mark_layout_generation(self.dom.generation);
        true
    }

    /// Zero-JS-touch CSS hot swap via Stylo stylesheet replacement.
    fn apply_css_hot_swap(&mut self, css: &str) {
        self.style.set_bundle_stylesheet(css);
        self.dom.mark_all_dirty();
        let t_style = Instant::now();
        self.style.resolve(&mut self.dom);
        self.text.sync_font_faces(&mut self.style);
        self.last_restyle_ms = t_style.elapsed().as_secs_f64() * 1000.0;
        let t_layout = Instant::now();
        layout_document(&mut self.dom, &mut self.text, self.width, self.height);
        self.last_layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;
        self.last_gen = self.dom.generation;
        self.js.mark_layout_generation(self.dom.generation);
    }

    /// Re-evaluates the app bundle in-place using React Fast Refresh globals (`__keel_hot` / `__keel_refresh_apply`).
    fn hot_update(&mut self, bundle: &str, filename: &str) -> Result<String, String> {
        let w = self.width;
        let h = self.height;
        self.js
            .eval(&mut self.dom, "globalThis.__keel_hot = true;", "keel://hot")?;

        let eval_res = {
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            self.js
                .with_layout_context(style, text, w, h, |rt| rt.eval(dom, bundle, filename))
        };
        let _ = self
            .js
            .eval(&mut self.dom, "globalThis.__keel_hot = false;", "keel://hot");
        if let Err(e) = eval_res {
            return Err(format!("re-evaluating app failed: {e}"));
        }

        let info = {
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            self.js.with_layout_context(style, text, w, h, |rt| {
                rt.eval_string(
                    dom,
                    "typeof globalThis.__keel_refresh_apply === 'function' ? globalThis.__keel_refresh_apply() : 'null'",
                    "keel://refresh-apply",
                )
            })
        }
        .map_err(|e| format!("refresh failed: {e}"))?;

        self.sync_if_dirty();

        if let Some(msg) = refresh_error_message(&info) {
            return Err(format!("refresh failed: {msg}"));
        }
        if self
            .dom
            .node(self.dom.body_id)
            .is_some_and(|n| n.children.is_empty())
        {
            return Err("the app unmounted during refresh".to_string());
        }
        Ok(info)
    }

    fn sync_if_dirty(&mut self) -> bool {
        let mut changed = false;
        // Re-layout when a background OS system font scan finishes and resolves new families.
        if self.text.poll_system_fonts() {
            let t_layout = Instant::now();
            layout_document(&mut self.dom, &mut self.text, self.width, self.height);
            self.last_layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;
            changed = true;
        }
        // Run up to 3 stabilization passes so effects/RAFs/ResizeObservers triggered by layout settle cleanly.
        for _ in 0..3 {
            let w = self.width;
            let h = self.height;
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            let _ = self
                .js
                .with_layout_context(style, text, w, h, |rt| rt.tick(dom));
            if self.dom.generation == self.last_gen {
                break;
            }
            let t_style = Instant::now();
            self.style.resolve(&mut self.dom);
            self.text.sync_font_faces(&mut self.style);
            self.last_restyle_ms = t_style.elapsed().as_secs_f64() * 1000.0;
            let t_layout = Instant::now();
            layout_document(&mut self.dom, &mut self.text, self.width, self.height);
            self.last_layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;
            self.last_gen = self.dom.generation;
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            let _ = self
                .js
                .with_layout_context(style, text, w, h, |rt| rt.notify_layout_updated(dom));
            changed = true;
            if self.dom.generation == self.last_gen {
                break;
            }
        }
        changed
    }

    fn click_at(&mut self, x: f32, y: f32) -> bool {
        let mut dirty = self.pointer_down_at(x, y, 0);
        dirty |= self.pointer_up_at(x, y, 0);
        dirty
    }

    fn pointer_down_at(&mut self, x: f32, y: f32, button: i32) -> bool {
        if let Some(target) = hit_test(&self.dom, x, y) {
            let w = self.width;
            let h = self.height;
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            let _ = self.js.with_layout_context(style, text, w, h, |rt| {
                rt.dispatch_pointer(dom, "pointerdown", target, x, y, button)?;
                rt.dispatch_pointer(dom, "mousedown", target, x, y, button)
            });
            return self.sync_if_dirty();
        }
        false
    }

    fn pointer_up_at(&mut self, x: f32, y: f32, button: i32) -> bool {
        if let Some(target) = hit_test(&self.dom, x, y) {
            let w = self.width;
            let h = self.height;
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            let _ = self.js.with_layout_context(style, text, w, h, |rt| {
                rt.dispatch_pointer(dom, "pointerup", target, x, y, button)?;
                rt.dispatch_pointer(dom, "mouseup", target, x, y, button)?;
                if button == 0 {
                    rt.dispatch_pointer(dom, "click", target, x, y, 0)?;
                }
                Ok::<(), String>(())
            });
            return self.sync_if_dirty();
        }
        false
    }

    fn dispatch_key(&mut self, event_type: &str, init: &KeyEventInit<'_>) -> Result<bool, String> {
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let res = self.js.with_layout_context(style, text, w, h, |rt| {
            rt.dispatch_keyboard(dom, event_type, init)
        });
        let dirty = self.sync_if_dirty();
        res.map(|()| dirty)
    }

    fn eval_string(&mut self, code: &str, filename: &str) -> Result<String, String> {
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let res = self.js.with_layout_context(style, text, w, h, |rt| {
            rt.eval_string(dom, code, filename)
        });
        self.sync_if_dirty();
        res
    }

    fn resize(&mut self, width: f32, height: f32, dpr: f32) {
        self.width = width.max(1.0);
        self.height = height.max(1.0);
        self.dpr = dpr.max(0.5);
        self.style.set_viewport(self.width, self.height, self.dpr);
        self.style.resolve(&mut self.dom);
        layout_document(&mut self.dom, &mut self.text, self.width, self.height);
        self.last_gen = self.dom.generation;
        let w = self.width;
        let h = self.height;
        let scale = self.dpr;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let _ = self.js.with_layout_context(style, text, w, h, |rt| {
            rt.notify_viewport_resize(dom, w, h, scale)
        });
        self.sync_if_dirty();
    }

    fn ime_allowed(&self) -> bool {
        self.dom
            .active_element
            .is_some_and(|id| self.dom.is_ime_editable(id))
    }

    fn ime_metrics(&self) -> Option<ImeVisualMetrics> {
        self.text.ime_visual_metrics()
    }

    fn focus_node(&mut self, id: NodeId) -> bool {
        let script = format!(
            "(function(tid){{var s=[document.body];while(s.length){{var n=s.pop();if(n&&n._id===tid){{if(typeof n.focus==='function')n.focus();return true;}}for(var c=n&&n.firstElementChild;c;c=c.nextElementSibling)s.push(c);}}return false;}})({id})"
        );
        let _ = self.eval_string(&script, "keel://focus");
        self.dom.set_focus(Some(id));
        self.dom.mark_dirty_up(id);
        self.dom.bump();
        self.sync_if_dirty()
    }

    fn dispatch_ime(&mut self, action: &ImeAction) -> Result<bool, String> {
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let res = self.js.with_layout_context(style, text, w, h, |rt| match action {
            ImeAction::Preedit { text, cursor_bytes } => {
                rt.dispatch_ime_preedit(dom, text, *cursor_bytes)
            }
            ImeAction::Commit(text) => rt.dispatch_ime_commit(dom, text),
            ImeAction::Cancel => rt.dispatch_ime_cancel(dom),
        });
        let dirty = self.sync_if_dirty();
        res.map(|()| dirty)
    }

    /// Updates both Stylo `@media (prefers-color-scheme)` and JS `window.matchMedia`,
    /// re-resolves styles & layout immediately so listeners see updated computed styles,
    /// and runs `sync_if_dirty()`. Returns `true` if styles or DOM changed.
    fn set_color_scheme(&mut self, dark: bool) -> bool {
        let style_changed = self.style.set_color_scheme(&mut self.dom, dark);
        if style_changed {
            let t_style = Instant::now();
            self.style.resolve(&mut self.dom);
            self.text.sync_font_faces(&mut self.style);
            self.last_restyle_ms = t_style.elapsed().as_secs_f64() * 1000.0;
            let t_layout = Instant::now();
            layout_document(&mut self.dom, &mut self.text, self.width, self.height);
            self.last_layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;
            self.dom.bump();
            self.last_gen = self.dom.generation;
            self.js.mark_layout_generation(self.dom.generation);
        }
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let _ = self
            .js
            .with_layout_context(style, text, w, h, |rt| rt.set_color_scheme(dom, dark));
        let synced = self.sync_if_dirty();
        style_changed || synced
    }

    fn dispatch_clipboard_shortcut(&mut self, action: &str) -> Result<bool, String> {
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let res = self.js.with_layout_context(style, text, w, h, |rt| {
            rt.dispatch_clipboard_shortcut(dom, action)
        });
        let dirty = self.sync_if_dirty();
        res.map(|()| dirty)
    }

    fn dispatch_file_drag(
        &mut self,
        kind: DragEventKind,
        paths: &[String],
        x: f32,
        y: f32,
    ) -> Result<bool, String> {
        let target_id = hit_test(&self.dom, x, y).unwrap_or(self.dom.body_id);
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let res = self.js.with_layout_context(style, text, w, h, |rt| {
            rt.dispatch_file_drag(dom, kind, target_id, paths, x, y)
        });
        let dirty = self.sync_if_dirty();
        res.map(|()| dirty)
    }

    fn dispatch_menu_action(&mut self, action_id: &str) -> Result<bool, String> {
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let res = self.js.with_layout_context(style, text, w, h, |rt| {
            rt.dispatch_menu_action(dom, action_id)
        });
        let dirty = self.sync_if_dirty();
        res.map(|()| dirty)
    }

    fn dispatch_window_message(
        &mut self,
        source_window_id: u64,
        payload: &str,
    ) -> Result<bool, String> {
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let res = self.js.with_layout_context(style, text, w, h, |rt| {
            rt.dispatch_window_message(dom, source_window_id, payload)
        });
        let dirty = self.sync_if_dirty();
        res.map(|()| dirty)
    }

    fn notify_window_closed(&mut self, window_id: u64) -> Result<bool, String> {
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let res = self.js.with_layout_context(style, text, w, h, |rt| {
            rt.notify_window_closed(dom, window_id)
        });
        let dirty = self.sync_if_dirty();
        res.map(|()| dirty)
    }

    /// Applies clamped scroll offset `(left, top)` to `target_id`, refreshes layout rects,
    /// and optionally dispatches a DOM `scroll` event.
    /// Returns `(clamped_offset, scroll_changed, js_mutated_dom)`.
    fn apply_scroll_offset(
        &mut self,
        target_id: NodeId,
        left: f32,
        top: f32,
        dispatch_event: bool,
    ) -> ([f32; 2], bool, bool) {
        let (clamped, scroll_changed) = self.dom.set_scroll_offset(target_id, left, top);
        if scroll_changed {
            layout_document(&mut self.dom, &mut self.text, self.width, self.height);
            self.last_gen = self.dom.generation;
            self.js.mark_layout_generation(self.dom.generation);
        }
        let gen_before_js = self.dom.generation;
        if dispatch_event {
            let w = self.width;
            let h = self.height;
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            let _ = self.js.with_layout_context(style, text, w, h, |rt| {
                rt.dispatch_scroll(dom, target_id, clamped[0], clamped[1])
            });
            self.sync_if_dirty();
        }
        let js_mutated = self.dom.generation != gen_before_js;
        (clamped, scroll_changed, js_mutated)
    }

    /// Executes an AccessKit `A11yAction` on the DOM/JS runtime.
    /// Returns `(scene_changed, scroll_overrides)`.
    fn apply_a11y_action(&mut self, action: &A11yAction) -> (bool, Vec<(NodeId, [f32; 2])>) {
        match action {
            A11yAction::Click(node_id) => {
                let r = self.dom.get_bounding_client_rect(*node_id);
                let cx = r.x + r.width * 0.5;
                let cy = r.y + r.height * 0.5;
                let w = self.width;
                let h = self.height;
                let dom = &mut self.dom;
                let style = &mut self.style;
                let text = &mut self.text;
                let _ = self.js.with_layout_context(style, text, w, h, |rt| {
                    rt.dispatch_click_sequence(dom, *node_id, cx, cy, 0)
                });
                let dirty = self.sync_if_dirty();
                (dirty || true, Vec::new())
            }
            A11yAction::Focus(node_id) => {
                self.focus_node(*node_id);
                (true, Vec::new())
            }
            A11yAction::SetValue { node_id, value } => {
                self.dom.set_input_value(*node_id, value);
                let val_json = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
                let script = format!(
                    "(function(tid,val){{var s=[document.body];while(s.length){{var n=s.pop();if(n&&n._id===tid){{n.value=val;n.dispatchEvent(new InputEvent('input',{{bubbles:true,data:val,inputType:'insertReplacementText'}}));return true;}}for(var c=n&&n.firstElementChild;c;c=c.nextElementSibling)s.push(c);}}return false;}})({node_id},{val_json})"
                );
                let _ = self.eval_string(&script, "keel://a11y-set-value");
                self.sync_if_dirty();
                (true, Vec::new())
            }
            A11yAction::ScrollIntoView(node_id) => {
                let target_rect = self.dom.get_bounding_client_rect(*node_id);
                let mut cur = self.dom.parent_of(*node_id);
                let mut overrides = Vec::new();
                while let Some(anc) = cur {
                    if self.dom.is_scrollable(anc) {
                        let view = self
                            .dom
                            .node(anc)
                            .map(|n| n.padding_box_rect())
                            .unwrap_or_default();
                        let off = self.dom.scroll_offset(anc);
                        let mut new_x = off[0];
                        let mut new_y = off[1];
                        if target_rect.y < view.y {
                            new_y -= view.y - target_rect.y;
                        } else if target_rect.y + target_rect.height > view.y + view.height {
                            new_y += (target_rect.y + target_rect.height) - (view.y + view.height);
                        }
                        if target_rect.x < view.x {
                            new_x -= view.x - target_rect.x;
                        } else if target_rect.x + target_rect.width > view.x + view.width {
                            new_x += (target_rect.x + target_rect.width) - (view.x + view.width);
                        }
                        let (clamped, changed, _) = self.apply_scroll_offset(anc, new_x, new_y, true);
                        if changed {
                            overrides.push((anc, clamped));
                        }
                        break;
                    }
                    cur = self.dom.parent_of(anc);
                }
                (!overrides.is_empty(), overrides)
            }
        }
    }
}

struct BootMetrics {
    css_parse_ms: f64,
    v8_boot_ms: f64,
    js_eval_ms: f64,
    style_ms: f64,
    layout_ms: f64,
    total_ms: f64,
    used_snapshot: bool,
}

#[derive(Default)]
struct Diagnostics {
    logs: VecDeque<Value>,
    js_errors: VecDeque<Value>,
    css_errors: Vec<Value>,
    hmr: Vec<HmrRecord>,
}

impl Diagnostics {
    fn push_logs(&mut self, logs: Vec<(i32, String)>) {
        for (lvl, msg) in logs {
            let level = match lvl {
                1 => "warn",
                2 => "error",
                _ => "log",
            };
            if lvl == 2 {
                self.push_js_error("console.error", &msg);
            }
            self.logs.push_back(json!({
                "level": level,
                "message": msg,
            }));
            while self.logs.len() > 500 {
                self.logs.pop_front();
            }
        }
    }

    fn push_js_error(&mut self, source: &str, message: &str) {
        self.js_errors.push_back(json!({
            "at": now_ms(),
            "source": source,
            "message": message,
        }));
        while self.js_errors.len() > 200 {
            self.js_errors.pop_front();
        }
    }
}

#[derive(Default)]
struct ShellMetrics {
    frames: u64,
    frame_ms: VecDeque<f64>,
}

impl ShellMetrics {
    fn record_frame(&mut self, ms: f64) {
        self.frames += 1;
        self.frame_ms.push_back(ms);
        while self.frame_ms.len() > 600 {
            self.frame_ms.pop_front();
        }
    }
}

fn percentile(values: &VecDeque<f64>, p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut v: Vec<f64> = values.iter().copied().collect();
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

struct ShellCore {
    args: CliArgs,
    engine: Option<KeelEngine>,
    native_host: Option<Arc<dyn NativeHostBridge>>,
    webgpu_backend: Option<WebGpuBackend>,
    dark_mode: bool,
    bootstrap_js: Option<String>,
    inline_js: Option<String>,
    scene_builder: Option<SceneBuilder>,
    last_synced_scroll: HashMap<NodeId, [f32; 2]>,
    pending_scroll_overrides: Vec<(NodeId, [f32; 2])>,
    build_id: Option<String>,
    css_hash: String,
    js_hash: String,
    vendor_hash: String,
    last_good_js: Option<String>,
    last_css: Option<String>,
    diagnostics: Diagnostics,
    metrics: ShellMetrics,
    pending_present: Vec<usize>,
    started: Instant,
    devtools_port: Option<u16>,
    gpu_info: Option<String>,
    offscreen: bool,
}

impl ShellCore {
    fn new(args: CliArgs, devtools_port: Option<u16>, offscreen: bool) -> Self {
        Self {
            args,
            engine: None,
            native_host: None,
            webgpu_backend: None,
            dark_mode: false,
            bootstrap_js: None,
            inline_js: None,
            scene_builder: None,
            last_synced_scroll: HashMap::new(),
            pending_scroll_overrides: Vec::new(),
            build_id: None,
            css_hash: String::new(),
            js_hash: String::new(),
            vendor_hash: String::new(),
            last_good_js: None,
            last_css: None,
            diagnostics: Diagnostics::default(),
            metrics: ShellMetrics::default(),
            pending_present: Vec::new(),
            started: Instant::now(),
            devtools_port,
            gpu_info: None,
            offscreen,
        }
    }

    fn window_title(&self) -> String {
        self.args
            .title
            .clone()
            .unwrap_or_else(|| "Keel Native Web Engine".to_string())
    }

    /// Builds an immutable `SceneFrame` on the Engine Thread (including incremental glyph atlas
    /// rows, IME visual metrics, programmatic scroll overrides, and optional AccessKit tree when
    /// an OS assistive technology is active).
    fn build_scene_frame(&mut self, include_a11y: bool) -> Option<SceneFrame> {
        let title = self.window_title();
        let engine = self.engine.as_mut()?;
        engine.sync_if_dirty();
        let sb = self.scene_builder.get_or_insert_with(SceneBuilder::new);
        let display_list = sb.build_scene(&engine.dom, &engine.text, engine.dpr);
        let atlas_update = sb.take_atlas_update();

        let mut scroll_overrides = std::mem::take(&mut self.pending_scroll_overrides);
        for layer in &display_list.layers {
            let cur = layer.scroll_offset;
            let prev = self.last_synced_scroll.get(&layer.node_id).copied();
            if let Some(p) = prev {
                if (p[0] - cur[0]).abs() > 1e-3 || (p[1] - cur[1]).abs() > 1e-3 {
                    if !scroll_overrides.iter().any(|(nid, _)| *nid == layer.node_id) {
                        scroll_overrides.push((layer.node_id, cur));
                    }
                    self.last_synced_scroll.insert(layer.node_id, cur);
                }
            } else {
                self.last_synced_scroll.insert(layer.node_id, cur);
            }
        }

        let a11y_tree = if include_a11y {
            Some(a11y::build_tree_update(
                &engine.dom,
                &title,
                engine.dpr as f64,
            ))
        } else {
            None
        };

        Some(SceneFrame {
            display_list: Arc::new(display_list),
            atlas_update,
            width: engine.width,
            height: engine.height,
            dpr: engine.dpr,
            ime_allowed: engine.ime_allowed(),
            ime_metrics: engine.ime_metrics(),
            a11y_tree,
            scroll_overrides,
            has_pending_present: !self.pending_present.is_empty(),
        })
    }

    fn drain_engine_logs(&mut self) {
        if let Some(engine) = self.engine.as_mut() {
            let logs = engine.js.take_logs();
            self.diagnostics.push_logs(logs);
        }
    }

    fn boot_initial(&mut self) -> Result<bool, String> {
        if self.inline_js.is_none() && self.args.bundle_dir.is_some() {
            Ok(self.load_manifest())
        } else {
            let (engine, m) = KeelEngine::boot_with_options(
                &self.args,
                self.native_host.clone(),
                self.dark_mode,
                self.bootstrap_js.as_deref(),
                self.inline_js.as_deref(),
                self.webgpu_backend.clone(),
            )?;
            println!(
                "[keel] booted in {:.1} ms (v8={:.1}ms react={:.1}ms stylo={:.1}ms layout={:.1}ms)",
                m.total_ms, m.v8_boot_ms, m.js_eval_ms, m.style_ms, m.layout_ms
            );
            self.engine = Some(engine);
            self.drain_engine_logs();
            Ok(true)
        }
    }

    /// Loads `manifest.json` from `--bundle-dir` and applies CSS-only hot-swap or JS Fast Refresh (+ rollback).
    /// Returns `true` when the visual scene changed and should be redrawn.
    fn load_manifest(&mut self) -> bool {
        let Some(bundle_dir) = self.args.bundle_dir.clone() else {
            return false;
        };
        let detected_at = now_ms();
        let manifest = match Manifest::read(&bundle_dir) {
            Ok(m) => m,
            Err(e) => {
                if self.build_id.is_some() {
                    eprintln!("[keel] {e}");
                }
                return false;
            }
        };
        if self.build_id.as_deref() == Some(manifest.build_id.as_str()) {
            return false;
        }

        let mut record = HmrRecord {
            build_id: manifest.build_id.clone(),
            kind: String::new(),
            status: "rejected".into(),
            error: None,
            state_reset: false,
            js_strategy: None,
            note: None,
            build_started_at: manifest.started_at,
            build_ms: manifest.build_ms,
            manifest_written_at: manifest.written_at,
            detected_at,
            applied_at: None,
            present_called_at: None,
            presented_at: None,
            offscreen_rendered_at: None,
        };
        self.build_id = Some(manifest.build_id.clone());
        let first = self.engine.is_none();

        if !manifest.errors.is_empty() {
            record.kind = "build-error".into();
            let msg = manifest
                .errors
                .iter()
                .map(|e| {
                    e.get("text")
                        .and_then(|t| t.as_str())
                        .or_else(|| e.as_str())
                        .unwrap_or("?")
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join("; ");
            eprintln!("[keel] build failed, keeping running app: {msg}");
            self.diagnostics.push_js_error("build", &msg);
            record.error = Some(msg);
            self.diagnostics.hmr.push(record);
            return false;
        }

        let vendor_changed = first || manifest.vendor_hash != self.vendor_hash;
        let js_changed = vendor_changed || manifest.js_hash != self.js_hash;
        let css_changed = first || manifest.css_hash != self.css_hash;
        record.kind = match (first, js_changed, css_changed) {
            (true, _, _) => "initial",
            (_, true, true) => "js+css",
            (_, true, false) => "js",
            (_, false, true) => "css",
            _ => "noop",
        }
        .into();

        let new_css = if css_changed {
            let css = match &manifest.css {
                Some(f) => std::fs::read_to_string(bundle_dir.join(f)).unwrap_or_default(),
                None => String::new(),
            };
            Some(css)
        } else {
            None
        };

        // CSS-only or noop update: zero JS touch, 100% React/JS state preserved.
        if !js_changed {
            if let Some(css) = new_css {
                if let Some(engine) = self.engine.as_mut() {
                    engine.apply_css_hot_swap(&css);
                }
                self.css_hash = manifest.css_hash.clone();
                self.last_css = Some(css);
            }
            record.status = "applied".into();
            record.applied_at = Some(now_ms());
            println!(
                "[keel] applied {} update (build {}, {:.1}ms build)",
                record.kind, record.build_id, record.build_ms
            );
            self.diagnostics.hmr.push(record);
            self.pending_present.push(self.diagnostics.hmr.len() - 1);
            return true;
        }

        let js_file = manifest.js.clone().unwrap_or_else(|| "bundle.js".into());
        let read_file = |name: &str| {
            std::fs::read_to_string(bundle_dir.join(name)).map_err(|e| format!("{name}: {e}"))
        };
        let sources = read_file(&js_file).and_then(|app| match &manifest.vendor {
            Some(v) => read_file(v).map(|vendor| (Some(vendor), app)),
            None => Ok((None, app)),
        });
        let (vendor, bundle) = match sources {
            Ok(s) => s,
            Err(e) => {
                self.diagnostics.push_js_error("hmr", &e);
                record.error = Some(e);
                self.diagnostics.hmr.push(record);
                return false;
            }
        };

        let width = self
            .engine
            .as_ref()
            .map(|e| e.width)
            .unwrap_or(self.args.width as f32);
        let height = self
            .engine
            .as_ref()
            .map(|e| e.height)
            .unwrap_or(self.args.height as f32);
        let dpr = self
            .engine
            .as_ref()
            .map(|e| e.dpr)
            .unwrap_or(self.args.dpr);

        let can_refresh = self.engine.is_some() && !vendor_changed && manifest.vendor.is_some();
        if !can_refresh {
            let css_to_use = new_css.as_deref().or(self.last_css.as_deref());
            match KeelEngine::boot_from_sources_with_options(
                vendor.as_deref(),
                Some(&bundle),
                &js_file,
                css_to_use,
                self.args.bundle_dir.as_deref(),
                width,
                height,
                dpr,
                None,
                self.native_host.clone(),
                self.dark_mode,
                self.bootstrap_js.as_deref(),
                self.webgpu_backend.clone(),
            ) {
                Ok((engine, _)) => {
                    record.js_strategy = Some(if first { "boot" } else { "reload" }.into());
                    record.state_reset = !first;
                    record.status = "applied".into();
                    record.applied_at = Some(now_ms());
                    self.engine = Some(engine);
                    self.drain_engine_logs();
                    self.js_hash = manifest.js_hash.clone();
                    self.vendor_hash = manifest.vendor_hash.clone();
                    self.last_good_js = Some(bundle);
                    if let Some(css) = new_css {
                        self.css_hash = manifest.css_hash.clone();
                        self.last_css = Some(css);
                    }
                    println!(
                        "[keel] applied {} update (build {}, {:.1}ms build)",
                        record.kind, record.build_id, record.build_ms
                    );
                    self.diagnostics.hmr.push(record);
                    self.pending_present.push(self.diagnostics.hmr.len() - 1);
                    return true;
                }
                Err(e) => {
                    eprintln!("[keel] rejected update {}: {e}", manifest.build_id);
                    self.diagnostics.push_js_error("boot", &e);
                    record.error = Some(e);
                    self.diagnostics.hmr.push(record);
                    return false;
                }
            }
        }

        // Fast Refresh path on live V8Runtime
        let engine = self.engine.as_mut().unwrap();
        if let Err(e) = engine.js.check_syntax(&bundle, &js_file) {
            eprintln!("[keel] rejected update {}: {e}", manifest.build_id);
            self.diagnostics.push_js_error("syntax", &e);
            record.error = Some(e);
            record.note = Some("syntax check failed; the live session was not evaluated".into());
            self.diagnostics.hmr.push(record);
            return false;
        }

        match engine.hot_update(&bundle, &js_file) {
            Ok(info) => {
                if let Some(css) = new_css {
                    engine.apply_css_hot_swap(&css);
                    self.css_hash = manifest.css_hash.clone();
                    self.last_css = Some(css);
                }
                self.drain_engine_logs();
                self.js_hash = manifest.js_hash.clone();
                self.last_good_js = Some(bundle);
                record.js_strategy = Some("fast-refresh".into());
                record.note = Some(format!("refresh: {info}"));
                record.status = "applied".into();
                record.applied_at = Some(now_ms());
                println!(
                    "[keel] applied {} update (build {}, {:.1}ms build)",
                    record.kind, record.build_id, record.build_ms
                );
                self.diagnostics.hmr.push(record);
                self.pending_present.push(self.diagnostics.hmr.len() - 1);
                true
            }
            Err(e) => {
                self.diagnostics.push_js_error("refresh", &e);
                let rolled = match self.last_good_js.clone() {
                    Some(src) => self.engine.as_mut().unwrap().hot_update(&src, &js_file),
                    None => Err("no previous bundle to restore".into()),
                };
                match rolled {
                    Ok(info) => {
                        self.drain_engine_logs();
                        record.error = Some(e);
                        record.status = "rejected".into();
                        record.js_strategy = Some("rollback".into());
                        record.note = Some(format!("restored the last good module ({info})"));
                        eprintln!(
                            "[keel] rejected update {}: {}",
                            manifest.build_id,
                            record.error.as_deref().unwrap_or("")
                        );
                        self.diagnostics.hmr.push(record);
                        self.pending_present.push(self.diagnostics.hmr.len() - 1);
                        true
                    }
                    Err(restore_err) => {
                        let css_to_use = new_css.as_deref().or(self.last_css.as_deref());
                        match KeelEngine::boot_from_sources_with_options(
                            vendor.as_deref(),
                            Some(&bundle),
                            &js_file,
                            css_to_use,
                            self.args.bundle_dir.as_deref(),
                            width,
                            height,
                            dpr,
                            None,
                            self.native_host.clone(),
                            self.dark_mode,
                            self.bootstrap_js.as_deref(),
                            self.webgpu_backend.clone(),
                        ) {
                            Ok((new_engine, _)) => {
                                record.js_strategy = Some("reload".into());
                                record.state_reset = true;
                                record.status = "applied".into();
                                record.applied_at = Some(now_ms());
                                record.note = Some(format!(
                                    "hot update failed ({e}); fresh session after rollback failed ({restore_err})"
                                ));
                                eprintln!(
                                    "[keel] hot update failed, reloading with fresh state: {e}"
                                );
                                self.engine = Some(new_engine);
                                self.drain_engine_logs();
                                self.js_hash = manifest.js_hash.clone();
                                self.vendor_hash = manifest.vendor_hash.clone();
                                self.last_good_js = Some(bundle);
                                if let Some(css) = new_css {
                                    self.css_hash = manifest.css_hash.clone();
                                    self.last_css = Some(css);
                                }
                                self.diagnostics.hmr.push(record);
                                self.pending_present.push(self.diagnostics.hmr.len() - 1);
                                true
                            }
                            Err(boot_err) => {
                                let msg = format!(
                                    "{e}; rollback failed: {restore_err}; boot failed: {boot_err}"
                                );
                                eprintln!("[keel] rejected update {}: {msg}", manifest.build_id);
                                self.diagnostics.push_js_error("rollback", &msg);
                                record.error = Some(msg);
                                self.diagnostics.hmr.push(record);
                                false
                            }
                        }
                    }
                }
            }
        }
    }

    fn stamp_presented(&mut self) {
        if self.pending_present.is_empty() {
            return;
        }
        let ts = now_ms();
        for idx in self.pending_present.drain(..) {
            if let Some(r) = self.diagnostics.hmr.get_mut(idx) {
                r.present_called_at = Some(ts);
                r.presented_at = Some(ts);
            }
        }
    }

    fn stamp_offscreen_rendered(&mut self) {
        if self.pending_present.is_empty() {
            return;
        }
        let ts = now_ms();
        for idx in self.pending_present.drain(..) {
            if let Some(r) = self.diagnostics.hmr.get_mut(idx) {
                r.offscreen_rendered_at = Some(ts);
            }
        }
    }

    /// Executes a DevTools command and returns `(json_response, needs_redraw)`.
    fn handle_devtools(
        &mut self,
        req: &DevRequest,
        gpu: Option<(&wgpu::Device, &wgpu::Queue, &mut GpuRenderer)>,
    ) -> (Value, bool) {
        let args = &req.args;
        match req.cmd.as_str() {
            "ping" => (
                json!({
                    "ok": true,
                    "pid": std::process::id(),
                    "buildId": self.build_id,
                }),
                false,
            ),
            "tree" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                match inspect::resolve_tree_root(&engine.dom, args.get("root")) {
                    Ok(root_id) => (
                        json!({
                            "ok": true,
                            "tree": inspect::tree_json(&engine.dom, root_id),
                        }),
                        false,
                    ),
                    Err(e) => (json!({ "ok": false, "error": e }), false),
                }
            }
            "box" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                let Some(id) = inspect::resolve_node_id(&engine.dom, args.get("id")) else {
                    return (json!({ "ok": false, "error": "node not found" }), false);
                };
                match inspect::box_json(&engine.dom, id) {
                    Some(mut b) => {
                        b["ok"] = json!(true);
                        (b, false)
                    }
                    None => (
                        json!({ "ok": false, "error": format!("node {id} not found") }),
                        false,
                    ),
                }
            }
            "find" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                let matches = if let Some(text) = args.get("text").and_then(|v| v.as_str()) {
                    inspect::find_text(&engine.dom, text)
                } else if let Some(sel) = args
                    .get("selector")
                    .or_else(|| args.get("tag"))
                    .and_then(|v| v.as_str())
                {
                    inspect::find_selector(&engine.dom, sel)
                } else if let Some(id_val) = args.get("id") {
                    if let Some(id) = inspect::resolve_node_id(&engine.dom, Some(id_val))
                        && let Some(node) = engine.dom.node(id)
                        && let Some(el) = node.as_element()
                    {
                        vec![json!({
                            "id": id,
                            "tag": el.raw_tag,
                            "text": engine.dom.collect_text(id),
                            "rect": inspect::rect_json(node.abs_rect),
                        })]
                    } else {
                        Vec::new()
                    }
                } else {
                    inspect::find_text(&engine.dom, "")
                };
                (json!({ "ok": true, "matches": matches }), false)
            }
            "style" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                let Some(id) = inspect::resolve_node_id(&engine.dom, args.get("id")) else {
                    return (json!({ "ok": false, "error": "node not found" }), false);
                };
                match inspect::style_json(&engine.dom, id) {
                    Some(style) => {
                        let mut resp = json!({
                            "ok": true,
                            "id": id,
                            "style": style,
                        });
                        if let Some(prop) = args.get("property").and_then(|v| v.as_str()) {
                            resp["property"] = json!(prop);
                            resp["value"] = json!(engine.dom.get_computed_style_property(id, prop));
                        }
                        (resp, false)
                    }
                    None => (
                        json!({ "ok": false, "error": format!("node {id} has no computed style") }),
                        false,
                    ),
                }
            }
            "click" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                let mut explicit_node = None;
                let point = if let (Some(x), Some(y)) = (
                    args.get("x").and_then(|v| v.as_f64()),
                    args.get("y").and_then(|v| v.as_f64()),
                ) {
                    Some((x as f32, y as f32))
                } else if let Some(id) = inspect::resolve_node_id(&engine.dom, args.get("id")) {
                    explicit_node = Some(id);
                    let r = engine.dom.get_bounding_client_rect(id);
                    Some((r.x + r.width * 0.5, r.y + r.height * 0.5))
                } else if let Some(text) = args.get("text").and_then(|v| v.as_str()) {
                    let found_id = inspect::find_text(&engine.dom, text)
                        .first()
                        .and_then(|m| m["id"].as_u64())
                        .map(|n| n as usize);
                    explicit_node = found_id;
                    found_id.map(|id| {
                        let r = engine.dom.get_bounding_client_rect(id);
                        (r.x + r.width * 0.5, r.y + r.height * 0.5)
                    })
                } else {
                    None
                };
                let Some((x, y)) = point else {
                    return (json!({ "ok": false, "error": "target not found" }), false);
                };
                let hit = hit_test(&engine.dom, x, y);
                let target = hit.or(explicit_node);
                let dirty = if hit.is_some() {
                    engine.click_at(x, y)
                } else if let Some(tid) = target {
                    let w = engine.width;
                    let h = engine.height;
                    let dom = &mut engine.dom;
                    let style = &mut engine.style;
                    let text = &mut engine.text;
                    let _ = engine.js.with_layout_context(style, text, w, h, |rt| {
                        rt.dispatch_click_sequence(dom, tid, x, y, 0)
                    });
                    engine.sync_if_dirty()
                } else {
                    false
                };
                self.drain_engine_logs();
                (
                    json!({
                        "ok": target.is_some(),
                        "x": x,
                        "y": y,
                        "target": target,
                        "synthetic": true,
                    }),
                    dirty || target.is_some(),
                )
            }
            "screenshot" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("screenshot.png")
                    .to_string();
                let Some((device, queue, renderer)) = gpu else {
                    return (json!({ "ok": false, "error": "no GPU available" }), false);
                };
                let scene = renderer.build_scene(&engine.dom, &engine.text, engine.dpr);
                let w = engine.width.round().max(1.0) as u32;
                let h = engine.height.round().max(1.0) as u32;
                match renderer.render_offscreen_png_with_dims(
                    device,
                    queue,
                    &scene,
                    w,
                    h,
                    engine.dpr,
                    Path::new(&path),
                ) {
                    Ok((pw, ph)) => (
                        json!({
                            "ok": true,
                            "path": path,
                            "width": pw,
                            "height": ph,
                            "scale": engine.dpr,
                        }),
                        false,
                    ),
                    Err(e) => (json!({ "ok": false, "error": e }), false),
                }
            }
            "eval" => {
                let Some(code) = args.get("code").and_then(|v| v.as_str()) else {
                    return (json!({ "ok": false, "error": "missing `code`" }), false);
                };
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                let res = engine.eval_string(code, "keel://devtools-eval");
                self.drain_engine_logs();
                match res {
                    Ok(value) => (json!({ "ok": true, "value": value }), true),
                    Err(e) => {
                        self.diagnostics.push_js_error("devtools.eval", &e);
                        (json!({ "ok": false, "error": e }), false)
                    }
                }
            }
            "diagnostics" => {
                self.drain_engine_logs();
                (
                    json!({
                        "ok": true,
                        "jsErrors": self.diagnostics.js_errors,
                        "css": self.diagnostics.css_errors,
                        "logs": self.diagnostics.logs.iter().rev().take(100).cloned().collect::<Vec<_>>(),
                    }),
                    false,
                )
            }
            "hmr" => (
                json!({
                    "ok": true,
                    "records": self.diagnostics.hmr,
                }),
                false,
            ),
            "stats" => {
                let (w, h, scale, nodes, heap, last_layout_ms, last_restyle_ms) =
                    if let Some(engine) = self.engine.as_mut() {
                        (
                            engine.width,
                            engine.height,
                            engine.dpr,
                            Some(engine.dom.nodes.len()),
                            Some(engine.js.heap_bytes()),
                            engine.last_layout_ms,
                            engine.last_restyle_ms,
                        )
                    } else {
                        (
                            self.args.width as f32,
                            self.args.height as f32,
                            self.args.dpr,
                            None,
                            None,
                            0.0,
                            0.0,
                        )
                    };
                (
                    json!({
                        "ok": true,
                        "pid": std::process::id(),
                        "uptimeMs": self.started.elapsed().as_secs_f64() * 1000.0,
                        "rssKb": platform::rss_kb(),
                        "jsHeapBytes": heap,
                        "nodes": nodes,
                        "frames": self.metrics.frames,
                        "frameCpuMs": {
                            "p50": percentile(&self.metrics.frame_ms, 0.5),
                            "p95": percentile(&self.metrics.frame_ms, 0.95),
                        },
                        "lastLayoutMs": last_layout_ms,
                        "lastRestyleMs": last_restyle_ms,
                        "viewport": {
                            "width": w,
                            "height": h,
                            "scale": scale,
                        },
                        "gpu": self.gpu_info,
                        "offscreen": self.offscreen,
                        "devtoolsPort": self.devtools_port,
                    }),
                    false,
                )
            }
            "focus" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                let Some(id) = inspect::resolve_node_id(&engine.dom, args.get("id")) else {
                    return (json!({ "ok": false, "error": "node not found" }), false);
                };
                engine.focus_node(id);
                let focused = engine.dom.active_element;
                let ime_allowed = engine.ime_allowed();
                self.drain_engine_logs();
                (
                    json!({ "ok": true, "focused": focused, "imeAllowed": ime_allowed }),
                    true,
                )
            }
            "blur" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                let _ = engine.eval_string(
                    "if(document.activeElement&&typeof document.activeElement.blur==='function')document.activeElement.blur();",
                    "keel://devtools-blur",
                );
                engine.dom.set_focus(None);
                let _ = engine.sync_if_dirty();
                let focused = engine.dom.active_element;
                self.drain_engine_logs();
                (json!({ "ok": true, "focused": focused }), true)
            }
            "focusState" => {
                let focused = self.engine.as_ref().and_then(|e| e.dom.active_element);
                (json!({ "ok": true, "focused": focused }), false)
            }
            "key" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                let flag = |k: &str| {
                    args.get(k).is_some_and(|v| {
                        v.as_bool() == Some(true) || v.as_str() == Some("true") || v.as_u64() == Some(1)
                    })
                };
                let key = args
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let code = args
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&key)
                    .to_string();
                let init = KeyEventInit {
                    key: &key,
                    code: &code,
                    shift: flag("shift"),
                    ctrl: flag("ctrl"),
                    alt: flag("alt"),
                    meta: flag("meta"),
                    repeat: flag("repeat"),
                };
                let down = engine.dispatch_key("keydown", &init);
                let up = engine.dispatch_key("keyup", &init);
                let focused = engine.dom.active_element;
                self.drain_engine_logs();
                if let Err(e) = down.and(up) {
                    self.diagnostics.push_js_error("devtools.key", &e);
                    return (json!({ "ok": false, "error": e }), true);
                }
                (json!({ "ok": true, "key": key, "focused": focused }), true)
            }
            "type" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                for c in text.chars() {
                    let s = c.to_string();
                    let init = KeyEventInit {
                        key: &s,
                        code: &s,
                        ..Default::default()
                    };
                    if let Err(e) = engine.dispatch_key("keydown", &init) {
                        self.diagnostics.push_js_error("devtools.type", &e);
                        self.drain_engine_logs();
                        return (json!({ "ok": false, "error": e }), true);
                    }
                    let _ = engine.dispatch_key("keyup", &init);
                }
                let focused = engine.dom.active_element;
                self.drain_engine_logs();
                (json!({ "ok": true, "typed": text, "focused": focused }), true)
            }
            "scroll" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                let dx = args.get("dx").and_then(|v| v.as_f64()).map(|v| v as f32);
                let dy = args.get("dy").and_then(|v| v.as_f64()).map(|v| v as f32);
                let left = args.get("left").and_then(|v| v.as_f64()).map(|v| v as f32);
                let top = args.get("top").and_then(|v| v.as_f64()).map(|v| v as f32);

                let target_id = if args.get("id").is_some() {
                    inspect::resolve_node_id(&engine.dom, args.get("id"))
                } else if let (Some(x), Some(y)) = (
                    args.get("x").and_then(|v| v.as_f64()),
                    args.get("y").and_then(|v| v.as_f64()),
                ) {
                    let probe_dx = dx.unwrap_or(0.0);
                    let probe_dy = dy.unwrap_or(0.0);
                    hit_test_scroll_container(&engine.dom, x as f32, y as f32, probe_dx, probe_dy)
                        .or_else(|| hit_test_nearest_scroll_container(&engine.dom, x as f32, y as f32))
                } else {
                    find_first_scrollable(&engine.dom, engine.dom.body_id)
                        .or(Some(engine.dom.body_id))
                };

                let Some(target_id) = target_id else {
                    return (
                        json!({ "ok": false, "error": "scroll target not found" }),
                        false,
                    );
                };

                let cur = engine.dom.scroll_offset(target_id);
                let next_left = left.unwrap_or(cur[0] + dx.unwrap_or(0.0));
                let next_top = top.unwrap_or(cur[1] + dy.unwrap_or(0.0));
                let (clamped, changed, _) =
                    engine.apply_scroll_offset(target_id, next_left, next_top, true);
                let max = engine.dom.max_scroll_offset(target_id);
                let scroll_size = engine.dom.scroll_size(target_id);
                let client_size = engine.dom.client_size(target_id);

                self.last_synced_scroll.insert(target_id, clamped);
                self.pending_scroll_overrides
                    .retain(|(nid, _)| *nid != target_id);
                self.pending_scroll_overrides.push((target_id, clamped));
                self.drain_engine_logs();
                (
                    json!({
                        "ok": true,
                        "target": target_id,
                        "changed": changed,
                        "scrollLeft": clamped[0],
                        "scrollTop": clamped[1],
                        "maxScrollLeft": max[0],
                        "maxScrollTop": max[1],
                        "scrollWidth": scroll_size[0],
                        "scrollHeight": scroll_size[1],
                        "clientWidth": client_size[0],
                        "clientHeight": client_size[1],
                    }),
                    true,
                )
            }
            "ime" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                if args.get("id").is_some() {
                    if let Some(id) = inspect::resolve_node_id(&engine.dom, args.get("id")) {
                        engine.focus_node(id);
                    } else {
                        return (json!({ "ok": false, "error": "node not found" }), false);
                    }
                }
                let action = match ime::parse_devtools_ime(args) {
                    Ok(a) => a,
                    Err(e) => return (json!({ "ok": false, "error": e }), false),
                };
                if let Err(e) = engine.dispatch_ime(&action) {
                    self.diagnostics.push_js_error("devtools.ime", &e);
                    self.drain_engine_logs();
                    return (json!({ "ok": false, "error": e }), true);
                }
                let focused = engine.dom.active_element;
                let ime_allowed = engine.ime_allowed();
                let value = focused.map(|id| {
                    if engine.dom.is_form_text_control(id) {
                        engine.dom.input_value(id).to_string()
                    } else {
                        engine.dom.collect_text(id)
                    }
                });
                let preedit = engine.dom.preedit.as_ref().map(|p| p.text.clone());
                let metrics = engine.ime_metrics();
                let caret_rect = metrics.map(|m| inspect::rect_json(m.caret_rect));
                let preedit_rect = metrics.and_then(|m| m.preedit_rect.map(inspect::rect_json));
                let action_name = match action {
                    ImeAction::Preedit { .. } => "preedit",
                    ImeAction::Commit(_) => "commit",
                    ImeAction::Cancel => "cancel",
                };
                self.drain_engine_logs();
                (
                    json!({
                        "ok": true,
                        "action": action_name,
                        "focused": focused,
                        "imeAllowed": ime_allowed,
                        "value": value,
                        "preedit": preedit,
                        "caretRect": caret_rect,
                        "preeditRect": preedit_rect,
                    }),
                    true,
                )
            }
            "a11y" => {
                let title = self.window_title();
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();

                let mut dirty = false;
                if let Some(action_str) = args.get("action").and_then(|v| v.as_str()) {
                    let Some(target_id) = inspect::resolve_node_id(&engine.dom, args.get("id")) else {
                        return (
                            json!({ "ok": false, "error": "a11y action target not found" }),
                            false,
                        );
                    };
                    let ak_action = match action_str {
                        "click" => AkAction::Click,
                        "focus" => AkAction::Focus,
                        "setValue" => AkAction::SetValue,
                        "scrollIntoView" => AkAction::ScrollIntoView,
                        other => {
                            return (
                                json!({ "ok": false, "error": format!("unsupported a11y action `{other}`") }),
                                false,
                            );
                        }
                    };
                    let data = if ak_action == AkAction::SetValue {
                        args.get("value")
                            .and_then(|v| v.as_str())
                            .map(|s| AkActionData::Value(s.to_string().into_boxed_str()))
                    } else {
                        None
                    };
                    let req = AkActionRequest {
                        action: ak_action,
                        target_tree: AkTreeId::ROOT,
                        target_node: a11y::dom_to_a11y_id(target_id),
                        data,
                    };
                    if let Some(translated) = a11y::translate_action_request(&req) {
                        let (changed, scroll_ov) = engine.apply_a11y_action(&translated);
                        dirty = changed;
                        for (nid, off) in scroll_ov {
                            self.last_synced_scroll.insert(nid, off);
                            self.pending_scroll_overrides.retain(|(id, _)| *id != nid);
                            self.pending_scroll_overrides.push((nid, off));
                        }
                    }
                }

                let update = a11y::build_tree_update(&engine.dom, &title, engine.dpr as f64);
                self.drain_engine_logs();
                let mut summary = a11y::tree_update_to_json(&update);
                summary["ok"] = json!(true);
                (summary, dirty)
            }
            "theme" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                if let Some(dark) = args.get("dark").and_then(|v| v.as_bool()) {
                    let changed = engine.set_color_scheme(dark);
                    let is_dark = engine.style.is_dark_mode();
                    self.dark_mode = dark;
                    self.drain_engine_logs();
                    (
                        json!({
                            "ok": true,
                            "dark": is_dark,
                            "changed": changed,
                        }),
                        true,
                    )
                } else {
                    (
                        json!({
                            "ok": true,
                            "dark": engine.style.is_dark_mode(),
                        }),
                        false,
                    )
                }
            }
            "drop" => {
                let Some(engine) = self.engine.as_mut() else {
                    return (json!({ "ok": false, "error": "no app loaded" }), false);
                };
                engine.sync_if_dirty();
                let paths: Vec<String> = args
                    .get("paths")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                let target = hit_test(&engine.dom, x, y).unwrap_or(engine.dom.body_id);
                let kind_arg = args.get("kind").and_then(|v| v.as_str());
                let res = match kind_arg {
                    Some("enter") => engine.dispatch_file_drag(DragEventKind::Enter, &paths, x, y),
                    Some("over") => engine.dispatch_file_drag(DragEventKind::Over, &paths, x, y),
                    Some("leave") => engine.dispatch_file_drag(DragEventKind::Leave, &paths, x, y),
                    Some("drop") => engine.dispatch_file_drag(DragEventKind::Drop, &paths, x, y),
                    _ => {
                        let mut r = engine.dispatch_file_drag(DragEventKind::Enter, &paths, x, y);
                        if r.is_ok() {
                            r = engine.dispatch_file_drag(DragEventKind::Over, &paths, x, y);
                        }
                        if r.is_ok() {
                            r = engine.dispatch_file_drag(DragEventKind::Drop, &paths, x, y);
                        }
                        r
                    }
                };
                self.drain_engine_logs();
                match res {
                    Ok(_) => (
                        json!({
                            "ok": true,
                            "target": target,
                            "paths": paths,
                            "x": x,
                            "y": y,
                        }),
                        true,
                    ),
                    Err(e) => {
                        self.diagnostics.push_js_error("devtools.drop", &e);
                        (json!({ "ok": false, "error": e }), true)
                    }
                }
            }
            other => (
                json!({ "ok": false, "error": format!("unknown command `{other}`") }),
                false,
            ),
        }
    }
}

fn find_first_scrollable(dom: &Dom, id: NodeId) -> Option<NodeId> {
    if dom.is_scrollable(id) {
        return Some(id);
    }
    let node = dom.node(id)?;
    for &c in &node.children {
        if let Some(found) = find_first_scrollable(dom, c) {
            return Some(found);
        }
    }
    None
}

fn create_headless_gpu_full_opt() -> Option<(wgpu::Device, wgpu::Queue, String, WebGpuBackend)> {
    #[cfg(target_os = "macos")]
    let backends = wgpu::Backends::METAL;
    #[cfg(not(target_os = "macos"))]
    let backends = wgpu::Backends::PRIMARY;
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .ok()?;
    let info = adapter.get_info();
    let adapter_info = format!("{} ({:?})", info.name, info.backend);
    let required_features = WebGpuBackend::recommended_features(&adapter);
    let required_limits = adapter.limits();
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("keel-headless-gpu"),
        required_features,
        required_limits,
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))
    .ok()?;
    let webgpu = WebGpuBackend::new_from_shared(
        Arc::new(adapter),
        Arc::new(device.clone()),
        Arc::new(queue.clone()),
        wgpu::TextureFormat::Bgra8Unorm,
    );
    Some((device, queue, adapter_info, webgpu))
}

#[allow(dead_code)]
fn create_headless_gpu_opt() -> Option<(wgpu::Device, wgpu::Queue, String)> {
    let (device, queue, info, _) = create_headless_gpu_full_opt()?;
    Some((device, queue, info))
}

#[allow(dead_code)]
fn create_headless_gpu() -> (wgpu::Device, wgpu::Queue) {
    let (device, queue, _, _) =
        create_headless_gpu_full_opt().expect("wgpu headless adapter/device");
    (device, queue)
}

fn spawn_stdin_watcher(sink: DevtoolsSink) {
    std::thread::Builder::new()
        .name("keel-stdin-watch".into())
        .spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                if line.is_err() {
                    break;
                }
                let ok = match &sink {
                    DevtoolsSink::EventLoop(p) => {
                        p.send_event(ShellEvent::ManifestChanged).is_ok()
                    }
                    DevtoolsSink::Channel(tx) => tx.send(ShellEvent::ManifestChanged).is_ok(),
                    DevtoolsSink::Engine(tx) => tx.send(EngineMsg::ManifestChanged).is_ok(),
                };
                if !ok {
                    break;
                }
            }
        })
        .expect("spawn stdin-watch thread");
}

fn sync_webgpu_external_textures(renderer: &mut GpuRenderer, webgpu: &WebGpuBackend) {
    let (_, views) = webgpu.external_textures_snapshot();
    for (handle_id, view) in views {
        renderer.register_external_texture(handle_id, view);
    }
}

fn run_headless(args: &CliArgs) -> Result<(), String> {
    let need_gpu = args.offscreen.is_some() || args.bench;
    let mut gpu_init_ms = 0.0;
    let shared_gpu = if need_gpu {
        let t_gpu_init = Instant::now();
        let (device, queue, _, webgpu) =
            create_headless_gpu_full_opt().expect("wgpu headless adapter/device");
        let renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        gpu_init_ms = t_gpu_init.elapsed().as_secs_f64() * 1000.0;
        Some((device, queue, renderer, webgpu))
    } else {
        None
    };

    let webgpu_for_boot = shared_gpu.as_ref().map(|(_, _, _, wb)| wb.clone());
    let (mut engine, m) =
        KeelEngine::boot_with_options(args, None, false, None, None, webgpu_for_boot)?;
    engine.finish_finite_animations();
    if args.offscreen.is_some() {
        engine.pump_for_offscreen();
        engine.finish_pending_fonts_for_offscreen();
    }

    for action in &args.actions {
        match action {
            HeadlessAction::ClickId(click_id) => {
                if let Some(nid) = engine.dom.get_element_by_id(click_id) {
                    let r = engine.dom.get_bounding_client_rect(nid);
                    let cx = r.x + r.width * 0.5;
                    let cy = r.y + r.height * 0.5;
                    engine.click_at(cx, cy);
                } else {
                    eprintln!("[keel] --click-id '{click_id}' not found");
                }
            }
            HeadlessAction::Key(key) => {
                let init = KeyEventInit {
                    key: key.as_str(),
                    code: key.as_str(),
                    ..Default::default()
                };
                let _ = engine.dispatch_key("keydown", &init);
                let _ = engine.dispatch_key("keyup", &init);
            }
        }
    }

    let mut scene_ms = 0.0;
    let mut render_ms = 0.0;
    let mut quad_count = 0usize;
    let mut glyph_count = 0usize;
    let mut draw_calls = 0usize;
    let mut renderer_opt = None;

    if let Some((device, queue, mut renderer, webgpu)) = shared_gpu {
        sync_webgpu_external_textures(&mut renderer, &webgpu);

        let t_scene = Instant::now();
        let scene = renderer.build_scene(&engine.dom, &engine.text, engine.dpr);
        scene_ms = t_scene.elapsed().as_secs_f64() * 1000.0;

        let t_png = Instant::now();
        if let Some(ref png_path) = args.offscreen {
            renderer.render_offscreen_png(
                &device,
                &queue,
                &scene,
                args.width,
                args.height,
                engine.dpr,
                png_path,
            )?;
        }
        render_ms = t_png.elapsed().as_secs_f64() * 1000.0;

        quad_count = scene.quads.len();
        glyph_count = scene.glyphs.len();
        draw_calls = scene
            .batches
            .iter()
            .map(|b| {
                usize::from(b.quad_end > b.quad_start) + usize::from(b.glyph_end > b.glyph_start)
            })
            .sum();
        renderer_opt = Some(renderer);
    }

    println!("=== Keel Boot & Frame Metrics ===");
    println!(
        "  V8 Snapshot   : {}",
        if m.used_snapshot { "enabled" } else { "disabled" }
    );
    println!("  DOM nodes     : {}", engine.dom.nodes.len());
    if need_gpu {
        println!(
            "  GPU instances : {} quads, {} glyphs ({} draw calls)",
            quad_count, glyph_count, draw_calls
        );
    }
    println!("  CSS parse     : {:.2} ms", m.css_parse_ms);
    println!("  V8 boot+DOM   : {:.2} ms", m.v8_boot_ms);
    println!("  React eval    : {:.2} ms", m.js_eval_ms);
    println!("  Stylo resolve : {:.2} ms", m.style_ms);
    println!("  Taffy+Parley  : {:.2} ms", m.layout_ms);
    if need_gpu {
        println!("  GPU init      : {:.2} ms", gpu_init_ms);
        println!("  Scene build   : {:.2} ms", scene_ms);
        println!("  Offscreen PNG : {:.2} ms", render_ms);
    }
    println!("  Total (no GPU): {:.2} ms", m.total_ms);
    if engine.style.precompiled_style_count() > 0 || engine.style.aot_cache_hits() > 0 {
        println!(
            "  AOT styles    : {} precompiled, {} cache hits",
            engine.style.precompiled_style_count(),
            engine.style.aot_cache_hits()
        );
    }

    if let Some(counter) = engine.dom.get_element_by_id("counter-value") {
        println!("  #counter-value: {:?}", engine.dom.collect_text(counter));
    }

    if args.bench
        && let (Some(btn), Some(renderer)) = (
            engine.dom.get_element_by_id("btn-increment"),
            renderer_opt.as_mut(),
        )
    {
        let r = engine.dom.get_bounding_client_rect(btn);
        let cx = r.x + r.width * 0.5;
        let cy = r.y + r.height * 0.5;
        let mut samples = Vec::with_capacity(20);
        for _ in 0..20 {
            let t0 = Instant::now();
            engine.click_at(cx, cy);
            let _s = renderer.build_scene(&engine.dom, &engine.text, engine.dpr);
            samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(|a, b| a.total_cmp(b));
        let p50 = samples[samples.len() / 2];
        let p95 = samples[(samples.len() * 95) / 100];
        println!("=== Click -> React -> Stylo -> Taffy -> Scene (n=20) ===");
        println!(
            "  p50: {:.3} ms | p95: {:.3} ms | min: {:.3} ms",
            p50, p95, samples[0]
        );
        if engine.style.precompiled_style_count() > 0 || engine.style.aot_cache_hits() > 0 {
            println!(
                "  AOT style hits: {} precompiled, {} total cache hits",
                engine.style.precompiled_style_count(),
                engine.style.aot_cache_hits()
            );
        }
        if let Some(counter) = engine.dom.get_element_by_id("counter-value") {
            println!(
                "  #counter-value after bench: {:?}",
                engine.dom.collect_text(counter)
            );
        }
    }

    Ok(())
}

struct OffscreenGpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: GpuRenderer,
    webgpu: WebGpuBackend,
    adapter_info: String,
}

impl OffscreenGpu {
    fn try_new() -> Option<Self> {
        let (device, queue, adapter_info, webgpu) = create_headless_gpu_full_opt()?;
        let renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        Some(Self {
            device,
            queue,
            renderer,
            webgpu,
            adapter_info,
        })
    }
}

/// Runs headless/offscreen + DevTools TCP server without needing a GUI window.
fn run_offscreen_server(
    args: CliArgs,
    tx: mpsc::Sender<ShellEvent>,
    rx: mpsc::Receiver<ShellEvent>,
    bound_port: u16,
) -> Result<(), String> {
    let mut gpu = OffscreenGpu::try_new();
    let mut core = ShellCore::new(args, Some(bound_port), true);
    if let Some(ref g) = gpu {
        core.gpu_info = Some(g.adapter_info.clone());
        core.webgpu_backend = Some(g.webgpu.clone());
    }

    let _watcher = if let Some(ref dir) = core.args.bundle_dir {
        let _ = std::fs::create_dir_all(dir);
        let watch_tx = tx.clone();
        platform::watch_manifest(dir, move || {
            let _ = watch_tx.send(ShellEvent::ManifestChanged);
        })
    } else {
        None
    };

    if core.args.watch_stdin {
        spawn_stdin_watcher(DevtoolsSink::Channel(tx.clone()));
    }

    let mut offscreen_saved = false;
    let render_offscreen = |core: &mut ShellCore,
                            gpu: &mut Option<OffscreenGpu>,
                            saved: &mut bool| {
        let Some(engine) = core.engine.as_mut() else {
            return;
        };
        let t = Instant::now();
        engine.sync_if_dirty();
        engine.finish_finite_animations();
        engine.pump_for_offscreen();
        engine.finish_pending_fonts_for_offscreen();
        if let Some(g) = gpu.as_mut() {
            sync_webgpu_external_textures(&mut g.renderer, &g.webgpu);
            let scene = g.renderer.build_scene(&engine.dom, &engine.text, engine.dpr);
            let w = engine.width.round().max(1.0) as u32;
            let h = engine.height.round().max(1.0) as u32;
            if !*saved
                && let Some(ref path) = core.args.offscreen
            {
                if let Err(e) = g.renderer.render_offscreen_png(
                    &g.device,
                    &g.queue,
                    &scene,
                    w,
                    h,
                    engine.dpr,
                    path,
                ) {
                    eprintln!("[keel] offscreen png {}: {e}", path.display());
                } else {
                    *saved = true;
                }
                core.stamp_offscreen_rendered();
            } else if g
                .renderer
                .capture_rgba(&g.device, &g.queue, &scene, w, h, engine.dpr)
                .is_ok()
            {
                core.stamp_offscreen_rendered();
            }
        } else {
            core.stamp_offscreen_rendered();
        }
        core.metrics.record_frame(t.elapsed().as_secs_f64() * 1000.0);
    };

    if core.boot_initial()? {
        render_offscreen(&mut core, &mut gpu, &mut offscreen_saved);
    }

    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ShellEvent::ManifestChanged) => {
                if core.load_manifest() {
                    render_offscreen(&mut core, &mut gpu, &mut offscreen_saved);
                }
            }
            Ok(ShellEvent::OffscreenFrame) => {
                render_offscreen(&mut core, &mut gpu, &mut offscreen_saved);
            }
            Ok(ShellEvent::Devtools(req)) => {
                if let Some(g) = gpu.as_mut() {
                    sync_webgpu_external_textures(&mut g.renderer, &g.webgpu);
                }
                let gpu_ref = gpu
                    .as_mut()
                    .map(|g| (&g.device, &g.queue, &mut g.renderer));
                let (response, dirty) = core.handle_devtools(&req, gpu_ref);
                let _ = req.reply.send(response);
                if dirty {
                    render_offscreen(&mut core, &mut gpu, &mut offscreen_saved);
                }
            }
            Ok(ShellEvent::Shutdown) => break,
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(engine) = core.engine.as_mut()
                    && engine.sync_if_dirty()
                {
                    core.drain_engine_logs();
                    render_offscreen(&mut core, &mut gpu, &mut offscreen_saved);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    Ok(())
}

struct EngineThreadConfig {
    window_id: KeelWindowId,
    args: CliArgs,
    devtools_port: Option<u16>,
    offscreen: bool,
    native_host: Option<Arc<dyn NativeHostBridge>>,
    bootstrap_js: Option<String>,
    inline_js: Option<String>,
    initial_dark: bool,
}

/// Spawns an independent Engine Thread (`keel-engine-<id>`) owning `KeelEngine` (V8 + Dom +
/// Stylo + Taffy + Parley) and `SceneBuilder`. Produces immutable `Arc<DisplayList>` frames and
/// wakes the Main/Compositor Thread via `ShellSink` without ever blocking GPU presentation.
fn spawn_engine_thread_with_config(
    cfg: EngineThreadConfig,
    rx: mpsc::Receiver<EngineMsg>,
    sink: ShellSink,
    a11y_active: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let window_id = cfg.window_id;
    std::thread::Builder::new()
        .name(format!("keel-engine-{window_id}"))
        .spawn(move || {
            let mut core = ShellCore::new(cfg.args, cfg.devtools_port, cfg.offscreen);
            core.native_host = cfg.native_host;
            core.bootstrap_js = cfg.bootstrap_js;
            core.inline_js = cfg.inline_js;
            core.dark_mode = cfg.initial_dark;

            let publish_scene = |core: &mut ShellCore| {
                let include_a11y = a11y_active.load(Ordering::Acquire);
                if let Some(frame) = core.build_scene_frame(include_a11y) {
                    let _ = sink.send(ShellEvent::SceneReady { window_id, frame });
                }
            };

            loop {
                let wait = if core
                    .engine
                    .as_ref()
                    .is_some_and(|e| e.js.has_pending_native_jobs())
                {
                    Duration::from_millis(4)
                } else if core
                    .engine
                    .as_ref()
                    .is_some_and(|e| e.style.has_active_animations())
                {
                    Duration::from_millis(16)
                } else {
                    Duration::from_millis(50)
                };
                match rx.recv_timeout(wait) {
                    Ok(EngineMsg::BootInitial) => match core.boot_initial() {
                        Ok(changed) => {
                            if changed {
                                publish_scene(&mut core);
                            }
                        }
                        Err(e) => {
                            eprintln!("[keel][win {window_id}] initial boot error: {e}");
                            let _ = sink.send(ShellEvent::EngineError {
                                window_id,
                                error: e,
                            });
                        }
                    },
                    Ok(EngineMsg::ManifestChanged) => {
                        if core.load_manifest() {
                            publish_scene(&mut core);
                        }
                    }
                    Ok(EngineMsg::Resize { width, height, dpr }) => {
                        core.args.width = width.round().max(1.0) as u32;
                        core.args.height = height.round().max(1.0) as u32;
                        core.args.dpr = dpr;
                        if let Some(engine) = core.engine.as_mut() {
                            engine.resize(width, height, dpr);
                            core.drain_engine_logs();
                            publish_scene(&mut core);
                        }
                    }
                    Ok(EngineMsg::ThemeChanged { dark }) => {
                        core.dark_mode = dark;
                        if let Some(engine) = core.engine.as_mut() {
                            let changed = engine.set_color_scheme(dark);
                            core.drain_engine_logs();
                            if changed {
                                publish_scene(&mut core);
                            }
                        }
                    }
                    Ok(EngineMsg::PointerDown { x, y, button }) => {
                        if let Some(engine) = core.engine.as_mut() {
                            let prev_focus = engine.dom.active_element;
                            let dirty = engine.pointer_down_at(x, y, button);
                            let focus_changed = engine.dom.active_element != prev_focus;
                            core.drain_engine_logs();
                            if dirty || focus_changed {
                                publish_scene(&mut core);
                            }
                        }
                    }
                    Ok(EngineMsg::PointerUp { x, y, button }) => {
                        if let Some(engine) = core.engine.as_mut() {
                            let prev_focus = engine.dom.active_element;
                            let dirty = engine.pointer_up_at(x, y, button);
                            let focus_changed = engine.dom.active_element != prev_focus;
                            core.drain_engine_logs();
                            if dirty || focus_changed {
                                publish_scene(&mut core);
                            }
                        }
                    }
                    Ok(EngineMsg::Key {
                        event_type,
                        key,
                        code,
                        shift,
                        ctrl,
                        alt,
                        meta,
                        repeat,
                    }) => {
                        if let Some(engine) = core.engine.as_mut() {
                            let prev_focus = engine.dom.active_element;
                            let init = KeyEventInit {
                                key: &key,
                                code: &code,
                                shift,
                                ctrl,
                                alt,
                                meta,
                                repeat,
                            };
                            match engine.dispatch_key(event_type, &init) {
                                Ok(dirty) => {
                                    let focus_changed = engine.dom.active_element != prev_focus;
                                    core.drain_engine_logs();
                                    if dirty || focus_changed {
                                        publish_scene(&mut core);
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[keel][win {window_id}] key handler error: {e}");
                                    core.diagnostics.push_js_error("key", &e);
                                    core.drain_engine_logs();
                                }
                            }
                        }
                    }
                    Ok(EngineMsg::ClipboardShortcut(action)) => {
                        if let Some(engine) = core.engine.as_mut() {
                            match engine.dispatch_clipboard_shortcut(&action) {
                                Ok(dirty) => {
                                    core.drain_engine_logs();
                                    if dirty {
                                        publish_scene(&mut core);
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[keel][win {window_id}] clipboard error: {e}");
                                    core.diagnostics.push_js_error("clipboard", &e);
                                    core.drain_engine_logs();
                                }
                            }
                        }
                    }
                    Ok(EngineMsg::FileDrag { kind, paths, x, y }) => {
                        if let Some(engine) = core.engine.as_mut() {
                            match engine.dispatch_file_drag(kind, &paths, x, y) {
                                Ok(dirty) => {
                                    core.drain_engine_logs();
                                    if dirty {
                                        publish_scene(&mut core);
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[keel][win {window_id}] file drag error: {e}");
                                    core.diagnostics.push_js_error("drag", &e);
                                    core.drain_engine_logs();
                                }
                            }
                        }
                    }
                    Ok(EngineMsg::MenuAction(action_id)) => {
                        if let Some(engine) = core.engine.as_mut() {
                            match engine.dispatch_menu_action(&action_id) {
                                Ok(dirty) => {
                                    core.drain_engine_logs();
                                    if dirty {
                                        publish_scene(&mut core);
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[keel][win {window_id}] menu action error: {e}");
                                    core.diagnostics.push_js_error("menu", &e);
                                    core.drain_engine_logs();
                                }
                            }
                        }
                    }
                    Ok(EngineMsg::WindowMessage {
                        source_window_id,
                        payload,
                    }) => {
                        if let Some(engine) = core.engine.as_mut() {
                            match engine.dispatch_window_message(source_window_id, &payload) {
                                Ok(dirty) => {
                                    core.drain_engine_logs();
                                    if dirty {
                                        publish_scene(&mut core);
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[keel][win {window_id}] postMessage error: {e}");
                                    core.diagnostics.push_js_error("window.message", &e);
                                    core.drain_engine_logs();
                                }
                            }
                        }
                    }
                    Ok(EngineMsg::WindowClosed {
                        window_id: closed_id,
                    }) => {
                        if let Some(engine) = core.engine.as_mut() {
                            match engine.notify_window_closed(closed_id) {
                                Ok(dirty) => {
                                    core.drain_engine_logs();
                                    if dirty {
                                        publish_scene(&mut core);
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[keel][win {window_id}] window closed error: {e}");
                                    core.diagnostics.push_js_error("window.closed", &e);
                                    core.drain_engine_logs();
                                }
                            }
                        }
                    }
                    Ok(EngineMsg::Ime(action)) => {
                        if let Some(engine) = core.engine.as_mut() {
                            match engine.dispatch_ime(&action) {
                                Ok(_) => {
                                    core.drain_engine_logs();
                                    publish_scene(&mut core);
                                }
                                Err(e) => {
                                    eprintln!("[keel][win {window_id}] ime error: {e}");
                                    core.diagnostics.push_js_error("ime", &e);
                                    core.drain_engine_logs();
                                }
                            }
                        }
                    }
                    Ok(EngineMsg::ScrollSync(commits)) => {
                        if let Some(engine) = core.engine.as_mut() {
                            let mut js_mutated = false;
                            for (node_id, [left, top]) in commits {
                                let (clamped, _, mutated) =
                                    engine.apply_scroll_offset(node_id, left, top, true);
                                core.last_synced_scroll.insert(node_id, clamped);
                                js_mutated |= mutated;
                            }
                            core.drain_engine_logs();
                            // Compositor GPU layer shader already moved scrolled content at 120-240Hz.
                            // Only rebuild DisplayList when a JS `scroll` listener mutated DOM/layout.
                            if js_mutated {
                                publish_scene(&mut core);
                            } else if a11y_active.load(Ordering::Acquire) {
                                let title = core.window_title();
                                if let Some(engine) = core.engine.as_ref() {
                                    let tree = a11y::build_tree_update(
                                        &engine.dom,
                                        &title,
                                        engine.dpr as f64,
                                    );
                                    let _ = sink.send(ShellEvent::A11yTreeReady { window_id, tree });
                                }
                            }
                        }
                    }
                    Ok(EngineMsg::A11yAction(action)) => {
                        if let Some(engine) = core.engine.as_mut() {
                            let (changed, scroll_ov) = engine.apply_a11y_action(&action);
                            for (nid, off) in scroll_ov {
                                core.last_synced_scroll.insert(nid, off);
                                core.pending_scroll_overrides.retain(|(id, _)| *id != nid);
                                core.pending_scroll_overrides.push((nid, off));
                            }
                            core.drain_engine_logs();
                            if changed {
                                publish_scene(&mut core);
                            }
                        }
                    }
                    Ok(EngineMsg::RequestA11yTree) => {
                        let title = core.window_title();
                        if let Some(engine) = core.engine.as_mut() {
                            engine.sync_if_dirty();
                            let tree = a11y::build_tree_update(
                                &engine.dom,
                                &title,
                                engine.dpr as f64,
                            );
                            let _ = sink.send(ShellEvent::A11yTreeReady { window_id, tree });
                        }
                    }
                    Ok(EngineMsg::Devtools(req)) => {
                        if req.cmd == "screenshot" {
                            let path = req
                                .args
                                .get("path")
                                .and_then(|v| v.as_str())
                                .unwrap_or("screenshot.png")
                                .to_string();
                            if let Some(frame) = core.build_scene_frame(false) {
                                let _ = sink.send(ShellEvent::CaptureScreenshot {
                                    window_id,
                                    display_list: frame.display_list,
                                    atlas_update: frame.atlas_update,
                                    width: frame.width.round().max(1.0) as u32,
                                    height: frame.height.round().max(1.0) as u32,
                                    dpr: frame.dpr,
                                    path,
                                    reply: req.reply,
                                });
                            } else {
                                let _ = req
                                    .reply
                                    .send(json!({ "ok": false, "error": "no app loaded" }));
                            }
                        } else {
                            let (response, dirty) = core.handle_devtools(&req, None);
                            let _ = req.reply.send(response);
                            if dirty {
                                publish_scene(&mut core);
                            }
                        }
                    }
                    Ok(EngineMsg::SetGpuInfo(info)) => {
                        core.gpu_info = Some(info);
                    }
                    Ok(EngineMsg::SetWebGpuBackend(backend)) => {
                        core.webgpu_backend = Some(backend.clone());
                        if let Some(engine) = core.engine.as_mut() {
                            engine.js.set_webgpu_backend(backend);
                        }
                    }
                    Ok(EngineMsg::MarkPresented { frame_ms }) => {
                        core.stamp_presented();
                        core.metrics.record_frame(frame_ms);
                    }
                    Ok(EngineMsg::Shutdown) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(engine) = core.engine.as_mut() {
                            let mut dirty = engine.sync_if_dirty();
                            dirty |= engine.tick_animations();
                            if dirty {
                                core.drain_engine_logs();
                                publish_scene(&mut core);
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("spawn keel-engine thread")
}

#[cfg(test)]
fn spawn_engine_thread(
    args: CliArgs,
    devtools_port: Option<u16>,
    offscreen: bool,
    rx: mpsc::Receiver<EngineMsg>,
    sink: ShellSink,
    a11y_active: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    spawn_engine_thread_with_config(
        EngineThreadConfig {
            window_id: PRIMARY_WINDOW_ID,
            args,
            devtools_port,
            offscreen,
            native_host: None,
            bootstrap_js: None,
            inline_js: None,
            initial_dark: false,
        },
        rx,
        sink,
        a11y_active,
    )
}

fn map_winit_key(logical: &Key, physical: &PhysicalKey) -> (String, String) {
    let key = match logical {
        Key::Named(NamedKey::Enter) => "Enter".to_string(),
        Key::Named(NamedKey::Escape) => "Escape".to_string(),
        Key::Named(NamedKey::Tab) => "Tab".to_string(),
        Key::Named(NamedKey::Space) => " ".to_string(),
        Key::Named(NamedKey::Backspace) => "Backspace".to_string(),
        Key::Named(NamedKey::Delete) => "Delete".to_string(),
        Key::Named(NamedKey::ArrowUp) => "ArrowUp".to_string(),
        Key::Named(NamedKey::ArrowDown) => "ArrowDown".to_string(),
        Key::Named(NamedKey::ArrowLeft) => "ArrowLeft".to_string(),
        Key::Named(NamedKey::ArrowRight) => "ArrowRight".to_string(),
        Key::Named(NamedKey::Home) => "Home".to_string(),
        Key::Named(NamedKey::End) => "End".to_string(),
        Key::Named(NamedKey::PageUp) => "PageUp".to_string(),
        Key::Named(NamedKey::PageDown) => "PageDown".to_string(),
        Key::Character(s) => s.to_string(),
        _ => String::new(),
    };
    let code = match physical {
        PhysicalKey::Code(c) => format!("{c:?}"),
        PhysicalKey::Unidentified(_) => key.clone(),
    };
    (key, code)
}

fn is_clipboard_shortcut_key(key: &str, ctrl: bool, alt: bool, meta: bool) -> bool {
    if alt {
        return false;
    }
    #[cfg(target_os = "macos")]
    let primary_mod = {
        let _ = ctrl;
        meta
    };
    #[cfg(not(target_os = "macos"))]
    let primary_mod = {
        let _ = meta;
        ctrl
    };
    if !primary_mod {
        return false;
    }
    matches!(
        key.to_ascii_lowercase().as_str(),
        "a" | "c" | "v" | "x"
    )
}

struct PrimaryEngineSeed {
    engine_tx: mpsc::Sender<EngineMsg>,
    a11y_active: Arc<AtomicBool>,
    engine_handle: Option<std::thread::JoinHandle<()>>,
}

/// Multi-window Main/Compositor Thread `winit` application.
/// Shares a single `SharedGpuContext` (`Instance`/`Adapter`/`Device`/`Queue`) across all windows.
/// Each `WindowSlot` owns its `Window`, `wgpu::Surface`, `GpuRenderer`, `CompositorState`,
/// `ImeState`, `accesskit_winit::Adapter`, drag state, and decoupled Engine Thread.
struct WindowedApp {
    base_args: CliArgs,
    devtools_port: Option<u16>,
    proxy: EventLoopProxy<ShellEvent>,
    clipboard: Arc<dyn ClipboardBackend>,
    native_menu: Option<muda::Menu>,
    gpu: Option<SharedGpuContext>,
    slots: HashMap<WindowId, WindowSlot>,
    keel_to_winit: HashMap<KeelWindowId, WindowId>,
    focused_window: Option<KeelWindowId>,
    next_window_id: KeelWindowId,
    primary_seed: Option<PrimaryEngineSeed>,
    last_menu_clipboard_at: Option<Instant>,
}

impl WindowedApp {
    fn default_title(&self) -> String {
        self.base_args
            .title
            .clone()
            .unwrap_or_else(|| "Keel Native Web Engine".to_string())
    }

    fn resolved_dpr(&self, window: &Window) -> f32 {
        if self.base_args.dpr_set {
            self.base_args.dpr
        } else {
            window.scale_factor() as f32
        }
    }

    fn focused_keel_id(&self) -> Option<KeelWindowId> {
        if let Some(id) = self.focused_window
            && self.keel_to_winit.contains_key(&id)
        {
            return Some(id);
        }
        if self.keel_to_winit.contains_key(&PRIMARY_WINDOW_ID) {
            return Some(PRIMARY_WINDOW_ID);
        }
        self.keel_to_winit.keys().copied().min()
    }

    fn slot_by_keel_id(&self, keel_id: KeelWindowId) -> Option<&WindowSlot> {
        let wid = self.keel_to_winit.get(&keel_id)?;
        self.slots.get(wid)
    }

    fn slot_by_keel_id_mut(&mut self, keel_id: KeelWindowId) -> Option<&mut WindowSlot> {
        let wid = *self.keel_to_winit.get(&keel_id)?;
        self.slots.get_mut(&wid)
    }

    fn install_menu_specs(&mut self, specs: &[keel_js::MenuItemSpec]) {
        match build_muda_menu(specs) {
            Ok(menu) => {
                install_native_menu(&menu);
                self.native_menu = Some(menu);
            }
            Err(e) => {
                eprintln!("[keel] failed to build native menu bar: {e}");
            }
        }
    }

    fn spawn_secondary_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        opener_id: Option<KeelWindowId>,
        req: OpenWindowRequest,
    ) -> Result<KeelWindowId, String> {
        let Some(gpu) = self.gpu.as_ref() else {
            return Err("shared GPU context not initialized".to_string());
        };
        let default_title = self.default_title();
        let attrs = build_secondary_window_attributes(&req, &default_title);
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .map_err(|e| format!("create secondary window failed: {e}"))?,
        );
        let a11y_adapter =
            accesskit_winit::Adapter::with_event_loop_proxy(event_loop, &window, self.proxy.clone());
        window.set_visible(true);

        let (surface, config, renderer) = gpu.create_surface_for_window(Arc::clone(&window))?;
        let dpr = self.resolved_dpr(&window);
        let phys = window.inner_size();
        let logical_w = (phys.width as f32 / dpr).max(1.0);
        let logical_h = (phys.height as f32 / dpr).max(1.0);
        let initial_dark = matches!(window.theme(), Some(Theme::Dark));

        let keel_id = self.next_window_id;
        self.next_window_id = self.next_window_id.saturating_add(1);

        let mut child_args = self.base_args.clone();
        child_args.width = logical_w.round().max(1.0) as u32;
        child_args.height = logical_h.round().max(1.0) as u32;
        child_args.dpr = dpr;
        let title = if req.title.trim().is_empty() {
            if req.name.trim().is_empty() {
                default_title.clone()
            } else {
                req.name.clone()
            }
        } else {
            req.title.clone()
        };
        child_args.title = Some(title.clone());

        let mut inline_js = None;
        let trimmed_url = req.url.trim();
        let url_path = PathBuf::from(trimmed_url);
        if !trimmed_url.is_empty() && url_path.is_file() && trimmed_url.ends_with(".js") {
            child_args.bundle_dir = None;
            child_args.bundle_js = Some(url_path.clone());
            let sibling_css = url_path.with_extension("css");
            child_args.bundle_css = sibling_css.is_file().then_some(sibling_css);
        } else if trimmed_url.eq_ignore_ascii_case("about:blank")
            || (child_args.bundle_dir.is_none() && child_args.bundle_js.is_none())
        {
            child_args.bundle_dir = None;
            child_args.bundle_js = None;
            inline_js = Some(build_blank_secondary_js(&title, trimmed_url));
        }

        let bootstrap_js = Some(build_window_bootstrap_js(keel_id, opener_id, Some(&req)));
        let native_host: Arc<dyn NativeHostBridge> = Arc::new(ShellNativeHostBridge::new(
            keel_id,
            Arc::clone(&self.clipboard),
            ShellSink::EventLoop(self.proxy.clone()),
        ));

        let (engine_tx, engine_rx) = mpsc::channel::<EngineMsg>();
        let a11y_active = Arc::new(AtomicBool::new(false));
        let engine_handle = spawn_engine_thread_with_config(
            EngineThreadConfig {
                window_id: keel_id,
                args: child_args,
                devtools_port: self.devtools_port,
                offscreen: false,
                native_host: Some(native_host),
                bootstrap_js,
                inline_js,
                initial_dark,
            },
            engine_rx,
            ShellSink::EventLoop(self.proxy.clone()),
            Arc::clone(&a11y_active),
        );

        let _ = engine_tx.send(EngineMsg::SetGpuInfo(gpu.adapter_info.clone()));
        let _ = engine_tx.send(EngineMsg::SetWebGpuBackend(gpu.webgpu.clone()));
        let _ = engine_tx.send(EngineMsg::Resize {
            width: logical_w,
            height: logical_h,
            dpr,
        });
        let _ = engine_tx.send(EngineMsg::ThemeChanged { dark: initial_dark });
        let _ = engine_tx.send(EngineMsg::BootInitial);

        let winit_id = window.id();
        let slot = WindowSlot {
            keel_id,
            opener_id,
            is_primary: false,
            is_popover: req.is_popover,
            window,
            surface,
            config,
            renderer,
            last_ext_tex_gen: 0,
            compositor: CompositorState::new(logical_w, logical_h, dpr),
            ime: ImeState::new(),
            a11y_active,
            a11y_adapter,
            latest_a11y_tree: None,
            cursor: (0.0, 0.0),
            modifiers: Modifiers::default(),
            hovered_files: Vec::new(),
            engine_tx,
            engine_handle: Some(engine_handle),
        };
        self.slots.insert(winit_id, slot);
        self.keel_to_winit.insert(keel_id, winit_id);
        self.focused_window = Some(keel_id);
        Ok(keel_id)
    }

    fn close_window_by_keel_id(&mut self, event_loop: &ActiveEventLoop, keel_id: KeelWindowId) {
        let Some(winit_id) = self.keel_to_winit.remove(&keel_id) else {
            return;
        };
        let Some(mut slot) = self.slots.remove(&winit_id) else {
            return;
        };
        let opener_id = slot.opener_id;
        slot.shutdown_engine();
        drop(slot);

        if let Some(oid) = opener_id
            && let Some(opener) = self.slot_by_keel_id(oid)
        {
            let _ = opener
                .engine_tx
                .send(EngineMsg::WindowClosed { window_id: keel_id });
        }

        if self.focused_window == Some(keel_id) {
            self.focused_window = opener_id
                .filter(|oid| self.keel_to_winit.contains_key(oid))
                .or_else(|| {
                    if self.keel_to_winit.contains_key(&PRIMARY_WINDOW_ID) {
                        Some(PRIMARY_WINDOW_ID)
                    } else {
                        self.keel_to_winit.keys().copied().min()
                    }
                });
        }

        if self.slots.is_empty() {
            event_loop.exit();
        }
    }

    fn shutdown_all_windows(&mut self) {
        let ids: Vec<KeelWindowId> = self.keel_to_winit.keys().copied().collect();
        for keel_id in ids {
            if let Some(wid) = self.keel_to_winit.remove(&keel_id)
                && let Some(mut slot) = self.slots.remove(&wid)
            {
                slot.shutdown_engine();
            }
        }
        if let Some(mut seed) = self.primary_seed.take() {
            let _ = seed.engine_tx.send(EngineMsg::Shutdown);
            if let Some(h) = seed.engine_handle.take() {
                let _ = h.join();
            }
        }
    }
}

impl ApplicationHandler<ShellEvent> for WindowedApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if !self.slots.is_empty() {
            return;
        }
        let Some(seed) = self.primary_seed.take() else {
            return;
        };

        // Mandatory AccessKit + winit 0.30 init order:
        // 1. Create window with `.with_visible(false)`
        // 2. Attach `accesskit_winit::Adapter::with_event_loop_proxy`
        // 3. Call `window.set_visible(true)`
        let title = self.default_title();
        let attrs = Window::default_attributes()
            .with_title(title.clone())
            .with_inner_size(LogicalSize::new(self.base_args.width, self.base_args.height))
            .with_visible(false);
        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
        let a11y_adapter = accesskit_winit::Adapter::with_event_loop_proxy(
            event_loop,
            &window,
            self.proxy.clone(),
        );
        window.set_visible(true);

        // Install standard macOS/desktop native menu bar (Main Thread, windowed mode only).
        let default_specs = default_menu_specs(&title);
        self.install_menu_specs(&default_specs);

        let dpr = self.resolved_dpr(&window);
        let phys = window.inner_size();
        let logical_w = (phys.width as f32 / dpr).max(1.0);
        let logical_h = (phys.height as f32 / dpr).max(1.0);
        let initial_dark = matches!(window.theme(), Some(Theme::Dark));

        let (gpu, surface, config, renderer) =
            SharedGpuContext::init_with_window(Arc::clone(&window));
        let _ = seed
            .engine_tx
            .send(EngineMsg::SetGpuInfo(gpu.adapter_info.clone()));
        let _ = seed
            .engine_tx
            .send(EngineMsg::SetWebGpuBackend(gpu.webgpu.clone()));
        let _ = seed.engine_tx.send(EngineMsg::Resize {
            width: logical_w,
            height: logical_h,
            dpr,
        });
        let _ = seed
            .engine_tx
            .send(EngineMsg::ThemeChanged { dark: initial_dark });
        let _ = seed.engine_tx.send(EngineMsg::BootInitial);

        let winit_id = window.id();
        let slot = WindowSlot {
            keel_id: PRIMARY_WINDOW_ID,
            opener_id: None,
            is_primary: true,
            is_popover: false,
            window,
            surface,
            config,
            renderer,
            last_ext_tex_gen: 0,
            compositor: CompositorState::new(logical_w, logical_h, dpr),
            ime: ImeState::new(),
            a11y_active: seed.a11y_active,
            a11y_adapter,
            latest_a11y_tree: None,
            cursor: (0.0, 0.0),
            modifiers: Modifiers::default(),
            hovered_files: Vec::new(),
            engine_tx: seed.engine_tx,
            engine_handle: seed.engine_handle,
        };
        self.gpu = Some(gpu);
        self.slots.insert(winit_id, slot);
        self.keel_to_winit.insert(PRIMARY_WINDOW_ID, winit_id);
        self.focused_window = Some(PRIMARY_WINDOW_ID);
        event_loop.set_control_flow(ControlFlow::Wait);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: ShellEvent) {
        match event {
            ShellEvent::ManifestChanged => {
                for slot in self.slots.values() {
                    let _ = slot.engine_tx.send(EngineMsg::ManifestChanged);
                }
            }
            ShellEvent::Devtools(req) => {
                let target_id = req
                    .args
                    .get("windowId")
                    .and_then(|v| v.as_u64())
                    .or_else(|| self.focused_keel_id())
                    .unwrap_or(PRIMARY_WINDOW_ID);
                if let Some(slot) = self.slot_by_keel_id(target_id) {
                    let _ = slot.engine_tx.send(EngineMsg::Devtools(req));
                } else {
                    let _ = req
                        .reply
                        .send(json!({ "ok": false, "error": "target window not found" }));
                }
            }
            ShellEvent::AccessKit(ev) => {
                if let Some(slot) = self.slots.get_mut(&ev.window_id) {
                    match ev.window_event {
                        accesskit_winit::WindowEvent::InitialTreeRequested => {
                            slot.a11y_active.store(true, Ordering::Release);
                            if let Some(tree) = slot.latest_a11y_tree.clone() {
                                slot.a11y_adapter.update_if_active(|| tree);
                            }
                            let _ = slot.engine_tx.send(EngineMsg::RequestA11yTree);
                        }
                        accesskit_winit::WindowEvent::ActionRequested(req) => {
                            if let Some(action) = a11y::translate_action_request(&req) {
                                let _ = slot.engine_tx.send(EngineMsg::A11yAction(action));
                            }
                        }
                        accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                            slot.a11y_active.store(false, Ordering::Release);
                        }
                    }
                }
            }
            ShellEvent::SceneReady { window_id, frame } => {
                let Some(winit_id) = self.keel_to_winit.get(&window_id).copied() else {
                    return;
                };
                if let Some(slot) = self.slots.get_mut(&winit_id) {
                    if let (Some(gpu), Some(upd)) = (&self.gpu, &frame.atlas_update) {
                        slot.renderer
                            .apply_atlas_update(&gpu.device, &gpu.queue, upd);
                    }
                    slot.compositor.apply_scene_frame(&frame);
                    slot.ime
                        .sync_window(&slot.window, frame.ime_allowed, frame.ime_metrics);
                    if let Some(tree) = frame.a11y_tree {
                        slot.latest_a11y_tree = Some(tree.clone());
                        slot.a11y_adapter.update_if_active(|| tree);
                    }
                    slot.window.request_redraw();
                }
            }
            ShellEvent::A11yTreeReady { window_id, tree } => {
                if let Some(slot) = self.slot_by_keel_id_mut(window_id) {
                    slot.latest_a11y_tree = Some(tree.clone());
                    slot.a11y_adapter.update_if_active(|| tree);
                }
            }
            ShellEvent::CaptureScreenshot {
                window_id,
                display_list,
                atlas_update,
                width,
                height,
                dpr,
                path,
                reply,
            } => {
                let resp = if let (Some(gpu), Some(wid)) =
                    (&self.gpu, self.keel_to_winit.get(&window_id).copied())
                    && let Some(slot) = self.slots.get_mut(&wid)
                {
                    if let Some(ref upd) = atlas_update {
                        slot.renderer
                            .apply_atlas_update(&gpu.device, &gpu.queue, upd);
                    }
                    slot.sync_external_textures(&gpu.webgpu);
                    if !slot.compositor.active_layers.is_empty()
                        && slot.compositor.active_layers.len() == display_list.layers.len()
                    {
                        slot.renderer
                            .update_layers(&gpu.queue, &slot.compositor.active_layers);
                    }
                    match slot.renderer.render_offscreen_png_with_dims(
                        &gpu.device,
                        &gpu.queue,
                        &display_list,
                        width,
                        height,
                        dpr,
                        Path::new(&path),
                    ) {
                        Ok((pw, ph)) => json!({
                            "ok": true,
                            "path": path,
                            "width": pw,
                            "height": ph,
                            "scale": dpr,
                        }),
                        Err(e) => json!({ "ok": false, "error": e }),
                    }
                } else {
                    json!({ "ok": false, "error": "no GPU available" })
                };
                let _ = reply.send(resp);
            }
            ShellEvent::OpenFileDialog { opts, reply, .. } => {
                let paths = run_rfd_open_dialog(&opts);
                let _ = reply.send(paths);
            }
            ShellEvent::SaveFileDialog { opts, reply, .. } => {
                let path = run_rfd_save_dialog(&opts);
                let _ = reply.send(path);
            }
            ShellEvent::SetNativeMenu { items, .. } => {
                let merged = merge_custom_menu_specs(&self.default_title(), items);
                self.install_menu_specs(&merged);
            }
            ShellEvent::MenuEvent(id) => match id.as_str() {
                MENU_ID_APP_QUIT => {
                    self.shutdown_all_windows();
                    event_loop.exit();
                }
                MENU_ID_FILE_NEW_WINDOW => {
                    let req = OpenWindowRequest {
                        title: self.default_title(),
                        width: self.base_args.width as f32,
                        height: self.base_args.height as f32,
                        ..Default::default()
                    };
                    let opener = self.focused_keel_id();
                    if let Err(e) = self.spawn_secondary_window(event_loop, opener, req) {
                        eprintln!("[keel] new window failed: {e}");
                    }
                }
                MENU_ID_FILE_CLOSE_WINDOW => {
                    if let Some(focused) = self.focused_keel_id() {
                        self.close_window_by_keel_id(event_loop, focused);
                    }
                }
                MENU_ID_WINDOW_MINIMIZE => {
                    if let Some(focused) = self.focused_keel_id()
                        && let Some(slot) = self.slot_by_keel_id(focused)
                    {
                        slot.window.set_minimized(true);
                    }
                }
                _ => {
                    if clipboard_action_for_menu_id(&id).is_some() {
                        self.last_menu_clipboard_at = Some(Instant::now());
                    }
                    if let Some(focused) = self.focused_keel_id()
                        && let Some(slot) = self.slot_by_keel_id(focused)
                    {
                        let _ = slot.engine_tx.send(EngineMsg::MenuAction(id));
                    }
                }
            },
            ShellEvent::OpenWindow {
                opener_window_id,
                req,
                reply,
            } => {
                let res = self.spawn_secondary_window(event_loop, Some(opener_window_id), req);
                let _ = reply.send(res);
            }
            ShellEvent::CloseWindow { window_id } => {
                self.close_window_by_keel_id(event_loop, window_id);
            }
            ShellEvent::FocusWindow { window_id } => {
                if let Some(slot) = self.slot_by_keel_id(window_id) {
                    slot.window.focus_window();
                    self.focused_window = Some(window_id);
                }
            }
            ShellEvent::PostWindowMessage {
                source_window_id,
                target_window_id,
                payload,
            } => {
                if let Some(slot) = self.slot_by_keel_id(target_window_id) {
                    let _ = slot.engine_tx.send(EngineMsg::WindowMessage {
                        source_window_id,
                        payload,
                    });
                }
            }
            ShellEvent::EngineError { window_id, error } => {
                eprintln!("[keel][win {window_id}] engine error: {error}");
            }
            ShellEvent::OffscreenFrame | ShellEvent::Shutdown => {}
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(keel_id) = self.slots.get(&id).map(|s| s.keel_id) else {
            return;
        };

        // Mandatory AccessKit hook before handling any window event.
        if let Some(slot) = self.slots.get_mut(&id) {
            slot.a11y_adapter.process_event(&slot.window, &event);
        }

        match event {
            WindowEvent::CloseRequested => {
                self.close_window_by_keel_id(event_loop, keel_id);
            }
            WindowEvent::Focused(focused) => {
                if focused {
                    self.focused_window = Some(keel_id);
                }
            }
            WindowEvent::ThemeChanged(theme) => {
                let dark = matches!(theme, Theme::Dark);
                if let Some(slot) = self.slots.get(&id) {
                    let _ = slot.engine_tx.send(EngineMsg::ThemeChanged { dark });
                }
            }
            WindowEvent::HoveredFile(path) => {
                if let Some(slot) = self.slots.get_mut(&id) {
                    let p = path.to_string_lossy().into_owned();
                    let was_empty = slot.hovered_files.is_empty();
                    if !slot.hovered_files.contains(&p) {
                        slot.hovered_files.push(p);
                    }
                    let kind = if was_empty {
                        DragEventKind::Enter
                    } else {
                        DragEventKind::Over
                    };
                    let _ = slot.engine_tx.send(EngineMsg::FileDrag {
                        kind,
                        paths: slot.hovered_files.clone(),
                        x: slot.cursor.0,
                        y: slot.cursor.1,
                    });
                }
            }
            WindowEvent::HoveredFileCancelled => {
                if let Some(slot) = self.slots.get_mut(&id) {
                    let paths = std::mem::take(&mut slot.hovered_files);
                    let _ = slot.engine_tx.send(EngineMsg::FileDrag {
                        kind: DragEventKind::Leave,
                        paths,
                        x: slot.cursor.0,
                        y: slot.cursor.1,
                    });
                }
            }
            WindowEvent::DroppedFile(path) => {
                if let Some(slot) = self.slots.get_mut(&id) {
                    let p = path.to_string_lossy().into_owned();
                    slot.hovered_files.retain(|item| item != &p);
                    let _ = slot.engine_tx.send(EngineMsg::FileDrag {
                        kind: DragEventKind::Drop,
                        paths: vec![p],
                        x: slot.cursor.0,
                        y: slot.cursor.1,
                    });
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                if let Some(slot) = self.slots.get_mut(&id) {
                    slot.modifiers = mods;
                }
            }
            WindowEvent::Resized(size) => {
                let dpr_set = self.base_args.dpr_set;
                let init_dpr = self.base_args.dpr;
                if let (Some(gpu), Some(slot)) = (&self.gpu, self.slots.get_mut(&id)) {
                    slot.config.width = size.width.max(1);
                    slot.config.height = size.height.max(1);
                    slot.surface.configure(&gpu.device, &slot.config);
                    let dpr = if dpr_set {
                        init_dpr
                    } else {
                        slot.window.scale_factor() as f32
                    };
                    let width = (size.width as f32 / dpr).max(1.0);
                    let height = (size.height as f32 / dpr).max(1.0);
                    slot.compositor.viewport_w = width;
                    slot.compositor.viewport_h = height;
                    slot.compositor.dpr = dpr;
                    let _ = slot
                        .engine_tx
                        .send(EngineMsg::Resize { width, height, dpr });
                    slot.window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let dpr_set = self.base_args.dpr_set;
                let init_dpr = self.base_args.dpr;
                if let Some(slot) = self.slots.get_mut(&id) {
                    let dpr = if dpr_set {
                        init_dpr
                    } else {
                        slot.window.scale_factor() as f32
                    };
                    slot.cursor = (position.x as f32 / dpr, position.y as f32 / dpr);
                    if !slot.hovered_files.is_empty() {
                        let _ = slot.engine_tx.send(EngineMsg::FileDrag {
                            kind: DragEventKind::Over,
                            paths: slot.hovered_files.clone(),
                            x: slot.cursor.0,
                            y: slot.cursor.1,
                        });
                    }
                }
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                // Instant 120-240Hz compositor-thread scroll: never touches V8 or blocks on Engine!
                if let Some(slot) = self.slots.get_mut(&id) {
                    let (dirty, commits) =
                        slot.compositor
                            .handle_mouse_wheel(slot.cursor, delta, phase);
                    if !commits.is_empty() {
                        let _ = slot.engine_tx.send(EngineMsg::ScrollSync(commits));
                    }
                    if dirty {
                        slot.window.request_redraw();
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(slot) = self.slots.get(&id) {
                    let btn = match button {
                        MouseButton::Left => 0,
                        MouseButton::Middle => 1,
                        MouseButton::Right => 2,
                        _ => 0,
                    };
                    let msg = match state {
                        ElementState::Pressed => EngineMsg::PointerDown {
                            x: slot.cursor.0,
                            y: slot.cursor.1,
                            button: btn,
                        },
                        ElementState::Released => EngineMsg::PointerUp {
                            x: slot.cursor.0,
                            y: slot.cursor.1,
                            button: btn,
                        },
                    };
                    let _ = slot.engine_tx.send(msg);
                }
            }
            WindowEvent::Ime(ime_ev) => {
                if let Some(slot) = self.slots.get_mut(&id)
                    && let Some(action) = slot.ime.translate_winit_ime(ime_ev)
                {
                    let _ = slot.engine_tx.send(EngineMsg::Ime(action));
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let recently_dispatched_menu_clip = self
                    .last_menu_clipboard_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(50));
                if let Some(slot) = self.slots.get(&id) {
                    // While an OS IME composition is active (e.g. Korean Hangul), do not duplicate
                    // raw character keys into DOM text controls.
                    if slot.ime.is_composing() {
                        return;
                    }
                    let (key, code) = map_winit_key(&event.logical_key, &event.physical_key);
                    if !key.is_empty() {
                        let event_type = match event.state {
                            ElementState::Pressed => "keydown",
                            ElementState::Released => "keyup",
                        };
                        let state = slot.modifiers.state();
                        let ctrl = state.control_key();
                        let alt = state.alt_key();
                        let meta = state.super_key();
                        // Guard against double-firing clipboard shortcuts when native menu bar
                        // already handled the same accelerator moments earlier.
                        if event_type == "keydown"
                            && recently_dispatched_menu_clip
                            && is_clipboard_shortcut_key(&key, ctrl, alt, meta)
                        {
                            return;
                        }
                        let _ = slot.engine_tx.send(EngineMsg::Key {
                            event_type,
                            key,
                            code,
                            shift: state.shift_key(),
                            ctrl,
                            alt,
                            meta,
                            repeat: event.repeat,
                        });
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                let t = Instant::now();
                if let (Some(gpu), Some(slot)) = (&self.gpu, self.slots.get_mut(&id)) {
                    let (_, commits) = slot.compositor.step_animations();
                    if !commits.is_empty() {
                        let _ = slot.engine_tx.send(EngineMsg::ScrollSync(commits));
                    }
                    slot.sync_external_textures(&gpu.webgpu);
                    if let Some(scene) = &slot.compositor.latest_scene {
                        let frame = match slot.surface.get_current_texture() {
                            wgpu::CurrentSurfaceTexture::Success(tex)
                            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
                            wgpu::CurrentSurfaceTexture::Outdated
                            | wgpu::CurrentSurfaceTexture::Lost => {
                                slot.surface.configure(&gpu.device, &slot.config);
                                return;
                            }
                            _ => return,
                        };
                        let view = frame
                            .texture
                            .create_view(&wgpu::TextureViewDescriptor::default());
                        if !slot.compositor.active_layers.is_empty() {
                            slot.renderer
                                .update_layers(&gpu.queue, &slot.compositor.active_layers);
                        }
                        slot.renderer.render_to_view(
                            &gpu.device,
                            &gpu.queue,
                            &view,
                            scene,
                            slot.compositor.viewport_w,
                            slot.compositor.viewport_h,
                        );
                        gpu.queue.present(frame);
                        slot.compositor.layers_dirty = false;
                        slot.compositor.has_pending_present = false;
                        let frame_ms = t.elapsed().as_secs_f64() * 1000.0;
                        let _ = slot.engine_tx.send(EngineMsg::MarkPresented { frame_ms });
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let mut any_animating = false;
        for slot in self.slots.values() {
            if slot.compositor.is_animating() {
                slot.window.request_redraw();
                any_animating = true;
            }
        }
        if any_animating {
            // High-rate compositor pacing (up to 240Hz) only while scroll inertia / transitions run.
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(4),
            ));
        } else {
            // 0% idle CPU/GPU when no animations are active.
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

fn vec_percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn print_bench_metric(label: &str, samples: &mut [f64]) {
    samples.sort_by(f64::total_cmp);
    println!(
        "  {label:<20}: p50={:.3} ms | p95={:.3} ms | p99={:.3} ms | min={:.3} ms",
        vec_percentile(samples, 0.50),
        vec_percentile(samples, 0.95),
        vec_percentile(samples, 0.99),
        samples.first().copied().unwrap_or(0.0),
    );
}

struct PresentBenchStats {
    mode: String,
    adapter_info: String,
    present_mode: String,
    quads: usize,
    glyphs: usize,
    layers: usize,
    get_tex_ms: Vec<f64>,
    update_layers_ms: Vec<f64>,
    render_ms: Vec<f64>,
    present_ms: Vec<f64>,
    total_ms: Vec<f64>,
    frame_delta_ms: Vec<f64>,
}

impl PresentBenchStats {
    fn print(&mut self, target_frames: usize) {
        println!("=== Keel Compositor-Only Present Benchmark (n={target_frames}) ===");
        println!("  Mode                : {}", self.mode);
        println!("  GPU                 : {}", self.adapter_info);
        println!("  PresentMode         : {}", self.present_mode);
        println!(
            "  Static Scene        : {} quads, {} glyphs, {} layers (0 V8/Stylo/Taffy calls per frame)",
            self.quads, self.glyphs, self.layers
        );
        print_bench_metric("get_current_texture", &mut self.get_tex_ms);
        print_bench_metric("update_layers", &mut self.update_layers_ms);
        print_bench_metric("render_to_view", &mut self.render_ms);
        print_bench_metric("queue.present", &mut self.present_ms);
        print_bench_metric("total frame", &mut self.total_ms);
        if !self.frame_delta_ms.is_empty() {
            print_bench_metric("frame-to-frame dt", &mut self.frame_delta_ms);
            let p50_dt = vec_percentile(&self.frame_delta_ms, 0.50);
            if p50_dt > 0.0 {
                println!("  Effective cadence   : {:.1} Hz (p50 dt={:.2} ms)", 1000.0 / p50_dt, p50_dt);
            }
        }
    }
}

struct BenchPresentApp {
    scene: DisplayList,
    atlas_update: Option<AtlasUpdate>,
    layers: Vec<CompositorLayer>,
    scroll_layer_idx: usize,
    width: u32,
    height: u32,
    logical_w: f32,
    logical_h: f32,
    target_frames: usize,
    warmup_frames: usize,
    frame_idx: usize,
    last_present: Option<Instant>,
    started_at: Instant,
    surface_failures: usize,
    fallback_reason: Option<String>,
    window: Option<Arc<Window>>,
    surface: Option<wgpu::Surface<'static>>,
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    config: Option<wgpu::SurfaceConfiguration>,
    renderer: Option<GpuRenderer>,
    stats: PresentBenchStats,
}

impl ApplicationHandler for BenchPresentApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("Keel --bench-present")
            .with_inner_size(LogicalSize::new(self.width, self.height))
            .with_visible(true);
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.fallback_reason = Some(format!("window creation failed: {e}"));
                event_loop.exit();
                return;
            }
        };
        let phys = window.inner_size();
        let instance = wgpu::Instance::default();
        let surface = match instance.create_surface(Arc::clone(&window)) {
            Ok(s) => s,
            Err(e) => {
                self.fallback_reason = Some(format!("surface creation failed: {e}"));
                event_loop.exit();
                return;
            }
        };
        let Some(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                ..Default::default()
            }))
            .ok()
        else {
            self.fallback_reason = Some("no compatible GPU adapter".into());
            event_loop.exit();
            return;
        };
        let info = adapter.get_info();
        self.stats.adapter_info = format!("{} ({:?})", info.name, info.backend);
        let Ok((device, queue)) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        else {
            self.fallback_reason = Some("GPU device request failed".into());
            event_loop.exit();
            return;
        };
        let Some(mut config) =
            surface.get_default_config(&adapter, phys.width.max(1), phys.height.max(1))
        else {
            self.fallback_reason = Some("no default surface config".into());
            event_loop.exit();
            return;
        };
        let caps = surface.get_capabilities(&adapter);
        if let Some(f) = caps.formats.iter().copied().find(|f| !f.is_srgb()) {
            config.format = f;
        }
        config.desired_maximum_frame_latency = 1;
        self.stats.present_mode = format!("{:?}", config.present_mode);
        let format = config.format;
        surface.configure(&device, &config);

        let mut renderer = GpuRenderer::new(&device, format);
        if let Some(ref upd) = self.atlas_update {
            renderer.apply_atlas_update(&device, &queue, upd);
        }

        self.window = Some(window);
        self.surface = Some(surface);
        self.device = Some(device);
        self.queue = Some(queue);
        self.config = Some(config);
        self.renderer = Some(renderer);
        self.started_at = Instant::now();
        if let Some(win) = &self.window {
            win.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(4),
        ));
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let (Some(surface), Some(device), Some(config)) =
                    (&self.surface, &self.device, &mut self.config)
                {
                    config.width = size.width.max(1);
                    config.height = size.height.max(1);
                    surface.configure(device, config);
                }
            }
            WindowEvent::RedrawRequested => {
                let (Some(surface), Some(device), Some(queue), Some(config), Some(renderer)) = (
                    &self.surface,
                    &self.device,
                    &self.queue,
                    &self.config,
                    &mut self.renderer,
                ) else {
                    return;
                };

                // Drive compositor-only scroll/layer motion without touching V8/Stylo/Taffy.
                let step = (self.frame_idx as f32) * 3.5;
                if let Some(layer) = self.layers.get_mut(self.scroll_layer_idx) {
                    if layer.max_scroll[1] > 1.0 {
                        layer.scroll_offset[1] = step % layer.max_scroll[1];
                    } else {
                        layer.translate[1] = -((step % 120.0) - 60.0);
                    }
                }

                let t_total = Instant::now();

                let t_tex = Instant::now();
                let frame = match surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(tex)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
                    wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                        surface.configure(device, config);
                        self.surface_failures += 1;
                        if self.surface_failures >= 5 {
                            self.fallback_reason =
                                Some("surface repeatedly outdated/lost".into());
                            event_loop.exit();
                        }
                        return;
                    }
                    other => {
                        self.surface_failures += 1;
                        if self.surface_failures >= 3 {
                            self.fallback_reason =
                                Some(format!("surface unavailable ({other:?})"));
                            event_loop.exit();
                        }
                        return;
                    }
                };
                let tex_ms = t_tex.elapsed().as_secs_f64() * 1000.0;

                let view = frame
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default());

                let t_layers = Instant::now();
                renderer.update_layers(queue, &self.layers);
                let layers_ms = t_layers.elapsed().as_secs_f64() * 1000.0;

                let t_render = Instant::now();
                renderer.render_to_view(
                    device,
                    queue,
                    &view,
                    &self.scene,
                    self.logical_w,
                    self.logical_h,
                );
                let render_ms = t_render.elapsed().as_secs_f64() * 1000.0;

                let t_present = Instant::now();
                queue.present(frame);
                let present_ms = t_present.elapsed().as_secs_f64() * 1000.0;

                let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
                let now = Instant::now();

                if self.frame_idx >= self.warmup_frames {
                    if let Some(prev) = self.last_present {
                        self.stats
                            .frame_delta_ms
                            .push(now.duration_since(prev).as_secs_f64() * 1000.0);
                    }
                    self.stats.get_tex_ms.push(tex_ms);
                    self.stats.update_layers_ms.push(layers_ms);
                    self.stats.render_ms.push(render_ms);
                    self.stats.present_ms.push(present_ms);
                    self.stats.total_ms.push(total_ms);
                }
                self.last_present = Some(now);
                self.frame_idx += 1;

                if self.frame_idx >= self.warmup_frames + self.target_frames {
                    event_loop.exit();
                } else if let Some(win) = &self.window {
                    win.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.stats.total_ms.is_empty() && self.started_at.elapsed() > Duration::from_secs(4) {
            self.fallback_reason =
                Some("windowed present stalled >4s (display occluded/asleep)".into());
            event_loop.exit();
            return;
        }
        if let Some(win) = &self.window {
            win.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(4),
        ));
    }
}

fn boot_bench_engine(args: &CliArgs) -> Result<KeelEngine, String> {
    if args.bundle_dir.is_some() || args.bundle_js.is_some() {
        let (engine, _) = KeelEngine::boot(args)?;
        return Ok(engine);
    }
    let demo_css = r#"
        body { margin: 0; padding: 24px; background: #0f172a; color: #f8fafc; font-family: sans-serif; }
        .scroller { height: 540px; overflow-y: auto; border: 1px solid #334155; border-radius: 12px; padding: 16px; background: #1e293b; }
        .card { padding: 16px; margin-bottom: 12px; border-radius: 10px; background: #334155; }
    "#;
    let demo_js = r#"
        const box = document.createElement('div');
        box.id = 'bench-scroller';
        box.className = 'scroller';
        for (let i = 0; i < 24; i++) {
            const card = document.createElement('div');
            card.className = 'card';
            card.textContent = 'Keel 120-240Hz Compositor Layer Card #' + (i + 1) + ' · 한글 GPU 렌더링';
            box.appendChild(card);
        }
        document.body.appendChild(box);
    "#;
    let (engine, _) = KeelEngine::boot_from_sources(
        None,
        Some(demo_js),
        "bench-present.js",
        Some(demo_css),
        args.width as f32,
        args.height as f32,
        args.dpr,
        None,
    )?;
    Ok(engine)
}

fn run_bench_present(args: &CliArgs, n_frames: usize) -> Result<(), String> {
    let engine = boot_bench_engine(args)?;
    let mut builder = SceneBuilder::new();
    let scene = builder.build_scene(&engine.dom, &engine.text, engine.dpr);
    let atlas_update = builder.take_atlas_update();
    let layers = scene.layers.clone();
    let scroll_layer_idx = layers
        .iter()
        .position(|l| l.max_scroll[1] > 1.0)
        .unwrap_or(0);

    let quads = scene.quads.len();
    let glyphs = scene.glyphs.len();
    let layer_count = scene.layers.len();

    let (scene, atlas_update, layers) = if !args.headless
        && args.offscreen.is_none()
        && let Ok(event_loop) = EventLoop::new()
    {
        let mut app = BenchPresentApp {
            scene,
            atlas_update,
            layers,
            scroll_layer_idx,
            width: args.width,
            height: args.height,
            logical_w: engine.width,
            logical_h: engine.height,
            target_frames: n_frames,
            warmup_frames: 3,
            frame_idx: 0,
            last_present: None,
            started_at: Instant::now(),
            surface_failures: 0,
            fallback_reason: None,
            window: None,
            surface: None,
            device: None,
            queue: None,
            config: None,
            renderer: None,
            stats: PresentBenchStats {
                mode: "windowed (real wgpu::Surface + queue.present)".into(),
                adapter_info: String::new(),
                present_mode: String::new(),
                quads,
                glyphs,
                layers: layer_count,
                get_tex_ms: Vec::with_capacity(n_frames),
                update_layers_ms: Vec::with_capacity(n_frames),
                render_ms: Vec::with_capacity(n_frames),
                present_ms: Vec::with_capacity(n_frames),
                total_ms: Vec::with_capacity(n_frames),
                frame_delta_ms: Vec::with_capacity(n_frames),
            },
        };
        let _ = event_loop.run_app(&mut app);
        if app.stats.total_ms.len() >= n_frames {
            app.stats.print(n_frames);
            return Ok(());
        }
        if let Some(reason) = app.fallback_reason {
            eprintln!("[keel] --bench-present falling back to offscreen GPU: {reason}");
        }
        (app.scene, app.atlas_update, app.layers)
    } else {
        (scene, atlas_update, layers)
    };

    // Offscreen fallback when display server is unavailable or `--headless` / `--offscreen` passed.
    let (device, queue, adapter_info) =
        create_headless_gpu_opt().ok_or_else(|| "no headless GPU adapter available".to_string())?;
    let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    if let Some(ref upd) = atlas_update {
        renderer.apply_atlas_update(&device, &queue, upd);
    }
    let phys_w = ((args.width as f32) * engine.dpr).round().max(1.0) as u32;
    let phys_h = ((args.height as f32) * engine.dpr).round().max(1.0) as u32;
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("keel-bench-offscreen"),
        size: wgpu::Extent3d {
            width: phys_w,
            height: phys_h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());

    let mut bench_layers = layers;
    let mut stats = PresentBenchStats {
        mode: "offscreen-fallback (headless GPU render target)".into(),
        adapter_info,
        present_mode: "Offscreen".into(),
        quads,
        glyphs,
        layers: layer_count,
        get_tex_ms: Vec::with_capacity(n_frames),
        update_layers_ms: Vec::with_capacity(n_frames),
        render_ms: Vec::with_capacity(n_frames),
        present_ms: Vec::with_capacity(n_frames),
        total_ms: Vec::with_capacity(n_frames),
        frame_delta_ms: Vec::with_capacity(n_frames),
    };

    let warmup = 3usize;
    let mut last_frame: Option<Instant> = None;
    for i in 0..(warmup + n_frames) {
        let step = (i as f32) * 3.5;
        if let Some(layer) = bench_layers.get_mut(scroll_layer_idx) {
            if layer.max_scroll[1] > 1.0 {
                layer.scroll_offset[1] = step % layer.max_scroll[1];
            } else {
                layer.translate[1] = -((step % 120.0) - 60.0);
            }
        }
        let t_total = Instant::now();
        let t_layers = Instant::now();
        renderer.update_layers(&queue, &bench_layers);
        let layers_ms = t_layers.elapsed().as_secs_f64() * 1000.0;

        let t_render = Instant::now();
        renderer.render_to_view(&device, &queue, &view, &scene, engine.width, engine.height);
        let render_ms = t_render.elapsed().as_secs_f64() * 1000.0;

        let t_wait = Instant::now();
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        let present_ms = t_wait.elapsed().as_secs_f64() * 1000.0;
        let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        let now = Instant::now();

        if i >= warmup {
            if let Some(prev) = last_frame {
                stats
                    .frame_delta_ms
                    .push(now.duration_since(prev).as_secs_f64() * 1000.0);
            }
            stats.get_tex_ms.push(0.0);
            stats.update_layers_ms.push(layers_ms);
            stats.render_ms.push(render_ms);
            stats.present_ms.push(present_ms);
            stats.total_ms.push(total_ms);
        }
        last_frame = Some(now);
    }
    stats.print(n_frames);
    Ok(())
}

fn main() {
    let args = parse_args();

    // Real window / offscreen-fallback compositor `queue.present()` benchmark mode.
    if let Some(n_frames) = args.bench_present {
        if let Err(e) = run_bench_present(&args, n_frames) {
            eprintln!("[keel] bench-present error: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Offscreen/Headless + DevTools TCP server mode (no GUI window required).
    if let Some(port) = args.devtools_port
        && (args.offscreen.is_some() || args.headless)
    {
        let (tx, rx) = mpsc::channel::<ShellEvent>();
        let bound = devtools::spawn(port, DevtoolsSink::Channel(tx.clone()))
            .expect("bind devtools port");
        println!("[keel] devtools listening on 127.0.0.1:{bound}");
        if let Err(e) = run_offscreen_server(args, tx, rx, bound) {
            eprintln!("[keel] error: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Legacy one-shot headless / bench / offscreen mode.
    if args.offscreen.is_some() || args.bench || args.headless {
        if let Err(e) = run_headless(&args) {
            eprintln!("[keel] error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let event_loop = EventLoop::<ShellEvent>::with_user_event()
        .build()
        .expect("event loop");
    let proxy = event_loop.create_proxy();

    // Forward native OS menu bar activations (`muda::MenuEvent`) into the winit event loop.
    // Registered ONLY in windowed mode (never in headless/offscreen/tests!).
    install_menu_event_handler(proxy.clone());

    let (engine_tx, engine_rx) = mpsc::channel::<EngineMsg>();
    let a11y_active = Arc::new(AtomicBool::new(false));
    let clipboard: Arc<dyn ClipboardBackend> = Arc::new(SystemClipboard::new());

    let _watcher = if let Some(ref dir) = args.bundle_dir {
        let _ = std::fs::create_dir_all(dir);
        let watch_proxy = proxy.clone();
        platform::watch_manifest(dir, move || {
            let _ = watch_proxy.send_event(ShellEvent::ManifestChanged);
        })
    } else {
        None
    };

    if args.watch_stdin {
        spawn_stdin_watcher(DevtoolsSink::EventLoop(proxy.clone()));
    }

    let devtools_port = args.devtools_port.map(|port| {
        let bound = devtools::spawn(port, DevtoolsSink::EventLoop(proxy.clone()))
            .expect("bind devtools port");
        println!("[keel] devtools listening on 127.0.0.1:{bound}");
        bound
    });

    let primary_host: Arc<dyn NativeHostBridge> = Arc::new(ShellNativeHostBridge::new(
        PRIMARY_WINDOW_ID,
        Arc::clone(&clipboard),
        ShellSink::EventLoop(proxy.clone()),
    ));
    let primary_handle = spawn_engine_thread_with_config(
        EngineThreadConfig {
            window_id: PRIMARY_WINDOW_ID,
            args: args.clone(),
            devtools_port,
            offscreen: false,
            native_host: Some(primary_host),
            bootstrap_js: Some(build_window_bootstrap_js(PRIMARY_WINDOW_ID, None, None)),
            inline_js: None,
            initial_dark: false,
        },
        engine_rx,
        ShellSink::EventLoop(proxy.clone()),
        Arc::clone(&a11y_active),
    );

    let mut app = WindowedApp {
        base_args: args,
        devtools_port,
        proxy,
        clipboard,
        native_menu: None,
        gpu: None,
        slots: HashMap::new(),
        keel_to_winit: HashMap::new(),
        focused_window: None,
        next_window_id: PRIMARY_WINDOW_ID + 1,
        primary_seed: Some(PrimaryEngineSeed {
            engine_tx,
            a11y_active,
            engine_handle: Some(primary_handle),
        }),
        last_menu_clipboard_at: None,
    };
    event_loop.run_app(&mut app).expect("run app");
    app.shutdown_all_windows();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;

    fn send_dt(port: u16, payload: Value) -> Value {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect devtools");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        writeln!(stream, "{payload}").unwrap();
        stream.flush().unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("valid devtools JSON response")
    }

    #[test]
    fn devtools_tcp_end_to_end_and_hmr_hot_swap_and_rollback() {
        let dir = std::env::temp_dir().join(format!(
            "keel-shell-dt-test-{}-{}",
            std::process::id(),
            now_ms() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let vendor_js = r#"
            globalThis.__keel_state = { count: 10 };
            globalThis.__keel_refresh_apply = () => {
                if (globalThis.__keel_render_error) {
                    const msg = globalThis.__keel_render_error;
                    globalThis.__keel_render_error = null;
                    return JSON.stringify({ error: msg });
                }
                const el = document.getElementById('status');
                if (el) el.textContent = globalThis.__label + ':' + globalThis.__keel_state.count;
                return JSON.stringify({ updated: 1 });
            };
        "#;
        let bundle_v1 = r#"
            globalThis.__label = 'v1';
            if (!globalThis.__keel_hot) {
                const root = document.createElement('div');
                root.id = 'root';
                root.className = 'card';
                const btn = document.createElement('button');
                btn.id = 'inc-btn';
                btn.textContent = 'Increment';
                btn.addEventListener('click', () => {
                    globalThis.__keel_state.count += 1;
                    document.getElementById('status').textContent = globalThis.__label + ':' + globalThis.__keel_state.count;
                });
                const status = document.createElement('p');
                status.id = 'status';
                status.textContent = globalThis.__label + ':' + globalThis.__keel_state.count;
                const input = document.createElement('input');
                input.id = 'name-input';
                root.appendChild(btn);
                root.appendChild(status);
                root.appendChild(input);
                document.body.appendChild(root);
            }
        "#;
        let css_v1 = ".card { display: flex; padding: 16px; background-color: #ef4444; width: 320px; height: 120px; }";

        std::fs::write(dir.join("vendor.js"), vendor_js).unwrap();
        std::fs::write(dir.join("bundle.js"), bundle_v1).unwrap();
        std::fs::write(dir.join("bundle.css"), css_v1).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            json!({
                "buildId": "1",
                "startedAt": 1.0,
                "writtenAt": 2.0,
                "buildMs": 1.0,
                "vendor": "vendor.js",
                "vendorHash": "vh1",
                "js": "bundle.js",
                "css": "bundle.css",
                "jsHash": "jh1",
                "cssHash": "ch1",
                "errors": []
            })
            .to_string(),
        )
        .unwrap();

        let (tx, rx) = mpsc::channel::<ShellEvent>();
        let port = devtools::spawn(0, DevtoolsSink::Channel(tx.clone())).unwrap();
        let initial_png = dir.join("initial.png");
        let shot_png = dir.join("shot.png");

        let args = CliArgs {
            bundle_dir: Some(dir.clone()),
            offscreen: Some(initial_png.clone()),
            devtools_port: Some(port),
            width: 400,
            height: 300,
            width_set: true,
            height_set: true,
            dpr: 1.0,
            dpr_set: true,
            ..Default::default()
        };

        let server_tx = tx.clone();
        let handle = std::thread::spawn(move || {
            run_offscreen_server(args, server_tx, rx, port).unwrap();
        });

        // 1. ping
        let ping = send_dt(port, json!({ "cmd": "ping" }));
        assert_eq!(ping["ok"], true);
        assert_eq!(ping["buildId"], "1");

        // 2. tree (filtered by root='root')
        let tree = send_dt(port, json!({ "cmd": "tree", "root": "root" }));
        assert_eq!(tree["ok"], true);
        assert_eq!(tree["tree"]["tag"], "div");
        assert_eq!(tree["tree"]["attrs"]["id"], "root");

        // 3. box (content-box: 320 + 16*2 = 352, 120 + 16*2 = 152)
        let bx = send_dt(port, json!({ "cmd": "box", "id": "root" }));
        assert_eq!(bx["ok"], true);
        assert_eq!(bx["rect"]["w"], 352.0);
        assert_eq!(bx["rect"]["h"], 152.0);
        assert_eq!(bx["layout"]["contentSize"]["w"], 320.0);
        assert_eq!(bx["layout"]["contentSize"]["h"], 120.0);
        assert_eq!(bx["layout"]["padding"]["left"], 16.0);

        // 3b. find
        let found = send_dt(port, json!({ "cmd": "find", "text": "Increment" }));
        assert_eq!(found["ok"], true);
        assert_eq!(found["matches"].as_array().unwrap().len(), 1);
        assert_eq!(found["matches"][0]["tag"], "button");

        // 3c. focus / type / key / blur
        let foc = send_dt(port, json!({ "cmd": "focus", "id": "name-input" }));
        assert_eq!(foc["ok"], true);
        assert!(foc["focused"].is_u64());
        let typed = send_dt(port, json!({ "cmd": "type", "text": "hi!" }));
        assert_eq!(typed["ok"], true);
        let bs = send_dt(port, json!({ "cmd": "key", "key": "Backspace" }));
        assert_eq!(bs["ok"], true);
        let inp_val = send_dt(
            port,
            json!({ "cmd": "eval", "code": "document.getElementById('name-input').value" }),
        );
        assert_eq!(inp_val["value"], "hi");
        let blr = send_dt(port, json!({ "cmd": "blur" }));
        assert_eq!(blr["ok"], true);
        assert!(blr["focused"].is_null());

        // 4. style (real Stylo ComputedValues)
        let st = send_dt(port, json!({ "cmd": "style", "id": "root" }));
        assert_eq!(st["ok"], true);
        assert_eq!(st["style"]["display"], "flex");
        assert_eq!(st["style"]["backgroundColor"], "#ef4444");
        assert_eq!(st["style"]["padding"][0], "16px");

        // 5. click + eval
        let clk = send_dt(port, json!({ "cmd": "click", "id": "inc-btn" }));
        assert_eq!(clk["ok"], true);
        let ev = send_dt(
            port,
            json!({ "cmd": "eval", "code": "document.getElementById('status').textContent" }),
        );
        assert_eq!(ev["ok"], true);
        assert_eq!(ev["value"], "v1:11");

        // 6. screenshot
        let shot = send_dt(
            port,
            json!({ "cmd": "screenshot", "path": shot_png.to_string_lossy() }),
        );
        if shot["ok"] == true {
            assert_eq!(shot["width"], 400);
            assert_eq!(shot["height"], 300);
            assert!(shot_png.exists());
        }

        // 7. CSS-only hot swap preserves JS state (count stays 11!)
        std::fs::write(
            dir.join("bundle.css"),
            ".card { display: block; padding: 24px; background-color: #2563eb; width: 320px; height: 120px; }",
        )
        .unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            json!({
                "buildId": "2",
                "startedAt": 3.0,
                "writtenAt": 4.0,
                "buildMs": 1.0,
                "vendor": "vendor.js",
                "vendorHash": "vh1",
                "js": "bundle.js",
                "css": "bundle.css",
                "jsHash": "jh1",
                "cssHash": "ch2",
                "errors": []
            })
            .to_string(),
        )
        .unwrap();
        tx.send(ShellEvent::ManifestChanged).unwrap();

        let st2 = send_dt(port, json!({ "cmd": "style", "id": "root" }));
        assert_eq!(st2["style"]["display"], "block");
        assert_eq!(st2["style"]["backgroundColor"], "#2563eb");
        assert_eq!(st2["style"]["padding"][0], "24px");
        let state_after_css = send_dt(
            port,
            json!({ "cmd": "eval", "code": "globalThis.__keel_state.count" }),
        );
        assert_eq!(state_after_css["value"], "11");

        // 8. JS Fast Refresh updates label while preserving count=11
        std::fs::write(dir.join("bundle.js"), "globalThis.__label = 'v2';").unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            json!({
                "buildId": "3",
                "startedAt": 5.0,
                "writtenAt": 6.0,
                "buildMs": 1.0,
                "vendor": "vendor.js",
                "vendorHash": "vh1",
                "js": "bundle.js",
                "css": "bundle.css",
                "jsHash": "jh2",
                "cssHash": "ch2",
                "errors": []
            })
            .to_string(),
        )
        .unwrap();
        tx.send(ShellEvent::ManifestChanged).unwrap();

        let after_js = send_dt(
            port,
            json!({ "cmd": "eval", "code": "document.getElementById('status').textContent" }),
        );
        assert_eq!(after_js["value"], "v2:11");

        // 9. Render error triggers rollback to last_good_js ('v2') with count=11 preserved
        std::fs::write(
            dir.join("bundle.js"),
            "globalThis.__label = 'broken'; globalThis.__keel_render_error = 'boom';",
        )
        .unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            json!({
                "buildId": "4",
                "startedAt": 7.0,
                "writtenAt": 8.0,
                "buildMs": 1.0,
                "vendor": "vendor.js",
                "vendorHash": "vh1",
                "js": "bundle.js",
                "css": "bundle.css",
                "jsHash": "jh3",
                "cssHash": "ch2",
                "errors": []
            })
            .to_string(),
        )
        .unwrap();
        tx.send(ShellEvent::ManifestChanged).unwrap();

        let after_rollback = send_dt(
            port,
            json!({ "cmd": "eval", "code": "document.getElementById('status').textContent" }),
        );
        assert_eq!(after_rollback["value"], "v2:11");

        // 10. hmr & stats & diagnostics
        let hmr_resp = send_dt(port, json!({ "cmd": "hmr" }));
        assert_eq!(hmr_resp["ok"], true);
        let recs = hmr_resp["records"].as_array().unwrap();
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[0]["kind"], "initial");
        assert_eq!(recs[1]["kind"], "css");
        assert_eq!(recs[1]["stateReset"], false);
        assert_eq!(recs[2]["jsStrategy"], "fast-refresh");
        assert_eq!(recs[3]["status"], "rejected");
        assert_eq!(recs[3]["jsStrategy"], "rollback");

        let stats = send_dt(port, json!({ "cmd": "stats" }));
        assert_eq!(stats["ok"], true);
        assert_eq!(stats["offscreen"], true);
        assert!(stats["jsHeapBytes"].as_u64().unwrap() > 0);
        assert!(stats["nodes"].as_u64().unwrap() >= 5);

        let diags = send_dt(port, json!({ "cmd": "diagnostics" }));
        assert_eq!(diags["ok"], true);
        assert!(!diags["jsErrors"].as_array().unwrap().is_empty());

        let _ = tx.send(ShellEvent::Shutdown);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decoupled_engine_thread_delivers_scenes_scroll_ime_and_a11y() {
        let dir = std::env::temp_dir().join(format!(
            "keel-shell-engine-thread-test-{}-{}",
            std::process::id(),
            now_ms() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let css = r#"
            body { margin: 0; padding: 16px; background: #ffffff; font-family: sans-serif; }
            #scroller { width: 320px; height: 140px; overflow-y: auto; border: 1px solid #cbd5e1; }
            .row { height: 60px; padding: 8px; }
            #kr-input { width: 260px; height: 36px; padding: 6px; border: 1px solid #334155; font-size: 16px; }
            #action-btn { width: 120px; height: 34px; }
        "#;
        let js = r#"
            globalThis.__scrollEvents = 0;
            globalThis.__clicks = 0;
            const scroller = document.createElement('div');
            scroller.id = 'scroller';
            scroller.addEventListener('scroll', () => { globalThis.__scrollEvents += 1; });
            for (let i = 0; i < 8; i++) {
                const row = document.createElement('div');
                row.className = 'row';
                row.textContent = 'Item ' + i;
                scroller.appendChild(row);
            }
            const input = document.createElement('input');
            input.id = 'kr-input';
            input.setAttribute('aria-label', 'Korean Search');
            const btn = document.createElement('button');
            btn.id = 'action-btn';
            btn.textContent = 'Run Action';
            btn.addEventListener('click', () => {
                globalThis.__clicks += 1;
                btn.textContent = 'Clicked ' + globalThis.__clicks;
            });
            document.body.appendChild(scroller);
            document.body.appendChild(input);
            document.body.appendChild(btn);
        "#;
        std::fs::write(dir.join("bundle.js"), js).unwrap();
        std::fs::write(dir.join("bundle.css"), css).unwrap();

        let args = CliArgs {
            bundle_js: Some(dir.join("bundle.js")),
            bundle_css: Some(dir.join("bundle.css")),
            no_snapshot: true,
            width: 500,
            height: 400,
            width_set: true,
            height_set: true,
            dpr: 1.0,
            dpr_set: true,
            ..Default::default()
        };

        let (engine_tx, engine_rx) = mpsc::channel::<EngineMsg>();
        let (ev_tx, ev_rx) = mpsc::channel::<ShellEvent>();
        let a11y_active = Arc::new(AtomicBool::new(false));

        let handle = spawn_engine_thread(
            args,
            None,
            true,
            engine_rx,
            ShellSink::Channel(ev_tx),
            Arc::clone(&a11y_active),
        );

        let recv_scene = |ev_rx: &mpsc::Receiver<ShellEvent>| -> SceneFrame {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Ok(ShellEvent::SceneReady { frame, .. }) =
                    ev_rx.recv_timeout(Duration::from_millis(200))
                {
                    return frame;
                }
            }
            panic!("timed out waiting for SceneReady from Engine Thread");
        };

        // 1. Boot on Engine Thread -> SceneReady arrives with zero AccessKit cost while inactive.
        engine_tx.send(EngineMsg::BootInitial).unwrap();
        let initial = recv_scene(&ev_rx);
        assert!(initial.a11y_tree.is_none(), "a11y tree must be skipped while inactive");
        assert!(!initial.ime_allowed);
        assert!(
            initial.display_list.layers.len() >= 2,
            "expected root + scrollable container layer"
        );

        // 2. Apply scene to Main-Thread CompositorState and perform instant compositor scroll.
        let mut compositor = CompositorState::new(500.0, 400.0, 1.0);
        compositor.apply_scene_frame(&initial);
        let scroller_layer = compositor
            .active_layers
            .iter()
            .find(|l| l.max_scroll[1] > 100.0)
            .expect("scrollable layer present");
        let scroller_node_id = scroller_layer.node_id;
        let hit_x = scroller_layer.viewport_rect.x + 20.0;
        let hit_y = scroller_layer.viewport_rect.y + 20.0;

        let (dirty, commits) = compositor.handle_mouse_wheel(
            (hit_x, hit_y),
            winit::event::MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(
                0.0, -90.0,
            )),
            winit::event::TouchPhase::Moved,
        );
        assert!(dirty);
        assert_eq!(commits, vec![(scroller_node_id, [0.0, 90.0])]);

        // Send throttled ScrollSync to Engine Thread -> JS `scroll` listener runs without blocking compositor.
        engine_tx.send(EngineMsg::ScrollSync(commits)).unwrap();

        // 3. Activate AccessKit -> RequestA11yTree returns full TreeUpdate with nodes.
        a11y_active.store(true, Ordering::Release);
        engine_tx.send(EngineMsg::RequestA11yTree).unwrap();
        let tree = loop {
            match ev_rx.recv_timeout(Duration::from_secs(5)).expect("a11y tree") {
                ShellEvent::A11yTreeReady { tree, .. } => break tree,
                _ => continue,
            }
        };
        let input_dom_id = tree
            .nodes
            .iter()
            .find_map(|(aid, n)| {
                (n.author_id() == Some("kr-input")).then(|| a11y::a11y_to_dom_id(*aid).unwrap())
            })
            .expect("kr-input in a11y tree");
        let btn_dom_id = tree
            .nodes
            .iter()
            .find_map(|(aid, n)| {
                (n.author_id() == Some("action-btn")).then(|| a11y::a11y_to_dom_id(*aid).unwrap())
            })
            .expect("action-btn in a11y tree");

        // 4. AccessKit Focus -> enables IME & returns caret metrics + updated a11y tree.
        engine_tx
            .send(EngineMsg::A11yAction(A11yAction::Focus(input_dom_id)))
            .unwrap();
        let focused_frame = recv_scene(&ev_rx);
        assert!(focused_frame.ime_allowed);
        assert!(focused_frame.ime_metrics.is_some());
        assert_eq!(
            focused_frame.a11y_tree.as_ref().map(|t| t.focus),
            Some(a11y::dom_to_a11y_id(input_dom_id))
        );

        // 5. Korean IME Preedit -> empty Preedit -> Commit on Engine Thread.
        engine_tx
            .send(EngineMsg::Ime(ImeAction::Preedit {
                text: "한".into(),
                cursor_bytes: Some((0, 3)),
            }))
            .unwrap();
        let preedit_frame = recv_scene(&ev_rx);
        assert!(
            preedit_frame
                .ime_metrics
                .and_then(|m| m.preedit_rect)
                .is_some(),
            "active Hangul preedit must report preedit_rect"
        );

        engine_tx
            .send(EngineMsg::Ime(ImeAction::Preedit {
                text: String::new(),
                cursor_bytes: None,
            }))
            .unwrap();
        let _ = recv_scene(&ev_rx);

        engine_tx
            .send(EngineMsg::Ime(ImeAction::Commit("한글".into())))
            .unwrap();
        let commit_frame = recv_scene(&ev_rx);
        assert!(commit_frame.ime_metrics.and_then(|m| m.preedit_rect).is_none());

        // 6. AccessKit Click action on button mutates DOM via JS click handler.
        engine_tx
            .send(EngineMsg::A11yAction(A11yAction::Click(btn_dom_id)))
            .unwrap();
        let clicked_frame = recv_scene(&ev_rx);
        let clicked_btn_label = clicked_frame
            .a11y_tree
            .as_ref()
            .and_then(|t| {
                t.nodes
                    .iter()
                    .find(|(aid, _)| *aid == a11y::dom_to_a11y_id(btn_dom_id))
                    .and_then(|(_, n)| n.label().map(str::to_string))
            });
        assert_eq!(clicked_btn_label.as_deref(), Some("Clicked 1"));

        // Verify JS scroll event fired asynchronously from ScrollSync via DevTools eval.
        let (reply_tx, reply_rx) = mpsc::channel();
        engine_tx
            .send(EngineMsg::Devtools(DevRequest {
                cmd: "eval".into(),
                args: json!({ "cmd": "eval", "code": "globalThis.__scrollEvents" }),
                reply: reply_tx,
            }))
            .unwrap();
        let scroll_ev_resp = reply_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(scroll_ev_resp["value"], "1");

        engine_tx.send(EngineMsg::Shutdown).unwrap();
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn devtools_scroll_korean_ime_and_a11y_commands_end_to_end() {
        let dir = std::env::temp_dir().join(format!(
            "keel-shell-wave42-dt-test-{}-{}",
            std::process::id(),
            now_ms() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let css = r#"
            body { margin: 0; padding: 20px; background: #0f172a; color: #f8fafc; font-family: sans-serif; }
            #list { width: 340px; height: 150px; overflow-y: auto; border: 2px solid #334155; background: #1e293b; }
            .item { height: 50px; padding: 10px; border-bottom: 1px solid #334155; }
            #kr-box { width: 320px; height: 38px; padding: 8px; margin-top: 12px; background: #ffffff; color: #0f172a; border: 1px solid #64748b; }
        "#;
        let js = r#"
            globalThis.__events = [];
            globalThis.__scrollTopLog = [];
            globalThis.__btnClicks = 0;

            const list = document.createElement('div');
            list.id = 'list';
            list.addEventListener('scroll', () => {
                globalThis.__scrollTopLog.push(Math.round(list.scrollTop));
            });
            for (let i = 0; i < 10; i++) {
                const it = document.createElement('div');
                it.id = 'item-' + i;
                it.className = 'item';
                it.textContent = 'Row #' + i + ' 한글 스크롤';
                list.appendChild(it);
            }

            const input = document.createElement('input');
            input.id = 'kr-box';
            input.setAttribute('aria-label', '한글 입력');
            for (const evName of ['compositionstart', 'compositionupdate', 'compositionend', 'input']) {
                input.addEventListener(evName, (e) => {
                    globalThis.__events.push(evName + ':' + (e.data ?? '') + ':' + Boolean(e.isComposing));
                });
            }

            const dlg = document.createElement('div');
            dlg.id = 'radix-dlg';
            dlg.setAttribute('role', 'dialog');
            dlg.setAttribute('aria-modal', 'true');
            dlg.setAttribute('aria-labelledby', 'dlg-heading');
            const heading = document.createElement('h2');
            heading.id = 'dlg-heading';
            heading.textContent = 'Settings Dialog';
            const btn = document.createElement('button');
            btn.id = 'dlg-save';
            btn.textContent = 'Save Changes';
            btn.addEventListener('click', () => { globalThis.__btnClicks += 1; });
            dlg.appendChild(heading);
            dlg.appendChild(btn);

            document.body.appendChild(list);
            document.body.appendChild(input);
            document.body.appendChild(dlg);
        "#;

        std::fs::write(dir.join("bundle.js"), js).unwrap();
        std::fs::write(dir.join("bundle.css"), css).unwrap();

        let (tx, rx) = mpsc::channel::<ShellEvent>();
        let port = devtools::spawn(0, DevtoolsSink::Channel(tx.clone())).unwrap();
        let args = CliArgs {
            bundle_js: Some(dir.join("bundle.js")),
            bundle_css: Some(dir.join("bundle.css")),
            no_snapshot: true,
            headless: true,
            devtools_port: Some(port),
            width: 500,
            height: 450,
            width_set: true,
            height_set: true,
            dpr: 1.0,
            dpr_set: true,
            ..Default::default()
        };

        let server_tx = tx.clone();
        let handle = std::thread::spawn(move || {
            run_offscreen_server(args, server_tx, rx, port).unwrap();
        });

        // 1. Scroll command by id (relative dy) and by coordinates (x/y) + absolute top
        let box_before = send_dt(port, json!({ "cmd": "box", "id": "item-0" }));
        let y_before = box_before["rect"]["y"].as_f64().unwrap();

        let sc1 = send_dt(port, json!({ "cmd": "scroll", "id": "list", "dy": 100.0 }));
        assert_eq!(sc1["ok"], true);
        assert_eq!(sc1["scrollTop"], 100.0);
        assert!(sc1["maxScrollTop"].as_f64().unwrap() > 200.0);

        let box_after = send_dt(port, json!({ "cmd": "box", "id": "item-0" }));
        let y_after = box_after["rect"]["y"].as_f64().unwrap();
        assert!(
            ((y_before - y_after) - 100.0).abs() < 1.5,
            "child rect y should shift by -scrollTop (before={y_before}, after={y_after})"
        );

        let sc2 = send_dt(
            port,
            json!({ "cmd": "scroll", "x": 60.0, "y": 60.0, "dy": 45.0 }),
        );
        assert_eq!(sc2["ok"], true);
        assert_eq!(sc2["scrollTop"], 145.0);

        let sc3 = send_dt(port, json!({ "cmd": "scroll", "id": "list", "top": 200.0 }));
        assert_eq!(sc3["ok"], true);
        assert_eq!(sc3["scrollTop"], 200.0);

        let scroll_log = send_dt(
            port,
            json!({ "cmd": "eval", "code": "JSON.stringify(globalThis.__scrollTopLog)" }),
        );
        assert_eq!(scroll_log["value"], "[100,145,200]");

        // 2. Korean Hangul IME composition sequence (ㅎ -> 하 -> 한 -> "" -> commit "한글")
        let foc = send_dt(port, json!({ "cmd": "focus", "id": "kr-box" }));
        assert_eq!(foc["ok"], true);
        assert_eq!(foc["imeAllowed"], true);

        let p1 = send_dt(
            port,
            json!({ "cmd": "ime", "action": "preedit", "text": "ㅎ" }),
        );
        assert_eq!(p1["ok"], true);
        assert_eq!(p1["preedit"], "ㅎ");
        assert!(p1["preeditRect"]["w"].as_f64().unwrap() > 0.0);

        let p2 = send_dt(
            port,
            json!({ "cmd": "ime", "action": "preedit", "text": "한" }),
        );
        assert_eq!(p2["ok"], true);
        assert_eq!(p2["preedit"], "한");

        // winit emits empty preedit before Commit -> must NOT fire compositionend prematurely!
        let p_empty = send_dt(
            port,
            json!({ "cmd": "ime", "action": "preedit", "text": "" }),
        );
        assert_eq!(p_empty["ok"], true);
        assert!(p_empty["preedit"].is_null());

        let committed = send_dt(
            port,
            json!({ "cmd": "ime", "action": "commit", "text": "한글" }),
        );
        assert_eq!(committed["ok"], true);
        assert_eq!(committed["value"], "한글");
        assert!(committed["preedit"].is_null());

        let ev_log = send_dt(
            port,
            json!({ "cmd": "eval", "code": "JSON.stringify(globalThis.__events)" }),
        );
        let events: Vec<String> =
            serde_json::from_str(ev_log["value"].as_str().unwrap()).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.starts_with("compositionstart:"))
                .count(),
            1,
            "compositionstart must fire exactly once: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e.starts_with("compositionend:"))
                .count(),
            1,
            "compositionend must fire exactly once (no double-end on empty preedit): {events:?}"
        );
        assert!(events.iter().any(|e| e == "compositionend:한글:false"));
        assert!(events.iter().any(|e| e == "input:한글:false"));

        // 3. AccessKit `a11y` tree summary & ActionRequested dispatch (Click + SetValue)
        let a11y_resp = send_dt(port, json!({ "cmd": "a11y" }));
        assert_eq!(a11y_resp["ok"], true);
        assert_eq!(a11y_resp["root"], 0);
        let nodes = a11y_resp["nodes"].as_array().unwrap();
        assert!(
            nodes.iter().any(|n| n["role"] == "Dialog"
                && n["label"] == "Settings Dialog"
                && n["states"]["modal"] == true),
            "Radix Dialog missing from a11y tree: {a11y_resp}"
        );
        assert!(
            nodes
                .iter()
                .any(|n| n["authorId"] == "kr-box" && n["value"] == "한글"),
            "kr-box with Korean value missing from a11y tree"
        );

        let a11y_click = send_dt(
            port,
            json!({ "cmd": "a11y", "action": "click", "id": "dlg-save" }),
        );
        assert_eq!(a11y_click["ok"], true);
        let clicks = send_dt(
            port,
            json!({ "cmd": "eval", "code": "globalThis.__btnClicks" }),
        );
        assert_eq!(clicks["value"], "1");

        let a11y_set = send_dt(
            port,
            json!({ "cmd": "a11y", "action": "setValue", "id": "kr-box", "value": "키엘 엔진" }),
        );
        assert_eq!(a11y_set["ok"], true);
        let val_after = send_dt(
            port,
            json!({ "cmd": "eval", "code": "document.getElementById('kr-box').value" }),
        );
        assert_eq!(val_after["value"], "키엘 엔진");

        let _ = tx.send(ShellEvent::Shutdown);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offscreen_renders_korean_ime_preedit_underline_caret_and_clipped_scroll() {
        let Some((device, queue, _)) = create_headless_gpu_opt() else {
            return;
        };

        let css = r#"
            body { margin: 0; padding: 24px; background: #0f172a; color: #f8fafc; font-family: sans-serif; }
            .title { font-size: 20px; font-weight: 700; margin-bottom: 12px; color: #f8fafc; }
            #kr-input {
                width: 420px;
                height: 44px;
                padding: 10px 14px;
                background: #ffffff;
                color: #0f172a;
                border: 2px solid #3b82f6;
                border-radius: 8px;
                font-size: 18px;
                margin-bottom: 18px;
            }
            #clip-scroller {
                width: 420px;
                height: 160px;
                overflow-y: auto;
                background: #1e293b;
                border: 2px solid #475569;
                border-radius: 10px;
                padding: 10px;
            }
            .row-top { height: 70px; background: #ef4444; border-radius: 6px; padding: 12px; margin-bottom: 10px; color: #ffffff; }
            .row-mid { height: 70px; background: #10b981; border-radius: 6px; padding: 12px; margin-bottom: 10px; color: #ffffff; }
            .row-bot { height: 120px; background: #f59e0b; border-radius: 6px; padding: 12px; color: #0f172a; }
        "#;
        let js = r#"
            const title = document.createElement('div');
            title.className = 'title';
            title.textContent = 'Keel Korean IME + Clipped Compositor Scroll';

            const input = document.createElement('input');
            input.id = 'kr-input';

            const scroller = document.createElement('div');
            scroller.id = 'clip-scroller';

            const r0 = document.createElement('div');
            r0.className = 'row-top';
            r0.textContent = 'Row 1 (Scrolled Above Clip)';
            const r1 = document.createElement('div');
            r1.className = 'row-mid';
            r1.textContent = 'Row 2 (Visible Inside Clip) · 한글 렌더링';
            const r2 = document.createElement('div');
            r2.className = 'row-bot';
            r2.textContent = 'Row 3 (Clipped Below Container)';

            scroller.appendChild(r0);
            scroller.appendChild(r1);
            scroller.appendChild(r2);

            document.body.appendChild(title);
            document.body.appendChild(input);
            document.body.appendChild(scroller);
        "#;

        let (mut engine, _) = KeelEngine::boot_from_sources(
            None,
            Some(js),
            "ime-scroll-render.js",
            Some(css),
            500.0,
            340.0,
            1.0,
            None,
        )
        .unwrap();

        // Focus input, commit "안녕 ", then leave active Korean Hangul preedit "한글" for underline + caret!
        let input_id = engine.dom.get_element_by_id("kr-input").unwrap();
        engine.focus_node(input_id);
        engine
            .dispatch_ime(&ImeAction::Commit("안녕 ".into()))
            .unwrap();
        engine
            .dispatch_ime(&ImeAction::Preedit {
                text: "한글".into(),
                cursor_bytes: Some((0, "한글".len())),
            })
            .unwrap();

        // Scroll container down by 80px so red Row 1 scrolls above clip, green Row 2 is visible,
        // and amber Row 3 overflows below the clip boundary (must be discarded by fragment shader!).
        let scroller_id = engine.dom.get_element_by_id("clip-scroller").unwrap();
        let (clamped, changed, _) = engine.apply_scroll_offset(scroller_id, 0.0, 80.0, true);
        assert!(changed);
        assert_eq!(clamped[1], 80.0);

        let metrics = engine
            .ime_metrics()
            .expect("IME visual metrics present for active Hangul preedit");
        let pre_rect = metrics
            .preedit_rect
            .expect("preedit_rect present for active Hangul preedit");

        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let scene = renderer.build_scene(&engine.dom, &engine.text, 1.0);
        let (pw, ph, rgba) = renderer
            .capture_rgba(&device, &queue, &scene, 500, 340, 1.0)
            .expect("offscreen capture");
        assert_eq!((pw, ph), (500, 340));

        let px = |x: u32, y: u32| -> [u8; 4] {
            let idx = ((y * pw + x) * 4) as usize;
            [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
        };

        // 1. Check Korean IME preedit blue underline (~#2563eb) along the bottom of pre_rect.
        let ux = (pre_rect.x + pre_rect.width * 0.5).round() as u32;
        let uy_start = (pre_rect.y + pre_rect.height - 3.0).max(0.0) as u32;
        let uy_end = ((pre_rect.y + pre_rect.height + 2.0) as u32).min(ph - 1);
        let found_underline = (uy_start..=uy_end).any(|y| {
            let c = px(ux.min(pw - 1), y);
            c[2] > 180 && c[0] < 90
        });
        assert!(
            found_underline,
            "expected blue Korean IME preedit underline near x={ux}, y={uy_start}..={uy_end}"
        );

        // 2. Check IME caret quad (dark slate) inside caret_rect.
        let cx = (metrics.caret_rect.x + 0.5).round() as u32;
        let cy = (metrics.caret_rect.y + metrics.caret_rect.height * 0.5).round() as u32;
        let found_caret = (cx.saturating_sub(1)..=(cx + 1).min(pw - 1)).any(|x| {
            let c = px(x, cy.min(ph - 1));
            c[0] < 60 && c[1] < 65 && c[2] < 80
        });
        assert!(
            found_caret,
            "expected dark IME caret near ({cx}, {cy})"
        );

        // 3. Check scroll clipping: below #clip-scroller bottom edge must be dark slate body bg (#0f172a), NOT amber Row 3!
        let scroller_rect = engine.dom.get_bounding_client_rect(scroller_id);
        let below_y = ((scroller_rect.y + scroller_rect.height + 12.0) as u32).min(ph - 1);
        let below_px = px(120, below_y);
        assert!(
            below_px[0] < 35 && below_px[1] < 45 && below_px[2] < 70,
            "overflowing child below #clip-scroller must be clipped to body bg, got {below_px:?} at y={below_y}"
        );

        // Optionally export verification screenshot when requested by env var.
        if let Ok(out_path) = std::env::var("KEEL_TEST_IME_SCROLL_PNG") {
            let hi_scene = renderer.build_scene(&engine.dom, &engine.text, 2.0);
            renderer
                .render_offscreen_png(&device, &queue, &hi_scene, 500, 340, 2.0, Path::new(&out_path))
                .expect("write verification screenshot");
        }
    }

    fn send_engine_dt(tx: &mpsc::Sender<EngineMsg>, payload: Value) -> Value {
        let cmd = payload
            .get("cmd")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(EngineMsg::Devtools(DevRequest {
            cmd,
            args: payload,
            reply: reply_tx,
        }))
        .expect("send devtools request to engine thread");
        reply_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("devtools reply from engine thread")
    }

    fn recv_scene_for(ev_rx: &mpsc::Receiver<ShellEvent>, target_window_id: u64) -> SceneFrame {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(ShellEvent::SceneReady { window_id, frame }) =
                ev_rx.recv_timeout(Duration::from_millis(200))
                && window_id == target_window_id
            {
                return frame;
            }
        }
        panic!("timed out waiting for SceneReady for window {target_window_id}");
    }

    #[test]
    fn theme_changed_engine_thread_updates_stylo_match_media_and_scene_bg() {
        let dir = std::env::temp_dir().join(format!(
            "keel-shell-theme-test-{}-{}",
            std::process::id(),
            now_ms() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let css = r#"
            body { margin: 0; padding: 16px; background-color: #ffffff; color: #0f172a; }
            #card { width: 200px; height: 80px; background-color: #f8fafc; }
            @media (prefers-color-scheme: dark) {
                body { background-color: #0f172a; color: #f8fafc; }
                #card { background-color: #1e293b; }
            }
        "#;
        let js = r#"
            globalThis.__themeEvents = [];
            const mq = window.matchMedia('(prefers-color-scheme: dark)');
            globalThis.__initialMatches = mq.matches;
            mq.addEventListener('change', (ev) => {
                globalThis.__themeEvents.push(ev.matches);
                document.getElementById('status').textContent = ev.matches ? 'dark' : 'light';
            });
            const card = document.createElement('div');
            card.id = 'card';
            const status = document.createElement('span');
            status.id = 'status';
            status.textContent = mq.matches ? 'dark' : 'light';
            card.appendChild(status);
            document.body.appendChild(card);
        "#;
        std::fs::write(dir.join("bundle.js"), js).unwrap();
        std::fs::write(dir.join("bundle.css"), css).unwrap();

        let args = CliArgs {
            bundle_js: Some(dir.join("bundle.js")),
            bundle_css: Some(dir.join("bundle.css")),
            no_snapshot: true,
            width: 400,
            height: 300,
            width_set: true,
            height_set: true,
            dpr: 1.0,
            dpr_set: true,
            ..Default::default()
        };

        let (engine_tx, engine_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let handle = spawn_engine_thread(
            args,
            None,
            true,
            engine_rx,
            ShellSink::Channel(ev_tx),
            Arc::new(AtomicBool::new(false)),
        );

        engine_tx.send(EngineMsg::BootInitial).unwrap();
        let light_frame = recv_scene_for(&ev_rx, PRIMARY_WINDOW_ID);
        assert!(
            light_frame.display_list.clear_color[0] > 0.9,
            "initial light clear_color expected near white, got {:?}",
            light_frame.display_list.clear_color
        );
        let st_light = send_engine_dt(&engine_tx, json!({ "cmd": "style", "id": "card" }));
        assert_eq!(st_light["style"]["backgroundColor"], "#f8fafc");

        // Switch OS theme to Dark via EngineMsg::ThemeChanged
        engine_tx
            .send(EngineMsg::ThemeChanged { dark: true })
            .unwrap();
        let dark_frame = recv_scene_for(&ev_rx, PRIMARY_WINDOW_ID);
        assert!(
            dark_frame.display_list.clear_color[0] < 0.2,
            "dark clear_color expected dark slate, got {:?}",
            dark_frame.display_list.clear_color
        );
        let st_dark = send_engine_dt(&engine_tx, json!({ "cmd": "style", "id": "card" }));
        assert_eq!(st_dark["style"]["backgroundColor"], "#1e293b");
        let mq_state = send_engine_dt(
            &engine_tx,
            json!({
                "cmd": "eval",
                "code": "JSON.stringify({ init: globalThis.__initialMatches, now: window.matchMedia('(prefers-color-scheme: dark)').matches, events: globalThis.__themeEvents, status: document.getElementById('status').textContent })"
            }),
        );
        let parsed: Value = serde_json::from_str(mq_state["value"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["init"], false);
        assert_eq!(parsed["now"], true);
        assert_eq!(parsed["events"], json!([true]));
        assert_eq!(parsed["status"], "dark");

        // Consume the SceneReady emitted by the `eval` command above, then toggle back to Light.
        let _ = recv_scene_for(&ev_rx, PRIMARY_WINDOW_ID);
        while ev_rx.try_recv().is_ok() {}
        let dt_theme = send_engine_dt(&engine_tx, json!({ "cmd": "theme", "dark": false }));
        assert_eq!(dt_theme["ok"], true);
        assert_eq!(dt_theme["dark"], false);
        assert_eq!(dt_theme["changed"], true);
        let back_to_light = recv_scene_for(&ev_rx, PRIMARY_WINDOW_ID);
        assert!(back_to_light.display_list.clear_color[0] > 0.9);
        let st_back = send_engine_dt(&engine_tx, json!({ "cmd": "style", "id": "card" }));
        assert_eq!(st_back["style"]["backgroundColor"], "#f8fafc");

        engine_tx.send(EngineMsg::Shutdown).unwrap();
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_shortcuts_navigator_clipboard_and_edit_menu_through_engine_thread() {
        use crate::os_native::{MemoryClipboard, MockFileDialogRunner};

        let dir = std::env::temp_dir().join(format!(
            "keel-shell-clipboard-test-{}-{}",
            std::process::id(),
            now_ms() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let js = r#"
            const inp = document.createElement('input');
            inp.id = 'editor';
            inp.value = 'Hello Keel';
            document.body.appendChild(inp);
            globalThis.__clipRead = '';
            navigator.clipboard.writeText('SeedText').then(() =>
                navigator.clipboard.readText().then((t) => { globalThis.__clipRead = t; })
            );
        "#;
        std::fs::write(dir.join("bundle.js"), js).unwrap();

        let clipboard = Arc::new(MemoryClipboard::new());
        let dialogs = Arc::new(MockFileDialogRunner::new(Vec::new(), None));
        let (ev_tx, ev_rx) = mpsc::channel();
        let host: Arc<dyn NativeHostBridge> = Arc::new(ShellNativeHostBridge::with_file_dialog_runner(
            PRIMARY_WINDOW_ID,
            clipboard.clone(),
            ShellSink::Channel(ev_tx.clone()),
            dialogs,
        ));

        let args = CliArgs {
            bundle_js: Some(dir.join("bundle.js")),
            no_snapshot: true,
            width: 400,
            height: 200,
            width_set: true,
            height_set: true,
            dpr: 1.0,
            dpr_set: true,
            ..Default::default()
        };

        let (engine_tx, engine_rx) = mpsc::channel();
        let handle = spawn_engine_thread_with_config(
            EngineThreadConfig {
                window_id: PRIMARY_WINDOW_ID,
                args,
                devtools_port: None,
                offscreen: true,
                native_host: Some(host),
                bootstrap_js: None,
                inline_js: None,
                initial_dark: false,
            },
            engine_rx,
            ShellSink::Channel(ev_tx),
            Arc::new(AtomicBool::new(false)),
        );

        engine_tx.send(EngineMsg::BootInitial).unwrap();
        let _ = recv_scene_for(&ev_rx, PRIMARY_WINDOW_ID);

        // 1. navigator.clipboard round-trip through MemoryClipboard
        let clip_read = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "eval", "code": "globalThis.__clipRead" }),
        );
        assert_eq!(clip_read["value"], "SeedText");
        assert_eq!(clipboard.get(), "SeedText");

        // 2. Focus input, select all + copy via Cmd+A / Cmd+C keyboard events
        let foc = send_engine_dt(&engine_tx, json!({ "cmd": "focus", "id": "editor" }));
        assert_eq!(foc["ok"], true);
        engine_tx
            .send(EngineMsg::Key {
                event_type: "keydown",
                key: "a".into(),
                code: "KeyA".into(),
                shift: false,
                ctrl: false,
                alt: false,
                meta: true,
                repeat: false,
            })
            .unwrap();
        engine_tx
            .send(EngineMsg::Key {
                event_type: "keydown",
                key: "c".into(),
                code: "KeyC".into(),
                shift: false,
                ctrl: false,
                alt: false,
                meta: true,
                repeat: false,
            })
            .unwrap();
        // Sync via eval to ensure keys processed
        let _ = send_engine_dt(&engine_tx, json!({ "cmd": "eval", "code": "1" }));
        assert_eq!(clipboard.get(), "Hello Keel");

        // 3. Cut via Cmd+X clears input and keeps clipboard text
        engine_tx
            .send(EngineMsg::Key {
                event_type: "keydown",
                key: "x".into(),
                code: "KeyX".into(),
                shift: false,
                ctrl: false,
                alt: false,
                meta: true,
                repeat: false,
            })
            .unwrap();
        let after_cut = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "eval", "code": "document.getElementById('editor').value" }),
        );
        assert_eq!(after_cut["value"], "");

        // 4. Paste via Edit menu action (`edit.paste`) + direct ClipboardShortcut("paste")
        clipboard.set("Native ");
        engine_tx
            .send(EngineMsg::MenuAction("edit.paste".into()))
            .unwrap();
        let after_menu_paste = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "eval", "code": "document.getElementById('editor').value" }),
        );
        assert_eq!(after_menu_paste["value"], "Native ");

        clipboard.set("Keel!");
        engine_tx
            .send(EngineMsg::ClipboardShortcut("paste".into()))
            .unwrap();
        let after_shortcut_paste = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "eval", "code": "document.getElementById('editor').value" }),
        );
        assert_eq!(after_shortcut_paste["value"], "Native Keel!");

        engine_tx.send(EngineMsg::Shutdown).unwrap();
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_dialog_and_drag_drop_through_engine_thread_and_devtools() {
        use crate::os_native::{MemoryClipboard, MockFileDialogRunner};

        let dir = std::env::temp_dir().join(format!(
            "keel-shell-files-drag-test-{}-{}",
            std::process::id(),
            now_ms() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let css = r#"
            body { margin: 0; padding: 16px; }
            #picker { width: 160px; height: 32px; display: block; margin-bottom: 12px; }
            #dropzone { width: 320px; height: 140px; background: #e2e8f0; }
        "#;
        let js = r#"
            globalThis.__picked = [];
            globalThis.__dragEvents = [];
            globalThis.__nativeDialog = null;

            const picker = document.createElement('input');
            picker.id = 'picker';
            picker.type = 'file';
            picker.multiple = true;
            picker.accept = '.md,.txt';
            picker.addEventListener('change', () => {
                globalThis.__picked = Array.from(picker.files).map((f) => f.path);
            });

            const dz = document.createElement('div');
            dz.id = 'dropzone';
            for (const t of ['dragenter', 'dragover', 'dragleave', 'drop']) {
                dz.addEventListener(t, (ev) => {
                    const files = Array.from(ev.dataTransfer.files).map((f) => f.path);
                    globalThis.__dragEvents.push({ type: ev.type, target: ev.target.id, files });
                });
            }

            document.body.appendChild(picker);
            document.body.appendChild(dz);

            Promise.all([
                window.__keelNative.openFileDialog({ title: 'Open Notes', multiple: true, filters: [['Markdown', ['md']]] }),
                window.__keelNative.saveFileDialog({ title: 'Save Note', defaultName: 'note.md' }),
            ]).then(([opened, saved]) => {
                globalThis.__nativeDialog = { opened, saved };
            });
        "#;
        std::fs::write(dir.join("bundle.js"), js).unwrap();
        std::fs::write(dir.join("bundle.css"), css).unwrap();

        let clipboard = Arc::new(MemoryClipboard::new());
        let dialogs = Arc::new(MockFileDialogRunner::new(
            vec!["/docs/readme.md".into(), "/docs/guide.txt".into()],
            Some("/docs/note.md".into()),
        ));
        let (ev_tx, ev_rx) = mpsc::channel();
        let host: Arc<dyn NativeHostBridge> = Arc::new(ShellNativeHostBridge::with_file_dialog_runner(
            PRIMARY_WINDOW_ID,
            clipboard,
            ShellSink::Channel(ev_tx.clone()),
            dialogs.clone(),
        ));

        let args = CliArgs {
            bundle_js: Some(dir.join("bundle.js")),
            bundle_css: Some(dir.join("bundle.css")),
            no_snapshot: true,
            width: 420,
            height: 300,
            width_set: true,
            height_set: true,
            dpr: 1.0,
            dpr_set: true,
            ..Default::default()
        };

        let (engine_tx, engine_rx) = mpsc::channel();
        let handle = spawn_engine_thread_with_config(
            EngineThreadConfig {
                window_id: PRIMARY_WINDOW_ID,
                args,
                devtools_port: None,
                offscreen: true,
                native_host: Some(host),
                bootstrap_js: None,
                inline_js: None,
                initial_dark: false,
            },
            engine_rx,
            ShellSink::Channel(ev_tx),
            Arc::new(AtomicBool::new(false)),
        );

        engine_tx.send(EngineMsg::BootInitial).unwrap();
        let _ = recv_scene_for(&ev_rx, PRIMARY_WINDOW_ID);

        // 1. Verify __keelNative.openFileDialog & saveFileDialog resolved cleanly via mock runner
        let native_res = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "eval", "code": "JSON.stringify(globalThis.__nativeDialog)" }),
        );
        let parsed: Value = serde_json::from_str(native_res["value"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["opened"], json!(["/docs/readme.md", "/docs/guide.txt"]));
        assert_eq!(parsed["saved"], "/docs/note.md");

        // 2. Click <input type="file"> -> triggers mock runner with accept filters & fires DOM change
        let clk = send_engine_dt(&engine_tx, json!({ "cmd": "click", "id": "picker" }));
        assert_eq!(clk["ok"], true);
        let picked = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "eval", "code": "JSON.stringify(globalThis.__picked)" }),
        );
        assert_eq!(picked["value"], r#"["/docs/readme.md","/docs/guide.txt"]"#);
        assert_eq!(dialogs.open_calls().len(), 2);
        assert_eq!(dialogs.save_calls().len(), 1);

        // 3. Dispatch EngineMsg::FileDrag (Enter -> Over -> Drop) onto #dropzone center
        let dz_box = send_engine_dt(&engine_tx, json!({ "cmd": "box", "id": "dropzone" }));
        let cx = (dz_box["rect"]["x"].as_f64().unwrap() + dz_box["rect"]["w"].as_f64().unwrap() * 0.5) as f32;
        let cy = (dz_box["rect"]["y"].as_f64().unwrap() + dz_box["rect"]["h"].as_f64().unwrap() * 0.5) as f32;

        let drag_paths = vec!["/Users/demo/photo.png".to_string()];
        engine_tx
            .send(EngineMsg::FileDrag {
                kind: DragEventKind::Enter,
                paths: drag_paths.clone(),
                x: cx,
                y: cy,
            })
            .unwrap();
        engine_tx
            .send(EngineMsg::FileDrag {
                kind: DragEventKind::Over,
                paths: drag_paths.clone(),
                x: cx,
                y: cy,
            })
            .unwrap();
        engine_tx
            .send(EngineMsg::FileDrag {
                kind: DragEventKind::Drop,
                paths: drag_paths,
                x: cx,
                y: cy,
            })
            .unwrap();

        let drag_log = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "eval", "code": "JSON.stringify(globalThis.__dragEvents)" }),
        );
        let events: Vec<Value> = serde_json::from_str(drag_log["value"].as_str().unwrap()).unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["type"], "dragenter");
        assert_eq!(events[0]["target"], "dropzone");
        assert_eq!(events[2]["type"], "drop");
        assert_eq!(events[2]["files"], json!(["/Users/demo/photo.png"]));

        // 4. DevTools `drop` command
        let dt_drop = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "drop", "paths": ["/tmp/spec.pdf"], "x": cx, "y": cy, "kind": "drop" }),
        );
        assert_eq!(dt_drop["ok"], true);
        let drag_log2 = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "eval", "code": "JSON.stringify(globalThis.__dragEvents.slice(-1)[0])" }),
        );
        let last_ev: Value = serde_json::from_str(drag_log2["value"].as_str().unwrap()).unwrap();
        assert_eq!(last_ev["type"], "drop");
        assert_eq!(last_ev["target"], "dropzone");
        assert_eq!(last_ev["files"], json!(["/tmp/spec.pdf"]));

        engine_tx.send(EngineMsg::Shutdown).unwrap();
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_menu_spec_construction_and_menu_action_dispatch_to_js() {
        use crate::os_native::{MemoryClipboard, MockFileDialogRunner, parse_accelerator};

        let dir = std::env::temp_dir().join(format!(
            "keel-shell-menu-test-{}-{}",
            std::process::id(),
            now_ms() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let js = r#"
            globalThis.__menuActions = [];
            const label = document.createElement('div');
            label.id = 'menu-status';
            label.textContent = 'idle';
            document.body.appendChild(label);

            window.addEventListener('keel:menu', (ev) => {
                globalThis.__menuActions.push(ev.detail.id);
                label.textContent = 'menu:' + ev.detail.id;
            });

            window.__keelNative.setMenu([
                {
                    id: 'file',
                    label: 'File',
                    submenu: [
                        { id: 'custom.export', label: 'Export PDF', accelerator: 'CmdOrCtrl+Shift+E', enabled: true }
                    ]
                }
            ]);
        "#;
        std::fs::write(dir.join("bundle.js"), js).unwrap();

        let (ev_tx, ev_rx) = mpsc::channel();
        let host: Arc<dyn NativeHostBridge> = Arc::new(ShellNativeHostBridge::with_file_dialog_runner(
            PRIMARY_WINDOW_ID,
            Arc::new(MemoryClipboard::new()),
            ShellSink::Channel(ev_tx.clone()),
            Arc::new(MockFileDialogRunner::new(Vec::new(), None)),
        ));

        let args = CliArgs {
            bundle_js: Some(dir.join("bundle.js")),
            no_snapshot: true,
            width: 360,
            height: 200,
            width_set: true,
            height_set: true,
            dpr: 1.0,
            dpr_set: true,
            ..Default::default()
        };

        let (engine_tx, engine_rx) = mpsc::channel();
        let handle = spawn_engine_thread_with_config(
            EngineThreadConfig {
                window_id: PRIMARY_WINDOW_ID,
                args,
                devtools_port: None,
                offscreen: true,
                native_host: Some(host),
                bootstrap_js: None,
                inline_js: None,
                initial_dark: false,
            },
            engine_rx,
            ShellSink::Channel(ev_tx),
            Arc::new(AtomicBool::new(false)),
        );

        engine_tx.send(EngineMsg::BootInitial).unwrap();

        // Collect SetNativeMenu and initial SceneReady
        let mut received_menu = None;
        let mut got_scene = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && (received_menu.is_none() || !got_scene) {
            match ev_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(ShellEvent::SetNativeMenu { window_id, items }) => {
                    assert_eq!(window_id, PRIMARY_WINDOW_ID);
                    received_menu = Some(items);
                }
                Ok(ShellEvent::SceneReady { window_id, .. }) if window_id == PRIMARY_WINDOW_ID => {
                    got_scene = true;
                }
                _ => {}
            }
        }
        let custom_items = received_menu.expect("expected SetNativeMenu from JS");
        let merged = merge_custom_menu_specs("Keel App", custom_items);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "app");
        assert_eq!(merged[1].id, "file");
        assert_eq!(merged[1].submenu[0].id, "custom.export");
        assert!(
            parse_accelerator(merged[1].submenu[0].accelerator.as_deref().unwrap()).is_some(),
            "custom menu accelerator must parse cleanly"
        );

        // Dispatch custom menu action to engine thread -> JS receives `keel:menu` & updates DOM + Scene
        engine_tx
            .send(EngineMsg::MenuAction("custom.export".into()))
            .unwrap();
        let _ = recv_scene_for(&ev_rx, PRIMARY_WINDOW_ID);

        let status = send_engine_dt(
            &engine_tx,
            json!({ "cmd": "eval", "code": "document.getElementById('menu-status').textContent" }),
        );
        assert_eq!(status["value"], "menu:custom.export");

        engine_tx.send(EngineMsg::Shutdown).unwrap();
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_window_two_live_engine_threads_post_message_and_secondary_close() {
        use crate::multi_window::{MultiWindowRouter, WindowMeta};
        use crate::os_native::{MemoryClipboard, MockFileDialogRunner};

        let dir = std::env::temp_dir().join(format!(
            "keel-shell-multiwin-test-{}-{}",
            std::process::id(),
            now_ms() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let primary_js = r#"
            globalThis.__received = [];
            window.addEventListener('message', (ev) => {
                globalThis.__received.push({ src: ev.sourceWindowId, data: ev.data });
            });
            globalThis.__openInspector = () => {
                const win = window.open('secondary.js', 'inspector', 'width=420,height=300,popover=yes,left=80,top=60');
                globalThis.__child = win;
                return win ? win.windowId : -1;
            };
        "#;
        let secondary_js = r#"
            globalThis.__childMsgs = [];
            window.addEventListener('message', (ev) => {
                globalThis.__childMsgs.push({ src: ev.sourceWindowId, data: ev.data });
                if (window.opener) {
                    window.opener.postMessage('pong:' + ev.data);
                }
            });
        "#;
        std::fs::write(dir.join("primary.js"), primary_js).unwrap();
        std::fs::write(dir.join("secondary.js"), secondary_js).unwrap();

        let clipboard = Arc::new(MemoryClipboard::new());
        let dialogs = Arc::new(MockFileDialogRunner::new(Vec::new(), None));
        let (shell_tx, shell_rx) = mpsc::channel::<ShellEvent>();

        let mut router = MultiWindowRouter::new();
        let primary_id = router.allocate_id();
        assert_eq!(primary_id, PRIMARY_WINDOW_ID);

        let (tx1, rx1) = mpsc::channel();
        let host1: Arc<dyn NativeHostBridge> = Arc::new(ShellNativeHostBridge::with_file_dialog_runner(
            primary_id,
            clipboard.clone(),
            ShellSink::Channel(shell_tx.clone()),
            dialogs.clone(),
        ));
        let handle1 = spawn_engine_thread_with_config(
            EngineThreadConfig {
                window_id: primary_id,
                args: CliArgs {
                    bundle_js: Some(dir.join("primary.js")),
                    no_snapshot: true,
                    width: 600,
                    height: 400,
                    width_set: true,
                    height_set: true,
                    dpr: 1.0,
                    dpr_set: true,
                    ..Default::default()
                },
                devtools_port: None,
                offscreen: true,
                native_host: Some(host1),
                bootstrap_js: Some(build_window_bootstrap_js(primary_id, None, None)),
                inline_js: None,
                initial_dark: false,
            },
            rx1,
            ShellSink::Channel(shell_tx.clone()),
            Arc::new(AtomicBool::new(false)),
        );
        router.register(
            WindowMeta {
                keel_id: primary_id,
                opener_id: None,
                is_primary: true,
                is_popover: false,
                title: "Primary".into(),
                url: String::new(),
            },
            tx1.clone(),
            Some(handle1),
        );

        tx1.send(EngineMsg::BootInitial).unwrap();
        let _ = recv_scene_for(&shell_rx, primary_id);

        // Trigger window.open() on primary asynchronously while our router thread handles ShellEvents!
        let (open_reply_tx, open_reply_rx) = mpsc::channel();
        tx1.send(EngineMsg::Devtools(DevRequest {
            cmd: "eval".into(),
            args: json!({ "cmd": "eval", "code": "globalThis.__openInspector()" }),
            reply: open_reply_tx,
        }))
        .unwrap();

        // Main-thread simulation: receive ShellEvent::OpenWindow, spawn real secondary engine thread!
        let secondary_id = loop {
            match shell_rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                ShellEvent::OpenWindow {
                    opener_window_id,
                    req,
                    reply,
                } => {
                    assert_eq!(opener_window_id, primary_id);
                    assert!(req.is_popover);
                    assert_eq!(req.x, Some(80.0));
                    assert_eq!(req.y, Some(60.0));

                    let cid = router.allocate_id();
                    let (tx2, rx2) = mpsc::channel();
                    let host2: Arc<dyn NativeHostBridge> =
                        Arc::new(ShellNativeHostBridge::with_file_dialog_runner(
                            cid,
                            clipboard.clone(),
                            ShellSink::Channel(shell_tx.clone()),
                            dialogs.clone(),
                        ));
                    let handle2 = spawn_engine_thread_with_config(
                        EngineThreadConfig {
                            window_id: cid,
                            args: CliArgs {
                                bundle_js: Some(dir.join("secondary.js")),
                                no_snapshot: true,
                                width: req.width as u32,
                                height: req.height as u32,
                                width_set: true,
                                height_set: true,
                                dpr: 1.0,
                                dpr_set: true,
                                ..Default::default()
                            },
                            devtools_port: None,
                            offscreen: true,
                            native_host: Some(host2),
                            bootstrap_js: Some(build_window_bootstrap_js(
                                cid,
                                Some(opener_window_id),
                                Some(&req),
                            )),
                            inline_js: None,
                            initial_dark: false,
                        },
                        rx2,
                        ShellSink::Channel(shell_tx.clone()),
                        Arc::new(AtomicBool::new(false)),
                    );
                    router.register(
                        WindowMeta {
                            keel_id: cid,
                            opener_id: Some(opener_window_id),
                            is_primary: false,
                            is_popover: req.is_popover,
                            title: req.title.clone(),
                            url: req.url.clone(),
                        },
                        tx2.clone(),
                        Some(handle2),
                    );
                    tx2.send(EngineMsg::BootInitial).unwrap();
                    let _ = reply.send(Ok(cid));
                    break cid;
                }
                _ => continue,
            }
        };

        let open_eval = open_reply_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(open_eval["value"], secondary_id.to_string());
        let _ = recv_scene_for(&shell_rx, secondary_id);
        assert_eq!(router.len(), 2);

        // Primary posts a message to secondary -> secondary receives it and posts reply back to primary!
        let _ = send_engine_dt(
            &tx1,
            json!({ "cmd": "eval", "code": "globalThis.__child.postMessage('hello-window-2')" }),
        );

        let mut routed_to_child = false;
        let mut routed_to_primary = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && (!routed_to_child || !routed_to_primary) {
            if let Ok(ShellEvent::PostWindowMessage {
                source_window_id,
                target_window_id,
                payload,
            }) = shell_rx.recv_timeout(Duration::from_millis(200))
            {
                assert!(router.route_window_message(source_window_id, target_window_id, payload));
                if target_window_id == secondary_id {
                    routed_to_child = true;
                } else if target_window_id == primary_id {
                    routed_to_primary = true;
                }
            }
        }
        assert!(routed_to_child, "message primary -> secondary must route");
        assert!(routed_to_primary, "reply secondary -> primary must route");

        let primary_msgs = send_engine_dt(
            &tx1,
            json!({ "cmd": "eval", "code": "JSON.stringify(globalThis.__received)" }),
        );
        let p_arr: Vec<Value> = serde_json::from_str(primary_msgs["value"].as_str().unwrap()).unwrap();
        assert_eq!(p_arr.len(), 1);
        assert_eq!(p_arr[0]["src"], secondary_id);
        assert_eq!(p_arr[0]["data"], "pong:hello-window-2");

        // Close secondary window -> shuts down ONLY secondary, notifies primary, primary stays alive!
        let closed = router.close_window(secondary_id);
        assert!(closed.is_some());
        assert_eq!(router.len(), 1);
        assert_eq!(router.focused_id(), Some(primary_id));

        let child_closed_flag = send_engine_dt(
            &tx1,
            json!({ "cmd": "eval", "code": "globalThis.__child.closed" }),
        );
        assert_eq!(child_closed_flag["value"], "true");

        // Shutdown primary cleanly
        router.shutdown_all();
        assert!(router.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_snapshot_falls_back_to_fresh_boot_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "keel_stale_snap_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let stale_snap = dir.join("stale.snapshot");
        std::fs::write(&stale_snap, b"OLD_LEGACY_SNAPSHOT_BYTES_0123456789").unwrap();

        let (mut engine, metrics) = KeelEngine::boot_from_sources(
            None,
            Some("const el = document.createElement('div'); el.id = 'ok'; el.textContent = 'fallback-ok'; document.body.appendChild(el);"),
            "test.js",
            None,
            800.0,
            600.0,
            1.0,
            Some(&stale_snap),
        )
        .expect("stale snapshot must gracefully fall back to fresh boot");

        assert!(!metrics.used_snapshot, "should fall back to fresh boot");
        let text = engine
            .eval_string("document.getElementById('ok').textContent", "check.js")
            .unwrap();
        assert_eq!(text, "fallback-ok");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
