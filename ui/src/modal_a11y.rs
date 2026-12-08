//! Shared accessible modal-dialog lifecycle (`role="dialog"`, `aria-modal="true"`):
//!
//! - Maintains a dialog stack (`DIALOG_STACK`) so stacked modals (such as
//!   `Confirm Ban` or `InviteViaDmPickerModal` over `MemberInfoModal`, or
//!   `Confirm delete` over `DmThreadModal`) route `Escape` and `Tab`/`Shift+Tab`
//!   trapping strictly to the topmost open dialog.
//! - Honors `ev.default_prevented()` and `!ev.repeat()` on `Escape`, and
//!   dispatches `on_close` through `crate::util::defer` (respecting River's
//!   Dioxus WASM signal-safety rules) while guarding against invoking a dropped
//!   handler after unmount.
//! - Moves initial focus into the dialog container (`tabindex="-1"`) on mount
//!   unless a descendant already holds focus.
//! - Traps `Tab`/`Shift+Tab` within rendered focusable descendants (including
//!   `<summary>`, excluding `display: none` ancestors and collapsed `<details>`
//!   bodies, and catching disabled/non-tabbable active elements).
//! - Restores focus to the triggering control on unmount if it is still
//!   connected, enabled, and rendered.

use dioxus::prelude::*;

#[cfg(any(target_arch = "wasm32", test))]
mod stack {
    use std::cell::{Cell, RefCell};

    thread_local! {
        static NEXT_TOKEN: Cell<u64> = const { Cell::new(1) };
        static DIALOG_STACK: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn push_dialog() -> u64 {
        let token = NEXT_TOKEN.with(|n| {
            let cur = n.get();
            n.set(cur + 1);
            cur
        });
        DIALOG_STACK.with(|s| s.borrow_mut().push(token));
        token
    }

    pub(super) fn pop_dialog(token: u64) {
        DIALOG_STACK.with(|s| s.borrow_mut().retain(|&t| t != token));
    }

    pub(super) fn is_topmost(token: u64) -> bool {
        DIALOG_STACK.with(|s| s.borrow().last().copied() == Some(token))
    }

    pub(super) fn should_handle_escape(repeat: bool, blocked: bool) -> bool {
        !repeat && !blocked
    }
}

/// Check whether `el` is visually rendered and reachable for keyboard focus
/// (neither `hidden`, `aria-hidden="true"`, `[inert]/[hidden]` ancestor,
/// `display: none` on self or any ancestor, `visibility: hidden`/`collapse`,
/// nor inside a collapsed `<details>` body).
#[cfg(target_arch = "wasm32")]
fn is_element_rendered(win: &web_sys::Window, el: &web_sys::HtmlElement) -> bool {
    if el.hidden()
        || el.get_attribute("aria-hidden").as_deref() == Some("true")
        || el.closest("[inert], [hidden]").ok().flatten().is_some()
    {
        return false;
    }
    if let Ok(Some(cs)) = win.get_computed_style(el) {
        let disp = cs.get_property_value("display").unwrap_or_default();
        let vis = cs.get_property_value("visibility").unwrap_or_default();
        if disp == "none" || vis == "hidden" || vis == "collapse" {
            return false;
        }
    }
    let mut prev: web_sys::Element = el.clone().into();
    let mut cur = prev.parent_element();
    while let Some(parent) = cur {
        if let Ok(Some(cs)) = win.get_computed_style(&parent) {
            let disp = cs.get_property_value("display").unwrap_or_default();
            if disp == "none" {
                return false;
            }
        }
        if parent.tag_name().eq_ignore_ascii_case("DETAILS")
            && !parent.has_attribute("open")
            && !prev.tag_name().eq_ignore_ascii_case("SUMMARY")
        {
            return false;
        }
        prev = parent;
        cur = prev.parent_element();
    }
    true
}

/// Mount this zero-DOM component INSIDE a modal's open branch so the dialog
/// lifecycle (`DIALOG_STACK` push/pop, initial focus, `Tab`/`Shift+Tab` trap,
/// topmost-only `Escape`, and opener focus restoration) matches the modal's
/// open/closed state even when the outer modal component stays mounted.
#[component]
pub(crate) fn DialogA11yGuard(
    dialog_id: String,
    #[props(default)] on_close: Option<EventHandler<()>>,
    #[props(default)] escape_blocked: Option<Signal<bool>>,
) -> Element {
    use_dialog_a11y(dialog_id, on_close, escape_blocked);
    rsx! {}
}

pub(crate) fn use_dialog_a11y(
    dialog_id: impl Into<String>,
    on_close: Option<EventHandler<()>>,
    escape_blocked: Option<Signal<bool>>,
) {
    let dialog_id = dialog_id.into();
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (dialog_id, on_close, escape_blocked);
    }

