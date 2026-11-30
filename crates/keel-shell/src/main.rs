use keel_dom::Dom;
use keel_js::{JsRuntime, V8Runtime};
use keel_layout::{TextContext, hit_test, layout_document};
use keel_render::GpuRenderer;
use keel_style::StyleEngine;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::window::{Window, WindowId};

struct CliArgs {
    bundle_js: Option<PathBuf>,
    bundle_css: Option<PathBuf>,
    offscreen: Option<PathBuf>,
    click_ids: Vec<String>,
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
        offscreen: None,
        click_ids: Vec::new(),
        bench: false,
        width: 1120,
        height: 740,
        dpr: 2.0,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bundle" => out.bundle_js = args.next().map(PathBuf::from),
            "--css" => out.bundle_css = args.next().map(PathBuf::from),
            "--offscreen" => out.offscreen = args.next().map(PathBuf::from),
            "--click-id" => {
                if let Some(id) = args.next() {
                    out.click_ids.push(id);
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
        let mut style = StyleEngine::new(
            dom.shared_lock.clone(),
            args.width as f32,
            args.height as f32,
            args.dpr,
        );

        let t_css = Instant::now();
        if let Some(ref css_path) = args.bundle_css {
            let css = std::fs::read_to_string(css_path)
                .map_err(|e| format!("failed to read {}: {e}", css_path.display()))?;
            style.add_author_stylesheet(&css);
        }
        let css_parse_ms = t_css.elapsed().as_secs_f64() * 1000.0;

        let t_v8 = Instant::now();
        let mut js = V8Runtime::new(&mut dom, args.width as f32, args.height as f32, args.dpr)?;
        let v8_boot_ms = t_v8.elapsed().as_secs_f64() * 1000.0;

        let t_eval = Instant::now();
        if let Some(ref js_path) = args.bundle_js {
            let code = std::fs::read_to_string(js_path)
                .map_err(|e| format!("failed to read {}: {e}", js_path.display()))?;
            js.eval(&mut dom, &code, &js_path.to_string_lossy())?;
            js.tick(&mut dom)?;
        }
        let js_eval_ms = t_eval.elapsed().as_secs_f64() * 1000.0;

        let t_style = Instant::now();
        style.resolve(&mut dom);
        let style_ms = t_style.elapsed().as_secs_f64() * 1000.0;

        let t_layout = Instant::now();
        let mut text = TextContext::new();
        layout_document(&mut dom, &mut text, args.width as f32, args.height as f32);
        let layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;

        let last_gen = dom.generation;
        let metrics = BootMetrics {
            css_parse_ms,
            v8_boot_ms,
            js_eval_ms,
            style_ms,
            layout_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        };
        Ok((
            Self {
                dom,
                style,
                text,
                js,
                width: args.width as f32,
                height: args.height as f32,
                dpr: args.dpr,
                last_gen,
            },
            metrics,
        ))
    }

    fn sync_if_dirty(&mut self) -> bool {
        let _ = self.js.tick(&mut self.dom);
        if self.dom.generation == self.last_gen {
            return false;
        }
        self.style.resolve(&mut self.dom);
        layout_document(&mut self.dom, &mut self.text, self.width, self.height);
        self.last_gen = self.dom.generation;
        true
    }

    fn click_at(&mut self, x: f32, y: f32) -> bool {
        if let Some(target) = hit_test(&self.dom, x, y) {
            if let Err(e) = self
                .js
                .dispatch_pointer(&mut self.dom, "click", target, x, y, 0)
            {
                eprintln!("[keel] click handler error: {e}");
            }
            return self.sync_if_dirty();
        }
        false
    }
}

struct BootMetrics {
    css_parse_ms: f64,
    v8_boot_ms: f64,
    js_eval_ms: f64,
    style_ms: f64,
    layout_ms: f64,
    total_ms: f64,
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
    let t_gpu_init = Instant::now();
    let (device, queue) = create_headless_gpu();
    let mut renderer = GpuRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    let gpu_init_ms = t_gpu_init.elapsed().as_secs_f64() * 1000.0;

    for click_id in &args.click_ids {
        if let Some(nid) = engine.dom.get_element_by_id(click_id) {
            let r = engine.dom.get_bounding_client_rect(nid);
            let cx = r.x + r.width * 0.5;
            let cy = r.y + r.height * 0.5;
            engine.click_at(cx, cy);
        } else {
            eprintln!("[keel] --click-id '{click_id}' not found");
        }
    }

    let t_scene = Instant::now();
    let scene = renderer.build_scene(&engine.dom, &engine.text, engine.dpr);
    let scene_ms = t_scene.elapsed().as_secs_f64() * 1000.0;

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
    let render_ms = t_png.elapsed().as_secs_f64() * 1000.0;

    println!("=== Keel v0 Boot & Frame Metrics ===");
    println!("  DOM nodes     : {}", engine.dom.nodes.len());
    println!("  GPU instances : {} quads, {} glyphs (2 draw calls)", scene.quads.len(), scene.glyphs.len());
    println!("  CSS parse     : {:.2} ms", m.css_parse_ms);
    println!("  V8 boot+DOM   : {:.2} ms", m.v8_boot_ms);
    println!("  React eval    : {:.2} ms", m.js_eval_ms);
    println!("  Stylo resolve : {:.2} ms", m.style_ms);
    println!("  Taffy+Parley  : {:.2} ms", m.layout_ms);
    println!("  GPU init      : {:.2} ms", gpu_init_ms);
    println!("  Scene build   : {:.2} ms", scene_ms);
    println!("  Offscreen PNG : {:.2} ms", render_ms);
    println!("  Total (no GPU): {:.2} ms", m.total_ms);

    if let Some(counter) = engine.dom.get_element_by_id("counter-value") {
        println!("  #counter-value: {:?}", engine.dom.collect_text(counter));
    }

    if args.bench {
        if let Some(btn) = engine.dom.get_element_by_id("btn-increment") {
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
            println!("  p50: {:.3} ms | p95: {:.3} ms | min: {:.3} ms", p50, p95, samples[0]);
            if let Some(counter) = engine.dom.get_element_by_id("counter-value") {
                println!("  #counter-value after bench: {:?}", engine.dom.collect_text(counter));
            }
        }
    }

    Ok(())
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
}

impl ApplicationHandler for WindowedApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("Keel Native Web Engine (v0)")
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
                    layout_document(&mut engine.dom, &mut engine.text, engine.width, engine.height);
                    win.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(win) = &self.window {
                    let dpr = win.scale_factor() as f32;
                    self.cursor = (position.x as f32 / dpr, position.y as f32 / dpr);
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                if let (Some(engine), Some(win)) = (&mut self.engine, &self.window) {
                    if engine.click_at(self.cursor.0, self.cursor.1) {
                        win.request_redraw();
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
    if args.offscreen.is_some() || args.bench {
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
    };
    event_loop.run_app(&mut app).expect("run app");
}
