//! The Mentions & Replies log: the last [`MAX_ITEMS`] messages, across every room, that mention
//! you or reply to one of yours.
//!
//! It is kept apart from the rooms because a room holds only its newest messages
//! (`max_recent_messages`): a mention that arrived while you were away can leave the room before
//! you are back. The log keeps who wrote it, when, and the text. The web UI has the same log
//! (`ui/src/mentions_log.rs`) in the chat delegate; this one is this device's own file
//! ([`crate::rooms::inbox_store`]).
//!
//! **Filled from the rooms, not from notifications** ([`InboxLog::scan`]): notifications skip the
//! first update after a start or a reconnect, which is the one that brings what was sent while you
//! were away.
//!
//! **Read** means the message was on screen for a moment in a window in front, or you opened it
//! from the inbox, or marked it read. Opening its room is not enough: the mention may be further
//! up. A message the app meets for the first time counts as read when the room's read position
//! (which the node keeps) is already past it. Read items stay listed.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use rune::Live;
use serde::{Deserialize, Serialize};

use super::Chat;
use super::model::{self, Room};
use crate::rooms::modes::NotificationMode;

/// The most items kept, over all rooms: the newest.
pub const MAX_ITEMS: usize = 200;

/// The most characters of a message kept.
const SNIPPET_CHARS: usize = 280;

/// How long, in seconds, a mention must have been in view before it counts as seen: a room is
/// drawn at its end before it is scrolled to where it was left, or to the message asked for.
const SEEN_SECS: f64 = 0.5;

/// And in how many frames: where a mention is drawn is only known after the frame, so one slow
/// frame must not make up the whole time.
const SEEN_FRAMES: u8 = 4;

/// How soon to look again while a mention is in view and unread, or has moved.
pub(crate) const LOOK_AGAIN: std::time::Duration = std::time::Duration::from_millis(100);

/// One message that mentions you or replies to you.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionItem {
    /// `Room::key`.
    pub room: String,
    /// Who you were in the room (`Room::me_full_id`): an identity can be replaced.
    pub me: i64,
    /// `Message::key`.
    pub message: String,
    /// The author's `Member::full_id`.
    pub author: i64,
    /// The author's name as shown when the message was recorded.
    pub author_name: String,
    /// In message time's minutes (`Message::time`), never later than when it was recorded: a
    /// sender's clock running ahead must not pin an item to the top.
    pub time: u32,
    /// The message as plain text on one line, bounded.
    pub snippet: String,
    /// A reply to you that does not also mention you.
    #[serde(default)]
    pub reply: bool,
    #[serde(default)]
    pub read: bool,
}

/// The rect (`[x, y, w, h]`) an element was last drawn at, written by Rune on every frame.
pub struct Drawn(pub Live<[f32; 4]>);

impl Default for Drawn {
    fn default() -> Self {
        Drawn(Live::new([0.0; 4]))
    }
}

impl Drawn {
    /// Whether half of this is inside `view`, or half of what `view` could show of it. Only the
    /// height counts: the history does not scroll sideways.
    fn is_in(&self, view: &Drawn) -> bool {
        let ([_, y, _, h], [_, top, _, height]) = (self.0.get(), view.0.get());
        let shown = (y + h).min(top + height) - y.max(top);
        shown > 0.0 && shown >= 0.5 * h.min(height)
    }
}

/// The log, and what of the open room is on screen.
#[derive(Default)]
pub struct InboxLog {
    /// Newest first.
    items: Vec<MentionItem>,
    /// Whether the items changed since they were last saved.
    dirty: bool,
    /// Rooms being left: nothing of theirs is recorded while the list still shows them.
    leaving: HashSet<String>,
    /// Where the last frame that drew the open room's history drew it, in window points.
    pub view: Drawn,
    /// The same for each mention drawn, by `Message::key`. A row a long history drops keeps its
    /// last value, so `rows` is checked too.
    rects: RefCell<HashMap<String, Drawn>>,
    /// The rows of a long room's history that are in view.
    rows: Option<std::ops::Range<usize>>,
    /// The unread mentions in view now, by `Message::key`.
    seen: HashMap<String, InView>,
}

/// For how long an unread mention has been in view.
#[derive(Clone, Copy)]
struct InView {
    since: f64,
    /// The time of the last frame that found it in view. A frame can look more than once.
    last: f64,
    frames: u8,
}