    #[cfg(target_arch = "wasm32")]
    {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        use wasm_bindgen::closure::Closure;
        use wasm_bindgen::JsCast;

        type KeydownClosure = Closure<dyn FnMut(web_sys::KeyboardEvent)>;
        type KeydownListenerSlot = Rc<RefCell<Option<KeydownClosure>>>;

        let (token, opener, alive, escape_in_flight): (
            u64,
            Option<web_sys::HtmlElement>,
            Rc<Cell<bool>>,
            Rc<Cell<bool>>,
        ) = use_hook(|| {
            let active = web_sys::window().and_then(|w| w.document()).and_then(|d| {
                let el = d.active_element()?;
                let el_node: &web_sys::Node = el.as_ref();
                let is_body = d.body().is_some_and(|b| {
                    <web_sys::HtmlElement as AsRef<web_sys::Node>>::as_ref(&b) == el_node
                });
                if is_body {
                    None
                } else {
                    el.dyn_into::<web_sys::HtmlElement>().ok()
                }
            });
            let tok = stack::push_dialog();
            (
                tok,
                active,
                Rc::new(Cell::new(true)),
                Rc::new(Cell::new(false)),
            )
        });

        // Move initial focus into the dialog container on first mount if a
        // descendant did not already claim focus (e.g. via `onmounted`).
        let mut did_initial_focus = use_signal(|| false);
        let effect_dialog_id = dialog_id.clone();
        use_effect(move || {
            if *did_initial_focus.peek() {
                return;
            }
            if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                if let Some(dialog) = doc.get_element_by_id(&effect_dialog_id) {
                    did_initial_focus.set(true);
                    let active_in_dialog = doc
                        .active_element()
                        .is_some_and(|a| dialog.contains(Some(a.as_ref())));
                    if !active_in_dialog {
                        if let Ok(dlg_html) = dialog.dyn_into::<web_sys::HtmlElement>() {
                            let _ = dlg_html.focus();
                        }
                    }
                }
            }
        });

