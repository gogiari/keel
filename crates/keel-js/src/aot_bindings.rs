use crate::HostSlot;
use crate::fast_api::{SyncCFunctionInfo, SyncOverloads};
use keel_dom::{AotTemplate, TemplateNode};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use v8::fast_api::{
    CFunction, CFunctionInfo, FastApiCallbackOptions, FastApiOneByteString, Int64Representation,
    Type,
};
use v8::{ExternalReference, MapFnTo};

pub const OP_OPEN_EL: u32 = 1;
pub const OP_CLOSE_EL: u32 = 2;
pub const OP_TEXT: u32 = 3;
pub const OP_COMMENT: u32 = 4;

static AOT_FAST_API_CALL_COUNT: AtomicU64 = AtomicU64::new(0);

/// Cumulative count of V8 Fast API calls executed through `globalThis.__keelAot`.
pub fn aot_fast_api_call_count() -> u64 {
    AOT_FAST_API_CALL_COUNT.load(Ordering::Relaxed)
}

#[inline(always)]
fn aot_host_slot<'a>(options: &'a FastApiCallbackOptions<'a>) -> &'a HostSlot {
    AOT_FAST_API_CALL_COUNT.fetch_add(1, Ordering::Relaxed);
    // SAFETY: V8 passes a valid pointer to the currently executing isolate.
    unsafe { options.isolate_unchecked() }
        .get_slot::<HostSlot>()
        .expect("keel HostSlot not installed on isolate")
}

#[inline]
fn with_one_byte_str<R>(s: *const FastApiOneByteString, f: impl FnOnce(&str) -> R) -> R {
    let bytes = unsafe { (&*s).as_bytes() };
    if bytes.is_ascii() {
        // SAFETY: Every byte is 0x00..=0x7F, which is valid UTF-8.
        let ascii = unsafe { std::str::from_utf8_unchecked(bytes) };
        f(ascii)
    } else {
        let widened: String = bytes.iter().map(|&b| char::from(b)).collect();
        f(&widened)
    }
}

// ============================================================================
// V8 Fast API callbacks for `globalThis.__keelAot`
// ============================================================================

pub(crate) extern "C" fn fast_aot_instantiate(
    _recv: v8::Local<v8::Object>,
    template_id: u32,
    parent_node_id: u32,
    options: &FastApiCallbackOptions,
) -> u32 {
    aot_host_slot(options).with_dom(|dom| {
        dom.instantiate_template(template_id, parent_node_id as usize)
            .unwrap_or(u32::MAX)
    })
}

pub(crate) static INFO_AOT_INSTANTIATE: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Uint32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_AOT_INSTANTIATE: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_aot_instantiate as *const c_void,
    &INFO_AOT_INSTANTIATE.0,
)]);

pub(crate) extern "C" fn fast_aot_dispose(
    _recv: v8::Local<v8::Object>,
    instance_id: u32,
    options: &FastApiCallbackOptions,
) {
    aot_host_slot(options).with_dom(|dom| {
        dom.dispose_template_instance(instance_id);
    });
}

pub(crate) static INFO_AOT_DISPOSE: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_AOT_DISPOSE: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_aot_dispose as *const c_void,
    &INFO_AOT_DISPOSE.0,
)]);

pub(crate) extern "C" fn fast_aot_patch_text(
    _recv: v8::Local<v8::Object>,
    instance_id: u32,
    slot_idx: u32,
    text: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) -> bool {
    with_one_byte_str(text, |text_str| {
        aot_host_slot(options)
            .with_dom(|dom| dom.patch_slot_text(instance_id, slot_idx, text_str))
    })
}

pub(crate) static INFO_AOT_PATCH_TEXT: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Bool.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::Uint32.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_AOT_PATCH_TEXT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_aot_patch_text as *const c_void,
    &INFO_AOT_PATCH_TEXT.0,
)]);

pub(crate) extern "C" fn fast_aot_patch_attr(
    _recv: v8::Local<v8::Object>,
    instance_id: u32,
    slot_idx: u32,
    name: *const FastApiOneByteString,
    value: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) -> bool {
    with_one_byte_str(name, |name_str| {
        with_one_byte_str(value, |val_str| {
            aot_host_slot(options)
                .with_dom(|dom| dom.patch_slot_attr(instance_id, slot_idx, name_str, val_str))
        })
    })
}

