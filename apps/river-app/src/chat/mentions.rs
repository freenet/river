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

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::Chat;
use super::model::{self, Room};
use crate::rooms::modes::NotificationMode;

/// The most items kept, over all rooms: the newest.
pub const MAX_ITEMS: usize = 200;

/// The most characters of a message kept.
const SNIPPET_CHARS: usize = 280;

/// How long, in seconds, a room's history must have been in view with nothing over it before what
/// it shows counts as seen: a room is drawn at its end before it is scrolled to where it was left,
/// or to the message asked for.
const STEADY_SECS: f64 = 0.5;

/// How long, and for how many looks (there can be two in a frame), the rooms must have been the
/// same: what a frame drew is only heard in the one after it, and new messages can push a mention
/// out of view.
const DRAWN_SECS: f64 = 0.1;
const DRAWN_LOOKS: u8 = 5;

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

/// Since when the open room's history has been in view as it is now.
struct Steady {
    room: String,
    since: f64,
    /// The version of the rooms, since when, and how many looks ago it changed.
    rev: u64,
    rev_since: f64,
    looks: u8,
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
    /// The mentions of the open room (by `Message::key`) that its history last said it shows. A
    /// row the history drops from a long room says nothing, so `rows` is checked too.
    on_screen: HashSet<String>,
    /// The rows of a long room's history that are in view.
    rows: Option<std::ops::Range<usize>>,
    /// `None` while the history is not in view.
    steady: Option<Steady>,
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

    /// The open room's history now shows the mention `message`, or no longer does.
    pub fn set_on_screen(&mut self, message: &str, on: bool) {
        if on {
            self.on_screen.insert(message.to_owned());
        } else {
            self.on_screen.remove(message);
        }
    }

    /// The rows of the open room's history now in view, by index.
    pub fn set_rows(&mut self, rows: std::ops::Range<usize>) {
        self.rows = Some(rows);
    }

    /// The open room's history left the screen.
    pub fn clear_on_screen(&mut self) {
        self.on_screen.clear();
        self.rows = None;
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

    /// Mark read every mention that counts as unread: not those in muted rooms.
    pub(super) fn mark_counted_mentions_read(&mut self) {
        let counted: HashSet<String> = self
            .rooms()
            .iter()
            .filter(|r| self.mode_of(&r.key) != NotificationMode::Muted)
            .map(|r| r.key.clone())
            .collect();
        self.inbox.mark_read(|i| counted.contains(&i.room));
    }

    /// Mark read the mentions the open room's history shows, when the person can see them: the
    /// window is in front, nothing covers the history, it is not about to be scrolled, and it has
    /// been so for a moment ([`STEADY_SECS`]). Called at the start of every frame with its time in
    /// seconds. Returns whether that changed anything, and whether to look again soon.
    pub fn read_mentions_on_screen(&mut self, in_front: bool, now: f64) -> (bool, bool) {
        if !in_front
            || self.dm.is_open()
            || self.modal_dialog_open()
            || self.switcher.is_some()
            || (self.narrow && self.members_overlay)
            || self.reveal.is_some()
            || self.scroll_memory.has_pending_restore()
        {
            self.inbox.steady = None;
            return (false, false);
        }
        let rev = self.rooms_rev;
        let steady = match self.inbox.steady.take() {
            Some(s) if s.room == self.selected && s.rev == rev => Steady {
                looks: s.looks.saturating_add(1),
                ..s
            },
            Some(s) if s.room == self.selected => Steady {
                rev,
                rev_since: now,
                looks: 0,
                ..s
            },
            _ => Steady {
                room: self.selected.clone(),
                since: now,
                rev,
                rev_since: now,
                looks: 0,
            },
        };
        let ready = now - steady.since >= STEADY_SECS
            && now - steady.rev_since >= DRAWN_SECS
            && steady.looks >= DRAWN_LOOKS;
        self.inbox.steady = Some(steady);
        if self.inbox.on_screen.is_empty() {
            return (false, false);
        }
        let Some(room) = self.room() else {
            return (false, false);
        };
        let shown: HashSet<String> = self
            .inbox
            .items()
            .iter()
            .filter(|i| !i.read && i.room == room.key && self.inbox.on_screen.contains(&i.message))
            .filter(|i| self.history_row_in(room, &i.message, self.inbox.rows.as_ref()))
            .map(|i| i.message.clone())
            .collect();
        if shown.is_empty() || !ready {
            return (false, !shown.is_empty());
        }
        let room = room.key.clone();
        let changed = self
            .inbox
            .mark_read(|i| i.room == room && shown.contains(&i.message));
        (changed, false)
    }
}

#[cfg(test)]
#[path = "mentions_tests.rs"]
mod tests;
