//! Each room remembers how far its history was scrolled when it was left, for this session.
//!
//! What is kept is the RAW scroll offset the history last reported, not a message. Content
//! inserted above that place while the room is away (rare in the native app, where history is
//! not paged in at the top) shifts what the offset points at. Nothing is written to disk.
//!
//! A room left at its end is forgotten, so it opens at its newest message as it always did.
//! Opening a room still marks it read, exactly as before: this only moves the scroll.
//!
//! On reopening, the scroll is applied once the history has reported that it is drawn. An
//! explicit jump (the overview's first unread mention, a search hit, a quoted reply) wins over
//! the remembered offset.
//!
//! The inbox keeps an offset for each of its tabs the same way, from when an item is opened until
//! the inbox is opened afresh.

use std::collections::HashMap;

use rune::Tx;

use super::model::Room;
use super::{Chat, overview};

/// Frames the per-frame hook keeps asking for while the history has not drawn.
const DRAW_WAKES: u16 = 60;

pub(super) fn scroll_key(room: &str) -> String {
    format!("history-scroll-{room}")
}

/// A remembered offset waiting for its scroll view to be drawn.
#[derive(Debug)]
struct Restore {
    /// The scroll view's key.
    key: String,
    offset: f32,
    /// The number of history reports when it was staged; a later one means a fresh draw.
    seen: u64,
    waited: u16,
}

#[derive(Default)]
pub(super) struct ScrollMemory {
    pub(super) offsets: HashMap<String, f32>,
    /// The inbox's, by tab.
    pub(super) inbox: [f32; 2],
    restore: Option<Restore>,
}

impl ScrollMemory {
    pub(super) fn retain_rooms(&mut self, rooms: &[Room]) {
        self.offsets
            .retain(|k, _| rooms.iter().any(|r| &r.key == k));
    }

    pub(super) fn has_pending_restore(&self) -> bool {
        self.restore.is_some()
    }
}

impl Chat {
    /// The open room's history is about to leave the screen: keep its offset, or forget the
    /// room when it was at its end.
    pub(super) fn remember_scroll(&mut self) {
        // What covers the room recorded it when it opened.
        if self.room_covered() {
            return;
        }
        let Some(room) = self.room().map(|r| r.key.clone()) else {
            return;
        };
        // Its remembered offset has not been put back yet: where the history is now was never
        // the reader's place, so the memory stays as it was.
        if self
            .scroll_memory
            .restore
            .as_ref()
            .is_some_and(|r| r.key == scroll_key(&room))
        {
            return;
        }
        let (offset, at_end) = {
            let pos = self.history_pos.borrow();
            if pos.key != scroll_key(&room) {
                return;
            }
            (pos.offset, pos.offset >= pos.max - 1.0)
        };
        if at_end {
            self.scroll_memory.offsets.remove(&room);
        } else {
            self.scroll_memory.offsets.insert(room, offset);
        }
    }

    /// The open room's history is about to be drawn afresh: scroll it back once it is drawn.
    pub(super) fn stage_restore(&mut self) {
        // Under the inbox no history is drawn: closing the inbox stages it.
        if self.overview {
            return;
        }
        self.scroll_memory.restore = None;
        let Some(room) = self.room().map(|r| r.key.clone()) else {
            return;
        };
        if let Some(&offset) = self.scroll_memory.offsets.get(&room) {
            self.stage(scroll_key(&room), offset);
        }
    }

    fn stage(&mut self, key: String, offset: f32) {
        let seen = self.history_pos.borrow().reports;
        self.scroll_memory.restore = Some(Restore {
            key,
            offset,
            seen,
            waited: 0,
        });
    }

    /// The inbox's open tab is about to leave the screen: keep how far it was scrolled.
    pub(super) fn remember_inbox_scroll(&mut self) {
        let key = overview::scroll_key(self.overview_tab);
        // Not put back yet, as in `remember_scroll`.
        let waiting = self.scroll_memory.restore.as_ref();
        if waiting.is_some_and(|r| r.key == key) {
            return;
        }
        let pos = self.history_pos.borrow();
        if pos.key == key {
            self.scroll_memory.inbox[self.overview_tab as usize] = pos.offset;
        }
    }

    /// The inbox's open tab is about to be drawn afresh: scroll it back once it is drawn.
    pub(super) fn stage_inbox_restore(&mut self) {
        self.scroll_memory.restore = None;
        let offset = self.scroll_memory.inbox[self.overview_tab as usize];
        if offset > 0.0 {
            self.stage(overview::scroll_key(self.overview_tab).to_owned(), offset);
        }
    }

    /// Apply a staged restore. Called every frame; true while it wants more frames.
    pub(super) fn apply_restore(&mut self, tx: &mut Tx) -> bool {
        if self.scroll_memory.restore.is_none() {
            return false;
        }
        let front = self.front_scroll_key();
        let Some(r) = &mut self.scroll_memory.restore else {
            return false;
        };
        let jumping = |j: &overview::Reveal| scroll_key(&j.room) == r.key;
        if front.as_ref() != Some(&r.key) || self.reveal.as_ref().is_some_and(jumping) {
            self.scroll_memory.restore = None;
            return false;
        }
        let drawn = {
            let pos = self.history_pos.borrow();
            pos.key == r.key && pos.reports > r.seen
        };
        if !drawn {
            r.waited = r.waited.saturating_add(1);
            return r.waited < DRAW_WAKES;
        }
        if self.overview {
            tx.scroll_to_instant(r.key.clone(), 0.0, r.offset);
        } else {
            tx.scroll_to_y(r.key.clone(), r.offset);
        }
        self.scroll_memory.restore = None;
        false
    }
}
