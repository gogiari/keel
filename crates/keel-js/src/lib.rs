use keel_dom::{Dom, NodeId};
use keel_layout::{TextContext, layout_document};
use keel_style::StyleEngine;
use std::cell::Cell;
use std::sync::Once;
use std::time::Instant;

pub const DOM_PRELUDE_JS: &str = include_str!("../../../packages/runtime-js/src/dom-prelude.js");

static V8_INIT: Once = Once::new();

pub fn init_v8_once() {
    V8_INIT.call_once(|| {
        let platform = v8::new_default_platform(0, false).make_shared();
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

struct HostSlot {
    dom: Cell<*mut Dom>,
    style: Cell<*mut StyleEngine>,
    text: Cell<*mut TextContext>,
    viewport_w: Cell<f32>,
    viewport_h: Cell<f32>,
    last_layout_gen: Cell<u64>,
    start: Instant,
    logs: std::cell::RefCell<Vec<(i32, String)>>,
}

impl HostSlot {
    fn new(width: f32, height: f32) -> Self {
        Self {
            dom: Cell::new(std::ptr::null_mut()),
            style: Cell::new(std::ptr::null_mut()),
            text: Cell::new(std::ptr::null_mut()),
            viewport_w: Cell::new(width),
            viewport_h: Cell::new(height),
            last_layout_gen: Cell::new(0),
            start: Instant::now(),
            logs: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn with_dom<R>(&self, f: impl FnOnce(&mut Dom) -> R) -> R {
        let ptr = self.dom.get();
        assert!(!ptr.is_null(), "keel host DOM pointer not bound");
        // SAFETY: `V8Runtime::with_bound_dom` binds a live `&mut Dom` exclusively for the
        // duration of synchronous V8 execution on the same thread and clears it on exit.
        unsafe { f(&mut *ptr) }
    }

    /// Synchronously resolves Stylo styles and Taffy+Parley layout when JS queries
    /// layout-dependent values (`getBoundingClientRect`, `getComputedStyle`) after DOM mutations.
    fn ensure_layout_fresh(&self) {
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

pub struct V8Runtime {
    isolate: v8::OwnedIsolate,
    context: v8::Global<v8::Context>,
}

impl V8Runtime {
    pub fn new(dom: &mut Dom, width: f32, height: f32, dpr: f32) -> Result<Self, String> {
        init_v8_once();
        let mut isolate = v8::Isolate::new(v8::CreateParams::default());
        isolate.set_slot(HostSlot::new(width, height));

        let context = {
            v8::scope!(let handle_scope, &mut isolate);
            let ctx = v8::Context::new(handle_scope, Default::default());
            let scope = &mut v8::ContextScope::new(handle_scope, ctx);
            install_host_bindings(scope, dom, width, height, dpr);
            v8::Global::new(scope, ctx)
        };

        let mut rt = Self { isolate, context };
        rt.eval(dom, DOM_PRELUDE_JS, "keel://dom-prelude.js")?;
        Ok(rt)
    }

    /// Creates a reusable V8 Startup Snapshot pre-evaluating arbitrary JS (e.g., vendor/React).
    pub fn create_snapshot(script: &str) -> Result<Vec<u8>, String> {
        init_v8_once();
        let mut creator = v8::Isolate::snapshot_creator(None, None);
        {
            v8::scope!(let handle_scope, &mut creator);
            let ctx = v8::Context::new(handle_scope, Default::default());
            let scope = &mut v8::ContextScope::new(handle_scope, ctx);
            eval_in_scope(scope, script, "keel://snapshot.js")?;
            scope.set_default_context(ctx);
        }
        let blob = creator
            .create_blob(v8::FunctionCodeHandling::Keep)
            .ok_or_else(|| "Failed to create V8 startup snapshot".to_string())?;
        Ok(blob.to_vec())
    }

    pub fn from_snapshot(
        snapshot: &'static [u8],
        dom: &mut Dom,
        width: f32,
        height: f32,
        dpr: f32,
    ) -> Result<Self, String> {
        init_v8_once();
        let params = v8::CreateParams::default().snapshot_blob(snapshot.into());
        let mut isolate = v8::Isolate::new(params);
        isolate.set_slot(HostSlot::new(width, height));
        let context = {
            v8::scope!(let handle_scope, &mut isolate);
            let ctx = v8::Context::new(handle_scope, Default::default());
            let scope = &mut v8::ContextScope::new(handle_scope, ctx);
            install_host_bindings(scope, dom, width, height, dpr);
            v8::Global::new(scope, ctx)
        };
        let mut rt = Self { isolate, context };
        rt.eval(dom, DOM_PRELUDE_JS, "keel://dom-prelude.js")?;
        Ok(rt)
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

    fn with_bound_dom<R>(
        &mut self,
        dom: &mut Dom,
        f: impl FnOnce(&mut v8::PinScope<'_, '_>) -> R,
    ) -> R {
        if let Some(slot) = self.isolate.get_slot::<HostSlot>() {
            slot.dom.set(dom as *mut Dom);
        }
        let result = {
            v8::scope!(let handle_scope, &mut self.isolate);
            let ctx = v8::Local::new(handle_scope, &self.context);
            let scope = &mut v8::ContextScope::new(handle_scope, ctx);
            let res = f(scope);
            scope.perform_microtask_checkpoint();
            res
        };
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

fn eval_in_scope(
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

fn format_tc_error(tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>) -> String {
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

fn set_fn(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<v8::Object>,
    name: &str,
    cb: impl v8::MapFnTo<v8::FunctionCallback>,
) {
    let key = v8::String::new(scope, name).unwrap();
    let func = v8::Function::new(scope, cb).unwrap();
    obj.set(scope, key.into(), func.into());
}

fn set_num(scope: &mut v8::PinScope<'_, '_>, obj: v8::Local<v8::Object>, name: &str, val: f64) {
    let key = v8::String::new(scope, name).unwrap();
    let num = v8::Number::new(scope, val);
    obj.set(scope, key.into(), num.into());
}

fn install_host_bindings(
    scope: &mut v8::PinScope<'_, '_>,
    dom: &Dom,
    width: f32,
    height: f32,
    dpr: f32,
) {
    let host = v8::Object::new(scope);
    set_num(scope, host, "docId", dom.doc_id as f64);
    set_num(scope, host, "htmlId", dom.html_id as f64);
    set_num(scope, host, "headId", dom.head_id as f64);
    set_num(scope, host, "bodyId", dom.body_id as f64);
    set_num(scope, host, "viewportWidth", width as f64);
    set_num(scope, host, "viewportHeight", height as f64);
    set_num(scope, host, "dpr", dpr as f64);

    set_fn(scope, host, "createElement", cb_create_element);
    set_fn(scope, host, "createText", cb_create_text);
    set_fn(scope, host, "createComment", cb_create_comment);
    set_fn(scope, host, "insertBefore", cb_insert_before);
    set_fn(scope, host, "removeChild", cb_remove_child);
    set_fn(scope, host, "setAttribute", cb_set_attribute);
    set_fn(scope, host, "removeAttribute", cb_remove_attribute);
    set_fn(scope, host, "setText", cb_set_text);
    set_fn(scope, host, "setInputValue", cb_set_input_value);
    set_fn(scope, host, "getElementById", cb_get_element_by_id);
    set_fn(scope, host, "getRectX", cb_get_rect_x);
    set_fn(scope, host, "getRectY", cb_get_rect_y);
    set_fn(scope, host, "getRectW", cb_get_rect_w);
    set_fn(scope, host, "getRectH", cb_get_rect_h);
    set_fn(scope, host, "getComputedStyle", cb_get_computed_style);
    set_fn(scope, host, "setFocus", cb_set_focus);
    set_fn(scope, host, "getActiveElement", cb_get_active_element);
    set_fn(scope, host, "isFocusable", cb_is_focusable);
    set_fn(scope, host, "nextTabTarget", cb_next_tab_target);
    set_fn(
        scope,
        host,
        "compareDocumentPosition",
        cb_compare_document_position,
    );
    set_fn(scope, host, "nowMs", cb_now_ms);
    set_fn(scope, host, "log", cb_log);

    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, "__keel").unwrap();
    global.set(scope, key.into(), host.into());
}

fn cb_create_element(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let tag = args.get(0).to_rust_string_lossy(scope);
    let id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.create_element(&tag));
    rv.set(v8::Number::new(scope, id as f64).into());
}

fn cb_create_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let text = args.get(0).to_rust_string_lossy(scope);
    let id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.create_text(&text));
    rv.set(v8::Number::new(scope, id as f64).into());
}

fn cb_create_comment(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let text = args.get(0).to_rust_string_lossy(scope);
    let id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.create_comment(&text));
    rv.set(v8::Number::new(scope, id as f64).into());
}

fn cb_insert_before(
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
    scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| {
            dom.insert_before(parent, child, reference);
        });
}

fn cb_remove_child(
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

fn cb_set_attribute(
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

fn cb_remove_attribute(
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

fn cb_set_text(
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

fn cb_set_input_value(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let val = args.get(1).to_rust_string_lossy(scope);
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        if let Some(el) = dom.node_mut(id).and_then(|n| n.as_element_mut()) {
            el.input_value = val;
            dom.mark_dirty_up(id);
            dom.bump();
        }
    });
}

fn cb_get_element_by_id(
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
    rv.set(v8::Integer::new(scope, val).into());
}

fn cb_get_rect_x(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.get_bounding_client_rect(id).x);
    rv.set(v8::Number::new(scope, v as f64).into());
}

fn cb_get_rect_y(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.get_bounding_client_rect(id).y);
    rv.set(v8::Number::new(scope, v as f64).into());
}

fn cb_get_rect_w(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.get_bounding_client_rect(id).width);
    rv.set(v8::Number::new(scope, v as f64).into());
}

fn cb_get_rect_h(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let v = slot.with_dom(|dom| dom.get_bounding_client_rect(id).height);
    rv.set(v8::Number::new(scope, v as f64).into());
}

fn cb_get_computed_style(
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

fn cb_set_focus(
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

fn cb_get_active_element(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let active = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.active_element);
    let val = active.map(|id| id as i32).unwrap_or(-1);
    rv.set(v8::Integer::new(scope, val).into());
}

fn cb_is_focusable(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let ok = slot.with_dom(|dom| dom.is_focusable(id));
    rv.set(v8::Boolean::new(scope, ok).into());
}

fn cb_next_tab_target(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let reverse = args.get(0).boolean_value(scope);
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.ensure_layout_fresh();
    let next = slot.with_dom(|dom| dom.next_tab_target(reverse));
    let val = next.map(|id| id as i32).unwrap_or(-1);
    rv.set(v8::Integer::new(scope, val).into());
}

fn cb_compare_document_position(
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
    rv.set(v8::Integer::new_from_unsigned(scope, mask as u32).into());
}

fn cb_now_ms(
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
    rv.set(v8::Number::new(scope, ms).into());
}

fn cb_log(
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
}
