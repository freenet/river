//! The room history's reader position: the state shared by the render and
//! the raw scroll and resize callbacks (`ReaderPosition`), the range
//! resolution that records it, and the wasm-only DOM side that measures and
//! moves the view. Policy: `.claude/rules/history-scrolling.md`.

#[cfg(target_arch = "wasm32")]
use super::history_window::trim_would_rearm_backfill;
use super::history_window::{
    relocate_anchor, relocate_tail, relocate_window, HistoryWindow, RangeHold, WindowAnchor,
    INITIAL_WINDOW_ITEMS, WINDOW_ANCHOR_KEYS, WINDOW_GROWTH_ITEMS,
};
use super::{display_item_key, display_item_newest, DisplayItem, NewestKey};
#[cfg(any(target_arch = "wasm32", test))]
use crate::components::app::document_title::SeenEnd;
#[cfg(target_arch = "wasm32")]
use crate::components::app::CURRENT_ROOM;
#[cfg(target_arch = "wasm32")]
use crate::components::foreground::has_layout;
use crate::components::scroll_to_latest::NEWEST_IN_VIEW_SLACK_PX;
#[cfg(target_arch = "wasm32")]
use crate::components::scroll_to_latest::{is_arrival, scroll_to_end, HistoryDom};
#[cfg(target_arch = "wasm32")]
use dioxus::prelude::*;
use river_core::room_state::message::MessageId;
#[cfg(target_arch = "wasm32")]
use std::rc::Rc;

#[derive(Clone, PartialEq, Eq, Debug)]
enum ScrollTarget {
    End,
    /// `anchor_key` must match `format!("{:?}", id.0)` used for `msg-{id}` DOM ids
    /// (shared with `reply_highlight::jump_to_reply_target`).
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    Row {
        anchor_key: String,
    },
}

/// A one-shot request to take the view to the end of `room`'s history or to a
/// specific message row (`.claude/rules/history-scrolling.md`). The render
/// drops one made for another room, and the reading-position corrections stand
/// down while it is pending.
#[derive(Clone, PartialEq, Eq, Debug)]
struct ScrollRequest {
    room: Option<ed25519_dalek::VerifyingKey>,
    target: ScrollTarget,
}

/// The last reading position measured while the history was visible. A hidden
/// panel measures 0 everywhere, so the reveal restores from this instead.
#[derive(Clone, PartialEq, Debug)]
pub(super) struct ReadingAnchor {
    /// `(data-anchor-key, offset from the visible top)`, reading row first, then
    /// its neighbours nearest first, the one above before the one below. A
    /// neighbour stands in if the reading row is deleted. Keyed by message id
    /// because a group re-keys when its first message is pruned.
    rows: Vec<(String, i32)>,
    /// Display-item index at capture time; a relocation hint.
    item_hint: usize,
}

/// A reading position captured before a member-panel toggle (see
/// `restore_after_reflow`).
#[cfg(target_arch = "wasm32")]
struct ReflowRestore {
    anchor: ReadingAnchor,
    /// The container's width at the capture, to tell whether the toggle's
    /// render changed it.
    width: f64,
}

/// Rows a [`ReadingAnchor`] remembers, the reading row included.
#[cfg(target_arch = "wasm32")]
const READING_ANCHOR_ROWS: usize = 7;

/// Does the end hold survive the step from the last render's range to this
/// one, given each range's newest message (`None` for an empty range)? Only
/// when both have one and it is unchanged.
fn end_hold_survives(before: Option<&MessageId>, now: Option<&MessageId>) -> bool {
    before.is_some() && before == now
}

/// State shared by the render, its effects and the raw scroll and resize
/// callbacks. Plain cells, so reads never subscribe; re-renders come from
/// `window_items`. The render writes `has_newer` before the catch-up button
/// reads it.
#[derive(Default)]
pub(super) struct ReaderPosition {
    /// The IDENTITY of the item the last render's window started at, so
    /// arrivals GROW the window instead of sliding it (#501), and so index
    /// shifts from at-cap message pruning cannot move the head in content
    /// space (#505). See [`WindowAnchor`].
    pub(super) window_anchor: std::cell::RefCell<Option<WindowAnchor>>,
    /// Identity of a held range's last items (newest first), set only while
    /// `HistoryWindow::has_newer`. Relocated like `window_anchor`.
    pub(super) window_tail: std::cell::RefCell<Option<WindowAnchor>>,
    /// How many display items the last render actually put on screen; the
    /// backfill growth step grows from it (see `grown_window`).
    pub(super) window_rendered: std::cell::Cell<usize>,
    /// Whether the rendered window holds more than a fresh room-open would
    /// render, i.e. whether the bottom-settle trim has anything to do.
    pub(super) window_overgrown: std::cell::Cell<bool>,
    /// See [`ReadingAnchor`].
    pub(super) anchor: std::cell::RefCell<Option<ReadingAnchor>>,
    /// Whether the container was last seen without layout (behind a mobile
    /// panel), by the ResizeObserver or by a patch (`note_patch_while_hidden`).
    /// The next resize with layout restores.
    #[cfg(target_arch = "wasm32")]
    hidden: std::cell::Cell<bool>,
    /// The ResizeObserver `observe_history_resize` installed, so a patch that
    /// finds the container hidden can re-arm its observation.
    #[cfg(target_arch = "wasm32")]
    resize_observer: std::cell::RefCell<Option<web_sys::ResizeObserver>>,
    /// The last render's `HistoryWindow::has_newer`.
    pub(super) has_newer: std::cell::Cell<bool>,
    /// The pending explicit scroll, if any. While newer items are held back
    /// the render first selects the latest range for it.
    request: std::cell::RefCell<Option<ScrollRequest>>,
    /// The room opened with a jump to one of its messages pending
    /// (`PENDING_MESSAGE_JUMP`), so it does not open at its end: the jump's
    /// effect asks for the row, or for the end if the message is gone.
    opening_jump: std::cell::Cell<bool>,
    /// Set when `PENDING_MESSAGE_JUMP` dirties `window_items` for a `Row` request,
    /// cleared by the post-render history effect so a premature reveal resize does
    /// not drop the request before the expanded window has rendered.
    row_needs_render: std::cell::Cell<bool>,
    /// The mobile message sheet is open over the history, so a mention there is
    /// not on screen (`mention_jump.rs`).
    #[cfg(target_arch = "wasm32")]
    pub(super) under_sheet: std::cell::Cell<bool>,
    /// The next render extends a held range by one page of newer items.
    pub(super) extend_newer: std::cell::Cell<bool>,
    /// Bumped on every room change, so a deferred trim can detect one.
    pub(super) room_epoch: std::cell::Cell<u64>,
    /// The last value `note_newest_seen` published, so a repeat check (every
    /// settle, every render) schedules nothing.
    #[cfg(target_arch = "wasm32")]
    seen_noted: std::cell::RefCell<Option<SeenEnd>>,
    /// The end of the last render's range as the read rule sees it, `None`
    /// while newer messages are withheld: what `note_newest_seen` publishes.
    #[cfg(target_arch = "wasm32")]
    range_end: std::cell::RefCell<Option<SeenEnd>>,
    /// The end hold: `Some(end)` while the view sits at the end an explicit
    /// request put it at, or a scroll settled at; `end` is where the view
    /// sits at the end, as of the last scroll event (`HeldView`). Rows changing
    /// height take it back there (the ResizeObserver). The reader's first
    /// scroll away (once it takes the view past the 4px margin, in one scroll
    /// event or several), a change of newest message (the render), a room
    /// change and the panel hiding end it; an arrival that is followed lands
    /// a new request, which holds again. A clamp from the chat area growing
    /// keeps it.
    end_hold: std::cell::Cell<Option<HeldView>>,
    /// The room and newest message of the last render's range (`None` for an
    /// empty range). The next render tells a change of newest message from
    /// rows changing height by it. While the range reaches the room's latest
    /// message (`!has_newer`), it is what `follow_arrival_at_end` compares an
    /// arrival against.
    range_newest: std::cell::RefCell<Option<(ed25519_dalek::VerifyingKey, NewestKey)>>,
    /// The reading rows measured just before a patch that adds or removes
    /// rows above them (the backfill, a head swap), for
    /// `correct_view_after_patch` to put back. Offsets are from the view's
    /// top, so the clamp the browser applies when a patch shortens the
    /// content, before the effect runs, cancels out (#505).
    restore_after_patch: std::cell::RefCell<Option<ReadingAnchor>>,
    /// The reading rows measured just before the member panel opens or
    /// closes. The panel changes the chat column's width and every row
    /// rewraps; the effect after each toggle's render puts the reader back
    /// on their row (`after_panel_render`). No time limit; it is dropped once
    /// every toggle clicked so far has rendered.
    #[cfg(target_arch = "wasm32")]
    restore_after_reflow: std::cell::RefCell<Option<ReflowRestore>>,
    /// Member-panel toggles clicked, and their deferred writes performed. A
    /// render whose effect sees fewer writes than clicks is not the last of
    /// a burst (two clicks before the first renders are two writes, each
    /// rendered on its own), so the capture is kept for the next.
    #[cfg(target_arch = "wasm32")]
    panel_toggles: std::cell::Cell<(u32, u32)>,
}

impl ReaderPosition {
    #[cfg(target_arch = "wasm32")]
    pub(super) fn hidden(&self) -> bool {
        self.hidden.get()
    }

    /// Ask for one move to the end of `room`'s history (see [`ScrollRequest`]).
    pub(super) fn request_end(&self, room: Option<ed25519_dalek::VerifyingKey>) {
        *self.request.borrow_mut() = Some(ScrollRequest {
            room,
            target: ScrollTarget::End,
        });
        self.opening_jump.set(false);
        self.row_needs_render.set(false);
        self.drop_pending_corrections();
    }

