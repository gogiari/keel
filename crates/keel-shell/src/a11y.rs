use accesskit::{
    Action, ActionData, ActionRequest, Affine, Invalid, Live, Node as A11yNode, NodeId as A11yId,
    Orientation, Rect as A11yRect, Role, Toggled, Tree, TreeId, TreeUpdate,
};
use keel_dom::{Dom, ElementNode, NodeId as DomNodeId, NodeKind};
use serde_json::{Value, json};
use std::collections::HashSet;
use style::values::specified::box_::Visibility;
use style_dom::ElementState;

/// AccessKit root node representing the native application window.
pub const ROOT_NODE_ID: A11yId = A11yId(0);

/// Maps a Keel DOM `NodeId` to its AccessKit `NodeId` (offset by +1 so `0` stays reserved for `ROOT_NODE_ID`).
#[inline]
pub fn dom_to_a11y_id(id: DomNodeId) -> A11yId {
    A11yId((id as u64) + 1)
}

/// Maps an AccessKit `NodeId` back to its Keel DOM `NodeId`, returning `None` for `ROOT_NODE_ID`.
#[inline]
pub fn a11y_to_dom_id(id: A11yId) -> Option<DomNodeId> {
    id.0.checked_sub(1).and_then(|raw| usize::try_from(raw).ok())
}

/// Action translated from an OS assistive technology `accesskit::ActionRequest` into a DOM command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum A11yAction {
    Click(DomNodeId),
    Focus(DomNodeId),
    SetValue { node_id: DomNodeId, value: String },
    ScrollIntoView(DomNodeId),
}

/// Translates an `accesskit::ActionRequest` targeting the root tree back into a DOM `A11yAction`.
pub fn translate_action_request(req: &ActionRequest) -> Option<A11yAction> {
    if req.target_tree != TreeId::ROOT {
        return None;
    }
    let node_id = a11y_to_dom_id(req.target_node)?;
    match req.action {
        Action::Click => Some(A11yAction::Click(node_id)),
        Action::Focus => Some(A11yAction::Focus(node_id)),
        Action::SetValue => {
            let value = match req.data.as_ref()? {
                ActionData::Value(s) => s.to_string(),
                ActionData::NumericValue(n) => n.to_string(),
                _ => return None,
            };
            Some(A11yAction::SetValue { node_id, value })
        }
        Action::ScrollIntoView => Some(A11yAction::ScrollIntoView(node_id)),
        _ => None,
    }
}

/// Builds a full AccessKit `TreeUpdate` snapshot from the current Keel `Dom`.
///
/// - `ROOT_NODE_ID` (`NodeId(0)`) is `Role::Window` with `window_title` and `Affine::scale(dpr)`.
/// - Visible DOM nodes under `dom.body_id` map to `NodeId((id as u64) + 1)` with logical CSS px bounds.
/// - Subtrees with `aria-hidden="true"`, `hidden`, `inert`, `display: none`, or non-visible visibility are pruned.
pub fn build_tree_update(dom: &Dom, window_title: &str, dpr: f64) -> TreeUpdate {
    let mut nodes: Vec<(A11yId, A11yNode)> = Vec::new();
    let mut emitted: HashSet<A11yId> = HashSet::new();
    let mut pending_labelled_by: Vec<(usize, Vec<A11yId>)> = Vec::new();

    let scale = if dpr.is_finite() && dpr > 0.0 {
        dpr
    } else {
        1.0
    };

    let mut root = A11yNode::new(Role::Window);
    if !window_title.is_empty() {
        root.set_label(window_title);
    }
    root.set_transform(Affine::scale(scale));

    // Reserve slot 0 for root so we can populate its children after walking `body`.
    nodes.push((ROOT_NODE_ID, root));
    emitted.insert(ROOT_NODE_ID);

    let mut root_children = Vec::new();
    if let Some(body_a11y_id) = build_subtree(
        dom,
        dom.body_id,
        &mut nodes,
        &mut emitted,
        &mut pending_labelled_by,
    ) {
        root_children.push(body_a11y_id);
    }
    if !root_children.is_empty() {
        nodes[0].1.set_children(root_children);
    }

    // Attach `labelled_by` relations only for referenced nodes that actually survived pruning.
    for (node_idx, candidate_ids) in pending_labelled_by {
        let valid: Vec<A11yId> = candidate_ids
            .into_iter()
            .filter(|id| emitted.contains(id))
            .collect();
        if !valid.is_empty() {
            nodes[node_idx].1.set_labelled_by(valid);
        }
    }

    let focus = dom
        .active_element
        .map(dom_to_a11y_id)
        .filter(|id| emitted.contains(id))
        .unwrap_or(ROOT_NODE_ID);

    let mut tree = Tree::new(ROOT_NODE_ID);
    tree.toolkit_name = Some("Keel".to_string());
    tree.toolkit_version = Some(env!("CARGO_PKG_VERSION").to_string());

    TreeUpdate {
        nodes,
        tree: Some(tree),
        tree_id: TreeId::ROOT,
        focus,
    }
}

