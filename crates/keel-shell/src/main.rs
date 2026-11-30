mod a11y;
mod devtools;
mod hmr;
mod inspect;
mod platform;
mod scroll_physics;

use crate::devtools::{DevRequest, DevtoolsSink};
use crate::hmr::{HmrRecord, Manifest, now_ms, refresh_error_message};
use keel_dom::Dom;
use keel_js::{JsRuntime, KeyEventInit, V8Runtime};
use keel_layout::{TextContext, hit_test, layout_document};
use keel_render::{GpuRenderer, write_png};
use keel_style::StyleEngine;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Modifiers, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::window::{Window, WindowId};

pub enum UserEvent {
    ManifestChanged,
    Devtools(DevRequest),
    OffscreenFrame,
    #[allow(dead_code)]
    Shutdown,
}

enum HeadlessAction {
    ClickId(String),
    Key(String),
}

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
}

impl KeelEngine {
    fn boot(args: &CliArgs) -> Result<(Self, BootMetrics), String> {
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
        let (js_src, js_name) = match js_path {
            Some(ref p) => (
                Some(
                    std::fs::read_to_string(p)
                        .map_err(|e| format!("failed to read {}: {e}", p.display()))?,
                ),
                p.to_string_lossy().into_owned(),
            ),
            None => (None, "bundle.js".to_string()),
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

        Self::boot_from_sources(
            vendor_src.as_deref(),
            js_src.as_deref(),
            &js_name,
            css_src.as_deref(),
            args.width as f32,
            args.height as f32,
            args.dpr,
            resolved_snapshot.as_deref(),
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
        let t_total = Instant::now();
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), width, height, dpr);
        let mut text = TextContext::new();

        let t_css = Instant::now();
        if let Some(css) = css_src {
            style.set_bundle_stylesheet(css);
        }
        let css_parse_ms = t_css.elapsed().as_secs_f64() * 1000.0;

        let t_v8 = Instant::now();
        let mut js = if let Some(snap_path) = snapshot_path {
            let bytes = std::fs::read(snap_path)
                .map_err(|e| format!("failed to read snapshot {}: {e}", snap_path.display()))?;
            V8Runtime::from_snapshot_owned(bytes, &mut dom, width, height, dpr)?
        } else {
            V8Runtime::new(&mut dom, width, height, dpr)?
        };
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
            layout_document(&mut dom, &mut text, width, height);
            js.mark_layout_generation(dom.generation);
        }

        let last_gen = dom.generation;
        let used_snapshot = snapshot_path.is_some();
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
            },
            metrics,
        ))
    }

    /// Zero-JS-touch CSS hot swap via Stylo stylesheet replacement.
    fn apply_css_hot_swap(&mut self, css: &str) {
        self.style.set_bundle_stylesheet(css);
        self.dom.mark_all_dirty();
        let t_style = Instant::now();
        self.style.resolve(&mut self.dom);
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

    fn drain_engine_logs(&mut self) {
        if let Some(engine) = self.engine.as_mut() {
            let logs = engine.js.take_logs();
            self.diagnostics.push_logs(logs);
        }
    }

    fn boot_initial(&mut self) -> Result<bool, String> {
        if self.args.bundle_dir.is_some() {
            Ok(self.load_manifest())
        } else {
            let (engine, m) = KeelEngine::boot(&self.args)?;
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
            match KeelEngine::boot_from_sources(
                vendor.as_deref(),
                Some(&bundle),
                &js_file,
                css_to_use,
                width,
                height,
                dpr,
                None,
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
                        match KeelEngine::boot_from_sources(
                            vendor.as_deref(),
                            Some(&bundle),
                            &js_file,
                            css_to_use,
                            width,
                            height,
                            dpr,
                            None,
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
                match renderer
                    .capture_rgba(device, queue, &scene, w, h, engine.dpr)
                    .and_then(|(pw, ph, rgba)| {
                        write_png(Path::new(&path), pw, ph, &rgba).map(|()| (pw, ph))
                    }) {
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
                let script = format!(
                    "(function(tid){{var s=[document.body];while(s.length){{var n=s.pop();if(n&&n._id===tid){{if(typeof n.focus==='function')n.focus();return true;}}for(var c=n&&n.firstElementChild;c;c=c.nextElementSibling)s.push(c);}}return false;}})({id})"
                );
                let _ = engine.eval_string(&script, "keel://devtools-focus");
                engine.dom.set_focus(Some(id));
                let _ = engine.sync_if_dirty();
                let focused = engine.dom.active_element;
                self.drain_engine_logs();
                (json!({ "ok": true, "focused": focused }), true)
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
            other => (
                json!({ "ok": false, "error": format!("unknown command `{other}`") }),
                false,
            ),
        }
    }
}

fn create_headless_gpu_opt() -> Option<(wgpu::Device, wgpu::Queue, String)> {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .ok()?;
    let info = adapter.get_info();
    let adapter_info = format!("{} ({:?})", info.name, info.backend);
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
    Some((device, queue, adapter_info))
}

fn create_headless_gpu() -> (wgpu::Device, wgpu::Queue) {
    let (device, queue, _) = create_headless_gpu_opt().expect("wgpu headless adapter/device");
    (device, queue)
}

fn spawn_stdin_watcher(sink: DevtoolsSink) {
    std::thread::Builder::new()
        .name("keel-stdin-watch".into())
        .spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                if line.is_err() || !matches!(&sink, DevtoolsSink::EventLoop(_) | DevtoolsSink::Channel(_)) {
                    break;
                }
                let ok = match &sink {
                    DevtoolsSink::EventLoop(p) => p.send_event(UserEvent::ManifestChanged).is_ok(),
                    DevtoolsSink::Channel(tx) => tx.send(UserEvent::ManifestChanged).is_ok(),
                };
                if !ok {
                    break;
                }
            }
        })
        .expect("spawn stdin-watch thread");
}

