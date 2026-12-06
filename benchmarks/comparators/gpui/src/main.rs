use gpui::{
    Action, AnyWindowHandle, App, Application, Bounds, Context, FocusHandle, FontWeight, Pixels,
    SharedString, TitlebarOptions, Window, WindowBounds, WindowOptions, actions, canvas, div,
    prelude::*, px, rgb, size,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::future::Future;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, Waker};
use std::time::Instant;

// Exact palette from examples/bench-compare/src/app.css
const BG_CANVAS: u32 = 0x0b1120;
const BG_SURFACE: u32 = 0x111827;
const BG_ELEVATED: u32 = 0x1e293b;
const BORDER_SUBTLE: u32 = 0x334155;
const TEXT_PRIMARY: u32 = 0xf8fafc;
const TEXT_MUTED: u32 = 0x94a3b8;
const ACCENT: u32 = 0x3b82f6;
const ACCENT_HOVER: u32 = 0x2563eb;
const EMERALD_BG: u32 = 0x064e3b;
const EMERALD_BORDER: u32 = 0x059669;
const EMERALD_TEXT: u32 = 0x34d399;
const WHITE: u32 = 0xffffff;

const DEFAULT_WIDTH: f32 = 960.0;
const DEFAULT_HEIGHT: f32 = 680.0;

actions!(
    bench,
    [
        Increment,
        AddRow,
        SelectOverview,
        SelectMetrics,
        SelectItems
    ]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemStatus {
    Ready,
    Pending,
}

impl ItemStatus {
    fn as_str(self) -> &'static str {
        match self {
            ItemStatus::Ready => "READY",
            ItemStatus::Pending => "PENDING",
        }
    }
}

#[derive(Clone, Debug)]
struct BenchItem {
    id: usize,
    title: SharedString,
    status: ItemStatus,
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
            title: "Render KPI summary grid with typography & borders".into(),
            status: ItemStatus::Ready,
        },
        BenchItem {
            id: 2,
            title: "Switch tabs and update active status badge".into(),
            status: ItemStatus::Ready,
        },
        BenchItem {
            id: 3,
            title: "Dispatch click to #btn-increment and commit state".into(),
            status: ItemStatus::Ready,
        },
        BenchItem {
            id: 4,
            title: "Append dynamic list row with flex layout".into(),
            status: ItemStatus::Pending,
        },
    ]
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
struct RectDto {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl RectDto {
    fn from_bounds(b: Bounds<Pixels>) -> Self {
        Self {
            x: b.origin.x.into(),
            y: b.origin.y.into(),
            w: b.size.width.into(),
            h: b.size.height.into(),
        }
    }

    fn center(self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    fn contains(self, px_x: f32, px_y: f32) -> bool {
        px_x >= self.x && px_x <= self.x + self.w && px_y >= self.y && px_y <= self.y + self.h
    }
}

#[derive(Clone, Debug)]
struct CliArgs {
    width: f32,
    height: f32,
    title: String,
    exit_after_first_frame: bool,
    bench_clicks: Option<usize>,
    warmup_clicks: usize,
    control_port: Option<u16>,
    verify_all_interactions: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            title: "Comparative UI Benchmark".to_string(),
            exit_after_first_frame: false,
            bench_clicks: None,
            warmup_clicks: 1,
            control_port: None,
            verify_all_interactions: false,
        }
    }
}

