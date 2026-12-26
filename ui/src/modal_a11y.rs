//! Shared accessible modal-dialog lifecycle (`role="dialog"`, `aria-modal="true"`):
//!
//! - Maintains a dialog stack (`DIALOG_STACK`) so stacked modals (such as
//!   `Confirm Ban` or `InviteViaDmPickerModal` over `MemberInfoModal`, or
//!   `Confirm delete` over `DmThreadModal`) route `Escape` and `Tab`/`Shift+Tab`
//!   trapping strictly to the topmost open dialog.
//! - Honors `ev.default_prevented()`, `!ev.repeat()`, and unmodified keys on
//!   `Escape`, and dispatches `on_close` through `crate::util::defer`
//!   (respecting River's Dioxus WASM signal-safety rules) while guarding
//!   against invoking a dropped handler after unmount.
//! - Moves initial focus into the dialog container (`tabindex="-1"`) on mount
//!   using `preventScroll: true` unless a descendant already holds focus.
//! - Traps `Tab`/`Shift+Tab` within rendered focusable descendants (including
//!   `<summary>`, excluding disabled controls, `[aria-hidden="true"]` /
//!   `[inert]` / `fieldset[disabled]` subtrees, `display: none` ancestors, and
//!   collapsed `<details>` bodies, and catching disabled/non-tabbable active
//!   elements).
//! - Restores focus to the triggering control (or inherited outer opener if
//!   stacked modals closed simultaneously) after DOM flush via
//!   `crate::util::defer`, with `preventScroll: true`, and ONLY when this
//!   dialog was topmost, no subsequent push/pop mutated the stack generation,
//!   and focus was dropped (`None`, disconnected, `<body>`, or `<html>`) rather
//!   than already moved to another live control.

use dioxus::prelude::*;

#[cfg(any(target_arch = "wasm32", test))]
mod stack {
    #[cfg(target_arch = "wasm32")]
    use std::cell::RefCell;

    pub(super) struct StackEntry<T> {
        pub(super) token: u64,
        pub(super) dialog_id: String,
        pub(super) openers: Vec<T>,
    }

