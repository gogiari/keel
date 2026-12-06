use crate::HostSlot;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use v8::fast_api::{
    CFunction, CFunctionInfo, FastApiCallbackOptions, FastApiOneByteString, Int64Representation,
    Type,
};

#[repr(transparent)]
pub(crate) struct SyncCFunctionInfo(pub CFunctionInfo);
// SAFETY: CFunctionInfo is immutable compile-time metadata read-only after initialization.
unsafe impl Sync for SyncCFunctionInfo {}

#[repr(transparent)]
pub(crate) struct SyncOverloads<const N: usize>(pub [CFunction; N]);
// SAFETY: CFunction arrays contain immutable function pointers and static CFunctionInfo pointers.
unsafe impl<const N: usize> Sync for SyncOverloads<N> {}

/// Global counter incremented whenever a V8 Fast API C callback executes.
/// Used by tests to prove TurboFan/Maglev actually hits the fast path.
static FAST_API_CALL_COUNT: AtomicU64 = AtomicU64::new(0);

pub fn fast_api_call_count() -> u64 {
    FAST_API_CALL_COUNT.load(Ordering::Relaxed)
}

#[inline(always)]
fn host_slot<'a>(options: &'a FastApiCallbackOptions<'a>) -> &'a HostSlot {
    FAST_API_CALL_COUNT.fetch_add(1, Ordering::Relaxed);
    // SAFETY: V8 passes a valid pointer to the currently executing isolate.
    unsafe { options.isolate_unchecked() }
        .get_slot::<HostSlot>()
        .expect("keel HostSlot not installed on isolate")
}

/// Converts a V8 `SeqOneByteString` into a `&str` safely:
/// - Pure ASCII (`bytes.is_ascii()`): zero-copy, zero-allocation `from_utf8_unchecked`.
/// - Latin-1 (any byte `>= 0x80`): widens ISO-8859-1 bytes to UTF-8 via `char::from(b)`.
/// - Non-1-byte strings (UTF-16 Korean/CJK/emoji) or cons/sliced strings never enter the
///   fast path; V8 automatically falls back to the slow `FunctionCallback`.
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
// Tier 1: Numeric Fast API bindings (100% fast-hit)
// ============================================================================

pub(crate) extern "C" fn fast_insert_before(
    _recv: v8::Local<v8::Object>,
    parent: u32,
    child: u32,
    ref_id: i32,
    options: &FastApiCallbackOptions,
) {
    let reference = if ref_id >= 0 {
        Some(ref_id as usize)
    } else {
        None
    };
    host_slot(options).with_dom(|dom| {
        dom.insert_before(parent as usize, child as usize, reference);
    });
}

pub(crate) static INFO_INSERT_BEFORE: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::Uint32.as_info(),
        Type::Int32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_INSERT_BEFORE: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_insert_before as *const c_void,
    &INFO_INSERT_BEFORE.0,
)]);

pub(crate) extern "C" fn fast_remove_child(
    _recv: v8::Local<v8::Object>,
    parent: u32,
    child: u32,
    options: &FastApiCallbackOptions,
) {
    host_slot(options).with_dom(|dom| {
        dom.remove_child(parent as usize, child as usize);
    });
}

pub(crate) static INFO_REMOVE_CHILD: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_REMOVE_CHILD: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_remove_child as *const c_void,
    &INFO_REMOVE_CHILD.0,
)]);

pub(crate) extern "C" fn fast_get_rect_x(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.get_bounding_client_rect(id as usize).x as f64)
}

pub(crate) static INFO_GET_RECT_X: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Float64.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_RECT_X: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_rect_x as *const c_void,
    &INFO_GET_RECT_X.0,
)]);

pub(crate) extern "C" fn fast_get_rect_y(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.get_bounding_client_rect(id as usize).y as f64)
}

pub(crate) static INFO_GET_RECT_Y: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Float64.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_RECT_Y: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_rect_y as *const c_void,
    &INFO_GET_RECT_Y.0,
)]);

pub(crate) extern "C" fn fast_get_rect_w(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.get_bounding_client_rect(id as usize).width as f64)
}