fn parse_cli_args() -> CliArgs {
    let mut cfg = CliArgs::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--width" if i + 1 < args.len() => {
                i += 1;
                if let Ok(v) = args[i].parse::<f32>() {
                    cfg.width = v;
                }
            }
            "--height" if i + 1 < args.len() => {
                i += 1;
                if let Ok(v) = args[i].parse::<f32>() {
                    cfg.height = v;
                }
            }
            "--title" if i + 1 < args.len() => {
                i += 1;
                cfg.title = args[i].clone();
            }
            "--exit-after-first-frame" => {
                cfg.exit_after_first_frame = true;
            }
            "--bench-clicks" if i + 1 < args.len() => {
                i += 1;
                if let Ok(v) = args[i].parse::<usize>() {
                    cfg.bench_clicks = Some(v);
                }
            }
            "--warmup-clicks" if i + 1 < args.len() => {
                i += 1;
                if let Ok(v) = args[i].parse::<usize>() {
                    cfg.warmup_clicks = v;
                }
            }
            "--control-port" if i + 1 < args.len() => {
                i += 1;
                if let Ok(v) = args[i].parse::<u16>() {
                    cfg.control_port = Some(v);
                }
            }
            "--verify-all" => {
                cfg.verify_all_interactions = true;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: keel-bench-gpui [OPTIONS]\n\
                     Options:\n\
                       --width <px>              Viewport width (default: 960)\n\
                       --height <px>             Viewport height (default: 680)\n\
                       --title <str>             Window title\n\
                       --exit-after-first-frame  Print JSON timing after first Metal present and quit\n\
                       --bench-clicks <N>        Run warmup + N timed clicks via Window::dispatch_event and print JSON\n\
                       --warmup-clicks <N>       Warmup clicks before --bench-clicks (default: 1)\n\
                       --control-port <PORT>     Start local JSON-line TCP control server (stats/click/quit)\n\
                       --verify-all              Verify tab switch + increment + add row via real clicks and quit"
                );
                std::process::exit(0);
            }
            _ => {}
        }
        i += 1;
    }
    cfg
}

#[derive(Default)]
struct BenchRuntime {
    process_start: Option<Instant>,
    focus_handle: Option<FocusHandle>,
    frames_presented: u64,
    first_frame_ms: Option<f64>,
    count: usize,
    tab: String,
    item_count: usize,
    counter_text: String,
    status_line: String,
    increment_rect: Option<RectDto>,
    add_rect: Option<RectDto>,
    tab_rects: [Option<RectDto>; 3],
    // In-flight click timing
    pending_click_start: Option<Instant>,
    pending_click_scene_ms: Option<f64>,
    pending_click_is_warmup: bool,
    last_frame_scene_ms: Option<f64>,
    last_frame_present_ms: Option<f64>,
    // Collected --bench-clicks series
    bench_active: bool,
    bench_total_warmup: usize,
    bench_total_timed: usize,
    bench_completed: usize,
    click_to_scene_ms: Vec<f64>,
    click_to_present_ms: Vec<f64>,
    // Verify-all state machine
    verify_step: usize,
    exited: bool,
}

#[derive(Serialize)]
struct StatsResponse {
    ok: bool,
    frames: u64,
    #[serde(rename = "firstFrameMs")]
    first_frame_ms: Option<f64>,
    count: usize,
    tab: String,
    #[serde(rename = "itemCount")]
    item_count: usize,
    #[serde(rename = "counterText")]
    counter_text: String,
    #[serde(rename = "statusLine")]
    status_line: String,
    #[serde(rename = "incrementRect")]
    increment_rect: Option<RectDto>,
    #[serde(rename = "addRect")]
    add_rect: Option<RectDto>,
    #[serde(rename = "tabRects")]
    tab_rects: [Option<RectDto>; 3],
    #[serde(rename = "lastFrameSceneMs")]
    last_frame_scene_ms: Option<f64>,
    #[serde(rename = "lastFramePresentMs")]
    last_frame_present_ms: Option<f64>,
}

#[derive(Deserialize)]
struct ControlRequest {
    cmd: String,
    x: Option<f32>,
    y: Option<f32>,
}

struct BenchView {
    count: usize,
    tab: Tab,
    items: Vec<BenchItem>,
    focus_handle: FocusHandle,
    runtime: Arc<Mutex<BenchRuntime>>,
    cfg: CliArgs,
}

