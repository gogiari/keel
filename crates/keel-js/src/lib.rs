pub mod aot_bindings;
pub mod canvas2d;
pub mod fast_api;
pub mod html_parser;
pub mod ime_events;
pub mod native_bridge;
pub mod native_escape;
pub mod snapshot;
pub mod web_apis;
pub mod webgpu;

use crate::fast_api::*;
use crate::native_bridge::{
    cb_clipboard_read_text, cb_clipboard_write_text, cb_close_window, cb_focus_window,
    cb_open_file_dialog, cb_open_window, cb_post_window_message, cb_save_file_dialog,
    cb_set_native_menu,
};
use crate::snapshot::{THREAD_LIVE_ISOLATES, V8_PROCESS_LOCK, external_references};
use keel_dom::{Dom, NodeId};
use keel_layout::{TextContext, layout_document};
use keel_style::StyleEngine;
use std::borrow::Cow;
use std::cell::Cell;
use std::sync::{Arc, Once, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

pub use aot_bindings::aot_fast_api_call_count;
pub use fast_api::fast_api_call_count;
pub use native_bridge::{
    DragEventKind, FileDialogOptions, MemoryNativeHostBridge, MenuItemSpec, NativeHostBridge,
    OpenWindowRequest,
};
pub use native_escape::{NativePoolStats, sha256_bytes, sha256_hex};
pub use snapshot::{
    SNAPSHOT_HEADER_LEN, SNAPSHOT_HEADER_MAGIC, create_base_snapshot,
    create_snapshot_with_optional_vendor, extend_snapshot, snapshot_abi_hash,
};
pub use webgpu::WebGpuBackend;

pub const DOM_PRELUDE_JS: &str = include_str!("../../../packages/runtime-js/src/dom-prelude.js");
pub const AOT_RUNTIME_JS: &str = include_str!("../../../packages/runtime-js/src/aot-runtime.js");

static V8_INIT: Once = Once::new();

pub fn init_v8_once() {
    V8_INIT.call_once(|| {
        // Clamp V8 background platform worker threads (default `0` spawns up to 8 OS threads
        // even in headless/single-window apps, adding thread stacks and idle allocator arenas).
        let platform = v8::new_default_platform(2, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

#[derive(Debug, Clone, Default)]
pub struct KeyEventInit<'a> {
    pub key: &'a str,
    pub code: &'a str,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    pub repeat: bool,
}

/// Engine-agnostic JS runtime trait.
/// Desktop uses `V8Runtime`; future mobile targets (iOS) can plug in Hermes/JSC behind this trait.
pub trait JsRuntime {
    fn eval(&mut self, dom: &mut Dom, code: &str, filename: &str) -> Result<(), String>;
    fn eval_string(&mut self, dom: &mut Dom, code: &str, filename: &str) -> Result<String, String>;
    fn check_syntax(&mut self, code: &str, filename: &str) -> Result<(), String>;
    fn heap_bytes(&mut self) -> usize;
    fn dispatch_pointer(
        &mut self,
        dom: &mut Dom,
        event_type: &str,
        target_id: NodeId,
        x: f32,
        y: f32,
        button: i32,
    ) -> Result<(), String>;
    fn dispatch_click_sequence(
        &mut self,
        dom: &mut Dom,
        target_id: NodeId,
        x: f32,
        y: f32,
        button: i32,
    ) -> Result<(), String>;
    fn dispatch_keyboard(
        &mut self,
        dom: &mut Dom,
        event_type: &str,
        init: &KeyEventInit<'_>,
    ) -> Result<(), String>;
    fn dispatch_ime_preedit(
        &mut self,
        dom: &mut Dom,
        text: &str,
        cursor_bytes: Option<(usize, usize)>,
    ) -> Result<(), String>;
    fn dispatch_ime_commit(&mut self, dom: &mut Dom, text: &str) -> Result<(), String>;
    fn dispatch_ime_cancel(&mut self, dom: &mut Dom) -> Result<(), String>;
    fn dispatch_scroll(
        &mut self,
        dom: &mut Dom,
        target_id: NodeId,
        scroll_left: f32,
        scroll_top: f32,
    ) -> Result<(), String>;
    fn notify_layout_updated(&mut self, dom: &mut Dom) -> Result<(), String>;
    fn notify_viewport_resize(
        &mut self,
        dom: &mut Dom,
        width: f32,
        height: f32,
        dpr: f32,
    ) -> Result<(), String>;
    fn tick(&mut self, dom: &mut Dom) -> Result<(), String>;
    fn take_logs(&mut self) -> Vec<(i32, String)>;
}

pub(crate) struct HostSlot {
    pub(crate) dom: Cell<*mut Dom>,
    pub(crate) style: Cell<*mut StyleEngine>,
    pub(crate) text: Cell<*mut TextContext>,
    pub(crate) viewport_w: Cell<f32>,
    pub(crate) viewport_h: Cell<f32>,
    pub(crate) last_layout_gen: Cell<u64>,
    pub(crate) start: Instant,
    pub(crate) logs: std::cell::RefCell<Vec<(i32, String)>>,
    pub(crate) native_host: std::cell::RefCell<Arc<dyn NativeHostBridge>>,
    pub(crate) native_pool: crate::native_escape::NativeWorkerPool,
    pub(crate) canvas2d: std::cell::RefCell<crate::canvas2d::Canvas2dState>,
    pub(crate) webgpu: std::cell::RefCell<crate::webgpu::WebGpuState>,
}

impl HostSlot {
    pub(crate) fn new(width: f32, height: f32) -> Self {
        Self {
            dom: Cell::new(std::ptr::null_mut()),
            style: Cell::new(std::ptr::null_mut()),
            text: Cell::new(std::ptr::null_mut()),
            viewport_w: Cell::new(width),
            viewport_h: Cell::new(height),
            last_layout_gen: Cell::new(0),
            start: Instant::now(),
            logs: std::cell::RefCell::new(Vec::new()),
            native_host: std::cell::RefCell::new(Arc::new(MemoryNativeHostBridge::new())),
            native_pool: crate::native_escape::NativeWorkerPool::new(),
            canvas2d: std::cell::RefCell::new(crate::canvas2d::Canvas2dState::default()),
            webgpu: std::cell::RefCell::new(crate::webgpu::WebGpuState::new()),
        }
    }

    pub(crate) fn with_dom<R>(&self, f: impl FnOnce(&mut Dom) -> R) -> R {
        let ptr = self.dom.get();
        assert!(!ptr.is_null(), "keel host DOM pointer not bound");
        // SAFETY: `V8Runtime::with_bound_dom` binds a live `&mut Dom` exclusively for the
        // duration of synchronous V8 execution on the same thread and clears it on exit.
        unsafe { f(&mut *ptr) }
    }

    /// Synchronously resolves Stylo styles and Taffy+Parley layout when JS queries
    /// layout-dependent values (`getBoundingClientRect`, `getComputedStyle`) after DOM mutations.
    pub(crate) fn ensure_layout_fresh(&self) {
        let dom_ptr = self.dom.get();
        let style_ptr = self.style.get();
        let text_ptr = self.text.get();
        if dom_ptr.is_null() || style_ptr.is_null() || text_ptr.is_null() {
            return;
        }
        // SAFETY: All three pointers are uniquely bound for the synchronous JS turn on this thread.
        unsafe {
            let dom = &mut *dom_ptr;
            if dom.generation == self.last_layout_gen.get() {
                return;
            }
            let style = &mut *style_ptr;
            let text = &mut *text_ptr;
            style.resolve(dom);
            layout_document(dom, text, self.viewport_w.get(), self.viewport_h.get());
            self.last_layout_gen.set(dom.generation);
        }
    }
}

/// Coordinates V8's process-wide shared `ReadOnlyHeap` across isolates:
/// - Default-snapshot isolates (`V8Runtime::new`) share a read lock.
/// - Custom-snapshot isolates (`V8Runtime::from_snapshot*`) and `SnapshotCreator`
///   take an exclusive write lock so V8 never mixes incompatible `ReadOnlyHeap`s
///   from different snapshots within the same process.
enum IsolateProcessGuard {
    Shared(#[allow(dead_code)] RwLockReadGuard<'static, ()>),
    Exclusive(#[allow(dead_code)] RwLockWriteGuard<'static, ()>),
}

impl IsolateProcessGuard {
    fn shared() -> Self {
        let guard = V8_PROCESS_LOCK.read().unwrap_or_else(|e| e.into_inner());
        THREAD_LIVE_ISOLATES.with(|c| c.set(c.get() + 1));
        Self::Shared(guard)
    }

    fn exclusive() -> Result<Self, String> {
        if THREAD_LIVE_ISOLATES.with(|c| c.get()) > 0 {
            return Err(
                "Cannot boot a custom-snapshot V8Runtime while another V8Runtime is alive on the same thread"
                    .to_string(),
            );
        }
        let guard = V8_PROCESS_LOCK.write().unwrap_or_else(|e| e.into_inner());
        THREAD_LIVE_ISOLATES.with(|c| c.set(c.get() + 1));
        Ok(Self::Exclusive(guard))
    }
}

impl Drop for IsolateProcessGuard {
    fn drop(&mut self) {
        THREAD_LIVE_ISOLATES.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

pub struct V8Runtime {
    // Field drop order matters: drop `context` before `isolate`, and release `_process_guard`
    // only after `isolate` is fully disposed.
    context: v8::Global<v8::Context>,
    isolate: v8::OwnedIsolate,
    _process_guard: IsolateProcessGuard,
}

impl Drop for V8Runtime {
    fn drop(&mut self) {
        // Join all Rust worker pool threads and release WebGPU V8 globals before `self.isolate`
        // (and its ArrayBuffer::Allocator) is disposed.
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.native_pool.shutdown();
            slot.webgpu.borrow_mut().clear_v8_globals();
        }
    }
}

impl V8Runtime {
    pub fn new(dom: &mut Dom, width: f32, height: f32, dpr: f32) -> Result<Self, String> {
        init_v8_once();
        let process_guard = IsolateProcessGuard::shared();
        let mut isolate = v8::Isolate::new(v8::CreateParams::default());
        isolate.set_slot(HostSlot::new(width, height));

        let context = {
            v8::scope!(let handle_scope, &mut isolate);
            let ctx = v8::Context::new(handle_scope, Default::default());
            let scope = &mut v8::ContextScope::new(handle_scope, ctx);
            install_host_bindings(scope);
            v8::Global::new(scope, ctx)
        };

        let mut rt = Self {
            context,
            isolate,
            _process_guard: process_guard,
        };
        rt.eval(dom, DOM_PRELUDE_JS, "keel://dom-prelude.js")?;
        rt.eval(dom, AOT_RUNTIME_JS, "keel://aot-runtime.js")?;
        rt.boot_document(dom, width, height, dpr)?;
        Ok(rt)
    }

    /// Creates a reusable V8 Startup Snapshot with `__keel` host bindings + `dom-prelude.js`
    /// and optionally pre-evaluates an additional script (e.g., vendor/React).
    pub fn create_snapshot(extra_script: &str) -> Result<Vec<u8>, String> {
        if extra_script.trim().is_empty() {
            create_base_snapshot()
        } else {
            create_snapshot_with_optional_vendor(Some((extra_script, "keel://snapshot-extra.js")))
        }
    }

    /// Boots a `V8Runtime` directly from a static Keel V8 Startup Snapshot blob without
    /// re-parsing or re-evaluating `dom-prelude.js`.
    pub fn from_snapshot(
        snapshot: &'static [u8],
        dom: &mut Dom,
        width: f32,
        height: f32,
        dpr: f32,
    ) -> Result<Self, String> {
        let raw = snapshot::unwrap_and_validate_snapshot_slice(snapshot)?;
        Self::from_startup_data(raw.into(), dom, width, height, dpr)
    }

    /// Boots a `V8Runtime` from an owned snapshot byte vector (e.g., loaded from disk).
    pub fn from_snapshot_owned(
        snapshot: Vec<u8>,
        dom: &mut Dom,
        width: f32,
        height: f32,
        dpr: f32,
    ) -> Result<Self, String> {
        let raw = snapshot::unwrap_and_validate_snapshot_owned(snapshot)?;
        Self::from_startup_data(raw.into(), dom, width, height, dpr)
    }

    fn from_startup_data(
        snapshot: v8::StartupData,
        dom: &mut Dom,
        width: f32,
        height: f32,
        dpr: f32,
    ) -> Result<Self, String> {
        init_v8_once();
        let process_guard = IsolateProcessGuard::exclusive()?;
        let params = v8::CreateParams::default()
            .external_references(Cow::Borrowed(external_references()))
            .snapshot_blob(snapshot);
        let mut isolate = v8::Isolate::new(params);
        isolate.set_slot(HostSlot::new(width, height));
        let context = {
            v8::scope!(let handle_scope, &mut isolate);
            let ctx = v8::Context::new(handle_scope, Default::default());
            v8::Global::new(handle_scope, ctx)
        };
        let mut rt = Self {
            context,
            isolate,
            _process_guard: process_guard,
        };
        // Zero JS parse/compile of `dom-prelude.js` — only wire live Document root IDs & viewport.
        rt.boot_document(dom, width, height, dpr)?;
        Ok(rt)
    }

    fn boot_document(
        &mut self,
        dom: &mut Dom,
        width: f32,
        height: f32,
        dpr: f32,
    ) -> Result<(), String> {
        let doc_id = dom.doc_id as u32;
        let html_id = dom.html_id as u32;
        let head_id = dom.head_id as u32;
        let body_id = dom.body_id as u32;
        self.with_bound_dom(dom, |scope| {
            let global = scope.get_current_context().global(scope);
            let key = v8::String::new(scope, "__keelBootDocument").unwrap();
            let func = global
                .get(scope, key.into())
                .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
                .ok_or_else(|| "__keelBootDocument missing from context/snapshot".to_string())?;
            v8::tc_scope!(let tc, scope);
            let args = [
                v8::Integer::new_from_unsigned(tc, doc_id).into(),
                v8::Integer::new_from_unsigned(tc, html_id).into(),
                v8::Integer::new_from_unsigned(tc, head_id).into(),
                v8::Integer::new_from_unsigned(tc, body_id).into(),
                v8::Number::new(tc, width as f64).into(),
                v8::Number::new(tc, height as f64).into(),
                v8::Number::new(tc, dpr as f64).into(),
            ];
            let recv = v8::undefined(tc).into();
            if func.call(tc, recv, &args).is_none() {
                return Err(format_tc_error(tc));
            }
            Ok(())
        })
    }

    /// Triggers a full V8 garbage collection and drains `FinalizationRegistry` cleanup callbacks
    /// with the live `Dom` bound so detached unreferenced nodes are reclaimed from `Slab<Node>`.
    pub fn collect_garbage(&mut self, dom: &mut Dom) {
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.dom.set(dom as *mut Dom);
        }
        let platform = v8::V8::get_current_platform();
        // Clear ECMAScript KeepDuringJob set so WeakRefs created in prior turns become collectible.
        self.isolate.clear_kept_objects();
        self.isolate.low_memory_notification();
        {
            v8::scope!(let handle_scope, &mut self.isolate);
            let ctx = v8::Local::new(handle_scope, &self.context);
            let scope = &mut v8::ContextScope::new(handle_scope, ctx);
            while v8::Platform::pump_message_loop(&platform, scope, false) {}
            scope.perform_microtask_checkpoint();
        }
        // Second GC + message loop pump ensures FinalizationRegistry callbacks queued by GC execute.
        self.isolate.clear_kept_objects();
        self.isolate.low_memory_notification();
        {
            v8::scope!(let handle_scope, &mut self.isolate);
            let ctx = v8::Local::new(handle_scope, &self.context);
            let scope = &mut v8::ContextScope::new(handle_scope, ctx);
            while v8::Platform::pump_message_loop(&platform, scope, false) {}
            scope.perform_microtask_checkpoint();
        }
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.dom.set(std::ptr::null_mut());
        }
    }

    /// Temporarily binds `StyleEngine` and `TextContext` so synchronous JS queries
    /// (`getBoundingClientRect`, `getComputedStyle`) flush dirty style/layout on demand.
    pub fn with_layout_context<R>(
        &mut self,
        style: &mut StyleEngine,
        text: &mut TextContext,
        width: f32,
        height: f32,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.style.set(style as *mut StyleEngine);
            slot.text.set(text as *mut TextContext);
            slot.viewport_w.set(width);
            slot.viewport_h.set(height);
        }
        let res = f(self);
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.style.set(std::ptr::null_mut());
            slot.text.set(std::ptr::null_mut());
        }
        res
    }

    pub fn mark_layout_generation(&mut self, generation: u64) {
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.last_layout_gen.set(generation);
        }
    }

    /// Replaces the OS native host bridge (clipboard, file dialogs, native menus, multi-window).
    pub fn set_native_host(&mut self, host: Arc<dyn NativeHostBridge>) {
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            *slot.native_host.borrow_mut() = host;
        }
    }

    /// Injects a shared `wgpu 30` backend so `navigator.gpu` and `keel-render`'s `GpuRenderer`
    /// share the exact same `wgpu::Device` & `wgpu::Queue` for zero-copy GPU-to-GPU compositing.
    pub fn set_webgpu_backend(&mut self, backend: WebGpuBackend) {
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.webgpu.borrow_mut().set_backend(backend);
        }
    }

    /// Returns the active `WebGpuBackend` if initialized or injected.
    pub fn webgpu_backend(&self) -> Option<WebGpuBackend> {
        self.isolate
            .get_slot::<HostSlot>()
            .and_then(|slot| slot.webgpu.borrow().backend())
    }

    /// Triggers a standard clipboard/selection action (`"copy" | "cut" | "paste" | "selectAll"`)
    /// through the same DOM `ClipboardEvent` + input splicing flow as `Cmd+C/X/V/A`.
    pub fn dispatch_clipboard_shortcut(
        &mut self,
        dom: &mut Dom,
        action: &str,
    ) -> Result<(), String> {
        native_bridge::dispatch_clipboard_shortcut(self, dom, action)
    }

    /// Updates the JS color scheme (`"light"` / `"dark"`) and fires `change` events on any
    /// `window.matchMedia` `MediaQueryList` whose `matches` value flipped.
    pub fn set_color_scheme(&mut self, dom: &mut Dom, dark: bool) -> Result<(), String> {
        native_bridge::set_color_scheme(self, dom, dark)
    }

    /// Dispatches an OS file drag & drop event (`dragenter`/`dragover`/`dragleave`/`drop`)
    /// with `dataTransfer.files` bubbling from `target_id`.
    pub fn dispatch_file_drag(
        &mut self,
        dom: &mut Dom,
        kind: DragEventKind,
        target_id: NodeId,
        paths: &[String],
        x: f32,
        y: f32,
    ) -> Result<(), String> {
        native_bridge::dispatch_file_drag(self, dom, kind, target_id, paths, x, y)
    }

    /// Dispatches a native menu selection (`CustomEvent('keel:menu', { detail: { id } })`) on `window`,
    /// falling back to standard edit actions (`edit.copy`/`edit.cut`/`edit.paste`/`edit.selectAll`)
    /// if not prevented.
    pub fn dispatch_menu_action(&mut self, dom: &mut Dom, action_id: &str) -> Result<(), String> {
        native_bridge::dispatch_menu_action(self, dom, action_id)
    }

    /// Dispatches a cross-window `MessageEvent('message')` on `window`.
    pub fn dispatch_window_message(
        &mut self,
        dom: &mut Dom,
        source_window_id: u64,
        payload: &str,
    ) -> Result<(), String> {
        native_bridge::dispatch_window_message(self, dom, source_window_id, payload)
    }

    /// Marks the corresponding `WindowProxy` as `closed = true` when a native child window closes.
    pub fn notify_window_closed(&mut self, dom: &mut Dom, window_id: u64) -> Result<(), String> {
        native_bridge::notify_window_closed(self, dom, window_id)
    }

    /// Returns `true` if any async Rust-native escape hatch jobs are still in flight or awaiting
    /// Promise settlement on the V8 thread.
    pub fn has_pending_native_jobs(&self) -> bool {
        native_escape::has_pending_native_jobs(self)
    }

    /// Returns current worker threadpool telemetry for `keelNative`.
    pub fn native_pool_stats(&self) -> Option<NativePoolStats> {
        native_escape::native_pool_stats(self)
    }

    /// Returns `(used_v8_heap_bytes, v8_external_memory_bytes)` from V8's heap statistics.
    pub fn memory_stats_bytes(&mut self) -> (usize, usize) {
        let stats = self.isolate.get_heap_statistics();
        (stats.used_heap_size(), stats.external_memory())
    }

    /// Drains all completed Rust worker threadpool jobs and settles their JS Promises on the V8 thread.
    pub fn poll_native_jobs(&mut self, dom: &mut Dom) -> Result<usize, String> {
        native_escape::poll_native_jobs(self, dom)
    }

    /// Blocks up to `timeout` waiting for all pending Rust-native escape hatch jobs (including
    /// follow-up jobs chained via `async`/`await`) to complete and settle their JS Promises.
    pub fn wait_for_native_jobs(
        &mut self,
        dom: &mut Dom,
        timeout: std::time::Duration,
    ) -> Result<usize, String> {
        native_escape::wait_for_native_jobs(self, dom, timeout)
    }

    pub(crate) fn with_bound_dom<R>(
        &mut self,
        dom: &mut Dom,
        f: impl FnOnce(&mut v8::PinScope<'_, '_>) -> R,
    ) -> R {
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.dom.set(dom as *mut Dom);
        }
        let platform = v8::V8::get_current_platform();
        let result = {
            v8::scope!(let handle_scope, &mut self.isolate);
            let ctx = v8::Local::new(handle_scope, &self.context);
            let scope = &mut v8::ContextScope::new(handle_scope, ctx);
            let res = f(scope);
            scope.perform_microtask_checkpoint();
            while v8::Platform::pump_message_loop(&platform, scope, false) {}
            scope.perform_microtask_checkpoint();
            res
        };
        self.isolate.clear_kept_objects();
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.dom.set(std::ptr::null_mut());
        }
        result
    }
}

