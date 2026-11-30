use crate::{HostSlot, V8Runtime, format_tc_error};
use keel_dom::{Dom, NodeId};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Options passed to native open/save file dialogs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDialogOptions {
    pub title: Option<String>,
    pub multiple: bool,
    pub directory: bool,
    pub filters: Vec<(String, Vec<String>)>,
    pub default_name: Option<String>,
}

/// Request payload for creating a native OS window or popover window.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenWindowRequest {
    pub url: String,
    pub name: String,
    pub title: String,
    pub width: f32,
    pub height: f32,
    pub x: Option<f32>,
    pub y: Option<f32>,
    pub decorations: bool,
    pub is_popover: bool,
}

impl Default for OpenWindowRequest {
    fn default() -> Self {
        Self {
            url: String::new(),
            name: String::new(),
            title: String::new(),
            width: 800.0,
            height: 600.0,
            x: None,
            y: None,
            decorations: true,
            is_popover: false,
        }
    }
}

/// Specification for an item (or submenu) in the native OS application menu bar.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MenuItemSpec {
    pub id: String,
    pub label: String,
    pub accelerator: Option<String>,
    pub enabled: bool,
    pub submenu: Vec<MenuItemSpec>,
}

/// Kind of OS-level file drag & drop event forwarded into the DOM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragEventKind {
    Enter,
    Over,
    Leave,
    Drop,
}

impl DragEventKind {
    pub fn as_dom_event_type(self) -> &'static str {
        match self {
            Self::Enter => "dragenter",
            Self::Over => "dragover",
            Self::Leave => "dragleave",
            Self::Drop => "drop",
        }
    }
}

/// Pluggable host OS bridge injected by the shell (e.g. `arboard` / `rfd` / `muda` / `winit`).
/// Default headless implementation is [`MemoryNativeHostBridge`].
pub trait NativeHostBridge: Send + Sync {
    fn clipboard_read_text(&self) -> Result<String, String>;
    fn clipboard_write_text(&self, text: &str) -> Result<(), String>;
    fn open_file_dialog(&self, opts: FileDialogOptions) -> Vec<String>;
    fn save_file_dialog(&self, opts: FileDialogOptions) -> Option<String>;
    fn set_native_menu(&self, items: Vec<MenuItemSpec>) -> Result<(), String>;
    fn open_window(&self, req: OpenWindowRequest) -> Result<u64, String>;
    fn close_window(&self, window_id: u64) -> Result<(), String>;
    fn focus_window(&self, window_id: u64) -> Result<(), String>;
    fn post_window_message(&self, target_window_id: u64, payload: String) -> Result<(), String>;
}

/// In-memory [`NativeHostBridge`] used by default in headless/unit tests so V8 execution
/// never touches the real OS clipboard or blocks on native file dialogs.
pub struct MemoryNativeHostBridge {
    clipboard: Mutex<String>,
    open_file_result: Mutex<Vec<String>>,
    save_file_result: Mutex<Option<String>>,
    open_file_calls: Mutex<Vec<FileDialogOptions>>,
    save_file_calls: Mutex<Vec<FileDialogOptions>>,
    menu_items: Mutex<Vec<MenuItemSpec>>,
    next_window_id: AtomicU64,
    opened_windows: Mutex<Vec<(u64, OpenWindowRequest)>>,
    closed_windows: Mutex<Vec<u64>>,
    focused_windows: Mutex<Vec<u64>>,
    posted_messages: Mutex<Vec<(u64, String)>>,
}

impl Default for MemoryNativeHostBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryNativeHostBridge {
    pub fn new() -> Self {
        Self {
            clipboard: Mutex::new(String::new()),
            open_file_result: Mutex::new(Vec::new()),
            save_file_result: Mutex::new(None),
            open_file_calls: Mutex::new(Vec::new()),
            save_file_calls: Mutex::new(Vec::new()),
            menu_items: Mutex::new(Vec::new()),
            next_window_id: AtomicU64::new(1),
            opened_windows: Mutex::new(Vec::new()),
            closed_windows: Mutex::new(Vec::new()),
            focused_windows: Mutex::new(Vec::new()),
            posted_messages: Mutex::new(Vec::new()),
        }
    }

    pub fn set_clipboard_text(&self, text: impl Into<String>) {
        *self.clipboard.lock().unwrap() = text.into();
    }

