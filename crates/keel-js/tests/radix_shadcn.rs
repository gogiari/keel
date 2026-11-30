use keel_dom::Dom;
use keel_js::{JsRuntime, KeyEventInit, V8Runtime, create_base_snapshot};
use keel_layout::{TextContext, hit_test, layout_document};
use keel_style::StyleEngine;
use std::path::{Path, PathBuf};
use std::process::Command;

struct TestHarness {
    dom: Dom,
    style: StyleEngine,
    text: TextContext,
    js: V8Runtime,
    width: f32,
    height: f32,
    last_gen: u64,
}

impl TestHarness {
    fn boot(app_rel: &str, width: f32, height: f32) -> Self {
        Self::boot_inner(app_rel, width, height, None)
    }

    fn boot_with_snapshot(app_rel: &str, width: f32, height: f32, snapshot: Vec<u8>) -> Self {
        Self::boot_inner(app_rel, width, height, Some(snapshot))
    }

    fn boot_inner(app_rel: &str, width: f32, height: f32, snapshot: Option<Vec<u8>>) -> Self {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let app_dir = repo_root.join(app_rel);
        let bundle_js = app_dir.join(".keel/bundle.js");
        let bundle_css = app_dir.join(".keel/bundle.css");

        if !bundle_js.exists() || !bundle_css.exists() {
            let status = Command::new("node")
                .arg(repo_root.join("packages/cli/bin/keel.mjs"))
                .arg("bundle")
                .arg(app_rel)
                .current_dir(&repo_root)
                .status()
                .expect("failed to invoke keel bundle CLI");
            assert!(status.success(), "keel bundle failed for {app_rel}");
        }

        let mut dom = Dom::new();
        let mut style = StyleEngine::new(dom.shared_lock.clone(), width, height, 2.0);
        let mut text = TextContext::new();

        if Path::new(&bundle_css).exists() {
            let css = std::fs::read_to_string(&bundle_css).expect("read bundle.css");
            style.add_author_stylesheet(&css);
        }

        let mut js = match snapshot {
            Some(bytes) => {
                V8Runtime::from_snapshot_owned(bytes, &mut dom, width, height, 2.0)
                    .expect("boot V8 from snapshot")
            }
            None => V8Runtime::new(&mut dom, width, height, 2.0).expect("boot V8"),
        };
        let code = std::fs::read_to_string(&bundle_js).expect("read bundle.js");

        js.with_layout_context(&mut style, &mut text, width, height, |rt| {
            rt.eval(&mut dom, &code, &bundle_js.to_string_lossy())?;
            rt.tick(&mut dom)
        })
        .expect("eval bundle");

        style.resolve(&mut dom);
        layout_document(&mut dom, &mut text, width, height);
        js.with_layout_context(&mut style, &mut text, width, height, |rt| {
            rt.notify_layout_updated(&mut dom)?;
            rt.tick(&mut dom)
        })
        .expect("initial layout tick");
        style.resolve(&mut dom);
        layout_document(&mut dom, &mut text, width, height);
        let last_gen = dom.generation;
        js.mark_layout_generation(last_gen);

        Self {
            dom,
            style,
            text,
            js,
            width,
            height,
            last_gen,
        }
    }

    fn sync(&mut self) {
        for _ in 0..3 {
            let w = self.width;
            let h = self.height;
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            self.js
                .with_layout_context(style, text, w, h, |rt| rt.tick(dom))
                .expect("tick");
            if self.dom.generation == self.last_gen {
                break;
            }
            self.style.resolve(&mut self.dom);
            layout_document(&mut self.dom, &mut self.text, self.width, self.height);
            self.last_gen = self.dom.generation;
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            self.js
                .with_layout_context(style, text, w, h, |rt| rt.notify_layout_updated(dom))
                .expect("notify layout");
        }
    }

    fn click_point(&mut self, x: f32, y: f32) {
        let target = hit_test(&self.dom, x, y).expect("hit_test should find target");
        let w = self.width;
        let h = self.height;
        {
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            self.js
                .with_layout_context(style, text, w, h, |rt| {
                    rt.dispatch_pointer(dom, "pointerdown", target, x, y, 0)?;
                    rt.dispatch_pointer(dom, "mousedown", target, x, y, 0)
                })
                .expect("pointerdown");
        }
        self.sync();

        let target_up = hit_test(&self.dom, x, y).unwrap_or(target);
        {
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            self.js
                .with_layout_context(style, text, w, h, |rt| {
                    rt.dispatch_pointer(dom, "pointerup", target_up, x, y, 0)?;
                    rt.dispatch_pointer(dom, "mouseup", target_up, x, y, 0)?;
                    rt.dispatch_pointer(dom, "click", target_up, x, y, 0)
                })
                .expect("pointerup/click");
        }
        self.sync();
    }