pub(crate) static INFO_GET_RECT_W: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Float64.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_RECT_W: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_rect_w as *const c_void,
    &INFO_GET_RECT_W.0,
)]);

pub(crate) extern "C" fn fast_get_rect_h(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.get_bounding_client_rect(id as usize).height as f64)
}

pub(crate) static INFO_GET_RECT_H: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Float64.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_RECT_H: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_rect_h as *const c_void,
    &INFO_GET_RECT_H.0,
)]);

pub(crate) extern "C" fn fast_set_focus(
    _recv: v8::Local<v8::Object>,
    id: i32,
    options: &FastApiCallbackOptions,
) {
    let next = if id >= 0 { Some(id as usize) } else { None };
    host_slot(options).with_dom(|dom| {
        dom.set_focus(next);
    });
}

pub(crate) static INFO_SET_FOCUS: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Int32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_SET_FOCUS: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_set_focus as *const c_void,
    &INFO_SET_FOCUS.0,
)]);

pub(crate) extern "C" fn fast_get_active_element(
    _recv: v8::Local<v8::Object>,
    options: &FastApiCallbackOptions,
) -> i32 {
    host_slot(options).with_dom(|dom| dom.active_element.map(|id| id as i32).unwrap_or(-1))
}

pub(crate) static INFO_GET_ACTIVE_ELEMENT: SyncCFunctionInfo =
    SyncCFunctionInfo(CFunctionInfo::new(
        Type::Int32.as_info(),
        &[Type::V8Value.as_info(), Type::CallbackOptions.as_info()],
        Int64Representation::Number,
    ));
pub(crate) static OVERLOADS_GET_ACTIVE_ELEMENT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_active_element as *const c_void,
    &INFO_GET_ACTIVE_ELEMENT.0,
)]);

pub(crate) extern "C" fn fast_is_focusable(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> bool {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.is_focusable(id as usize))
}

pub(crate) static INFO_IS_FOCUSABLE: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Bool.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_IS_FOCUSABLE: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_is_focusable as *const c_void,
    &INFO_IS_FOCUSABLE.0,
)]);

pub(crate) extern "C" fn fast_next_tab_target(
    _recv: v8::Local<v8::Object>,
    reverse: bool,
    options: &FastApiCallbackOptions,
) -> i32 {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.next_tab_target(reverse).map(|id| id as i32).unwrap_or(-1))
}

pub(crate) static INFO_NEXT_TAB_TARGET: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Int32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Bool.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_NEXT_TAB_TARGET: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_next_tab_target as *const c_void,
    &INFO_NEXT_TAB_TARGET.0,
)]);

pub(crate) extern "C" fn fast_compare_document_position(
    _recv: v8::Local<v8::Object>,
    a: u32,
    b: u32,
    options: &FastApiCallbackOptions,
) -> u32 {
    host_slot(options).with_dom(|dom| dom.compare_document_position(a as usize, b as usize) as u32)
}

pub(crate) static INFO_COMPARE_DOCUMENT_POSITION: SyncCFunctionInfo =
    SyncCFunctionInfo(CFunctionInfo::new(
        Type::Uint32.as_info(),
        &[
            Type::V8Value.as_info(),
            Type::Uint32.as_info(),
            Type::Uint32.as_info(),
            Type::CallbackOptions.as_info(),
        ],
        Int64Representation::Number,
    ));
pub(crate) static OVERLOADS_COMPARE_DOCUMENT_POSITION: SyncOverloads<1> =
    SyncOverloads([CFunction::new(
        fast_compare_document_position as *const c_void,
        &INFO_COMPARE_DOCUMENT_POSITION.0,
    )]);

pub(crate) extern "C" fn fast_now_ms(
    _recv: v8::Local<v8::Object>,
    options: &FastApiCallbackOptions,
) -> f64 {
    host_slot(options).start.elapsed().as_secs_f64() * 1000.0
}

pub(crate) static INFO_NOW_MS: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Float64.as_info(),
    &[Type::V8Value.as_info(), Type::CallbackOptions.as_info()],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_NOW_MS: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_now_ms as *const c_void,
    &INFO_NOW_MS.0,
)]);

// Lazy DOM wrapper tree-navigation & lifecycle Fast API getters