pub(crate) static INFO_AOT_PATCH_ATTR: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Bool.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::Uint32.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_AOT_PATCH_ATTR: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_aot_patch_attr as *const c_void,
    &INFO_AOT_PATCH_ATTR.0,
)]);

pub(crate) extern "C" fn fast_aot_patch_class(
    _recv: v8::Local<v8::Object>,
    instance_id: u32,
    slot_idx: u32,
    class_name: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) -> bool {
    with_one_byte_str(class_name, |cls_str| {
        aot_host_slot(options)
            .with_dom(|dom| dom.patch_slot_class(instance_id, slot_idx, cls_str))
    })
}

pub(crate) static INFO_AOT_PATCH_CLASS: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Bool.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::Uint32.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_AOT_PATCH_CLASS: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_aot_patch_class as *const c_void,
    &INFO_AOT_PATCH_CLASS.0,
)]);

pub(crate) extern "C" fn fast_aot_patch_style_id(
    _recv: v8::Local<v8::Object>,
    instance_id: u32,
    slot_idx: u32,
    style_id: u32,
    options: &FastApiCallbackOptions,
) -> bool {
    aot_host_slot(options)
        .with_dom(|dom| dom.patch_slot_style_id(instance_id, slot_idx, style_id))
}

pub(crate) static INFO_AOT_PATCH_STYLE_ID: SyncCFunctionInfo =
    SyncCFunctionInfo(CFunctionInfo::new(
        Type::Bool.as_info(),
        &[
            Type::V8Value.as_info(),
            Type::Uint32.as_info(),
            Type::Uint32.as_info(),
            Type::Uint32.as_info(),
            Type::CallbackOptions.as_info(),
        ],
        Int64Representation::Number,
    ));
pub(crate) static OVERLOADS_AOT_PATCH_STYLE_ID: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_aot_patch_style_id as *const c_void,
    &INFO_AOT_PATCH_STYLE_ID.0,
)]);

pub(crate) extern "C" fn fast_aot_slot_node_id(
    _recv: v8::Local<v8::Object>,
    instance_id: u32,
    slot_idx: u32,
    options: &FastApiCallbackOptions,
) -> u32 {
    aot_host_slot(options).with_dom(|dom| {
        dom.slot_node_id(instance_id, slot_idx)
            .map(|id| id as u32)
            .unwrap_or(u32::MAX)
    })
}

pub(crate) static INFO_AOT_SLOT_NODE_ID: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Uint32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_AOT_SLOT_NODE_ID: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_aot_slot_node_id as *const c_void,
    &INFO_AOT_SLOT_NODE_ID.0,
)]);

pub(crate) extern "C" fn fast_aot_precompile_style(
    _recv: v8::Local<v8::Object>,
    tag: *const FastApiOneByteString,
    class_name: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) -> u32 {
    with_one_byte_str(tag, |tag_str| {
        with_one_byte_str(class_name, |cls_str| {
            aot_host_slot(options).with_dom(|dom| dom.register_aot_style(tag_str, cls_str))
        })
    })
}

pub(crate) static INFO_AOT_PRECOMPILE_STYLE: SyncCFunctionInfo =
    SyncCFunctionInfo(CFunctionInfo::new(
        Type::Uint32.as_info(),
        &[
            Type::V8Value.as_info(),
            Type::SeqOneByteString.as_info(),
            Type::SeqOneByteString.as_info(),
            Type::CallbackOptions.as_info(),
        ],
        Int64Representation::Number,
    ));
pub(crate) static OVERLOADS_AOT_PRECOMPILE_STYLE: SyncOverloads<1> =
    SyncOverloads([CFunction::new(
        fast_aot_precompile_style as *const c_void,
        &INFO_AOT_PRECOMPILE_STYLE.0,
    )]);

// ============================================================================
// Slow FunctionCallback implementations (fallbacks & flat opcode array parser)
// ============================================================================