    pub fn clipboard_text(&self) -> String {
        self.clipboard.lock().unwrap().clone()
    }

    pub fn set_open_file_result(&self, paths: Vec<String>) {
        *self.open_file_result.lock().unwrap() = paths;
    }

    pub fn set_save_file_result(&self, path: Option<String>) {
        *self.save_file_result.lock().unwrap() = path;
    }

    pub fn open_file_calls(&self) -> Vec<FileDialogOptions> {
        self.open_file_calls.lock().unwrap().clone()
    }

    pub fn save_file_calls(&self) -> Vec<FileDialogOptions> {
        self.save_file_calls.lock().unwrap().clone()
    }

    pub fn menu_items(&self) -> Vec<MenuItemSpec> {
        self.menu_items.lock().unwrap().clone()
    }

    pub fn opened_windows(&self) -> Vec<(u64, OpenWindowRequest)> {
        self.opened_windows.lock().unwrap().clone()
    }

    pub fn closed_windows(&self) -> Vec<u64> {
        self.closed_windows.lock().unwrap().clone()
    }

    pub fn focused_windows(&self) -> Vec<u64> {
        self.focused_windows.lock().unwrap().clone()
    }

    pub fn posted_messages(&self) -> Vec<(u64, String)> {
        self.posted_messages.lock().unwrap().clone()
    }
}

impl NativeHostBridge for MemoryNativeHostBridge {
    fn clipboard_read_text(&self) -> Result<String, String> {
        Ok(self.clipboard.lock().unwrap().clone())
    }

    fn clipboard_write_text(&self, text: &str) -> Result<(), String> {
        *self.clipboard.lock().unwrap() = text.to_owned();
        Ok(())
    }

    fn open_file_dialog(&self, opts: FileDialogOptions) -> Vec<String> {
        self.open_file_calls.lock().unwrap().push(opts);
        self.open_file_result.lock().unwrap().clone()
    }

    fn save_file_dialog(&self, opts: FileDialogOptions) -> Option<String> {
        self.save_file_calls.lock().unwrap().push(opts);
        self.save_file_result.lock().unwrap().clone()
    }

    fn set_native_menu(&self, items: Vec<MenuItemSpec>) -> Result<(), String> {
        *self.menu_items.lock().unwrap() = items;
        Ok(())
    }

    fn open_window(&self, req: OpenWindowRequest) -> Result<u64, String> {
        let id = self.next_window_id.fetch_add(1, Ordering::Relaxed);
        self.opened_windows.lock().unwrap().push((id, req));
        Ok(id)
    }

    fn close_window(&self, window_id: u64) -> Result<(), String> {
        self.closed_windows.lock().unwrap().push(window_id);
        Ok(())
    }

    fn focus_window(&self, window_id: u64) -> Result<(), String> {
        self.focused_windows.lock().unwrap().push(window_id);
        Ok(())
    }

    fn post_window_message(&self, target_window_id: u64, payload: String) -> Result<(), String> {
        self.posted_messages
            .lock()
            .unwrap()
            .push((target_window_id, payload));
        Ok(())
    }
}

// ============================================================================
// V8 Native Host Callbacks (Zero-JSON direct value marshaling)
// ============================================================================

fn parse_accept_filters(accept: &str) -> Vec<(String, Vec<String>)> {
    let trimmed = accept.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut exts: Vec<String> = Vec::new();
    for raw_token in trimmed.split(',') {
        let tok = raw_token.trim();
        if tok.is_empty() {
            continue;
        }
        if let Some(ext) = tok.strip_prefix('.') {
            if !ext.is_empty() {
                exts.push(ext.to_ascii_lowercase());
            }
        } else if tok.eq_ignore_ascii_case("image/*") {
            exts.extend(
                ["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico"]
                    .iter()
                    .map(|s| (*s).to_string()),
            );
        } else if tok.eq_ignore_ascii_case("audio/*") {
            exts.extend(
                ["mp3", "wav", "ogg", "flac", "m4a", "aac"]
                    .iter()
                    .map(|s| (*s).to_string()),
            );
        } else if tok.eq_ignore_ascii_case("video/*") {
            exts.extend(
                ["mp4", "webm", "mov", "mkv", "avi"]
                    .iter()
                    .map(|s| (*s).to_string()),
            );
        } else if tok.eq_ignore_ascii_case("text/*") {
            exts.extend(
                ["txt", "md", "csv", "json", "html", "css", "js"]
                    .iter()
                    .map(|s| (*s).to_string()),
            );
        } else if let Some((_, subtype)) = tok.split_once('/') {
            let sub = subtype.trim().to_ascii_lowercase();
            if !sub.is_empty() && sub != "*" {
                let mapped = match sub.as_str() {
                    "plain" => "txt",
                    "svg+xml" => "svg",
                    "javascript" => "js",
                    other => other,
                };
                exts.push(mapped.to_string());
            }
        }
    }
    if exts.is_empty() {
        Vec::new()
    } else {
        vec![("Allowed Files".to_string(), exts)]
    }
}

