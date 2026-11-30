//! OS Native Integration (`arboard` clipboard, `rfd` file dialogs, `muda` native menu bar)
//! and `ShellNativeHostBridge` implementing `keel_js::NativeHostBridge`.
//!
//! Thread-safety contract:
//! - Engine Threads invoke `NativeHostBridge` methods synchronously from V8 callbacks.
//! - Clipboard (`arboard`) is protected by a single shared `Mutex` with graceful fallback to an
//!   in-memory buffer when headless/CI or clipboard is empty/unavailable.
//! - File dialogs (`rfd`) and native menus (`muda`) MUST run on the Main Thread on macOS
//!   (AppKit `NSOpenPanel`/`NSSavePanel` and `NSMenu` enforce main-thread execution).
//!   `ShellNativeHostBridge` dispatches them via `ShellSink` (`EventLoopProxy`) and awaits a
//!   `SyncSender` reply without ever deadlocking the Main Thread.
//! - Headless/unit tests can inject `MemoryClipboard` + `MockFileDialogRunner` so tests never
//!   touch the real OS clipboard or pop up modal dialogs.

use crate::compositor_loop::{ShellEvent, ShellSink};
use keel_js::{FileDialogOptions, MenuItemSpec, NativeHostBridge, OpenWindowRequest};
use muda::accelerator::Accelerator;
use muda::{AboutMetadata, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use std::sync::{Arc, Mutex, mpsc};
use winit::event_loop::EventLoopProxy;

// ============================================================================
// Clipboard Backend (`arboard 3.7` + graceful in-memory fallback)
// ============================================================================

pub trait ClipboardBackend: Send + Sync {
    fn read_text(&self) -> Result<String, String>;
    fn write_text(&self, text: &str) -> Result<(), String>;
}

struct SystemClipboardState {
    clipboard: Option<arboard::Clipboard>,
    fallback: String,
    initialized: bool,
}

/// Real OS clipboard backed by `arboard::Clipboard`, falling back gracefully to an in-memory
/// buffer when running headless/CI or if the OS clipboard is empty or temporarily unavailable.
pub struct SystemClipboard {
    inner: Mutex<SystemClipboardState>,
}

impl SystemClipboard {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SystemClipboardState {
                clipboard: None,
                fallback: String::new(),
                initialized: false,
            }),
        }
    }

    fn ensure_init(state: &mut SystemClipboardState) {
        if !state.initialized {
            state.initialized = true;
            state.clipboard = arboard::Clipboard::new().ok();
        }
    }
}

impl Default for SystemClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardBackend for SystemClipboard {
    fn read_text(&self) -> Result<String, String> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::ensure_init(&mut state);
        if let Some(cb) = state.clipboard.as_mut() {
            match cb.get_text() {
                Ok(text) => return Ok(text),
                Err(arboard::Error::ContentNotAvailable) => return Ok(String::new()),
                Err(_) => {
                    // Graceful fallback to in-memory buffer; never panic on unavailable clipboard.
                }
            }
        }
        Ok(state.fallback.clone())
    }

    fn write_text(&self, text: &str) -> Result<(), String> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.fallback = text.to_owned();
        Self::ensure_init(&mut state);
        if let Some(cb) = state.clipboard.as_mut() {
            let _ = cb.set_text(text.to_owned());
        }
        Ok(())
    }
}

