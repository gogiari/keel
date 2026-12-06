#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::sync::Mutex;
use std::time::Instant;
use tauri::{State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

const VIEWPORT_WIDTH: f64 = 960.0;
const VIEWPORT_HEIGHT: f64 = 680.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BenchMode {
    Normal,
    Cold,
    Interact,
}

struct BenchState {
    mode: BenchMode,
    runs: usize,
    start_instant: Instant,
    inner: Mutex<InteractState>,
}

#[derive(Default)]
struct InteractState {
    /// 0 = in-page click->rAF (if visible) or skip if occluded
    /// 1 = in-page click->React commit+forced layout
    /// 2 = host Rust IPC click->React commit+forced layout->ack
    /// 3 = host Rust IPC click->paint (rAF if visible, WKWebView takeSnapshot if occluded)
    phase: u8,
    dom_nodes: usize,
    visibility_state: String,
    in_page_raf_ms: Vec<f64>,
    in_page_raf_last_text: String,
    in_page_layout_ms: Vec<f64>,
    in_page_layout_last_text: String,
    ipc_step: usize, // 0 = warm-up, 1..=runs = timed clicks
    ipc_t0: Option<Instant>,
    ipc_layout_ms: Vec<f64>,
    ipc_layout_last_text: String,
    ipc_paint_ms: Vec<f64>,
    ipc_paint_last_text: String,
    ipc_paint_method: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ColdReadyPayload {
    layout_uptime_ms: f64,
    paint_uptime_ms: f64,
    dom_nodes: usize,
    perf_now_ms: f64,
    visibility_state: String,
    paint_method: String,
    counter_rect_width: f64,
    pid: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InteractResultPayload {
    pid: u32,
    dom_nodes: usize,
    runs: usize,
    visibility_state: String,
    in_page_click_to_raf_ms: Vec<f64>,
    in_page_click_to_raf_last_text: String,
    in_page_click_to_dom_layout_ms: Vec<f64>,
    in_page_click_to_dom_layout_last_text: String,
    ipc_click_to_dom_layout_ms: Vec<f64>,
    ipc_click_to_dom_layout_last_text: String,
    ipc_click_to_paint_ms: Vec<f64>,
    ipc_click_to_paint_last_text: String,
    ipc_paint_method: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColdReadyInput {
    dom_nodes: usize,
    perf_now_ms: f64,
    visibility_state: String,
    raf_fired: bool,
    counter_rect_width: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageReadyInput {
    dom_nodes: usize,
    visibility_state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PhaseDoneInput {
    phase: u8,
    samples: Vec<f64>,
    last_text: String,
}

fn emit_line(prefix: &str, value: &impl Serialize) {
    if let Ok(json) = serde_json::to_string(value) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{prefix} {json}");
        let _ = out.flush();
    }
}

/// Triggers a real macOS WKWebView GPU compositor paint pass via the public
/// `-[WKWebView takeSnapshotWithConfiguration:completionHandler:]` API.
/// Used when macOS WindowServer occlusion (e.g. locked screen) suspends `rAF`.
#[cfg(target_os = "macos")]
fn request_wkwebview_paint_snapshot<F>(window: &WebviewWindow, on_done: F)
where
    F: FnOnce(Result<(), String>) + Send + 'static,
{
    use block2::RcBlock;
    use objc2_app_kit::NSImage;
    use objc2_foundation::NSError;
    use objc2_web_kit::WKWebView;
    use std::sync::{Arc, Mutex as StdMutex};

    let cb = Arc::new(StdMutex::new(Some(on_done)));
    let cb_err = cb.clone();
    let res = window.with_webview(move |platform_webview| unsafe {
        let wk_ptr = platform_webview.inner().cast::<WKWebView>();
        let Some(wk_webview) = wk_ptr.as_ref() else {
            if let Some(f) = cb.lock().unwrap().take() {
                f(Err("null WKWebView pointer".into()));
            }
            return;
        };
        let cb_inner = cb.clone();
        let block = RcBlock::new(move |_img: *mut NSImage, err: *mut NSError| {
            let outcome = if err.is_null() {
                Ok(())
            } else {
                Err(format!("{:?}", &*err))
            };
            if let Some(f) = cb_inner.lock().unwrap().take() {
                f(outcome);
            }
        });
        wk_webview.takeSnapshotWithConfiguration_completionHandler(None, &block);
    });
    if let Err(err) = res {
        if let Some(f) = cb_err.lock().unwrap().take() {
            f(Err(format!("with_webview failed: {err}")));
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn request_wkwebview_paint_snapshot<F>(_window: &WebviewWindow, on_done: F)
where
    F: FnOnce(Result<(), String>) + Send + 'static,
{
    on_done(Ok(()));
}

#[tauri::command]
fn bench_cold_ready(
    input: ColdReadyInput,
    window: WebviewWindow,
    state: State<'_, BenchState>,
) {
    if state.mode != BenchMode::Cold {
        return;
    }
    let layout_uptime_ms = state.start_instant.elapsed().as_secs_f64() * 1000.0;
    let start_instant = state.start_instant;

    if input.raf_fired {
        emit_line(
            "TAURI_BENCH_READY",
            &ColdReadyPayload {
                layout_uptime_ms,
                paint_uptime_ms: layout_uptime_ms,
                dom_nodes: input.dom_nodes,
                perf_now_ms: input.perf_now_ms,
                visibility_state: input.visibility_state,
                paint_method: "raf".into(),
                counter_rect_width: input.counter_rect_width,
                pid: std::process::id(),
            },
        );
    } else {
        // Screen is occluded/locked so WKWebView suspended rAF; trigger a real
        // WebKit compositor paint pass via public takeSnapshotWithConfiguration.
        request_wkwebview_paint_snapshot(&window, move |res| {
            let paint_uptime_ms = start_instant.elapsed().as_secs_f64() * 1000.0;
            let paint_method = match res {
                Ok(()) => "wkwebview-takeSnapshot".to_string(),
                Err(e) => format!("layout-flush-only ({e})"),
            };
            emit_line(
                "TAURI_BENCH_READY",
                &ColdReadyPayload {
                    layout_uptime_ms,
                    paint_uptime_ms,
                    dom_nodes: input.dom_nodes,
                    perf_now_ms: input.perf_now_ms,
                    visibility_state: input.visibility_state,
                    paint_method,
                    counter_rect_width: input.counter_rect_width,
                    pid: std::process::id(),
                },
            );
        });
    }
}

#[tauri::command]
fn bench_error(message: String) {
    eprintln!("TAURI_BENCH_ERROR {message}");
    std::process::exit(2);
}

fn dispatch_ipc_layout_click(window: &WebviewWindow, state: &BenchState) {
    {
        let mut guard = state.inner.lock().unwrap();
        guard.ipc_t0 = Some(Instant::now());
    }
    let js = r#"
(() => {
  const btn = document.getElementById('btn-increment');
  const counter = document.getElementById('counter-value');
  if (!btn || !counter) {
    window.__tauriBenchInvoke('bench_error', { message: 'Missing elements in IPC layout phase' });
    return;
  }
  const obs = new MutationObserver(() => {
    obs.disconnect();
    void counter.getBoundingClientRect().width;
    window.__tauriBenchInvoke('bench_ipc_layout_ack', { text: counter.textContent.trim() });
  });
  obs.observe(counter, { childList: true, characterData: true, subtree: true });
  btn.click();
})();
"#;
    if let Err(err) = window.eval(js) {
        eprintln!("TAURI_BENCH_ERROR eval ipc layout click failed: {err}");
        std::process::exit(2);
    }
}

fn dispatch_ipc_paint_click(window: &WebviewWindow, state: &BenchState, use_raf: bool) {
    {
        let mut guard = state.inner.lock().unwrap();
        guard.ipc_t0 = Some(Instant::now());
        guard.ipc_paint_method = if use_raf {
            "ipc-click-to-raf".into()
        } else {
            "ipc-click-to-wkwebview-takeSnapshot".into()
        };
    }
    let js = if use_raf {
        r#"
(() => {
  const btn = document.getElementById('btn-increment');
  const counter = document.getElementById('counter-value');
  btn.click();
  requestAnimationFrame(() => {
    window.__tauriBenchInvoke('bench_ipc_paint_ack', { text: counter.textContent.trim(), needsSnapshot: false });
  });
})();
"#
    } else {
        r#"
(() => {
  const btn = document.getElementById('btn-increment');
  const counter = document.getElementById('counter-value');
  const obs = new MutationObserver(() => {
    obs.disconnect();
    void counter.getBoundingClientRect().width;
    window.__tauriBenchInvoke('bench_ipc_paint_ack', { text: counter.textContent.trim(), needsSnapshot: true });
  });
  obs.observe(counter, { childList: true, characterData: true, subtree: true });
  btn.click();
})();
"#
    };
    if let Err(err) = window.eval(js) {
        eprintln!("TAURI_BENCH_ERROR eval ipc paint click failed: {err}");
        std::process::exit(2);
    }
}

#[tauri::command]
fn bench_page_ready(
    input: PageReadyInput,
    window: WebviewWindow,
    state: State<'_, BenchState>,
) {
    if state.mode != BenchMode::Interact {
        return;
    }
    let (phase, runs, is_visible) = {
        let mut guard = state.inner.lock().unwrap();
        if guard.dom_nodes == 0 {
            guard.dom_nodes = input.dom_nodes;
        }
        if guard.visibility_state.is_empty() {
            guard.visibility_state = input.visibility_state.clone();
        }
        let is_vis = input.visibility_state == "visible";
        // If screen is occluded/locked, skip Phase 0 (in-page rAF) rather than hanging.
        if guard.phase == 0 && !is_vis {
            guard.phase = 1;
        }
        (guard.phase, state.runs, is_vis)
    };

    match phase {
        0 => {
            let js = format!(
                r#"
(async () => {{
  try {{
    const n = {runs};
    const btn = document.getElementById('btn-increment');
    const counter = document.getElementById('counter-value');
    const clickAndRaf = () => new Promise((resolve) => {{
      const t0 = performance.now();
      btn.click();
      requestAnimationFrame(() => {{
        resolve({{ ms: performance.now() - t0, text: counter.textContent.trim() }});
      }});
    }});
    const warm = await clickAndRaf();
    if (warm.text !== 'Clicks: 1') throw new Error('Phase 0 warm-up failed: ' + warm.text);
    const samples = [];
    let lastText = warm.text;
    for (let i = 0; i < n; i++) {{
      const r = await clickAndRaf();
      const expected = 'Clicks: ' + (i + 2);
      if (r.text !== expected) throw new Error('Phase 0 mismatch: expected ' + expected + ', got ' + r.text);
      samples.push(r.ms);
      lastText = r.text;
    }}
    await window.__tauriBenchInvoke('bench_phase_done', {{ input: {{ phase: 0, samples, lastText }} }});
  }} catch (e) {{
    await window.__tauriBenchInvoke('bench_error', {{ message: String(e && e.stack || e) }});
  }}
}})();
"#
            );
            let _ = window.eval(&js);
        }
        1 => {
            let js = format!(
                r#"
(async () => {{
  try {{
    const n = {runs};
    const btn = document.getElementById('btn-increment');
    const counter = document.getElementById('counter-value');
    const clickAndLayout = () => new Promise((resolve) => {{
      const t0 = performance.now();
      const obs = new MutationObserver(() => {{
        obs.disconnect();
        void counter.getBoundingClientRect().width;
        resolve({{ ms: performance.now() - t0, text: counter.textContent.trim() }});
      }});
      obs.observe(counter, {{ childList: true, characterData: true, subtree: true }});
      btn.click();
    }});
    const warm = await clickAndLayout();
    if (warm.text !== 'Clicks: 1') throw new Error('Phase 1 warm-up failed: ' + warm.text);
    const samples = [];
    let lastText = warm.text;
    for (let i = 0; i < n; i++) {{
      const r = await clickAndLayout();
      const expected = 'Clicks: ' + (i + 2);
      if (r.text !== expected) throw new Error('Phase 1 mismatch: expected ' + expected + ', got ' + r.text);
      samples.push(r.ms);
      lastText = r.text;
    }}
    await window.__tauriBenchInvoke('bench_phase_done', {{ input: {{ phase: 1, samples, lastText }} }});
  }} catch (e) {{
    await window.__tauriBenchInvoke('bench_error', {{ message: String(e && e.stack || e) }});
  }}
}})();
"#
            );
            let _ = window.eval(&js);
        }
        2 => {
            dispatch_ipc_layout_click(&window, &state);
        }
        3 => {
            dispatch_ipc_paint_click(&window, &state, is_visible);
        }
        _ => {}
    }
}

#[tauri::command]
fn bench_phase_done(
    input: PhaseDoneInput,
    window: WebviewWindow,
    state: State<'_, BenchState>,
) {
    if state.mode != BenchMode::Interact {
        return;
    }
    let next_phase = {
        let mut guard = state.inner.lock().unwrap();
        match input.phase {
            0 => {
                guard.in_page_raf_ms = input.samples;
                guard.in_page_raf_last_text = input.last_text;
                guard.phase = 1;
                1
            }
            1 => {
                guard.in_page_layout_ms = input.samples;
                guard.in_page_layout_last_text = input.last_text;
                guard.phase = 2;
                guard.ipc_step = 0;
                2
            }
            _ => 4,
        }
    };
    if next_phase <= 3 {
        let _ = window.eval("location.reload()");
    }
}

#[tauri::command]
fn bench_ipc_layout_ack(
    text: String,
    window: WebviewWindow,
    state: State<'_, BenchState>,
) {
    if state.mode != BenchMode::Interact {
        return;
    }
    let elapsed_ms = {
        let guard = state.inner.lock().unwrap();
        guard
            .ipc_t0
            .map(|t0| t0.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(f64::NAN)
    };
    let next_action = {
        let mut guard = state.inner.lock().unwrap();
        let expected = format!("Clicks: {}", guard.ipc_step + 1);
        if text != expected {
            eprintln!("TAURI_BENCH_ERROR Phase 2 IPC layout mismatch: expected {expected}, got {text}");
            std::process::exit(2);
        }
        if guard.ipc_step > 0 {
            guard.ipc_layout_ms.push(elapsed_ms);
        }
        guard.ipc_layout_last_text = text;
        guard.ipc_step += 1;
        if guard.ipc_step > state.runs {
            guard.phase = 3;
            guard.ipc_step = 0;
            "reload"
        } else {
            "next"
        }
    };
    if next_action == "reload" {
        let _ = window.eval("location.reload()");
    } else {
        dispatch_ipc_layout_click(&window, &state);
    }
}

fn finish_ipc_paint_step(text: String, window: WebviewWindow) {
    use tauri::Manager;
    let state = window.state::<BenchState>();
    let elapsed_ms = {
        let guard = state.inner.lock().unwrap();
        guard
            .ipc_t0
            .map(|t0| t0.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(f64::NAN)
    };

    let (done_payload, should_continue, is_visible) = {
        let mut guard = state.inner.lock().unwrap();
        let expected = format!("Clicks: {}", guard.ipc_step + 1);
        if text != expected {
            eprintln!("TAURI_BENCH_ERROR Phase 3 IPC paint mismatch: expected {expected}, got {text}");
            std::process::exit(2);
        }
        if guard.ipc_step > 0 {
            guard.ipc_paint_ms.push(elapsed_ms);
        }
        guard.ipc_paint_last_text = text;
        guard.ipc_step += 1;
        let is_vis = guard.visibility_state == "visible";

        if guard.ipc_step > state.runs {
            guard.phase = 4;
            let payload = InteractResultPayload {
                pid: std::process::id(),
                dom_nodes: guard.dom_nodes,
                runs: state.runs,
                visibility_state: guard.visibility_state.clone(),
                in_page_click_to_raf_ms: guard.in_page_raf_ms.clone(),
                in_page_click_to_raf_last_text: guard.in_page_raf_last_text.clone(),
                in_page_click_to_dom_layout_ms: guard.in_page_layout_ms.clone(),
                in_page_click_to_dom_layout_last_text: guard.in_page_layout_last_text.clone(),
                ipc_click_to_dom_layout_ms: guard.ipc_layout_ms.clone(),
                ipc_click_to_dom_layout_last_text: guard.ipc_layout_last_text.clone(),
                ipc_click_to_paint_ms: guard.ipc_paint_ms.clone(),
                ipc_click_to_paint_last_text: guard.ipc_paint_last_text.clone(),
                ipc_paint_method: guard.ipc_paint_method.clone(),
            };
            (Some(payload), false, is_vis)
        } else {
            (None, true, is_vis)
        }
    };

    if let Some(payload) = done_payload {
        emit_line("TAURI_BENCH_INTERACT", &payload);
    } else if should_continue {
        dispatch_ipc_paint_click(&window, &state, is_visible);
    }
}

#[tauri::command]
fn bench_ipc_paint_ack(
    text: String,
    needs_snapshot: bool,
    window: WebviewWindow,
    state: State<'_, BenchState>,
) {
    if state.mode != BenchMode::Interact {
        return;
    }
    if needs_snapshot {
        let win_clone = window.clone();
        request_wkwebview_paint_snapshot(&window, move |res| {
            if let Err(e) = res {
                eprintln!("TAURI_BENCH_ERROR takeSnapshot failed: {e}");
                std::process::exit(2);
            }
            finish_ipc_paint_step(text, win_clone);
        });
    } else {
        finish_ipc_paint_step(text, window);
    }
}

fn build_init_script(mode: BenchMode) -> Option<&'static str> {
    match mode {
        BenchMode::Normal => None,
        BenchMode::Cold => Some(
            r#"
(() => {
  const __tauriInvoke = (cmd, args) => {
    if (window.__TAURI_INTERNALS__ && typeof window.__TAURI_INTERNALS__.invoke === 'function') {
      return window.__TAURI_INTERNALS__.invoke(cmd, args);
    }
    return window.__TAURI__.core.invoke(cmd, args);
  };
  let reported = false;
  const finish = (el, rafFired) => {
    if (reported) return;
    reported = true;
    const rect = el.getBoundingClientRect();
    const domNodes = document.querySelectorAll('*').length;
    __tauriInvoke('bench_cold_ready', {
      input: {
        domNodes,
        perfNowMs: performance.now(),
        visibilityState: document.visibilityState,
        rafFired,
        counterRectWidth: rect.width,
      }
    }).catch((e) => {
      __tauriInvoke('bench_error', { message: 'bench_cold_ready failed: ' + String(e) });
    });
  };
  const poll = () => {
    if (reported) return;
    const el = document.getElementById('counter-value');
    if (el && el.textContent && el.textContent.trim() === 'Clicks: 0') {
      if (document.visibilityState === 'visible') {
        requestAnimationFrame(() => finish(el, true));
      } else {
        // Occluded/locked screen: immediately finish layout flush; Rust runs WKWebView takeSnapshot for GPU paint.
        finish(el, false);
      }
      return;
    }
    setTimeout(poll, 1);
  };
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', poll, { once: true });
  } else {
    poll();
  }
})();
"#,
        ),
        BenchMode::Interact => Some(
            r#"
(() => {
  const __tauriInvoke = (cmd, args) => {
    if (window.__TAURI_INTERNALS__ && typeof window.__TAURI_INTERNALS__.invoke === 'function') {
      return window.__TAURI_INTERNALS__.invoke(cmd, args);
    }
    return window.__TAURI__.core.invoke(cmd, args);
  };
  window.__tauriBenchInvoke = __tauriInvoke;
  let reported = false;
  const poll = () => {
    if (reported) return;
    const el = document.getElementById('counter-value');
    if (el && el.textContent && el.textContent.trim() === 'Clicks: 0') {
      reported = true;
      void el.getBoundingClientRect().width;
      const done = () => {
        const domNodes = document.querySelectorAll('*').length;
        __tauriInvoke('bench_page_ready', {
          input: { domNodes, visibilityState: document.visibilityState }
        }).catch((e) => {
          __tauriInvoke('bench_error', { message: 'bench_page_ready failed: ' + String(e) });
        });
      };
      if (document.visibilityState === 'visible') {
        requestAnimationFrame(done);
      } else {
        setTimeout(done, 0);
      }
      return;
    }
    setTimeout(poll, 1);
  };
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', poll, { once: true });
  } else {
    poll();
  }
})();
"#,
        ),
    }
}

fn main() {
    let start_instant = Instant::now();
    let mode = match std::env::var("TAURI_BENCH_MODE").ok().as_deref() {
        Some("cold") => BenchMode::Cold,
        Some("interact") => BenchMode::Interact,
        _ => BenchMode::Normal,
    };
    let runs = std::env::var("TAURI_BENCH_RUNS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(20);

    let init_script = build_init_script(mode);

    tauri::Builder::default()
        .manage(BenchState {
            mode,
            runs,
            start_instant,
            inner: Mutex::new(InteractState::default()),
        })
        .invoke_handler(tauri::generate_handler![
            bench_cold_ready,
            bench_page_ready,
            bench_phase_done,
            bench_ipc_layout_ack,
            bench_ipc_paint_ack,
            bench_error,
        ])
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            {
                let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
            }
            let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("Comparative UI Benchmark")
                .inner_size(VIEWPORT_WIDTH, VIEWPORT_HEIGHT)
                .resizable(false)
                .visible(true)
                .focused(true);

            if mode != BenchMode::Normal {
                builder = builder
                    .always_on_top(true)
                    .visible_on_all_workspaces(true);
            }

            if let Some(script) = init_script {
                builder = builder.initialization_script(script);
            }

            let window = builder.build()?;
            let _ = window.show();
            let _ = window.set_focus();
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri bench application");
}