    /// The room is opening for a pending jump: move nowhere, and count nothing
    /// as seen, until the jump's effect says where to.
    pub(super) fn open_for_jump(&self) {
        self.clear_request();
        self.opening_jump.set(true);
        self.drop_pending_corrections();
    }

    /// Whether the room was opening for a jump, which is now being decided.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(super) fn take_opening_jump(&self) -> bool {
        self.opening_jump.replace(false)
    }

    /// Ask for one move to `anchor_key` (`msg-{anchor_key}`) in `room`'s history.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(super) fn request_row(&self, room: ed25519_dalek::VerifyingKey, anchor_key: String) {
        *self.request.borrow_mut() = Some(ScrollRequest {
            room: Some(room),
            target: ScrollTarget::Row { anchor_key },
        });
        self.opening_jump.set(false);
        // Keep `end_hold` until `complete_scroll_request` actually moves the view
        // to the row: an aborted Row request (vanished target, room switch) leaves
        // a reader at the end still held there.
        self.row_needs_render.set(false);
        self.drop_pending_corrections();
    }

    pub(super) fn has_request(&self) -> bool {
        self.request.borrow().is_some() || self.opening_jump.get()
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn has_row_request(&self) -> bool {
        matches!(
            self.request.borrow().as_ref().map(|r| &r.target),
            Some(ScrollTarget::Row { .. })
        )
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn set_row_needs_render(&self, pending: bool) {
        self.row_needs_render.set(pending);
    }

    pub(super) fn clear_request(&self) {
        *self.request.borrow_mut() = None;
        self.row_needs_render.set(false);
    }

    /// Drop a pending `ScrollTarget::Row` for `room` if `groups` no longer holds its
    /// target, so a vanished message never leaves `has_request()` stuck.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(super) fn clear_row_if_missing(
        &self,
        groups: &[DisplayItem],
        room: Option<ed25519_dalek::VerifyingKey>,
    ) -> bool {
        let missing = {
            let req = self.request.borrow();
            match req.as_ref() {
                Some(ScrollRequest {
                    room: req_room,
                    target: ScrollTarget::Row { anchor_key },
                }) if *req_room == room => !groups
                    .iter()
                    .any(|item| item_holds_anchor_key(item, anchor_key)),
                _ => false,
            }
        };
        if missing {
            self.clear_request();
        }
        missing
    }

    /// Minimum tail window needed so a pending `ScrollTarget::Row` for `room`
    /// remains inside `select_latest` even if new messages arrived before render.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(super) fn min_window_for_pending_row(
        &self,
        groups: &[DisplayItem],
        room: Option<ed25519_dalek::VerifyingKey>,
    ) -> usize {
        let req = self.request.borrow();
        let Some(ScrollRequest {
            room: req_room,
            target: ScrollTarget::Row { anchor_key },
        }) = req.as_ref()
        else {
            return 0;
        };
        if *req_room != room {
            return 0;
        }
        groups
            .iter()
            .position(|item| item_holds_anchor_key(item, anchor_key))
            .map_or(0, |idx| groups.len().saturating_sub(idx))
    }

    /// Whether a `ScrollTarget::Row` is pending while the history is visible, laid
    /// out, and has rendered rows.
    #[cfg(target_arch = "wasm32")]
    pub(super) fn has_row_request_with_layout(&self) -> bool {
        if self.hidden()
            || !matches!(
                self.request.borrow().as_ref().map(|r| &r.target),
                Some(ScrollTarget::Row { .. })
            )
        {
            return false;
        }
        let Some(container) = ROOM_HISTORY.container() else {
            return false;
        };
        has_layout(&container)
            && container
                .query_selector("[data-item-key]")
                .is_ok_and(|row| row.is_some())
    }

    pub(super) fn clear_request_if_other_room(&self, room: Option<ed25519_dalek::VerifyingKey>) {
        if self
            .request
            .borrow()
            .as_ref()
            .is_some_and(|r| r.room != room)
        {
            *self.request.borrow_mut() = None;
            self.row_needs_render.set(false);
        }
    }

    /// Forget a backfill restore or head reposition still waiting for its
    /// effect. It was measured against the view a request is replacing, and an
    /// effect that ran after the request completed would undo it.
    fn drop_pending_corrections(&self) {
        *self.restore_after_patch.borrow_mut() = None;
        #[cfg(target_arch = "wasm32")]
        {
            *self.restore_after_reflow.borrow_mut() = None;
        }
    }

    /// Measure the reading rows before a patch moves rows above them (see
    /// `restore_after_patch`). Nothing to measure without layout.
    #[cfg(target_arch = "wasm32")]
    pub(super) fn capture_before_patch(&self) {
        // The index hint only serves `keep`, which never reads this capture.
        if let Some(anchor) = capture_reading_anchor(0) {
            *self.restore_after_patch.borrow_mut() = Some(anchor);
        }
    }

    /// The member panel is about to open or close, which rewraps every row.
    /// A reader at the end keeps the end hold, which the resize re-applies;
    /// anyone else has their reading row measured now, replacing any earlier
    /// toggle's, for `after_panel_render` to put back.
    #[cfg(target_arch = "wasm32")]
    pub(super) fn capture_before_reflow(&self) {
        let (clicked, written) = self.panel_toggles.get();
        self.panel_toggles.set((clicked + 1, written));
        let mut pending = self.restore_after_reflow.borrow_mut();
        // A toggle already in flight keeps its capture: the view has not
        // moved since, and its render has yet to restore against it.
        if pending.is_some() {
            return;
        }
        *pending = self.measure_for_reflow();
    }

    /// Natively there is no layout to measure.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn capture_before_reflow(&self) {}

    /// The reading rows and the history's width now, or `None` for a reader
    /// the end hold keeps or a hidden history.
    #[cfg(target_arch = "wasm32")]
    fn measure_for_reflow(&self) -> Option<ReflowRestore> {
        if self.end_hold.get().is_some() || self.hidden() {
            return None;
        }
        let container = ROOM_HISTORY.container()?;
        Some(ReflowRestore {
            anchor: capture_reading_anchor(0)?,
            width: container.get_bounding_client_rect().width(),
        })
    }

    /// A toggle's deferred write of `MEMBERS_PANEL_OPEN` is about to happen.
    #[cfg(target_arch = "wasm32")]
    pub(super) fn note_panel_toggle_written(&self) {
        let (clicked, written) = self.panel_toggles.get();
        self.panel_toggles.set((clicked, written + 1));
    }

    /// Natively nothing is counted.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn note_panel_toggle_written(&self) {}

    /// A member-panel toggle has rendered (an effect after the render that
    /// read `MEMBERS_PANEL_OPEN`): measuring now lays the new width out. If
    /// it changed, put the reader back on their row. If more toggles are
    /// still to render (two clicks before the first rendered), measure again
    /// for the next one; else the capture is used up, so nothing is left for
    /// a later, unrelated resize.
    #[cfg(target_arch = "wasm32")]
    pub(super) fn after_panel_render(&self) {
        let Some(reflow) = self.restore_after_reflow.borrow_mut().take() else {
            return;
        };
        let Some(container) = ROOM_HISTORY.container() else {
            return;
        };
        if self.end_hold.get().is_none()
            && has_layout(&container)
            && (container.get_bounding_client_rect().width() - reflow.width).abs() >= 0.5
        {
            restore_reading_anchor(&reflow.anchor);
            remember_reading_position(self);
        }
        let (clicked, written) = self.panel_toggles.get();
        if written < clicked {
            *self.restore_after_reflow.borrow_mut() = self.measure_for_reflow();
        }
    }

    /// Natively there is no layout to measure.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn after_panel_render(&self) {}

    /// No range on screen, or a new room's: end the hold and forget the last
    /// range, so the next render's range is never compared against it.
    pub(super) fn forget_range(&self) {
        *self.range_newest.borrow_mut() = None;
        #[cfg(target_arch = "wasm32")]
        {
            *self.range_end.borrow_mut() = None;
        }
        self.end_hold.set(None);
    }
}

/// Does `item` render the row a [`ReadingAnchor`] key names?
pub(super) fn item_holds_anchor_key(item: &DisplayItem, key: &str) -> bool {
    match item {
        DisplayItem::Messages(group) => group.messages.iter().any(|m| m.id == key),
        DisplayItem::Event(summary) => summary.id == key,
    }
}

/// Index of the first remembered row still in the room.
fn locate_reading_item(items: &[DisplayItem], anchor: &ReadingAnchor) -> Option<usize> {
    anchor.rows.iter().find_map(|(key, _)| {
        relocate_anchor(items.len(), anchor.item_hint, |i| {
            item_holds_anchor_key(&items[i], key)
        })
    })
}

/// The scroll shift that puts the first surviving remembered row back at its
/// offset. `None` when none is rendered.
#[cfg(any(target_arch = "wasm32", test))]
fn reading_anchor_shift(
    anchor: &ReadingAnchor,
    top_now: impl Fn(&str) -> Option<i32>,
) -> Option<i32> {
    anchor
        .rows
        .iter()
        .find_map(|(key, saved)| top_now(key).map(|now| now - saved))
}

/// Does `key` identify `item`, without allocating a key `String`?
///
/// The relocation walk compares keys against up to every item on a miss;
/// building a `String` per probe made that O(total) allocations per render at
/// the at-cap steady state (#505).
fn display_item_key_matches(item: &DisplayItem, key: &str) -> bool {
    match item {
        DisplayItem::Messages(group) => group.messages[0].id == key,
        DisplayItem::Event(summary) => summary.id == key,
    }
}

