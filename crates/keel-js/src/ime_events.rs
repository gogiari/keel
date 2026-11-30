use crate::{V8Runtime, format_tc_error};
use keel_dom::{Dom, NodeId};

/// Updates Rust DOM IME preedit state and dispatches standard W3C
/// `CompositionEvent` (`compositionstart` / `compositionupdate`) + `InputEvent`
/// (`inputType: "insertCompositionText"`, `isComposing: true`) into V8.
pub(crate) fn dispatch_ime_preedit(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    text: &str,
    cursor_bytes: Option<(usize, usize)>,
) -> Result<(), String> {
    if !dom.ime_preedit(text, cursor_bytes) {
        return Ok(());
    }
    let (c_start, c_end) = match cursor_bytes {
        Some((s, e)) => (s as i32, e as i32),
        None => (-1, -1),
    };
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelDispatchImePreedit").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelDispatchImePreedit missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let vtext = v8::String::new(tc, text).unwrap().into();
        let vs = v8::Integer::new(tc, c_start).into();
        let ve = v8::Integer::new(tc, c_end).into();
        let recv = v8::undefined(tc).into();
        if func.call(tc, recv, &[vtext, vs, ve]).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}

/// Commits IME text into Rust DOM at the active caret, clears preedit, and dispatches
/// W3C `compositionend` + `InputEvent` (`inputType: "insertText"`, `isComposing: false`)
/// compatible with React 18 controlled inputs.
pub(crate) fn dispatch_ime_commit(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    text: &str,
) -> Result<(), String> {
    if dom.ime_commit(text).is_none() {
        return Ok(());
    }
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelDispatchImeCommit").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelDispatchImeCommit missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let vtext = v8::String::new(tc, text).unwrap().into();
        let recv = v8::undefined(tc).into();
        if func.call(tc, recv, &[vtext]).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}

/// Cancels any active IME composition in Rust DOM and dispatches `compositionend` (`data: ""`).
pub(crate) fn dispatch_ime_cancel(rt: &mut V8Runtime, dom: &mut Dom) -> Result<(), String> {
    dom.ime_cancel();
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelDispatchImeCancel").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelDispatchImeCancel missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let recv = v8::undefined(tc).into();
        if func.call(tc, recv, &[]).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}

/// Applies a clamped scroll offset to `target_id` in Rust DOM and dispatches a DOM `scroll` event.
pub(crate) fn dispatch_scroll(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    target_id: NodeId,
    scroll_left: f32,
    scroll_top: f32,
) -> Result<(), String> {
    let (clamped, _) = dom.set_scroll_offset(target_id, scroll_left, scroll_top);
    rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelDispatchScroll").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelDispatchScroll missing".to_string())?;
        v8::tc_scope!(let tc, scope);
        let vtarget = v8::Number::new(tc, target_id as f64).into();
        let vx = v8::Number::new(tc, clamped[0] as f64).into();
        let vy = v8::Number::new(tc, clamped[1] as f64).into();
        let recv = v8::undefined(tc).into();
        if func.call(tc, recv, &[vtarget, vx, vy]).is_none() {
            return Err(format_tc_error(tc));
        }
        Ok(())
    })
}