        let alive_for_key = alive.clone();
        let escape_in_flight_for_key = escape_in_flight.clone();
        let listener_slot: KeydownListenerSlot = use_hook(|| {
            let slot: KeydownListenerSlot = Rc::new(RefCell::new(None));
            let listener_dialog_id = dialog_id.clone();
            let selector = format!(
                "#{listener_dialog_id} button:not([disabled]), \
                 #{listener_dialog_id} a[href], \
                 #{listener_dialog_id} summary, \
                 #{listener_dialog_id} input:not([disabled]):not([type=\"hidden\"]), \
                 #{listener_dialog_id} textarea:not([disabled]), \
                 #{listener_dialog_id} select:not([disabled]), \
                 #{listener_dialog_id} [tabindex]:not([tabindex=\"-1\"])"
            );

            let closure = Closure::wrap(Box::new(move |ev: web_sys::KeyboardEvent| {
                if ev.is_composing() || ev.default_prevented() || !stack::is_topmost(token) {
                    return;
                }
                let key = ev.key();
                if key == "Escape" {
                    let blocked = escape_blocked
                        .is_some_and(|sig| sig.try_peek().map(|v| *v).unwrap_or(false));
                    if stack::should_handle_escape(ev.repeat(), blocked) {
                        if let Some(handler) = on_close {
                            ev.prevent_default();
                            if !escape_in_flight_for_key.replace(true) {
                                let alive_deferred = alive_for_key.clone();
                                let inflight_deferred = escape_in_flight_for_key.clone();
                                crate::util::defer(move || {
                                    inflight_deferred.set(false);
                                    if alive_deferred.get() {
                                        handler.call(());
                                    }
                                });
                            }
                        }
                    }
                    return;
                }
                if key != "Tab" || ev.ctrl_key() || ev.alt_key() || ev.meta_key() {
                    return;
                }
                let Some(win) = web_sys::window() else {
                    return;
                };
                let Some(doc) = win.document() else {
                    return;
                };
                let Some(dialog) = doc.get_element_by_id(&listener_dialog_id) else {
                    return;
                };
                let Ok(nodes) = doc.query_selector_all(&selector) else {
                    return;
                };
                let mut focusables: Vec<web_sys::HtmlElement> = Vec::new();
                for i in 0..nodes.length() {
                    let Some(node) = nodes.item(i) else {
                        continue;
                    };
                    let Ok(el) = node.dyn_into::<web_sys::HtmlElement>() else {
                        continue;
                    };
                    if el.tab_index() < 0 || !is_element_rendered(&win, &el) {
                        continue;
                    }
                    focusables.push(el);
                }

                if focusables.is_empty() {
                    ev.prevent_default();
                    if let Ok(dlg) = dialog.dyn_into::<web_sys::HtmlElement>() {
                        let _ = dlg.focus();
                    }
                    return;
                }

                let active = doc.active_element();
                let active_in_dialog = active
                    .as_ref()
                    .is_some_and(|a| dialog.contains(Some(a.as_ref())));
                let first = &focusables[0];
                let last = &focusables[focusables.len() - 1];

                if !active_in_dialog {
                    ev.prevent_default();
                    let target = if ev.shift_key() { last } else { first };
                    let _ = target.focus();
                    return;
                }

                if let Some(active_el) = active {
                    let active_node: &web_sys::Node = active_el.as_ref();
                    let dialog_node: &web_sys::Node = dialog.as_ref();
                    let active_is_focusable = focusables.iter().any(|f| {
                        let f_node: &web_sys::Node = f.as_ref();
                        f_node == active_node
                    });
                    if active_node == dialog_node || !active_is_focusable {
                        ev.prevent_default();
                        let target = if ev.shift_key() { last } else { first };
                        let _ = target.focus();
                    } else if ev.shift_key() {
                        if active_node == first.as_ref() {
                            ev.prevent_default();
                            let _ = last.focus();
                        }
                    } else if active_node == last.as_ref() {
                        ev.prevent_default();
                        let _ = first.focus();
                    }
                }
            }) as Box<dyn FnMut(web_sys::KeyboardEvent)>);

            if let Some(win) = web_sys::window() {
                let _ = win
                    .add_event_listener_with_callback("keydown", closure.as_ref().unchecked_ref());
            }
            *slot.borrow_mut() = Some(closure);
            slot
        });

        use_drop(move || {
            alive.set(false);
            stack::pop_dialog(token);
            if let Some(closure) = listener_slot.borrow_mut().take() {
                if let Some(win) = web_sys::window() {
                    let _ = win.remove_event_listener_with_callback(
                        "keydown",
                        closure.as_ref().unchecked_ref(),
                    );
                }
            }
            if let Some(el) = opener {
                if el.is_connected() {
                    if let Some(win) = web_sys::window() {
                        if !el.has_attribute("disabled") && is_element_rendered(&win, &el) {
                            let _ = el.focus();
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::stack;

    #[test]
    fn stacked_dialogs_route_only_to_topmost_and_pop_cleanly() {
        let outer = stack::push_dialog();
        assert!(stack::is_topmost(outer));

        let inner = stack::push_dialog();
        assert!(!stack::is_topmost(outer));
        assert!(stack::is_topmost(inner));

        stack::pop_dialog(inner);
        assert!(stack::is_topmost(outer));
        assert!(!stack::is_topmost(inner));

        stack::pop_dialog(outer);
        assert!(!stack::is_topmost(outer));
    }

    #[test]
    fn out_of_order_and_unknown_pops_preserve_topmost() {
        let outer = stack::push_dialog();
        let inner = stack::push_dialog();
        stack::pop_dialog(u64::MAX);
        assert!(stack::is_topmost(inner));
        stack::pop_dialog(outer);
        assert!(stack::is_topmost(inner));
        stack::pop_dialog(outer);
        assert!(stack::is_topmost(inner));
        stack::pop_dialog(inner);
        assert!(!stack::is_topmost(inner));
    }

    #[test]
    fn escape_gating_blocks_repeat_and_inflight_work() {
        assert!(stack::should_handle_escape(false, false));
        assert!(!stack::should_handle_escape(true, false));
        assert!(!stack::should_handle_escape(false, true));
        assert!(!stack::should_handle_escape(true, true));
    }
}