fn parse_template_ops(
    scope: &mut v8::PinScope<'_, '_>,
    arr: v8::Local<v8::Array>,
) -> Result<AotTemplate, String> {
    let len = arr.length();
    if len == 0 {
        return Err("registerTemplate: empty ops array".to_string());
    }
    let mut stack: Vec<TemplateNode> = Vec::new();
    let mut root: Option<TemplateNode> = None;
    let mut i = 0u32;

    while i < len {
        let op = arr
            .get_index(scope, i)
            .and_then(|v| v.uint32_value(scope))
            .ok_or_else(|| format!("registerTemplate: invalid opcode at index {i}"))?;
        match op {
            OP_OPEN_EL => {
                if i + 6 > len {
                    return Err(format!("registerTemplate: truncated OP_OPEN_EL at index {i}"));
                }
                let tag = arr
                    .get_index(scope, i + 1)
                    .map(|v| v.to_rust_string_lossy(scope))
                    .ok_or_else(|| format!("registerTemplate: missing tag at index {}", i + 1))?;
                let is_svg = arr
                    .get_index(scope, i + 2)
                    .map(|v| v.boolean_value(scope))
                    .unwrap_or(false);
                let slot_raw = arr
                    .get_index(scope, i + 3)
                    .and_then(|v| v.int32_value(scope))
                    .unwrap_or(-1);
                let style_raw = arr
                    .get_index(scope, i + 4)
                    .and_then(|v| v.int32_value(scope))
                    .unwrap_or(-1);
                let attr_count = arr
                    .get_index(scope, i + 5)
                    .and_then(|v| v.uint32_value(scope))
                    .unwrap_or(0);
                i += 6;

                let needed = attr_count.saturating_mul(2);
                if i + needed > len {
                    return Err(format!(
                        "registerTemplate: truncated attributes for <{tag}>"
                    ));
                }
                let mut attrs = Vec::with_capacity(attr_count as usize);
                for _ in 0..attr_count {
                    let k = arr
                        .get_index(scope, i)
                        .map(|v| v.to_rust_string_lossy(scope))
                        .unwrap_or_default();
                    let v = arr
                        .get_index(scope, i + 1)
                        .map(|v| v.to_rust_string_lossy(scope))
                        .unwrap_or_default();
                    attrs.push((k, v));
                    i += 2;
                }

                stack.push(TemplateNode::Element {
                    tag,
                    is_svg,
                    attrs,
                    class: None,
                    aot_style_id: (style_raw >= 0).then_some(style_raw as u32),
                    slot_idx: (slot_raw >= 0).then_some(slot_raw as u16),
                    children: Vec::new(),
                });
            }
            OP_CLOSE_EL => {
                i += 1;
                let finished = stack.pop().ok_or_else(|| {
                    "registerTemplate: OP_CLOSE_EL without matching OP_OPEN_EL".to_string()
                })?;
                if let Some(TemplateNode::Element { children, .. }) = stack.last_mut() {
                    children.push(finished);
                } else {
                    root = Some(finished);
                }
            }
            OP_TEXT => {
                if i + 3 > len {
                    return Err(format!("registerTemplate: truncated OP_TEXT at index {i}"));
                }
                let initial = arr
                    .get_index(scope, i + 1)
                    .map(|v| v.to_rust_string_lossy(scope))
                    .unwrap_or_default();
                let slot_raw = arr
                    .get_index(scope, i + 2)
                    .and_then(|v| v.int32_value(scope))
                    .unwrap_or(-1);
                i += 3;
                let node = TemplateNode::Text {
                    initial,
                    slot_idx: (slot_raw >= 0).then_some(slot_raw as u16),
                };
                if let Some(TemplateNode::Element { children, .. }) = stack.last_mut() {
                    children.push(node);
                } else {
                    root = Some(node);
                }
            }
            OP_COMMENT => {
                if i + 3 > len {
                    return Err(format!(
                        "registerTemplate: truncated OP_COMMENT at index {i}"
                    ));
                }
                let initial = arr
                    .get_index(scope, i + 1)
                    .map(|v| v.to_rust_string_lossy(scope))
                    .unwrap_or_default();
                let slot_raw = arr
                    .get_index(scope, i + 2)
                    .and_then(|v| v.int32_value(scope))
                    .unwrap_or(-1);
                i += 3;
                let node = TemplateNode::Comment {
                    initial,
                    slot_idx: (slot_raw >= 0).then_some(slot_raw as u16),
                };
                if let Some(TemplateNode::Element { children, .. }) = stack.last_mut() {
                    children.push(node);
                } else {
                    root = Some(node);
                }
            }
            other => {
                return Err(format!("registerTemplate: unknown opcode {other} at index {i}"));
            }
        }
    }

    if root.is_none() && stack.len() == 1 {
        root = stack.pop();
    }
    if !stack.is_empty() {
        return Err("registerTemplate: unclosed elements in template ops".to_string());
    }
    let root = root.ok_or_else(|| "registerTemplate: no root node produced".to_string())?;
    Ok(AotTemplate::new(root))
}