/// Serializes an AccessKit `TreeUpdate` into a structured JSON summary for DevTools `a11y`.
pub fn tree_update_to_json(update: &TreeUpdate) -> Value {
    let root_id = update
        .tree
        .as_ref()
        .map(|t| t.root.0)
        .unwrap_or(ROOT_NODE_ID.0);
    let nodes: Vec<Value> = update
        .nodes
        .iter()
        .map(|(id, node)| {
            let bounds = node.bounds().map(|b| {
                json!({
                    "x": b.x0,
                    "y": b.y0,
                    "w": (b.x1 - b.x0).max(0.0),
                    "h": (b.y1 - b.y0).max(0.0),
                })
            });
            let mut actions = Vec::new();
            for (act, name) in [
                (Action::Click, "click"),
                (Action::Focus, "focus"),
                (Action::SetValue, "setValue"),
                (Action::ScrollIntoView, "scrollIntoView"),
            ] {
                if node.supports_action(act) {
                    actions.push(name);
                }
            }
            let children: Vec<u64> = node.children().iter().map(|c| c.0).collect();
            let mut states = serde_json::Map::new();
            if node.is_disabled() {
                states.insert("disabled".into(), json!(true));
            }
            if node.is_read_only() {
                states.insert("readOnly".into(), json!(true));
            }
            if node.is_required() {
                states.insert("required".into(), json!(true));
            }
            if let Some(exp) = node.is_expanded() {
                states.insert("expanded".into(), json!(exp));
            }
            if let Some(sel) = node.is_selected() {
                states.insert("selected".into(), json!(sel));
            }
            if let Some(tog) = node.toggled() {
                states.insert("toggled".into(), json!(format!("{tog:?}")));
            }
            if node.is_modal() {
                states.insert("modal".into(), json!(true));
            }
            if let Some(live) = node.live() {
                states.insert("live".into(), json!(format!("{live:?}")));
            }
            if let Some(level) = node.level() {
                states.insert("level".into(), json!(level));
            }
            let mut obj = json!({
                "id": id.0,
                "domId": a11y_to_dom_id(*id),
                "role": format!("{:?}", node.role()),
                "label": node.label(),
                "value": node.value(),
                "htmlTag": node.html_tag(),
                "authorId": node.author_id(),
                "bounds": bounds,
                "children": children,
                "actions": actions,
                "states": Value::Object(states),
            });
            if !node.labelled_by().is_empty() {
                obj["labelledBy"] = json!(
                    node.labelled_by()
                        .iter()
                        .map(|r| r.0)
                        .collect::<Vec<u64>>()
                );
            }
            obj
        })
        .collect();

    json!({
        "root": root_id,
        "focus": update.focus.0,
        "focusDomId": a11y_to_dom_id(update.focus),
        "nodeCount": nodes.len(),
        "nodes": nodes,
    })
}

fn build_subtree(
    dom: &Dom,
    dom_id: DomNodeId,
    out: &mut Vec<(A11yId, A11yNode)>,
    emitted: &mut HashSet<A11yId>,
    pending_labelled_by: &mut Vec<(usize, Vec<A11yId>)>,
) -> Option<A11yId> {
    let node = dom.node(dom_id)?;

    match &node.kind {
        NodeKind::Comment(_) | NodeKind::Document => None,
        NodeKind::Text(text) => {
            if text.trim().is_empty() {
                return None;
            }
            let a11y_id = dom_to_a11y_id(dom_id);
            let mut a11y = A11yNode::new(Role::TextRun);
            a11y.set_value(text.as_str());
            set_logical_bounds(&mut a11y, node.abs_rect);
            out.push((a11y_id, a11y));
            emitted.insert(a11y_id);
            Some(a11y_id)
        }
        NodeKind::Element(el) => {
            if is_pruned_element(node, el) {
                return None;
            }

            let a11y_id = dom_to_a11y_id(dom_id);
            let role = resolve_role(el);
            let mut a11y = A11yNode::new(role);

            set_logical_bounds(&mut a11y, node.abs_rect);
            a11y.set_html_tag(el.raw_tag.as_str());
            if let Some(author_id) = el.get_attr("id").filter(|s| !s.is_empty()) {
                a11y.set_author_id(author_id);
            }

            // Accessible name resolution: aria-label > aria-labelledby > alt/title/placeholder > collect_text.
            let mut labelled_by_refs = Vec::new();
            if let Some(name) = resolve_accessible_name(dom, dom_id, el, role, &mut labelled_by_refs)
            {
                a11y.set_label(name);
            }

            apply_element_states_and_props(dom, dom_id, el, role, &mut a11y);

            // Insert placeholder slot before recursing so parent precedes children, then set children.
            let slot_idx = out.len();
            out.push((a11y_id, a11y));
            emitted.insert(a11y_id);
            if !labelled_by_refs.is_empty() {
                pending_labelled_by.push((slot_idx, labelled_by_refs));
            }

            let mut child_ids = Vec::new();
            for &child_dom_id in &node.children {
                if let Some(child_a11y_id) =
                    build_subtree(dom, child_dom_id, out, emitted, pending_labelled_by)
                {
                    child_ids.push(child_a11y_id);
                }
            }
            if !child_ids.is_empty() {
                out[slot_idx].1.set_children(child_ids);
            }

            Some(a11y_id)
        }
    }
}

fn set_logical_bounds(node: &mut A11yNode, rect: keel_dom::Rect) {
    let x0 = rect.x as f64;
    let y0 = rect.y as f64;
    let x1 = (rect.x + rect.width.max(0.0)) as f64;
    let y1 = (rect.y + rect.height.max(0.0)) as f64;
    node.set_bounds(A11yRect { x0, y0, x1, y1 });
}

fn is_pruned_element(node: &keel_dom::Node, el: &ElementNode) -> bool {
    if matches!(
        el.raw_tag.as_str(),
        "script" | "style" | "head" | "meta" | "link" | "title" | "noscript" | "template"
    ) {
        return true;
    }
    if el.raw_tag == "input"
        && el
            .get_attr("type")
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("hidden"))
    {
        return true;
    }
    if el
        .get_attr("aria-hidden")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        return true;
    }
    if el.get_attr("hidden").is_some() || el.get_attr("inert").is_some() {
        return true;
    }
    if node.taffy_style.display == taffy::Display::None {
        return true;
    }
    if let Some(cv) = node.computed_values()
        && (cv.get_box().display.is_none()
            || cv.get_inherited_box().visibility != Visibility::Visible)
    {
        return true;
    }
    false
}

