//! Document-level click and keyboard (`Enter`/`Space`) interceptor for
//! `@mention` chips.
//!
//! Resolved mention chips are rendered as `<span class="river-mention"
//! data-river-mention="1" data-member-id="<hex>" role="button"
//! tabindex="0">@Name</span>` inside message bodies injected via
//! `dangerous_inner_html` (see `conversation::markdown::message_to_html_with_mentions`).
//! Because that markup is raw HTML, Dioxus cannot attach `onclick`/`onkeydown`
//! handlers to the chip directly. Instead we install document-level `click` and
//! `keydown` listeners that walk up from the event target to the nearest
//! `[data-member-id]` element and open the member-info modal — the same
//! delegation pattern used by [`crate::components::invite_click_interceptor`].

use crate::components::app::MEMBER_INFO_MODAL;
use dioxus::logger::tracing::warn;
use std::sync::atomic::{AtomicBool, Ordering};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

fn activate_mention_target(evt: &web_sys::Event, require_mention_attr: bool) {
    let Some(target) = evt.target() else { return };
    // The event target may be a text node inside the span; walk up via Node ->
    // Element so clicks on text nodes inside the chip still resolve cleanly.
    let start_el = if let Some(el) = target.dyn_ref::<web_sys::Element>() {
        Some(el.clone())
    } else {
        target
            .dyn_ref::<web_sys::Node>()
            .and_then(|n| n.parent_element())
    };
    if require_mention_attr {
        // Never hijack Enter/Space from native interactive or editable controls
        // that happen to sit inside or around a mention container.
        if let Some(ref el) = start_el {
            let tag = el.tag_name();
            if tag.eq_ignore_ascii_case("INPUT")
                || tag.eq_ignore_ascii_case("TEXTAREA")
                || tag.eq_ignore_ascii_case("SELECT")
                || tag.eq_ignore_ascii_case("BUTTON")
                || tag.eq_ignore_ascii_case("A")
                || el
                    .closest("[contenteditable=\"\"], [contenteditable=\"true\"]")
                    .ok()
                    .flatten()
                    .is_some()
            {
                return;
            }
        }
    }
    let mut node = start_el;
    while let Some(el) = node {
        let is_chip =
            !require_mention_attr || el.get_attribute("data-river-mention").as_deref() == Some("1");
        if is_chip {
            if let Some(hex) = el.get_attribute("data-member-id") {
                if let Some(member_id) = river_core::mention::member_id_from_hex(&hex) {
                    evt.prevent_default();
                    evt.stop_propagation();
                    // Defer the signal write off the JS event tick — same
                    // pattern the rest of the UI uses for signal mutations
                    // from JS callbacks (see `defer()` in `util.rs`).
                    crate::util::defer(move || {
                        MEMBER_INFO_MODAL.with_mut(|signal| {
                            signal.member = Some(member_id);
                        });
                    });
                }
                return;
            }
        }
        node = el.parent_element();
    }
}

/// Install document-level `click` and `keydown` listeners that open the
/// member-info modal when a resolved mention chip is clicked or activated via
/// `Enter`/`Space`. Safe to call multiple times — installed once per page load
/// and ignored thereafter.
pub fn install_mention_click_interceptor() {
    if HANDLER_INSTALLED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let click_cb = Closure::wrap(Box::new(move |evt: web_sys::Event| {
        // Only plain left-clicks. Leave modifier clicks alone (consistent with
        // the invite interceptor); a chip has no navigation behaviour to
        // preserve, but we still don't want to hijack e.g. Ctrl-click.
        if let Some(me) = evt.dyn_ref::<web_sys::MouseEvent>() {
            if me.button() != 0 || me.ctrl_key() || me.meta_key() || me.shift_key() || me.alt_key()
            {
                return;
            }
        }
        activate_mention_target(&evt, false);
    }) as Box<dyn FnMut(web_sys::Event)>);

    let keydown_cb = Closure::wrap(Box::new(move |evt: web_sys::Event| {
        let Some(ke) = evt.dyn_ref::<web_sys::KeyboardEvent>() else {
            return;
        };
        if ke.is_composing()
            || ke.default_prevented()
            || ke.repeat()
            || ke.ctrl_key()
            || ke.meta_key()
            || ke.alt_key()
            || ke.shift_key()
        {
            return;
        }
        let key = ke.key();
        if key != "Enter" && key != " " {
            return;
        }
        activate_mention_target(&evt, true);
    }) as Box<dyn FnMut(web_sys::Event)>);

    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        if let Err(e) =
            doc.add_event_listener_with_callback("click", click_cb.as_ref().unchecked_ref())
        {
            warn!(
                "mention click interceptor: click addEventListener failed: {:?}",
                e
            );
            HANDLER_INSTALLED.store(false, Ordering::SeqCst);
            return;
        }
        if let Err(e) =
            doc.add_event_listener_with_callback("keydown", keydown_cb.as_ref().unchecked_ref())
        {
            warn!(
                "mention click interceptor: keydown addEventListener failed: {:?}",
                e
            );
            let _ =
                doc.remove_event_listener_with_callback("click", click_cb.as_ref().unchecked_ref());
            HANDLER_INSTALLED.store(false, Ordering::SeqCst);
            return;
        }
        // Leak both closures intentionally — the listeners live for the
        // lifetime of the page.
        click_cb.forget();
        keydown_cb.forget();
    }
}