pub(crate) fn cb_aot_register_template(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(arr) = v8::Local::<v8::Array>::try_from(args.get(0)) else {
        let msg = v8::String::new(scope, "registerTemplate expects an opcode Array").unwrap();
        let exc = v8::Exception::type_error(scope, msg);
        scope.throw_exception(exc);
        return;
    };
    match parse_template_ops(scope, arr) {
        Ok(template) => {
            let tid = scope
                .get_slot::<HostSlot>()
                .unwrap()
                .with_dom(|dom| dom.register_template(template));
            rv.set_uint32(tid);
        }
        Err(err) => {
            let msg = v8::String::new(scope, &err).unwrap();
            let exc = v8::Exception::type_error(scope, msg);
            scope.throw_exception(exc);
        }
    }
}

pub(crate) fn cb_aot_instantiate(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let template_id = args.get(0).uint32_value(scope).unwrap_or(u32::MAX);
    let parent_id = args.get(1).uint32_value(scope).unwrap_or(u32::MAX) as usize;
    let res = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.instantiate_template(template_id, parent_id));
    match res {
        Ok(inst_id) => rv.set_uint32(inst_id),
        Err(err) => {
            let msg = v8::String::new(scope, &err).unwrap();
            let exc = v8::Exception::error(scope, msg);
            scope.throw_exception(exc);
        }
    }
}

pub(crate) fn cb_aot_dispose(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let instance_id = args.get(0).uint32_value(scope).unwrap_or(u32::MAX);
    scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.dispose_template_instance(instance_id);
    });
}

pub(crate) fn cb_aot_patch_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let instance_id = args.get(0).uint32_value(scope).unwrap_or(u32::MAX);
    let slot_idx = args.get(1).uint32_value(scope).unwrap_or(u32::MAX);
    let text = args.get(2).to_rust_string_lossy(scope);
    let ok = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.patch_slot_text(instance_id, slot_idx, &text));
    rv.set_bool(ok);
}

pub(crate) fn cb_aot_patch_attr(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let instance_id = args.get(0).uint32_value(scope).unwrap_or(u32::MAX);
    let slot_idx = args.get(1).uint32_value(scope).unwrap_or(u32::MAX);
    let name = args.get(2).to_rust_string_lossy(scope);
    let value = args.get(3).to_rust_string_lossy(scope);
    let ok = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.patch_slot_attr(instance_id, slot_idx, &name, &value));
    rv.set_bool(ok);
}

pub(crate) fn cb_aot_patch_class(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let instance_id = args.get(0).uint32_value(scope).unwrap_or(u32::MAX);
    let slot_idx = args.get(1).uint32_value(scope).unwrap_or(u32::MAX);
    let class_name = args.get(2).to_rust_string_lossy(scope);
    let ok = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.patch_slot_class(instance_id, slot_idx, &class_name));
    rv.set_bool(ok);
}

pub(crate) fn cb_aot_patch_style_id(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let instance_id = args.get(0).uint32_value(scope).unwrap_or(u32::MAX);
    let slot_idx = args.get(1).uint32_value(scope).unwrap_or(u32::MAX);
    let style_id = args.get(2).uint32_value(scope).unwrap_or(u32::MAX);
    let ok = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.patch_slot_style_id(instance_id, slot_idx, style_id));
    rv.set_bool(ok);
}

pub(crate) fn cb_aot_slot_node_id(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let instance_id = args.get(0).uint32_value(scope).unwrap_or(u32::MAX);
    let slot_idx = args.get(1).uint32_value(scope).unwrap_or(u32::MAX);
    let nid = scope.get_slot::<HostSlot>().unwrap().with_dom(|dom| {
        dom.slot_node_id(instance_id, slot_idx)
            .map(|id| id as u32)
            .unwrap_or(u32::MAX)
    });
    rv.set_uint32(nid);
}

