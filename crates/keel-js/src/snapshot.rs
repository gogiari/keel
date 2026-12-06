use crate::fast_api::*;
use crate::native_bridge::{
    cb_clipboard_read_text, cb_clipboard_write_text, cb_close_window, cb_focus_window,
    cb_open_file_dialog, cb_open_window, cb_post_window_message, cb_save_file_dialog,
    cb_set_native_menu,
};
use crate::native_escape::{
    cb_escape_alloc_shared, cb_escape_deflate_async, cb_escape_inflate_async, cb_escape_pool_stats,
    cb_escape_read_file_shared, cb_escape_sha256_async, cb_escape_sha256_sync,
    cb_escape_transform_in_place, cb_escape_write_file_shared,
};
use crate::{
    DOM_PRELUDE_JS, cb_compare_document_position, cb_contains, cb_create_comment,
    cb_create_element, cb_create_element_ns, cb_create_text, cb_get_active_element,
    cb_get_attribute, cb_get_attribute_names, cb_get_child_at, cb_get_child_count, cb_get_client_height,
    cb_get_client_width, cb_get_computed_style, cb_get_element_by_id, cb_get_first_child,
    cb_get_input_value, cb_get_last_child, cb_get_next_sibling, cb_get_node_type, cb_get_parent,
    cb_get_prev_sibling, cb_get_rect_h, cb_get_rect_w, cb_get_rect_x, cb_get_rect_y,
    cb_get_scroll_height, cb_get_scroll_left, cb_get_scroll_top, cb_get_scroll_width,
    cb_get_tag_name, cb_get_text, cb_has_attribute, cb_has_attributes, cb_insert_before,
    cb_is_connected, cb_is_focusable, cb_is_svg, cb_log, cb_mark_wrapped, cb_next_tab_target,
    cb_now_ms, cb_on_wrapper_gc, cb_remove_attribute, cb_remove_child, cb_set_attribute,
    cb_set_focus, cb_set_input_value, cb_set_scroll_offset, cb_set_text, eval_in_scope,
    init_v8_once, install_host_bindings,
};
use std::borrow::Cow;
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::{OnceLock, RwLock};
use v8::{ExternalReference, MapFnTo};

/// Process-wide reader/writer lock matching `rusty_v8`'s own test harness:
/// - Live `V8Runtime` isolates hold a shared read guard (multiple isolates may run concurrently).
/// - `SnapshotCreator` holds an exclusive write guard because V8 snapshot serialization
///   cannot run concurrently with other isolates in the same process.
pub(crate) static V8_PROCESS_LOCK: RwLock<()> = RwLock::new(());

thread_local! {
    pub(crate) static THREAD_LIVE_ISOLATES: Cell<usize> = const { Cell::new(0) };
}

fn acquire_snapshot_write_lock() -> Result<std::sync::RwLockWriteGuard<'static, ()>, String> {
    if THREAD_LIVE_ISOLATES.with(|c| c.get()) > 0 {
        return Err(
            "Cannot invoke V8 SnapshotCreator while a V8Runtime is still alive on the same thread"
                .to_string(),
        );
    }
    Ok(V8_PROCESS_LOCK.write().unwrap_or_else(|e| e.into_inner()))
}

struct SyncExternalReferences(Vec<ExternalReference>);
// SAFETY: All entries are immutable static function pointers and static CFunctionInfo addresses.
unsafe impl Sync for SyncExternalReferences {}
unsafe impl Send for SyncExternalReferences {}

static EXTERNAL_REFS: OnceLock<SyncExternalReferences> = OnceLock::new();

macro_rules! push_fast_refs {
    ($vec:expr, $cb:ident, $fast:ident, $info:ident, $overloads:ident) => {
        $vec.push(ExternalReference {
            function: $cb.map_fn_to(),
        });
        $vec.push(ExternalReference {
            pointer: $fast as *mut c_void,
        });
        $vec.push(ExternalReference {
            type_info: &$info.0 as *const v8::fast_api::CFunctionInfo,
        });
        $vec.push(ExternalReference {
            pointer: $overloads.0.as_ptr() as *mut c_void,
        });
    };
}