fn resolve_role(el: &ElementNode) -> Role {
    // Explicit ARIA `role` takes precedence over HTML tag semantics.
    if let Some(role_attr) = el.get_attr("role") {
        for token in role_attr.split_ascii_whitespace() {
            if let Some(mapped) = map_aria_role(token, el) {
                return mapped;
            }
        }
    }
    map_html_tag_role(el)
}

fn map_aria_role(token: &str, el: &ElementNode) -> Option<Role> {
    let lower = token.to_ascii_lowercase();
    let role = match lower.as_str() {
        "dialog" => Role::Dialog,
        "alertdialog" => Role::AlertDialog,
        "tablist" => Role::TabList,
        "tab" => Role::Tab,
        "tabpanel" => Role::TabPanel,
        "listbox" => Role::ListBox,
        "option" => Role::ListBoxOption,
        "combobox" => Role::ComboBox,
        "menu" => Role::Menu,
        "menubar" => Role::MenuBar,
        "menuitem" => Role::MenuItem,
        "menuitemcheckbox" => Role::MenuItemCheckBox,
        "menuitemradio" => Role::MenuItemRadio,
        "button" => Role::Button,
        "checkbox" => Role::CheckBox,
        "radio" => Role::RadioButton,
        "radiogroup" => Role::RadioGroup,
        "textbox" => {
            if el
                .get_attr("aria-multiline")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
            {
                Role::MultilineTextInput
            } else {
                Role::TextInput
            }
        }
        "searchbox" => Role::SearchInput,
        "switch" => Role::Switch,
        "slider" => Role::Slider,
        "spinbutton" => Role::SpinButton,
        "progressbar" => Role::ProgressIndicator,
        "meter" => Role::Meter,
        "navigation" => Role::Navigation,
        "main" => Role::Main,
        "region" => Role::Region,
        "banner" => Role::Banner,
        "complementary" => Role::Complementary,
        "contentinfo" => Role::ContentInfo,
        "search" => Role::Search,
        "form" => Role::Form,
        "alert" => Role::Alert,
        "status" => Role::Status,
        "log" => Role::Log,
        "timer" => Role::Timer,
        "tooltip" => Role::Tooltip,
        "heading" => Role::Heading,
        "list" => Role::List,
        "listitem" => Role::ListItem,
        "link" => Role::Link,
        "img" | "image" => Role::Image,
        "separator" => Role::Splitter,
        "toolbar" => Role::Toolbar,
        "tree" => Role::Tree,
        "treeitem" => Role::TreeItem,
        "grid" => Role::Grid,
        "gridcell" => Role::GridCell,
        "table" => Role::Table,
        "row" => Role::Row,
        "rowgroup" => Role::RowGroup,
        "cell" => Role::Cell,
        "columnheader" => Role::ColumnHeader,
        "rowheader" => Role::RowHeader,
        "group" => Role::Group,
        "article" => Role::Article,
        "document" => Role::Document,
        "application" => Role::Application,
        "feed" => Role::Feed,
        "figure" => Role::Figure,
        "note" => Role::Note,
        "paragraph" => Role::Paragraph,
        "presentation" | "none" | "generic" => Role::GenericContainer,
        _ => return None,
    };
    Some(role)
}

fn map_html_tag_role(el: &ElementNode) -> Role {
    match el.raw_tag.as_str() {
        "body" => Role::Document,
        "button" => Role::Button,
        "input" => match el
            .get_attr("type")
            .unwrap_or("text")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "checkbox" => Role::CheckBox,
            "radio" => Role::RadioButton,
            "button" | "submit" | "reset" => Role::Button,
            "search" => Role::SearchInput,
            "password" => Role::PasswordInput,
            "number" => Role::NumberInput,
            "email" => Role::EmailInput,
            "url" => Role::UrlInput,
            "tel" => Role::PhoneNumberInput,
            "range" => Role::Slider,
            "date" => Role::DateInput,
            "time" => Role::TimeInput,
            "color" => Role::ColorWell,
            _ => Role::TextInput,
        },
        "textarea" => Role::MultilineTextInput,
        "select" => {
            let is_listbox = el.get_attr("multiple").is_some()
                || el
                    .get_attr("size")
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .is_some_and(|n| n > 1);
            if is_listbox {
                Role::ListBox
            } else {
                Role::ComboBox
            }
        }
        "option" => Role::ListBoxOption,
        "a" => {
            if el.get_attr("href").is_some() {
                Role::Link
            } else {
                Role::GenericContainer
            }
        }
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => Role::Heading,
        "nav" => Role::Navigation,
        "main" => Role::Main,
        "header" => Role::Header,
        "footer" => Role::Footer,
        "aside" => Role::Complementary,
        "section" => {
            if el.get_attr("aria-label").is_some() || el.get_attr("aria-labelledby").is_some() {
                Role::Region
            } else {
                Role::Section
            }
        }
        "article" => Role::Article,
        "form" => Role::Form,
        "ul" | "ol" | "menu" => Role::List,
        "li" => Role::ListItem,
        "p" => Role::Paragraph,
        "label" => Role::Label,
        "dialog" => Role::Dialog,
        "img" => Role::Image,
        "hr" => Role::Splitter,
        "table" => Role::Table,
        "tr" => Role::Row,
        "td" => Role::Cell,
        "th" => Role::ColumnHeader,
        "progress" => Role::ProgressIndicator,
        "meter" => Role::Meter,
        "code" => Role::Code,
        "blockquote" => Role::Blockquote,
        "figure" => Role::Figure,
        "figcaption" => Role::FigureCaption,
        "svg" => Role::SvgRoot,
        "canvas" => Role::Canvas,
        "details" => Role::Details,
        "summary" => Role::DisclosureTriangle,
        _ => Role::GenericContainer,
    }
}