pub(crate) extern "C" fn fast_get_parent(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> i32 {
    host_slot(options).with_dom(|dom| dom.parent_of(id as usize).map(|p| p as i32).unwrap_or(-1))
}

pub(crate) static INFO_GET_PARENT: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Int32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_PARENT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_parent as *const c_void,
    &INFO_GET_PARENT.0,
)]);

pub(crate) extern "C" fn fast_get_first_child(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> i32 {
    host_slot(options)
        .with_dom(|dom| dom.first_child_of(id as usize).map(|c| c as i32).unwrap_or(-1))
}

pub(crate) static INFO_GET_FIRST_CHILD: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Int32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_FIRST_CHILD: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_first_child as *const c_void,
    &INFO_GET_FIRST_CHILD.0,
)]);

pub(crate) extern "C" fn fast_get_last_child(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> i32 {
    host_slot(options).with_dom(|dom| dom.last_child_of(id as usize).map(|c| c as i32).unwrap_or(-1))
}

pub(crate) static INFO_GET_LAST_CHILD: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Int32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_LAST_CHILD: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_last_child as *const c_void,
    &INFO_GET_LAST_CHILD.0,
)]);

pub(crate) extern "C" fn fast_get_next_sibling(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> i32 {
    host_slot(options)
        .with_dom(|dom| dom.next_sibling_of(id as usize).map(|s| s as i32).unwrap_or(-1))
}

pub(crate) static INFO_GET_NEXT_SIBLING: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Int32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_NEXT_SIBLING: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_next_sibling as *const c_void,
    &INFO_GET_NEXT_SIBLING.0,
)]);

pub(crate) extern "C" fn fast_get_prev_sibling(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> i32 {
    host_slot(options)
        .with_dom(|dom| dom.prev_sibling_of(id as usize).map(|s| s as i32).unwrap_or(-1))
}

pub(crate) static INFO_GET_PREV_SIBLING: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Int32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_PREV_SIBLING: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_prev_sibling as *const c_void,
    &INFO_GET_PREV_SIBLING.0,
)]);

pub(crate) extern "C" fn fast_get_node_type(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> u32 {
    host_slot(options).with_dom(|dom| dom.node_type(id as usize))
}

pub(crate) static INFO_GET_NODE_TYPE: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Uint32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_NODE_TYPE: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_node_type as *const c_void,
    &INFO_GET_NODE_TYPE.0,
)]);

pub(crate) extern "C" fn fast_get_child_count(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> u32 {
    host_slot(options).with_dom(|dom| dom.child_count(id as usize) as u32)
}

pub(crate) static INFO_GET_CHILD_COUNT: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Uint32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_CHILD_COUNT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_child_count as *const c_void,
    &INFO_GET_CHILD_COUNT.0,
)]);

pub(crate) extern "C" fn fast_get_child_at(
    _recv: v8::Local<v8::Object>,
    id: u32,
    index: u32,
    options: &FastApiCallbackOptions,
) -> i32 {
    host_slot(options).with_dom(|dom| {
        dom.child_at(id as usize, index as usize)
            .map(|cid| cid as i32)
            .unwrap_or(-1)
    })
}

pub(crate) static INFO_GET_CHILD_AT: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Int32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_CHILD_AT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_child_at as *const c_void,
    &INFO_GET_CHILD_AT.0,
)]);

pub(crate) extern "C" fn fast_is_connected(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> bool {
    host_slot(options).with_dom(|dom| dom.is_connected(id as usize))
}

pub(crate) static INFO_IS_CONNECTED: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Bool.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_IS_CONNECTED: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_is_connected as *const c_void,
    &INFO_IS_CONNECTED.0,
)]);

pub(crate) extern "C" fn fast_contains(
    _recv: v8::Local<v8::Object>,
    ancestor: u32,
    descendant: u32,
    options: &FastApiCallbackOptions,
) -> bool {
    host_slot(options).with_dom(|dom| dom.contains(ancestor as usize, descendant as usize))
}

pub(crate) static INFO_CONTAINS: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Bool.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_CONTAINS: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_contains as *const c_void,
    &INFO_CONTAINS.0,
)]);