impl InView {
    /// In view at `now` too, after `before`.
    fn at(now: f64, before: Option<InView>) -> InView {
        match before {
            Some(b) if b.last < now => InView {
                last: now,
                frames: b.frames.saturating_add(1),
                ..b
            },
            Some(b) => b,
            None => InView {
                since: now,
                last: now,
                frames: 1,
            },
        }
    }

    fn long_enough(&self) -> bool {
        self.last - self.since >= SEEN_SECS && self.frames >= SEEN_FRAMES
    }
}

impl InboxLog {
    pub fn load(&mut self, items: Vec<MentionItem>) {
        self.items = items;
        self.dirty = false;
    }

    /// What to save, once, if it changed since the last call.
    pub fn take_dirty(&mut self) -> Option<&[MentionItem]> {
        std::mem::take(&mut self.dirty).then_some(self.items.as_slice())
    }

    /// Every item, newest first.
    pub fn items(&self) -> &[MentionItem] {
        &self.items
    }

    /// Mark the items `which` picks as read. Whether anything changed.
    pub fn mark_read(&mut self, which: impl Fn(&MentionItem) -> bool) -> bool {
        let mut changed = false;
        for item in &mut self.items {
            if !item.read && which(item) {
                item.read = true;
                changed = true;
            }
        }
        self.dirty |= changed;
        changed
    }

    /// The user is leaving `room`: forget what is kept of it.
    pub fn forget_room(&mut self, room: &str) {
        let before = self.items.len();
        self.items.retain(|i| i.room != room);
        self.dirty |= self.items.len() != before;
        self.leaving.insert(room.to_owned());
    }

    /// `rooms` is the whole list: a room being left that is not in it is gone, so if it is
    /// joined again it is recorded again.
    pub fn settle_leaving(&mut self, rooms: &[Room]) {
        self.leaving.retain(|k| rooms.iter().any(|r| &r.key == k));
    }

    /// Record the mentions and replies in `new`, the rooms about to replace `old`, and drop those
    /// whose author deleted them. `now` is in message time's minutes.
    pub fn scan(&mut self, old: &[Room], new: &[Room], now: u32) {
        // Only for messages that are gone: a drawn one keeps writing to the value it was given.
        if self.rects.borrow().len() > MAX_ITEMS {
            let held: HashSet<&str> = new
                .iter()
                .flat_map(|r| r.messages.iter().map(|m| m.key.as_str()))
                .collect();
            self.rects
                .get_mut()
                .retain(|k, _| held.contains(k.as_str()));
        }
        let mut items = self.items.clone();
        for room in new {
            if room.me_full_id == 0 || self.leaving.contains(&room.key) {
                continue;
            }
            items.retain(|i| {
                i.room != room.key
                    || (i.me == room.me_full_id && !room.deleted.contains(&i.message))
            });
            let prev = old.iter().find(|r| {
                r.key == room.key && r.me_full_id == room.me_full_id && !r.messages.is_empty()
            });
            // Messages up to the room's read position were read, here or on another device.
            let first_unread = room.read_to.as_ref().map_or(0, |r| r.shown);
            // Whether that position was set before the messages new in this update came: then it
            // says nothing about them, however early their senders' clocks put them.
            let position_is_older = prev.is_some_and(|prev| {
                room.read_to.as_ref().is_none_or(|r| {
                    prev.read_to.as_ref().is_some_and(|was| was.key == r.key)
                        || prev.message_by_key(&r.key).is_some()
                })
            });
            for (at, m) in room.messages.iter().enumerate() {
                if m.author == room.me || m.pending.is_some() {
                    continue;
                }
                let recorded = items
                    .iter_mut()
                    .find(|i| i.message == m.key && i.room == room.key);
                if let Some(item) = recorded {
                    if m.edited {
                        // Also when the edit took the mention out: the inbox shows what the
                        // message says now.
                        item.snippet = model::preview(&m.text, SNIPPET_CHARS);
                    }
                    continue;
                }
                if !room.is_for_me(m) {
                    continue;
                }
                // New since the last update, or an edit has just made it one for you. A message
                // that could not be read before (its `md` is empty) is judged by the position.
                let news = position_is_older
                    && prev.is_some_and(|prev| {
                        prev.message_by_key(&m.key)
                            .is_none_or(|was| !was.md.is_empty() && !prev.is_for_me(was))
                    });
                items.push(MentionItem {
                    room: room.key.clone(),
                    me: room.me_full_id,
                    message: m.key.clone(),
                    author: room.member(m.author).map_or(0, |a| a.full_id),
                    author_name: room.shown_name(m.author),
                    time: m.time.min(now),
                    snippet: model::preview(&m.text, SNIPPET_CHARS),
                    reply: !room.mentions_me(m),
                    read: !news && at < first_unread,
                });
            }
        }
        // A total order, so what is past the bound is the same on every scan.
        items.sort_by(|a, b| (b.time, &b.room, &b.message).cmp(&(a.time, &a.room, &a.message)));
        items.truncate(MAX_ITEMS);
        if items != self.items {
            self.items = items;
            self.dirty = true;
        }
    }