impl JsRuntime for V8Runtime {
    fn eval(&mut self, dom: &mut Dom, code: &str, filename: &str) -> Result<(), String> {
        self.with_bound_dom(dom, |scope| eval_in_scope(scope, code, filename))
    }

    fn eval_string(&mut self, dom: &mut Dom, code: &str, filename: &str) -> Result<String, String> {
        self.with_bound_dom(dom, |scope| eval_string_in_scope(scope, code, filename))
    }

    fn check_syntax(&mut self, code: &str, filename: &str) -> Result<(), String> {
        v8::scope!(let handle_scope, &mut self.isolate);
        let ctx = v8::Local::new(handle_scope, &self.context);
        let scope = &mut v8::ContextScope::new(handle_scope, ctx);
        v8::tc_scope!(let tc, scope);
        let source = v8::String::new(tc, code).ok_or("failed to allocate V8 source string")?;
        let name = v8::String::new(tc, filename).unwrap();
        let origin = v8::ScriptOrigin::new(
            tc,
            name.into(),
            0,
            0,
            false,
            0,
            None,
            false,
            false,
            false,
            None,
        );
        if v8::Script::compile(tc, source, Some(&origin)).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    }

    fn heap_bytes(&mut self) -> usize {
        self.isolate.get_heap_statistics().used_heap_size()
    }

    fn dispatch_pointer(
        &mut self,
        dom: &mut Dom,
        event_type: &str,
        target_id: NodeId,
        x: f32,
        y: f32,
        button: i32,
    ) -> Result<(), String> {
        self.with_bound_dom(dom, |scope| {
            let global = scope.get_current_context().global(scope);
            let key = v8::String::new(scope, "__keelDispatchPointer").unwrap();
            let func = global
                .get(scope, key.into())
                .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
                .ok_or_else(|| "__keelDispatchPointer missing".to_string())?;
            v8::tc_scope!(let tc, scope);
            let ev_type = v8::String::new(tc, event_type).unwrap().into();
            let target = v8::Number::new(tc, target_id as f64).into();
            let vx = v8::Number::new(tc, x as f64).into();
            let vy = v8::Number::new(tc, y as f64).into();
            let vbtn = v8::Integer::new(tc, button).into();
            let recv = v8::undefined(tc).into();
            if func.call(tc, recv, &[ev_type, target, vx, vy, vbtn]).is_none() {
                return Err(format_tc_error(tc));
            }
            Ok(())
        })
    }

    fn dispatch_click_sequence(
        &mut self,
        dom: &mut Dom,
        target_id: NodeId,
        x: f32,
        y: f32,
        button: i32,
    ) -> Result<(), String> {
        self.with_bound_dom(dom, |scope| {
            let global = scope.get_current_context().global(scope);
            let key = v8::String::new(scope, "__keelDispatchClickSequence").unwrap();
            let func = global
                .get(scope, key.into())
                .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
                .ok_or_else(|| "__keelDispatchClickSequence missing".to_string())?;
            v8::tc_scope!(let tc, scope);
            let target = v8::Number::new(tc, target_id as f64).into();
            let vx = v8::Number::new(tc, x as f64).into();
            let vy = v8::Number::new(tc, y as f64).into();
            let vbtn = v8::Integer::new(tc, button).into();
            let recv = v8::undefined(tc).into();
            if func.call(tc, recv, &[target, vx, vy, vbtn]).is_none() {
                return Err(format_tc_error(tc));
            }
            Ok(())
        })
    }

