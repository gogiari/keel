use crate::{Dom, FLAG_IN_DOCUMENT, NodeId};

/// Active IME composition (preedit) state associated with `Dom::active_element`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreeditState {
    /// Current uncommitted composition string (e.g. Korean Hangul syllable `"ㄱ"`, `"가"`, `"간"`).
    pub text: String,
    /// Optional UTF-8 byte range `(start, end)` of the composition cursor/selection inside `text`.
    pub cursor_bytes: Option<(usize, usize)>,
    /// Character (Unicode scalar value) index inside the focused node's committed text where
    /// `text` is being composed and will be spliced on commit.
    pub caret_chars: usize,
}

/// Converts a Unicode scalar (`char`) index into a UTF-8 byte offset within `s` (clamped to `s.len()`).
pub fn char_index_to_byte_index(s: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_idx)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

/// Clamps an arbitrary byte index to a valid UTF-8 char boundary within `s`.
fn clamp_char_boundary(s: &str, mut byte_idx: usize) -> usize {
    if byte_idx >= s.len() {
        return s.len();
    }
    while byte_idx > 0 && !s.is_char_boundary(byte_idx) {
        byte_idx -= 1;
    }
    byte_idx
}

impl Dom {
    /// Returns `true` if `id` is an editable element eligible for OS IME input:
    /// `<input>` (text-entry types), `<textarea>`, or `[contenteditable]` (unless `"false"`),
    /// and is connected, enabled, and not read-only.
    pub fn is_ime_editable(&self, id: NodeId) -> bool {
        let Some(node) = self.nodes.get(id) else {
            return false;
        };
        if !node.flag(FLAG_IN_DOCUMENT) {
            return false;
        }
        let Some(el) = node.as_element() else {
            return false;
        };
        if el.get_attr("disabled").is_some() || el.get_attr("readonly").is_some() {
            return false;
        }
        if let Some(ce) = el.get_attr("contenteditable") {
            let trimmed = ce.trim();
            if !trimmed.eq_ignore_ascii_case("false") {
                return true;
            }
        }
        match el.raw_tag.as_str() {
            "textarea" => true,
            "input" => {
                let input_type = el.get_attr("type").unwrap_or("text").trim();
                !matches!(
                    input_type.to_ascii_lowercase().as_str(),
                    "button"
                        | "checkbox"
                        | "color"
                        | "file"
                        | "hidden"
                        | "image"
                        | "radio"
                        | "range"
                        | "reset"
                        | "submit"
                )
            }
            _ => false,
        }
    }

    /// Returns `true` if `id` uses `ElementNode::input_value` (`<input>` or `<textarea>`).
    #[inline]
    pub fn is_form_text_control(&self, id: NodeId) -> bool {
        self.nodes
            .get(id)
            .and_then(|n| n.as_element())
            .is_some_and(|el| matches!(el.raw_tag.as_str(), "input" | "textarea"))
    }

    /// Returns the character count of the editable value for `id`.
    pub(crate) fn editable_text_len_chars(&self, id: NodeId) -> usize {
        if self.is_form_text_control(id) {
            self.input_value(id).chars().count()
        } else {
            self.collect_text(id).chars().count()
        }
    }

    /// Returns the active `PreeditState` if `id` is the currently focused editable element
    /// and has an active preedit.
    #[inline]
    pub fn active_preedit_for(&self, id: NodeId) -> Option<&PreeditState> {
        if self.active_element == Some(id) {
            self.preedit.as_ref()
        } else {
            None
        }
    }

    /// Returns the current caret character offset in the focused editable node.
    #[inline]
    pub fn ime_caret_chars(&self) -> usize {
        if let Some(ref p) = self.preedit {
            p.caret_chars
        } else {
            self.ime_caret_chars
        }
    }

