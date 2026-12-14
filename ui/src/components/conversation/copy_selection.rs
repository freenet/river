//! Copying a selection that spans several messages (freenet/river#1242).
//!
//! The browser copies a selection as drawn: the author name only for the first message of a
//! group, the time, the reply's quote strip and the reaction chips run into the text. A
//! document-level `copy` listener replaces that, when the selection holds text of two or more
//! messages, with a transcript built from the messages' data
//! ([`crate::util::message_copy::format_messages_for_copy`]; its documentation has the rules). Each message row carries that
//! data in `data-copy-*` attributes (`data-copy-author`, `-time`, `-group`, `-text`, `-quote-author`, `-quote-text`); a selection inside one message, or one
//! that reaches outside the history, is left to the browser.
//!
//! **Which messages.** A message is included, whole, when the selection touches its BODY text
//! (`message-body`). Touching only its author line, time or reply quote does not include it,
//! and a selection that reaches the body of fewer than two messages is left to the browser, as
//! is one that reaches outside the history (the composer, the footer).
//!
//! **Why the data is in attributes.** The text, author, time and quote a row shows come out of
//! `group_messages` (decryption, grouping and clamping of times, tags for names that collide,
//! reply resolution against live room state). Re-deriving them in the listener would repeat
//! that work from signals the listener cannot read synchronously, so each row carries what a
//! copy needs; the cost is one more copy of each body in the DOM.

use crate::util::message_copy::{format_messages_for_copy, CopyItem, CopyQuote};
use dioxus::logger::tracing::{debug, warn};
use std::sync::atomic::{AtomicBool, Ordering};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

const HISTORY: &str = "[data-testid=\"conversation-history\"]";
const ROW: &str = "[data-testid=\"message-row\"]";
const BODY: &str = "[data-testid=\"message-body\"]";

fn read_item(row: &web_sys::Element, group_ids: &mut Vec<String>) -> Option<CopyItem> {
    let author = row.get_attribute("data-copy-author")?;
    let group_key = row.get_attribute("data-copy-group")?;
    let group = match group_ids.iter().position(|g| *g == group_key) {
        Some(i) => i,
        None => {
            group_ids.push(group_key);
            group_ids.len() - 1
        }
    };
    Some(CopyItem {
        group,
        author,
        time: row.get_attribute("data-copy-time").unwrap_or_default(),
        quote: row
            .get_attribute("data-copy-quote-text")
            .map(|text| CopyQuote {
                author: row.get_attribute("data-copy-quote-author"),
                text,
            }),
        text: row.get_attribute("data-copy-text").unwrap_or_default(),
    })
}

/// The transcript for the current selection, or `None` to leave the copy to the browser.
fn transcript_for_selection(doc: &web_sys::Document) -> Option<String> {
    let window = web_sys::window()?;
    let selection = window.get_selection().ok()??;
    if selection.is_collapsed() || selection.range_count() == 0 {
        return None;
    }
    let range = selection.get_range_at(0).ok()?;
    let history = doc.query_selector(HISTORY).ok()??;
    // A selection that reaches outside the history (the composer, the page) is not ours.
    if !history.contains(Some(&range.common_ancestor_container().ok()?)) {
        return None;
    }
    let rows = history.query_selector_all(ROW).ok()?;
    let mut items = Vec::new();
    let mut group_ids = Vec::new();
    for i in 0..rows.length() {
        let row = rows.item(i)?.dyn_into::<web_sys::Element>().ok()?;
        let Some(body) = row.query_selector(BODY).ok().flatten() else {
            continue;
        };
        let body_range = doc.create_range().ok()?;
        body_range.select_node_contents(&body).ok()?;
        // Some TEXT of the message body is selected: the part of the selection inside it
        // is not empty. Comparing boundary points alone is not enough: a triple-click on one
        // message ends at offset 0 of the first text of the next, which lies inside that
        // message's body but selects none of it.
        let inside = range.clone_range();
        let before_start = range
            .compare_boundary_points(web_sys::Range::START_TO_START, &body_range)
            .ok()?
            < 0;
        let after_end = range
            .compare_boundary_points(web_sys::Range::END_TO_END, &body_range)
            .ok()?
            > 0;
        if before_start {
            inside.set_start(&body, 0).ok()?;
        }
        if after_end {
            inside.set_end(&body, body.child_nodes().length()).ok()?;
        }
        // A selection wholly outside the body collapses or inverts the clamped range.
        if inside.collapsed() || String::from(inside.to_string()).trim().is_empty() {
            continue;
        }
        match read_item(&row, &mut group_ids) {
            Some(item) => items.push(item),
            None => {
                // A row without its copy data: leave the whole copy to the browser.
                debug!("copy selection: a message row has no data-copy attributes");
                return None;
            }
        }
    }
    if items.len() < 2 {
        return None;
    }
    Some(format_messages_for_copy(&items))
}

/// Install the document-level `copy` listener. Safe to call on every render: installed once
/// per page load.
pub fn install_copy_selection_handler() {
    if HANDLER_INSTALLED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        HANDLER_INSTALLED.store(false, Ordering::SeqCst);
        return;
    };
    let reader = doc.clone();
    let cb = Closure::wrap(Box::new(move |evt: web_sys::Event| {
        let Some(copy) = evt.dyn_ref::<web_sys::ClipboardEvent>() else {
            return;
        };
        let Some(data) = copy.clipboard_data() else {
            return;
        };
        let Some(text) = transcript_for_selection(&reader) else {
            return;
        };
        if data.set_data("text/plain", &text).is_ok() {
            evt.prevent_default();
        }
    }) as Box<dyn FnMut(web_sys::Event)>);
    if let Err(e) = doc.add_event_listener_with_callback("copy", cb.as_ref().unchecked_ref()) {
        warn!("copy selection: addEventListener failed: {:?}", e);
        HANDLER_INSTALLED.store(false, Ordering::SeqCst);
        return;
    }
    // The listener lives as long as the page.
    cb.forget();
}