    fn dispatch_keyboard(
        &mut self,
        dom: &mut Dom,
        event_type: &str,
        init: &KeyEventInit<'_>,
    ) -> Result<(), String> {
        self.with_bound_dom(dom, |scope| {
            let global = scope.get_current_context().global(scope);
            let key = v8::String::new(scope, "__keelDispatchKey").unwrap();
            let func = global
                .get(scope, key.into())
                .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
                .ok_or_else(|| "__keelDispatchKey missing".to_string())?;
            v8::tc_scope!(let tc, scope);
            let ev_type = v8::String::new(tc, event_type).unwrap().into();
            let vkey = v8::String::new(tc, init.key).unwrap().into();
            let vcode = v8::String::new(tc, init.code).unwrap().into();
            let vshift = v8::Boolean::new(tc, init.shift).into();
            let vctrl = v8::Boolean::new(tc, init.ctrl).into();
            let valt = v8::Boolean::new(tc, init.alt).into();
            let vmeta = v8::Boolean::new(tc, init.meta).into();
            let vrepeat = v8::Boolean::new(tc, init.repeat).into();
            let recv = v8::undefined(tc).into();
            if func
                .call(
                    tc,
                    recv,
                    &[ev_type, vkey, vcode, vshift, vctrl, valt, vmeta, vrepeat],
                )
                .is_none()
            {
                return Err(format_tc_error(tc));
            }
            Ok(())
        })
    }

    fn dispatch_ime_preedit(
        &mut self,
        dom: &mut Dom,
        text: &str,
        cursor_bytes: Option<(usize, usize)>,
    ) -> Result<(), String> {
        ime_events::dispatch_ime_preedit(self, dom, text, cursor_bytes)
    }

    fn dispatch_ime_commit(&mut self, dom: &mut Dom, text: &str) -> Result<(), String> {
        ime_events::dispatch_ime_commit(self, dom, text)
    }

    fn dispatch_ime_cancel(&mut self, dom: &mut Dom) -> Result<(), String> {
        ime_events::dispatch_ime_cancel(self, dom)
    }

    fn dispatch_scroll(
        &mut self,
        dom: &mut Dom,
        target_id: NodeId,
        scroll_left: f32,
        scroll_top: f32,
    ) -> Result<(), String> {
        ime_events::dispatch_scroll(self, dom, target_id, scroll_left, scroll_top)
    }

    fn notify_layout_updated(&mut self, dom: &mut Dom) -> Result<(), String> {
        self.mark_layout_generation(dom.generation);
        self.with_bound_dom(dom, |scope| {
            let global = scope.get_current_context().global(scope);
            let key = v8::String::new(scope, "__keelNotifyLayout").unwrap();
            let Some(func) = global
                .get(scope, key.into())
                .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            else {
                return Ok(());
            };
            v8::tc_scope!(let tc, scope);
            let recv = v8::undefined(tc).into();
            if func.call(tc, recv, &[]).is_none() {
                return Err(format_tc_error(tc));
            }
            Ok(())
        })
    }

    fn notify_viewport_resize(
        &mut self,
        dom: &mut Dom,
        width: f32,
        height: f32,
        dpr: f32,
    ) -> Result<(), String> {
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.viewport_w.set(width);
            slot.viewport_h.set(height);
        }
        self.with_bound_dom(dom, |scope| {
            let global = scope.get_current_context().global(scope);
            let key = v8::String::new(scope, "__keelNotifyResize").unwrap();
            let Some(func) = global
                .get(scope, key.into())
                .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            else {
                return Ok(());
            };
            v8::tc_scope!(let tc, scope);
            let vw = v8::Number::new(tc, width as f64).into();
            let vh = v8::Number::new(tc, height as f64).into();
            let vdpr = v8::Number::new(tc, dpr as f64).into();
            let recv = v8::undefined(tc).into();
            if func.call(tc, recv, &[vw, vh, vdpr]).is_none() {
                return Err(format_tc_error(tc));
            }
            Ok(())
        })
    }

    fn tick(&mut self, dom: &mut Dom) -> Result<(), String> {
        self.poll_native_jobs(dom)?;
        self.with_bound_dom(dom, |scope| {
            let global = scope.get_current_context().global(scope);
            let key = v8::String::new(scope, "__keelTick").unwrap();
            let Some(func) = global
                .get(scope, key.into())
                .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            else {
                return Ok(());
            };
            v8::tc_scope!(let tc, scope);
            let recv = v8::undefined(tc).into();
            if func.call(tc, recv, &[]).is_none() {
                return Err(format_tc_error(tc));
            }
            Ok(())
        })
    }

    fn take_logs(&mut self) -> Vec<(i32, String)> {
        self.isolate
            .get_slot::<HostSlot>()
            .map(|s| std::mem::take(&mut *s.logs.borrow_mut()))
            .unwrap_or_default()
    }
}

pub(crate) fn eval_in_scope(
    scope: &mut v8::PinScope<'_, '_>,
    code: &str,
    filename: &str,
) -> Result<(), String> {
    v8::tc_scope!(let tc, scope);
    let source = v8::String::new(tc, code).ok_or("failed to allocate V8 source string")?;
    let name = v8::String::new(tc, filename).unwrap();
    let origin = v8::ScriptOrigin::new(
        tc,
        name.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        false,
        None,
    );
    let Some(script) = v8::Script::compile(tc, source, Some(&origin)) else {
        return Err(format_tc_error(tc));
    };
    if script.run(tc).is_none() {
        return Err(format_tc_error(tc));
    }
    Ok(())
}

pub(crate) fn eval_string_in_scope(
    scope: &mut v8::PinScope<'_, '_>,
    code: &str,
    filename: &str,
) -> Result<String, String> {
    v8::tc_scope!(let tc, scope);
    let source = v8::String::new(tc, code).ok_or("failed to allocate V8 source string")?;
    let name = v8::String::new(tc, filename).unwrap();
    let origin = v8::ScriptOrigin::new(
        tc,
        name.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        false,
        None,
    );
    let Some(script) = v8::Script::compile(tc, source, Some(&origin)) else {
        return Err(format_tc_error(tc));
    };
    let Some(val) = script.run(tc) else {
        return Err(format_tc_error(tc));
    };
    if val.is_undefined() {
        return Ok("undefined".to_string());
    }
    if val.is_string() {
        return Ok(val.to_rust_string_lossy(tc));
    }
    {
        v8::tc_scope!(let json_tc, tc);
        if let Some(json_str) = v8::json::stringify(json_tc, val) {
            return Ok(json_str.to_rust_string_lossy(json_tc));
        }
    }
    Ok(val.to_rust_string_lossy(tc))
}

pub(crate) fn format_tc_error(tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>) -> String {
    if let Some(exc) = tc.exception() {
        let stack = tc
            .stack_trace()
            .map(|s| format!("\n{}", s.to_rust_string_lossy(tc)))
            .unwrap_or_default();
        if let Some(msg) = tc.message() {
            let line = msg.get_line_number(tc).unwrap_or(0);
            let text = exc.to_rust_string_lossy(tc);
            return format!("JS error (line {line}): {text}{stack}");
        }
        return format!("JS error: {}{stack}", exc.to_rust_string_lossy(tc));
    }
    "Unknown JS error".to_string()
}

fn set_fast_fn(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<v8::Object>,
    name: &str,
    cb: impl v8::MapFnTo<v8::FunctionCallback>,
    overloads: &'static [v8::fast_api::CFunction],
) {
    let key = v8::String::new(scope, name).unwrap();
    let tmpl = v8::FunctionTemplate::builder(cb).build_fast(scope, overloads);
    let func = tmpl.get_function(scope).unwrap();
    obj.set(scope, key.into(), func.into());
}

fn set_slow_fn(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<v8::Object>,
    name: &str,
    cb: impl v8::MapFnTo<v8::FunctionCallback>,
) {
    let key = v8::String::new(scope, name).unwrap();
    let tmpl = v8::FunctionTemplate::builder(cb).build(scope);
    let func = tmpl.get_function(scope).unwrap();
    obj.set(scope, key.into(), func.into());
}

/// Installs all snapshot-safe `__keel` host `FunctionTemplate` bindings onto `globalThis.__keel`.
/// Note: Does NOT access `Dom` or `HostSlot`, so this runs identically inside `SnapshotCreator`.
pub(crate) fn install_host_bindings(scope: &mut v8::PinScope<'_, '_>) {
    let host = v8::Object::new(scope);

    // Tier 2: SeqOneByteString Fast API bindings
    set_fast_fn(scope, host, "createElement", cb_create_element, &OVERLOADS_CREATE_ELEMENT.0);
    set_fast_fn(scope, host, "createElementNS", cb_create_element_ns, &OVERLOADS_CREATE_ELEMENT_NS.0);
    set_fast_fn(scope, host, "createText", cb_create_text, &OVERLOADS_CREATE_TEXT.0);
    set_fast_fn(scope, host, "createComment", cb_create_comment, &OVERLOADS_CREATE_COMMENT.0);
    set_fast_fn(scope, host, "setAttribute", cb_set_attribute, &OVERLOADS_SET_ATTRIBUTE.0);
    set_fast_fn(scope, host, "removeAttribute", cb_remove_attribute, &OVERLOADS_REMOVE_ATTRIBUTE.0);
    set_fast_fn(scope, host, "hasAttribute", cb_has_attribute, &OVERLOADS_HAS_ATTRIBUTE.0);
    set_fast_fn(scope, host, "setText", cb_set_text, &OVERLOADS_SET_TEXT.0);
    set_fast_fn(scope, host, "setInputValue", cb_set_input_value, &OVERLOADS_SET_INPUT_VALUE.0);
    set_fast_fn(scope, host, "getElementById", cb_get_element_by_id, &OVERLOADS_GET_ELEMENT_BY_ID.0);

    // Tier 1: numeric Fast API bindings
    set_fast_fn(scope, host, "insertBefore", cb_insert_before, &OVERLOADS_INSERT_BEFORE.0);
    set_fast_fn(scope, host, "removeChild", cb_remove_child, &OVERLOADS_REMOVE_CHILD.0);
    set_fast_fn(scope, host, "getRectX", cb_get_rect_x, &OVERLOADS_GET_RECT_X.0);
    set_fast_fn(scope, host, "getRectY", cb_get_rect_y, &OVERLOADS_GET_RECT_Y.0);
    set_fast_fn(scope, host, "getRectW", cb_get_rect_w, &OVERLOADS_GET_RECT_W.0);
    set_fast_fn(scope, host, "getRectH", cb_get_rect_h, &OVERLOADS_GET_RECT_H.0);
    set_fast_fn(scope, host, "setFocus", cb_set_focus, &OVERLOADS_SET_FOCUS.0);
    set_fast_fn(scope, host, "getActiveElement", cb_get_active_element, &OVERLOADS_GET_ACTIVE_ELEMENT.0);
    set_fast_fn(scope, host, "isFocusable", cb_is_focusable, &OVERLOADS_IS_FOCUSABLE.0);
    set_fast_fn(scope, host, "nextTabTarget", cb_next_tab_target, &OVERLOADS_NEXT_TAB_TARGET.0);
    set_fast_fn(
        scope,
        host,
        "compareDocumentPosition",
        cb_compare_document_position,
        &OVERLOADS_COMPARE_DOCUMENT_POSITION.0,
    );
    set_fast_fn(scope, host, "nowMs", cb_now_ms, &OVERLOADS_NOW_MS.0);

    // Lazy wrapper tree/lifecycle Fast API bindings
    set_fast_fn(scope, host, "getParent", cb_get_parent, &OVERLOADS_GET_PARENT.0);
    set_fast_fn(scope, host, "getFirstChild", cb_get_first_child, &OVERLOADS_GET_FIRST_CHILD.0);
    set_fast_fn(scope, host, "getLastChild", cb_get_last_child, &OVERLOADS_GET_LAST_CHILD.0);
    set_fast_fn(scope, host, "getNextSibling", cb_get_next_sibling, &OVERLOADS_GET_NEXT_SIBLING.0);
    set_fast_fn(scope, host, "getPrevSibling", cb_get_prev_sibling, &OVERLOADS_GET_PREV_SIBLING.0);
    set_fast_fn(scope, host, "getNodeType", cb_get_node_type, &OVERLOADS_GET_NODE_TYPE.0);
    set_fast_fn(scope, host, "getChildCount", cb_get_child_count, &OVERLOADS_GET_CHILD_COUNT.0);
    set_fast_fn(scope, host, "getChildAt", cb_get_child_at, &OVERLOADS_GET_CHILD_AT.0);
    set_fast_fn(scope, host, "isConnected", cb_is_connected, &OVERLOADS_IS_CONNECTED.0);
    set_fast_fn(scope, host, "contains", cb_contains, &OVERLOADS_CONTAINS.0);
    set_fast_fn(scope, host, "isSvg", cb_is_svg, &OVERLOADS_IS_SVG.0);
    set_fast_fn(scope, host, "hasAttributes", cb_has_attributes, &OVERLOADS_HAS_ATTRIBUTES.0);
    set_fast_fn(scope, host, "markWrapped", cb_mark_wrapped, &OVERLOADS_MARK_WRAPPED.0);
    set_fast_fn(scope, host, "onWrapperGc", cb_on_wrapper_gc, &OVERLOADS_ON_WRAPPER_GC.0);

    // Scroll geometry & offset Fast API bindings
    set_fast_fn(scope, host, "getScrollLeft", cb_get_scroll_left, &OVERLOADS_GET_SCROLL_LEFT.0);
    set_fast_fn(scope, host, "getScrollTop", cb_get_scroll_top, &OVERLOADS_GET_SCROLL_TOP.0);
    set_fast_fn(scope, host, "setScrollOffset", cb_set_scroll_offset, &OVERLOADS_SET_SCROLL_OFFSET.0);
    set_fast_fn(scope, host, "getScrollWidth", cb_get_scroll_width, &OVERLOADS_GET_SCROLL_WIDTH.0);
    set_fast_fn(scope, host, "getScrollHeight", cb_get_scroll_height, &OVERLOADS_GET_SCROLL_HEIGHT.0);
    set_fast_fn(scope, host, "getClientWidth", cb_get_client_width, &OVERLOADS_GET_CLIENT_WIDTH.0);
    set_fast_fn(scope, host, "getClientHeight", cb_get_client_height, &OVERLOADS_GET_CLIENT_HEIGHT.0);

    // Slow-only string/array/log bindings (zero JSON)
    set_slow_fn(scope, host, "getComputedStyle", cb_get_computed_style);
    set_slow_fn(scope, host, "getAttribute", cb_get_attribute);
    set_slow_fn(scope, host, "getAttributeNames", cb_get_attribute_names);
    set_slow_fn(scope, host, "getTagName", cb_get_tag_name);
    set_slow_fn(scope, host, "getText", cb_get_text);
    set_slow_fn(scope, host, "getInputValue", cb_get_input_value);
    set_slow_fn(scope, host, "log", cb_log);

    // Native OS bridge bindings (registered identically in snapshot::external_references)
    set_slow_fn(scope, host, "clipboardReadText", cb_clipboard_read_text);
    set_slow_fn(scope, host, "clipboardWriteText", cb_clipboard_write_text);
    set_slow_fn(scope, host, "openFileDialog", cb_open_file_dialog);
    set_slow_fn(scope, host, "saveFileDialog", cb_save_file_dialog);
    set_slow_fn(scope, host, "setNativeMenu", cb_set_native_menu);
    set_slow_fn(scope, host, "openWindow", cb_open_window);
    set_slow_fn(scope, host, "closeWindow", cb_close_window);
    set_slow_fn(scope, host, "focusWindow", cb_focus_window);
    set_slow_fn(scope, host, "postWindowMessage", cb_post_window_message);

    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, "__keel").unwrap();
    global.set(scope, key.into(), host.into());
    crate::native_escape::install_escape_bindings(scope);
    crate::aot_bindings::install_aot_bindings(scope);
    crate::web_apis::install_web_api_bindings(scope);
    crate::canvas2d::install_canvas2d_bindings(scope);
    crate::webgpu::install_webgpu_bindings(scope);
}