fn resolve_accessible_name(
    dom: &Dom,
    dom_id: DomNodeId,
    el: &ElementNode,
    role: Role,
    labelled_by_refs: &mut Vec<A11yId>,
) -> Option<String> {
    // 1. `aria-label` has highest priority.
    if let Some(label) = el.get_attr("aria-label").map(str::trim).filter(|s| !s.is_empty()) {
        return Some(label.to_string());
    }

    // 2. `aria-labelledby`: space-separated ID references resolved via DOM.
    if let Some(ids_attr) = el.get_attr("aria-labelledby") {
        let mut parts = Vec::new();
        for ref_id in ids_attr.split_ascii_whitespace() {
            if let Some(target_dom_id) = dom.get_element_by_id(ref_id) {
                labelled_by_refs.push(dom_to_a11y_id(target_dom_id));
                let text = dom
                    .node(target_dom_id)
                    .and_then(|n| n.as_element())
                    .and_then(|target_el| target_el.get_attr("aria-label"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| normalize_whitespace(&dom.collect_text(target_dom_id)));
                if !text.is_empty() {
                    parts.push(text);
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join(" "));
        }
    }

    // 3. Native alt on `<img>` or value on `<input type="button|submit|reset">`.
    if el.raw_tag == "img"
        && let Some(alt) = el.get_attr("alt").map(str::trim).filter(|s| !s.is_empty())
    {
        return Some(alt.to_string());
    }
    if el.raw_tag == "input"
        && role == Role::Button
        && let Some(val) = el.get_attr("value").map(str::trim).filter(|s| !s.is_empty())
    {
        return Some(val.to_string());
    }

    // 4. `title` / `placeholder`.
    if let Some(title) = el.get_attr("title").map(str::trim).filter(|s| !s.is_empty()) {
        return Some(title.to_string());
    }
    if let Some(placeholder) = el
        .get_attr("placeholder")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(placeholder.to_string());
    }

    // 5. Fallback to visible subtree text for name-from-content roles.
    if role_takes_name_from_content(role) {
        let text = collect_accessible_text(dom, dom_id);
        if !text.is_empty() {
            return Some(text);
        }
    }

    None
}

fn role_takes_name_from_content(role: Role) -> bool {
    matches!(
        role,
        Role::Button
            | Role::Link
            | Role::Tab
            | Role::MenuItem
            | Role::MenuItemCheckBox
            | Role::MenuItemRadio
            | Role::ListBoxOption
            | Role::TreeItem
            | Role::CheckBox
            | Role::RadioButton
            | Role::Switch
            | Role::Heading
            | Role::Label
            | Role::DisclosureTriangle
            | Role::Tooltip
            | Role::ColumnHeader
            | Role::RowHeader
            | Role::Cell
            | Role::GridCell
            | Role::Alert
            | Role::Status
    )
}

fn collect_accessible_text(dom: &Dom, root: DomNodeId) -> String {
    let mut raw = String::new();
    collect_accessible_text_into(dom, root, true, &mut raw);
    normalize_whitespace(&raw)
}

fn collect_accessible_text_into(dom: &Dom, id: DomNodeId, is_root: bool, out: &mut String) {
    let Some(node) = dom.node(id) else {
        return;
    };
    match &node.kind {
        NodeKind::Text(s) => {
            if !out.is_empty() && !out.ends_with(char::is_whitespace) && !s.starts_with(char::is_whitespace) {
                out.push(' ');
            }
            out.push_str(s);
        }
        NodeKind::Element(el) => {
            if !is_root && is_pruned_element(node, el) {
                return;
            }
            if !is_root
                && let Some(aria_label) = el.get_attr("aria-label").map(str::trim).filter(|s| !s.is_empty())
            {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(aria_label);
                return;
            }
            for &child in &node.children {
                collect_accessible_text_into(dom, child, false, out);
            }
        }
        NodeKind::Document | NodeKind::Comment(_) => {}
    }
}

fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn apply_element_states_and_props(
    dom: &Dom,
    dom_id: DomNodeId,
    el: &ElementNode,
    role: Role,
    a11y: &mut A11yNode,
) {
    let is_disabled = el.get_attr("disabled").is_some()
        || el.state.contains(ElementState::DISABLED)
        || el
            .get_attr("aria-disabled")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    if is_disabled {
        a11y.set_disabled();
    }

    let is_read_only = el.get_attr("readonly").is_some()
        || el
            .get_attr("aria-readonly")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    if is_read_only {
        a11y.set_read_only();
    }

    if el.get_attr("required").is_some()
        || el
            .get_attr("aria-required")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        a11y.set_required();
    }

    // `aria-expanded`
    if let Some(exp) = el.get_attr("aria-expanded").map(str::trim) {
        if exp.eq_ignore_ascii_case("true") {
            a11y.set_expanded(true);
        } else if exp.eq_ignore_ascii_case("false") {
            a11y.set_expanded(false);
        }
    }

    // `aria-selected` / native `<option selected>`
    if let Some(sel) = el.get_attr("aria-selected").map(str::trim) {
        if sel.eq_ignore_ascii_case("true") {
            a11y.set_selected(true);
        } else if sel.eq_ignore_ascii_case("false") {
            a11y.set_selected(false);
        }
    } else if el.raw_tag == "option" && el.get_attr("selected").is_some() {
        a11y.set_selected(true);
    }

    // `aria-checked` / `aria-pressed` / native `checked` -> `Toggled`
    if let Some(checked) = el.get_attr("aria-checked").map(str::trim) {
        if let Some(toggled) = parse_toggled(checked) {
            a11y.set_toggled(toggled);
        }
    } else if let Some(pressed) = el.get_attr("aria-pressed").map(str::trim) {
        if let Some(toggled) = parse_toggled(pressed) {
            a11y.set_toggled(toggled);
        }
    } else if matches!(
        role,
        Role::CheckBox
            | Role::RadioButton
            | Role::Switch
            | Role::MenuItemCheckBox
            | Role::MenuItemRadio
    ) {
        let is_checked =
            el.get_attr("checked").is_some() || el.state.contains(ElementState::CHECKED);
        a11y.set_toggled(Toggled::from(is_checked));
    }

    // `aria-live` (+ implicit live region roles)
    if let Some(live) = el.get_attr("aria-live").map(str::trim) {
        if live.eq_ignore_ascii_case("polite") {
            a11y.set_live(Live::Polite);
        } else if live.eq_ignore_ascii_case("assertive") {
            a11y.set_live(Live::Assertive);
        } else if live.eq_ignore_ascii_case("off") {
            a11y.set_live(Live::Off);
        }
    } else if role == Role::Alert {
        a11y.set_live(Live::Assertive);
    } else if matches!(role, Role::Status | Role::Log) {
        a11y.set_live(Live::Polite);
    }

    // `aria-modal`
    if el
        .get_attr("aria-modal")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        a11y.set_modal();
    }

    if el
        .get_attr("aria-multiselectable")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        a11y.set_multiselectable();
    }

    if el
        .get_attr("aria-busy")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        a11y.set_busy();
    }

    if let Some(invalid) = el.get_attr("aria-invalid").map(str::trim) {
        if invalid.eq_ignore_ascii_case("true") {
            a11y.set_invalid(Invalid::True);
        } else if invalid.eq_ignore_ascii_case("grammar") {
            a11y.set_invalid(Invalid::Grammar);
        } else if invalid.eq_ignore_ascii_case("spelling") {
            a11y.set_invalid(Invalid::Spelling);
        }
    }

    if let Some(orient) = el.get_attr("aria-orientation").map(str::trim) {
        if orient.eq_ignore_ascii_case("horizontal") {
            a11y.set_orientation(Orientation::Horizontal);
        } else if orient.eq_ignore_ascii_case("vertical") {
            a11y.set_orientation(Orientation::Vertical);
        }
    }

    // Placeholder & URL
    if let Some(placeholder) = el.get_attr("placeholder").filter(|s| !s.is_empty()) {
        a11y.set_placeholder(placeholder);
    }
    if role == Role::Link
        && let Some(href) = el.get_attr("href").filter(|s| !s.is_empty())
    {
        a11y.set_url(href);
    }

    // Input value
    if is_value_control_role(role) {
        if !el.input_value.is_empty() {
            a11y.set_value(el.input_value.as_str());
        } else if let Some(val) = el.get_attr("value") {
            a11y.set_value(val);
        } else if el.raw_tag == "textarea" {
            let txt = dom.collect_text(dom_id);
            if !txt.is_empty() {
                a11y.set_value(txt);
            }
        }
    }

    // Numeric range values (`slider`, `progressbar`, `spinbutton`, `meter`)
    if matches!(
        role,
        Role::Slider | Role::ProgressIndicator | Role::SpinButton | Role::Meter
    ) {
        if let Some(v) = el
            .get_attr("aria-valuenow")
            .or_else(|| (!el.input_value.is_empty()).then_some(el.input_value.as_str()))
            .or_else(|| el.get_attr("value"))
            .and_then(|s| s.trim().parse::<f64>().ok())
        {
            a11y.set_numeric_value(v);
        }
        if let Some(min) = el
            .get_attr("aria-valuemin")
            .or_else(|| el.get_attr("min"))
            .and_then(|s| s.trim().parse::<f64>().ok())
        {
            a11y.set_min_numeric_value(min);
        }
        if let Some(max) = el
            .get_attr("aria-valuemax")
            .or_else(|| el.get_attr("max"))
            .and_then(|s| s.trim().parse::<f64>().ok())
        {
            a11y.set_max_numeric_value(max);
        }
    }

    // Heading level (`aria-level` > `h1`..`h6` > ARIA default 2)
    if role == Role::Heading {
        let level = el
            .get_attr("aria-level")
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&n| n >= 1)
            .or(match el.raw_tag.as_str() {
                "h1" => Some(1),
                "h2" => Some(2),
                "h3" => Some(3),
                "h4" => Some(4),
                "h5" => Some(5),
                "h6" => Some(6),
                _ => None,
            })
            .unwrap_or(2);
        a11y.set_level(level);
    }

    // Supported actions
    a11y.add_action(Action::ScrollIntoView);
    if !is_disabled {
        if dom.is_focusable(dom_id) || is_interactive_role(role) {
            a11y.add_action(Action::Focus);
        }
        if is_clickable_role(role) {
            a11y.add_action(Action::Click);
        }
        if !is_read_only && is_value_editable_role(role) {
            a11y.add_action(Action::SetValue);
        }
    }
}

