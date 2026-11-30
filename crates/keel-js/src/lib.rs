use keel_dom::{Dom, NodeId};
use std::cell::Cell;
use std::sync::Once;
use std::time::Instant;
use style_dom::ElementState;

pub const DOM_PRELUDE_JS: &str = include_str!("../../../packages/runtime-js/src/dom-prelude.js");

static V8_INIT: Once = Once::new();

pub fn init_v8_once() {
    V8_INIT.call_once(|| {
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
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
    fn tick(&mut self, dom: &mut Dom) -> Result<(), String>;
    fn take_logs(&mut self) -> Vec<(i32, String)>;
}

struct HostSlot {
    dom: Cell<*mut Dom>,
    start: Instant,
    focused: Cell<Option<NodeId>>,
    logs: std::cell::RefCell<Vec<(i32, String)>>,
}

impl HostSlot {
    fn with_dom<R>(&self, f: impl FnOnce(&mut Dom) -> R) -> R {
        let ptr = self.dom.get();
        assert!(!ptr.is_null(), "keel host DOM pointer not bound");
        // SAFETY: `V8Runtime::with_bound_dom` binds a live `&mut Dom` exclusively for the
        // duration of synchronous V8 execution on the same thread and clears it on exit.
        unsafe { f(&mut *ptr) }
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
        isolate.set_slot(HostSlot {
            dom: Cell::new(std::ptr::null_mut()),
            start: Instant::now(),
            focused: Cell::new(None),
            logs: std::cell::RefCell::new(Vec::new()),
        });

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
        isolate.set_slot(HostSlot {
            dom: Cell::new(std::ptr::null_mut()),
            start: Instant::now(),
            focused: Cell::new(None),
            logs: std::cell::RefCell::new(Vec::new()),
        });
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
        if let Some(msg) = tc.message() {
            let line = msg.get_line_number(tc).unwrap_or(0);
            let text = exc.to_rust_string_lossy(tc);
            return format!("JS error (line {line}): {text}");
        }
        return format!("JS error: {}", exc.to_rust_string_lossy(tc));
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
    set_fn(scope, host, "getElementById", cb_get_element_by_id);
    set_fn(scope, host, "getRectX", cb_get_rect_x);
    set_fn(scope, host, "getRectY", cb_get_rect_y);
    set_fn(scope, host, "getRectW", cb_get_rect_w);
    set_fn(scope, host, "getRectH", cb_get_rect_h);
    set_fn(scope, host, "setFocus", cb_set_focus);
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
    let v = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.get_bounding_client_rect(id).x);
    rv.set(v8::Number::new(scope, v as f64).into());
}

fn cb_get_rect_y(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let v = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.get_bounding_client_rect(id).y);
    rv.set(v8::Number::new(scope, v as f64).into());
}

fn cb_get_rect_w(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let v = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.get_bounding_client_rect(id).width);
    rv.set(v8::Number::new(scope, v as f64).into());
}

fn cb_get_rect_h(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0) as usize;
    let v = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.get_bounding_client_rect(id).height);
    rv.set(v8::Number::new(scope, v as f64).into());
}

fn cb_set_focus(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).int32_value(scope).unwrap_or(-1);
    let slot = scope.get_slot::<HostSlot>().unwrap();
    let prev = slot.focused.get();
    let next = if id >= 0 { Some(id as usize) } else { None };
    slot.focused.set(next);
    slot.with_dom(|dom| {
        if let Some(p) = prev {
            dom.set_element_state(p, ElementState::FOCUS | ElementState::FOCUSRING, false);
        }
        if let Some(n) = next {
            dom.set_element_state(n, ElementState::FOCUS | ElementState::FOCUSRING, true);
        }
    });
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
}