pub(crate) fn cb_aot_precompile_style(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let tag = args.get(0).to_rust_string_lossy(scope);
    let class_name = args.get(1).to_rust_string_lossy(scope);
    let sid = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .with_dom(|dom| dom.register_aot_style(&tag, &class_name));
    rv.set_uint32(sid);
}

// ============================================================================
// Binding installation & V8 Snapshot ExternalReference registration
// ============================================================================

fn set_fast_fn(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<v8::Object>,
    name: &str,
    cb: impl MapFnTo<v8::FunctionCallback>,
    overloads: &'static [CFunction],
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
    cb: impl MapFnTo<v8::FunctionCallback>,
) {
    let key = v8::String::new(scope, name).unwrap();
    let tmpl = v8::FunctionTemplate::builder(cb).build(scope);
    let func = tmpl.get_function(scope).unwrap();
    obj.set(scope, key.into(), func.into());
}

/// Installs snapshot-safe `globalThis.__keelAot` V8 Fast API bindings.
pub(crate) fn install_aot_bindings(scope: &mut v8::PinScope<'_, '_>) {
    let aot = v8::Object::new(scope);

    set_slow_fn(scope, aot, "registerTemplate", cb_aot_register_template);
    set_fast_fn(
        scope,
        aot,
        "instantiate",
        cb_aot_instantiate,
        &OVERLOADS_AOT_INSTANTIATE.0,
    );
    set_fast_fn(
        scope,
        aot,
        "dispose",
        cb_aot_dispose,
        &OVERLOADS_AOT_DISPOSE.0,
    );
    set_fast_fn(
        scope,
        aot,
        "patchText",
        cb_aot_patch_text,
        &OVERLOADS_AOT_PATCH_TEXT.0,
    );
    set_fast_fn(
        scope,
        aot,
        "patchAttr",
        cb_aot_patch_attr,
        &OVERLOADS_AOT_PATCH_ATTR.0,
    );
    set_fast_fn(
        scope,
        aot,
        "patchClass",
        cb_aot_patch_class,
        &OVERLOADS_AOT_PATCH_CLASS.0,
    );
    set_fast_fn(
        scope,
        aot,
        "patchStyleId",
        cb_aot_patch_style_id,
        &OVERLOADS_AOT_PATCH_STYLE_ID.0,
    );
    set_fast_fn(
        scope,
        aot,
        "slotNodeId",
        cb_aot_slot_node_id,
        &OVERLOADS_AOT_SLOT_NODE_ID.0,
    );
    set_fast_fn(
        scope,
        aot,
        "precompileStyle",
        cb_aot_precompile_style,
        &OVERLOADS_AOT_PRECOMPILE_STYLE.0,
    );

    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, "__keelAot").unwrap();
    global.set(scope, key.into(), aot.into());
}

macro_rules! push_aot_fast_refs {
    ($vec:expr, $cb:ident, $fast:ident, $info:ident, $overloads:ident) => {
        $vec.push(ExternalReference {
            function: $cb.map_fn_to(),
        });
        $vec.push(ExternalReference {
            pointer: $fast as *mut c_void,
        });
        $vec.push(ExternalReference {
            type_info: &$info.0 as *const CFunctionInfo,
        });
        $vec.push(ExternalReference {
            pointer: $overloads.0.as_ptr() as *mut c_void,
        });
    };
}

