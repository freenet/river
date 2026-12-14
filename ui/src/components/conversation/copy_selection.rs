//! Copying a selection that spans several messages (freenet/river#1242).
//!
//! The browser copies a selection as drawn: the author name only for the first message of a
//! group, the time, the reply's quote strip and the reaction chips run into the text. A
//! document-level `copy` listener replaces that, when the selection holds text of two or more
//! messages, with a transcript built from the messages' data
//! ([`crate::util::message_copy::format_messages_for_copy`]). Each message row carries that
//! data in `data-copy-*` attributes (`data-copy-author`, `-time`, `-group`, `-text`, `-quote-author`, `-quote-text`); a selection inside one message, or one
//! that reaches outside the history, is left to the browser.

use crate::util::message_copy::{format_messages_for_copy, CopyItem, CopyQuote};
use dioxus::logger::tracing::warn;
use std::sync::atomic::{AtomicBool, Ordering};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

const HISTORY: &str = "[data-testid=\"conversation-history\"]";
const ROW: &str = "[data-testid=\"message-row\"]";
const CONTENT: &str = "[data-testid=\"message-content\"]";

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
        let Some(content) = row.query_selector(CONTENT).ok().flatten() else {
            continue;
        };
        let content_range = doc.create_range().ok()?;
        content_range.select_node_contents(&content).ok()?;
        // Some TEXT of the message is selected: the part of the selection inside its content
        // is not empty. Comparing boundary points alone is not enough: a triple-click on one
        // message ends at offset 0 of the first text of the next, which lies inside that
        // message's content but selects none of it.
        let inside = range.clone_range();
        let before_start = range
            .compare_boundary_points(web_sys::Range::START_TO_START, &content_range)
            .ok()?
            < 0;
        let after_end = range
            .compare_boundary_points(web_sys::Range::END_TO_END, &content_range)
            .ok()?
            > 0;
        if before_start {
            inside.set_start(&content, 0).ok()?;
        }
        if after_end {
            inside
                .set_end(&content, content.child_nodes().length())
                .ok()?;
        }
        // A selection wholly outside the content collapses or inverts the clamped range.
        if inside.collapsed() || String::from(inside.to_string()).trim().is_empty() {
            continue;
        }
        items.push(read_item(&row, &mut group_ids)?);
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