// ============================================================================
// Slow FunctionCallback implementations (fallbacks & string-returning getters)
// ============================================================================

pub(crate) fn cb_create_element(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let tag = args.get(0).to_rust_string_lossy(scope);
    let id = scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        let id = dom.create_element(&tag);
        dom.mark_js_wrapped(id);
        id
    });
    rv.set_uint32(id as u32);
}

pub(crate) fn cb_create_element_ns(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let tag = args.get(0).to_rust_string_lossy(scope);
    let is_svg = args.get(1).boolean_value(scope);
    let id = scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        let id = dom.create_element_ns(&tag, is_svg);
        dom.mark_js_wrapped(id);
        id
    });
    rv.set_uint32(id as u32);
}

pub(crate) fn cb_create_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let text = args.get(0).to_rust_string_lossy(scope);
    let id = scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        let id = dom.create_text(&text);
        dom.mark_js_wrapped(id);
        id
    });
    rv.set_uint32(id as u32);
}

pub(crate) fn cb_create_comment(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let text = args.get(0).to_rust_string_lossy(scope);
    let id = scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        let id = dom.create_comment(&text);
        dom.mark_js_wrapped(id);
        id
    });
    rv.set_uint32(id as u32);
}

pub(crate) fn cb_insert_before(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let parent = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let child = args.get(1).uint32_value(scope).unwrap_or(0) as usize;
    let ref_id = args.get(2).int32_value(scope).unwrap_or(-1);
    let reference = if ref_id >= 0 {
        Some(ref_id as usize)
    } else {
        None
    };
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.insert_before(parent, child, reference);
    });
}

pub(crate) fn cb_remove_child(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let parent = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let child = args.get(1).uint32_value(scope).unwrap_or(0) as usize;
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.remove_child(parent, child);
    });
}

pub(crate) fn cb_set_attribute(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let name = args.get(1).to_rust_string_lossy(scope);
    let val = args.get(2).to_rust_string_lossy(scope);
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.set_attribute(id, &name, &val);
    });
}

pub(crate) fn cb_remove_attribute(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let name = args.get(1).to_rust_string_lossy(scope);
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.remove_attribute(id, &name);
    });
}

pub(crate) fn cb_has_attribute(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let name = args.get(1).to_rust_string_lossy(scope);
    let has = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.has_attribute(id, &name));
    rv.set_bool(has);
}

pub(crate) fn cb_has_attributes(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let has = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.has_attributes(id));
    rv.set_bool(has);
}

pub(crate) fn cb_set_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let text = args.get(1).to_rust_string_lossy(scope);
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.set_text(id, &text);
    });
}

pub(crate) fn cb_set_input_value(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let val = args.get(1).to_rust_string_lossy(scope);
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.set_input_value(id, &val);
    });
}

pub(crate) fn cb_get_element_by_id(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let target = args.get(0).to_rust_string_lossy(scope);
    let found = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.get_element_by_id(&target));
    let val = found.map(|id| id as i32).unwrap_or(-1);
    rv.set_int32(val);
}

pub(crate) fn cb_get_rect_x(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.get_bounding_client_rect(id).x);
    rv.set_double(v as f64);
}

pub(crate) fn cb_get_rect_y(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.get_bounding_client_rect(id).y);
    rv.set_double(v as f64);
}

pub(crate) fn cb_get_rect_w(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.get_bounding_client_rect(id).width);
    rv.set_double(v as f64);
}

pub(crate) fn cb_get_rect_h(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.get_bounding_client_rect(id).height);
    rv.set_double(v as f64);
}

pub(crate) fn cb_get_computed_style(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let prop = args.get(1).to_rust_string_lossy(scope);
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let val = slot.with_dom(|dom| dom.get_computed_style_property(id, &prop));
    let s = v8::String::new(scope, &val).unwrap();
    rv.set(s.into());
}

pub(crate) fn cb_get_attribute(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let name = args.get(1).to_rust_string_lossy(scope);
    let val = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.get_attribute(id, &name).map(str::to_owned));
    match val {
        Some(v) => {
            let s = v8::String::new(scope, &v).unwrap();
            rv.set(s.into());
        }
        None => rv.set_null(),
    }
}

pub(crate) fn cb_get_attribute_names(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let names: Vec<String> = scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.attribute_names(id)
            .into_iter()
            .map(str::to_owned)
            .collect()
    });
    let arr = v8::Array::new(scope, names.len() as i32);
    for (i, n) in names.iter().enumerate() {
        let s = v8::String::new(scope, n).unwrap();
        arr.set_index(scope, i as u32, s.into());
    }
    rv.set(arr.into());
}

pub(crate) fn cb_get_tag_name(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let tag = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.tag_name(id).map(str::to_owned).unwrap_or_default());
    let s = v8::String::new(scope, &tag).unwrap();
    rv.set(s.into());
}

pub(crate) fn cb_get_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let text = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.node_text(id));
    let s = v8::String::new(scope, &text).unwrap();
    rv.set(s.into());
}

pub(crate) fn cb_get_input_value(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let val = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.input_value(id).to_owned());
    let s = v8::String::new(scope, &val).unwrap();
    rv.set(s.into());
}

pub(crate) fn cb_set_focus(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).int32_value(scope).unwrap_or(-1);
    let next = if id >= 0 { Some(id as usize) } else { None };
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.set_focus(next);
    });
}

pub(crate) fn cb_get_active_element(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let active = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.active_element);
    let val = active.map(|id| id as i32).unwrap_or(-1);
    rv.set_int32(val);
}

pub(crate) fn cb_is_focusable(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let ok = slot.with_dom(|dom| dom.is_focusable(id));
    rv.set_bool(ok);
}

pub(crate) fn cb_next_tab_target(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let reverse = args.get(0).boolean_value(scope);
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let next = slot.with_dom(|dom| dom.next_tab_target(reverse));
    let val = next.map(|id| id as i32).unwrap_or(-1);
    rv.set_int32(val);
}

pub(crate) fn cb_compare_document_position(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let a = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let b = args.get(1).uint32_value(scope).unwrap_or(0) as usize;
    let mask = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.compare_document_position(a, b));
    rv.set_uint32(mask as u32);
}

pub(crate) fn cb_now_ms(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let ms = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .start
        .elapsed()
        .as_secs_f64()
        * 1000.0;
    rv.set_double(ms);
}

pub(crate) fn cb_get_parent(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let p = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.parent_of(id).map(|v| v as i32).unwrap_or(-1));
    rv.set_int32(p);
}

pub(crate) fn cb_get_first_child(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let c = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.first_child_of(id).map(|v| v as i32).unwrap_or(-1));
    rv.set_int32(c);
}

pub(crate) fn cb_get_last_child(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let c = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.last_child_of(id).map(|v| v as i32).unwrap_or(-1));
    rv.set_int32(c);
}

pub(crate) fn cb_get_next_sibling(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let s = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.next_sibling_of(id).map(|v| v as i32).unwrap_or(-1));
    rv.set_int32(s);
}

pub(crate) fn cb_get_prev_sibling(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let s = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.prev_sibling_of(id).map(|v| v as i32).unwrap_or(-1));
    rv.set_int32(s);
}

pub(crate) fn cb_get_node_type(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let nt = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.node_type(id));
    rv.set_uint32(nt);
}

pub(crate) fn cb_get_child_count(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let count = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.child_count(id) as u32);
    rv.set_uint32(count);
}

pub(crate) fn cb_get_child_at(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let index = args.get(1).uint32_value(scope).unwrap_or(u32::MAX) as usize;
    let cid = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.child_at(id, index).map(|c| c as i32).unwrap_or(-1));
    rv.set_int32(cid);
}

pub(crate) fn cb_is_connected(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let conn = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.is_connected(id));
    rv.set_bool(conn);
}

pub(crate) fn cb_contains(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let ancestor = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let descendant = args.get(1).uint32_value(scope).unwrap_or(0) as usize;
    let ok = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.contains(ancestor, descendant));
    rv.set_bool(ok);
}

pub(crate) fn cb_is_svg(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let svg = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.is_svg(id));
    rv.set_bool(svg);
}

pub(crate) fn cb_mark_wrapped(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.mark_js_wrapped(id);
    });
}

pub(crate) fn cb_on_wrapper_gc(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.on_wrapper_gc(id);
    });
}

pub(crate) fn cb_get_scroll_left(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let v = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.scroll_offset(id)[0]);
    rv.set_double(v as f64);
}

pub(crate) fn cb_get_scroll_top(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let v = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.scroll_offset(id)[1]);
    rv.set_double(v as f64);
}

pub(crate) fn cb_set_scroll_offset(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let x = args.get(1).number_value(scope).unwrap_or(0.0) as f32;
    let y = args.get(2).number_value(scope).unwrap_or(0.0) as f32;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let changed = slot.with_dom(|dom| dom.set_scroll_offset(id, x, y).1);
    rv.set_bool(changed);
}

pub(crate) fn cb_get_scroll_width(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.scroll_size(id)[0]);
    rv.set_double(v as f64);
}

pub(crate) fn cb_get_scroll_height(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.scroll_size(id)[1]);
    rv.set_double(v as f64);
}

pub(crate) fn cb_get_client_width(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.client_size(id)[0]);
    rv.set_double(v as f64);
}

pub(crate) fn cb_get_client_height(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.client_size(id)[1]);
    rv.set_double(v as f64);
}