/// Resolve the range this render puts on screen, and record it in `reader` for
/// the next render, the settle handler and the read rule. Writes only
/// `reader`'s cells, which nothing renders from: re-resolving with the values
/// just written is a fixed point. `room` is the open room.
///
/// Also returns whether rendered content at or above the new head was removed
/// in this very patch: the old head is gone (pruned, deleted, or re-keyed by a
/// drained first message) or now sits BEFORE the range (newer paging). The
/// reader's offset then needs the head reposition's compensation.
pub(super) fn resolve_rendered_range(
    groups: &[DisplayItem],
    requested_window: usize,
    room: Option<ed25519_dalek::VerifyingKey>,
    reader: &ReaderPosition,
) -> (HistoryWindow, bool) {
    // Re-locate the anchored window by IDENTITY: at-cap pruning shifts every
    // index, so the stored index is only a hint, and the head key alone can
    // vanish while its neighbors survive (#505; see `WindowAnchor`
    // and `relocate_window`). A pending request (Latest, an own send) swaps a
    // held range for the latest one, so it forgets all three.
    let select_latest = reader.has_request() && reader.has_newer.get();
    let (prev_anchor, prev_tail, keep) = if select_latest {
        (None, None, None)
    } else {
        (
            reader.window_anchor.borrow().clone(),
            reader.window_tail.borrow().clone(),
            // Keep the reading row, plus one item for a group the view top
            // cuts through.
            reader
                .anchor
                .borrow()
                .as_ref()
                .and_then(|a| locate_reading_item(groups, a))
                .map(|i| i.saturating_sub(1)),
        )
    };
    let key_at = |i: usize, key: &str| display_item_key_matches(&groups[i], key);
    let relocated = prev_anchor
        .as_ref()
        .map(|a| relocate_window(groups.len(), a, key_at));
    let extend_newer = reader.extend_newer.replace(false);
    let held_end = prev_tail.as_ref().map(|t| {
        let end = relocate_tail(groups.len(), t, key_at)
            // Every held item gone: keep the count.
            .unwrap_or_else(|| relocated.map_or(0, |r| r.start) + reader.window_rendered.get());
        if extend_newer {
            end + WINDOW_GROWTH_ITEMS
        } else {
            end
        }
    });
    let mut history_window = HistoryWindow::resolve_held(
        groups.len(),
        requested_window,
        relocated.as_ref().map(|r| r.start),
        RangeHold {
            end: held_end,
            keep,
        },
    );
    // A pending request lands at the latest message. If this render's own
    // arrivals hold the range's end (the ceiling), as a followed burst or a
    // send at the ceiling does, it takes the latest range instead.
    if reader.has_request() && history_window.has_newer && !select_latest {
        history_window =
            HistoryWindow::resolve_held(groups.len(), requested_window, None, RangeHold::default());
    }
    let head_removed =
        relocated.is_some_and(|r| !r.head_survived || history_window.start > r.start);
    let shown = &groups[history_window.start..history_window.end];

    // Where this render started, so the NEXT one grows instead of sliding
    // (#501).
    *reader.window_anchor.borrow_mut() = Some(WindowAnchor {
        keys: groups[history_window.start..]
            .iter()
            .take(WINDOW_ANCHOR_KEYS)
            .map(display_item_key)
            .collect(),
        index: history_window.start,
    });
    // See `grown_window`.
    reader
        .window_rendered
        .set(history_window.end - history_window.start);
    // Only a held range remembers its end.
    *reader.window_tail.borrow_mut() = history_window.has_newer.then(|| WindowAnchor {
        keys: shown
            .iter()
            .rev()
            .take(WINDOW_ANCHOR_KEYS)
            .map(display_item_key)
            .collect(),
        index: history_window.end - 1,
    });
    reader.has_newer.set(history_window.has_newer);
    // A change of newest message ends the end hold; anything else keeps it.
    // Against the last render, so a request's own render (an own
    // send's message) comes before its hold.
    let shown_newest = room.zip(shown.last().and_then(display_item_newest));
    let before = reader.range_newest.replace(shown_newest.clone());
    let id = |newest: &Option<(_, NewestKey)>| newest.as_ref().map(|(_, key)| key.id.clone());
    if !end_hold_survives(id(&before).as_ref(), id(&shown_newest).as_ref()) {
        reader.end_hold.set(None);
    }
    #[cfg(target_arch = "wasm32")]
    {
        *reader.range_end.borrow_mut() = room
            .filter(|_| !history_window.has_newer)
            .and_then(|room| seen_end(groups, room, chrono::Utc::now().timestamp_millis()));
    }
    // Tell the settle handler whether a bottom-settle trim would shrink
    // anything.
    reader.window_overgrown.set(
        requested_window > INITIAL_WINDOW_ITEMS
            || history_window.end - history_window.start > INITIAL_WINDOW_ITEMS,
    );
    (history_window, head_removed)
}

/// The end of `groups` as the read rule sees it at `now_ms`: the newest message
/// not dated ahead, and those after it. Within an event summary only its newest
/// event is looked at; events are never counted as unread. `None` for no items.
#[cfg(any(target_arch = "wasm32", test))]
pub(super) fn seen_end(
    groups: &[DisplayItem],
    room: ed25519_dalek::VerifyingKey,
    now_ms: i64,
) -> Option<SeenEnd> {
    let limit = now_ms.saturating_add(crate::util::send_time::AHEAD_TOLERANCE.as_millis() as i64);
    let mut ahead = Vec::new();
    for item in groups.iter().rev() {
        let newest_first: Vec<(i64, &MessageId)> = match item {
            DisplayItem::Messages(group) => group
                .messages
                .iter()
                .rev()
                .map(|m| (m.sent_ms, &m.message_id))
                .collect(),
            DisplayItem::Event(summary) => vec![(summary.last_sent_ms, &summary.last_message_id)],
        };
        for (sent_ms, id) in newest_first {
            if sent_ms <= limit {
                return Some(SeenEnd {
                    room,
                    settled: Some(id.clone()),
                    ahead,
                });
            }
            ahead.push(id.clone());
        }
    }
    (!ahead.is_empty()).then_some(SeenEnd {
        room,
        settled: None,
        ahead,
    })
}

/// Trailing delay used to spot a scroll settling on browsers with no
/// `scrollend` event (Safari before 17.4).
#[cfg(target_arch = "wasm32")]
const SCROLL_SETTLE_DEBOUNCE_MS: i32 = 120;

/// Refresh the saved reading position, keeping the old one when nothing can be
/// measured. Called at every settle, before a newer page, once an explicit
/// request or a reveal has placed the view, and when the Rooms or Members
/// button hides the chat panel (afterwards there is no geometry to read). A
/// breakpoint hide relies on the last settle.
#[cfg(target_arch = "wasm32")]
pub(super) fn remember_reading_position(reader: &ReaderPosition) {
    let range_start = reader
        .window_anchor
        .borrow()
        .as_ref()
        .map_or(0, |a| a.index);
    if let Some(anchor) = capture_reading_anchor(range_start) {
        *reader.anchor.borrow_mut() = Some(anchor);
    }
}

/// Natively there is no layout to measure.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn remember_reading_position(_reader: &ReaderPosition) {}

/// The room history's scroll container and newest-message sentinel.
#[cfg(target_arch = "wasm32")]
pub(super) const ROOM_HISTORY: HistoryDom = HistoryDom {
    container_id: "chat-scroll-container",
    sentinel_id: "bottom-sentinel",
    under_dm_thread: true,
};

