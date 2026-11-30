//! OS Korean/CJK IME state machine for `winit 0.30` and DevTools synthetic IME testing.
//!
//! Bridges `winit::event::Ime` events and `ImeVisualMetrics` caret rectangles to the Engine thread
//! while avoiding double-firing `compositionend` on winit's empty `Ime::Preedit("", None)` emitted
//! immediately before `Ime::Commit`.

use keel_dom::Rect;
use keel_layout::ImeVisualMetrics;
use serde_json::Value;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::Ime as WinitIme;
use winit::window::{ImePurpose, Window};

/// Engine-bound IME action produced either by `winit::event::WindowEvent::Ime` or DevTools `ime`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImeAction {
    Preedit {
        text: String,
        cursor_bytes: Option<(usize, usize)>,
    },
    Commit(String),
    Cancel,
}

/// Tracks OS IME activation, composition lifecycle, and last pushed caret area on the Main Thread.
#[derive(Debug, Default)]
pub struct ImeState {
    allowed: bool,
    os_enabled: bool,
    is_composing: bool,
    last_cursor_area: Option<[i32; 4]>,
}

impl ImeState {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn is_allowed(&self) -> bool {
        self.allowed
    }

    pub fn is_composing(&self) -> bool {
        self.is_composing
    }

    /// Synchronizes `winit::window::Window` IME allowance and OS candidate window cursor area
    /// whenever focus, layout, or preedit changes on the Engine thread.
    pub fn sync_window(
        &mut self,
        window: &Window,
        ime_allowed: bool,
        metrics: Option<ImeVisualMetrics>,
    ) {
        if self.allowed != ime_allowed {
            self.allowed = ime_allowed;
            window.set_ime_allowed(ime_allowed);
            if ime_allowed {
                window.set_ime_purpose(ImePurpose::Normal);
                self.last_cursor_area = None;
            } else {
                self.is_composing = false;
                self.os_enabled = false;
                self.last_cursor_area = None;
            }
        }
        if self.allowed
            && let Some(m) = metrics
        {
            self.push_cursor_area(window, m.caret_rect);
        }
    }

    /// Updates `window.set_ime_cursor_area` when the quantized caret rect changed.
    pub fn push_cursor_area(&mut self, window: &Window, caret: Rect) {
        if !self.allowed {
            return;
        }
        let x = caret.x.max(0.0);
        let y = caret.y.max(0.0);
        let w = caret.width.max(2.0);
        let h = caret.height.max(16.0);
        let quantized = [
            x.round() as i32,
            y.round() as i32,
            w.round() as i32,
            h.round() as i32,
        ];
        if self.last_cursor_area == Some(quantized) {
            return;
        }
        self.last_cursor_area = Some(quantized);
        window.set_ime_cursor_area(
            LogicalPosition::new(x as f64, y as f64),
            LogicalSize::new(w as f64, h as f64),
        );
    }

    /// Translates a `winit::event::Ime` event into an Engine-bound `ImeAction`.
    ///
    /// Crucial `winit 0.30` semantics:
    /// - `winit` emits `Ime::Preedit("", None)` immediately before `Ime::Commit(text)`.
    ///   We forward the empty preedit so Rust DOM clears visual preedit, while keeping
    ///   `is_composing = true` (and `dom-prelude.js` skips firing `compositionend` for empty
    ///   preedit) so the subsequent `Ime::Commit` fires `compositionend` + `input` exactly once.
    /// - `Ime::Disabled` cancels composition only if a composition was active.
    pub fn translate_winit_ime(&mut self, event: WinitIme) -> Option<ImeAction> {
        match event {
            WinitIme::Enabled => {
                self.os_enabled = true;
                self.last_cursor_area = None;
                None
            }
            WinitIme::Preedit(text, cursor_bytes) => {
                if text.is_empty() {
                    if self.is_composing {
                        Some(ImeAction::Preedit {
                            text,
                            cursor_bytes: None,
                        })
                    } else {
                        None
                    }
                } else {
                    self.is_composing = true;
                    Some(ImeAction::Preedit { text, cursor_bytes })
                }
            }
            WinitIme::Commit(text) => {
                self.is_composing = false;
                Some(ImeAction::Commit(text))
            }
            WinitIme::Disabled => {
                self.os_enabled = false;
                self.last_cursor_area = None;
                if self.is_composing {
                    self.is_composing = false;
                    Some(ImeAction::Cancel)
                } else {
                    None
                }
            }
        }
    }
}