    /// Sets the caret character offset for the focused editable element (clamped to text length).
    pub fn set_ime_caret_chars(&mut self, caret_chars: usize) {
        let max_chars = self
            .active_element
            .map(|id| self.editable_text_len_chars(id))
            .unwrap_or(0);
        let clamped = caret_chars.min(max_chars);
        self.ime_caret_chars = clamped;
        if let Some(ref mut p) = self.preedit {
            p.caret_chars = clamped;
        }
    }

    /// Updates `ElementNode::input_value` directly and keeps `ime_caret_chars` synchronized.
    pub fn set_input_value(&mut self, id: NodeId, value: &str) {
        let Some(el) = self.nodes.get_mut(id).and_then(|n| n.as_element_mut()) else {
            return;
        };
        el.input_value = value.to_string();
        if self.active_element == Some(id) {
            self.ime_caret_chars = value.chars().count();
        }
        self.mark_dirty_up(id);
        self.bump();
    }

    /// Updates the active IME preedit state on the currently focused editable node.
    ///
    /// Passing an empty `text` clears the visual preedit without mutating committed text
    /// (matching `winit`'s `Ime::Preedit("", None)` emitted immediately before `Ime::Commit`).
    /// Returns `true` if a focused editable node handled the preedit update.
    pub fn ime_preedit(&mut self, text: &str, cursor_bytes: Option<(usize, usize)>) -> bool {
        let Some(active_id) = self.active_element else {
            return false;
        };
        if !self.is_ime_editable(active_id) {
            return false;
        }

        if text.is_empty() {
            if self.preedit.take().is_some() {
                self.mark_dirty_up(active_id);
                self.bump();
            }
            return true;
        }

        let max_chars = self.editable_text_len_chars(active_id);
        let caret_chars = self
            .preedit
            .as_ref()
            .map(|p| p.caret_chars)
            .unwrap_or(self.ime_caret_chars)
            .min(max_chars);

        let sanitized_cursor = cursor_bytes.map(|(start, end)| {
            let s = clamp_char_boundary(text, start);
            let e = clamp_char_boundary(text, end).max(s);
            (s, e)
        });

        self.ime_caret_chars = caret_chars;
        self.preedit = Some(PreeditState {
            text: text.to_string(),
            cursor_bytes: sanitized_cursor,
            caret_chars,
        });
        self.mark_dirty_up(active_id);
        self.bump();
        true
    }

    /// Commits IME text into the focused editable node at `caret_chars`, advances the caret,
    /// clears `preedit`, and returns the updated full node value.
    pub fn ime_commit(&mut self, text: &str) -> Option<String> {
        let active_id = self.active_element?;
        if !self.is_ime_editable(active_id) {
            return None;
        }

        let max_chars = self.editable_text_len_chars(active_id);
        let caret_chars = self
            .preedit
            .take()
            .map(|p| p.caret_chars)
            .unwrap_or(self.ime_caret_chars)
            .min(max_chars);
        let committed_chars = text.chars().count();

        let updated = if self.is_form_text_control(active_id) {
            let el = self.nodes.get_mut(active_id)?.as_element_mut()?;
            let byte_idx = char_index_to_byte_index(&el.input_value, caret_chars);
            el.input_value.insert_str(byte_idx, text);
            el.input_value.clone()
        } else {
            let mut full = self.collect_text(active_id);
            let byte_idx = char_index_to_byte_index(&full, caret_chars);
            full.insert_str(byte_idx, text);
            self.set_text(active_id, &full);
            full
        };

        self.ime_caret_chars = caret_chars + committed_chars;
        self.mark_dirty_up(active_id);
        self.bump();
        Some(updated)
    }

    /// Cancels any active IME preedit on the focused node without modifying committed text.
    /// Returns `true` if an active preedit was cleared.
    pub fn ime_cancel(&mut self) -> bool {
        let had = self.preedit.take().is_some();
        if had {
            if let Some(active_id) = self.active_element {
                self.mark_dirty_up(active_id);
            }
            self.bump();
        }
        had
    }