impl BenchView {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        runtime: Arc<Mutex<BenchRuntime>>,
        cfg: CliArgs,
    ) -> Self {
        let items = initial_items();
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle);
        {
            let mut rt = runtime.lock().unwrap();
            rt.focus_handle = Some(focus_handle.clone());
            rt.count = 0;
            rt.tab = Tab::Overview.as_str().to_string();
            rt.item_count = items.len();
            rt.counter_text = "Clicks: 0".to_string();
            rt.status_line = format!(
                "Active tab: {} · Total rows: {} · Clicks: {}",
                Tab::Overview.as_str(),
                items.len(),
                0
            );
        }
        Self {
            count: 0,
            tab: Tab::Overview,
            items,
            focus_handle,
            runtime,
            cfg,
        }
    }

    fn sync_runtime(&self) {
        let mut rt = self.runtime.lock().unwrap();
        rt.count = self.count;
        rt.tab = self.tab.as_str().to_string();
        rt.item_count = self.items.len();
        rt.counter_text = format!("Clicks: {}", self.count);
        rt.status_line = format!(
            "Active tab: {} · Total rows: {} · Clicks: {}",
            self.tab.as_str(),
            self.items.len(),
            self.count
        );
    }

    fn increment(&mut self, cx: &mut Context<Self>) {
        self.count += 1;
        self.sync_runtime();
        cx.notify();
    }

    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.sync_runtime();
        cx.notify();
    }

    fn add_item(&mut self, cx: &mut Context<Self>) {
        let next = self.items.len() + 1;
        self.items.push(BenchItem {
            id: next,
            title: format!("Dynamic benchmark item #{} (clicks={})", next, self.count).into(),
            status: if next % 2 == 0 {
                ItemStatus::Ready
            } else {
                ItemStatus::Pending
            },
        });
        self.sync_runtime();
        cx.notify();
    }
}

fn hit_test_action(rt: &BenchRuntime, x: f32, y: f32) -> Option<Box<dyn Action>> {
    if rt.increment_rect.is_some_and(|r| r.contains(x, y)) {
        return Some(Box::new(Increment));
    }
    if rt.add_rect.is_some_and(|r| r.contains(x, y)) {
        return Some(Box::new(AddRow));
    }
    if rt.tab_rects[0].is_some_and(|r| r.contains(x, y)) {
        return Some(Box::new(SelectOverview));
    }
    if rt.tab_rects[1].is_some_and(|r| r.contains(x, y)) {
        return Some(Box::new(SelectMetrics));
    }
    if rt.tab_rects[2].is_some_and(|r| r.contains(x, y)) {
        return Some(Box::new(SelectItems));
    }
    None
}

fn dispatch_click_at(
    window: &mut Window,
    cx: &mut App,
    runtime: &Arc<Mutex<BenchRuntime>>,
    x: f32,
    y: f32,
) -> Result<(), String> {
    let (action, focus_handle) = {
        let rt = runtime.lock().unwrap();
        (hit_test_action(&rt, x, y), rt.focus_handle.clone())
    };
    match (action, focus_handle) {
        (Some(action), Some(fh)) => {
            fh.dispatch_action(action.as_ref(), window, cx);
            Ok(())
        }
        (None, _) => Err(format!("no interactive button at ({x:.1}, {y:.1})")),
        (_, None) => Err("focus handle not initialized".to_string()),
    }
}