/// Pure in-memory clipboard for headless runs and deterministic tests.
#[cfg_attr(not(test), allow(dead_code))]
pub struct MemoryClipboard {
    buf: Mutex<String>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl MemoryClipboard {
    pub fn new() -> Self {
        Self {
            buf: Mutex::new(String::new()),
        }
    }

    pub fn set(&self, text: impl Into<String>) {
        *self.buf.lock().unwrap_or_else(|e| e.into_inner()) = text.into();
    }

    pub fn get(&self) -> String {
        self.buf.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Default for MemoryClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardBackend for MemoryClipboard {
    fn read_text(&self) -> Result<String, String> {
        Ok(self.buf.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    fn write_text(&self, text: &str) -> Result<(), String> {
        *self.buf.lock().unwrap_or_else(|e| e.into_inner()) = text.to_owned();
        Ok(())
    }
}

// ============================================================================
// File Dialog Backend (`rfd 0.17` on Main Thread + mockable trait for tests)
// ============================================================================

pub trait FileDialogRunner: Send + Sync {
    fn open_file_dialog(&self, opts: &FileDialogOptions) -> Vec<String>;
    fn save_file_dialog(&self, opts: &FileDialogOptions) -> Option<String>;
}

/// Builds a configured `rfd::FileDialog` from `FileDialogOptions`.
fn configure_rfd_dialog(opts: &FileDialogOptions) -> rfd::FileDialog {
    let mut dlg = rfd::FileDialog::new();
    if let Some(ref title) = opts.title
        && !title.is_empty()
    {
        dlg = dlg.set_title(title);
    }
    if let Some(ref name) = opts.default_name
        && !name.is_empty()
    {
        dlg = dlg.set_file_name(name);
    }
    for (name, exts) in &opts.filters {
        if !exts.is_empty() {
            let ext_refs: Vec<&str> = exts.iter().map(String::as_str).collect();
            let filter_name = if name.is_empty() {
                "Files"
            } else {
                name.as_str()
            };
            dlg = dlg.add_filter(filter_name, &ext_refs);
        }
    }
    dlg
}

/// Executes a real native open file/folder dialog (`NSOpenPanel` on macOS).
/// MUST only be invoked on the Main Thread in windowed mode.
pub fn run_rfd_open_dialog(opts: &FileDialogOptions) -> Vec<String> {
    let dlg = configure_rfd_dialog(opts);
    match (opts.directory, opts.multiple) {
        (true, true) => dlg
            .pick_folders()
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        (true, false) => dlg
            .pick_folder()
            .map(|p| vec![p.to_string_lossy().into_owned()])
            .unwrap_or_default(),
        (false, true) => dlg
            .pick_files()
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        (false, false) => dlg
            .pick_file()
            .map(|p| vec![p.to_string_lossy().into_owned()])
            .unwrap_or_default(),
    }
}

/// Executes a real native save file dialog (`NSSavePanel` on macOS).
/// MUST only be invoked on the Main Thread in windowed mode.
pub fn run_rfd_save_dialog(opts: &FileDialogOptions) -> Option<String> {
    let dlg = configure_rfd_dialog(opts);
    dlg.save_file().map(|p| p.to_string_lossy().into_owned())
}

/// Production `rfd` runner for windowed Main Thread execution.
#[allow(dead_code)]
pub struct RfdFileDialogRunner;

impl FileDialogRunner for RfdFileDialogRunner {
    fn open_file_dialog(&self, opts: &FileDialogOptions) -> Vec<String> {
        run_rfd_open_dialog(opts)
    }

    fn save_file_dialog(&self, opts: &FileDialogOptions) -> Option<String> {
        run_rfd_save_dialog(opts)
    }
}

/// Deterministic mock file dialog runner for headless runs and unit/integration tests.
#[cfg_attr(not(test), allow(dead_code))]
pub struct MockFileDialogRunner {
    open_result: Mutex<Vec<String>>,
    save_result: Mutex<Option<String>>,
    open_calls: Mutex<Vec<FileDialogOptions>>,
    save_calls: Mutex<Vec<FileDialogOptions>>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl MockFileDialogRunner {
    pub fn new(open_result: Vec<String>, save_result: Option<String>) -> Self {
        Self {
            open_result: Mutex::new(open_result),
            save_result: Mutex::new(save_result),
            open_calls: Mutex::new(Vec::new()),
            save_calls: Mutex::new(Vec::new()),
        }
    }

    pub fn open_calls(&self) -> Vec<FileDialogOptions> {
        self.open_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn save_calls(&self) -> Vec<FileDialogOptions> {
        self.save_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl FileDialogRunner for MockFileDialogRunner {
    fn open_file_dialog(&self, opts: &FileDialogOptions) -> Vec<String> {
        self.open_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(opts.clone());
        self.open_result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn save_file_dialog(&self, opts: &FileDialogOptions) -> Option<String> {
        self.save_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(opts.clone());
        self.save_result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

// ============================================================================
// Native Menu Bar (`muda 0.17`)
// ============================================================================

pub const MENU_ID_APP_ABOUT: &str = "app.about";
pub const MENU_ID_APP_QUIT: &str = "app.quit";
pub const MENU_ID_FILE_NEW_WINDOW: &str = "file.new_window";
pub const MENU_ID_FILE_OPEN: &str = "file.open";
pub const MENU_ID_FILE_CLOSE_WINDOW: &str = "file.close_window";
pub const MENU_ID_EDIT_CUT: &str = "edit.cut";
pub const MENU_ID_EDIT_COPY: &str = "edit.copy";
pub const MENU_ID_EDIT_PASTE: &str = "edit.paste";
pub const MENU_ID_EDIT_SELECT_ALL: &str = "edit.selectAll";
pub const MENU_ID_WINDOW_MINIMIZE: &str = "window.minimize";

fn item_spec(id: &str, label: &str, accelerator: Option<&str>) -> MenuItemSpec {
    MenuItemSpec {
        id: id.to_string(),
        label: label.to_string(),
        accelerator: accelerator.map(str::to_string),
        enabled: true,
        submenu: Vec::new(),
    }
}

fn separator_spec() -> MenuItemSpec {
    MenuItemSpec {
        id: "---".to_string(),
        label: String::new(),
        accelerator: None,
        enabled: true,
        submenu: Vec::new(),
    }
}

fn submenu_spec(id: &str, label: &str, submenu: Vec<MenuItemSpec>) -> MenuItemSpec {
    MenuItemSpec {
        id: id.to_string(),
        label: label.to_string(),
        accelerator: None,
        enabled: true,
        submenu,
    }
}

/// Builds the standard macOS/desktop application menu bar specification:
/// App (About/Quit), File (New Window/Open File/Close Window),
/// Edit (Cut/Copy/Paste/Select All), Window (Minimize).
pub fn default_menu_specs(app_name: &str) -> Vec<MenuItemSpec> {
    let app_label = if app_name.trim().is_empty() {
        "Keel"
    } else {
        app_name
    };
    vec![
        submenu_spec(
            "app",
            app_label,
            vec![
                item_spec(MENU_ID_APP_ABOUT, &format!("About {app_label}"), None),
                separator_spec(),
                item_spec(
                    MENU_ID_APP_QUIT,
                    &format!("Quit {app_label}"),
                    Some("CmdOrCtrl+Q"),
                ),
            ],
        ),
        submenu_spec(
            "file",
            "File",
            vec![
                item_spec(MENU_ID_FILE_NEW_WINDOW, "New Window", Some("CmdOrCtrl+N")),
                item_spec(MENU_ID_FILE_OPEN, "Open File…", Some("CmdOrCtrl+O")),
                separator_spec(),
                item_spec(
                    MENU_ID_FILE_CLOSE_WINDOW,
                    "Close Window",
                    Some("CmdOrCtrl+W"),
                ),
            ],
        ),
        submenu_spec(
            "edit",
            "Edit",
            vec![
                item_spec(MENU_ID_EDIT_CUT, "Cut", Some("CmdOrCtrl+X")),
                item_spec(MENU_ID_EDIT_COPY, "Copy", Some("CmdOrCtrl+C")),
                item_spec(MENU_ID_EDIT_PASTE, "Paste", Some("CmdOrCtrl+V")),
                separator_spec(),
                item_spec(MENU_ID_EDIT_SELECT_ALL, "Select All", Some("CmdOrCtrl+A")),
            ],
        ),
        submenu_spec(
            "window",
            "Window",
            vec![item_spec(
                MENU_ID_WINDOW_MINIMIZE,
                "Minimize",
                Some("CmdOrCtrl+M"),
            )],
        ),
    ]
}

/// Normalizes custom JS `setMenu(items)` specs so macOS always retains a valid leading App menu
/// (empty `custom` restores the full default menu bar).
pub fn merge_custom_menu_specs(app_name: &str, custom: Vec<MenuItemSpec>) -> Vec<MenuItemSpec> {
    if custom.is_empty() {
        return default_menu_specs(app_name);
    }
    let has_app_menu = custom
        .first()
        .is_some_and(|first| first.id.eq_ignore_ascii_case("app") && !first.submenu.is_empty());
    if has_app_menu {
        custom
    } else {
        let mut out = Vec::with_capacity(custom.len() + 1);
        if let Some(app_menu) = default_menu_specs(app_name).into_iter().next() {
            out.push(app_menu);
        }
        out.extend(custom);
        out
    }
}

/// Parses a human-friendly shortcut string (e.g. `"CmdOrCtrl+C"`, `"Meta+Shift+K"`, `"Ctrl+O"`)
/// into a `muda::accelerator::Accelerator`. Pure Rust; safe on any thread.
pub fn parse_accelerator(raw: &str) -> Option<Accelerator> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(accel) = trimmed.parse::<Accelerator>() {
        return Some(accel);
    }
    // Normalize web-style `Meta` -> `Cmd` for convenience.
    let normalized = trimmed
        .split('+')
        .map(|tok| {
            let t = tok.trim();
            if t.eq_ignore_ascii_case("meta") {
                "Cmd"
            } else {
                t
            }
        })
        .collect::<Vec<_>>()
        .join("+");
    normalized.parse::<Accelerator>().ok()
}

/// Maps built-in Edit menu IDs to clipboard action names understood by `keel-js`.
pub fn clipboard_action_for_menu_id(id: &str) -> Option<&'static str> {
    match id {
        MENU_ID_EDIT_CUT => Some("cut"),
        MENU_ID_EDIT_COPY => Some("copy"),
        MENU_ID_EDIT_PASTE => Some("paste"),
        MENU_ID_EDIT_SELECT_ALL => Some("selectAll"),
        _ => None,
    }
}

fn is_separator(spec: &MenuItemSpec) -> bool {
    spec.id == "---" || spec.id == "separator" || spec.label == "-" || spec.label == "---"
}

fn append_spec_to_submenu(submenu: &Submenu, spec: &MenuItemSpec) -> Result<(), String> {
    if is_separator(spec) {
        submenu
            .append(&PredefinedMenuItem::separator())
            .map_err(|e| format!("append separator failed: {e}"))?;
        return Ok(());
    }
    if !spec.submenu.is_empty() {
        let child = Submenu::with_id(spec.id.as_str(), spec.label.as_str(), spec.enabled);
        for nested in &spec.submenu {
            append_spec_to_submenu(&child, nested)?;
        }
        submenu
            .append(&child)
            .map_err(|e| format!("append submenu '{}' failed: {e}", spec.label))?;
        return Ok(());
    }
    if spec.id == MENU_ID_APP_ABOUT {
        let about = PredefinedMenuItem::about(
            Some(spec.label.as_str()),
            Some(AboutMetadata {
                name: Some("Keel".to_string()),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
                ..Default::default()
            }),
        );
        submenu
            .append(&about)
            .map_err(|e| format!("append about item failed: {e}"))?;
        return Ok(());
    }
    let accel = spec
        .accelerator
        .as_deref()
        .and_then(parse_accelerator);
    let item = MenuItem::with_id(spec.id.as_str(), spec.label.as_str(), spec.enabled, accel);
    submenu
        .append(&item)
        .map_err(|e| format!("append menu item '{}' failed: {e}", spec.id))
}

/// Builds a live `muda::Menu` from `MenuItemSpec` trees.
/// MUST ONLY be called on the Main Thread in windowed mode (macOS `NSMenu` asserts main thread).
pub fn build_muda_menu(specs: &[MenuItemSpec]) -> Result<Menu, String> {
    let menu = Menu::new();
    for spec in specs {
        if is_separator(spec) {
            continue;
        }
        if !spec.submenu.is_empty() {
            let sub = Submenu::with_id(spec.id.as_str(), spec.label.as_str(), spec.enabled);
            for child in &spec.submenu {
                append_spec_to_submenu(&sub, child)?;
            }
            menu.append(&sub)
                .map_err(|e| format!("append top-level submenu '{}' failed: {e}", spec.label))?;
        } else {
            let accel = spec.accelerator.as_deref().and_then(parse_accelerator);
            let item =
                MenuItem::with_id(spec.id.as_str(), spec.label.as_str(), spec.enabled, accel);
            menu.append(&item)
                .map_err(|e| format!("append top-level item '{}' failed: {e}", spec.id))?;
        }
    }
    Ok(menu)
}

/// Attaches the `muda::Menu` as the native application menu bar on macOS.
/// MUST ONLY be called in windowed mode on the Main Thread (never in headless/offscreen/tests!).
pub fn install_native_menu(menu: &Menu) {
    #[cfg(target_os = "macos")]
    {
        menu.init_for_nsapp();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = menu;
    }
}

/// Registers the global `muda::MenuEvent` handler to forward activations into `EventLoopProxy`.
/// Call once in windowed mode before installing the native menu bar.
pub fn install_menu_event_handler(proxy: EventLoopProxy<ShellEvent>) {
    MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
        let _ = proxy.send_event(ShellEvent::MenuEvent(ev.id().0.clone()));
    }));
}

// ============================================================================
// ShellNativeHostBridge (`impl keel_js::NativeHostBridge`)
// ============================================================================

/// Production & testable `NativeHostBridge` connecting an Engine Thread's V8 runtime
/// to the shell's clipboard, file dialogs, native menu bar, and multi-window router.
pub struct ShellNativeHostBridge {
    window_id: u64,
    clipboard: Arc<dyn ClipboardBackend>,
    sink: ShellSink,
    file_dialog_override: Option<Arc<dyn FileDialogRunner>>,
}

impl ShellNativeHostBridge {
    /// Creates a windowed-mode bridge: `arboard` clipboard + Main-Thread `rfd` / `muda` / `winit`
    /// dispatch via `ShellSink`.
    pub fn new(window_id: u64, clipboard: Arc<dyn ClipboardBackend>, sink: ShellSink) -> Self {
        Self {
            window_id,
            clipboard,
            sink,
            file_dialog_override: None,
        }
    }

    /// Creates a bridge with an explicit `FileDialogRunner` override (e.g. `MockFileDialogRunner`)
    /// so headless runs and unit/integration tests never pop up OS modal dialogs.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_file_dialog_runner(
        window_id: u64,
        clipboard: Arc<dyn ClipboardBackend>,
        sink: ShellSink,
        runner: Arc<dyn FileDialogRunner>,
    ) -> Self {
        Self {
            window_id,
            clipboard,
            sink,
            file_dialog_override: Some(runner),
        }
    }
}

impl NativeHostBridge for ShellNativeHostBridge {
    fn clipboard_read_text(&self) -> Result<String, String> {
        self.clipboard.read_text()
    }

    fn clipboard_write_text(&self, text: &str) -> Result<(), String> {
        self.clipboard.write_text(text)
    }

    fn open_file_dialog(&self, opts: FileDialogOptions) -> Vec<String> {
        if let Some(ref runner) = self.file_dialog_override {
            return runner.open_file_dialog(&opts);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        if !self.sink.send(ShellEvent::OpenFileDialog {
            window_id: self.window_id,
            opts,
            reply: tx,
        }) {
            return Vec::new();
        }
        rx.recv().unwrap_or_default()
    }

    fn save_file_dialog(&self, opts: FileDialogOptions) -> Option<String> {
        if let Some(ref runner) = self.file_dialog_override {
            return runner.save_file_dialog(&opts);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        if !self.sink.send(ShellEvent::SaveFileDialog {
            window_id: self.window_id,
            opts,
            reply: tx,
        }) {
            return None;
        }
        rx.recv().ok().flatten()
    }

    fn set_native_menu(&self, items: Vec<MenuItemSpec>) -> Result<(), String> {
        if self.sink.send(ShellEvent::SetNativeMenu {
            window_id: self.window_id,
            items,
        }) {
            Ok(())
        } else {
            Err("shell event loop closed".to_string())
        }
    }

    fn open_window(&self, req: OpenWindowRequest) -> Result<u64, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        if !self.sink.send(ShellEvent::OpenWindow {
            opener_window_id: self.window_id,
            req,
            reply: tx,
        }) {
            return Err("shell event loop closed".to_string());
        }
        rx.recv()
            .map_err(|_| "shell dropped open_window reply".to_string())?
    }

    fn close_window(&self, window_id: u64) -> Result<(), String> {
        if self.sink.send(ShellEvent::CloseWindow { window_id }) {
            Ok(())
        } else {
            Err("shell event loop closed".to_string())
        }
    }

    fn focus_window(&self, window_id: u64) -> Result<(), String> {
        if self.sink.send(ShellEvent::FocusWindow { window_id }) {
            Ok(())
        } else {
            Err("shell event loop closed".to_string())
        }
    }

    fn post_window_message(&self, target_window_id: u64, payload: String) -> Result<(), String> {
        if self.sink.send(ShellEvent::PostWindowMessage {
            source_window_id: self.window_id,
            target_window_id,
            payload,
        }) {
            Ok(())
        } else {
            Err("shell event loop closed".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muda::accelerator::{CMD_OR_CTRL, Code};

    #[test]
    fn default_menu_specs_and_accelerator_parsing_are_valid() {
        let specs = default_menu_specs("Keel Studio");
        assert_eq!(specs.len(), 4);
        assert_eq!(specs[0].id, "app");
        assert_eq!(specs[0].label, "Keel Studio");
        assert_eq!(specs[1].id, "file");
        assert_eq!(specs[2].id, "edit");
        assert_eq!(specs[3].id, "window");

        // Verify all declared accelerators parse cleanly into `muda::accelerator::Accelerator`.
        let mut parsed_count = 0usize;
        for menu in &specs {
            for item in &menu.submenu {
                if let Some(ref accel_str) = item.accelerator {
                    let parsed = parse_accelerator(accel_str)
                        .unwrap_or_else(|| panic!("failed to parse accelerator '{accel_str}'"));
                    assert_eq!(parsed.modifiers(), CMD_OR_CTRL);
                    parsed_count += 1;
                }
            }
        }
        assert!(parsed_count >= 8);

        let copy_accel = parse_accelerator("CmdOrCtrl+C").expect("CmdOrCtrl+C");
        assert_eq!(copy_accel.key(), Code::KeyC);
        assert_eq!(copy_accel.modifiers(), CMD_OR_CTRL);

        let meta_accel = parse_accelerator("Meta+K").expect("Meta+K");
        assert_eq!(meta_accel.key(), Code::KeyK);

        assert_eq!(clipboard_action_for_menu_id(MENU_ID_EDIT_COPY), Some("copy"));
        assert_eq!(clipboard_action_for_menu_id(MENU_ID_EDIT_CUT), Some("cut"));
        assert_eq!(clipboard_action_for_menu_id(MENU_ID_EDIT_PASTE), Some("paste"));
        assert_eq!(
            clipboard_action_for_menu_id(MENU_ID_EDIT_SELECT_ALL),
            Some("selectAll")
        );
        assert_eq!(clipboard_action_for_menu_id("file.custom"), None);
    }

    #[test]
    fn merge_custom_menu_specs_preserves_app_menu_and_restores_default_on_empty() {
        let restored = merge_custom_menu_specs("MyApp", Vec::new());
        assert_eq!(restored.len(), 4);
        assert_eq!(restored[0].label, "MyApp");

        let custom = vec![submenu_spec(
            "tools",
            "Tools",
            vec![item_spec("tools.format", "Format", Some("CmdOrCtrl+Shift+F"))],
        )];
        let merged = merge_custom_menu_specs("MyApp", custom);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "app");
        assert_eq!(merged[1].id, "tools");
        assert_eq!(merged[1].submenu[0].id, "tools.format");
    }

    #[test]
    fn bridge_routes_clipboard_file_dialogs_menu_and_window_ops() {
        let (tx, rx) = mpsc::channel::<ShellEvent>();
        let clipboard = Arc::new(MemoryClipboard::new());
        let dialogs = Arc::new(MockFileDialogRunner::new(
            vec!["/tmp/a.md".into(), "/tmp/b.md".into()],
            Some("/tmp/out.json".into()),
        ));
        let bridge = ShellNativeHostBridge::with_file_dialog_runner(
            1,
            clipboard.clone(),
            ShellSink::Channel(tx),
            dialogs.clone(),
        );

        bridge.clipboard_write_text("hello keel").unwrap();
        assert_eq!(bridge.clipboard_read_text().unwrap(), "hello keel");
        assert_eq!(clipboard.get(), "hello keel");

        let open_opts = FileDialogOptions {
            title: Some("Pick Markdown".into()),
            multiple: true,
            directory: false,
            filters: vec![("Markdown".into(), vec!["md".into()])],
            default_name: None,
        };
        assert_eq!(
            bridge.open_file_dialog(open_opts.clone()),
            vec!["/tmp/a.md".to_string(), "/tmp/b.md".to_string()]
        );
        assert_eq!(dialogs.open_calls(), vec![open_opts]);

        let save_opts = FileDialogOptions {
            title: Some("Save JSON".into()),
            default_name: Some("export.json".into()),
            ..Default::default()
        };
        assert_eq!(
            bridge.save_file_dialog(save_opts.clone()),
            Some("/tmp/out.json".to_string())
        );
        assert_eq!(dialogs.save_calls(), vec![save_opts]);

        bridge
            .set_native_menu(vec![item_spec("custom.run", "Run", None)])
            .unwrap();
        match rx.try_recv().unwrap() {
            ShellEvent::SetNativeMenu { window_id, items } => {
                assert_eq!(window_id, 1);
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].id, "custom.run");
            }
            _ => panic!("expected SetNativeMenu"),
        }

        bridge.post_window_message(2, "ping".into()).unwrap();
        match rx.try_recv().unwrap() {
            ShellEvent::PostWindowMessage {
                source_window_id,
                target_window_id,
                payload,
            } => {
                assert_eq!(source_window_id, 1);
                assert_eq!(target_window_id, 2);
                assert_eq!(payload, "ping");
            }
            _ => panic!("expected PostWindowMessage"),
        }
    }
}
