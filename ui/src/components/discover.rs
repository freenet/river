//! The Discover Rooms main-pane view (freenet/river#975, R2 of #972): Atlas's
//! public room index as cards. Rules and tests: [`crate::discover_view`]; the
//! index itself: [`crate::discover_index`]. Browsing writes nothing: no
//! `ROOMS`, no delegate, no browser storage.

use crate::components::app::{MobileView, CURRENT_ROOM, MOBILE_VIEW};
use crate::components::icons::{line_icon, ARROW_LEFT_ICON_PATH, SEARCH_ICON_PATH};
use crate::discover_index::atlas::RoomHit;
use crate::discover_index::{self, DISCOVER_INDEX};
use crate::discover_return::{self, FROM_DISCOVER};
use crate::discover_view::{
    activity_label, attribution, availability_note, narrow, pane, short_chips, tag_chips, Pane,
    DISCOVER_OPEN, DISCOVER_SUBTITLE, EMPTY_TITLE, HIDDEN_TITLE, LINK_HINT, LOADING_BODY,
    LOADING_TITLE, NO_MATCH,
};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;

/// The list's scrolling element.
const SCROLL_ID: &str = "discover-scroll";

/// Show the Discover view in the main pane (also on a phone) and start
/// reading the index. Safe to call from an event handler.
pub fn open_discover() {
    crate::util::defer(|| {
        // Leave a read-only room being viewed; this also resets the flag.
        crate::public_room::close();
        crate::util::defer(|| {
            *DISCOVER_OPEN.write() = true;
            *MOBILE_VIEW.write() = MobileView::Chat;
        });
    });
}

/// Back reached the list's history entry: show it as it was left.
pub fn return_to_discover() {
    crate::util::defer(|| {
        // Already showing (opened again from the rail): opening it once more
        // would start it over.
        if DISCOVER_OPEN.try_peek().is_ok_and(|open| *open) {
            *MOBILE_VIEW.write() = MobileView::Chat;
        } else {
            open_discover();
        }
    });
}

fn close_discover() {
    discover_return::forget();
    crate::util::defer(|| {
        if DISCOVER_OPEN.try_read().is_ok_and(|open| *open) {
            *DISCOVER_OPEN.write() = false;
        }
    });
}

/// Give focus back to the button that opened the view (when it is on screen).
fn focus_discover_button() {
    #[cfg(target_arch = "wasm32")]
    crate::util::defer(|| {
        use wasm_bindgen::JsCast;
        if let Some(button) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| {
                d.query_selector("[data-testid=\"discover-rooms-button\"]")
                    .ok()
                    .flatten()
            })
            .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
        {
            let _ = button.focus();
        }
    });
}

fn open_card(owner_key: String) {
    crate::util::defer(move || {
        discover_return::room_opened(&owner_key);
        show_room(&owner_key);
    });
}

/// Show the room of a card, with the way back to the list. Call from a
/// deferred context.
pub fn show_room(owner_key: &str) {
    *DISCOVER_OPEN.write() = false;
    crate::public_room::open_from_discover(owner_key);
    let owner = crate::public_room::VIEWED_ROOM
        .try_peek()
        .ok()
        .and_then(|viewed| viewed.as_ref().and_then(|v| v.owner_vk));
    *FROM_DISCOVER.write() = owner;
    *MOBILE_VIEW.write() = MobileView::Chat;
}

/// Whether the room `owner` on screen was opened from a card. Subscribes the
/// calling component.
pub fn opened_from_discover(owner: Option<VerifyingKey>) -> bool {
    crate::util::signal_guard::anchor();
    match FROM_DISCOVER.try_read() {
        Ok(from) => from.is_some() && *from == owner,
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            false
        }
    }
}

/// The bar over a room opened from Discover.
#[component]
pub fn BackToDiscover() -> Element {
    rsx! {
        div { class: "flex-shrink-0 px-3 md:px-5 border-b border-border bg-panel",
            button {
                r#type: "button",
                "data-testid": "back-to-discover",
                class: "inline-flex items-center gap-1.5 min-h-11 md:min-h-9 text-sm text-link hover:underline",
                onclick: move |_| discover_return::back_to_discover(),
                {line_icon(ARROW_LEFT_ICON_PATH, 16)}
                "Back to Discover"
            }
        }
    }
}

/// [`BackToDiscover`] over the user's own room, when a card led to it. A
/// component of its own so that only it follows the selected room.
#[component]
pub fn BackToDiscoverFromOwnRoom() -> Element {
    crate::util::signal_guard::anchor();
    let owner = match CURRENT_ROOM.try_read() {
        Ok(room) => room.owner_key,
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            return rsx! {};
        }
    };
    if !opened_from_discover(owner) {
        return rsx! {};
    }
    rsx! { BackToDiscover {} }
}

/// Scroll the list to where it was left.
fn restore_scroll(top: f64) {
    #[cfg(target_arch = "wasm32")]
    if let Some(list) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(SCROLL_ID))
    {
        list.set_scroll_top(top as i32);
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = top;
}