/// Appends every `__keelAot` callback & V8 Fast API pointer to `snapshot::external_references()`.
pub(crate) fn push_aot_external_references(v: &mut Vec<ExternalReference>) {
    v.push(ExternalReference {
        function: cb_aot_register_template.map_fn_to(),
    });
    push_aot_fast_refs!(
        v,
        cb_aot_instantiate,
        fast_aot_instantiate,
        INFO_AOT_INSTANTIATE,
        OVERLOADS_AOT_INSTANTIATE
    );
    push_aot_fast_refs!(
        v,
        cb_aot_dispose,
        fast_aot_dispose,
        INFO_AOT_DISPOSE,
        OVERLOADS_AOT_DISPOSE
    );
    push_aot_fast_refs!(
        v,
        cb_aot_patch_text,
        fast_aot_patch_text,
        INFO_AOT_PATCH_TEXT,
        OVERLOADS_AOT_PATCH_TEXT
    );
    push_aot_fast_refs!(
        v,
        cb_aot_patch_attr,
        fast_aot_patch_attr,
        INFO_AOT_PATCH_ATTR,
        OVERLOADS_AOT_PATCH_ATTR
    );
    push_aot_fast_refs!(
        v,
        cb_aot_patch_class,
        fast_aot_patch_class,
        INFO_AOT_PATCH_CLASS,
        OVERLOADS_AOT_PATCH_CLASS
    );
    push_aot_fast_refs!(
        v,
        cb_aot_patch_style_id,
        fast_aot_patch_style_id,
        INFO_AOT_PATCH_STYLE_ID,
        OVERLOADS_AOT_PATCH_STYLE_ID
    );
    push_aot_fast_refs!(
        v,
        cb_aot_slot_node_id,
        fast_aot_slot_node_id,
        INFO_AOT_SLOT_NODE_ID,
        OVERLOADS_AOT_SLOT_NODE_ID
    );
    push_aot_fast_refs!(
        v,
        cb_aot_precompile_style,
        fast_aot_precompile_style,
        INFO_AOT_PRECOMPILE_STYLE,
        OVERLOADS_AOT_PRECOMPILE_STYLE
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsRuntime, V8Runtime};
    use keel_dom::{Dom, FLAG_HAS_JS_WRAPPER};
    use keel_style::StyleEngine;

    fn run_aot_dual_path_scenario(rt: &mut V8Runtime, dom: &mut Dom) {
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 1024.0, 768.0, 2.0);
        style.set_bundle_stylesheet(
            r#"
            .aot-card { display: flex; padding: 12px; background-color: #1e293b; }
            .aot-card-hot { display: flex; padding: 20px; background-color: #2563eb; }
            .react-badge { display: inline-block; padding: 4px; }
            "#,
        );

        let before_fast = aot_fast_api_call_count();
        rt.eval(
            dom,
            r#"
            const { createSignal, batch, mountAot, OP } = globalThis.keelAot;
            const host = globalThis.__keelAot;

            // Standard DOM node (Full Compat Path) alongside AOT subtree on One Arena DOM.
            const shell = document.createElement('div');
            shell.id = 'dual-shell';
            const badge = document.createElement('span');
            badge.id = 'compat-badge';
            badge.className = 'react-badge';
            badge.textContent = 'compat-ok';
            shell.appendChild(badge);
            document.body.appendChild(shell);

            const sidIdle = host.precompileStyle('div', 'aot-card');
            const sidHot = host.precompileStyle('div', 'aot-card-hot');

            const tid = host.registerTemplate([
              OP.OPEN_EL, 'div', 0, 0, sidIdle, 1, 'id', 'aot-card',
                OP.OPEN_EL, 'span', 0, -1, -1, 1, 'id', 'aot-label',
                  OP.TEXT, 'initial', 1,
                OP.CLOSE_EL,
                OP.OPEN_EL, 'button', 0, 2, -1, 1, 'id', 'aot-btn',
                  OP.TEXT, 'Click', -1,
                OP.CLOSE_EL,
              OP.CLOSE_EL,
            ]);

            const [count, setCount] = createSignal(0);
            const [hot, setHot] = createSignal(false);

            globalThis.__unmountAot = mountAot(shell, tid, (ctx) => {
              ctx.effect(() => {
                ctx.patchText(1, 'count=' + count());
              });
              ctx.effect(() => {
                ctx.patchStyleId(0, hot() ? sidHot : sidIdle);
              });
              ctx.on(2, 'click', () => {
                batch(() => {
                  setCount((c) => c + 1);
                  setHot((h) => !h);
                });
              });
              // Named hot function called repeatedly to trigger deterministic V8 Maglev/TurboFan
              // function-entry tier-up into __keelAot Fast API callbacks.
              function warmAotFastApi(inst, idleSid, hotSid, iters) {
                let acc = 0;
                for (let i = 0; i < iters; i++) {
                  host.patchText(inst, 1, 'warm');
                  host.patchStyleId(inst, 0, (i & 1) === 0 ? idleSid : hotSid);
                  acc += host.slotNodeId(inst, 2);
                }
                return acc;
              }
              globalThis.__warmAotRound = () => {
                for (let r = 0; r < 20; r++) {
                  warmAotFastApi(ctx.instanceId, sidIdle, sidHot, 400);
                }
                host.patchStyleId(ctx.instanceId, 0, sidIdle);
                host.patchText(ctx.instanceId, 1, 'count=0');
              };
              globalThis.__warmAotRound();
            });

            // Also verify UTF-16 slow fallback (Korean text).
            globalThis.__setKorean = () => {
              setCount('한글-확인');
            };
            "#,
            "aot-dual-path.js",
        )
        .expect("eval aot script");

        // Under parallel `cargo test` CPU contention, V8's concurrent TurboFan compiler thread
        // may still be compiling on the first batch; pump until tier-up lands (bounded).
        for _ in 0..40 {
            if aot_fast_api_call_count() > before_fast {
                break;
            }
            std::thread::yield_now();
            rt.eval(dom, "globalThis.__warmAotRound();", "aot-warm.js")
                .expect("warm aot fast api");
        }

        // Verify V8 Fast API actually executed on AOT hot path!
        assert!(
            aot_fast_api_call_count() > before_fast,
            "expected V8 Fast API calls on __keelAot"
        );

        style.resolve(dom);
        assert!(
            style.aot_cache_hits() >= 1,
            "expected Stylo O(1) AOT cache hit, got {}",
            style.aot_cache_hits()
        );

        // Verify Dual-Path coexistence on One Arena DOM: compat badge + AOT card are siblings!
        let shell_id = dom.get_element_by_id("dual-shell").unwrap();
        let badge_id = dom.get_element_by_id("compat-badge").unwrap();
        let card_id = dom.get_element_by_id("aot-card").unwrap();
        let label_id = dom.get_element_by_id("aot-label").unwrap();
        let btn_id = dom.get_element_by_id("aot-btn").unwrap();
        assert_eq!(dom.parent_of(badge_id), Some(shell_id));
        assert_eq!(dom.parent_of(card_id), Some(shell_id));
        // Static non-event AOT nodes never allocated JS DOM wrappers!
        assert!(!dom.node(card_id).unwrap().flag(FLAG_HAS_JS_WRAPPER));
        assert!(!dom.node(label_id).unwrap().flag(FLAG_HAS_JS_WRAPPER));
        // Interactive button slot WAS lazily wrapped for addEventListener!
        assert!(dom.node(btn_id).unwrap().flag(FLAG_HAS_JS_WRAPPER));

        assert_eq!(dom.collect_text(label_id), "count=0");
        assert_eq!(dom.get_computed_style_property(card_id, "padding-left"), "12px");

        // Dispatch real DOM click onto AOT button slot -> triggers signal batch -> patches text + styleId!
        rt.dispatch_click_sequence(dom, btn_id, 10.0, 10.0, 0)
            .expect("click AOT button");
        style.resolve(dom);
        assert_eq!(dom.collect_text(label_id), "count=1");
        assert_eq!(dom.get_computed_style_property(card_id, "padding-left"), "20px");

        // UTF-16 slow fallback (Korean text) works identically.
        rt.eval(dom, "globalThis.__setKorean();", "korean.js")
            .expect("korean update");
        assert_eq!(dom.collect_text(label_id), "count=한글-확인");

        // Unmount disposes the AOT instance while keeping the compat sibling untouched.
        rt.eval(dom, "globalThis.__unmountAot();", "unmount.js")
            .expect("unmount aot");
        assert!(dom.get_element_by_id("aot-card").is_none());
        assert_eq!(dom.get_element_by_id("compat-badge"), Some(badge_id));
    }

    #[test]
    fn aot_fast_api_and_dual_path_work_on_fresh_boot() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 1024.0, 768.0, 2.0).expect("fresh V8Runtime");
        run_aot_dual_path_scenario(&mut rt, &mut dom);
    }

    #[test]
    fn aot_fast_api_and_dual_path_work_on_snapshot_boot() {
        let snapshot = V8Runtime::create_snapshot("").expect("create base snapshot");
        let mut dom = Dom::new();
        let mut rt =
            V8Runtime::from_snapshot_owned(snapshot, &mut dom, 1024.0, 768.0, 2.0)
                .expect("snapshot V8Runtime");
        run_aot_dual_path_scenario(&mut rt, &mut dom);
    }
}