/// Parses DevTools `{"cmd":"ime","action":"preedit|commit|cancel","text":...,"cursorStart":...,"cursorEnd":...}`.
pub fn parse_devtools_ime(args: &Value) -> Result<ImeAction, String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing `action` (expected `preedit`, `commit`, or `cancel`)".to_string())?;
    let text = args
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    match action {
        "preedit" => {
            let start = args
                .get("cursorStart")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let end = args
                .get("cursorEnd")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let cursor_bytes = match (start, end) {
                (Some(s), Some(e)) => Some((s, e.max(s))),
                (Some(s), None) => Some((s, s)),
                (None, Some(e)) => Some((0, e)),
                (None, None) => {
                    if text.is_empty() {
                        None
                    } else {
                        Some((0, text.len()))
                    }
                }
            };
            Ok(ImeAction::Preedit { text, cursor_bytes })
        }
        "commit" => Ok(ImeAction::Commit(text)),
        "cancel" => Ok(ImeAction::Cancel),
        other => Err(format!(
            "invalid IME action `{other}` (expected `preedit`, `commit`, or `cancel`)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn winit_korean_preedit_empty_before_commit_does_not_cancel_or_double_end() {
        let mut state = ImeState::new();
        assert_eq!(state.translate_winit_ime(WinitIme::Enabled), None);
        assert!(!state.is_composing());

        // Hangul composition: ㄱ -> 가 -> 간
        assert_eq!(
            state.translate_winit_ime(WinitIme::Preedit("ㄱ".into(), Some((0, 3)))),
            Some(ImeAction::Preedit {
                text: "ㄱ".into(),
                cursor_bytes: Some((0, 3)),
            })
        );
        assert!(state.is_composing());

        assert_eq!(
            state.translate_winit_ime(WinitIme::Preedit("간".into(), Some((0, 3)))),
            Some(ImeAction::Preedit {
                text: "간".into(),
                cursor_bytes: Some((0, 3)),
            })
        );

        // winit synthetic empty preedit right before Commit keeps is_composing true (no Cancel!)
        assert_eq!(
            state.translate_winit_ime(WinitIme::Preedit(String::new(), None)),
            Some(ImeAction::Preedit {
                text: String::new(),
                cursor_bytes: None,
            })
        );
        assert!(state.is_composing());

        // Commit clears composing and emits single Commit
        assert_eq!(
            state.translate_winit_ime(WinitIme::Commit("간".into())),
            Some(ImeAction::Commit("간".into()))
        );
        assert!(!state.is_composing());

        // Disabled after commit emits no spurious Cancel
        assert_eq!(state.translate_winit_ime(WinitIme::Disabled), None);
    }

    #[test]
    fn disabled_mid_composition_emits_cancel() {
        let mut state = ImeState::new();
        let _ = state.translate_winit_ime(WinitIme::Preedit("한".into(), Some((0, 3))));
        assert!(state.is_composing());
        assert_eq!(
            state.translate_winit_ime(WinitIme::Disabled),
            Some(ImeAction::Cancel)
        );
        assert!(!state.is_composing());
    }

    #[test]
    fn parses_devtools_ime_commands() {
        assert_eq!(
            parse_devtools_ime(&json!({ "action": "preedit", "text": "한" })).unwrap(),
            ImeAction::Preedit {
                text: "한".into(),
                cursor_bytes: Some((0, 3)),
            }
        );
        assert_eq!(
            parse_devtools_ime(&json!({
                "action": "preedit",
                "text": "한글",
                "cursorStart": 3,
                "cursorEnd": 6
            }))
            .unwrap(),
            ImeAction::Preedit {
                text: "한글".into(),
                cursor_bytes: Some((3, 6)),
            }
        );
        assert_eq!(
            parse_devtools_ime(&json!({ "action": "commit", "text": "한글" })).unwrap(),
            ImeAction::Commit("한글".into())
        );
        assert_eq!(
            parse_devtools_ime(&json!({ "action": "cancel" })).unwrap(),
            ImeAction::Cancel
        );
        assert!(parse_devtools_ime(&json!({ "action": "bogus" })).is_err());
    }
}
