use std::any::Any;
use std::cell::Cell;
use std::io::Write;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use anyrender::{RenderContext, WindowRenderer};
use blitz_dom::{BaseDocument, DocumentConfig, StyleThreading};
use blitz_shell::{
    BlitzApplication, BlitzShellEvent, BlitzShellProxy, View, WindowConfig,
    create_default_event_loop,
};
use blitz_traits::events::{
    BlitzPointerEvent, BlitzPointerId, MouseEventButton, MouseEventButtons, PointerCoords,
    PointerDetails, UiEvent,
};
use blitz_traits::net::NetProvider;
use dioxus_history::{History, MemoryHistory};
use dioxus_native::prelude::*;
use dioxus_native::{
    Color, DioxusDocument, DioxusNativeWindowRenderer, LogicalSize, RendererOptions,
    WindowAttributes, winit,
};
use winit::application::ApplicationHandler;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::WindowId;

#[cfg(target_os = "macos")]
use winit::platform::macos::ApplicationHandlerExtMacOS;

const APP_CSS: &str = include_str!("app.css");
const VIEWPORT_W: f64 = 960.0;
const VIEWPORT_H: f64 = 680.0;

#[cfg(feature = "cpu-softbuffer")]
const BACKEND_NAME: &str = "vello-cpu-softbuffer";
#[cfg(all(feature = "gpu", not(feature = "cpu-softbuffer")))]
const BACKEND_NAME: &str = "vello-gpu";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Metrics,
    Items,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Overview, Tab::Metrics, Tab::Items];

    fn as_str(self) -> &'static str {
        match self {
            Tab::Overview => "overview",
            Tab::Metrics => "metrics",
            Tab::Items => "items",
        }
    }

    fn upper(self) -> &'static str {
        match self {
            Tab::Overview => "OVERVIEW",
            Tab::Metrics => "METRICS",
            Tab::Items => "ITEMS",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct BenchItem {
    id: usize,
    title: String,
    status: &'static str,
}

struct KpiCard {
    label: &'static str,
    value: &'static str,
    detail: &'static str,
}

const KPI_CARDS: [KpiCard; 3] = [
    KpiCard {
        label: "Architecture",
        value: "React 18",
        detail: "Identical TSX + CSS bundle",
    },
    KpiCard {
        label: "Viewport",
        value: "960 x 680",
        detail: "Fixed desktop benchmark layout",
    },
    KpiCard {
        label: "Workload",
        value: "Interactive",
        detail: "Click state + list + tabs",
    },
];

fn initial_items() -> Vec<BenchItem> {
    vec![
        BenchItem {
            id: 1,
            title: "Render KPI summary grid with typography & borders".to_string(),
            status: "READY",
        },
        BenchItem {
            id: 2,
            title: "Switch tabs and update active status badge".to_string(),
            status: "READY",
        },
        BenchItem {
            id: 3,
            title: "Dispatch click to #btn-increment and commit state".to_string(),
            status: "READY",
        },
        BenchItem {
            id: 4,
            title: "Append dynamic list row with flex layout".to_string(),
            status: "PENDING",
        },
    ]
}

fn app() -> Element {
    let mut count = use_signal(|| 0usize);
    let mut tab = use_signal(|| Tab::Overview);
    let mut items = use_signal(initial_items);

    let add_item = move |_| {
        let c = count();
        let next = items.read().len() + 1;
        items.write().push(BenchItem {
            id: next,
            title: format!("Dynamic benchmark item #{next} (clicks={c})"),
            status: if next % 2 == 0 { "READY" } else { "PENDING" },
        });
    };

    let current_tab = tab();
    let current_count = count();
    let current_items = items.read();
    let total_rows = current_items.len();

    rsx! {
        style { "{APP_CSS}" }
        div { class: "bench-root",
            div { class: "bench-header",
                div { class: "bench-title-group",
                    div { class: "bench-title", "Comparative UI Benchmark" }
                    div { class: "bench-subtitle",
                        "Shared React 18 interactive dashboard for Keel, Webviewless, and Headless Chrome"
                    }
                }
                div { class: "bench-badge", "Release n=20" }
            }

            div { class: "kpi-row",
                for card in KPI_CARDS.iter() {
                    div { key: "{card.label}", class: "kpi-card",
                        div { class: "kpi-label", "{card.label}" }
                        div { class: "kpi-value", "{card.value}" }
                        div { class: "kpi-detail", "{card.detail}" }
                    }
                }
            }

            div { class: "panel",
                div { class: "toolbar",
                    div { class: "tab-group",
                        for t in Tab::ALL.iter().copied() {
                            button {
                                key: "{t.as_str()}",
                                id: "tab-{t.as_str()}",
                                class: if current_tab == t { "btn btn-tab-active" } else { "btn btn-ghost" },
                                onclick: move |_| tab.set(t),
                                "{t.upper()}"
                            }
                        }
                    }
                    div { class: "action-group",
                        div { id: "counter-value", class: "counter-value",
                            "Clicks: {current_count}"
                        }
                        button {
                            id: "btn-increment",
                            class: "btn btn-primary",
                            onclick: move |_| count += 1,
                            "Increment"
                        }
                        button {
                            id: "btn-add",
                            class: "btn btn-ghost",
                            onclick: add_item,
                            "Add Row"
                        }
                    }
                }

                div { id: "status-line", class: "status-line",
                    "Active tab: {current_tab.as_str()} · Total rows: {total_rows} · Clicks: {current_count}"
                }

                div { class: "item-list",
                    for item in current_items.iter() {
                        div { key: "{item.id}", class: "item-row",
                            div { class: "item-title", "{item.title}" }
                            div {
                                class: if item.status == "READY" { "pill pill-ready" } else { "pill pill-pending" },
                                "{item.status}"
                            }
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct BenchCli {
    bench_cold: bool,
    exit_after_first_paint: bool,
    bench_clicks: Option<usize>,
    verify_all: bool,
    exit_after_clicks: bool,
}

impl BenchCli {
    fn parse() -> Self {
        let mut args = std::env::args().skip(1);
        let mut cli = Self {
            bench_cold: false,
            exit_after_first_paint: false,
            bench_clicks: None,
            verify_all: false,
            exit_after_clicks: false,
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--bench-cold" => cli.bench_cold = true,
                "--exit-after-first-paint" => cli.exit_after_first_paint = true,
                "--bench-clicks" => {
                    if let Some(v) = args.next() {
                        cli.bench_clicks = Some(v.parse().unwrap_or(20));
                    }
                }
                s if s.starts_with("--bench-clicks=") => {
                    let v = &s["--bench-clicks=".len()..];
                    cli.bench_clicks = Some(v.parse().unwrap_or(20));
                }
                "--verify-all" => cli.verify_all = true,
                "--exit-after-clicks" => cli.exit_after_clicks = true,
                _ => {}
            }
        }
        cli
    }
}

#[derive(Clone)]
struct RenderMetrics {
    frames: Rc<Cell<u64>>,
    last_render_ms: Rc<Cell<f64>>,
}

impl RenderMetrics {
    fn new() -> Self {
        Self {
            frames: Rc::new(Cell::new(0)),
            last_render_ms: Rc::new(Cell::new(0.0)),
        }
    }
}

#[derive(Clone)]
struct BenchRenderer {
    inner: DioxusNativeWindowRenderer,
    metrics: RenderMetrics,
}

impl RenderContext for BenchRenderer {
    fn try_register_custom_resource(
        &mut self,
        resource: Box<dyn Any>,
    ) -> Result<anyrender::ResourceId, anyrender::RegisterResourceError> {
        self.inner.try_register_custom_resource(resource)
    }

    fn unregister_resource(&mut self, resource_id: anyrender::ResourceId) {
        self.inner.unregister_resource(resource_id)
    }

    fn renderer_specific_context(&self) -> Option<Box<dyn Any>> {
        self.inner.renderer_specific_context()
    }
}

impl WindowRenderer for BenchRenderer {
    type ScenePainter<'a>
        = <DioxusNativeWindowRenderer as WindowRenderer>::ScenePainter<'a>
    where
        Self: 'a;

    fn resume<F: FnOnce() + 'static>(
        &mut self,
        window: Arc<dyn anyrender::WindowHandle>,
        width: u32,
        height: u32,
        on_ready: F,
    ) {
        self.inner.resume(window, width, height, on_ready)
    }

    fn complete_resume(&mut self) -> bool {
        self.inner.complete_resume()
    }

    fn suspend(&mut self) {
        self.inner.suspend()
    }

    fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    fn is_pending(&self) -> bool {
        self.inner.is_pending()
    }

    fn set_size(&mut self, width: u32, height: u32) {
        self.inner.set_size(width, height)
    }

    fn render<F: FnOnce(&mut Self::ScenePainter<'_>)>(&mut self, draw_fn: F) {
        let t0 = Instant::now();
        self.inner.render(draw_fn);
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        self.metrics.last_render_ms.set(dt);
        self.metrics.frames.set(self.metrics.frames.get() + 1);
    }
}

enum BenchEvent {
    NextStep(WindowId),
}

#[derive(Debug)]
enum ClickPhase {
    Idle,
    WaitingForFrame {
        is_warmup: bool,
        click_index: usize,
        expected_counter: String,
        t_dispatch: Instant,
        dispatch_poll_ms: f64,
        frame_before: u64,
    },
    VerifyTabPending {
        frame_before: u64,
    },
    VerifyAddPending {
        frame_before: u64,
    },
    Done,
}

struct ClickBenchState {
    target_clicks: usize,
    completed_timed: usize,
    phase: ClickPhase,
    event_loop_ms: Vec<f64>,
    engine_work_ms: Vec<f64>,
    dispatch_poll_ms: Vec<f64>,
    redraw_ms: Vec<f64>,
    render_ms: Vec<f64>,
    verified_tab: bool,
    verified_add: bool,
}

impl ClickBenchState {
    fn new(target_clicks: usize) -> Self {
        Self {
            target_clicks,
            completed_timed: 0,
            phase: ClickPhase::Idle,
            event_loop_ms: Vec::with_capacity(target_clicks),
            engine_work_ms: Vec::with_capacity(target_clicks),
            dispatch_poll_ms: Vec::with_capacity(target_clicks),
            redraw_ms: Vec::with_capacity(target_clicks),
            render_ms: Vec::with_capacity(target_clicks),
            verified_tab: false,
            verified_add: false,
        }
    }
}

fn find_element_rect(doc: &BaseDocument, id: &str) -> Option<(f32, f32, f32, f32)> {
    let node_id = doc.get_element_by_id(id)?;
    let node = doc.get_node(node_id)?;
    let pos = node.absolute_position(0.0, 0.0);
    let size = node.final_layout().size;
    Some((pos.x, pos.y, size.width, size.height))
}

fn element_text(doc: &BaseDocument, id: &str) -> Option<String> {
    let node_id = doc.get_element_by_id(id)?;
    let node = doc.get_node(node_id)?;
    Some(node.text_content())
}

fn make_pointer_event(
    x: f32,
    y: f32,
    button: MouseEventButton,
    buttons: MouseEventButtons,
    active_events: &Arc<atomic_refcell::AtomicRefCell<Vec<BlitzPointerEvent>>>,
) -> BlitzPointerEvent {
    BlitzPointerEvent {
        id: BlitzPointerId::mouse(),
        is_primary: true,
        coords: PointerCoords {
            screen_x: x,
            screen_y: y,
            client_x: x,
            client_y: y,
            page_x: x,
            page_y: y,
        },
        button,
        buttons,
        mods: Default::default(),
        details: PointerDetails::default(),
        element: Default::default(),
        active_pointers: Arc::clone(active_events),
    }
}

fn dispatch_click_at(view: &mut View<BenchRenderer>, x: f32, y: f32) -> f64 {
    let t0 = Instant::now();
    let move_ev = make_pointer_event(
        x,
        y,
        Default::default(),
        MouseEventButtons::None,
        &view.active_events,
    );
    view.doc.handle_ui_event(UiEvent::PointerMove(move_ev));

    let down_ev = make_pointer_event(
        x,
        y,
        MouseEventButton::Main,
        MouseEventButton::Main.into(),
        &view.active_events,
    );
    view.doc.handle_ui_event(UiEvent::PointerDown(down_ev));

    let up_ev = make_pointer_event(
        x,
        y,
        MouseEventButton::Main,
        MouseEventButtons::None,
        &view.active_events,
    );
    view.doc.handle_ui_event(UiEvent::PointerUp(up_ev));
    view.poll();
    let dispatch_ms = t0.elapsed().as_secs_f64() * 1000.0;
    view.request_redraw();
    dispatch_ms
}

struct BenchApplication {
    start_time: Instant,
    cli: BenchCli,
    metrics: RenderMetrics,
    pending_window: Option<WindowConfig<BenchRenderer>>,
    inner: BlitzApplication<BenchRenderer>,
    first_paint_reported: bool,
    click_bench: Option<ClickBenchState>,
}

impl BenchApplication {
    fn new(
        start_time: Instant,
        cli: BenchCli,
        metrics: RenderMetrics,
        proxy: BlitzShellProxy,
        event_queue: std::sync::mpsc::Receiver<BlitzShellEvent>,
        config: WindowConfig<BenchRenderer>,
    ) -> Self {
        let click_bench = cli.bench_clicks.map(ClickBenchState::new);
        Self {
            start_time,
            cli,
            metrics,
            pending_window: Some(config),
            inner: BlitzApplication::new(proxy, event_queue),
            first_paint_reported: false,
            click_bench,
        }
    }

    fn check_first_paint(&mut self, event_loop: &dyn ActiveEventLoop, window_id: WindowId) {
        if self.first_paint_reported || self.metrics.frames.get() == 0 {
            return;
        }
        let Some(view) = self.inner.windows.get(&window_id) else {
            return;
        };
        let first_paint_ms = self.start_time.elapsed().as_secs_f64() * 1000.0;
        let inner = view.doc.inner();
        let counter = element_text(&inner, "counter-value").unwrap_or_default();
        let status_line = element_text(&inner, "status-line").unwrap_or_default();
        let btn_rect = find_element_rect(&inner, "btn-increment");
        let dom_nodes = inner.tree().len();
        let vp = inner.viewport().window_size;
        let scale = inner.viewport().scale_f64();
        drop(inner);

        if counter != "Clicks: 0" {
            return;
        }

        self.first_paint_reported = true;
        let payload = serde_json::json!({
            "backend": BACKEND_NAME,
            "first_paint_ms": (first_paint_ms * 1000.0).round() / 1000.0,
            "first_render_ms": (self.metrics.last_render_ms.get() * 1000.0).round() / 1000.0,
            "frames": self.metrics.frames.get(),
            "dom_nodes": dom_nodes,
            "counter": counter,
            "status_line": status_line,
            "viewport_physical": [vp.0, vp.1],
            "scale": scale,
            "btn_increment_rect": btn_rect.map(|(x, y, w, h)| [x, y, w, h]),
        });
        println!("BENCH_FIRST_PAINT {payload}");
        let _ = std::io::stdout().flush();

        if self.cli.exit_after_first_paint {
            let window = self.inner.windows.remove(&window_id);
            drop(window);
            event_loop.exit();
            return;
        }

        if self.click_bench.is_some() || self.cli.verify_all {
            self.inner
                .proxy
                .send_event(BlitzShellEvent::embedder_event(BenchEvent::NextStep(
                    window_id,
                )));
        }
    }

    fn trigger_next_step(&mut self, window_id: WindowId) {
        let Some(view) = self.inner.windows.get_mut(&window_id) else {
            return;
        };

        if let Some(bench) = &mut self.click_bench {
            match bench.phase {
                ClickPhase::Idle => {
                    let rect = {
                        let inner = view.doc.inner();
                        find_element_rect(&inner, "btn-increment")
                    };
                    let Some((x, y, w, h)) = rect else {
                        eprintln!("ERROR: #btn-increment not found in Blitz DOM");
                        return;
                    };
                    let cx = x + w * 0.5;
                    let cy = y + h * 0.5;
                    let is_warmup = bench.completed_timed == 0 && {
                        let inner = view.doc.inner();
                        element_text(&inner, "counter-value").as_deref() == Some("Clicks: 0")
                    };
                    let click_index = if is_warmup {
                        0
                    } else {
                        bench.completed_timed + 1
                    };
                    let expected_counter = if is_warmup {
                        "Clicks: 1".to_string()
                    } else {
                        format!("Clicks: {}", bench.completed_timed + 2)
                    };
                    let frame_before = self.metrics.frames.get();
                    let t_dispatch = Instant::now();
                    let dispatch_poll_ms = dispatch_click_at(view, cx, cy);
                    bench.phase = ClickPhase::WaitingForFrame {
                        is_warmup,
                        click_index,
                        expected_counter,
                        t_dispatch,
                        dispatch_poll_ms,
                        frame_before,
                    };
                }
                ClickPhase::Done => {}
                _ => {}
            }
            return;
        }

        // Standalone --verify-all without --bench-clicks
        if self.cli.verify_all {
            let mut st = ClickBenchState::new(0);
            let rect = {
                let inner = view.doc.inner();
                find_element_rect(&inner, "tab-metrics")
            };
            if let Some((x, y, w, h)) = rect {
                let frame_before = self.metrics.frames.get();
                dispatch_click_at(view, x + w * 0.5, y + h * 0.5);
                st.phase = ClickPhase::VerifyTabPending { frame_before };
                self.click_bench = Some(st);
            }
        }
    }

    fn on_redraw_completed(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window_id: WindowId,
        redraw_ms: f64,
    ) {
        let Some(view) = self.inner.windows.get_mut(&window_id) else {
            return;
        };
        let current_frames = self.metrics.frames.get();
        let last_render_ms = self.metrics.last_render_ms.get();

        let mut schedule_next = false;
        let mut should_exit = false;

        if let Some(bench) = &mut self.click_bench {
            let next_phase = match &bench.phase {
                ClickPhase::WaitingForFrame {
                    is_warmup,
                    click_index,
                    expected_counter,
                    t_dispatch,
                    dispatch_poll_ms,
                    frame_before,
                } if current_frames > *frame_before => {
                    let event_loop_ms = t_dispatch.elapsed().as_secs_f64() * 1000.0;
                    let actual = {
                        let inner = view.doc.inner();
                        element_text(&inner, "counter-value").unwrap_or_default()
                    };
                    if actual != *expected_counter {
                        eprintln!(
                            "ERROR: click {} expected {:?}, got {:?}",
                            click_index, expected_counter, actual
                        );
                        std::process::exit(2);
                    }
                    if !*is_warmup {
                        bench.completed_timed += 1;
                        bench.event_loop_ms.push(event_loop_ms);
                        bench.dispatch_poll_ms.push(*dispatch_poll_ms);
                        bench.redraw_ms.push(redraw_ms);
                        bench.render_ms.push(last_render_ms);
                        bench.engine_work_ms.push(*dispatch_poll_ms + redraw_ms);
                    }
                    if bench.completed_timed < bench.target_clicks {
                        schedule_next = true;
                        Some(ClickPhase::Idle)
                    } else if self.cli.verify_all {
                        let rect = {
                            let inner = view.doc.inner();
                            find_element_rect(&inner, "tab-metrics")
                        };
                        if let Some((x, y, w, h)) = rect {
                            dispatch_click_at(view, x + w * 0.5, y + h * 0.5);
                            Some(ClickPhase::VerifyTabPending {
                                frame_before: current_frames,
                            })
                        } else {
                            Some(ClickPhase::Done)
                        }
                    } else {
                        let inner = view.doc.inner();
                        let final_counter = element_text(&inner, "counter-value").unwrap_or_default();
                        let final_status = element_text(&inner, "status-line").unwrap_or_default();
                        let dom_nodes = inner.tree().len();
                        drop(inner);
                        let payload = serde_json::json!({
                            "backend": BACKEND_NAME,
                            "timed_clicks": bench.completed_timed,
                            "counter": final_counter,
                            "status_line": final_status,
                            "dom_nodes": dom_nodes,
                            "frames": current_frames,
                            "event_loop_ms": bench.event_loop_ms,
                            "engine_work_ms": bench.engine_work_ms,
                            "dispatch_poll_ms": bench.dispatch_poll_ms,
                            "redraw_ms": bench.redraw_ms,
                            "render_ms": bench.render_ms,
                        });
                        println!("BENCH_CLICKS_DONE {payload}");
                        let _ = std::io::stdout().flush();
                        if self.cli.exit_after_clicks {
                            should_exit = true;
                        }
                        Some(ClickPhase::Done)
                    }
                }
                ClickPhase::VerifyTabPending { frame_before } if current_frames > *frame_before => {
                    let status = {
                        let inner = view.doc.inner();
                        element_text(&inner, "status-line").unwrap_or_default()
                    };
                    bench.verified_tab = status.contains("Active tab: metrics");
                    let rect = {
                        let inner = view.doc.inner();
                        find_element_rect(&inner, "btn-add")
                    };
                    if let Some((x, y, w, h)) = rect {
                        dispatch_click_at(view, x + w * 0.5, y + h * 0.5);
                        Some(ClickPhase::VerifyAddPending {
                            frame_before: current_frames,
                        })
                    } else {
                        Some(ClickPhase::Done)
                    }
                }
                ClickPhase::VerifyAddPending { frame_before } if current_frames > *frame_before => {
                    let (status, counter, dom_nodes) = {
                        let inner = view.doc.inner();
                        (
                            element_text(&inner, "status-line").unwrap_or_default(),
                            element_text(&inner, "counter-value").unwrap_or_default(),
                            inner.tree().len(),
                        )
                    };
                    bench.verified_add = status.contains("Total rows: 5");
                    let payload = serde_json::json!({
                        "backend": BACKEND_NAME,
                        "verified_tab_switch": bench.verified_tab,
                        "verified_add_row": bench.verified_add,
                        "counter": counter,
                        "status_line": status,
                        "dom_nodes": dom_nodes,
                    });
                    println!("BENCH_VERIFY_ALL {payload}");
                    let _ = std::io::stdout().flush();
                    should_exit = true;
                    Some(ClickPhase::Done)
                }
                _ => None,
            };

            if let Some(p) = next_phase {
                bench.phase = p;
            }
        }

        if schedule_next {
            self.inner
                .proxy
                .send_event(BlitzShellEvent::embedder_event(BenchEvent::NextStep(
                    window_id,
                )));
        }
        if should_exit {
            let window = self.inner.windows.remove(&window_id);
            drop(window);
            event_loop.exit();
        }
    }
}

impl ApplicationHandler for BenchApplication {
    #[cfg(target_os = "macos")]
    fn macos_handler(&mut self) -> Option<&mut dyn ApplicationHandlerExtMacOS> {
        self.inner.macos_handler()
    }

    fn resumed(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.inner.resumed(event_loop);
    }

    fn suspended(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.inner.suspended(event_loop);
    }

    fn destroy_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.inner.destroy_surfaces(event_loop);
    }

    fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.inner.about_to_wait(event_loop);
    }

    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        if let Some(config) = self.pending_window.take() {
            let mut window = View::init(config, event_loop, &self.inner.proxy);
            let winit_window = Arc::clone(&window.window);
            let renderer = window.renderer.clone();
            let window_id = window.window_id();
            let doc = window.downcast_doc_mut::<DioxusDocument>();

            let shell_provider = doc.inner.borrow().shell_provider.clone();
            doc.vdom
                .in_scope(ScopeId::ROOT, move || provide_context(shell_provider));

            let history_provider: Rc<dyn History> = Rc::new(MemoryHistory::default());
            doc.vdom
                .in_scope(ScopeId::ROOT, move || provide_context(history_provider));

            doc.vdom
                .in_scope(ScopeId::ROOT, move || provide_context(renderer));

            doc.vdom
                .in_scope(ScopeId::ROOT, move || provide_context(winit_window));

            doc.initial_build();
            window.request_redraw();
            self.inner.windows.insert(window_id, window);
        }

        self.inner.can_create_surfaces(event_loop);
        let ids: Vec<WindowId> = self.inner.windows.keys().copied().collect();
        for id in ids {
            self.check_first_paint(event_loop, id);
        }
    }

    fn new_events(&mut self, event_loop: &dyn ActiveEventLoop, cause: StartCause) {
        self.inner.new_events(event_loop, cause);
    }

    fn window_event(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let is_redraw = matches!(event, WindowEvent::RedrawRequested);
        let t0 = if is_redraw { Some(Instant::now()) } else { None };
        self.inner.window_event(event_loop, window_id, event);
        if is_redraw {
            let redraw_ms = t0.unwrap().elapsed().as_secs_f64() * 1000.0;
            self.check_first_paint(event_loop, window_id);
            self.on_redraw_completed(event_loop, window_id, redraw_ms);
        }
    }

    fn proxy_wake_up(&mut self, event_loop: &dyn ActiveEventLoop) {
        while let Ok(event) = self.inner.event_queue.try_recv() {
            match event {
                BlitzShellEvent::Embedder(ev) => {
                    if let Some(BenchEvent::NextStep(window_id)) = ev.downcast_ref::<BenchEvent>() {
                        self.trigger_next_step(*window_id);
                    }
                }
                BlitzShellEvent::ResumeReady { window_id } => {
                    self.inner
                        .handle_blitz_shell_event(event_loop, BlitzShellEvent::ResumeReady { window_id });
                    self.check_first_paint(event_loop, window_id);
                }
                other => {
                    self.inner.handle_blitz_shell_event(event_loop, other);
                }
            }
        }
    }
}

fn main() {
    let start_time = Instant::now();
    let cli = BenchCli::parse();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _guard = rt.enter();

    let event_loop = create_default_event_loop();
    let winit_proxy = event_loop.create_proxy();
    let (proxy, event_queue) = BlitzShellProxy::new(winit_proxy);

    let vdom = VirtualDom::new(app);

    let net_waker = Some(Arc::new(proxy.clone()) as _);
    let inner_net_provider = Arc::new(blitz_net::Provider::new(net_waker));
    vdom.provide_root_context(Arc::clone(&inner_net_provider));
    let net_provider: Arc<dyn NetProvider> = inner_net_provider;
    vdom.provide_root_context(Arc::clone(&net_provider));

    let html_parser = Arc::new(blitz_html::HtmlProvider) as _;
    vdom.provide_root_context(Arc::clone(&html_parser));

    let doc = DioxusDocument::new(
        vdom,
        DocumentConfig {
            net_provider: Some(net_provider),
            html_parser_provider: Some(html_parser),
            style_threading: StyleThreading::Parallel,
            ..Default::default()
        },
    );

    let metrics = RenderMetrics::new();
    let inner_renderer = DioxusNativeWindowRenderer::with_options(RendererOptions {
        base_color: Some(Color::from_rgb8(0x0b, 0x11, 0x20)),
        ..Default::default()
    });
    let renderer = BenchRenderer {
        inner: inner_renderer,
        metrics: metrics.clone(),
    };

    let attrs = WindowAttributes::default()
        .with_title("Dioxus Native Comparative UI Benchmark")
        .with_surface_size(LogicalSize::new(VIEWPORT_W, VIEWPORT_H));

    let window_config = WindowConfig::with_attributes(Box::new(doc) as _, renderer, attrs);
    let application = BenchApplication::new(
        start_time,
        cli,
        metrics,
        proxy,
        event_queue,
        window_config,
    );

    event_loop.run_app(application).unwrap();
}