#[cfg(target_os = "macos")]
fn request_layer_redraw(window: &Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ffi::{CStr, c_void};

    unsafe extern "C" {
        fn sel_registerName(name: *const std::ffi::c_char) -> *const c_void;
        fn objc_msgSend();
    }

    if let Ok(wh) = HasWindowHandle::window_handle(window) {
        if let RawWindowHandle::AppKit(appkit) = wh.as_raw() {
            let ns_view = appkit.ns_view.as_ptr();
            unsafe {
                let sel_layer =
                    sel_registerName(CStr::from_bytes_with_nul_unchecked(b"layer\0").as_ptr());
                let sel_set_needs_display = sel_registerName(
                    CStr::from_bytes_with_nul_unchecked(b"setNeedsDisplay\0").as_ptr(),
                );
                let send_get_obj: unsafe extern "C" fn(*mut c_void, *const c_void) -> *mut c_void =
                    std::mem::transmute(objc_msgSend as *const ());
                let send_void: unsafe extern "C" fn(*mut c_void, *const c_void) =
                    std::mem::transmute(objc_msgSend as *const ());
                let layer = send_get_obj(ns_view, sel_layer);
                if !layer.is_null() {
                    send_void(layer, sel_set_needs_display);
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn request_layer_redraw(_window: &Window) {}

fn schedule_next_bench_click(window: &mut Window, runtime: Arc<Mutex<BenchRuntime>>) {
    window.on_next_frame(move |window, cx| {
        let (x, y) = {
            let mut rt = runtime.lock().unwrap();
            let rect = rt
                .increment_rect
                .expect("increment button rect must be laid out before bench click");
            let (cx_pos, cy_pos) = rect.center();
            let is_warmup = rt.bench_completed < rt.bench_total_warmup;
            rt.pending_click_start = Some(Instant::now());
            rt.pending_click_scene_ms = None;
            rt.pending_click_is_warmup = is_warmup;
            (cx_pos, cy_pos)
        };
        dispatch_click_at(window, cx, &runtime, x, y)
            .expect("bench click hit-test must match #btn-increment");
    });
    request_layer_redraw(window);
}

fn schedule_next_verify_step(window: &mut Window, runtime: Arc<Mutex<BenchRuntime>>) {
    window.on_next_frame(move |window, cx| {
        let target = {
            let rt = runtime.lock().unwrap();
            match rt.verify_step {
                0 => rt.tab_rects[1].map(|r| r.center()), // click METRICS tab
                1 => rt.increment_rect.map(|r| r.center()), // click Increment -> Clicks: 1
                2 => rt.add_rect.map(|r| r.center()), // click Add Row -> 5 rows
                _ => None,
            }
        };
        if let Some((x, y)) = target {
            let _ = dispatch_click_at(window, cx, &runtime, x, y);
        }
    });
    request_layer_redraw(window);
}

impl Render for BenchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let runtime_tabs = self.runtime.clone();
        let runtime_actions = self.runtime.clone();
        let runtime_frame = self.runtime.clone();
        let cfg = self.cfg.clone();
        let window_handle = window.window_handle();
        let count = self.count;
        let active_tab = self.tab;
        let items_len = self.items.len();

        div()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Increment, _, cx| this.increment(cx)))
            .on_action(cx.listener(|this, _: &AddRow, _, cx| this.add_item(cx)))
            .on_action(cx.listener(|this, _: &SelectOverview, _, cx| {
                this.set_tab(Tab::Overview, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectMetrics, _, cx| {
                this.set_tab(Tab::Metrics, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectItems, _, cx| this.set_tab(Tab::Items, cx)))
            .size_full()
            .flex()
            .flex_col()
            .gap(px(20.0))
            .p(px(28.0))
            .bg(rgb(BG_CANVAS))
            .text_color(rgb(TEXT_PRIMARY))
            .font_family(".SystemUIFont")
            // .bench-header
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(26.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Comparative UI Benchmark"),
                            )
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("Shared React 18 interactive dashboard for Keel, Webviewless, and Headless Chrome"),
                            ),
                    )
                    .child(
                        div()
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded(px(9999.0))
                            .bg(rgb(EMERALD_BG))
                            .border_1()
                            .border_color(rgb(EMERALD_BORDER))
                            .text_color(rgb(EMERALD_TEXT))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Release n=20"),
                    ),
            )
            // .kpi-row
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(16.0))
                    .children(KPI_CARDS.iter().map(|card| {
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .p(px(20.0))
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .bg(rgb(BG_SURFACE))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(card.label),
                            )
                            .child(
                                div()
                                    .text_size(px(22.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(card.value),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(card.detail),
                            )
                    })),
            )
            // .panel
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    .p(px(22.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .bg(rgb(BG_SURFACE))
                    // .toolbar
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            // .tab-group
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(8.0))
                                    .on_children_prepainted(move |bounds, _window, _cx| {
                                        let mut rt = runtime_tabs.lock().unwrap();
                                        for (idx, b) in bounds.iter().take(3).enumerate() {
                                            rt.tab_rects[idx] = Some(RectDto::from_bounds(*b));
                                        }
                                    })
                                    .children(Tab::ALL.iter().copied().map(|t| {
                                        let is_active = active_tab == t;
                                        let btn_id: SharedString =
                                            format!("tab-{}", t.as_str()).into();
                                        let base = div()
                                            .id(btn_id)
                                            .px(px(14.0))
                                            .py(px(8.0))
                                            .rounded(px(8.0))
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .cursor_pointer()
                                            .border_1();
                                        let styled = if is_active {
                                            base.bg(rgb(ACCENT))
                                                .border_color(rgb(ACCENT))
                                                .text_color(rgb(WHITE))
                                        } else {
                                            base.bg(rgb(BG_ELEVATED))
                                                .border_color(rgb(BORDER_SUBTLE))
                                                .text_color(rgb(TEXT_PRIMARY))
                                        };
                                        styled
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_tab(t, cx);
                                            }))
                                            .child(t.upper())
                                    })),
                            )
                            // .action-group
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(12.0))
                                    .on_children_prepainted(move |bounds, _window, _cx| {
                                        let mut rt = runtime_actions.lock().unwrap();
                                        if bounds.len() >= 2 {
                                            rt.increment_rect =
                                                Some(RectDto::from_bounds(bounds[1]));
                                        }
                                        if bounds.len() >= 3 {
                                            rt.add_rect = Some(RectDto::from_bounds(bounds[2]));
                                        }
                                    })
                                    .child(
                                        div()
                                            .id("counter-value")
                                            .text_size(px(18.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .child(format!("Clicks: {}", count)),
                                    )
                                    .child(
                                        div()
                                            .id("btn-increment")
                                            .px(px(14.0))
                                            .py(px(8.0))
                                            .rounded(px(8.0))
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .cursor_pointer()
                                            .bg(rgb(ACCENT))
                                            .border_1()
                                            .border_color(rgb(ACCENT))
                                            .text_color(rgb(WHITE))
                                            .hover(|s| s.bg(rgb(ACCENT_HOVER)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.increment(cx);
                                            }))
                                            .child("Increment"),
                                    )
                                    .child(
                                        div()
                                            .id("btn-add")
                                            .px(px(14.0))
                                            .py(px(8.0))
                                            .rounded(px(8.0))
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .cursor_pointer()
                                            .bg(rgb(BG_ELEVATED))
                                            .border_1()
                                            .border_color(rgb(BORDER_SUBTLE))
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.add_item(cx);
                                            }))
                                            .child("Add Row"),
                                    ),
                            ),
                    )
                    // .status-line
                    .child(
                        div()
                            .id("status-line")
                            .text_size(px(13.0))
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!(
                                "Active tab: {} · Total rows: {} · Clicks: {}",
                                active_tab.as_str(),
                                items_len,
                                count
                            )),
                    )
                    // .item-list
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .children(self.items.iter().map(|item| {
                                let pill_base = div()
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .rounded(px(9999.0))
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .border_1();
                                let pill = match item.status {
                                    ItemStatus::Ready => pill_base
                                        .bg(rgb(EMERALD_BG))
                                        .border_color(rgb(EMERALD_BORDER))
                                        .text_color(rgb(EMERALD_TEXT)),
                                    ItemStatus::Pending => pill_base
                                        .bg(rgb(BG_SURFACE))
                                        .border_color(rgb(BORDER_SUBTLE))
                                        .text_color(rgb(TEXT_MUTED)),
                                };
                                div()
                                    .id(("item-row", item.id))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .px(px(16.0))
                                    .py(px(12.0))
                                    .rounded(px(10.0))
                                    .border_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .bg(rgb(BG_ELEVATED))
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .child(item.title.clone()),
                                    )
                                    .child(pill.child(item.status.as_str()))
                            })),
                    ),
            )
            // Zero-size trailing paint hook: runs at the end of Window::draw(), then schedules
            // a main-queue task that executes immediately after Window::present() + complete_frame().
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, _, _window, cx| {
                        let scene_done = Instant::now();
                        {
                            let mut rt = runtime_frame.lock().unwrap();
                            if let Some(t0) = rt.pending_click_start {
                                let ms = scene_done.duration_since(t0).as_secs_f64() * 1000.0;
                                rt.pending_click_scene_ms = Some(ms);
                                rt.last_frame_scene_ms = Some(ms);
                            }
                        }

                        let rt_post = runtime_frame.clone();
                        let cfg_post = cfg.clone();
                        let mut async_cx = cx.to_async();
                        cx.foreground_executor()
                            .spawn(async move {
                                let present_done = Instant::now();
                                let mut should_quit = false;
                                let mut stdout_json: Option<String> = None;
                                let mut trigger_bench_click = false;
                                let mut trigger_verify = false;

                                {
                                    let mut rt = rt_post.lock().unwrap();
                                    rt.frames_presented += 1;
                                    if rt.first_frame_ms.is_none() {
                                        if let Some(start) = rt.process_start {
                                            rt.first_frame_ms = Some(
                                                present_done.duration_since(start).as_secs_f64()
                                                    * 1000.0,
                                            );
                                        }
                                    }

                                    if let Some(t0) = rt.pending_click_start.take() {
                                        let present_ms =
                                            present_done.duration_since(t0).as_secs_f64() * 1000.0;
                                        let scene_ms =
                                            rt.pending_click_scene_ms.take().unwrap_or(present_ms);
                                        rt.last_frame_present_ms = Some(present_ms);

                                        if rt.bench_active {
                                            if !rt.pending_click_is_warmup {
                                                rt.click_to_scene_ms.push(scene_ms);
                                                rt.click_to_present_ms.push(present_ms);
                                            }
                                            rt.bench_completed += 1;
                                            let target_total =
                                                rt.bench_total_warmup + rt.bench_total_timed;
                                            if rt.bench_completed < target_total {
                                                trigger_bench_click = true;
                                            } else if !rt.exited {
                                                rt.exited = true;
                                                should_quit = true;
                                                let payload = serde_json::json!({
                                                    "ok": true,
                                                    "mode": "bench-clicks",
                                                    "firstFrameMs": rt.first_frame_ms,
                                                    "warmupClicks": rt.bench_total_warmup,
                                                    "timedClicks": rt.bench_total_timed,
                                                    "verifiedCount": rt.count,
                                                    "verifiedCounterAfter": rt.counter_text,
                                                    "verifiedStatusLine": rt.status_line,
                                                    "clickToSceneMs": rt.click_to_scene_ms,
                                                    "clickToPresentMs": rt.click_to_present_ms,
                                                    "incrementRect": rt.increment_rect,
                                                });
                                                stdout_json = Some(payload.to_string());
                                            }
                                        }
                                    } else if cfg_post.exit_after_first_frame
                                        && rt.frames_presented == 1
                                        && !rt.exited
                                    {
                                        rt.exited = true;
                                        should_quit = true;
                                        let payload = serde_json::json!({
                                            "ok": true,
                                            "mode": "exit-after-first-frame",
                                            "frames": rt.frames_presented,
                                            "firstFrameMs": rt.first_frame_ms,
                                            "count": rt.count,
                                            "counterText": rt.counter_text,
                                            "statusLine": rt.status_line,
                                            "itemCount": rt.item_count,
                                            "incrementRect": rt.increment_rect,
                                        });
                                        stdout_json = Some(payload.to_string());
                                    } else if cfg_post.bench_clicks.is_some()
                                        && rt.frames_presented == 1
                                        && !rt.bench_active
                                    {
                                        rt.bench_active = true;
                                        rt.bench_total_warmup = cfg_post.warmup_clicks;
                                        rt.bench_total_timed = cfg_post.bench_clicks.unwrap_or(20);
                                        rt.bench_completed = 0;
                                        trigger_bench_click = true;
                                    } else if cfg_post.verify_all_interactions && !rt.exited {
                                        if rt.frames_presented == 1 {
                                            rt.verify_step = 0;
                                            trigger_verify = true;
                                        } else {
                                            rt.verify_step += 1;
                                            if rt.verify_step < 3 {
                                                trigger_verify = true;
                                            } else {
                                                rt.exited = true;
                                                should_quit = true;
                                                let payload = serde_json::json!({
                                                    "ok": rt.tab == "metrics" && rt.count == 1 && rt.item_count == 5,
                                                    "mode": "verify-all",
                                                    "frames": rt.frames_presented,
                                                    "tab": rt.tab,
                                                    "count": rt.count,
                                                    "itemCount": rt.item_count,
                                                    "counterText": rt.counter_text,
                                                    "statusLine": rt.status_line,
                                                });
                                                stdout_json = Some(payload.to_string());
                                            }
                                        }
                                    }
                                }

                                if let Some(line) = stdout_json {
                                    println!("{line}");
                                    let _ = std::io::stdout().flush();
                                }

                                if trigger_bench_click {
                                    let rt_click = rt_post.clone();
                                    let _ = window_handle.update(&mut async_cx, |_, window, _| {
                                        schedule_next_bench_click(window, rt_click);
                                    });
                                } else if trigger_verify {
                                    let rt_v = rt_post.clone();
                                    let _ = window_handle.update(&mut async_cx, |_, window, _| {
                                        schedule_next_verify_step(window, rt_v);
                                    });
                                } else if should_quit {
                                    let _ = async_cx.update(|cx| cx.quit());
                                }
                            })
                            .detach();
                    },
                )
                .absolute()
                .size(px(0.0)),
            )
    }
}