pub(crate) extern "C" fn fast_is_svg(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> bool {
    host_slot(options).with_dom(|dom| dom.is_svg(id as usize))
}

pub(crate) static INFO_IS_SVG: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Bool.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_IS_SVG: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_is_svg as *const c_void,
    &INFO_IS_SVG.0,
)]);

pub(crate) extern "C" fn fast_has_attributes(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> bool {
    host_slot(options).with_dom(|dom| dom.has_attributes(id as usize))
}

pub(crate) static INFO_HAS_ATTRIBUTES: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Bool.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_HAS_ATTRIBUTES: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_has_attributes as *const c_void,
    &INFO_HAS_ATTRIBUTES.0,
)]);

pub(crate) extern "C" fn fast_mark_wrapped(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) {
    host_slot(options).with_dom(|dom| dom.mark_js_wrapped(id as usize));
}

pub(crate) static INFO_MARK_WRAPPED: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_MARK_WRAPPED: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_mark_wrapped as *const c_void,
    &INFO_MARK_WRAPPED.0,
)]);

pub(crate) extern "C" fn fast_on_wrapper_gc(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) {
    host_slot(options).with_dom(|dom| {
        dom.on_wrapper_gc(id as usize);
    });
}

pub(crate) static INFO_ON_WRAPPER_GC: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_ON_WRAPPER_GC: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_on_wrapper_gc as *const c_void,
    &INFO_ON_WRAPPER_GC.0,
)]);

// Scroll geometry & offset Fast API bindings (zero JSON)

pub(crate) extern "C" fn fast_get_scroll_left(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    host_slot(options).with_dom(|dom| dom.scroll_offset(id as usize)[0] as f64)
}

pub(crate) static INFO_GET_SCROLL_LEFT: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Float64.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_SCROLL_LEFT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_scroll_left as *const c_void,
    &INFO_GET_SCROLL_LEFT.0,
)]);

pub(crate) extern "C" fn fast_get_scroll_top(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    host_slot(options).with_dom(|dom| dom.scroll_offset(id as usize)[1] as f64)
}

pub(crate) static INFO_GET_SCROLL_TOP: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Float64.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_SCROLL_TOP: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_scroll_top as *const c_void,
    &INFO_GET_SCROLL_TOP.0,
)]);

pub(crate) extern "C" fn fast_set_scroll_offset(
    _recv: v8::Local<v8::Object>,
    id: u32,
    x: f64,
    y: f64,
    options: &FastApiCallbackOptions,
) -> bool {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.set_scroll_offset(id as usize, x as f32, y as f32).1)
}

pub(crate) static INFO_SET_SCROLL_OFFSET: SyncCFunctionInfo =
    SyncCFunctionInfo(CFunctionInfo::new(
        Type::Bool.as_info(),
        &[
            Type::V8Value.as_info(),
            Type::Uint32.as_info(),
            Type::Float64.as_info(),
            Type::Float64.as_info(),
            Type::CallbackOptions.as_info(),
        ],
        Int64Representation::Number,
    ));
pub(crate) static OVERLOADS_SET_SCROLL_OFFSET: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_set_scroll_offset as *const c_void,
    &INFO_SET_SCROLL_OFFSET.0,
)]);

pub(crate) extern "C" fn fast_get_scroll_width(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.scroll_size(id as usize)[0] as f64)
}

pub(crate) static INFO_GET_SCROLL_WIDTH: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Float64.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_SCROLL_WIDTH: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_scroll_width as *const c_void,
    &INFO_GET_SCROLL_WIDTH.0,
)]);

pub(crate) extern "C" fn fast_get_scroll_height(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.scroll_size(id as usize)[1] as f64)
}

pub(crate) static INFO_GET_SCROLL_HEIGHT: SyncCFunctionInfo =
    SyncCFunctionInfo(CFunctionInfo::new(
        Type::Float64.as_info(),
        &[
            Type::V8Value.as_info(),
            Type::Uint32.as_info(),
            Type::CallbackOptions.as_info(),
        ],
        Int64Representation::Number,
    ));
pub(crate) static OVERLOADS_GET_SCROLL_HEIGHT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_scroll_height as *const c_void,
    &INFO_GET_SCROLL_HEIGHT.0,
)]);