fn parse_toggled(raw: &str) -> Option<Toggled> {
    if raw.eq_ignore_ascii_case("true") {
        Some(Toggled::True)
    } else if raw.eq_ignore_ascii_case("false") {
        Some(Toggled::False)
    } else if raw.eq_ignore_ascii_case("mixed") {
        Some(Toggled::Mixed)
    } else {
        None
    }
}

fn is_value_control_role(role: Role) -> bool {
    matches!(
        role,
        Role::TextInput
            | Role::MultilineTextInput
            | Role::SearchInput
            | Role::PasswordInput
            | Role::EmailInput
            | Role::NumberInput
            | Role::UrlInput
            | Role::PhoneNumberInput
            | Role::DateInput
            | Role::TimeInput
            | Role::ComboBox
            | Role::EditableComboBox
            | Role::SpinButton
    )
}

fn is_value_editable_role(role: Role) -> bool {
    is_value_control_role(role) || role == Role::Slider
}

fn is_clickable_role(role: Role) -> bool {
    matches!(
        role,
        Role::Button
            | Role::Link
            | Role::Tab
            | Role::CheckBox
            | Role::RadioButton
            | Role::Switch
            | Role::MenuItem
            | Role::MenuItemCheckBox
            | Role::MenuItemRadio
            | Role::ListBoxOption
            | Role::ComboBox
            | Role::DisclosureTriangle
            | Role::TreeItem
    )
}