enum UiCommand {
    Click {
        x: f32,
        y: f32,
        reply: std::sync::mpsc::SyncSender<Result<usize, String>>,
    },
    Quit,
}

#[derive(Default)]
struct CommandQueueState {
    items: VecDeque<UiCommand>,
    waker: Option<Waker>,
    closed: bool,
}

#[derive(Clone, Default)]
struct CommandQueue(Arc<Mutex<CommandQueueState>>);

impl CommandQueue {
    fn push(&self, cmd: UiCommand) {
        let waker = {
            let mut st = self.0.lock().unwrap();
            st.items.push_back(cmd);
            st.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn close(&self) {
        let waker = {
            let mut st = self.0.lock().unwrap();
            st.closed = true;
            st.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn next(&self) -> NextCommand {
        NextCommand(self.0.clone())
    }
}

struct NextCommand(Arc<Mutex<CommandQueueState>>);

impl Future for NextCommand {
    type Output = Option<UiCommand>;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let mut st = self.0.lock().unwrap();
        if let Some(cmd) = st.items.pop_front() {
            Poll::Ready(Some(cmd))
        } else if st.closed {
            Poll::Ready(None)
        } else {
            st.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

fn spawn_control_server(
    port: u16,
    window_handle: AnyWindowHandle,
    runtime: Arc<Mutex<BenchRuntime>>,
    cx: &App,
) {
    let queue = CommandQueue::default();
    let queue_rx = queue.clone();
    let rt_ui = runtime.clone();

    cx.spawn(async move |cx| {
        let mut acx = cx.clone();
        while let Some(cmd) = queue_rx.next().await {
            match cmd {
                UiCommand::Click { x, y, reply } => {
                    let rt_clone = rt_ui.clone();
                    let res = window_handle
                        .update(&mut acx, |_, window, cx| {
                            {
                                let mut rt = rt_clone.lock().unwrap();
                                rt.pending_click_start = Some(Instant::now());
                                rt.pending_click_scene_ms = None;
                            }
                            dispatch_click_at(window, cx, &rt_clone, x, y)?;
                            request_layer_redraw(window);
                            Ok::<usize, String>(rt_clone.lock().unwrap().count)
                        })
                        .map_err(|e| e.to_string())
                        .and_then(|inner| inner);
                    let _ = reply.send(res);
                }
                UiCommand::Quit => {
                    let _ = acx.update(|cx| cx.quit());
                    break;
                }
            }
        }
    })
    .detach();

    std::thread::spawn(move || {
        let listener =
            TcpListener::bind(("127.0.0.1", port)).expect("failed to bind GPUI control port");
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                continue;
            }
            let req: ControlRequest = match serde_json::from_str(line.trim()) {
                Ok(r) => r,
                Err(err) => {
                    let _ = writeln!(
                        stream,
                        "{}",
                        serde_json::json!({ "ok": false, "error": err.to_string() })
                    );
                    continue;
                }
            };

            match req.cmd.as_str() {
                "stats" => {
                    let rt = runtime.lock().unwrap();
                    let resp = StatsResponse {
                        ok: true,
                        frames: rt.frames_presented,
                        first_frame_ms: rt.first_frame_ms,
                        count: rt.count,
                        tab: rt.tab.clone(),
                        item_count: rt.item_count,
                        counter_text: rt.counter_text.clone(),
                        status_line: rt.status_line.clone(),
                        increment_rect: rt.increment_rect,
                        add_rect: rt.add_rect,
                        tab_rects: rt.tab_rects,
                        last_frame_scene_ms: rt.last_frame_scene_ms,
                        last_frame_present_ms: rt.last_frame_present_ms,
                    };
                    let _ = writeln!(stream, "{}", serde_json::to_string(&resp).unwrap());
                }
                "click" => {
                    let (x, y) = match (req.x, req.y) {
                        (Some(x), Some(y)) => (x, y),
                        _ => {
                            let rt = runtime.lock().unwrap();
                            match rt.increment_rect {
                                Some(r) => r.center(),
                                None => {
                                    let _ = writeln!(
                                        stream,
                                        "{}",
                                        serde_json::json!({ "ok": false, "error": "increment_rect not ready" })
                                    );
                                    continue;
                                }
                            }
                        }
                    };
                    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<usize, String>>(1);
                    queue.push(UiCommand::Click { x, y, reply: tx });

                    match rx.recv() {
                        Ok(Ok(count_after)) => {
                            let _ = writeln!(
                                stream,
                                "{}",
                                serde_json::json!({ "ok": true, "count": count_after })
                            );
                        }
                        Ok(Err(e)) => {
                            let _ = writeln!(
                                stream,
                                "{}",
                                serde_json::json!({ "ok": false, "error": e })
                            );
                        }
                        Err(e) => {
                            let _ = writeln!(
                                stream,
                                "{}",
                                serde_json::json!({ "ok": false, "error": e.to_string() })
                            );
                        }
                    }
                }
                "quit" => {
                    queue.push(UiCommand::Quit);
                    let _ = writeln!(stream, "{}", serde_json::json!({ "ok": true }));
                    break;
                }
                other => {
                    let _ = writeln!(
                        stream,
                        "{}",
                        serde_json::json!({ "ok": false, "error": format!("unknown cmd: {other}") })
                    );
                }
            }
        }
        queue.close();
    });
}

fn main() {
    let process_start = Instant::now();
    let cfg = parse_cli_args();
    let runtime = Arc::new(Mutex::new(BenchRuntime {
        process_start: Some(process_start),
        ..Default::default()
    }));

    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(cfg.width), px(cfg.height)), cx);
        let rt_for_view = runtime.clone();
        let cfg_for_view = cfg.clone();

        let window_handle = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(cfg.title.clone().into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| BenchView::new(window, cx, rt_for_view, cfg_for_view)),
            )
            .expect("failed to open GPUI benchmark window");

        if let Some(port) = cfg.control_port {
            let any_handle: AnyWindowHandle = window_handle.into();
            spawn_control_server(port, any_handle, runtime.clone(), cx);
        }

        cx.activate(true);
    });
}