pub(crate) extern "C" fn fast_get_client_width(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.client_size(id as usize)[0] as f64)
}

pub(crate) static INFO_GET_CLIENT_WIDTH: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Float64.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_GET_CLIENT_WIDTH: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_client_width as *const c_void,
    &INFO_GET_CLIENT_WIDTH.0,
)]);

pub(crate) extern "C" fn fast_get_client_height(
    _recv: v8::Local<v8::Object>,
    id: u32,
    options: &FastApiCallbackOptions,
) -> f64 {
    let slot = host_slot(options);
    slot.ensure_layout_fresh();
    slot.with_dom(|dom| dom.client_size(id as usize)[1] as f64)
}

pub(crate) static INFO_GET_CLIENT_HEIGHT: SyncCFunctionInfo =
    SyncCFunctionInfo(CFunctionInfo::new(
        Type::Float64.as_info(),
        &[
            Type::V8Value.as_info(),
            Type::Uint32.as_info(),
            Type::CallbackOptions.as_info(),
        ],
        Int64Representation::Number,
    ));
pub(crate) static OVERLOADS_GET_CLIENT_HEIGHT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_client_height as *const c_void,
    &INFO_GET_CLIENT_HEIGHT.0,
)]);

// ============================================================================
// Tier 2: SeqOneByteString Fast API bindings (ASCII zero-copy, Latin-1 safe,
// UTF-16/cons/sliced auto-fallback to slow callback)
// ============================================================================

pub(crate) extern "C" fn fast_create_element(
    _recv: v8::Local<v8::Object>,
    tag: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) -> u32 {
    with_one_byte_str(tag, |tag_str| {
        host_slot(options).with_dom(|dom| {
            let id = dom.create_element(tag_str);
            dom.mark_js_wrapped(id);
            id as u32
        })
    })
}

pub(crate) static INFO_CREATE_ELEMENT: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Uint32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_CREATE_ELEMENT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_create_element as *const c_void,
    &INFO_CREATE_ELEMENT.0,
)]);

pub(crate) extern "C" fn fast_create_element_ns(
    _recv: v8::Local<v8::Object>,
    tag: *const FastApiOneByteString,
    is_svg: bool,
    options: &FastApiCallbackOptions,
) -> u32 {
    with_one_byte_str(tag, |tag_str| {
        host_slot(options).with_dom(|dom| {
            let id = dom.create_element_ns(tag_str, is_svg);
            dom.mark_js_wrapped(id);
            id as u32
        })
    })
}

pub(crate) static INFO_CREATE_ELEMENT_NS: SyncCFunctionInfo =
    SyncCFunctionInfo(CFunctionInfo::new(
        Type::Uint32.as_info(),
        &[
            Type::V8Value.as_info(),
            Type::SeqOneByteString.as_info(),
            Type::Bool.as_info(),
            Type::CallbackOptions.as_info(),
        ],
        Int64Representation::Number,
    ));
pub(crate) static OVERLOADS_CREATE_ELEMENT_NS: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_create_element_ns as *const c_void,
    &INFO_CREATE_ELEMENT_NS.0,
)]);

pub(crate) extern "C" fn fast_create_text(
    _recv: v8::Local<v8::Object>,
    text: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) -> u32 {
    with_one_byte_str(text, |text_str| {
        host_slot(options).with_dom(|dom| {
            let id = dom.create_text(text_str);
            dom.mark_js_wrapped(id);
            id as u32
        })
    })
}

pub(crate) static INFO_CREATE_TEXT: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Uint32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_CREATE_TEXT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_create_text as *const c_void,
    &INFO_CREATE_TEXT.0,
)]);

pub(crate) extern "C" fn fast_create_comment(
    _recv: v8::Local<v8::Object>,
    text: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) -> u32 {
    with_one_byte_str(text, |text_str| {
        host_slot(options).with_dom(|dom| {
            let id = dom.create_comment(text_str);
            dom.mark_js_wrapped(id);
            id as u32
        })
    })
}

pub(crate) static INFO_CREATE_COMMENT: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Uint32.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_CREATE_COMMENT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_create_comment as *const c_void,
    &INFO_CREATE_COMMENT.0,
)]);