    /// Outcome of popping `token` from a dialog stack.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct PopRestore<T> {
        /// The token that sits on top of the stack immediately after this pop
        /// (`None` if the stack is now empty). Focus restoration only runs if
        /// both the stack top and stack generation still match after DOM flush.
        pub(super) expected_top: Option<u64>,
        /// Monotonic stack generation captured immediately after this pop so an
        /// ABA sequence (another dialog opening and closing before this defer
        /// fires) invalidates this stale restoration.
        pub(super) expected_generation: u64,
        /// Candidate openers in priority order (this dialog's opener first,
        /// followed by any fallback openers inherited from lower dialogs that
        /// closed while this dialog was above them).
        pub(super) openers: Vec<T>,
    }

    pub(super) struct DialogStack<T> {
        next_token: u64,
        generation: u64,
        entries: Vec<StackEntry<T>>,
    }

    impl<T> DialogStack<T> {
        pub(super) const fn new() -> Self {
            Self {
                next_token: 1,
                generation: 0,
                entries: Vec::new(),
            }
        }

        pub(super) fn push(&mut self, dialog_id: String, opener: Option<T>) -> u64 {
            let token = self.next_token;
            self.next_token += 1;
            self.generation += 1;
            let mut openers = Vec::new();
            if let Some(op) = opener {
                openers.push(op);
            }
            self.entries.push(StackEntry {
                token,
                dialog_id,
                openers,
            });
            token
        }

        pub(super) fn top(&self) -> Option<u64> {
            self.entries.last().map(|e| e.token)
        }

        pub(super) fn generation(&self) -> u64 {
            self.generation
        }

        pub(super) fn top_dialog_id(&self) -> Option<&str> {
            self.entries.last().map(|e| e.dialog_id.as_str())
        }

        pub(super) fn is_topmost(&self, token: u64) -> bool {
            self.top() == Some(token)
        }

        /// Pop `token` from the stack.
        ///
        /// - If `token` was topmost, returns `Some(PopRestore)` so the caller
        ///   can restore focus after DOM flush.
        /// - If `token` was NOT topmost (e.g. `JoinWithCodeModal` closing right
        ///   after `ReceiveInvitationModal` mounted on top, or an outer modal
        ///   dropping before its stacked child in the same render pass), this
        ///   transfers `token`'s openers to the next dialog above it as
        ///   fallbacks and returns `None` so focus is NOT stolen from the
        ///   active top dialog.
        pub(super) fn pop(&mut self, token: u64) -> Option<PopRestore<T>> {
            let idx = self.entries.iter().position(|e| e.token == token)?;
            let was_topmost = idx + 1 == self.entries.len();
            let removed = self.entries.remove(idx);
            self.generation += 1;
            if was_topmost {
                Some(PopRestore {
                    expected_top: self.top(),
                    expected_generation: self.generation,
                    openers: removed.openers,
                })
            } else {
                // Transfer removed dialog's openers to the dialog immediately
                // above it (now at `idx`) so if that dialog's own opener was
                // inside `removed` and gets detached, focus still falls back
                // cleanly when the upper dialog closes.
                if let Some(above) = self.entries.get_mut(idx) {
                    above.openers.extend(removed.openers);
                }
                None
            }
        }
    }

    pub(super) fn should_handle_escape(repeat: bool, ctrl: bool, alt: bool, meta: bool) -> bool {
        !repeat && !ctrl && !alt && !meta
    }

    #[cfg(target_arch = "wasm32")]
    thread_local! {
        static DIALOG_STACK: RefCell<DialogStack<web_sys::HtmlElement>> =
            const { RefCell::new(DialogStack::new()) };
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn push_dialog(dialog_id: String, opener: Option<web_sys::HtmlElement>) -> u64 {
        DIALOG_STACK.with(|s| s.borrow_mut().push(dialog_id, opener))
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn pop_dialog(token: u64) -> Option<PopRestore<web_sys::HtmlElement>> {
        DIALOG_STACK.with(|s| s.borrow_mut().pop(token))
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn any_open() -> bool {
        DIALOG_STACK.with(|s| s.borrow().top().is_some())
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn is_topmost(token: u64) -> bool {
        DIALOG_STACK.with(|s| s.borrow().is_topmost(token))
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn is_dialog_id_topmost(dialog_id: &str) -> bool {
        DIALOG_STACK.with(|s| {
            s.borrow()
                .top_dialog_id()
                .is_none_or(|top| top == dialog_id)
        })
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn top() -> Option<u64> {
        DIALOG_STACK.with(|s| s.borrow().top())
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn generation() -> u64 {
        DIALOG_STACK.with(|s| s.borrow().generation())
    }
}

/// Whether a dialog is open: [`any_dialog_open`] as a signal, a tick later, for
/// an effect that must run again when the last one closes.
#[cfg(target_arch = "wasm32")]
pub(crate) static DIALOG_OPEN: GlobalSignal<bool> = Global::new(|| false);

/// Whether any dialog that uses this module is open now.
#[cfg(target_arch = "wasm32")]
pub(crate) fn any_dialog_open() -> bool {
    stack::any_open()
}

/// The stack changed: bring [`DIALOG_OPEN`] up to date.
#[cfg(target_arch = "wasm32")]
fn publish_dialog_open() {
    crate::util::defer(|| {
        let open = any_dialog_open();
        if *DIALOG_OPEN.peek() != open {
            *DIALOG_OPEN.write() = open;
        }
    });
}

/// Returns `true` when `dialog_id` is currently topmost on `DIALOG_STACK` (or
/// the stack is empty). Used by legacy focus helpers like
/// `focus_member_info_backdrop` so they never steal focus from a stacked modal
/// painted above them.
#[cfg(target_arch = "wasm32")]
pub(crate) fn is_dialog_id_topmost(dialog_id: &str) -> bool {
    stack::is_dialog_id_topmost(dialog_id)
}

#[cfg(target_arch = "wasm32")]
fn focus_no_scroll(el: &web_sys::HtmlElement) {
    let opts = web_sys::FocusOptions::new();
    opts.set_prevent_scroll(true);
    let _ = el.focus_with_options(&opts);
}

/// Check whether `el` is visually rendered and reachable for keyboard focus
/// (neither `disabled`, `hidden`, inside `[inert]` / `[hidden]` /
/// `[aria-hidden="true"]` / `fieldset[disabled]`, `display: none` on self or
/// any ancestor, `visibility: hidden`/`collapse`, nor inside a collapsed
/// `<details>` body).
#[cfg(target_arch = "wasm32")]
fn is_element_rendered(win: &web_sys::Window, el: &web_sys::HtmlElement) -> bool {
    if el.hidden()
        || el.has_attribute("disabled")
        || el
            .closest("[inert], [hidden], [aria-hidden=\"true\"], fieldset[disabled]")
            .ok()
            .flatten()
            .is_some()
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
    #[props(default = true)] restore_focus: bool,
) -> Element {
    use_dialog_a11y(dialog_id, on_close, restore_focus);
    rsx! {}
}

pub(crate) fn use_dialog_a11y(
    dialog_id: impl Into<String>,
    on_close: Option<EventHandler<()>>,
    restore_focus: bool,
) {
    let dialog_id = dialog_id.into();
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (dialog_id, on_close, restore_focus);
    }

    #[cfg(target_arch = "wasm32")]
    {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        use wasm_bindgen::closure::Closure;
        use wasm_bindgen::JsCast;

        const FOCUSABLE_SELECTOR: &str = "button:not([disabled]), \
             a[href], \
             summary, \
             input:not([disabled]):not([type=\"hidden\"]), \
             textarea:not([disabled]), \
             select:not([disabled]), \
             [tabindex]:not([tabindex=\"-1\"])";

        type KeydownClosure = Closure<dyn FnMut(web_sys::KeyboardEvent)>;
        type KeydownListenerSlot = Rc<RefCell<Option<KeydownClosure>>>;
        type LatestProps = Rc<RefCell<(String, Option<EventHandler<()>>, bool)>>;

        let (token, alive, escape_in_flight, did_initial_focus, latest_props): (
            u64,
            Rc<Cell<bool>>,
            Rc<Cell<bool>>,
            Rc<Cell<bool>>,
            LatestProps,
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
            let tok = stack::push_dialog(dialog_id.clone(), active);
            publish_dialog_open();
            (
                tok,
                Rc::new(Cell::new(true)),
                Rc::new(Cell::new(false)),
                Rc::new(Cell::new(false)),
                Rc::new(RefCell::new((dialog_id.clone(), on_close, restore_focus))),
            )
        });

        // Keep `dialog_id`, `on_close`, and `restore_focus` current on every
        // render so the window keydown listener and drop hook never observe
        // stale or dropped values.
        *latest_props.borrow_mut() = (dialog_id.clone(), on_close, restore_focus);

        // Move initial focus into the dialog container on first mount if this
        // dialog is topmost and a descendant did not already claim focus
        // (e.g. via `onmounted`).
        let effect_props = latest_props.clone();
        let did_initial_focus_effect = did_initial_focus.clone();
        use_effect(move || {
            if did_initial_focus_effect.get() || !stack::is_topmost(token) {
                return;
            }
            let current_dialog_id = effect_props.borrow().0.clone();
            if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                if let Some(dialog) = doc.get_element_by_id(&current_dialog_id) {
                    did_initial_focus_effect.set(true);
                    let active_in_dialog = doc
                        .active_element()
                        .is_some_and(|a| dialog.contains(Some(a.as_ref())));
                    if !active_in_dialog {
                        if let Ok(dlg_html) = dialog.dyn_into::<web_sys::HtmlElement>() {
                            focus_no_scroll(&dlg_html);
                        }
                    }
                }
            }
        });

        let alive_for_key = alive.clone();
        let escape_in_flight_for_key = escape_in_flight.clone();
        let props_for_key = latest_props.clone();
        let listener_slot: KeydownListenerSlot = use_hook(|| {
            let slot: KeydownListenerSlot = Rc::new(RefCell::new(None));

            let closure = Closure::wrap(Box::new(move |ev: web_sys::KeyboardEvent| {
                if ev.is_composing() || ev.default_prevented() || !stack::is_topmost(token) {
                    return;
                }
                let key = ev.key();
                if key == "Escape" {
                    if stack::should_handle_escape(
                        ev.repeat(),
                        ev.ctrl_key(),
                        ev.alt_key(),
                        ev.meta_key(),
                    ) {
                        let has_handler = props_for_key.borrow().1.is_some();
                        if has_handler {
                            ev.prevent_default();
                            if !escape_in_flight_for_key.replace(true) {
                                let alive_deferred = alive_for_key.clone();
                                let inflight_deferred = escape_in_flight_for_key.clone();
                                let props_deferred = props_for_key.clone();
                                crate::util::defer(move || {
                                    inflight_deferred.set(false);
                                    if alive_deferred.get() {
                                        let handler = props_deferred.borrow().1;
                                        if let Some(handler) = handler {
                                            handler.call(());
                                        }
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
                let current_dialog_id = props_for_key.borrow().0.clone();
                let Some(dialog) = doc.get_element_by_id(&current_dialog_id) else {
                    return;
                };
                let Ok(nodes) = dialog.query_selector_all(FOCUSABLE_SELECTOR) else {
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
                        focus_no_scroll(&dlg);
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
            if let Some(closure) = listener_slot.borrow_mut().take() {
                if let Some(win) = web_sys::window() {
                    let _ = win.remove_event_listener_with_callback(
                        "keydown",
                        closure.as_ref().unchecked_ref(),
                    );
                }
            }
            let should_restore = latest_props.borrow().2;
            let popped = stack::pop_dialog(token);
            publish_dialog_open();
            if let Some(restore) = popped {
                if should_restore && !restore.openers.is_empty() {
                    // Defer until after Dioxus flushes DOM removals so controls
                    // detached in the same render pass (e.g. closing both
                    // `MemberInfoModal` and `InviteViaDmPickerModal` at once)
                    // report `is_connected() == false` and fall back cleanly to
                    // the outer opener, and a newly opened dialog on top is
                    // never stolen from.
                    crate::util::defer(move || {
                        if stack::top() != restore.expected_top
                            || stack::generation() != restore.expected_generation
                        {
                            return;
                        }
                        let Some(win) = web_sys::window() else {
                            return;
                        };
                        let Some(doc) = win.document() else {
                            return;
                        };
                        // Only restore focus to the opener if focus was dropped when the
                        // dialog unmounted (None, detached, <body>, or <html>). If the
                        // user or app already moved focus to another live control before
                        // this deferred task ran, do not steal focus back to the opener.
                        let focus_dropped = doc.active_element().is_none_or(|active| {
                            let active_node: &web_sys::Node = active.as_ref();
                            !active.is_connected()
                                || doc.body().is_some_and(|b| {
                                    let body_node: &web_sys::Node = b.as_ref();
                                    body_node == active_node
                                })
                                || doc.document_element().is_some_and(|r| {
                                    let root_node: &web_sys::Node = r.as_ref();
                                    root_node == active_node
                                })
                        });
                        if !focus_dropped {
                            return;
                        }
                        for el in restore.openers {
                            if el.is_connected() && is_element_rendered(&win, &el) {
                                focus_no_scroll(&el);
                                break;
                            }
                        }
                    });
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::stack::{self, DialogStack, PopRestore};

    #[test]
    fn stacked_dialogs_route_only_to_topmost_and_pop_cleanly() {
        let mut s: DialogStack<&str> = DialogStack::new();
        let outer = s.push("outer".into(), Some("member-row"));
        assert!(s.is_topmost(outer));
        assert_eq!(s.top_dialog_id(), Some("outer"));

        let inner = s.push("inner".into(), Some("ban-button"));
        assert!(!s.is_topmost(outer));
        assert!(s.is_topmost(inner));
        assert_eq!(s.top_dialog_id(), Some("inner"));

        let restore_inner = s.pop(inner);
        assert_eq!(
            restore_inner,
            Some(PopRestore {
                expected_top: Some(outer),
                expected_generation: 3,
                openers: vec!["ban-button"],
            })
        );
        assert!(s.is_topmost(outer));
        assert!(!s.is_topmost(inner));

        let restore_outer = s.pop(outer);
        assert_eq!(
            restore_outer,
            Some(PopRestore {
                expected_top: None,
                expected_generation: 4,
                openers: vec!["member-row"],
            })
        );
        assert_eq!(s.top(), None);
        assert_eq!(s.generation(), 4);
    }

    #[test]
    fn aba_open_close_invalidates_earlier_pop_restore_generation() {
        let mut s: DialogStack<&str> = DialogStack::new();
        let a = s.push("modal-a".into(), Some("opener-a"));
        let restore_a = s.pop(a).expect("a was topmost");
        assert_eq!(restore_a.expected_top, None);

        let b = s.push("modal-b".into(), Some("opener-b"));
        let restore_b = s.pop(b).expect("b was topmost");
        assert_eq!(restore_b.expected_top, None);
        assert_ne!(
            restore_a.expected_generation,
            s.generation(),
            "stale restore_a must not match current generation after modal-b opened and closed"
        );
        assert_eq!(restore_b.expected_generation, s.generation());
    }

    #[test]
    fn non_topmost_pop_does_not_steal_focus_and_transfers_fallback_opener() {
        // Models JoinWithCodeModal -> ReceiveInvitationModal handoff AND
        // simultaneous MemberInfoModal + InviteViaDmPickerModal close.
        let mut s: DialogStack<&str> = DialogStack::new();
        let lower = s.push("join".into(), Some("sidebar-button"));
        let upper = s.push("receive".into(), Some("button-inside-lower"));

        // Unknown pop is a no-op.
        assert_eq!(s.pop(u64::MAX), None);
        assert!(s.is_topmost(upper));

        // Lower unmounts while upper is still active on top: MUST return None
        // (do not steal focus from upper) and transfer its opener as fallback.
        assert_eq!(s.pop(lower), None);
        assert!(s.is_topmost(upper));

        // Duplicate pop of lower is a no-op.
        assert_eq!(s.pop(lower), None);
        assert!(s.is_topmost(upper));

        // When upper later closes, its own opener is tried first, then lower's
        // inherited opener if upper's opener was detached with lower.
        assert_eq!(
            s.pop(upper),
            Some(PopRestore {
                expected_top: None,
                expected_generation: 4,
                openers: vec!["button-inside-lower", "sidebar-button"],
            })
        );
        assert_eq!(s.top(), None);
    }

    #[test]
    fn escape_gating_blocks_repeat_and_modified_keys() {
        assert!(stack::should_handle_escape(false, false, false, false));
        assert!(!stack::should_handle_escape(true, false, false, false));
        assert!(!stack::should_handle_escape(false, true, false, false));
        assert!(!stack::should_handle_escape(false, false, true, false));
        assert!(!stack::should_handle_escape(false, false, false, true));
    }
}