/// Measure the first message or event row that starts inside the view (else
/// the one the view's top cuts through, see [`reading_row_index`]), with its
/// nearest neighbours. A binary search over item rows keeps this to a
/// handful of layout reads, cheap enough for every settle.
#[cfg(target_arch = "wasm32")]
fn capture_reading_anchor(range_start: usize) -> Option<ReadingAnchor> {
    use wasm_bindgen::JsCast;
    let container = ROOM_HISTORY.container()?;
    if !has_layout(&container) {
        return None;
    }
    let view = container.get_bounding_client_rect();
    let view_top = view.top();
    let rows = container.query_selector_all("[data-item-key]").ok()?;
    let row = |i: u32| {
        rows.item(i)
            .and_then(|n| n.dyn_into::<web_sys::Element>().ok())
    };
    let n = rows.length();
    // The first item row whose bottom is below the visible top.
    let (mut lo, mut hi) = (0u32, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let bottom = row(mid).map_or(f64::MAX, |r| r.get_bounding_client_rect().bottom());
        if bottom <= view_top {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo == n {
        return None;
    }
    // The anchor-keyed rows in that item and its neighbours, in page order.
    let mut found: Vec<(String, f64, f64)> = Vec::new();
    for i in lo.saturating_sub(1)..(lo + 3).min(n) {
        let Some(item) = row(i) else { continue };
        let mut push = |el: &web_sys::Element| {
            if let Some(key) = el.get_attribute("data-anchor-key") {
                let rect = el.get_bounding_client_rect();
                found.push((key, rect.top(), rect.bottom()));
            }
        };
        if item.has_attribute("data-anchor-key") {
            push(&item);
        } else if let Ok(inner) = item.query_selector_all("[data-anchor-key]") {
            for j in 0..inner.length() {
                if let Some(el) = inner
                    .item(j)
                    .and_then(|n| n.dyn_into::<web_sys::Element>().ok())
                {
                    push(&el);
                }
            }
        }
    }
    let edges: Vec<(f64, f64)> = found
        .iter()
        .map(|(_, top, bottom)| (*top, *bottom))
        .collect();
    let reading = reading_row_index(&edges, view_top, view.bottom())?;
    let mut rows = Vec::with_capacity(READING_ANCHOR_ROWS);
    let entry = |i: usize| (found[i].0.clone(), (found[i].1 - view_top).round() as i32);
    rows.push(entry(reading));
    // The row above first: if the reading row is deleted, the row above stays
    // still, as it does when nothing corrects the removal.
    for d in 1..found.len() {
        if rows.len() >= READING_ANCHOR_ROWS {
            break;
        }
        if d <= reading {
            rows.push(entry(reading - d));
        }
        if reading + d < found.len() && rows.len() < READING_ANCHOR_ROWS {
            rows.push(entry(reading + d));
        }
    }
    Some(ReadingAnchor {
        rows,
        item_hint: range_start + lo as usize,
    })
}

/// Index of the row being read among `rows` (`(top, bottom)`, page order): the
/// first whose top lies in the view, else the one the view's top cuts through.
#[cfg(any(target_arch = "wasm32", test))]
fn reading_row_index(rows: &[(f64, f64)], view_top: f64, view_bottom: f64) -> Option<usize> {
    rows.iter()
        .position(|&(top, _)| top >= view_top - 0.5 && top < view_bottom)
        .or_else(|| {
            rows.iter()
                .position(|&(top, bottom)| top < view_top && bottom > view_top)
        })
}

/// Scroll so `anchor`'s first surviving row is back at its saved offset.
#[cfg(target_arch = "wasm32")]
fn restore_reading_anchor(anchor: &ReadingAnchor) {
    use wasm_bindgen::JsCast;
    let Some(container) = ROOM_HISTORY.container() else {
        return;
    };
    let view_top = container.get_bounding_client_rect().top();
    let Ok(els) = container.query_selector_all("[data-anchor-key]") else {
        return;
    };
    // One pass, measuring only the remembered keys, and stopping once they are
    // all found.
    let mut tops: std::collections::HashMap<String, i32> = std::collections::HashMap::new();
    for i in 0..els.length() {
        if tops.len() == anchor.rows.len() {
            break;
        }
        let Some(el) = els
            .item(i)
            .and_then(|n| n.dyn_into::<web_sys::Element>().ok())
        else {
            continue;
        };
        if let Some(key) = el.get_attribute("data-anchor-key") {
            if anchor.rows.iter().any(|(k, _)| *k == key) {
                let top = (el.get_bounding_client_rect().top() - view_top).round() as i32;
                tops.entry(key).or_insert(top);
            }
        }
    }
    let Some(shift) = reading_anchor_shift(anchor, |key| tops.get(key).copied()) else {
        return;
    };
    if shift != 0 {
        container.set_scroll_top(container.scroll_top() + shift);
    }
}

/// Height a trim to the newest `retained` items would leave. `None` when no
/// more than that many are rendered.
#[cfg(target_arch = "wasm32")]
fn retained_tail_height(container: &web_sys::Element, retained: usize) -> Option<i32> {
    let rows = container.query_selector_all("[data-item-key]").ok()?;
    let n = rows.length() as usize;
    if n <= retained {
        return None;
    }
    use wasm_bindgen::JsCast;
    let first = rows
        .item((n - retained) as u32)?
        .dyn_into::<web_sys::Element>()
        .ok()?;
    // Content coordinates, from the same rects as the container's own.
    let top_in_content = container.scroll_top() as f64 + first.get_bounding_client_rect().top()
        - container.get_bounding_client_rect().top();
    Some(container.scroll_height() - top_in_content.round() as i32)
}

/// Slack for deciding whether a scroll offset is at the end of the history.
///
/// `scrollTop` is fractional in every engine while `Element::scroll_top`
/// rounds, so an exact comparison would report a 1px difference on a view that
/// never moved. `conversation-autoscroll.spec.ts` is what catches this being
/// too tight.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
const SCROLL_TOP_SLACK_PX: i32 = 2;

/// The view's top and bottom edges, in content pixels, at the scroller's
/// end: where the end hold placed the view, or where the view would sit at
/// the end as of the last scroll event that kept the hold (see
/// [`end_hold_after_scroll`]). A reader's distance up from it is measured on
/// the top edge, which content growing below the view cannot move.
#[derive(Clone, Copy, Debug, PartialEq)]
struct HeldView {
    top: i32,
    bottom: i32,
}

/// Does a scroll to `now`, ending `from_end` px from the scroller's
/// absolute end, release the end hold held at `held`? Only a move the reader
/// made: both edges rose, the top edge more than 4px above `held`, and the
/// view ended more than 4px from the end. Content growing below the view in
/// the same frame adds to `from_end` but not to the top edge's rise, so it
/// cannot release a reader inside the margin. A clamp from the chat area
/// growing raises only the top, even with a row growing in the same frame.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn hold_released(held: HeldView, now: HeldView, from_end: i32) -> bool {
    let reader_rise = held.top - now.top;
    now.bottom < held.bottom - SCROLL_TOP_SLACK_PX
        && reader_rise as f64 > NEWEST_IN_VIEW_SLACK_PX
        && from_end as f64 > NEWEST_IN_VIEW_SLACK_PX
}

/// The end hold after a scroll event moved the view to `now`, ending
/// `from_end` px from the scroller's absolute end: released
/// ([`hold_released`]), or where the view sits at the end now, which the
/// next event is measured from.
///
/// Measuring from the end rather than from the previous event makes small
/// scroll events add up: twenty 1px events release the hold as one 20px
/// scroll would. Taking the end afresh on each event keeps it current after
/// a clamp from the chat area growing, the content shrinking under the view
/// or a trim, so a reader a few pixels up when one lands still releases the
/// hold once they are more than 4px from the new end.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn end_hold_after_scroll(held: HeldView, now: HeldView, from_end: i32) -> Option<HeldView> {
    (!hold_released(held, now, from_end)).then_some(HeldView {
        top: now.top + from_end,
        bottom: now.bottom + from_end,
    })
}

/// The view's edges as [`HeldView`] records them.
#[cfg(target_arch = "wasm32")]
fn view_of(container: &web_sys::Element) -> HeldView {
    let top = container.scroll_top();
    HeldView {
        top,
        bottom: top + container.client_height(),
    }
}

/// Is the view within the end hold's release margin of the scroller's
/// absolute end? Inside it a settle arms the hold; past it an upward scroll
/// releases it.
#[cfg(target_arch = "wasm32")]
fn at_end_within_release_margin(container: &web_sys::Element) -> bool {
    let from_end = container.scroll_height() - container.scroll_top() - container.client_height();
    from_end as f64 <= NEWEST_IN_VIEW_SLACK_PX
}

/// Take the view to the end and hold it there.
#[cfg(target_arch = "wasm32")]
fn hold_end(reader: &ReaderPosition, container: &web_sys::Element) {
    scroll_to_end(container);
    reader.end_hold.set(Some(view_of(container)));
    // Now, not at the settle: the row read before the request would bound the
    // next render's range (`keep`) and pull a swapped-out range back in.
    remember_reading_position(reader);
    note_newest_seen(reader);
}

/// Land an explicit request (opening, own send, Latest) at the end of the
/// history, and hold it there while rows change height.
#[cfg(target_arch = "wasm32")]
pub(super) fn land_at_end(reader: &ReaderPosition, container: &web_sys::Element) {
    reader.drop_pending_corrections();
    hold_end(reader, container);
}

/// Keep the reader's view still across the patch that just landed, from the
/// reading rows captured before it (`ReaderPosition::restore_after_patch`),
/// consumed here, applied or not.
///
/// - The backfill restore: the revealed items land ABOVE the current offset,
///   so without it the history jumps by their full height. Restoring the
///   offset is also what stops the backfill cascading: the sentinel ends up
///   above the viewport again, so it stops intersecting until the reader
///   scrolls back up to it.
/// - The head reposition, when the render swapped the window head for a
///   later item: the head was pruned out from under the anchor (an at-cap
///   room drains its oldest message on every arrival), or newer paging slid
///   the start past it (#505).
///
/// Browser scroll anchoring is off (see the container's `style`), so nothing
/// else compensates. A mid-window removal or late-loading media above the
/// viewport still shifts the reader: #507, in
/// `.claude/rules/history-scrolling.md`.
///
/// Synchronous, not deferred: Dioxus has already patched the DOM when effects
/// run, and reading layout here forces the reflow the correction needs. A
/// macrotask hop let the browser paint one frame of the moved rows at the
/// wrong offset before the correction landed — a flicker native scroll
/// anchoring used to mask (#505).
#[cfg(target_arch = "wasm32")]
pub(super) fn correct_view_after_patch(reader: &ReaderPosition) {
    let Some(anchor) = reader.restore_after_patch.borrow_mut().take() else {
        return;
    };
    // An explicit request owns the view until it lands (#501).
    if reader.has_request() {
        return;
    }
    // Hidden rows measure 0; the reveal restores the reader instead.
    if ROOM_HISTORY.container().is_some_and(|c| has_layout(&c)) {
        restore_reading_anchor(&anchor);
    }
}

/// Follow an arrival for a reader at the end, by the rule in
/// `.claude/rules/history-scrolling.md`: ask for one move to the end when this
/// render brings a newer newest message and `HistoryDom::arrival_follows`.
/// Runs in render, so the DOM still shows the previous render; measuring after
/// the patch would count the arrival's own height against the band.
#[cfg(target_arch = "wasm32")]
pub(super) fn follow_arrival_at_end(
    groups: &[DisplayItem],
    room: Option<ed25519_dalek::VerifyingKey>,
    reader: &ReaderPosition,
) {
    // A pending request already owns the view; a held range is not at the end.
    if reader.has_request() || reader.has_newer.get() || reader.hidden() {
        return;
    }
    let Some(room) = room else {
        return;
    };
    let previous = reader
        .range_newest
        .borrow()
        .as_ref()
        .filter(|(rendered_room, _)| *rendered_room == room)
        .map(|(_, key)| key.clone());
    let now = groups.last().and_then(display_item_newest);
    if !is_arrival(previous.as_ref(), now.as_ref(), false) {
        return;
    }
    if ROOM_HISTORY.arrival_follows() {
        reader.request_end(Some(room));
    }
}