pub(crate) fn cb_log(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let level = args.get(0).int32_value(scope).unwrap_or(0);
    let msg = args.get(1).to_rust_string_lossy(scope);
    if level >= 2 {
        eprintln!("[js:error] {msg}");
    } else if level == 1 {
        eprintln!("[js:warn] {msg}");
    } else {
        println!("[js] {msg}");
    }
    scope
        .get_slot::<HostSlot>()
        .unwrap()
        .logs
        .borrow_mut()
        .push((level, msg));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v8_mutates_arena_dom_and_bubbles_click_events() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 1280.0, 800.0, 2.0).unwrap();
        rt.eval(
            &mut dom,
            r#"
            const box = document.createElement('div');
            box.id = 'app';
            box.className = 'flex p-4';
            const btn = document.createElement('button');
            btn.id = 'inc';
            btn.textContent = 'Count: 0';
            let count = 0;
            box.addEventListener('click', (e) => {
                if (e.target === btn) {
                    count += 1;
                    btn.textContent = 'Count: ' + count;
                }
            });
            box.appendChild(btn);
            document.body.appendChild(box);
            "#,
            "test.js",
        )
        .unwrap();

        let btn_id = dom.get_element_by_id("inc").expect("button in Rust DOM");
        assert_eq!(dom.collect_text(btn_id), "Count: 0");

        rt.dispatch_pointer(&mut dom, "click", btn_id, 10.0, 10.0, 0)
            .unwrap();
        assert_eq!(dom.collect_text(btn_id), "Count: 1");

        rt.dispatch_pointer(&mut dom, "click", btn_id, 10.0, 10.0, 0)
            .unwrap();
        assert_eq!(dom.collect_text(btn_id), "Count: 2");
    }

    #[test]
    fn observers_computed_style_tree_walker_focus_and_keyboard_apis() {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 2.0);
        style.add_author_stylesheet(
            r#"
            .panel { display: flex; width: 240px; height: 120px; z-index: 30; }
            .hidden-box { display: none; }
            "#,
        );
        let mut text = TextContext::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 2.0).unwrap();

        rt.with_layout_context(&mut style, &mut text, 800.0, 600.0, |rt| {
            rt.eval(
                &mut dom,
                r#"
                globalThis.__results = {};

                // 1. MutationObserver (childList + attributes + oldValue + subtree)
                const mutations = [];
                const mo = new MutationObserver((records) => {
                    for (const r of records) mutations.push(r.type + ':' + (r.attributeName || r.addedNodes.length));
                });
                const root = document.createElement('div');
                root.id = 'root';
                root.className = 'panel';
                document.body.appendChild(root);
                mo.observe(root, { childList: true, attributes: true, attributeOldValue: true, subtree: true });

                const b1 = document.createElement('button');
                b1.id = 'b1';
                b1.dataset.state = 'closed';
                b1.textContent = 'First';
                const b2 = document.createElement('button');
                b2.id = 'b2';
                b2.textContent = 'Second';
                const hidden = document.createElement('div');
                hidden.className = 'hidden-box';
                const skipped = document.createElement('button');
                hidden.appendChild(skipped);

                root.appendChild(b1);
                root.appendChild(b2);
                root.appendChild(hidden);
                b1.dataset.state = 'open';

                // 2. getComputedStyle backed by real Stylo
                const cs = window.getComputedStyle(root);
                globalThis.__results.computedDisplay = cs.display;
                globalThis.__results.computedZIndex = cs.zIndex;
                globalThis.__results.computedWidth = cs.width;
                globalThis.__results.computedAnim = cs.animationName;

                // 3. DOMRect + ResizeObserver + IntersectionObserver
                const rect = root.getBoundingClientRect();
                globalThis.__results.rectIsDomRect = rect instanceof DOMRect;
                globalThis.__results.rectW = rect.width;
                globalThis.__results.rectH = rect.height;

                const resizeEvents = [];
                const ro = new ResizeObserver((entries) => {
                    resizeEvents.push(entries[0].borderBoxSize[0].inlineSize + 'x' + entries[0].borderBoxSize[0].blockSize);
                });
                ro.observe(root);

                const ioEvents = [];
                const io = new IntersectionObserver((entries) => {
                    ioEvents.push(entries[0].isIntersecting + ':' + entries[0].intersectionRatio);
                });
                io.observe(root);

                // 4. TreeWalker + NodeFilter + selectors + compareDocumentPosition
                const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, {
                    acceptNode(node) {
                        if (window.getComputedStyle(node).display === 'none') return NodeFilter.FILTER_REJECT;
                        return node.tabIndex >= 0 ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_SKIP;
                    }
                });
                const walked = [];
                while (walker.nextNode()) walked.push(walker.currentNode.id);
                globalThis.__results.walked = walked.join(',');
                globalThis.__results.matchesData = b1.matches('button[data-state="open"]');
                globalThis.__results.closestPanel = b1.closest('.panel') === root;
                globalThis.__results.cmpPos = Boolean(b1.compareDocumentPosition(b2) & Node.DOCUMENT_POSITION_FOLLOWING);

                // 5. HTMLSelectElement.prototype.value descriptor (required by Radix Select)
                const sel = document.createElement('select');
                const desc = Object.getOwnPropertyDescriptor(window.HTMLSelectElement.prototype, 'value');
                desc.set.call(sel, 'stylo');
                globalThis.__results.selectVal = sel.value;

                // 6. Focus events + Tab navigation + timers/RAF/microtask
                const focusLog = [];
                b1.addEventListener('focus', () => focusLog.push('b1:focus'));
                b1.addEventListener('blur', () => focusLog.push('b1:blur'));
                b2.addEventListener('focusin', () => focusLog.push('b2:focusin'));
                b1.focus();
                globalThis.__results.activeAfterFocus = document.activeElement.id;

                let rafRan = false;
                let timeoutRan = false;
                let microRan = false;
                queueMicrotask(() => { microRan = true; });
                requestAnimationFrame(() => { rafRan = true; });
                const cancelled = setTimeout(() => { globalThis.__results.cancelledRan = true; }, 0);
                clearTimeout(cancelled);
                setTimeout(() => { timeoutRan = true; }, 0);

                globalThis.__finalize = () => {
                    const out = document.createElement('div');
                    out.id = 'summary';
                    out.textContent = [
                        globalThis.__results.computedDisplay,
                        globalThis.__results.computedZIndex,
                        globalThis.__results.computedWidth,
                        globalThis.__results.computedAnim,
                        globalThis.__results.rectIsDomRect,
                        globalThis.__results.rectW,
                        globalThis.__results.rectH,
                        resizeEvents.join('|'),
                        ioEvents.join('|'),
                        mutations.length >= 3,
                        globalThis.__results.walked,
                        globalThis.__results.matchesData,
                        globalThis.__results.closestPanel,
                        globalThis.__results.cmpPos,
                        globalThis.__results.selectVal,
                        focusLog.join(','),
                        document.activeElement.id,
                        rafRan && timeoutRan && microRan && !globalThis.__results.cancelledRan,
                    ].join(';');
                    document.body.appendChild(out);
                };
                "#,
                "dom_apis_test.js",
            )?;

            // Dispatch Tab keydown to cycle focus b1 -> b2
            let tab = KeyEventInit {
                key: "Tab",
                code: "Tab",
                ..Default::default()
            };
            rt.dispatch_keyboard(&mut dom, "keydown", &tab)?;
            rt.tick(&mut dom)?;
            rt.eval(&mut dom, "globalThis.__finalize();", "finalize.js")?;
            Ok::<(), String>(())
        })
        .unwrap();

        let summary_id = dom.get_element_by_id("summary").expect("summary node");
        let summary = dom.collect_text(summary_id);
        assert_eq!(
            summary,
            "flex;30;240px;none;true;240;120;240x120;true:1;true;b1,b2;true;true;true;stylo;b1:focus,b1:blur,b2:focusin;b2;true"
        );
    }

    #[test]
    fn snapshot_boot_runs_without_re_evaluating_prelude() {
        let base = create_base_snapshot().expect("create base snapshot");
        assert!(base.len() > 10_000, "snapshot blob unexpectedly small");

        {
            let mut dom = Dom::new();
            let mut rt =
                V8Runtime::from_snapshot_owned(base.clone(), &mut dom, 1024.0, 768.0, 2.0).unwrap();

            rt.eval(
                &mut dom,
                r#"
                const el = document.createElement('section');
                el.id = 'snap-root';
                el.setAttribute('data-origin', 'snapshot');
                el.textContent = 'Booted from V8 snapshot';
                document.body.appendChild(el);
                "#,
                "snap_test.js",
            )
            .unwrap();

            let id = dom.get_element_by_id("snap-root").expect("snap-root");
            assert_eq!(dom.get_attribute(id, "data-origin"), Some("snapshot"));
            assert_eq!(dom.collect_text(id), "Booted from V8 snapshot");
        }

        // Also verify extending base snapshot with an extra script
        let extended = extend_snapshot(
            base,
            "globalThis.__VENDOR_VALUE = 42; globalThis.__VENDOR_TAG = 'prewarmed';",
            "vendor.js",
        )
        .expect("extend snapshot");

        let mut dom2 = Dom::new();
        let mut rt2 = V8Runtime::from_snapshot_owned(extended, &mut dom2, 800.0, 600.0, 1.0).unwrap();
        rt2.eval(
            &mut dom2,
            r#"
            const d = document.createElement('div');
            d.id = 'vendor-out';
            d.textContent = globalThis.__VENDOR_TAG + ':' + globalThis.__VENDOR_VALUE + ':' + window.innerWidth;
            document.body.appendChild(d);
            "#,
            "vendor_check.js",
        )
        .unwrap();
        let out_id = dom2.get_element_by_id("vendor-out").expect("vendor-out");
        assert_eq!(dom2.collect_text(out_id), "prewarmed:42:800");
    }

    #[test]
    fn fast_api_handles_ascii_latin1_and_korean_utf16_fallback() {
        let base = create_base_snapshot().expect("create base snapshot");
        let mut dom = Dom::new();
        let mut rt = V8Runtime::from_snapshot_owned(base, &mut dom, 800.0, 600.0, 1.0).unwrap();

        let hits_before = fast_api_call_count();
        rt.eval(
            &mut dom,
            r#"
            // Hot function loop to trigger V8 Maglev/TurboFan Fast API calls (numeric + ASCII + Latin-1)
            const container = document.createElement('div');
            container.id = 'hot-box';
            document.body.appendChild(container);
            function runHotLoop(parent, count) {
                let sum = 0;
                for (let i = 0; i < count; i++) {
                    const n = document.createElement('span');
                    n.setAttribute('data-idx', 'v0');
                    parent.appendChild(n);
                    sum += __keel.getNodeType(n._id);
                    parent.removeChild(n);
                }
                return sum;
            }
            const sum = runHotLoop(container, 12000);
            // Latin-1 (ISO-8859-1 bytes >= 0x80)
            const latin = document.createElement('p');
            latin.id = 'latin-node';
            latin.setAttribute('title', 'café naïve résumé');
            latin.textContent = 'café naïve';
            container.appendChild(latin);

            // Korean + CJK + Emoji (UTF-16 two-byte strings -> auto fallback to slow_cb)
            const ko = document.createElement('p');
            ko.id = 'ko-node';
            ko.setAttribute('data-label', '한국어 테스트 日本語 🚀');
            ko.textContent = '안녕하세요 Keel 네이티브 엔진 🎉';
            container.appendChild(ko);

            // Verify fast + slow reads match
            const out = document.createElement('div');
            out.id = 'verify';
            out.textContent = [
                sum,
                latin.getAttribute('title'),
                latin.textContent,
                ko.getAttribute('data-label'),
                ko.textContent,
                document.getElementById('ko-node') === ko,
                container.firstChild === latin,
                latin.nextSibling === ko,
                ko.previousSibling === latin,
                ko.parentNode === container,
            ].join('|');
            document.body.appendChild(out);
            "#,
            "fast_api_test.js",
        )
        .unwrap();

        let hits_after = fast_api_call_count();
        assert!(
            hits_after > hits_before,
            "expected V8 Fast API C functions to be invoked (before={hits_before}, after={hits_after})"
        );

        let verify_id = dom.get_element_by_id("verify").expect("verify");
        assert_eq!(
            dom.collect_text(verify_id),
            "12000|café naïve résumé|café naïve|한국어 테스트 日本語 🚀|안녕하세요 Keel 네이티브 엔진 🎉|true|true|true|true|true"
        );
    }

    #[test]
    fn lazy_wrapper_gc_reclaims_detached_slab_nodes_and_preserves_listeners() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).unwrap();

        let base_nodes = dom.nodes.len();
        rt.eval(
            &mut dom,
            r#"
            // 1. Connected node with listener must survive GC even without JS reference!
            globalThis.__clicked = 0;
            (() => {
                const btn = document.createElement('button');
                btn.id = 'pinned-btn';
                btn.addEventListener('click', () => { globalThis.__clicked += 1; });
                document.body.appendChild(btn);
            })();

            // 2. Mount and unmount 300 detached subtrees (900 nodes: div + span + text).
            // Keep references in `globalThis.__held` first to prove live wrappers prevent reclamation.
            globalThis.__held = [];
            for (let i = 0; i < 300; i++) {
                const card = document.createElement('div');
                card.setAttribute('class', 'ephemeral');
                const lbl = document.createElement('span');
                lbl.textContent = 'item-' + i;
                card.appendChild(lbl);
                card.addEventListener('click', () => {});
                document.body.appendChild(card);
                document.body.removeChild(card);
                globalThis.__held.push(card);
            }
            "#,
            "gc_reclaim_test.js",
        )
        .unwrap();

        let while_held = dom.nodes.len();
        assert!(
            while_held >= base_nodes + 900,
            "expected detached nodes kept alive while JS holds wrappers, got {while_held}"
        );

        // Drop JS references and run GC -> FinalizationRegistry -> Dom::on_wrapper_gc -> Slab reclaim.
        rt.eval(&mut dom, "globalThis.__held = null;", "drop_refs.js")
            .unwrap();
        rt.collect_garbage(&mut dom);

        let after_gc = dom.nodes.len();
        assert_eq!(
            after_gc,
            base_nodes + 1,
            "expected all 300 unmounted subtrees reclaimed from Slab<Node>, leaving only pinned-btn (base={base_nodes}, after={after_gc})"
        );

        // Pinned button must still receive click events after GC!
        let btn_id = dom.get_element_by_id("pinned-btn").expect("pinned-btn");
        rt.dispatch_pointer(&mut dom, "click", btn_id, 5.0, 5.0, 0)
            .unwrap();
        rt.eval(
            &mut dom,
            r#"
            const res = document.createElement('div');
            res.id = 'click-res';
            res.textContent = String(globalThis.__clicked);
            document.body.appendChild(res);
            "#,
            "verify_click.js",
        )
        .unwrap();
        let res_id = dom.get_element_by_id("click-res").expect("click-res");
        assert_eq!(dom.collect_text(res_id), "1");
    }

    #[test]
    fn eval_string_check_syntax_and_heap_bytes_work() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).unwrap();

        assert!(rt.heap_bytes() > 0, "expected non-zero V8 heap usage");

        // check_syntax compiles without executing side effects
        rt.check_syntax("globalThis.__ran = true; 1 + 2;", "syntax_ok.js")
            .expect("valid syntax should compile");
        let ran = rt
            .eval_string(&mut dom, "typeof globalThis.__ran", "check_ran.js")
            .unwrap();
        assert_eq!(ran, "undefined");

        // invalid syntax returns an error without mutating runtime
        let err = rt
            .check_syntax("const broken = ;", "syntax_err.js")
            .unwrap_err();
        assert!(err.contains("SyntaxError"), "expected SyntaxError, got: {err}");

        // eval_string returns raw strings, JSON-serialized objects/numbers, and undefined
        assert_eq!(
            rt.eval_string(&mut dom, "40 + 2", "num.js").unwrap(),
            "42"
        );
        assert_eq!(
            rt.eval_string(&mut dom, "'hello keel'", "str.js").unwrap(),
            "hello keel"
        );
        assert_eq!(
            rt.eval_string(&mut dom, "({ ok: true, n: 3 })", "obj.js")
                .unwrap(),
            "{\"ok\":true,\"n\":3}"
        );
        assert_eq!(
            rt.eval_string(&mut dom, "undefined", "undef.js").unwrap(),
            "undefined"
        );
    }

    #[test]
    fn korean_hangul_ime_composition_commit_and_controlled_input_state() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 2.0).unwrap();

        rt.eval(
            &mut dom,
            r#"
            globalThis.__events = [];
            globalThis.__controlledState = '';

            const input = document.createElement('input');
            input.id = 'ko-input';
            document.body.appendChild(input);

            // Simulate React 18 valueTracker + controlled onChange handler
            let trackedValue = '';
            input.addEventListener('compositionstart', (e) => {
                globalThis.__events.push('cs:' + (e instanceof CompositionEvent) + ':' + e.data);
            });
            input.addEventListener('compositionupdate', (e) => {
                globalThis.__events.push('cu:' + e.data);
            });
            input.addEventListener('compositionend', (e) => {
                globalThis.__events.push('ce:' + e.data);
            });
            input.addEventListener('input', (e) => {
                globalThis.__events.push('in:' + e.data + ':' + e.inputType + ':' + e.isComposing);
                // React 18 ChangeEventPlugin checks if target.value changed from trackedValue
                if (input.value !== trackedValue) {
                    trackedValue = input.value;
                    globalThis.__controlledState = input.value;
                    // React re-render reconciles controlled value back onto DOM node
                    if (input.value !== globalThis.__controlledState) {
                        input.value = globalThis.__controlledState;
                    }
                }
            });

            input.focus();
            "#,
            "ime_test.js",
        )
        .unwrap();

        // Hangul composition sequence matching winit macOS/Windows IME:
        // Preedit("ㄱ") -> Preedit("가") -> Preedit("간") -> Preedit("", None) -> Commit("간")
        rt.dispatch_ime_preedit(&mut dom, "ㄱ", Some((0, "ㄱ".len())))
            .unwrap();
        rt.dispatch_ime_preedit(&mut dom, "가", Some((0, "가".len())))
            .unwrap();
        rt.dispatch_ime_preedit(&mut dom, "간", Some((0, "간".len())))
            .unwrap();
        // winit clears preedit right before Commit without firing compositionend
        rt.dispatch_ime_preedit(&mut dom, "", None).unwrap();
        rt.dispatch_ime_commit(&mut dom, "간").unwrap();

        // Second syllable: ㄷ -> 다 -> Commit("다")
        rt.dispatch_ime_preedit(&mut dom, "ㄷ", Some((0, "ㄷ".len())))
            .unwrap();
        rt.dispatch_ime_preedit(&mut dom, "다", Some((0, "다".len())))
            .unwrap();
        rt.dispatch_ime_preedit(&mut dom, "", None).unwrap();
        rt.dispatch_ime_commit(&mut dom, "다").unwrap();

        // Cancelled composition: ㅁ -> cancel
        rt.dispatch_ime_preedit(&mut dom, "ㅁ", Some((0, "ㅁ".len())))
            .unwrap();
        rt.dispatch_ime_cancel(&mut dom).unwrap();

        let input_id = dom.get_element_by_id("ko-input").unwrap();
        assert_eq!(dom.input_value(input_id), "간다");
        assert!(dom.preedit.is_none());

        let state = rt
            .eval_string(&mut dom, "globalThis.__controlledState", "check_state.js")
            .unwrap();
        assert_eq!(state, "간다");

        let events = rt
            .eval_string(&mut dom, "globalThis.__events.join('|')", "check_events.js")
            .unwrap();
        assert_eq!(
            events,
            [
                "cs:true:",
                "cu:ㄱ",
                "in:ㄱ:insertCompositionText:true",
                "cu:가",
                "in:가:insertCompositionText:true",
                "cu:간",
                "in:간:insertCompositionText:true",
                "ce:간",
                "in:간:insertText:false",
                "cs:true:",
                "cu:ㄷ",
                "in:ㄷ:insertCompositionText:true",
                "cu:다",
                "in:다:insertCompositionText:true",
                "ce:다",
                "in:다:insertText:false",
                "cs:true:",
                "cu:ㅁ",
                "in:ㅁ:insertCompositionText:true",
                "ce:",
            ]
            .join("|")
        );
    }

    #[test]
    fn scroll_apis_work_from_v8_snapshot_with_fast_api_and_scroll_events() {
        let base = create_base_snapshot().expect("create base snapshot with scroll refs");
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.add_author_stylesheet(
            r#"
            body { margin: 0; }
            .scroller { width: 220px; height: 120px; overflow: auto; display: flex; flex-direction: column; }
            .tall { width: 400px; height: 500px; flex-shrink: 0; }
            "#,
        );
        let mut text = TextContext::new();
        let mut rt = V8Runtime::from_snapshot_owned(base, &mut dom, 800.0, 600.0, 1.0).unwrap();

        let summary = rt.with_layout_context(&mut style, &mut text, 800.0, 600.0, |rt| {
            rt.eval(
                &mut dom,
                r#"
                const box = document.createElement('div');
                box.id = 'scroller';
                box.className = 'scroller';
                const tall = document.createElement('div');
                tall.className = 'tall';
                box.appendChild(tall);
                document.body.appendChild(box);

                globalThis.__scrollEvents = [];
                box.addEventListener('scroll', () => {
                    globalThis.__scrollEvents.push(box.scrollLeft + ',' + box.scrollTop);
                });

                const cw = box.clientWidth;
                const ch = box.clientHeight;
                const sw = box.scrollWidth;
                const sh = box.scrollHeight;

                box.scrollTop = 100;
                box.scrollBy(50, 40);
                box.scrollTo({ left: 9999, top: 9999 }); // clamps to max scroll
                globalThis.__snapScrollSummary = [
                    cw, ch, sw, sh, box.scrollLeft, box.scrollTop, globalThis.__scrollEvents.join('|')
                ].join(';');
                "#,
                "scroll_snapshot_test.js",
            )?;
            let scroller_id = dom.get_element_by_id("scroller").unwrap();
            rt.dispatch_scroll(&mut dom, scroller_id, 20.0, 60.0)?;
            rt.eval_string(
                &mut dom,
                "globalThis.__snapScrollSummary + '||' + document.getElementById('scroller').scrollLeft + ',' + document.getElementById('scroller').scrollTop + '||' + globalThis.__scrollEvents.length",
                "scroll_verify.js",
            )
        }).unwrap();

        assert_eq!(
            summary,
            "220;120;400;500;180;380;0,100|50,140|180,380||20,60||4"
        );
    }

    fn run_native_os_integration_suite(use_snapshot: bool) {
        let mut dom = Dom::new();
        let mut rt = if use_snapshot {
            let blob = V8Runtime::create_snapshot("").expect("create base snapshot");
            V8Runtime::from_snapshot_owned(blob, &mut dom, 1024.0, 768.0, 2.0)
                .expect("boot from snapshot")
        } else {
            V8Runtime::new(&mut dom, 1024.0, 768.0, 2.0).expect("boot fresh runtime")
        };

        let host = Arc::new(MemoryNativeHostBridge::new());
        host.set_open_file_result(vec![
            "/Users/demo/notes.md".to_string(),
            "/Users/demo/photo.png".to_string(),
        ]);
        host.set_save_file_result(Some("/Users/demo/export.json".to_string()));
        rt.set_native_host(host.clone());

        // 1. matchMedia + prefers-color-scheme + viewport resize change events
        rt.eval(
            &mut dom,
            r#"
            globalThis.__mqlEvents = [];
            const darkMq = window.matchMedia('(prefers-color-scheme: dark)');
            const lightMq = window.matchMedia('(prefers-color-scheme: light)');
            const comboMq = window.matchMedia('screen and (min-width: 900px) and (prefers-color-scheme: dark)');

            darkMq.addEventListener('change', (e) => {
                globalThis.__mqlEvents.push('ev:' + (e instanceof MediaQueryListEvent) + ':' + e.matches + ':' + e.media);
            });
            darkMq.onchange = (e) => {
                globalThis.__mqlEvents.push('on:' + e.matches);
            };
            lightMq.addListener((e) => {
                globalThis.__mqlEvents.push('leg:' + e.matches);
            });
            comboMq.addEventListener('change', (e) => {
                globalThis.__mqlEvents.push('combo:' + e.matches);
            });

            globalThis.__mqlInitial = [darkMq.matches, lightMq.matches, comboMq.matches].join(',');
            "#,
            "mql_test.js",
        )
        .unwrap();
        assert_eq!(
            rt.eval_string(&mut dom, "globalThis.__mqlInitial", "mql_init.js")
                .unwrap(),
            "false,true,false"
        );

        rt.set_color_scheme(&mut dom, true).unwrap();
        assert_eq!(
            rt.eval_string(
                &mut dom,
                "window.__keelColorScheme + '|' + window.matchMedia('(prefers-color-scheme: dark)').matches + '|' + globalThis.__mqlEvents.join(';')",
                "mql_dark.js",
            )
            .unwrap(),
            "dark|true|ev:true:true:(prefers-color-scheme: dark);on:true;leg:false;combo:true"
        );

        // Shrink viewport below 900px: comboMq should flip from true -> false
        rt.notify_viewport_resize(&mut dom, 720.0, 600.0, 2.0)
            .unwrap();
        assert_eq!(
            rt.eval_string(&mut dom, "globalThis.__mqlEvents.slice(-1)[0]", "mql_resize.js")
                .unwrap(),
            "combo:false"
        );

        // Flip back to Light
        rt.set_color_scheme(&mut dom, false).unwrap();
        assert_eq!(
            rt.eval_string(
                &mut dom,
                "window.matchMedia('(prefers-color-scheme: light)').matches",
                "mql_light.js",
            )
            .unwrap(),
            "true"
        );

        // 2. navigator.clipboard + selection + Cmd+A/C/X/V + dispatch_clipboard_shortcut
        rt.eval(
            &mut dom,
            r#"
            globalThis.__clipAsync = '';
            navigator.clipboard.writeText('keel-clip').then(() => navigator.clipboard.readText()).then((t) => {
                globalThis.__clipAsync = t;
            });

            const inp = document.createElement('input');
            inp.id = 'editor';
            inp.value = 'Hello World';
            document.body.appendChild(inp);
            inp.focus();

            globalThis.__clipLog = [];
            inp.addEventListener('copy', (e) => {
                globalThis.__clipLog.push('copy:' + (e instanceof ClipboardEvent));
            });
            inp.addEventListener('cut', (e) => {
                globalThis.__clipLog.push('cut:' + (e instanceof ClipboardEvent));
            });
            inp.addEventListener('paste', (e) => {
                globalThis.__clipLog.push('paste:' + e.clipboardData.getData('text/plain'));
            });
            inp.addEventListener('input', (e) => {
                globalThis.__clipLog.push('input:' + e.inputType + ':' + inp.value);
            });
            "#,
            "clip_setup.js",
        )
        .unwrap();
        assert_eq!(
            rt.eval_string(&mut dom, "globalThis.__clipAsync", "clip_async.js")
                .unwrap(),
            "keel-clip"
        );
        assert_eq!(host.clipboard_text(), "keel-clip");

        // Select "World" (6..11) and Cmd+C
        rt.eval(
            &mut dom,
            "document.getElementById('editor').setSelectionRange(6, 11);",
            "sel_world.js",
        )
        .unwrap();
        rt.dispatch_keyboard(
            &mut dom,
            "keydown",
            &KeyEventInit {
                key: "c",
                code: "KeyC",
                meta: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(host.clipboard_text(), "World");

        // Cmd+A -> selects all (0..11), then Cmd+X cuts entire value
        rt.dispatch_keyboard(
            &mut dom,
            "keydown",
            &KeyEventInit {
                key: "a",
                code: "KeyA",
                meta: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            rt.eval_string(
                &mut dom,
                "const e = document.getElementById('editor'); e.selectionStart + ':' + e.selectionEnd",
                "check_sel.js",
            )
            .unwrap(),
            "0:11"
        );
        rt.dispatch_keyboard(
            &mut dom,
            "keydown",
            &KeyEventInit {
                key: "x",
                code: "KeyX",
                meta: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(host.clipboard_text(), "Hello World");
        let editor_id = dom.get_element_by_id("editor").unwrap();
        assert_eq!(dom.input_value(editor_id), "");

        // Paste via Cmd+V, then paste again via dispatch_clipboard_shortcut("paste")
        host.set_clipboard_text("Keel");
        rt.dispatch_keyboard(
            &mut dom,
            "keydown",
            &KeyEventInit {
                key: "v",
                code: "KeyV",
                meta: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dom.input_value(editor_id), "Keel");
        host.set_clipboard_text(" OS");
        rt.dispatch_clipboard_shortcut(&mut dom, "paste").unwrap();
        assert_eq!(dom.input_value(editor_id), "Keel OS");
        assert_eq!(
            rt.eval_string(&mut dom, "globalThis.__clipLog.join('|')", "clip_log.js")
                .unwrap(),
            "copy:true|cut:true|input:deleteByCut:|paste:Keel|input:insertFromPaste:Keel|paste: OS|input:insertFromPaste:Keel OS"
        );

        // 3. <input type="file"> click + __keelNative.openFileDialog/saveFileDialog
        rt.eval(
            &mut dom,
            r#"
            const fi = document.createElement('input');
            fi.id = 'picker';
            fi.type = 'file';
            fi.multiple = true;
            fi.accept = '.md,.png';
            document.body.appendChild(fi);

            globalThis.__fileEvents = [];
            fi.addEventListener('input', () => globalThis.__fileEvents.push('input'));
            fi.addEventListener('change', () => {
                const names = Array.from(fi.files).map((f) => f.name + '@' + f.path + ':' + f.type);
                globalThis.__fileEvents.push('change:' + fi.files.length + ':' + names.join(','));
            });

            globalThis.__nativeDialogs = '';
            Promise.all([
                window.__keelNative.openFileDialog({ title: 'Pick Docs', multiple: true, filters: [['Markdown', ['md']]] }),
                window.__keelNative.saveFileDialog({ title: 'Export', defaultName: 'out.json' }),
            ]).then(([opened, saved]) => {
                globalThis.__nativeDialogs = opened.join(',') + '||' + saved;
            });
            "#,
            "file_setup.js",
        )
        .unwrap();

        let picker_id = dom.get_element_by_id("picker").unwrap();
        rt.dispatch_click_sequence(&mut dom, picker_id, 10.0, 10.0, 0)
            .unwrap();

        assert_eq!(
            rt.eval_string(
                &mut dom,
                "globalThis.__fileEvents.join('|') + '||' + document.getElementById('picker').value",
                "file_verify.js",
            )
            .unwrap(),
            "input|change:2:notes.md@/Users/demo/notes.md:text/markdown,photo.png@/Users/demo/photo.png:image/png||C:\\fakepath\\notes.md"
        );
        assert_eq!(
            rt.eval_string(&mut dom, "globalThis.__nativeDialogs", "dialog_verify.js")
                .unwrap(),
            "/Users/demo/notes.md,/Users/demo/photo.png||/Users/demo/export.json"
        );
        let open_calls = host.open_file_calls();
        assert_eq!(open_calls.len(), 2);
        assert!(open_calls[0].multiple);
        assert_eq!(open_calls[0].title.as_deref(), Some("Pick Docs"));
        assert!(open_calls[1].multiple);
        assert_eq!(
            open_calls[1].filters,
            vec![("Allowed Files".to_string(), vec!["md".to_string(), "png".to_string()])]
        );
        let save_calls = host.save_file_calls();
        assert_eq!(save_calls.len(), 1);
        assert_eq!(save_calls[0].default_name.as_deref(), Some("out.json"));

        // 4. Drag & Drop (`dragenter` -> `dragover` -> `drop`) with `dataTransfer.files` bubbling
        rt.eval(
            &mut dom,
            r#"
            const zone = document.createElement('div');
            zone.id = 'drop-zone';
            const inner = document.createElement('span');
            inner.id = 'drop-inner';
            zone.appendChild(inner);
            document.body.appendChild(zone);

            globalThis.__dragLog = [];
            zone.addEventListener('dragenter', (e) => {
                globalThis.__dragLog.push('enter:' + (e instanceof DragEvent) + ':' + e.dataTransfer.types.join(','));
            });
            zone.addEventListener('dragover', (e) => {
                e.preventDefault();
                globalThis.__dragLog.push('over:' + e.clientX + ',' + e.clientY);
            });
            zone.addEventListener('drop', (e) => {
                e.preventDefault();
                const files = Array.from(e.dataTransfer.files).map((f) => f.name + '=' + f.path);
                globalThis.__dragLog.push('drop:' + e.target.id + ':' + files.join(','));
            });
            "#,
            "drag_setup.js",
        )
        .unwrap();

        let inner_id = dom.get_element_by_id("drop-inner").unwrap();
        let drag_paths = vec!["/tmp/report.pdf".to_string()];
        rt.dispatch_file_drag(&mut dom, DragEventKind::Enter, inner_id, &drag_paths, 40.0, 50.0)
            .unwrap();
        rt.dispatch_file_drag(&mut dom, DragEventKind::Over, inner_id, &drag_paths, 42.0, 52.0)
            .unwrap();
        rt.dispatch_file_drag(&mut dom, DragEventKind::Drop, inner_id, &drag_paths, 42.0, 52.0)
            .unwrap();
        assert_eq!(
            rt.eval_string(&mut dom, "globalThis.__dragLog.join('|')", "drag_verify.js")
                .unwrap(),
            "enter:true:Files|over:42,52|drop:drop-inner:report.pdf=/tmp/report.pdf"
        );

        // 5. Native Menu (`__keelNative.setMenu` + `dispatch_menu_action`)
        rt.eval(
            &mut dom,
            r#"
            globalThis.__menuEvents = [];
            window.addEventListener('keel:menu', (e) => {
                globalThis.__menuEvents.push(e.detail.id);
            });
            window.__keelNative.setMenu([
                {
                    id: 'file',
                    label: 'File',
                    submenu: [
                        { id: 'file.new', label: 'New', accelerator: 'CmdOrCtrl+N', enabled: true },
                        { id: 'file.save', label: 'Save', accelerator: 'CmdOrCtrl+S', enabled: false },
                    ],
                },
            ]);
            "#,
            "menu_setup.js",
        )
        .unwrap();

        let menus = host.menu_items();
        assert_eq!(menus.len(), 1);
        assert_eq!(menus[0].id, "file");
        assert_eq!(menus[0].submenu.len(), 2);
        assert_eq!(menus[0].submenu[0].accelerator.as_deref(), Some("CmdOrCtrl+N"));
        assert!(!menus[0].submenu[1].enabled);

        rt.dispatch_menu_action(&mut dom, "file.new").unwrap();
        // Also verify standard edit.selectAll + edit.copy menu actions work on focused input
        rt.eval(&mut dom, "document.getElementById('editor').focus();", "focus_ed.js")
            .unwrap();
        rt.dispatch_menu_action(&mut dom, "edit.selectAll").unwrap();
        rt.dispatch_menu_action(&mut dom, "edit.copy").unwrap();
        assert_eq!(host.clipboard_text(), "Keel OS");
        assert_eq!(
            rt.eval_string(&mut dom, "globalThis.__menuEvents.join(',')", "menu_verify.js")
                .unwrap(),
            "file.new,edit.selectAll,edit.copy"
        );

        // 6. Multi-Window (`window.open` + `WindowProxy` + `postMessage` + `notify_window_closed`)
        rt.eval(
            &mut dom,
            r#"
            globalThis.__winMsgs = [];
            window.addEventListener('message', (e) => {
                globalThis.__winMsgs.push((e instanceof MessageEvent) + ':' + e.sourceWindowId + ':' + e.data + ':' + (e.source === globalThis.__child));
            });

            const child = window.open('keel://localhost/inspector', 'inspector', 'width=480,height=320,left=100,top=80,popup=yes');
            globalThis.__child = child;
            child.focus();
            child.postMessage({ type: 'hello', v: 1 });

            const second = window.__keelNative.openWindow({
                url: 'keel://localhost/settings',
                name: 'settings',
                title: 'Settings',
                width: 640,
                height: 480,
                decorations: false,
            });
            globalThis.__second = second;
            second.close();
            "#,
            "window_setup.js",
        )
        .unwrap();

        let opened = host.opened_windows();
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[0].1.url, "keel://localhost/inspector");
        assert_eq!(opened[0].1.width, 480.0);
        assert_eq!(opened[0].1.height, 320.0);
        assert_eq!(opened[0].1.x, Some(100.0));
        assert_eq!(opened[0].1.y, Some(80.0));
        assert!(opened[0].1.is_popover);
        assert_eq!(opened[1].1.title, "Settings");
        assert!(!opened[1].1.decorations);

        let child_id = opened[0].0;
        let second_id = opened[1].0;
        assert_eq!(host.focused_windows(), vec![child_id]);
        assert_eq!(host.closed_windows(), vec![second_id]);
        assert_eq!(
            host.posted_messages(),
            vec![(child_id, "{\"type\":\"hello\",\"v\":1}".to_string())]
        );

        // Incoming message from child window + native window close notification
        rt.dispatch_window_message(&mut dom, child_id, "ack-from-child")
            .unwrap();
        assert_eq!(
            rt.eval_string(
                &mut dom,
                "globalThis.__winMsgs.join('|') + '||' + globalThis.__child.closed + ',' + globalThis.__second.closed",
                "win_msg_verify.js",
            )
            .unwrap(),
            format!("true:{child_id}:ack-from-child:true||false,true")
        );

        rt.notify_window_closed(&mut dom, child_id).unwrap();
        assert_eq!(
            rt.eval_string(&mut dom, "globalThis.__child.closed", "win_closed_verify.js")
                .unwrap(),
            "true"
        );
    }

    #[test]
    fn native_os_integration_apis_work_on_fresh_runtime() {
        run_native_os_integration_suite(false);
    }

    #[test]
    fn native_os_integration_apis_work_from_v8_snapshot() {
        run_native_os_integration_suite(true);
    }

    fn run_p0_dom_compat_suite(from_snapshot: bool) {
        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        let mut text = TextContext::new();
        let mut rt = if from_snapshot {
            let snap = V8Runtime::create_snapshot("").expect("create base snapshot");
            V8Runtime::from_snapshot_owned(snap, &mut dom, 800.0, 600.0, 1.0)
                .expect("from_snapshot_owned")
        } else {
            V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("V8Runtime::new")
        };

        let result = rt.with_layout_context(&mut style, &mut text, 800.0, 600.0, |rt| {
            rt.eval_string(
                &mut dom,
                r#"
                (function () {
                  function assert(cond, msg) {
                    if (!cond) throw new Error('ASSERT FAILED: ' + msg);
                  }

                  // ---- 2. document.cookie (axios v1.15 xsrfCookieName pattern) ----
                  assert(typeof document.cookie === 'string', 'document.cookie must be string');
                  assert(document.cookie === '', 'document.cookie default empty');
                  assert(document.cookie.match(/(^|;\s*)(XSRF-TOKEN)=([^;]*)/) === null, 'empty match null');
                  document.cookie = 'XSRF-TOKEN=tok123; path=/';
                  document.cookie = 'theme=dark; SameSite=Lax';
                  const m = document.cookie.match(/(^|;\s*)(XSRF-TOKEN)=([^;]*)/);
                  assert(m && m[3] === 'tok123', 'axios regex extracts XSRF-TOKEN');
                  assert(document.cookie === 'XSRF-TOKEN=tok123; theme=dark', 'cookie jar format');
                  document.cookie = 'XSRF-TOKEN=; max-age=0';
                  assert(document.cookie === 'theme=dark', 'max-age=0 deletes cookie');
                  document.cookie = 'theme=; expires=Thu, 01 Jan 1970 00:00:00 GMT';
                  assert(document.cookie === '', 'past expires deletes cookie');

                  // ---- 3. Element.prototype.attributes (NamedNodeMap: lucide & CKEditor & DOMPurify) ----
                  const icon = document.createElement('i');
                  icon.setAttribute('data-lucide', 'rocket');
                  icon.setAttribute('class', 'w-4 h-4');
                  assert(icon.attributes instanceof NamedNodeMap, 'attributes instanceof NamedNodeMap');
                  assert(icon.attributes === icon.attributes, 'attributes identity cached');
                  assert(icon.attributes.length === 2, 'attributes length 2');
                  const attrsArr = Array.from(icon.attributes);
                  assert(attrsArr.length === 2, 'Array.from(el.attributes) works');
                  assert(attrsArr.every((a) => a instanceof Attr && a.specified === true), 'Attr instances');
                  assert(icon.attributes.getNamedItem('data-lucide').value === 'rocket', 'getNamedItem');
                  assert(icon.attributes.item(0).name === attrsArr[0].name, 'item(0)');
                  assert(icon.attributes.item(99) === null, 'item out of range null');
                  const addedAttr = document.createAttribute('aria-hidden');
                  addedAttr.value = 'true';
                  icon.attributes.setNamedItem(addedAttr);
                  assert(icon.getAttribute('aria-hidden') === 'true', 'setNamedItem sets attr');
                  const removedAttr = icon.attributes.removeNamedItem('class');
                  assert(removedAttr.name === 'class' && removedAttr.value === 'w-4 h-4', 'removeNamedItem');
                  assert(!icon.hasAttribute('class') && icon.attributes.length === 2, 'live length after remove');
                  // Backwards attribute removal loop (DOMPurify pattern)
                  for (let i = icon.attributes.length - 1; i >= 0; i--) {
                    icon.removeAttribute(icon.attributes[i].name);
                  }
                  assert(icon.attributes.length === 0, 'backwards removal empties attributes');

                  // ---- 4. replaceChildren (Element, DocumentFragment, Document — @xterm/xterm v6) ----
                  const term = document.createElement('div');
                  const oldA = document.createElement('span');
                  const oldB = document.createElement('span');
                  oldA.textContent = 'A';
                  oldB.textContent = 'B';
                  term.append(oldA, oldB);
                  term.replaceChildren('hello ', oldB, '!');
                  assert(term.childNodes.length === 3, 'Element.replaceChildren count');
                  assert(term.textContent === 'hello B!', 'Element.replaceChildren content');
                  term.replaceChildren();
                  assert(term.childNodes.length === 0, 'Element.replaceChildren() empties');

                  const frag = document.createDocumentFragment();
                  frag.append(document.createElement('p'), 'old');
                  const fSpan = document.createElement('span');
                  fSpan.textContent = 'new';
                  frag.replaceChildren('prefix-', fSpan);
                  assert(frag.childNodes.length === 2 && frag.textContent === 'prefix-new', 'DocumentFragment.replaceChildren');

                  const replDoc = document.implementation.createHTMLDocument('Old');
                  const customHtml = replDoc.createElement('html');
                  const customBody = replDoc.createElement('body');
                  customBody.textContent = 'replaced-body';
                  customHtml.appendChild(customBody);
                  replDoc.replaceChildren(customHtml);
                  assert(replDoc.documentElement === customHtml && replDoc.body === customBody, 'Document.replaceChildren');

                  // ---- 5. HTMLStyleElement.prototype.sheet (FullCalendar injectStyles + Stylo sync) ----
                  const targetBox = document.createElement('div');
                  targetBox.className = 'fc-target';
                  document.body.appendChild(targetBox);

                  const styleEl = document.createElement('style');
                  document.head.appendChild(styleEl);
                  assert(styleEl.sheet instanceof CSSStyleSheet, 'style.sheet instanceof CSSStyleSheet');
                  assert(styleEl.sheet.cssRules.length === 0, 'initial cssRules empty');
                  assert(styleEl.sheet.rules === styleEl.sheet.cssRules, 'sheet.rules alias');
                  const idx0 = styleEl.sheet.insertRule('.fc-target { color: rgb(12, 34, 56); }', styleEl.sheet.cssRules.length);
                  assert(idx0 === 0 && styleEl.sheet.cssRules.length === 1, 'insertRule appended');
                  assert(styleEl.textContent.includes('rgb(12, 34, 56)'), 'style.textContent synced');
                  const resolvedColor = getComputedStyle(targetBox).color;
                  assert(resolvedColor === 'rgb(12, 34, 56)', 'Stylo resolved insertRule color: got ' + resolvedColor);

                  styleEl.sheet.insertRule('.fc-other { width: 100px; }', 0);
                  assert(styleEl.sheet.cssRules.length === 2, 'insertRule at 0');
                  assert(styleEl.sheet.cssRules[0].selectorText === '.fc-other', 'selectorText order');
                  styleEl.sheet.deleteRule(0);
                  assert(styleEl.sheet.cssRules.length === 1 && !styleEl.textContent.includes('.fc-other'), 'deleteRule synced');

                  // Direct textContent edit syncs back into sheet.cssRules
                  styleEl.textContent = '.a { margin: 1px; } @media screen { .b { padding: 2px; } }';
                  assert(styleEl.sheet.cssRules.length === 2, 'textContent -> sheet.cssRules sync');
                  assert(document.styleSheets.includes(styleEl.sheet), 'document.styleSheets includes style.sheet');

                  // ---- 6. HTMLMediaElement.prototype.canPlayType (PixiJS 8 Assets.load) ----
                  const video = document.createElement('video');
                  const audio = document.createElement('audio');
                  assert(video instanceof HTMLVideoElement && video instanceof HTMLMediaElement, 'video prototype chain');
                  assert(audio instanceof HTMLAudioElement && audio instanceof HTMLMediaElement, 'audio prototype chain');
                  assert(video.canPlayType('video/mp4') === '', 'video.canPlayType returns empty string');
                  assert(video.canPlayType('video/webm; codecs="vp9"') === '', 'video.canPlayType webm');
                  assert(audio.canPlayType('audio/mpeg') === '', 'audio.canPlayType returns empty string');

                  // ---- 7. Security & Rich Text P0: createHTMLDocument + live childNodes + DOMParser + NodeIterator ----
                  assert(
                    document.implementation &&
                    typeof document.implementation.createHTMLDocument === 'function' &&
                    typeof document.createNodeIterator === 'function' &&
                    typeof document.createDocumentFragment === 'function' &&
                    typeof document.importNode === 'function' &&
                    typeof document.adoptNode === 'function',
                    'DOMPurify & CKEditor feature checks pass',
                  );

                  // CKEditor 5 live childNodes drain loop (must terminate!)
                  const parsed = new DOMParser().parseFromString('<p>One</p><p>Two</p><p>Three</p>', 'text/html');
                  assert(parsed instanceof Document, 'DOMParser returns real Document');
                  assert(typeof parsed.createDocumentFragment === 'function', 'DOMParser doc has createDocumentFragment');
                  const ckFrag = parsed.createDocumentFragment();
                  const bodyNodes = parsed.body.childNodes;
                  assert(bodyNodes instanceof NodeList, 'childNodes instanceof NodeList');
                  assert(bodyNodes === parsed.body.childNodes, 'childNodes identity cached');
                  assert(bodyNodes.length === 3, 'initial live childNodes length');
                  assert(bodyNodes.item(1).textContent === 'Two', 'childNodes.item(1)');
                  const iterSeen = [];
                  bodyNodes.forEach((n) => iterSeen.push(n.textContent));
                  assert(iterSeen.join(',') === 'One,Two,Three', 'childNodes.forEach');
                  assert(Array.from(bodyNodes.keys()).join(',') === '0,1,2', 'childNodes.keys()');
                  assert(Array.from(bodyNodes.values()).map((n) => n.textContent).join(',') === 'One,Two,Three', 'childNodes.values()');
                  assert(Array.from(bodyNodes.entries()).map(([i, n]) => i + ':' + n.textContent).join(',') === '0:One,1:Two,2:Three', 'childNodes.entries()');

                  let guard = 0;
                  while (bodyNodes.length > 0) {
                    ckFrag.appendChild(bodyNodes[0]);
                    if (++guard > 20) throw new Error('INFINITE LOOP in CKEditor childNodes drain!');
                  }
                  assert(bodyNodes.length === 0 && ckFrag.childNodes.length === 3, 'CKEditor drain loop terminated cleanly');

                  // Also verify `while (el.childNodes.length) el.removeChild(el.childNodes[0])`
                  const rmBox = document.createElement('div');
                  rmBox.innerHTML = '<span>1</span><span>2</span><span>3</span>';
                  let rmGuard = 0;
                  while (rmBox.childNodes.length) {
                    rmBox.removeChild(rmBox.childNodes[0]);
                    if (++rmGuard > 20) throw new Error('INFINITE LOOP in removeChild loop!');
                  }
                  assert(rmBox.childNodes.length === 0, 'removeChild live loop terminated cleanly');

                  // DOMPurify v3.4.2 end-to-end sanitization pattern (createHTMLDocument + NodeIterator + live removal + importNode)
                  const inertDoc = document.implementation.createHTMLDocument('Purify');
                  assert(inertDoc instanceof Document && inertDoc instanceof HTMLDocument, 'createHTMLDocument instanceof Document');
                  assert(inertDoc.title === 'Purify', 'createHTMLDocument title');
                  assert(inertDoc.cookie === '', 'inertDoc cookie empty');
                  assert(inertDoc.defaultView === null, 'inertDoc defaultView null');
                  assert(!inertDoc.body.isConnected, 'inertDoc not connected to main document');

                  inertDoc.body.innerHTML = '<div onclick="xss()"><p>Safe</p><script>alert(1)</script><a href="javascript:evil()" title="ok">Link</a></div>';
                  const ni = inertDoc.createNodeIterator(
                    inertDoc.body,
                    NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT | NodeFilter.SHOW_COMMENT,
                    null,
                  );
                  let cur;
                  while ((cur = ni.nextNode())) {
                    if (cur.nodeType === 1) {
                      if (cur.localName === 'script') {
                        cur.parentNode.removeChild(cur);
                        continue;
                      }
                      for (let i = cur.attributes.length - 1; i >= 0; i--) {
                        const a = cur.attributes[i];
                        if (a.name.startsWith('on') || (a.name === 'href' && a.value.trim().toLowerCase().startsWith('javascript:'))) {
                          cur.removeAttribute(a.name);
                        }
                      }
                    }
                  }
                  assert(inertDoc.body.querySelector('script') === null, 'DOMPurify stripped <script>');
                  const cleanDiv = inertDoc.body.firstElementChild;
                  assert(!cleanDiv.hasAttribute('onclick'), 'DOMPurify stripped onclick');
                  const cleanLink = inertDoc.body.querySelector('a');
                  assert(cleanLink && !cleanLink.hasAttribute('href') && cleanLink.getAttribute('title') === 'ok', 'DOMPurify continued past removed <script> and sanitized <a>');

                  // importNode & adoptNode transfer ownerDocument cleanly
                  const imported = document.importNode(cleanDiv, true);
                  assert(imported.ownerDocument === document && imported.firstElementChild.ownerDocument === document, 'importNode updates ownerDocument');
                  assert(imported.textContent === 'SafeLink', 'imported sanitized content preserved');

                  const toAdopt = inertDoc.createElement('section');
                  toAdopt.appendChild(inertDoc.createTextNode('adopted'));
                  inertDoc.body.appendChild(toAdopt);
                  const adopted = document.adoptNode(toAdopt);
                  assert(adopted === toAdopt && adopted.parentNode === null && adopted.ownerDocument === document, 'adoptNode detaches and updates ownerDocument');

                  // TreeWalker works on createHTMLDocument too
                  const tw = inertDoc.createTreeWalker(inertDoc.body, NodeFilter.SHOW_ELEMENT);
                  assert(tw.nextNode() === cleanDiv, 'createTreeWalker on inertDoc works');

                  return 'ALL_P0_OK';
                })()
                "#,
                "p0-dom-compat.js",
            )
            .expect("eval p0 dom compat suite")
        });

        assert_eq!(result, "ALL_P0_OK");
    }

    #[test]
    fn p0_dom_compat_fresh_and_snapshot() {
        run_p0_dom_compat_suite(false);
        run_p0_dom_compat_suite(true);
    }
}