macro_rules! push_slow_ref {
    ($vec:expr, $cb:ident) => {
        $vec.push(ExternalReference {
            function: $cb.map_fn_to(),
        });
    };
}

/// Complete, deterministic, null-terminated `ExternalReference` table shared identically by
/// `v8::Isolate::snapshot_creator` and `v8::CreateParams::external_references`.
pub fn external_references() -> &'static [ExternalReference] {
    &EXTERNAL_REFS
        .get_or_init(|| {
            let mut v = Vec::with_capacity(160);

            // Tier 1: numeric Fast API bindings
            push_fast_refs!(v, cb_insert_before, fast_insert_before, INFO_INSERT_BEFORE, OVERLOADS_INSERT_BEFORE);
            push_fast_refs!(v, cb_remove_child, fast_remove_child, INFO_REMOVE_CHILD, OVERLOADS_REMOVE_CHILD);
            push_fast_refs!(v, cb_get_rect_x, fast_get_rect_x, INFO_GET_RECT_X, OVERLOADS_GET_RECT_X);
            push_fast_refs!(v, cb_get_rect_y, fast_get_rect_y, INFO_GET_RECT_Y, OVERLOADS_GET_RECT_Y);
            push_fast_refs!(v, cb_get_rect_w, fast_get_rect_w, INFO_GET_RECT_W, OVERLOADS_GET_RECT_W);
            push_fast_refs!(v, cb_get_rect_h, fast_get_rect_h, INFO_GET_RECT_H, OVERLOADS_GET_RECT_H);
            push_fast_refs!(v, cb_set_focus, fast_set_focus, INFO_SET_FOCUS, OVERLOADS_SET_FOCUS);
            push_fast_refs!(v, cb_get_active_element, fast_get_active_element, INFO_GET_ACTIVE_ELEMENT, OVERLOADS_GET_ACTIVE_ELEMENT);
            push_fast_refs!(v, cb_is_focusable, fast_is_focusable, INFO_IS_FOCUSABLE, OVERLOADS_IS_FOCUSABLE);
            push_fast_refs!(v, cb_next_tab_target, fast_next_tab_target, INFO_NEXT_TAB_TARGET, OVERLOADS_NEXT_TAB_TARGET);
            push_fast_refs!(v, cb_compare_document_position, fast_compare_document_position, INFO_COMPARE_DOCUMENT_POSITION, OVERLOADS_COMPARE_DOCUMENT_POSITION);
            push_fast_refs!(v, cb_now_ms, fast_now_ms, INFO_NOW_MS, OVERLOADS_NOW_MS);

            // Lazy wrapper tree/lifecycle Fast API bindings
            push_fast_refs!(v, cb_get_parent, fast_get_parent, INFO_GET_PARENT, OVERLOADS_GET_PARENT);
            push_fast_refs!(v, cb_get_first_child, fast_get_first_child, INFO_GET_FIRST_CHILD, OVERLOADS_GET_FIRST_CHILD);
            push_fast_refs!(v, cb_get_last_child, fast_get_last_child, INFO_GET_LAST_CHILD, OVERLOADS_GET_LAST_CHILD);
            push_fast_refs!(v, cb_get_next_sibling, fast_get_next_sibling, INFO_GET_NEXT_SIBLING, OVERLOADS_GET_NEXT_SIBLING);
            push_fast_refs!(v, cb_get_prev_sibling, fast_get_prev_sibling, INFO_GET_PREV_SIBLING, OVERLOADS_GET_PREV_SIBLING);
            push_fast_refs!(v, cb_get_node_type, fast_get_node_type, INFO_GET_NODE_TYPE, OVERLOADS_GET_NODE_TYPE);
            push_fast_refs!(v, cb_get_child_count, fast_get_child_count, INFO_GET_CHILD_COUNT, OVERLOADS_GET_CHILD_COUNT);
            push_fast_refs!(v, cb_get_child_at, fast_get_child_at, INFO_GET_CHILD_AT, OVERLOADS_GET_CHILD_AT);
            push_fast_refs!(v, cb_is_connected, fast_is_connected, INFO_IS_CONNECTED, OVERLOADS_IS_CONNECTED);
            push_fast_refs!(v, cb_contains, fast_contains, INFO_CONTAINS, OVERLOADS_CONTAINS);
            push_fast_refs!(v, cb_is_svg, fast_is_svg, INFO_IS_SVG, OVERLOADS_IS_SVG);
            push_fast_refs!(v, cb_has_attributes, fast_has_attributes, INFO_HAS_ATTRIBUTES, OVERLOADS_HAS_ATTRIBUTES);
            push_fast_refs!(v, cb_mark_wrapped, fast_mark_wrapped, INFO_MARK_WRAPPED, OVERLOADS_MARK_WRAPPED);
            push_fast_refs!(v, cb_on_wrapper_gc, fast_on_wrapper_gc, INFO_ON_WRAPPER_GC, OVERLOADS_ON_WRAPPER_GC);

            // Scroll geometry & offset Fast API bindings
            push_fast_refs!(v, cb_get_scroll_left, fast_get_scroll_left, INFO_GET_SCROLL_LEFT, OVERLOADS_GET_SCROLL_LEFT);
            push_fast_refs!(v, cb_get_scroll_top, fast_get_scroll_top, INFO_GET_SCROLL_TOP, OVERLOADS_GET_SCROLL_TOP);
            push_fast_refs!(v, cb_set_scroll_offset, fast_set_scroll_offset, INFO_SET_SCROLL_OFFSET, OVERLOADS_SET_SCROLL_OFFSET);
            push_fast_refs!(v, cb_get_scroll_width, fast_get_scroll_width, INFO_GET_SCROLL_WIDTH, OVERLOADS_GET_SCROLL_WIDTH);
            push_fast_refs!(v, cb_get_scroll_height, fast_get_scroll_height, INFO_GET_SCROLL_HEIGHT, OVERLOADS_GET_SCROLL_HEIGHT);
            push_fast_refs!(v, cb_get_client_width, fast_get_client_width, INFO_GET_CLIENT_WIDTH, OVERLOADS_GET_CLIENT_WIDTH);
            push_fast_refs!(v, cb_get_client_height, fast_get_client_height, INFO_GET_CLIENT_HEIGHT, OVERLOADS_GET_CLIENT_HEIGHT);

            // Tier 2: SeqOneByteString Fast API bindings
            push_fast_refs!(v, cb_create_element, fast_create_element, INFO_CREATE_ELEMENT, OVERLOADS_CREATE_ELEMENT);
            push_fast_refs!(v, cb_create_element_ns, fast_create_element_ns, INFO_CREATE_ELEMENT_NS, OVERLOADS_CREATE_ELEMENT_NS);
            push_fast_refs!(v, cb_create_text, fast_create_text, INFO_CREATE_TEXT, OVERLOADS_CREATE_TEXT);
            push_fast_refs!(v, cb_create_comment, fast_create_comment, INFO_CREATE_COMMENT, OVERLOADS_CREATE_COMMENT);
            push_fast_refs!(v, cb_set_attribute, fast_set_attribute, INFO_SET_ATTRIBUTE, OVERLOADS_SET_ATTRIBUTE);
            push_fast_refs!(v, cb_remove_attribute, fast_remove_attribute, INFO_REMOVE_ATTRIBUTE, OVERLOADS_REMOVE_ATTRIBUTE);
            push_fast_refs!(v, cb_has_attribute, fast_has_attribute, INFO_HAS_ATTRIBUTE, OVERLOADS_HAS_ATTRIBUTE);
            push_fast_refs!(v, cb_set_text, fast_set_text, INFO_SET_TEXT, OVERLOADS_SET_TEXT);
            push_fast_refs!(v, cb_set_input_value, fast_set_input_value, INFO_SET_INPUT_VALUE, OVERLOADS_SET_INPUT_VALUE);
            push_fast_refs!(v, cb_get_element_by_id, fast_get_element_by_id, INFO_GET_ELEMENT_BY_ID, OVERLOADS_GET_ELEMENT_BY_ID);

            // Slow-only callbacks (returning V8 Strings/Arrays or logging)
            push_slow_ref!(v, cb_get_computed_style);
            push_slow_ref!(v, cb_get_attribute);
            push_slow_ref!(v, cb_get_attribute_names);
            push_slow_ref!(v, cb_get_tag_name);
            push_slow_ref!(v, cb_get_text);
            push_slow_ref!(v, cb_get_input_value);
            push_slow_ref!(v, cb_log);

            // Native OS bridge callbacks
            push_slow_ref!(v, cb_clipboard_read_text);
            push_slow_ref!(v, cb_clipboard_write_text);
            push_slow_ref!(v, cb_open_file_dialog);
            push_slow_ref!(v, cb_save_file_dialog);
            push_slow_ref!(v, cb_set_native_menu);
            push_slow_ref!(v, cb_open_window);
            push_slow_ref!(v, cb_close_window);
            push_slow_ref!(v, cb_focus_window);
            push_slow_ref!(v, cb_post_window_message);

            // Rust-Native Escape Hatch callbacks (zero-copy SharedArrayBuffer + OS worker pool)
            push_slow_ref!(v, cb_escape_alloc_shared);
            push_slow_ref!(v, cb_escape_sha256_sync);
            push_slow_ref!(v, cb_escape_sha256_async);
            push_slow_ref!(v, cb_escape_deflate_async);
            push_slow_ref!(v, cb_escape_inflate_async);
            push_slow_ref!(v, cb_escape_read_file_shared);
            push_slow_ref!(v, cb_escape_write_file_shared);
            push_slow_ref!(v, cb_escape_transform_in_place);
            push_slow_ref!(v, cb_escape_pool_stats);

            // Compile-Time AOT Fast Path callbacks & V8 Fast API pointers
            crate::aot_bindings::push_aot_external_references(&mut v);

            // Core Web Platform & HTML Parser callbacks
            crate::web_apis::push_web_api_external_references(&mut v);
            crate::html_parser::push_html_parser_external_references(&mut v);
            crate::canvas2d::push_canvas2d_external_references(&mut v);
            crate::webgpu::push_webgpu_external_references(&mut v);

            // Null terminator so CreateParams::external_references can borrow zero-copy.
            v.push(ExternalReference {
                pointer: std::ptr::null_mut(),
            });
            SyncExternalReferences(v)
        })
        .0
}