/// Finish the pending [`ScrollRequest`] once the history has rows and layout:
/// take the view to the end, then let the paging strips mount. A hidden panel
/// (including one revealed but not yet restored) or an empty room keeps it
/// pending. Returns whether it finished one.
#[cfg(target_arch = "wasm32")]
pub(super) fn complete_scroll_request(
    reader: &ReaderPosition,
    opening_snap_done: Signal<bool>,
) -> bool {
    let Some(request) = reader.request.borrow().clone() else {
        return false;
    };
    let Some(container) = ROOM_HISTORY.container() else {
        return false;
    };
    if !has_layout(&container)
        || reader.hidden()
        || !container
            .query_selector("[data-item-key]")
            .is_ok_and(|row| row.is_some())
    {
        return false;
    }
    match &request.target {
        ScrollTarget::End => {
            reader.clear_request();
            land_at_end(reader, &container);
        }
        ScrollTarget::Row { anchor_key } => {
            let row_id = format!("msg-{anchor_key}");
            let mounted = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(&row_id))
                .is_some_and(|el| container.contains(Some(&el)));
            if !mounted {
                return false;
            }
            reader.clear_request();
            reader.drop_pending_corrections();
            reader.end_hold.set(None);
            super::reply_highlight::jump_to_reply_target(&row_id);
            // If the target was already at the end (no scroll event fires when scrollTop
            // clamps/stays put), re-arm the end hold immediately (adjusting at most
            // NEWEST_IN_VIEW_SLACK_PX) so resize keeps following.
            if !reader.has_newer.get() && at_end_within_release_margin(&container) {
                hold_end(reader, &container);
            } else {
                remember_reading_position(reader);
                note_newest_seen(reader);
            }
        }
    }
    // The strips wait for the view to reach the end once (#501). Deferred:
    // this can run from a raw observer callback, and the signal is rendered.
    crate::util::defer(move || {
        if CURRENT_ROOM.peek().owner_key == request.room
            && opening_snap_done.try_peek().is_ok_and(|done| !*done)
        {
            crate::util::try_set(opening_snap_done, true);
        }
    });
    true
}

/// Publish the newest message as seen if the reader can see it now (the read
/// rule in `.claude/rules/history-scrolling.md`). Marking a room read never
/// goes past what this publishes; see `document_title::NEWEST_SEEN`. Touches
/// no signal itself, so raw JS callbacks may call it; the write is deferred.
#[cfg(target_arch = "wasm32")]
pub(super) fn note_newest_seen(reader: &ReaderPosition) {
    // Only a range that reaches the latest message has a candidate.
    if reader.has_newer.get() {
        return;
    }
    let Some(newest) = reader.range_end.borrow().clone() else {
        return;
    };
    if reader.seen_noted.borrow().as_ref() == Some(&newest) {
        return;
    }
    // On the way to a message: the view is not where the reader will be.
    if reader.opening_jump.get() || reader.has_row_request() {
        return;
    }
    if reader.hidden() || !ROOM_HISTORY.end_seen() {
        return;
    }
    *reader.seen_noted.borrow_mut() = Some(newest.clone());
    crate::util::defer(move || {
        *crate::components::app::document_title::NEWEST_SEEN.write() = Some(newest);
    });
}

/// May a bottom-settle trim run now? Requires layout, the exact bottom of a
/// range that reaches the latest message, an overgrown window, nothing
/// pending, and a measured tail that clears the backfill strip (see
/// `trim_would_rearm_backfill`).
///
/// A settle at the bottom is the one moment a trim is invisible: removing rows
/// above the viewport shrinks `scrollHeight`, the browser clamps `scrollTop`
/// with it, and the same tail stays on the bottom edge. Anywhere else, with
/// scroll anchoring off, a trim shifts content under the reader, so growth
/// there is bounded by `WINDOW_ITEMS_CEILING` instead. Gated at
/// `SCROLL_TOP_SLACK_PX`: a trim from even a little above the bottom would
/// clamp the reader to the exact end, a visible yank.
#[cfg(target_arch = "wasm32")]
fn trim_is_due(container: &web_sys::Element, overgrown: bool, reader: &ReaderPosition) -> bool {
    if !overgrown
        || !has_layout(container)
        || reader.has_newer.get()
        || reader.hidden()
        || reader.has_request()
    {
        return false;
    }
    let distance = container.scroll_height() - container.scroll_top() - container.client_height();
    if distance > SCROLL_TOP_SLACK_PX {
        return false;
    }
    retained_tail_height(container, INITIAL_WINDOW_ITEMS)
        .is_some_and(|tail| !trim_would_rearm_backfill(tail, container.client_height()))
}

/// Listen for the history's scroll settling. Each settle remembers the reading
/// position, and a settle at the exact bottom trims a grown window.
///
/// `None` means the container was not in the DOM yet and the caller should try
/// again. The listeners last as long as what this returns, which the
/// conversation keeps until it unmounts (a viewed public room replaces it).
#[cfg(target_arch = "wasm32")]
#[must_use]
pub(super) fn install_scroll_settle_listener(
    window_items: Signal<usize>,
    reader: Rc<ReaderPosition>,
) -> Option<ScrollListeners> {
    use wasm_bindgen::prelude::*;

    let container = ROOM_HISTORY.container()?;

    // Passive throughout: none of these handlers call `preventDefault`, and the
    // jank this replaces (#151) came from doing work on the scroll path.
    let passive = web_sys::AddEventListenerOptions::new();
    passive.set_passive(true);

    // One DOM measurement per settle, not per scroll event.
    let settle = {
        let reader = reader.clone();
        Closure::wrap(Box::new(move || {
            let Some(container) = ROOM_HISTORY.container() else {
                return;
            };
            // Hidden, everything measures 0 and would read as "at the bottom".
            if !has_layout(&container) {
                return;
            }
            // Revealed but not restored yet: not the reader's position.
            if reader.hidden() {
                return;
            }
            // See `trim_is_due`. Any settle counts, ours included, so a touch
            // reader who only returns to the bottom through the
            // scroll-to-latest button still trims (#505).
            //
            // Deferred: this runs from a raw JS callback with no Dioxus scope,
            // and `window_items` is a signal the render subscribes to. See
            // .claude/rules/dioxus-signal-safety.md.
            if trim_is_due(&container, reader.window_overgrown.get(), &reader) {
                reader.window_overgrown.set(false);
                let reader = reader.clone();
                let epoch = reader.room_epoch.get();
                crate::util::defer(move || {
                    // Re-check: the reader may have moved, switched rooms or hidden
                    // the panel since the settle.
                    if reader.room_epoch.get() != epoch {
                        return;
                    }
                    if !ROOM_HISTORY
                        .container()
                        .is_some_and(|c| trim_is_due(&c, true, &reader))
                    {
                        // Still overgrown; a later settle at the bottom may trim.
                        reader.window_overgrown.set(true);
                        return;
                    }
                    *reader.window_anchor.borrow_mut() = None;
                    crate::util::try_set(window_items, INITIAL_WINDOW_ITEMS);
                });
            }
            // A reader who scrolled back to the end by hand is held there, as a
            // landed request would be, so the composer growing or the phone
            // keyboard opening keeps the newest message in view. Arrivals still
            // follow only by the follow rule: the hold ends on a newer newest.
            if reader.end_hold.get().is_none()
                && !reader.has_request()
                && !reader.has_newer.get()
                && at_end_within_release_margin(&container)
            {
                hold_end(&reader, &container);
            } else {
                remember_reading_position(&reader);
                note_newest_seen(&reader);
            }
            super::mention_jump::note_mentions_on_screen(&reader);
        }) as Box<dyn FnMut()>)
    };
    let settle_fn: js_sys::Function = settle.as_ref().unchecked_ref::<js_sys::Function>().clone();
    let debounce: Rc<std::cell::Cell<Option<i32>>> = Rc::default();

    // `scrollend` fires once, when the position has settled. Where it is
    // missing, a trailing debounce on `scroll` stands in; that listener still
    // measures nothing per event, it only resets a timer.
    let has_scrollend =
        js_sys::Reflect::has(&container, &JsValue::from_str("onscrollend")).unwrap_or(false);
    let (settle_event, on_settle_event) = if has_scrollend {
        let cb = Closure::wrap(Box::new(move |_: web_sys::Event| {
            let _ = settle_fn.call0(&JsValue::NULL);
        }) as Box<dyn FnMut(web_sys::Event)>);
        ("scrollend", cb)
    } else {
        let pending = debounce.clone();
        let cb = Closure::wrap(Box::new(move |_: web_sys::Event| {
            let Some(window) = web_sys::window() else {
                return;
            };
            if let Some(handle) = pending.take() {
                window.clear_timeout_with_handle(handle);
            }
            if let Ok(handle) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                &settle_fn,
                SCROLL_SETTLE_DEBOUNCE_MS,
            ) {
                pending.set(Some(handle));
            }
        }) as Box<dyn FnMut(web_sys::Event)>);
        ("scroll", cb)
    };

    // Release the hold only on a move the reader made: an upward scroll that
    // raises both of the view's edges, the top more than 4px above the end,
    // and ends more than 4px from the scroller's absolute end
    // (`hold_released`). Measured from where the view sits at the end, not
    // from the previous event, so small scroll events add up
    // (`end_hold_after_scroll`): no gesture tracking, and nothing outlives
    // the hold. Known limitation: the
    // padding below the newest message lets this release while that message
    // is visible and Latest stays hidden (#765). Returns at once unless a
    // hold is on, keeping the scroll path light (#151).
    let release_hold = Closure::wrap(Box::new(move |_: web_sys::Event| {
        let Some(held) = reader.end_hold.get() else {
            return;
        };
        let Some(container) = ROOM_HISTORY.container() else {
            return;
        };
        let now = view_of(&container);
        let from_end = container.scroll_height() - now.bottom;
        // A row growing leaves `scrollTop` alone, and a clamp when the history
        // shrinks lands on the end. A clamp from the chat area growing (the
        // composer collapsing, the keyboard closing) raises only the top edge,
        // even when a row grows in the same frame. In each case the
        // ResizeObserver then takes the view back to the end.
        reader
            .end_hold
            .set(end_hold_after_scroll(held, now, from_end));
    }) as Box<dyn FnMut(web_sys::Event)>);
    let on_scroll = vec![(settle_event, on_settle_event), ("scroll", release_hold)];
    for (event, cb) in &on_scroll {
        let _ = container.add_event_listener_with_callback_and_add_event_listener_options(
            event,
            cb.as_ref().unchecked_ref(),
            &passive,
        );
    }
    Some(ScrollListeners {
        container,
        on_scroll,
        debounce,
        _settle: settle,
    })
}