fn is_interactive_role(role: Role) -> bool {
    is_clickable_role(role) || is_value_editable_role(role)
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_dom::Rect;
    use keel_style::StyleEngine;
    use std::collections::HashMap;

    fn node_map(update: &TreeUpdate) -> HashMap<A11yId, &A11yNode> {
        update.nodes.iter().map(|(id, n)| (*id, n)).collect()
    }

    /// Verifies AccessKit's strict structural invariants on every generated `TreeUpdate`.
    fn assert_tree_invariants(update: &TreeUpdate) {
        let map = node_map(update);
        assert_eq!(map.len(), update.nodes.len(), "duplicate NodeIds in update");
        let root_id = update.tree.as_ref().expect("tree metadata present").root;
        assert_eq!(root_id, ROOT_NODE_ID);
        assert!(map.contains_key(&root_id), "root node missing");
        assert!(
            map.contains_key(&update.focus),
            "focus {:?} not present in tree",
            update.focus
        );

        let mut reachable = HashSet::new();
        let mut stack = vec![root_id];
        while let Some(id) = stack.pop() {
            assert!(reachable.insert(id), "cycle or shared child at {:?}", id);
            let node = map.get(&id).expect("child exists in update");
            for &child in node.children() {
                assert!(map.contains_key(&child), "dangling child {:?}", child);
                stack.push(child);
            }
            for &label_ref in node.labelled_by() {
                assert!(
                    map.contains_key(&label_ref),
                    "dangling labelled_by {:?}",
                    label_ref
                );
            }
        }
        assert_eq!(
            reachable.len(),
            map.len(),
            "unreachable orphan nodes in TreeUpdate"
        );
    }

    #[test]
    fn builds_radix_dialog_with_aria_labelledby_modal_and_focus() {
        let mut dom = Dom::new();

        let dialog = dom.create_element("div");
        dom.set_attribute(dialog, "role", "dialog");
        dom.set_attribute(dialog, "aria-modal", "true");
        dom.set_attribute(dialog, "aria-labelledby", "dlg-title dlg-sub");
        dom.node_mut(dialog).unwrap().abs_rect = Rect {
            x: 100.0,
            y: 80.0,
            width: 400.0,
            height: 300.0,
        };

        let title = dom.create_element("h2");
        dom.set_attribute(title, "id", "dlg-title");
        let title_txt = dom.create_text("Delete project");
        dom.append_child(title, title_txt);

        let sub = dom.create_element("p");
        dom.set_attribute(sub, "id", "dlg-sub");
        let sub_txt = dom.create_text("Cannot be undone");
        dom.append_child(sub, sub_txt);

        let close_btn = dom.create_element("button");
        dom.set_attribute(close_btn, "aria-label", "Close dialog");
        let close_icon = dom.create_element("span");
        dom.set_attribute(close_icon, "aria-hidden", "true");
        let x_txt = dom.create_text("×");
        dom.append_child(close_icon, x_txt);
        dom.append_child(close_btn, close_icon);

        dom.append_child(dialog, title);
        dom.append_child(dialog, sub);
        dom.append_child(dialog, close_btn);
        dom.append_child(dom.body_id, dialog);
        dom.set_focus(Some(close_btn));

        let update = build_tree_update(&dom, "Keel Demo", 2.0);
        assert_tree_invariants(&update);
        let map = node_map(&update);

        let root = map[&ROOT_NODE_ID];
        assert_eq!(root.role(), Role::Window);
        assert_eq!(root.label(), Some("Keel Demo"));
        assert_eq!(root.transform(), Some(&Affine::scale(2.0)));

        let dlg = map[&dom_to_a11y_id(dialog)];
        assert_eq!(dlg.role(), Role::Dialog);
        assert!(dlg.is_modal());
        assert_eq!(dlg.label(), Some("Delete project Cannot be undone"));
        assert_eq!(
            dlg.labelled_by(),
            &[dom_to_a11y_id(title), dom_to_a11y_id(sub)]
        );
        assert_eq!(
            dlg.bounds(),
            Some(A11yRect {
                x0: 100.0,
                y0: 80.0,
                x1: 500.0,
                y1: 380.0,
            })
        );

        let heading = map[&dom_to_a11y_id(title)];
        assert_eq!(heading.role(), Role::Heading);
        assert_eq!(heading.level(), Some(2));
        assert_eq!(heading.label(), Some("Delete project"));

        let close = map[&dom_to_a11y_id(close_btn)];
        assert_eq!(close.role(), Role::Button);
        assert_eq!(close.label(), Some("Close dialog"));
        assert!(close.supports_action(Action::Click));
        assert!(close.supports_action(Action::Focus));
        assert!(close.supports_action(Action::ScrollIntoView));
        assert!(!map.contains_key(&dom_to_a11y_id(close_icon)));
        assert!(!map.contains_key(&dom_to_a11y_id(x_txt)));

        assert_eq!(update.focus, dom_to_a11y_id(close_btn));
    }

    #[test]
    fn maps_tablist_tabs_and_listbox_options_with_states() {
        let mut dom = Dom::new();

        let tablist = dom.create_element("div");
        dom.set_attribute(tablist, "role", "tablist");
        dom.set_attribute(tablist, "aria-orientation", "horizontal");

        let tab1 = dom.create_element("button");
        dom.set_attribute(tab1, "role", "tab");
        dom.set_attribute(tab1, "aria-selected", "true");
        let t1 = dom.create_text("Overview");
        dom.append_child(tab1, t1);

        let tab2 = dom.create_element("button");
        dom.set_attribute(tab2, "role", "tab");
        dom.set_attribute(tab2, "aria-selected", "false");
        dom.set_attribute(tab2, "aria-disabled", "true");
        let t2 = dom.create_text("Billing");
        dom.append_child(tab2, t2);

        dom.append_child(tablist, tab1);
        dom.append_child(tablist, tab2);

        let listbox = dom.create_element("div");
        dom.set_attribute(listbox, "role", "listbox");
        dom.set_attribute(listbox, "aria-expanded", "true");

        let opt1 = dom.create_element("div");
        dom.set_attribute(opt1, "role", "option");
        dom.set_attribute(opt1, "aria-selected", "true");
        let o1 = dom.create_text("Tokyo");
        dom.append_child(opt1, o1);

        let opt2 = dom.create_element("div");
        dom.set_attribute(opt2, "role", "option");
        dom.set_attribute(opt2, "aria-selected", "false");
        let o2 = dom.create_text("Seoul");
        dom.append_child(opt2, o2);

        dom.append_child(listbox, opt1);
        dom.append_child(listbox, opt2);

        dom.append_child(dom.body_id, tablist);
        dom.append_child(dom.body_id, listbox);

        let update = build_tree_update(&dom, "Tabs", 1.0);
        assert_tree_invariants(&update);
        let map = node_map(&update);

        assert_eq!(map[&dom_to_a11y_id(tablist)].role(), Role::TabList);
        assert_eq!(
            map[&dom_to_a11y_id(tablist)].orientation(),
            Some(Orientation::Horizontal)
        );

        let a_tab1 = map[&dom_to_a11y_id(tab1)];
        assert_eq!(a_tab1.role(), Role::Tab);
        assert_eq!(a_tab1.is_selected(), Some(true));
        assert_eq!(a_tab1.label(), Some("Overview"));
        assert!(!a_tab1.is_disabled());
        assert!(a_tab1.supports_action(Action::Click));

        let a_tab2 = map[&dom_to_a11y_id(tab2)];
        assert_eq!(a_tab2.role(), Role::Tab);
        assert_eq!(a_tab2.is_selected(), Some(false));
        assert!(a_tab2.is_disabled());
        assert!(!a_tab2.supports_action(Action::Click));
        assert!(!a_tab2.supports_action(Action::Focus));

        let a_lb = map[&dom_to_a11y_id(listbox)];
        assert_eq!(a_lb.role(), Role::ListBox);
        assert_eq!(a_lb.is_expanded(), Some(true));

        let a_opt1 = map[&dom_to_a11y_id(opt1)];
        assert_eq!(a_opt1.role(), Role::ListBoxOption);
        assert_eq!(a_opt1.is_selected(), Some(true));
        assert_eq!(a_opt1.label(), Some("Tokyo"));

        let a_opt2 = map[&dom_to_a11y_id(opt2)];
        assert_eq!(a_opt2.role(), Role::ListBoxOption);
        assert_eq!(a_opt2.is_selected(), Some(false));
        assert_eq!(a_opt2.label(), Some("Seoul"));
    }

    #[test]
    fn prunes_aria_hidden_display_none_and_hidden_attr_subtrees() {
        let mut dom = Dom::new();

        let aria_hidden = dom.create_element("div");
        dom.set_attribute(aria_hidden, "aria-hidden", "true");
        let hidden_child = dom.create_element("button");
        let hidden_txt = dom.create_text("Secret");
        dom.append_child(hidden_child, hidden_txt);
        dom.append_child(aria_hidden, hidden_child);

        let display_none = dom.create_element("div");
        dom.set_attribute(display_none, "style", "display: none;");
        let dn_child = dom.create_element("button");
        dom.append_child(display_none, dn_child);

        let html_hidden = dom.create_element("section");
        dom.set_attribute(html_hidden, "hidden", "");
        let hh_child = dom.create_element("p");
        dom.append_child(html_hidden, hh_child);

        let visible_btn = dom.create_element("button");
        let vis_txt = dom.create_text("Visible");
        dom.append_child(visible_btn, vis_txt);

        dom.append_child(dom.body_id, aria_hidden);
        dom.append_child(dom.body_id, display_none);
        dom.append_child(dom.body_id, html_hidden);
        dom.append_child(dom.body_id, visible_btn);

        // Run real Stylo resolution so `display: none` is reflected in `computed_values()`.
        let mut style = StyleEngine::new(dom.shared_lock.clone(), 800.0, 600.0, 1.0);
        style.resolve(&mut dom);

        // Focus a pruned element -> TreeUpdate.focus must safely fall back to ROOT_NODE_ID.
        dom.set_focus(Some(hidden_child));

        let update = build_tree_update(&dom, "Prune Test", 1.0);
        assert_tree_invariants(&update);
        let map = node_map(&update);

        assert!(!map.contains_key(&dom_to_a11y_id(aria_hidden)));
        assert!(!map.contains_key(&dom_to_a11y_id(hidden_child)));
        assert!(!map.contains_key(&dom_to_a11y_id(display_none)));
        assert!(!map.contains_key(&dom_to_a11y_id(dn_child)));
        assert!(!map.contains_key(&dom_to_a11y_id(html_hidden)));
        assert!(!map.contains_key(&dom_to_a11y_id(hh_child)));
        assert!(map.contains_key(&dom_to_a11y_id(visible_btn)));
        assert_eq!(update.focus, ROOT_NODE_ID);
    }

    #[test]
    fn maps_inputs_checkbox_switch_live_regions_and_actions() {
        let mut dom = Dom::new();

        let text_input = dom.create_element("input");
        dom.set_attribute(text_input, "type", "text");
        dom.set_attribute(text_input, "placeholder", "Enter email");
        dom.set_attribute(text_input, "value", "user@keel.dev");

        let checkbox = dom.create_element("input");
        dom.set_attribute(checkbox, "type", "checkbox");
        dom.set_attribute(checkbox, "checked", "");
        dom.set_attribute(checkbox, "aria-label", "Remember me");

        let switch_el = dom.create_element("button");
        dom.set_attribute(switch_el, "role", "switch");
        dom.set_attribute(switch_el, "aria-checked", "mixed");
        dom.set_attribute(switch_el, "title", "Dark mode");

        let alert = dom.create_element("div");
        dom.set_attribute(alert, "role", "alert");
        let alert_txt = dom.create_text("Saved!");
        dom.append_child(alert, alert_txt);

        let status = dom.create_element("div");
        dom.set_attribute(status, "aria-live", "polite");

        dom.append_child(dom.body_id, text_input);
        dom.append_child(dom.body_id, checkbox);
        dom.append_child(dom.body_id, switch_el);
        dom.append_child(dom.body_id, alert);
        dom.append_child(dom.body_id, status);

        let update = build_tree_update(&dom, "Form", 1.5);
        assert_tree_invariants(&update);
        let map = node_map(&update);

        let ti = map[&dom_to_a11y_id(text_input)];
        assert_eq!(ti.role(), Role::TextInput);
        assert_eq!(ti.placeholder(), Some("Enter email"));
        assert_eq!(ti.label(), Some("Enter email"));
        assert_eq!(ti.value(), Some("user@keel.dev"));
        assert!(ti.supports_action(Action::Focus));
        assert!(ti.supports_action(Action::SetValue));

        let cb = map[&dom_to_a11y_id(checkbox)];
        assert_eq!(cb.role(), Role::CheckBox);
        assert_eq!(cb.label(), Some("Remember me"));
        assert_eq!(cb.toggled(), Some(Toggled::True));
        assert!(cb.supports_action(Action::Click));

        let sw = map[&dom_to_a11y_id(switch_el)];
        assert_eq!(sw.role(), Role::Switch);
        assert_eq!(sw.label(), Some("Dark mode"));
        assert_eq!(sw.toggled(), Some(Toggled::Mixed));

        let al = map[&dom_to_a11y_id(alert)];
        assert_eq!(al.role(), Role::Alert);
        assert_eq!(al.live(), Some(Live::Assertive));
        assert_eq!(al.label(), Some("Saved!"));

        let st = map[&dom_to_a11y_id(status)];
        assert_eq!(st.live(), Some(Live::Polite));
    }

    #[test]
    fn translates_action_requests_back_to_dom_ids() {
        let dom_id = 42usize;
        let a11y_id = dom_to_a11y_id(dom_id);

        assert_eq!(
            translate_action_request(&ActionRequest {
                action: Action::Click,
                target_tree: TreeId::ROOT,
                target_node: a11y_id,
                data: None,
            }),
            Some(A11yAction::Click(dom_id))
        );

        assert_eq!(
            translate_action_request(&ActionRequest {
                action: Action::Focus,
                target_tree: TreeId::ROOT,
                target_node: a11y_id,
                data: None,
            }),
            Some(A11yAction::Focus(dom_id))
        );

        assert_eq!(
            translate_action_request(&ActionRequest {
                action: Action::SetValue,
                target_tree: TreeId::ROOT,
                target_node: a11y_id,
                data: Some(ActionData::Value("hello".into())),
            }),
            Some(A11yAction::SetValue {
                node_id: dom_id,
                value: "hello".to_string(),
            })
        );

        assert_eq!(
            translate_action_request(&ActionRequest {
                action: Action::ScrollIntoView,
                target_tree: TreeId::ROOT,
                target_node: a11y_id,
                data: None,
            }),
            Some(A11yAction::ScrollIntoView(dom_id))
        );

        // Root window node (0) has no corresponding DOM node.
        assert_eq!(
            translate_action_request(&ActionRequest {
                action: Action::Click,
                target_tree: TreeId::ROOT,
                target_node: ROOT_NODE_ID,
                data: None,
            }),
            None
        );

        // SetValue without payload is ignored.
        assert_eq!(
            translate_action_request(&ActionRequest {
                action: Action::SetValue,
                target_tree: TreeId::ROOT,
                target_node: a11y_id,
                data: None,
            }),
            None
        );
    }
}