/// Magic bytes prepended to every Keel V8 startup snapshot blob.
pub const SNAPSHOT_HEADER_MAGIC: &[u8; 8] = b"KEELSNP1";
/// Total header length in bytes: 8-byte magic + 8-byte little-endian ABI hash.
pub const SNAPSHOT_HEADER_LEN: usize = 16;

/// Deterministic 64-bit ABI hash combining the external reference table size,
/// `DOM_PRELUDE_JS`, `AOT_RUNTIME_JS`, crate version, and V8 version.
/// Any mismatch prevents V8 from deserializing an incompatible snapshot (which
/// would otherwise crash with SIGBUS/SIGSEGV).
pub fn snapshot_abi_hash() -> u64 {
    let mut payload = Vec::with_capacity(
        DOM_PRELUDE_JS.len() + crate::AOT_RUNTIME_JS.len() + 128,
    );
    payload.extend_from_slice(SNAPSHOT_HEADER_MAGIC);
    payload.extend_from_slice(&(external_references().len() as u64).to_le_bytes());
    payload.extend_from_slice(env!("CARGO_PKG_VERSION").as_bytes());
    payload.push(0);
    payload.extend_from_slice(v8::V8::get_version().as_bytes());
    payload.push(0);
    payload.extend_from_slice(DOM_PRELUDE_JS.as_bytes());
    payload.push(0);
    payload.extend_from_slice(crate::AOT_RUNTIME_JS.as_bytes());
    let digest = crate::native_escape::sha256_bytes(&payload);
    u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

pub(crate) fn wrap_snapshot_blob(raw_v8_blob: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(SNAPSHOT_HEADER_LEN + raw_v8_blob.len());
    out.extend_from_slice(SNAPSHOT_HEADER_MAGIC);
    out.extend_from_slice(&snapshot_abi_hash().to_le_bytes());
    out.extend_from_slice(raw_v8_blob);
    out
}

pub(crate) fn unwrap_and_validate_snapshot_slice(data: &[u8]) -> Result<&[u8], String> {
    if data.len() <= SNAPSHOT_HEADER_LEN {
        return Err(format!(
            "V8 snapshot ABI mismatch: snapshot too small ({} bytes, missing KEELSNP1 header)",
            data.len()
        ));
    }
    if &data[..8] != SNAPSHOT_HEADER_MAGIC {
        return Err(
            "V8 snapshot ABI mismatch: missing KEELSNP1 header (legacy or corrupted snapshot)"
                .to_string(),
        );
    }
    let got = u64::from_le_bytes([
        data[8], data[9], data[10], data[11], data[12], data[13], data[14], data[15],
    ]);
    let expected = snapshot_abi_hash();
    if got != expected {
        return Err(format!(
            "V8 snapshot ABI mismatch: expected ABI hash 0x{expected:016x}, got 0x{got:016x} (regenerate snapshot)"
        ));
    }
    Ok(&data[SNAPSHOT_HEADER_LEN..])
}

pub(crate) fn unwrap_and_validate_snapshot_owned(data: Vec<u8>) -> Result<Vec<u8>, String> {
    let raw = unwrap_and_validate_snapshot_slice(&data)?;
    Ok(raw.to_vec())
}

/// Generates the base Keel DOM V8 Startup Snapshot containing all `__keel` host
/// `FunctionTemplate`s (with Fast API overloads) and the pre-compiled `dom-prelude.js`
/// classes and helpers.
pub fn create_base_snapshot() -> Result<Vec<u8>, String> {
    init_v8_once();
    let _guard = acquire_snapshot_write_lock()?;
    let refs = Cow::Borrowed(external_references());
    let mut creator = v8::Isolate::snapshot_creator(Some(refs), None);
    {
        v8::scope!(let handle_scope, &mut creator);
        let ctx = v8::Context::new(handle_scope, Default::default());
        let scope = &mut v8::ContextScope::new(handle_scope, ctx);
        install_host_bindings(scope);
        eval_in_scope(scope, DOM_PRELUDE_JS, "keel://dom-prelude.js")?;
        eval_in_scope(scope, crate::AOT_RUNTIME_JS, "keel://aot-runtime.js")?;
        scope.set_default_context(ctx);
    }
    let blob = creator
        .create_blob(v8::FunctionCodeHandling::Keep)
        .ok_or_else(|| "Failed to create base Keel V8 startup snapshot".to_string())?;
    Ok(wrap_snapshot_blob(&blob))
}

/// Extends an existing base Keel DOM snapshot by pre-evaluating an additional script
/// (such as a React / vendor bundle) via `snapshot_creator_from_existing_snapshot`.
pub fn extend_snapshot(
    base_snapshot: Vec<u8>,
    extra_script: &str,
    filename: &str,
) -> Result<Vec<u8>, String> {
    init_v8_once();
    let raw_base = unwrap_and_validate_snapshot_owned(base_snapshot)?;
    let _guard = acquire_snapshot_write_lock()?;
    let refs = Cow::Borrowed(external_references());
    let mut creator =
        v8::Isolate::snapshot_creator_from_existing_snapshot(raw_base.into(), Some(refs), None);
    {
        v8::scope!(let handle_scope, &mut creator);
        let ctx = v8::Context::new(handle_scope, Default::default());
        let scope = &mut v8::ContextScope::new(handle_scope, ctx);
        eval_in_scope(scope, extra_script, filename)?;
        scope.set_default_context(ctx);
    }
    let blob = creator
        .create_blob(v8::FunctionCodeHandling::Keep)
        .ok_or_else(|| "Failed to create extended V8 startup snapshot".to_string())?;
    Ok(wrap_snapshot_blob(&blob))
}

/// Creates a base DOM snapshot and optionally pre-evaluates an extra vendor script on top.
pub fn create_snapshot_with_optional_vendor(
    vendor: Option<(&str, &str)>,
) -> Result<Vec<u8>, String> {
    let base = create_base_snapshot()?;
    match vendor {
        Some((script, filename)) => extend_snapshot(base, script, filename),
        None => Ok(base),
    }
}