    fn click_id(&mut self, id: &str) {
        let nid = self
            .dom
            .get_element_by_id(id)
            .unwrap_or_else(|| panic!("element #{id} not found"));
        let r = self.dom.get_bounding_client_rect(nid);
        assert!(
            r.width > 0.0 && r.height > 0.0,
            "element #{id} has zero rect: {r:?}"
        );
        self.click_point(r.x + r.width * 0.5, r.y + r.height * 0.5);
    }

    fn press_key(&mut self, key: &str, code: &str) {
        let init = KeyEventInit {
            key,
            code,
            ..Default::default()
        };
        let w = self.width;
        let h = self.height;
        {
            let dom = &mut self.dom;
            let style = &mut self.style;
            let text = &mut self.text;
            self.js
                .with_layout_context(style, text, w, h, |rt| {
                    rt.dispatch_keyboard(dom, "keydown", &init)?;
                    rt.dispatch_keyboard(dom, "keyup", &init)
                })
                .expect("keyboard");
        }
        self.sync();
    }

    fn text_of(&self, id: &str) -> String {
        let nid = self
            .dom
            .get_element_by_id(id)
            .unwrap_or_else(|| panic!("element #{id} not found"));
        self.dom.collect_text(nid)
    }

    fn assert_no_js_errors(&mut self) {
        let errors: Vec<String> = self
            .js
            .take_logs()
            .into_iter()
            .filter(|(lvl, _)| *lvl >= 2)
            .map(|(_, m)| m)
            .collect();
        assert!(errors.is_empty(), "unexpected JS errors: {errors:?}");
    }
}

#[test]
fn radix_tabs_dialog_popover_and_select_end_to_end() {
    let mut app = TestHarness::boot("examples/radix-shadcn", 1120.0, 740.0);
    app.assert_no_js_errors();

    // 1. Tabs: initial state -> switch by click -> switch by ArrowRight keyboard navigation
    assert_eq!(app.text_of("active-tab-readout"), "account");
    let panel_account = app.dom.get_element_by_id("panel-account").unwrap();
    let panel_security = app.dom.get_element_by_id("panel-security").unwrap();
    assert_eq!(app.dom.get_computed_style_property(panel_account, "display"), "flex");
    assert_eq!(app.dom.get_computed_style_property(panel_security, "display"), "none");

    app.click_id("tab-security");
    assert_eq!(app.text_of("active-tab-readout"), "security");
    assert_eq!(
        app.dom.get_attribute(app.dom.get_element_by_id("tab-security").unwrap(), "data-state"),
        Some("active")
    );
    assert_eq!(app.dom.get_computed_style_property(panel_security, "display"), "flex");
    assert_eq!(app.dom.get_computed_style_property(panel_account, "display"), "none");

    // Roving focus via ArrowRight should move to Billing tab and activate it
    app.press_key("ArrowRight", "ArrowRight");
    assert_eq!(app.text_of("active-tab-readout"), "billing");

    // 2. Dialog: open via click -> portal mounts under body -> FocusScope focuses input -> Escape closes
    assert!(app.dom.get_element_by_id("dialog-content").is_none());
    app.click_id("dialog-trigger");
    let dialog_content = app
        .dom
        .get_element_by_id("dialog-content")
        .expect("Dialog.Content should mount via portal");
    assert!(app.dom.contains(app.dom.body_id, dialog_content));
    let dialog_rect = app.dom.get_bounding_client_rect(dialog_content);
    assert!(dialog_rect.width >= 400.0 && dialog_rect.height >= 150.0);
    // FocusScope should focus the first tabbable input inside the dialog
    let name_input = app.dom.get_element_by_id("dialog-name-input").unwrap();
    assert_eq!(app.dom.active_element, Some(name_input));

    // Close via Escape key
    app.press_key("Escape", "Escape");
    assert!(
        app.dom.get_element_by_id("dialog-content").is_none(),
        "Escape should dismiss Radix Dialog"
    );

    // Re-open Dialog and close via Save button
    app.click_id("dialog-trigger");
    assert!(app.dom.get_element_by_id("dialog-content").is_some());
    app.click_id("dialog-save");
    assert!(app.dom.get_element_by_id("dialog-content").is_none());
    assert_eq!(app.text_of("dialog-status-readout"), "Saved: Keel Desktop");

    // 3. Popover: toggle open via click -> positioned below trigger by Floating UI -> dismiss via outside pointerdown
    assert!(app.dom.get_element_by_id("popover-content").is_none());
    let trigger_rect = app
        .dom
        .get_bounding_client_rect(app.dom.get_element_by_id("popover-trigger").unwrap());
    app.click_id("popover-trigger");
    let popover = app
        .dom
        .get_element_by_id("popover-content")
        .expect("Popover.Content should mount");
    let pop_rect = app.dom.get_bounding_client_rect(popover);
    assert!(
        pop_rect.y >= trigger_rect.y + trigger_rect.height,
        "Popover should be positioned below trigger: trigger={trigger_rect:?}, popover={pop_rect:?}"
    );
    // Dismiss via outside click (top-left padding area outside popover)
    app.click_point(10.0, 10.0);
    assert!(
        app.dom.get_element_by_id("popover-content").is_none(),
        "Outside click should dismiss Radix Popover"
    );

    // 4. Select: open via click -> choose option -> verify readout updated & popup closed
    assert_eq!(app.text_of("selected-engine-readout"), "V8 152 (Fast API)");
    app.click_id("select-trigger");
    assert!(
        app.dom.get_element_by_id("select-content").is_some(),
        "Select.Content should open"
    );
    app.click_id("select-opt-stylo");
    assert!(
        app.dom.get_element_by_id("select-content").is_none(),
        "Select.Content should close after choosing option"
    );
    assert_eq!(app.text_of("selected-engine-readout"), "Mozilla Stylo 0.24");
    assert!(app.text_of("select-trigger").contains("Mozilla Stylo 0.24"));

    app.assert_no_js_errors();
}