fn run_headless(args: &CliArgs) -> Result<(), String> {
    let (mut engine, m) = KeelEngine::boot(args)?;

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

    let need_gpu = args.offscreen.is_some() || args.bench;
    let mut gpu_init_ms = 0.0;
    let mut scene_ms = 0.0;
    let mut render_ms = 0.0;
    let mut quad_count = 0usize;
    let mut glyph_count = 0usize;
    let mut draw_calls = 0usize;
    let mut renderer_opt = None;

    if need_gpu {
        let t_gpu_init = Instant::now();
        let (device, queue) = create_headless_gpu();
        let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        gpu_init_ms = t_gpu_init.elapsed().as_secs_f64() * 1000.0;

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
    adapter_info: String,
}

impl OffscreenGpu {
    fn try_new() -> Option<Self> {
        let (device, queue, adapter_info) = create_headless_gpu_opt()?;
        let renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        Some(Self {
            device,
            queue,
            renderer,
            adapter_info,
        })
    }
}

/// Runs headless/offscreen + DevTools TCP server without needing a GUI window.
fn run_offscreen_server(
    args: CliArgs,
    tx: mpsc::Sender<UserEvent>,
    rx: mpsc::Receiver<UserEvent>,
    bound_port: u16,
) -> Result<(), String> {
    let mut gpu = OffscreenGpu::try_new();
    let mut core = ShellCore::new(args, Some(bound_port), true);
    if let Some(ref g) = gpu {
        core.gpu_info = Some(g.adapter_info.clone());
    }

    let _watcher = if let Some(ref dir) = core.args.bundle_dir {
        let _ = std::fs::create_dir_all(dir);
        let watch_tx = tx.clone();
        platform::watch_manifest(dir, move || {
            let _ = watch_tx.send(UserEvent::ManifestChanged);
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
        if let Some(g) = gpu.as_mut() {
            let scene = g.renderer.build_scene(&engine.dom, &engine.text, engine.dpr);
            let w = engine.width.round().max(1.0) as u32;
            let h = engine.height.round().max(1.0) as u32;
            if let Ok((pw, ph, rgba)) =
                g.renderer
                    .capture_rgba(&g.device, &g.queue, &scene, w, h, engine.dpr)
            {
                if !*saved
                    && let Some(ref path) = core.args.offscreen
                {
                    if let Err(e) = write_png(path, pw, ph, &rgba) {
                        eprintln!("[keel] offscreen png {}: {e}", path.display());
                    } else {
                        *saved = true;
                    }
                }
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
            Ok(UserEvent::ManifestChanged) => {
                if core.load_manifest() {
                    render_offscreen(&mut core, &mut gpu, &mut offscreen_saved);
                }
            }
            Ok(UserEvent::OffscreenFrame) => {
                render_offscreen(&mut core, &mut gpu, &mut offscreen_saved);
            }
            Ok(UserEvent::Devtools(req)) => {
                let gpu_ref = gpu
                    .as_mut()
                    .map(|g| (&g.device, &g.queue, &mut g.renderer));
                let (response, dirty) = core.handle_devtools(&req, gpu_ref);
                let _ = req.reply.send(response);
                if dirty {
                    render_offscreen(&mut core, &mut gpu, &mut offscreen_saved);
                }
            }
            Ok(UserEvent::Shutdown) => break,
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

struct WindowedApp {
    core: ShellCore,
    window: Option<Arc<Window>>,
    surface: Option<wgpu::Surface<'static>>,
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    config: Option<wgpu::SurfaceConfiguration>,
    renderer: Option<GpuRenderer>,
    cursor: (f32, f32),
    modifiers: Modifiers,
}

impl WindowedApp {
    fn request_redraw(&self) {
        if let Some(win) = &self.window {
            win.request_redraw();
        }
    }
}

impl ApplicationHandler<UserEvent> for WindowedApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let title = self
            .core
            .args
            .title
            .clone()
            .unwrap_or_else(|| "Keel Native Web Engine".to_string());
        let attrs = Window::default_attributes()
            .with_title(title)
            .with_inner_size(LogicalSize::new(
                self.core.args.width,
                self.core.args.height,
            ));
        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
        let dpr = if self.core.args.dpr_set {
            self.core.args.dpr
        } else {
            window.scale_factor() as f32
        };
        let phys = window.inner_size();
        self.core.args.dpr = dpr;

        let instance = wgpu::Instance::default();
        let surface = instance
            .create_surface(Arc::clone(&window))
            .expect("create surface");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .expect("adapter");
        let info = adapter.get_info();
        self.core.gpu_info = Some(format!("{} ({:?})", info.name, info.backend));
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("device");
        let mut config = surface
            .get_default_config(&adapter, phys.width.max(1), phys.height.max(1))
            .expect("surface default config");
        let caps = surface.get_capabilities(&adapter);
        if let Some(f) = caps.formats.iter().copied().find(|f| !f.is_srgb()) {
            config.format = f;
        }
        let format = config.format;
        surface.configure(&device, &config);

        let renderer = GpuRenderer::new(&device, format);
        self.window = Some(window);
        self.surface = Some(surface);
        self.device = Some(device);
        self.queue = Some(queue);
        self.config = Some(config);
        self.renderer = Some(renderer);

        if let Err(e) = self.core.boot_initial() {
            eprintln!("[keel] initial boot error: {e}");
        }
        self.request_redraw();
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::ManifestChanged => {
                if self.core.load_manifest() {
                    self.request_redraw();
                }
            }
            UserEvent::Devtools(req) => {
                let gpu_ref = match (&self.device, &self.queue, &mut self.renderer) {
                    (Some(d), Some(q), Some(r)) => Some((d, q, r)),
                    _ => None,
                };
                let (response, dirty) = self.core.handle_devtools(&req, gpu_ref);
                let _ = req.reply.send(response);
                if dirty {
                    self.request_redraw();
                }
            }
            UserEvent::OffscreenFrame | UserEvent::Shutdown => {}
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods;
            }
            WindowEvent::Resized(size) => {
                if let (Some(surface), Some(device), Some(config), Some(engine), Some(win)) = (
                    &self.surface,
                    &self.device,
                    &mut self.config,
                    &mut self.core.engine,
                    &self.window,
                ) {
                    config.width = size.width.max(1);
                    config.height = size.height.max(1);
                    surface.configure(device, config);
                    let dpr = win.scale_factor() as f32;
                    engine.width = size.width as f32 / dpr;
                    engine.height = size.height as f32 / dpr;
                    engine.dpr = dpr;
                    engine.style.set_viewport(engine.width, engine.height, dpr);
                    engine.style.resolve(&mut engine.dom);
                    layout_document(
                        &mut engine.dom,
                        &mut engine.text,
                        engine.width,
                        engine.height,
                    );
                    let _ = engine
                        .js
                        .notify_viewport_resize(&mut engine.dom, engine.width, engine.height, dpr);
                    engine.sync_if_dirty();
                    win.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(win) = &self.window {
                    let dpr = win.scale_factor() as f32;
                    self.cursor = (position.x as f32 / dpr, position.y as f32 / dpr);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let btn = match button {
                    MouseButton::Left => 0,
                    MouseButton::Middle => 1,
                    MouseButton::Right => 2,
                    _ => 0,
                };
                if let Some(engine) = &mut self.core.engine {
                    let dirty = match state {
                        ElementState::Pressed => {
                            engine.pointer_down_at(self.cursor.0, self.cursor.1, btn)
                        }
                        ElementState::Released => {
                            engine.pointer_up_at(self.cursor.0, self.cursor.1, btn)
                        }
                    };
                    self.core.drain_engine_logs();
                    if dirty {
                        self.request_redraw();
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let (key, code) = map_winit_key(&event.logical_key, &event.physical_key);
                if !key.is_empty() {
                    let ev_type = match event.state {
                        ElementState::Pressed => "keydown",
                        ElementState::Released => "keyup",
                    };
                    let state = self.modifiers.state();
                    let init = KeyEventInit {
                        key: &key,
                        code: &code,
                        shift: state.shift_key(),
                        ctrl: state.control_key(),
                        alt: state.alt_key(),
                        meta: state.super_key(),
                        repeat: event.repeat,
                    };
                    if let Some(engine) = &mut self.core.engine {
                        match engine.dispatch_key(ev_type, &init) {
                            Ok(dirty) => {
                                self.core.drain_engine_logs();
                                if dirty {
                                    self.request_redraw();
                                }
                            }
                            Err(e) => {
                                eprintln!("[keel] key handler error: {e}");
                                self.core.diagnostics.push_js_error("key", &e);
                                self.core.drain_engine_logs();
                            }
                        }
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                let t = Instant::now();
                if let (
                    Some(surface),
                    Some(device),
                    Some(queue),
                    Some(renderer),
                    Some(engine),
                ) = (
                    &self.surface,
                    &self.device,
                    &self.queue,
                    &mut self.renderer,
                    &mut self.core.engine,
                ) {
                    let frame = match surface.get_current_texture() {
                        wgpu::CurrentSurfaceTexture::Success(tex) => tex,
                        _ => return,
                    };
                    let view = frame
                        .texture
                        .create_view(&wgpu::TextureViewDescriptor::default());
                    let scene = renderer.build_scene(&engine.dom, &engine.text, engine.dpr);
                    renderer.render_to_view(
                        device,
                        queue,
                        &view,
                        &scene,
                        engine.width,
                        engine.height,
                    );
                    queue.present(frame);
                    self.core.stamp_presented();
                    self.core
                        .metrics
                        .record_frame(t.elapsed().as_secs_f64() * 1000.0);
                }
            }
            _ => {}
        }
    }
}

fn main() {
    let args = parse_args();

    // Offscreen/Headless + DevTools TCP server mode (no GUI window required).
    if let Some(port) = args.devtools_port
        && (args.offscreen.is_some() || args.headless)
    {
        let (tx, rx) = mpsc::channel::<UserEvent>();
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

    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .expect("event loop");
    let proxy = event_loop.create_proxy();

    let _watcher = if let Some(ref dir) = args.bundle_dir {
        let _ = std::fs::create_dir_all(dir);
        let watch_proxy = proxy.clone();
        platform::watch_manifest(dir, move || {
            let _ = watch_proxy.send_event(UserEvent::ManifestChanged);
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

    let mut app = WindowedApp {
        core: ShellCore::new(args, devtools_port, false),
        window: None,
        surface: None,
        device: None,
        queue: None,
        config: None,
        renderer: None,
        cursor: (0.0, 0.0),
        modifiers: Modifiers::default(),
    };
    event_loop.run_app(&mut app).expect("run app");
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

        let (tx, rx) = mpsc::channel::<UserEvent>();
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
        tx.send(UserEvent::ManifestChanged).unwrap();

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
        tx.send(UserEvent::ManifestChanged).unwrap();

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
        tx.send(UserEvent::ManifestChanged).unwrap();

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

        let _ = tx.send(UserEvent::Shutdown);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