/// The history's scroll listeners. Dropping this removes them and cancels a
/// settle still waiting, so none can call a closure that has gone.
#[cfg(target_arch = "wasm32")]
pub(super) struct ScrollListeners {
    container: web_sys::Element,
    on_scroll: Vec<(
        &'static str,
        wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
    )>,
    /// The timer of the trailing debounce, where `scrollend` is missing.
    debounce: Rc<std::cell::Cell<Option<i32>>>,
    /// What the settle event (or the timer) calls.
    _settle: wasm_bindgen::closure::Closure<dyn FnMut()>,
}

#[cfg(target_arch = "wasm32")]
impl Drop for ScrollListeners {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        for (event, cb) in &self.on_scroll {
            let _ = self
                .container
                .remove_event_listener_with_callback(event, cb.as_ref().unchecked_ref());
        }
        if let (Some(timer), Some(window)) = (self.debounce.take(), web_sys::window()) {
            window.clear_timeout_with_handle(timer);
        }
    }
}

/// A patch landed while the history had no layout, and the ResizeObserver has
/// not reported the hide yet. Note the hide now, so the reveal restores the
/// reader.
///
/// The observer reports sizes only at a rendering update, against the size it
/// last reported. A hide and a reveal with no rendering update between them (a
/// breakpoint crossed and crossed back while the page was busy) reach it as no
/// change at all, yet a patch in between, such as an at-cap drain removing
/// rows above the reader, moves the rows under the scroll position the browser
/// keeps. So the container is observed afresh as well: a new observation
/// reports the revealed size whatever was reported before, and the reveal
/// reaches [`on_history_resize`] even when no observed size changed.
#[cfg(target_arch = "wasm32")]
pub(super) fn note_patch_while_hidden(reader: &ReaderPosition) {
    let Some(container) = ROOM_HISTORY.container() else {
        return;
    };
    if has_layout(&container) || reader.hidden.get() {
        return;
    }
    // Without the observer nothing would report the reveal, and `hidden`
    // would never clear.
    let observer = reader.resize_observer.borrow();
    let Some(observer) = observer.as_ref() else {
        return;
    };
    reader.hidden.set(true);
    // The view the hold kept is gone.
    reader.end_hold.set(None);
    // `observe` alone restarts an observed target too (per spec); the
    // `unobserve` says so rather than leaving it to that rule.
    observer.unobserve(&container);
    observer.observe(&container);
}

/// A size change of the history. The container's size is the history's
/// notice that the chat panel was hidden (it measures 0 behind the mobile
/// Rooms or Members panel) or shown again; a patch that lands while it is
/// hidden notes the hide too (`note_patch_while_hidden`). While the end hold
/// is on, any size change, of the container (the composer, the phone
/// keyboard) or of `#chat-content` (a row growing), takes the view back to
/// the end. Otherwise the browser keeps the top edge.
#[cfg(target_arch = "wasm32")]
fn on_history_resize(reader: &ReaderPosition, opening_snap_done: Signal<bool>) {
    let Some(container) = ROOM_HISTORY.container() else {
        return;
    };
    if !has_layout(&container) {
        reader.hidden.set(true);
        // The view the hold kept is gone.
        reader.end_hold.set(None);
        return;
    }
    // Revealed: finish a request made while hidden (a room opened behind the
    // panel), else put the reader back on their row. If an already-rendered Row
    // target still failed to mount once laid out, clear it so normal restore and
    // arrival-following resume.
    if reader.hidden.replace(false) {
        if !complete_scroll_request(reader, opening_snap_done) {
            if !reader.row_needs_render.get() && reader.has_row_request_with_layout() {
                reader.clear_request();
            }
            if !reader.has_row_request() {
                let anchor = reader.anchor.borrow().clone();
                if let Some(anchor) = anchor {
                    restore_reading_anchor(&anchor);
                }
                // The revealed height need not be the one captured.
                remember_reading_position(reader);
                note_newest_seen(reader);
            }
        }
        return;
    }
    if !reader.has_row_request() && reader.end_hold.get().is_some() {
        hold_end(reader, &container);
    }
}

/// Observe the history container and `#chat-content` with
/// [`on_history_resize`]. `None` means the container was not in the DOM yet and
/// the caller should try again. Observes as long as what this returns is kept.
#[cfg(target_arch = "wasm32")]
#[must_use]
pub(super) fn observe_history_resize(
    reader: Rc<ReaderPosition>,
    opening_snap_done: Signal<bool>,
) -> Option<ResizeWatch> {
    use wasm_bindgen::prelude::*;

    let container = ROOM_HISTORY.container()?;
    let callback_reader = reader.clone();
    let cb = Closure::wrap(Box::new(move |_: js_sys::Array| {
        on_history_resize(&callback_reader, opening_snap_done);
        // A reveal can put a mention on screen with no scroll and no render.
        super::mention_jump::note_mentions_on_screen(&callback_reader);
    }) as Box<dyn FnMut(js_sys::Array)>);
    let observer = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()).ok()?;
    observer.observe(&container);
    if let Some(content) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("chat-content"))
    {
        observer.observe(&content);
    }
    *reader.resize_observer.borrow_mut() = Some(observer.clone());
    Some(ResizeWatch {
        observer,
        _callback: cb,
    })
}

/// The history's ResizeObserver and its callback. Dropping this disconnects it.
#[cfg(target_arch = "wasm32")]
pub(super) struct ResizeWatch {
    observer: web_sys::ResizeObserver,
    _callback: wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array)>,
}

#[cfg(target_arch = "wasm32")]
impl Drop for ResizeWatch {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::super::history_window::WINDOW_ITEMS_CEILING;
    use super::super::EventSummary;
    use super::*;
    use chrono::DateTime;

    fn events(count: usize) -> Vec<DisplayItem> {
        (0..count)
            .map(|i| {
                DisplayItem::Event(EventSummary {
                    names: vec![format!("member {i}")],
                    id: format!("e{i}"),
                    last_time: DateTime::from_timestamp(i as i64, 0).unwrap(),
                    last_sent_ms: i as i64 * 1_000,
                    last_message_id: MessageId(freenet_scaffold::util::fast_hash(
                        format!("e{i}").as_bytes(),
                    )),
                })
            })
            .collect()
    }