fn parse_v8_filters(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<v8::Value>,
) -> Vec<(String, Vec<String>)> {
    let Ok(arr) = v8::Local::<v8::Array>::try_from(val) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.length() as usize);
    for i in 0..arr.length() {
        let Some(entry) = arr.get_index(scope, i) else {
            continue;
        };
        if let Ok(pair) = v8::Local::<v8::Array>::try_from(entry) {
            let name = pair
                .get_index(scope, 0)
                .map(|v| v.to_rust_string_lossy(scope))
                .unwrap_or_default();
            let mut exts = Vec::new();
            if let Some(ext_val) = pair.get_index(scope, 1) {
                if let Ok(ext_arr) = v8::Local::<v8::Array>::try_from(ext_val) {
                    for j in 0..ext_arr.length() {
                        if let Some(ev) = ext_arr.get_index(scope, j) {
                            let s = ev.to_rust_string_lossy(scope);
                            let clean = s.trim().trim_start_matches('.');
                            if !clean.is_empty() {
                                exts.push(clean.to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
            if !name.is_empty() || !exts.is_empty() {
                out.push((name, exts));
            }
        } else if let Ok(obj) = v8::Local::<v8::Object>::try_from(entry) {
            let k_name = v8::String::new(scope, "name").unwrap();
            let k_exts = v8::String::new(scope, "extensions").unwrap();
            let name = obj
                .get(scope, k_name.into())
                .filter(|v| !v.is_null_or_undefined())
                .map(|v| v.to_rust_string_lossy(scope))
                .unwrap_or_default();
            let mut exts = Vec::new();
            if let Some(ext_val) = obj.get(scope, k_exts.into()) {
                if let Ok(ext_arr) = v8::Local::<v8::Array>::try_from(ext_val) {
                    for j in 0..ext_arr.length() {
                        if let Some(ev) = ext_arr.get_index(scope, j) {
                            let s = ev.to_rust_string_lossy(scope);
                            let clean = s.trim().trim_start_matches('.');
                            if !clean.is_empty() {
                                exts.push(clean.to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
            if !name.is_empty() || !exts.is_empty() {
                out.push((name, exts));
            }
        }
    }
    out
}

fn parse_v8_menu_items(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<v8::Value>,
) -> Vec<MenuItemSpec> {
    let Ok(arr) = v8::Local::<v8::Array>::try_from(val) else {
        return Vec::new();
    };
    let k_id = v8::String::new(scope, "id").unwrap();
    let k_label = v8::String::new(scope, "label").unwrap();
    let k_accel = v8::String::new(scope, "accelerator").unwrap();
    let k_enabled = v8::String::new(scope, "enabled").unwrap();
    let k_submenu = v8::String::new(scope, "submenu").unwrap();

    let mut out = Vec::with_capacity(arr.length() as usize);
    for i in 0..arr.length() {
        let Some(item_val) = arr.get_index(scope, i) else {
            continue;
        };
        let Ok(obj) = v8::Local::<v8::Object>::try_from(item_val) else {
            continue;
        };
        let id = obj
            .get(scope, k_id.into())
            .filter(|v| !v.is_null_or_undefined())
            .map(|v| v.to_rust_string_lossy(scope))
            .unwrap_or_default();
        let label = obj
            .get(scope, k_label.into())
            .filter(|v| !v.is_null_or_undefined())
            .map(|v| v.to_rust_string_lossy(scope))
            .unwrap_or_default();
        let accelerator = obj
            .get(scope, k_accel.into())
            .filter(|v| !v.is_null_or_undefined())
            .map(|v| v.to_rust_string_lossy(scope))
            .filter(|s| !s.is_empty());
        let enabled = obj
            .get(scope, k_enabled.into())
            .filter(|v| !v.is_undefined())
            .map(|v| v.boolean_value(scope))
            .unwrap_or(true);
        let submenu = obj
            .get(scope, k_submenu.into())
            .filter(|v| v.is_array())
            .map(|v| parse_v8_menu_items(scope, v))
            .unwrap_or_default();
        out.push(MenuItemSpec {
            id,
            label,
            accelerator,
            enabled,
            submenu,
        });
    }
    out
}

pub(crate) fn cb_clipboard_read_text(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let host = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_host
        .borrow()
        .clone();
    let text = host.clipboard_read_text().unwrap_or_default();
    let s = v8::String::new(scope, &text).unwrap();
    rv.set(s.into());
}

pub(crate) fn cb_clipboard_write_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let text = args.get(0).to_rust_string_lossy(scope);
    let host = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_host
        .borrow()
        .clone();
    rv.set_bool(host.clipboard_write_text(&text).is_ok());
}

pub(crate) fn cb_open_file_dialog(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let multiple = args.get(0).boolean_value(scope);
    let directory = args.get(1).boolean_value(scope);
    let title_val = args.get(2);
    let title = if title_val.is_null_or_undefined() {
        None
    } else {
        let s = title_val.to_rust_string_lossy(scope);
        if s.is_empty() { None } else { Some(s) }
    };
    let filters_arg = args.get(4);
    let filters = if filters_arg.is_array() {
        parse_v8_filters(scope, filters_arg)
    } else {
        let accept_val = args.get(3);
        if accept_val.is_null_or_undefined() {
            Vec::new()
        } else {
            parse_accept_filters(&accept_val.to_rust_string_lossy(scope))
        }
    };
    let opts = FileDialogOptions {
        title,
        multiple,
        directory,
        filters,
        default_name: None,
    };
    let host = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_host
        .borrow()
        .clone();
    let paths = host.open_file_dialog(opts);
    let arr = v8::Array::new(scope, paths.len() as i32);
    for (i, p) in paths.iter().enumerate() {
        let s = v8::String::new(scope, p).unwrap();
        arr.set_index(scope, i as u32, s.into());
    }
    rv.set(arr.into());
}

pub(crate) fn cb_save_file_dialog(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let title_val = args.get(0);
    let title = if title_val.is_null_or_undefined() {
        None
    } else {
        let s = title_val.to_rust_string_lossy(scope);
        if s.is_empty() { None } else { Some(s) }
    };
    let default_val = args.get(1);
    let default_name = if default_val.is_null_or_undefined() {
        None
    } else {
        let s = default_val.to_rust_string_lossy(scope);
        if s.is_empty() { None } else { Some(s) }
    };
    let filters_arg = args.get(2);
    let filters = if filters_arg.is_array() {
        parse_v8_filters(scope, filters_arg)
    } else if filters_arg.is_string() {
        parse_accept_filters(&filters_arg.to_rust_string_lossy(scope))
    } else {
        Vec::new()
    };
    let opts = FileDialogOptions {
        title,
        multiple: false,
        directory: false,
        filters,
        default_name,
    };
    let host = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_host
        .borrow()
        .clone();
    match host.save_file_dialog(opts) {
        Some(path) => {
            let s = v8::String::new(scope, &path).unwrap();
            rv.set(s.into());
        }
        None => rv.set_null(),
    }
}

pub(crate) fn cb_set_native_menu(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let items = parse_v8_menu_items(scope, args.get(0));
    let host = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_host
        .borrow()
        .clone();
    rv.set_bool(host.set_native_menu(items).is_ok());
}

pub(crate) fn cb_open_window(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let url = args.get(0).to_rust_string_lossy(scope);
    let name = args.get(1).to_rust_string_lossy(scope);
    let title = args.get(2).to_rust_string_lossy(scope);
    let width = args.get(3).number_value(scope).unwrap_or(800.0) as f32;
    let height = args.get(4).number_value(scope).unwrap_or(600.0) as f32;
    let has_pos = args.get(5).boolean_value(scope);
    let x = if has_pos {
        Some(args.get(6).number_value(scope).unwrap_or(0.0) as f32)
    } else {
        None
    };
    let y = if has_pos {
        Some(args.get(7).number_value(scope).unwrap_or(0.0) as f32)
    } else {
        None
    };
    let decorations = if args.get(8).is_undefined() {
        true
    } else {
        args.get(8).boolean_value(scope)
    };
    let is_popover = args.get(9).boolean_value(scope);

    let req = OpenWindowRequest {
        url,
        name,
        title,
        width,
        height,
        x,
        y,
        decorations,
        is_popover,
    };
    let host = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_host
        .borrow()
        .clone();
    match host.open_window(req) {
        Ok(id) => rv.set_double(id as f64),
        Err(_) => rv.set_double(-1.0),
    }
}

pub(crate) fn cb_close_window(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).number_value(scope).unwrap_or(0.0).max(0.0) as u64;
    let host = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_host
        .borrow()
        .clone();
    rv.set_bool(host.close_window(id).is_ok());
}

pub(crate) fn cb_focus_window(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).number_value(scope).unwrap_or(0.0).max(0.0) as u64;
    let host = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_host
        .borrow()
        .clone();
    rv.set_bool(host.focus_window(id).is_ok());
}

pub(crate) fn cb_post_window_message(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).number_value(scope).unwrap_or(0.0).max(0.0) as u64;
    let payload = args.get(1).to_rust_string_lossy(scope);
    let host = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_host
        .borrow()
        .clone();
    rv.set_bool(host.post_window_message(id, payload).is_ok());
}

// ============================================================================
// Rust -> V8 Event & State Dispatch Helpers
// ============================================================================

pub(crate) fn dispatch_clipboard_shortcut(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    action: &str,
) -> Result<(), String> {
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelDispatchClipboardShortcut").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelDispatchClipboardShortcut missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let vaction = v8::String::new(tc, action).unwrap().into();
        let recv = v8::undefined(tc).into();
        if func.call(tc, recv, &[vaction]).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}

pub(crate) fn set_color_scheme(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    dark: bool,
) -> Result<(), String> {
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelSetColorScheme").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelSetColorScheme missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let vdark = v8::Boolean::new(tc, dark).into();
        let recv = v8::undefined(tc).into();
        if func.call(tc, recv, &[vdark]).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}

pub(crate) fn dispatch_file_drag(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    kind: DragEventKind,
    target_id: NodeId,
    paths: &[String],
    x: f32,
    y: f32,
) -> Result<(), String> {
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelDispatchFileDrag").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelDispatchFileDrag missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let vtype = v8::String::new(tc, kind.as_dom_event_type()).unwrap().into();
        let vtarget = v8::Number::new(tc, target_id as f64).into();
        let arr = v8::Array::new(tc, paths.len() as i32);
        for (i, p) in paths.iter().enumerate() {
            let s = v8::String::new(tc, p).unwrap();
            arr.set_index(tc, i as u32, s.into());
        }
        let vx = v8::Number::new(tc, x as f64).into();
        let vy = v8::Number::new(tc, y as f64).into();
        let recv = v8::undefined(tc).into();
        if func
            .call(tc, recv, &[vtype, vtarget, arr.into(), vx, vy])
            .is_none()
        {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}

pub(crate) fn dispatch_menu_action(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    action_id: &str,
) -> Result<(), String> {
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelDispatchMenuAction").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelDispatchMenuAction missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let vid = v8::String::new(tc, action_id).unwrap().into();
        let recv = v8::undefined(tc).into();
        if func.call(tc, recv, &[vid]).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}

pub(crate) fn dispatch_window_message(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    source_window_id: u64,
    payload: &str,
) -> Result<(), String> {
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelDispatchWindowMessage").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelDispatchWindowMessage missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let vsrc = v8::Number::new(tc, source_window_id as f64).into();
        let vpayload = v8::String::new(tc, payload).unwrap().into();
        let recv = v8::undefined(tc).into();
        if func.call(tc, recv, &[vsrc, vpayload]).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}

pub(crate) fn notify_window_closed(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    window_id: u64,
) -> Result<(), String> {
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelNotifyWindowClosed").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelNotifyWindowClosed missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let vid = v8::Number::new(tc, window_id as f64).into();
        let recv = v8::undefined(tc).into();
        if func.call(tc, recv, &[vid]).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}
