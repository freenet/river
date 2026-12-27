//! Mentions inside the open room: which ones the reader has had on screen, the
//! bar offering the unread ones above the view, and the jump to one.
//!
//! Policy: `.claude/rules/history-scrolling.md`, "Mentions".

use super::history_scroll::ReaderPosition;
use super::reaction_picker::ReactionSurfaces;
use super::reply_highlight::PENDING_MESSAGE_JUMP;
use crate::components::app::CURRENT_ROOM;
use crate::components::icons::{line_icon, CHEVRON_UP_ICON_PATH};
#[cfg(target_arch = "wasm32")]
use crate::mentions_log::MENTIONS_LOG;
use crate::mentions_log::{mark_read, MENTIONS_ABOVE};
use crate::util::signal_guard;
use dioxus::prelude::*;
#[cfg(target_arch = "wasm32")]
use river_core::chat_delegate::RoomKey;
use river_core::room_state::message::MessageId;
use std::rc::Rc;

/// Has a row spanning `top..top + height` been on screen in a view spanning
/// `view_top..view_top + view_height`? At least half of it, or of the view for
/// a row taller than the view.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn on_screen(top: f64, height: f64, view_top: f64, view_height: f64) -> bool {
    let visible = (top + height).min(view_top + view_height) - top.max(view_top);
    visible > 0.0 && visible >= height.min(view_height) / 2.0
}

fn row_id(message: &MessageId) -> String {
    format!("msg-{:?}", message.0)
}

/// The messages before the one whose row is `first_row`; none if there is no
/// such row.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn ids_before(
    ids: impl Iterator<Item = MessageId>,
    first_row: Option<&str>,
) -> std::collections::HashSet<MessageId> {
    let mut before = std::collections::HashSet::new();
    for id in ids {
        if Some(row_id(&id).as_str()) == first_row {
            return before;
        }
        before.insert(id);
    }
    Default::default()
}

/// Mark the open room's unread mentions that are on screen as read, and publish
/// the ones above the view for [`MentionJumpBar`]. Deferred, so raw DOM
/// callbacks may call it.
#[cfg(target_arch = "wasm32")]
pub(super) fn note_mentions_on_screen(reader: &Rc<ReaderPosition>) {
    let reader = reader.clone();
    crate::util::defer(move || check_mentions(&reader));
}

#[cfg(target_arch = "wasm32")]
fn check_mentions(reader: &ReaderPosition) {
    use crate::components::app::ROOMS;
    use std::collections::HashSet;

    let publish = |above: Option<(RoomKey, Vec<MessageId>)>| {
        if *MENTIONS_ABOVE.peek() != above {
            *MENTIONS_ABOVE.write() = above;
        }
    };
    let Some(room) = CURRENT_ROOM.peek().owner_key else {
        publish(None);
        return;
    };
    let key = room.to_bytes();
    // Newest first, so nearest above the view first.
    let unread: Vec<MessageId> = MENTIONS_LOG
        .peek()
        .items
        .iter()
        .filter(|item| item.is_unread() && item.room == key)
        .map(|item| item.message.clone())
        .collect();
    if unread.is_empty() {
        publish(None);
        return;
    }
    // Still opening, or revealed and not restored: not where the reader is.
    if reader.has_request() || reader.hidden() {
        return;
    }
    let (Some(document), Some(history)) = (
        web_sys::window().and_then(|w| w.document()),
        super::history_scroll::ROOM_HISTORY.container(),
    ) else {
        return;
    };
    // Unlike the room's own read rule, a dialog or the message sheet over the
    // history keeps a mention under it unread.
    if !crate::components::foreground::in_foreground(true, &history)
        || crate::modal_a11y::any_dialog_open()
        || reader.under_sheet.get()
    {
        return;
    }
    let view_top = history.get_bounding_client_rect().top() + history.client_top() as f64;
    let view_height = history.client_height() as f64;
    let mut older: Option<HashSet<MessageId>> = None;
    let (mut seen, mut above) = (HashSet::new(), Vec::new());
    for id in unread {
        match document.get_element_by_id(&row_id(&id)) {
            Some(row) => {
                let r = row.get_bounding_client_rect();
                if on_screen(r.top(), r.height(), view_top, view_height) {
                    seen.insert(id);
                } else if r.top() < view_top {
                    above.push(id);
                }
            }
            // Not rendered: older than the first rendered row, or newer than a
            // held range's last, or gone from the room, where only the inbox
            // can show it.
            None => {
                let older = older.get_or_insert_with(|| {
                    let first = history
                        .query_selector("[id^='msg-']")
                        .ok()
                        .flatten()
                        .map(|row| row.id());
                    let rooms = ROOMS.peek();
                    let ids = rooms.map.get(&room).into_iter().flat_map(|r| {
                        let messages = &r.room_state.recent_messages.messages;
                        messages.iter().map(|m| m.id())
                    });
                    ids_before(ids, first.as_deref())
                });
                if older.contains(&id) {
                    above.push(id);
                }
            }
        }
    }
    publish((!above.is_empty()).then_some((key, above)));
    if !seen.is_empty() {
        crate::mentions_log::change_log(|log| {
            log.mark_read(|item| item.room == key && seen.contains(&item.message))
        });
    }
}

