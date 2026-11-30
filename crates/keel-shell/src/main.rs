use keel_dom::Dom;
use keel_js::{JsRuntime, KeyEventInit, V8Runtime};
use keel_layout::{TextContext, hit_test, layout_document};
use keel_render::GpuRenderer;
use keel_style::StyleEngine;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Modifiers, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::window::{Window, WindowId};

enum HeadlessAction {
    ClickId(String),
    Key(String),
}

struct CliArgs {
    bundle_js: Option<PathBuf>,
    bundle_css: Option<PathBuf>,
    snapshot: Option<PathBuf>,
    no_snapshot: bool,
    headless: bool,
    offscreen: Option<PathBuf>,
    actions: Vec<HeadlessAction>,
    bench: bool,
    width: u32,
    height: u32,
    dpr: f32,
}

fn parse_args() -> CliArgs {
    let mut args = std::env::args().skip(1);
    let mut out = CliArgs {
        bundle_js: None,
        bundle_css: None,
        snapshot: None,
        no_snapshot: false,
        headless: false,
        offscreen: None,
        actions: Vec::new(),
        bench: false,
        width: 1120,
        height: 740,
        dpr: 2.0,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bundle" => out.bundle_js = args.next().map(PathBuf::from),
            "--css" => out.bundle_css = args.next().map(PathBuf::from),
            "--snapshot" => out.snapshot = args.next().map(PathBuf::from),
            "--no-snapshot" => out.no_snapshot = true,
            "--headless" => out.headless = true,
            "--offscreen" => out.offscreen = args.next().map(PathBuf::from),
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
                }
            }
            "--height" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    out.height = v;
                }
            }
            "--dpr" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    out.dpr = v;
                }
            }
            _ => {}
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
}

impl KeelEngine {
    fn boot(args: &CliArgs) -> Result<(Self, BootMetrics), String> {
        let t_total = Instant::now();
        let mut dom = Dom::new();
        let width = args.width as f32;
        let height = args.height as f32;
        let mut style = StyleEngine::new(dom.shared_lock.clone(), width, height, args.dpr);
        let mut text = TextContext::new();

        let t_css = Instant::now();
        if let Some(ref css_path) = args.bundle_css {
            let css = std::fs::read_to_string(css_path)
                .map_err(|e| format!("failed to read {}: {e}", css_path.display()))?;
            style.add_author_stylesheet(&css);
        }
        let css_parse_ms = t_css.elapsed().as_secs_f64() * 1000.0;

        let t_v8 = Instant::now();
        let resolved_snapshot = if args.no_snapshot {
            None
        } else if let Some(ref p) = args.snapshot {
            Some(p.clone())
        } else {
            // Auto-discover `<bundle_dir>/snapshot.bin` or `<exe_dir>/keel-base.snapshot` if present.
            args.bundle_js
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

        let mut js = if let Some(ref snap_path) = resolved_snapshot {
            let bytes = std::fs::read(snap_path)
                .map_err(|e| format!("failed to read snapshot {}: {e}", snap_path.display()))?;
            V8Runtime::from_snapshot_owned(bytes, &mut dom, width, height, args.dpr)?
        } else {
            V8Runtime::new(&mut dom, width, height, args.dpr)?
        };
        let v8_boot_ms = t_v8.elapsed().as_secs_f64() * 1000.0;

        let t_eval = Instant::now();
        if let Some(ref js_path) = args.bundle_js {
            let code = std::fs::read_to_string(js_path)
                .map_err(|e| format!("failed to read {}: {e}", js_path.display()))?;
            js.with_layout_context(&mut style, &mut text, width, height, |rt| {
                rt.eval(&mut dom, &code, &js_path.to_string_lossy())?;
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
        let used_snapshot = resolved_snapshot.is_some();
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
                dpr: args.dpr,
                last_gen,
            },
            metrics,
        ))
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
            self.style.resolve(&mut self.dom);
            layout_document(&mut self.dom, &mut self.text, self.width, self.height);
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

    fn dispatch_key(&mut self, event_type: &str, init: &KeyEventInit<'_>) -> bool {
        let w = self.width;
        let h = self.height;
        let dom = &mut self.dom;
        let style = &mut self.style;
        let text = &mut self.text;
        let res = self.js.with_layout_context(style, text, w, h, |rt| {
            rt.dispatch_keyboard(dom, event_type, init)
        });
        if let Err(e) = res {
            eprintln!("[keel] key handler error: {e}");
        }
        self.sync_if_dirty()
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

fn create_headless_gpu() -> (wgpu::Device, wgpu::Queue) {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .expect("wgpu adapter");
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        .expect("wgpu device")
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
                engine.dispatch_key("keydown", &init);
                engine.dispatch_key("keyup", &init);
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

    if args.bench {
        if let (Some(btn), Some(renderer)) = (
            engine.dom.get_element_by_id("btn-increment"),
            renderer_opt.as_mut(),
        ) {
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
    args: CliArgs,
    window: Option<Arc<Window>>,
    surface: Option<wgpu::Surface<'static>>,
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    config: Option<wgpu::SurfaceConfiguration>,
    renderer: Option<GpuRenderer>,
    engine: Option<KeelEngine>,
    cursor: (f32, f32),
    modifiers: Modifiers,
}

impl ApplicationHandler for WindowedApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("Keel Native Web Engine")
            .with_inner_size(LogicalSize::new(self.args.width, self.args.height));
        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
        let dpr = window.scale_factor() as f32;
        let phys = window.inner_size();
        self.args.dpr = dpr;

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
        let (engine, m) = KeelEngine::boot(&self.args).expect("boot keel engine");
        println!(
            "[keel] booted in {:.1} ms (v8={:.1}ms react={:.1}ms stylo={:.1}ms layout={:.1}ms)",
            m.total_ms, m.v8_boot_ms, m.js_eval_ms, m.style_ms, m.layout_ms
        );

        window.request_redraw();
        self.window = Some(window);
        self.surface = Some(surface);
        self.device = Some(device);
        self.queue = Some(queue);
        self.config = Some(config);
        self.renderer = Some(renderer);
        self.engine = Some(engine);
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
                    &mut self.engine,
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
                if let (Some(engine), Some(win)) = (&mut self.engine, &self.window) {
                    let dirty = match state {
                        ElementState::Pressed => {
                            engine.pointer_down_at(self.cursor.0, self.cursor.1, btn)
                        }
                        ElementState::Released => {
                            engine.pointer_up_at(self.cursor.0, self.cursor.1, btn)
                        }
                    };
                    if dirty {
                        win.request_redraw();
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
                    if let (Some(engine), Some(win)) = (&mut self.engine, &self.window) {
                        if engine.dispatch_key(ev_type, &init) {
                            win.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::RedrawRequested => {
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
                    &mut self.engine,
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
                }
            }
            _ => {}
        }
    }
}

fn main() {
    let args = parse_args();
    if args.offscreen.is_some() || args.bench || args.headless {
        if let Err(e) = run_headless(&args) {
            eprintln!("[keel] error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let event_loop = EventLoop::new().expect("event loop");
    let mut app = WindowedApp {
        args,
        window: None,
        surface: None,
        device: None,
        queue: None,
        config: None,
        renderer: None,
        engine: None,
        cursor: (0.0, 0.0),
        modifiers: Modifiers::default(),
    };
    event_loop.run_app(&mut app).expect("run app");
}