    /// Where the mention `message` is drawn, for the history to keep.
    pub fn rect_of(&self, message: &str) -> Live<[f32; 4]> {
        let mut rects = self.rects.borrow_mut();
        rects.entry(message.to_owned()).or_default().0.clone()
    }

    /// The rows of the open room's history now in view, by index.
    pub fn set_rows(&mut self, rows: std::ops::Range<usize>) {
        self.rows = Some(rows);
    }
}

impl Chat {
    /// The items the inbox lists: those of the rooms in the list, newest first.
    pub fn mentions(&self) -> impl Iterator<Item = (&MentionItem, &Room)> {
        self.inbox.items().iter().filter_map(|i| {
            let room = self.rooms().iter().find(|r| r.key == i.room)?;
            Some((i, room))
        })
    }

    /// The unread mentions and replies, less those in muted rooms, which count nowhere.
    pub fn unread_mentions(&self) -> usize {
        self.mentions()
            .filter(|(i, r)| !i.read && self.mode_of(&r.key) != NotificationMode::Muted)
            .count()
    }

    /// Mark read the mentions of the rooms in the list, those of muted rooms only if `muted`.
    pub(super) fn mark_mentions_read(&mut self, muted: bool) {
        let rooms: HashSet<String> = self
            .rooms()
            .iter()
            .filter(|r| muted || self.mode_of(&r.key) != NotificationMode::Muted)
            .map(|r| r.key.clone())
            .collect();
        self.inbox.mark_read(|i| rooms.contains(&i.room));
    }

    /// Mark read the mentions the person has had in view in the open room's history for a moment
    /// ([`SEEN_SECS`]). `in_front`: the window is in front and shows the rooms. Nothing is in
    /// view while something covers the history or it is about to be scrolled. Called at the start
    /// of every frame with its time in seconds. Returns whether that changed anything, and
    /// whether to look again soon.
    pub fn read_mentions_on_screen(&mut self, in_front: bool, now: f64) -> (bool, bool) {
        let covered = !in_front
            || self.room_covered()
            || self.modal_dialog_open()
            || self.invite_picker_open()
            || self.switcher.is_some()
            || (self.narrow && self.members_overlay)
            || self.reveal.is_some()
            || self.scroll_memory.has_pending_restore();
        let mut before = std::mem::take(&mut self.inbox.seen);
        let Some(room) = self.room().filter(|_| !covered) else {
            return (false, false);
        };
        let log = &self.inbox;
        let rects = log.rects.borrow();
        let seen: HashMap<String, InView> = log
            .items()
            .iter()
            .filter(|i| !i.read && i.room == room.key)
            .filter(|i| rects.get(&i.message).is_some_and(|r| r.is_in(&log.view)))
            .filter(|i| self.history_row_in(room, &i.message, log.rows.as_ref()))
            .map(|i| {
                let before = before.remove(&i.message);
                (i.message.clone(), InView::at(now, before))
            })
            .collect();
        drop(rects);
        let room = room.key.clone();
        let changed = self
            .inbox
            .mark_read(|i| i.room == room && seen.get(&i.message).is_some_and(InView::long_enough));
        let again = !changed && !seen.is_empty() || seen.len() > 1;
        self.inbox.seen = seen;
        (changed, again)
    }
}

#[cfg(test)]
#[path = "mentions_tests.rs"]
mod tests;