/// Check again when the log changes (it records an arrival after the render that
/// shows it), and when whatever covered the history closes.
pub(super) fn use_mention_tracking(reader: Rc<ReaderPosition>, surfaces: ReactionSurfaces) {
    #[cfg(target_arch = "wasm32")]
    use_effect(move || {
        signal_guard::anchor();
        reader
            .under_sheet
            .set(surfaces.mobile_for_render().is_some());
        if MENTIONS_LOG.try_read().is_err() {
            signal_guard::schedule_nudge();
            return;
        }
        if crate::modal_a11y::DIALOG_OPEN.try_read().is_err() {
            signal_guard::schedule_nudge();
            return;
        }
        note_mentions_on_screen(&reader);
    });
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (reader, surfaces);
}

/// "2 unread mentions above", at the top of the history. Pressing it jumps to
/// the nearest one, which reads it; dismissing it marks them all read (they
/// stay in the inbox under All recent).
#[component]
pub(super) fn MentionJumpBar() -> Element {
    signal_guard::anchor();
    let open = CURRENT_ROOM.read().owner_key;
    let above = match MENTIONS_ABOVE.try_read() {
        Ok(above) => above.clone(),
        Err(_) => {
            signal_guard::schedule_nudge();
            None
        }
    };
    let Some(open) = open else {
        return rsx! {};
    };
    let Some((room, ids)) = above.filter(|(room, _)| *room == open.to_bytes()) else {
        return rsx! {};
    };
    let Some(nearest) = ids.first().cloned() else {
        return rsx! {};
    };
    let label = match ids.len() {
        1 => "1 unread mention above".to_string(),
        n => format!("{n} unread mentions above"),
    };
    rsx! {
        div { class: "absolute top-2 inset-x-0 z-10 flex justify-center pointer-events-none",
            div {
                "data-testid": "mention-jump-bar",
                class: "pointer-events-auto flex items-center rounded-full bg-panel border border-border shadow-md text-[13px]",
                button {
                    r#type: "button",
                    "data-testid": "mention-jump-button",
                    class: "flex items-center gap-1.5 pl-3 pr-2 py-1.5 rounded-l-full font-semibold text-link hover:bg-surface transition-colors",
                    onclick: move |_| {
                        let target = (open, format!("{:?}", nearest.0));
                        crate::util::defer(move || *PENDING_MESSAGE_JUMP.write() = Some(target));
                    },
                    {line_icon(CHEVRON_UP_ICON_PATH, 14)}
                    "{label}"
                }
                button {
                    r#type: "button",
                    "data-testid": "mention-jump-dismiss",
                    class: "pl-2 pr-3 py-1.5 rounded-r-full text-text-muted hover:text-text hover:bg-surface transition-colors",
                    title: "Mark as read",
                    "aria-label": "Dismiss and mark as read",
                    onclick: move |_| {
                        let ids = ids.clone();
                        mark_read(move |item| item.room == room && ids.contains(&item.message))
                    },
                    span { "aria-hidden": "true", "\u{2715}" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_counts_as_seen_once_half_of_it_is_in_view() {
        // A 100px row, a view at 50..450.
        assert!(on_screen(200.0, 100.0, 50.0, 400.0));
        assert!(on_screen(0.0, 100.0, 50.0, 400.0));
        assert!(!on_screen(-10.0, 100.0, 50.0, 400.0));
        assert!(!on_screen(-500.0, 100.0, 50.0, 400.0));
        assert!(!on_screen(450.0, 100.0, 50.0, 400.0));
        // Taller than the view: half the view is enough.
        assert!(on_screen(250.0, 2000.0, 50.0, 400.0));
        assert!(!on_screen(251.0, 2000.0, 50.0, 400.0));
    }

    #[test]
    fn only_messages_before_the_first_rendered_row_are_above() {
        let id = |n| MessageId(freenet_scaffold::util::FastHash(n));
        let all = || (1..=4).map(id);
        let first = row_id(&id(3));
        let above = ids_before(all(), Some(&first));
        assert_eq!(above, [id(1), id(2)].into());
        assert!(ids_before(all(), Some("msg-gone")).is_empty());
        assert!(ids_before(all(), None).is_empty());
    }
}