pub(crate) extern "C" fn fast_set_attribute(
    _recv: v8::Local<v8::Object>,
    id: u32,
    name: *const FastApiOneByteString,
    val: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) {
    with_one_byte_str(name, |name_str| {
        with_one_byte_str(val, |val_str| {
            host_slot(options).with_dom(|dom| {
                dom.set_attribute(id as usize, name_str, val_str);
            });
        });
    });
}

pub(crate) static INFO_SET_ATTRIBUTE: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_SET_ATTRIBUTE: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_set_attribute as *const c_void,
    &INFO_SET_ATTRIBUTE.0,
)]);

pub(crate) extern "C" fn fast_remove_attribute(
    _recv: v8::Local<v8::Object>,
    id: u32,
    name: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) {
    with_one_byte_str(name, |name_str| {
        host_slot(options).with_dom(|dom| {
            dom.remove_attribute(id as usize, name_str);
        });
    });
}

pub(crate) static INFO_REMOVE_ATTRIBUTE: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_REMOVE_ATTRIBUTE: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_remove_attribute as *const c_void,
    &INFO_REMOVE_ATTRIBUTE.0,
)]);

pub(crate) extern "C" fn fast_has_attribute(
    _recv: v8::Local<v8::Object>,
    id: u32,
    name: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) -> bool {
    with_one_byte_str(name, |name_str| {
        host_slot(options).with_dom(|dom| dom.has_attribute(id as usize, name_str))
    })
}

pub(crate) static INFO_HAS_ATTRIBUTE: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Bool.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_HAS_ATTRIBUTE: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_has_attribute as *const c_void,
    &INFO_HAS_ATTRIBUTE.0,
)]);

pub(crate) extern "C" fn fast_set_text(
    _recv: v8::Local<v8::Object>,
    id: u32,
    text: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) {
    with_one_byte_str(text, |text_str| {
        host_slot(options).with_dom(|dom| {
            dom.set_text(id as usize, text_str);
        });
    });
}

pub(crate) static INFO_SET_TEXT: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_SET_TEXT: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_set_text as *const c_void,
    &INFO_SET_TEXT.0,
)]);

pub(crate) extern "C" fn fast_set_input_value(
    _recv: v8::Local<v8::Object>,
    id: u32,
    val: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) {
    with_one_byte_str(val, |val_str| {
        host_slot(options).with_dom(|dom| {
            dom.set_input_value(id as usize, val_str);
        });
    });
}

pub(crate) static INFO_SET_INPUT_VALUE: SyncCFunctionInfo = SyncCFunctionInfo(CFunctionInfo::new(
    Type::Void.as_info(),
    &[
        Type::V8Value.as_info(),
        Type::Uint32.as_info(),
        Type::SeqOneByteString.as_info(),
        Type::CallbackOptions.as_info(),
    ],
    Int64Representation::Number,
));
pub(crate) static OVERLOADS_SET_INPUT_VALUE: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_set_input_value as *const c_void,
    &INFO_SET_INPUT_VALUE.0,
)]);

pub(crate) extern "C" fn fast_get_element_by_id(
    _recv: v8::Local<v8::Object>,
    target: *const FastApiOneByteString,
    options: &FastApiCallbackOptions,
) -> i32 {
    with_one_byte_str(target, |target_str| {
        host_slot(options).with_dom(|dom| {
            dom.get_element_by_id(target_str)
                .map(|id| id as i32)
                .unwrap_or(-1)
        })
    })
}

pub(crate) static INFO_GET_ELEMENT_BY_ID: SyncCFunctionInfo =
    SyncCFunctionInfo(CFunctionInfo::new(
        Type::Int32.as_info(),
        &[
            Type::V8Value.as_info(),
            Type::SeqOneByteString.as_info(),
            Type::CallbackOptions.as_info(),
        ],
        Int64Representation::Number,
    ));
pub(crate) static OVERLOADS_GET_ELEMENT_BY_ID: SyncOverloads<1> = SyncOverloads([CFunction::new(
    fast_get_element_by_id as *const c_void,
    &INFO_GET_ELEMENT_BY_ID.0,
)]);