    /// Backlog 1286: the read rule gets the newest message not dated ahead, and
    /// those dated ahead after it, so the marker never rests on one of them.
    #[test]
    fn the_seen_end_separates_messages_dated_ahead() {
        let room = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]).verifying_key();
        // Events one second apart from the epoch; the first is dated 0.
        let items = events(200);
        let id = |i: usize| display_item_newest(&items[i]).unwrap().id;
        let tolerance = crate::util::send_time::AHEAD_TOLERANCE.as_millis() as i64;

        // The newest is exactly the tolerance ahead: ordinary clock skew.
        let end = seen_end(&items, room, 199_000 - tolerance).unwrap();
        assert_eq!((end.settled, end.ahead), (Some(id(199)), vec![]));
        // Two are further ahead than that, newest first.
        let end = seen_end(&items, room, 197_000 - tolerance).unwrap();
        assert_eq!(end.settled, Some(id(197)));
        assert_eq!(end.ahead, vec![id(199), id(198)]);
        // Every shown message is dated ahead: there is nowhere for a marker.
        let end = seen_end(&items[198..], room, 197_000 - tolerance).unwrap();
        assert_eq!((end.settled, end.ahead.len()), (None, 2));
        assert_eq!(seen_end(&[], room, 0), None);
    }

    /// Opening for a jump owns the view like a request, until the jump's effect
    /// asks for the row, or for the end when the message is gone.
    #[test]
    fn opening_for_a_jump_holds_the_view_until_a_move_is_asked_for() {
        let room = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]).verifying_key();
        let reader = ReaderPosition::default();
        reader.request_end(None);
        reader.open_for_jump();
        assert!(reader.has_request());
        assert!(reader.request.borrow().is_none(), "no move to the end");
        reader.request_end(Some(room));
        assert!(!reader.take_opening_jump(), "another move replaces it");
        reader.open_for_jump();
        assert!(reader.take_opening_jump());
        assert!(!reader.has_request());
    }

    #[test]
    fn clear_row_if_missing_drops_vanished_target_only_for_matching_room() {
        let room_a = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]).verifying_key();
        let room_b = ed25519_dalek::SigningKey::from_bytes(&[2u8; 32]).verifying_key();
        let groups = events(3);
        let target_key = super::super::display_item_key(&groups[1]);

        let reader = ReaderPosition::default();
        reader.end_hold.set(Some(HeldView {
            top: 0,
            bottom: 100,
        }));
        reader.request_row(room_a, target_key.clone());
        assert!(
            reader.end_hold.get().is_some(),
            "request_row preserves end_hold until the jump actually moves the view"
        );
        assert!(!reader.clear_row_if_missing(&groups, Some(room_b)));
        assert!(reader.has_request());
        assert!(!reader.clear_row_if_missing(&groups, Some(room_a)));
        assert!(reader.has_request());
        assert!(reader.clear_row_if_missing(&groups[2..], Some(room_a)));
        assert!(!reader.has_request());
        assert!(reader.end_hold.get().is_some());

        reader.request_row(room_a, target_key);
        reader.clear_request_if_other_room(Some(room_a));
        assert!(reader.has_request());
        reader.clear_request_if_other_room(Some(room_b));
        assert!(!reader.has_request());

        reader.request_end(Some(room_a));
        assert!(!reader.clear_row_if_missing(&[], Some(room_a)));
        assert!(reader.has_request());
    }

    #[test]
    fn min_window_for_pending_row_tracks_target_across_new_arrivals() {
        let room = ed25519_dalek::SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let mut groups = events(10);
        let target_key = super::super::display_item_key(&groups[2]);
        let reader = ReaderPosition::default();
        reader.request_row(room, target_key);
        assert_eq!(reader.min_window_for_pending_row(&groups, Some(room)), 8);
        // Simulate 4 new arrivals appended to the tail: the required window grows to keep target in range.
        groups.extend(events(14).into_iter().skip(10));
        assert_eq!(reader.min_window_for_pending_row(&groups, Some(room)), 12);
        assert_eq!(reader.min_window_for_pending_row(&groups, None), 0);
    }

    /// A burst past the ceiling holds the range's end, unless a request is
    /// pending (a followed arrival, an own send): that lands on the latest
    /// range.
    #[test]
    fn a_pending_request_takes_the_latest_range_past_the_ceiling() {
        let all = events(INITIAL_WINDOW_ITEMS + WINDOW_ITEMS_CEILING);
        for (pending, expect_held) in [(false, true), (true, false)] {
            let reader = ReaderPosition::default();
            resolve_rendered_range(
                &all[..INITIAL_WINDOW_ITEMS],
                INITIAL_WINDOW_ITEMS,
                None,
                &reader,
            );
            if pending {
                reader.request_end(None);
            }
            let (window, _) = resolve_rendered_range(&all, INITIAL_WINDOW_ITEMS, None, &reader);
            assert_eq!(window.has_newer, expect_held, "pending request: {pending}");
            if pending {
                assert_eq!(
                    window.end,
                    all.len(),
                    "the latest range ends at the newest item"
                );
            }
        }
    }

    /// The newest message id of a render of `items`, as the resolver
    /// extracts it.
    fn newest(items: &[DisplayItem]) -> Option<MessageId> {
        items.last().and_then(display_item_newest).map(|key| key.id)
    }

    /// `items` with `extra` inserted above the last one.
    fn above_last(items: &[DisplayItem], extra: &DisplayItem) -> Vec<DisplayItem> {
        let (last, rest) = items.split_last().expect("a non-empty range");
        rest.iter().chain([extra, last]).cloned().collect()
    }

    /// Only a change of newest message ends the hold (a followed arrival lands
    /// a new request, which holds again). Rows that only change height
    /// (decryption, an image, an edit) leave the newest as it was and keep it.
    /// Deleting the newest ends it, though it is no arrival.
    #[test]
    fn the_end_hold_survives_only_an_unchanged_newest_message() {
        let all = events(20);
        let extra = &events(21)[20];
        let before = newest(&all[5..15]);
        for (now, survives, what) in [
            (all[5..16].to_vec(), false, "an append"),
            (
                all[6..16].to_vec(),
                false,
                "an append with an at-cap head drain",
            ),
            (all[0..15].to_vec(), true, "a backfill"),
            (
                above_last(&all[5..15], extra),
                true,
                "an insert above the newest",
            ),
            (
                above_last(&all[6..15], extra),
                true,
                "an insert above with a head drain in the same patch",
            ),
            (all[5..15].to_vec(), true, "an unchanged render"),
            (all[8..15].to_vec(), true, "a trim above"),
            ([&all[5..8], &all[9..15]].concat(), true, "a deletion above"),
            (all[5..14].to_vec(), false, "a deletion of the newest"),
        ] {
            assert_eq!(
                end_hold_survives(before.as_ref(), newest(&now).as_ref()),
                survives,
                "{what}"
            );
        }
    }

    /// Only a move the reader made releases the end hold: both of the view's
    /// edges rise and it ends more than 4px from the end. A clamp from the
    /// chat area growing raises only the top edge, even when a row grows in
    /// the same frame.
    #[test]
    fn the_end_hold_releases_only_on_a_move_the_reader_made() {
        let view = |top, bottom| HeldView { top, bottom };
        let held = view(1133, 1633);
        let mut wrong = Vec::new();
        for (now, from_end, released, what) in [
            (view(1073, 1573), 60, true, "the reader scrolls up 60px"),
            (
                view(1127, 1627),
                6,
                true,
                "the reader scrolls up 6px, past the margin",
            ),
            (
                view(1129, 1629),
                4,
                false,
                "the reader scrolls up 4px, exactly at the margin, which keeps the hold",
            ),
            (
                view(1128, 1628),
                5,
                true,
                "the reader scrolls up 5px, one past the margin, which releases the hold",
            ),
            (
                view(1129, 1629),
                10,
                false,
                "the reader scrolls up 4px while content grows below, so the rise alone is at the margin",
            ),
            (
                view(1123, 1623),
                4,
                false,
                "the reader scrolls up 10px but ends exactly 4px from the end, at the margin",
            ),
            (
                view(1130, 1630),
                3,
                false,
                "the reader scrolls up 3px, inside the margin",
            ),
            (
                view(871, 1633),
                0,
                false,
                "the composer collapses and the view clamps to the end",
            ),
            (
                view(871, 1633),
                80,
                false,
                "the composer collapses while the newest row grows 80px in the same frame",
            ),
            (
                view(871, 1632),
                80,
                false,
                "the same, with a 1px rounding difference",
            ),
            (
                view(1100, 1600),
                0,
                false,
                "the content shrinks and the view clamps to the end",
            ),
            (view(1133, 1633), 0, false, "no move"),
            (view(1140, 1640), 0, false, "a move down"),
        ] {
            if hold_released(held, now, from_end) != released {
                wrong.push(format!("{what}: expected released = {released}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Scroll events add up: a reader who leaves the end in steps of a pixel
    /// or two releases the hold once the steps together pass the 4px margin,
    /// as one jump that far would. A clamp or a trim in between counts from
    /// the new end, so neither an old count nor an old end survives it.
    /// Content growing or the chat area shrinking in the same frame as a step
    /// adds to the distance from the end but not to the reader's own rise, so
    /// it releases nobody inside the margin. Each sequence starts held at the
    /// end and runs every scroll event through the transition the scroll
    /// listener applies.
    #[test]
    fn the_end_hold_releases_once_small_upward_moves_add_up_past_the_margin() {
        let view = |top: i32, bottom: i32| HeldView { top, bottom };
        let held = view(1133, 1633);
        // `count` scroll events of `step` px up from `from`, a view at the
        // end, with the content unchanged.
        let upward = |from: HeldView, step: i32, count: i32| {
            (1..=count)
                .map(|i| (view(from.top - i * step, from.bottom - i * step), i * step))
                .collect::<Vec<_>>()
        };
        let then = |a: Vec<(HeldView, i32)>, b: Vec<(HeldView, i32)>| [a, b].concat();
        let chat_area_clamp = view(871, 1633);
        let shrink_clamp = view(1100, 1600);
        let mut wrong = Vec::new();
        // (scroll events, the event that releases the hold (0-based) or None, what)
        for (events, expected, what) in [
            (
                upward(held, 1, 20),
                Some(4),
                "twenty 1px scroll events up from the end",
            ),
            (
                upward(held, 2, 10),
                Some(2),
                "ten 2px scroll events up from the end",
            ),
            (upward(held, 1, 4), None, "four 1px scroll events up"),
            (
                (0..10)
                    .flat_map(|_| [(view(1132, 1632), 1), (view(1133, 1633), 0)])
                    .collect(),
                None,
                "1px up and back, ten times",
            ),
            (
                then(vec![(chat_area_clamp, 0)], upward(chat_area_clamp, 1, 20)),
                Some(5),
                "a clamp from the chat area growing, then 1px scroll events up",
            ),
            (
                then(vec![(shrink_clamp, 0)], upward(shrink_clamp, 1, 20)),
                Some(5),
                "the content shrinking under the view, then 1px scroll events up",
            ),
            (
                then(
                    upward(held, 1, 3),
                    then(vec![(chat_area_clamp, 0)], upward(chat_area_clamp, 1, 3)),
                ),
                None,
                "3px up, a clamp from the chat area growing, 3px up again",
            ),
            (
                vec![(shrink_clamp, 0), (view(838, 1600), 80)],
                None,
                "the content shrinking under the view, then the composer collapsing \
                 while the newest row grows 80px in the same frame",
            ),
            (
                then(upward(held, 1, 3), vec![(view(871, 1633), 80)]),
                None,
                "3px up, then the composer collapsing while the newest row grows \
                 80px in the same frame",
            ),
            (
                then(upward(held, 1, 4), vec![(view(1130, 1630), 83)]),
                None,
                "4px up, then 1px down while the newest row grows 80px in the same frame",
            ),
            (
                then(upward(held, 1, 3), vec![(view(1129, 1629), 84)]),
                None,
                "3px up, then 1px up while the newest row grows 80px in the same frame",
            ),
            (
                then(upward(held, 1, 3), vec![(view(1129, 1589), 44)]),
                None,
                "3px up, then 1px up after the composer grew 40px",
            ),
            (
                then(
                    upward(held, 1, 3),
                    then(
                        vec![(view(630, 1130), 3)],
                        upward(view(633, 1133), 1, 5)[3..].to_vec(),
                    ),
                ),
                Some(5),
                "3px up, a 500px trim, then 1px scroll events up from 3px",
            ),
        ] {
            let mut hold = Some(held);
            let mut released = None;
            for (i, (now, from_end)) in events.into_iter().enumerate() {
                hold = end_hold_after_scroll(hold.expect("still held"), now, from_end);
                if hold.is_none() {
                    released = Some(i);
                    break;
                }
            }
            if released != expected {
                wrong.push(format!(
                    "{what}: released at event {released:?}, expected {expected:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A backfill restore or head reposition measured before a request must
    /// not run after it: it would put the reader back where the request took
    /// them from.
    #[test]
    fn requesting_the_end_drops_pending_corrections() {
        let reader = ReaderPosition::default();
        *reader.restore_after_patch.borrow_mut() = Some(ReadingAnchor {
            rows: vec![("a".to_string(), 10)],
            item_hint: 0,
        });

        reader.request_end(None);

        assert_eq!(
            *reader.request.borrow(),
            Some(ScrollRequest {
                room: None,
                target: ScrollTarget::End,
            })
        );
        assert!(
            reader.restore_after_patch.borrow().is_none(),
            "a backfill restore or head reposition survived the request"
        );
    }

    /// A deleted reading row falls back to its nearest surviving neighbour,
    /// the one above first (the order `capture_reading_anchor` records).
    #[test]
    fn the_reading_anchor_restores_through_its_neighbours() {
        let anchor = ReadingAnchor {
            rows: vec![
                ("read".into(), 40),
                ("above".into(), -30),
                ("below".into(), 120),
            ],
            item_hint: 0,
        };
        // Everything survives: the reading row goes back to 40px.
        let dom = |rows: &'static [(&'static str, i32)]| {
            move |k: &str| rows.iter().find(|(rk, _)| *rk == k).map(|(_, t)| *t)
        };
        assert_eq!(
            reading_anchor_shift(&anchor, dom(&[("read", -600), ("below", -520)])),
            Some(-640)
        );
        // The reading row was deleted: the row above is restored to ITS
        // offset, even though the row below survived too.
        assert_eq!(
            reading_anchor_shift(&anchor, dom(&[("below", 700), ("above", 10)])),
            Some(40)
        );
        // Nothing survives: no move at all.
        assert_eq!(reading_anchor_shift(&anchor, dom(&[("other", 0)])), None);
    }

    /// The reading row is the first starting inside the view, else the one
    /// the view's top cuts through: never a row starting below the view.
    #[test]
    fn the_reading_row_starts_inside_the_view_or_spans_its_top() {
        let (top, bottom) = (0.0, 600.0);
        // A message spanning the whole view, the next one below the fold.
        assert_eq!(
            reading_row_index(&[(-100.0, 900.0), (900.0, 1000.0)], top, bottom),
            Some(0)
        );
        // The first row starting inside the view, not the one cut above it.
        assert_eq!(
            reading_row_index(&[(-50.0, 40.0), (40.0, 120.0)], top, bottom),
            Some(1)
        );
        // Subpixel above the top still counts as starting inside.
        assert_eq!(
            reading_row_index(&[(-0.4, 80.0), (80.0, 160.0)], top, bottom),
            Some(0)
        );
        // Every row above the view: none is being read.
        assert_eq!(
            reading_row_index(&[(-200.0, -100.0), (-100.0, 0.0)], top, bottom),
            None
        );
    }
}

/// Source-grep pins for the scroll wiring in [`Conversation`].
///
/// The behaviour these guard is only observable in a browser, and some of it
/// in no browser CI runs (a `scrollend`-less engine) or only on a race the
/// suite cannot force, so these make a silent revert in a refactor fail at
/// `cargo test` rather than in the field. Everything else is measured by
/// `ui/tests/conversation-autoscroll.spec.ts` and
/// `conversation-history-position.spec.ts`.
#[cfg(test)]
mod autoscroll_wiring_pins {
    /// The production halves of `conversation.rs` (the render) and this file
    /// (the scroll machinery), each cut at its first test module.
    ///
    /// Cut by a needle that cannot match itself — it contains an escaped
    /// newline in the source, not a literal one. `rfind` would land on
    /// whichever test module was appended most recently and quietly put these
    /// needles inside the scanned text, making every assertion below
    /// self-satisfying (freenet/river#471).
    fn production_source() -> String {
        [
            ("conversation.rs", include_str!("../conversation.rs")),
            ("history_scroll.rs", include_str!("history_scroll.rs")),
        ]
        .into_iter()
        .map(|(file, source)| {
            &source[..source
                .find("#[cfg(test)]\nmod tests {")
                .unwrap_or_else(|| panic!("{file} should have a `#[cfg(test)] mod tests` block"))]
        })
        .collect()
    }

    fn dense_production_source() -> String {
        production_source()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    /// The settle listener remembers the reading position and trims at the
    /// bottom. Safari before 17.4 has no `scrollend`, so the settle is spotted
    /// by a trailing debounce on `scroll` instead. Every engine Playwright
    /// drives exposes `scrollend`, so that branch NEVER executes in CI and
    /// could be deleted or broken without a single test going red.
    #[test]
    fn the_settle_listener_has_a_debounced_fallback() {
        let prod = production_source();
        assert!(
            prod.contains("*listening = install_scroll_settle_listener("),
            "`install_scroll_settle_listener` must actually be called from `Conversation`"
        );
        assert!(
            prod.contains("\"scrollend\""),
            "the settle is spotted once per scroll, via `scrollend`"
        );
        assert!(
            prod.contains("SCROLL_SETTLE_DEBOUNCE_MS") && prod.contains("\"scroll\""),
            "browsers without `scrollend` need the debounced `scroll` fallback; \
             nothing in the browser suite covers it, so it is pinned here"
        );
    }

    /// The scroll container opts out of browser scroll anchoring (see the
    /// comment at its `style`). With anchoring on, CI's WebKit, which anchors,
    /// could not see what iOS 26 and older do.
    #[test]
    fn the_scroll_container_disables_scroll_anchoring() {
        assert!(
            dense_production_source().contains(concat!("style:\"overflow-", "anchor:none;\"")),
            "#chat-scroll-container must set `overflow-anchor: none` — Safari \
             before 27 has no scroll anchoring, so the app's own corrections \
             must be the only ones"
        );
    }

    /// The #501/#505 windowing races the browser suite catches only when they
    /// fire, so these pins are their deterministic guard: the deferred trim
    /// re-checks the room, the backfill restore stands down while an explicit
    /// request is pending, and the backfill sentinel waits for the opening and
    /// for the room-switch reset to catch up.
    #[test]
    fn the_window_trims_at_the_bottom_and_backfill_waits_for_the_opening() {
        let dense = dense_production_source();
        assert!(
            dense.contains("ifreader.room_epoch.get()!=epoch{return;}"),
            "the deferred trim must re-check the room: the settle that \
             scheduled it is a task old, and the reader may have switched \
             rooms since"
        );
        // The capture is taken, and the guard returns, before the restore.
        let corrections = dense
            .split("fncorrect_view_after_patch(")
            .nth(1)
            .and_then(|body| body.split("restore_reading_anchor(&anchor);").next())
            .expect("correct_view_after_patch is missing");
        assert!(
            corrections.contains("letSome(anchor)=reader.restore_after_patch.borrow_mut().take()")
                && corrections.contains("ifreader.has_request(){return;}"),
            "the backfill restore (#501 H3) and the head reposition must stand \
             down while an explicit request is pending"
        );
        assert!(
            dense.contains(
                "ifhistory_window.has_older&&opening_snap_done()&&!room_changed_this_render"
            ),
            "the backfill sentinel must not mount until the room-open snap has \
             landed (#501 H2), including the one render where the previous \
             room's `opening_snap_done` is still true"
        );
    }

    /// Both #505 compensations capture the reading rows before the patch: the
    /// backfill sentinel before it grows the window, and the render when it
    /// swaps the head. The restore measures from the view's top, so neither
    /// the browser's clamp of `scrollTop` nor rows appended below the view in
    /// the same patch move it.
    #[test]
    fn head_swaps_reposition_the_reader() {
        let dense = dense_production_source();
        for guard in [
            "ifhead_removed&&!reader_position.has_request(){",
            "ifevt.data().is_intersecting().unwrap_or(false){",
        ] {
            let body = dense
                .split(guard)
                .nth(1)
                .and_then(|after| after.split('}').next())
                .unwrap_or_else(|| panic!("`{guard}` is missing"));
            assert!(
                body.contains("reader_position.capture_before_patch();"),
                "the head swap and the backfill must each capture before the patch"
            );
        }
        assert_eq!(
            dense
                .matches("reader_position.capture_before_patch();")
                .count(),
            2,
            "one capture for the head swap and one for the backfill"
        );
        assert!(
            dense.contains("letview_top=container.get_bounding_client_rect().top();"),
            "the reading rows are measured from the view's top"
        );
        // On reveal/resize, only a pending Row request suppresses restore_reading_anchor
        // and hold_end (leaving End requests unchanged), and laid-out unmounted Row
        // requests are cleared once no expanded render is still pending.
        assert!(
            dense.contains("if!reader.row_needs_render.get()&&reader.has_row_request_with_layout(){reader.clear_request();}")
                && dense.contains("if!reader.has_row_request(){")
                && dense.contains("if!reader.has_row_request()&&reader.end_hold.get().is_some(){"),
            "on_history_resize must scope restore/hold_end suppression to Row and clear stale laid-out Row requests"
        );
        let row_cleanup = dense
            .split("if!complete_scroll_request(&reader_position,opening_snap_done)&&has_groups&&reader_position.has_row_request_with_layout(){")
            .nth(1)
            .and_then(|after| after.split('}').next())
            .expect("post-render Row cleanup branch is missing");
        assert!(
            dense.contains("reader_position.set_row_needs_render(false);")
                && row_cleanup.contains("reader_position.clear_request();"),
            "the post-render history effect must clear row_needs_render and drop unmounted Row requests"
        );
        let row_complete = dense
            .split("ScrollTarget::Row{anchor_key}=>{")
            .nth(1)
            .and_then(|after| after.split("crate::util::defer(").next())
            .expect("ScrollTarget::Row completion arm is missing");
        assert!(
            row_complete.contains("reader.drop_pending_corrections();")
                && row_complete.contains("if!reader.has_newer.get()&&at_end_within_release_margin(&container){hold_end(reader,&container);}"),
            "Row jump completion must drop pending corrections and re-arm end_hold when landing at the end"
        );
    }
}