#[test]
fn react_tailwind_v0_example_remains_intact() {
    let mut app = TestHarness::boot("examples/react-tailwind", 1120.0, 740.0);
    app.assert_no_js_errors();
    assert_eq!(app.text_of("counter-value"), "Clicks: 0");
    app.click_id("btn-increment");
    app.click_id("btn-increment");
    assert_eq!(app.text_of("counter-value"), "Clicks: 2");
    app.click_id("tab-engine");
    app.click_id("btn-add");
    app.assert_no_js_errors();
}

#[test]
fn snapshot_boot_runs_radix_dialog_and_reclaims_unmounted_slab_nodes() {
    let snapshot = create_base_snapshot().expect("create base snapshot");
    let mut app = TestHarness::boot_with_snapshot("examples/radix-shadcn", 1120.0, 740.0, snapshot);
    app.assert_no_js_errors();

    // Warm up one open/close cycle, then collect garbage to get steady-state baseline.
    app.click_id("dialog-trigger");
    assert!(app.dom.get_element_by_id("dialog-content").is_some());
    app.press_key("Escape", "Escape");
    assert!(app.dom.get_element_by_id("dialog-content").is_none());
    app.js.collect_garbage(&mut app.dom);
    let baseline = app.dom.nodes.len();

    // Open and close Dialog 5 times; detached portal nodes must be reclaimed on GC.
    for _ in 0..5 {
        app.click_id("dialog-trigger");
        assert!(app.dom.get_element_by_id("dialog-content").is_some());
        app.press_key("Escape", "Escape");
        assert!(app.dom.get_element_by_id("dialog-content").is_none());
    }
    let before_gc = app.dom.nodes.len();
    app.js.collect_garbage(&mut app.dom);
    let after_gc = app.dom.nodes.len();

    assert!(
        after_gc < before_gc,
        "expected Slab reclamation after Radix Dialog unmount GC (before={before_gc}, after={after_gc})"
    );
    assert!(
        after_gc <= baseline + 4,
        "expected bounded Slab node count after 5 Dialog cycles (baseline={baseline}, after_gc={after_gc})"
    );
    app.assert_no_js_errors();
}

#[test]
fn react18_controlled_input_receives_korean_hangul_ime_commit() {
    let mut app = TestHarness::boot("examples/radix-shadcn", 1120.0, 740.0);
    app.assert_no_js_errors();

    // Open Radix Dialog which auto-focuses React 18 controlled <input id="dialog-name-input" />
    app.click_id("dialog-trigger");
    let input_id = app
        .dom
        .get_element_by_id("dialog-name-input")
        .expect("dialog-name-input");
    assert_eq!(app.dom.active_element, Some(input_id));

    // Clear initial controlled value via JS/DOM, then compose Korean Hangul "간" + "다"
    let w = app.width;
    let h = app.height;
    {
        let dom = &mut app.dom;
        let style = &mut app.style;
        let text = &mut app.text;
        app.js
            .with_layout_context(style, text, w, h, |rt| {
                rt.dispatch_ime_preedit(dom, "ㄱ", Some((0, "ㄱ".len())))?;
                rt.dispatch_ime_preedit(dom, "가", Some((0, "가".len())))?;
                rt.dispatch_ime_preedit(dom, "간", Some((0, "간".len())))?;
                rt.dispatch_ime_preedit(dom, "", None)?;
                rt.dispatch_ime_commit(dom, "간")
            })
            .expect("korean ime commit");
    }
    app.sync();

    assert_eq!(app.dom.input_value(input_id), "Keel Desktop간");

    // Click Save button to prove React 18's controlled component state received the committed Hangul!
    app.click_id("dialog-save");
    assert_eq!(app.text_of("dialog-status-readout"), "Saved: Keel Desktop간");
    app.assert_no_js_errors();
}