    /// Returns the spliced visual display text `(text, preedit_byte_range)` for an editable node.
    /// If no active preedit applies to `id`, `preedit_byte_range` is `None`.
    pub fn editable_visual_text(&self, id: NodeId) -> (String, Option<(usize, usize)>) {
        let base = if self.is_form_text_control(id) {
            self.input_value(id).to_string()
        } else {
            self.collect_text(id)
        };
        let Some(preedit) = self.active_preedit_for(id) else {
            return (base, None);
        };
        if preedit.text.is_empty() {
            return (base, None);
        }
        let byte_idx = char_index_to_byte_index(&base, preedit.caret_chars);
        let mut spliced = String::with_capacity(base.len() + preedit.text.len());
        spliced.push_str(&base[..byte_idx]);
        spliced.push_str(&preedit.text);
        spliced.push_str(&base[byte_idx..]);
        let end_byte = byte_idx + preedit.text.len();
        (spliced, Some((byte_idx, end_byte)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn korean_ime_preedit_commit_and_cancel_splice_at_caret() {
        let mut dom = Dom::new();
        let input = dom.create_element("input");
        let div = dom.create_element("div");
        let editable_div = dom.create_element("div");
        dom.set_attribute(editable_div, "contenteditable", "true");
        let checkbox = dom.create_element("input");
        dom.set_attribute(checkbox, "type", "checkbox");

        dom.append_child(dom.body_id, input);
        dom.append_child(dom.body_id, div);
        dom.append_child(dom.body_id, editable_div);
        dom.append_child(dom.body_id, checkbox);

        assert!(dom.is_ime_editable(input));
        assert!(!dom.is_ime_editable(div));
        assert!(dom.is_ime_editable(editable_div));
        assert!(!dom.is_ime_editable(checkbox));

        // Seed initial committed text and focus input
        dom.set_input_value(input, "안녕!");
        dom.set_focus(Some(input));
        // Move caret before '!' (char index 2)
        dom.set_ime_caret_chars(2);

        // Hangul composition: ㄱ -> 가 -> 간
        assert!(dom.ime_preedit("ㄱ", Some((0, "ㄱ".len()))));
        assert_eq!(dom.preedit.as_ref().unwrap().text, "ㄱ");
        assert_eq!(dom.input_value(input), "안녕!");
        let (vis, range) = dom.editable_visual_text(input);
        assert_eq!(vis, "안녕ㄱ!");
        assert_eq!(range, Some(("안녕".len(), "안녕ㄱ".len())));

        assert!(dom.ime_preedit("가", Some((0, "가".len()))));
        assert_eq!(dom.editable_visual_text(input).0, "안녕가!");

        assert!(dom.ime_preedit("간", Some((0, "간".len()))));
        assert_eq!(dom.editable_visual_text(input).0, "안녕간!");

        // Commit "간" -> splices at char 2 -> "안녕간!", caret advances to 3
        let committed = dom.ime_commit("간");
        assert_eq!(committed.as_deref(), Some("안녕간!"));
        assert_eq!(dom.input_value(input), "안녕간!");
        assert!(dom.preedit.is_none());
        assert_eq!(dom.ime_caret_chars(), 3);

        // Start another preedit and cancel it -> committed text untouched
        assert!(dom.ime_preedit("ㄷ", Some((0, "ㄷ".len()))));
        assert!(dom.ime_cancel());
        assert!(dom.preedit.is_none());
        assert_eq!(dom.input_value(input), "안녕간!");

        // Moving focus away clears any in-flight preedit and updates caret for contenteditable
        assert!(dom.ime_preedit("ㅁ", Some((0, "ㅁ".len()))));
        dom.set_focus(Some(editable_div));
        assert!(dom.preedit.is_none());
        assert_eq!(dom.ime_commit("한글"), Some("한글".to_string()));
        assert_eq!(dom.collect_text(editable_div), "한글");
    }
}