fn retry() {
    // Closing first makes the next open start over from the pointer.
    discover_index::close();
    discover_index::open();
}

#[component]
pub fn DiscoverPane() -> Element {
    // As it was left, when a card was opened from it. Each change below is
    // recorded as it is made.
    let left = use_hook(discover_return::place);
    let mut query = use_signal(|| left.query.clone());
    let mut selected = use_signal(|| left.tags.clone());
    let mut all_tags = use_signal(|| left.all_tags);
    // Taken by the list the first time it is on screen.
    let scroll_to = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(Some(left.scroll_top))));

    // Read the index while the pane is up; stop retrying when it goes.
    use_hook(|| crate::util::defer(discover_index::open));
    use_drop(discover_index::close);

    // Read the anchor first: a contended read below must not leave this pane
    // with no subscription at all (dioxus-signal-safety).
    crate::util::signal_guard::anchor();
    let index = match DISCOVER_INDEX.try_read() {
        Ok(v) => v.clone(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            return rsx! { div { class: "flex-1" } };
        }
    };

    rsx! {
        div {
            class: "flex-1 flex flex-col min-w-0 bg-bg outline-none",
            "data-testid": "discover",
            role: "region",
            "aria-label": "Discover rooms",
            tabindex: "-1",
            // Keyboard and screen reader users land in the view that opened.
            onmounted: move |e| {
                crate::util::safe_spawn_local(async move {
                    let _ = e.set_focus(true).await;
                });
            },
            div { class: "flex items-center justify-between gap-3 px-4 md:px-6 min-h-[60px] py-2 flex-shrink-0 border-b border-border",
                div { class: "min-w-0",
                    h1 { class: "text-lg font-semibold text-text leading-tight", "Discover rooms" }
                    p {
                        class: "text-xs text-text-muted leading-tight mt-0.5",
                        "data-testid": "discover-subtitle",
                        "{DISCOVER_SUBTITLE}"
                    }
                }
                button {
                    r#type: "button",
                    "data-testid": "discover-close",
                    class: "flex-shrink-0 px-3 py-2 bg-surface hover:bg-surface-hover border border-border rounded-lg text-text-muted hover:text-text text-sm transition-colors",
                    onclick: move |_| {
                        close_discover();
                        focus_discover_button();
                    },
                    "Close"
                }
            }
            div {
                id: SCROLL_ID,
                "data-testid": "discover-scroll",
                class: "flex-1 overflow-y-auto",
                onscroll: move |e| {
                    let top = e.scroll_top();
                    discover_return::remember(|p| p.scroll_top = top);
                },
                div { class: "max-w-3xl mx-auto w-full px-4 md:px-6 py-4",
                    match pane(&index) {
                        Pane::Loading => rsx! {
                            Notice {
                                testid: "discover-loading",
                                title: LOADING_TITLE,
                                body: LOADING_BODY,
                            }
                        },
                        Pane::Error(message) => rsx! {
                            Notice { testid: "discover-error", title: message, body: "", alert: true,
                                button {
                                    r#type: "button",
                                    "data-testid": "discover-retry",
                                    class: "px-3 py-2 bg-surface hover:bg-surface-hover border border-border rounded-lg text-text text-sm transition-colors",
                                    onclick: move |_| retry(),
                                    "Retry"
                                }
                            }
                        },
                        Pane::Empty => rsx! {
                            Notice {
                                testid: "discover-empty",
                                title: EMPTY_TITLE,
                                body: LINK_HINT,
                            }
                        },
                        Pane::Hidden => rsx! {
                            Notice {
                                testid: "discover-hidden",
                                title: HIDDEN_TITLE,
                                body: LINK_HINT,
                            }
                        },
                        Pane::List(hits) => {
                            let now = now_secs();
                            let every = tag_chips(hits);
                            let short = short_chips(hits, &selected.read());
                            // Nothing more to show: no button for it.
                            let can_expand = short.len() < every.len();
                            let expanded = *all_tags.read();
                            let mut chips = if expanded { every } else { short };
                            // A kept tag the index no longer lists still
                            // narrows the list, so it needs a chip to switch off.
                            for tag in selected.read().iter() {
                                if !chips.iter().any(|c| c.to_lowercase() == tag.to_lowercase()) {
                                    chips.push(tag.clone());
                                }
                            }
                            let shown = narrow(hits, &query.read(), &selected.read(), now);
                            rsx! {
                                div { class: "relative mb-3",
                                    span { class: "absolute left-3 top-1/2 -translate-y-1/2 text-text-muted pointer-events-none",
                                        {line_icon(SEARCH_ICON_PATH, 15)}
                                    }
                                    input {
                                        r#type: "search",
                                        "data-testid": "discover-search",
                                        "aria-label": "Search rooms",
                                        placeholder: "Search rooms",
                                        class: "w-full pl-9 pr-3 py-2 rounded-lg bg-surface border border-border text-text text-sm",
                                        value: "{query}",
                                        oninput: move |e| {
                                            query.set(e.value());
                                            discover_return::remember(|p| p.query = e.value());
                                        },
                                    }
                                }
                                if !chips.is_empty() || can_expand {
                                    div { class: "flex flex-wrap gap-1.5 mb-4", "data-testid": "discover-tags",
                                        for tag in chips {
                                            {
                                                let on = selected.read().iter().any(|t| t.eq_ignore_ascii_case(&tag));
                                                let label = tag.clone();
                                                rsx! {
                                                    button {
                                                        key: "{tag}",
                                                        r#type: "button",
                                                        "data-testid": "discover-tag",
                                                        "aria-pressed": "{on}",
                                                        class: if on {
                                                            "px-2.5 py-1 rounded-full text-xs border border-link bg-accent-soft text-link"
                                                        } else {
                                                            "px-2.5 py-1 rounded-full text-xs border border-border bg-surface text-text-muted hover:text-text"
                                                        },
                                                        onclick: move |_| {
                                                            let mut sel = selected.write();
                                                            if let Some(i) = sel.iter().position(|t| t.eq_ignore_ascii_case(&label)) {
                                                                sel.remove(i);
                                                            } else {
                                                                sel.push(label.clone());
                                                            }
                                                            discover_return::remember(|p| p.tags = sel.clone());
                                                        },
                                                        "{tag}"
                                                    }
                                                }
                                            }
                                        }
                                        if can_expand {
                                            button {
                                                r#type: "button",
                                                "data-testid": "discover-tags-more",
                                                "aria-expanded": "{expanded}",
                                                class: "px-2.5 py-1 rounded-full text-xs text-link hover:underline",
                                                onclick: move |_| {
                                                    all_tags.set(!expanded);
                                                    discover_return::remember(|p| p.all_tags = !expanded);
                                                },
                                                if expanded { "Fewer tags" } else { "More tags" }
                                            }
                                        }
                                    }
                                }
                                if shown.is_empty() {
                                    p { class: "text-sm text-text-muted py-6 text-center", "data-testid": "discover-no-match",
                                        "{NO_MATCH}"
                                    }
                                } else {
                                    ul {
                                        class: "space-y-3",
                                        "data-testid": "discover-list",
                                        onmounted: move |_| {
                                            if let Some(top) = scroll_to.take() {
                                                restore_scroll(top);
                                            }
                                        },
                                        for hit in shown {
                                            Card {
                                                key: "{hit.owner_key}",
                                                // Made here: a card whose hit is the same is not drawn again.
                                                activity: activity_label(hit.activity.as_ref(), now),
                                                hit,
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn Notice(
    testid: &'static str,
    title: &'static str,
    body: &'static str,
    #[props(default)] alert: bool,
    children: Element,
) -> Element {
    rsx! {
        div {
            class: "py-12 text-center",
            "data-testid": "{testid}",
            // Announced when it appears: a failure at once, the rest politely.
            role: if alert { "alert" } else { "status" },
            h2 { class: "text-base font-semibold text-text mb-2", "{title}" }
            if !body.is_empty() {
                p { class: "text-sm text-text-muted mb-4", "{body}" }
            }
            div { class: "flex justify-center gap-2", {children} }
        }
    }
}

fn now_secs() -> u64 {
    crate::util::get_current_system_time()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[component]
fn Card(hit: RoomHit, activity: Option<String>) -> Element {
    let note = availability_note(hit.availability);
    let owner_key = hit.owner_key.clone();
    rsx! {
        li {
            button {
                r#type: "button",
                "data-testid": "discover-card",
                "data-owner": "{hit.owner_key}",
                class: "w-full text-left p-4 rounded-xl bg-surface hover:bg-surface-hover border border-border transition-colors",
                onclick: move |_| open_card(owner_key.clone()),
                span { class: "flex items-start justify-between gap-2",
                    span { class: "block min-w-0 text-base font-semibold text-text break-words", "data-testid": "discover-card-title", "{hit.title}" }
                    span { class: "flex flex-col items-end gap-1 flex-shrink-0",
                        if hit.featured {
                            span { class: "px-2 py-0.5 rounded-full text-[11px] bg-accent-soft text-link", "data-testid": "discover-card-featured", "Featured" }
                        }
                        if let Some(note) = note {
                            span { class: "text-[11px] text-text-muted", "data-testid": "discover-card-unavailable", "{note}" }
                        }
                    }
                }
                if let Some(activity) = activity {
                    span { class: "block mt-1 text-xs text-text-muted", "data-testid": "discover-card-activity", "{activity}" }
                }
                if !hit.snippet.is_empty() {
                    span { class: "block mt-2 text-sm text-text break-words", "data-testid": "discover-card-snippet", "{hit.snippet}" }
                    span { class: "block mt-1 text-[11px] italic text-text-muted", "data-testid": "discover-card-attribution",
                        "{attribution(hit.snippet_source)}"
                    }
                }
                if !hit.tags.is_empty() {
                    span { class: "mt-2 flex flex-wrap gap-1",
                        for tag in hit.tags.iter() {
                            span { key: "{tag}", class: "px-2 py-0.5 rounded-full text-[11px] border border-border text-text-muted", "{tag}" }
                        }
                    }
                }
            }
        }
    }
}
