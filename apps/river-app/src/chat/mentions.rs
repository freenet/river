//! The Mentions & Replies log: the last [`MAX_ITEMS`] messages, across every room, that mention
//! you or reply to one of yours, and how far each room was read on this device.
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
//! **Read** means the message was on screen in a window in front, or you opened it from the inbox,
//! or marked it read. Opening its room is not enough: the mention may be further up. A message the
//! app meets for the first time counts as read when the room's read position is already past it.
//! Read items stay listed.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::Chat;
use super::model::{self, Room};
use crate::rooms::modes::NotificationMode;

/// The most items kept, over all rooms: the newest.
pub const MAX_ITEMS: usize = 200;

/// The most characters of a message kept.
const SNIPPET_CHARS: usize = 280;

/// How many frames drawn with the same rooms it takes to know what is on screen: one draws them
/// (scrolled to the end, when that is where the history was), and the next hears what it showed.
const SETTLE_FRAMES: u8 = 3;

/// One message that mentions you or replies to you.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionItem {
    /// `Room::key`.
    pub room: String,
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

/// How far a room was read: its newest message then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedMark {
    /// `Message::key`.
    pub message: String,
    /// Its time, never later than when it was read. Used once the room no longer holds it.
    pub time: u32,
}

impl SavedMark {
    /// The index of the first message of `room` after this mark. Without the marked message,
    /// that is the first one not older than it: the room drops its oldest messages first, so what
    /// is left with the very same time came after it.
    fn first_after(&self, room: &Room) -> usize {
        match room.messages.iter().position(|m| m.key == self.message) {
            Some(at) => at + 1,
            None => room
                .messages
                .iter()
                .position(|m| m.time >= self.time)
                .unwrap_or(room.messages.len()),
        }
    }

    /// How many messages from others `room` holds after this mark.
    pub fn unread(&self, room: &Room) -> usize {
        room.messages[self.first_after(room)..]
            .iter()
            .filter(|m| m.author != room.me && m.pending.is_none())
            .count()
    }
}

/// What is kept for one node (the rooms are the node's).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    /// Newest first.
    #[serde(default)]
    pub mentions: Vec<MentionItem>,
    /// By `Room::key`.
    #[serde(default)]
    pub read: BTreeMap<String, SavedMark>,
}

/// [`Saved`] in use, and whether it has changed since it was last saved.
#[derive(Default)]
pub struct InboxLog {
    saved: Saved,
    dirty: bool,
    /// Rooms being left: nothing of theirs is recorded while the list still shows them.
    leaving: HashSet<String>,
    /// The mentions of the open room (by `Message::key`) that its history last said it shows. A
    /// row the history drops from a long room says nothing, so `rows` is checked too.
    on_screen: HashSet<String>,
    /// The rows of a long room's history that are in view.
    rows: Option<std::ops::Range<usize>>,
    /// The version of the rooms the last frame in front was drawn with, and how many frames in a
    /// row had it; `None` while away. What is on screen is only known after [`SETTLE_FRAMES`].
    drawn: Option<(u64, u8)>,
}

impl InboxLog {
    pub fn load(&mut self, saved: Saved) {
        self.saved = saved;
        self.dirty = false;
    }

    /// What to save, once, if it changed since the last call.
    pub fn take_dirty(&mut self) -> Option<Saved> {
        std::mem::take(&mut self.dirty).then(|| self.saved.clone())
    }

    /// Every item, newest first.
    pub fn items(&self) -> &[MentionItem] {
        &self.saved.mentions
    }

    /// Where `room` was read up to on this device.
    pub fn read_mark(&self, room: &str) -> Option<&SavedMark> {
        self.saved.read.get(room)
    }

    /// Record that `room` was read up to its message `message`, of `time`.
    pub fn note_read(&mut self, room: &str, message: &str, time: u32) {
        if self.leaving.contains(room) {
            return;
        }
        let mark = SavedMark {
            message: message.to_owned(),
            time,
        };
        if self.saved.read.get(room) != Some(&mark) {
            self.saved.read.insert(room.to_owned(), mark);
            self.dirty = true;
        }
    }

    /// Mark the items `which` picks as read. Whether anything changed.
    pub fn mark_read(&mut self, which: impl Fn(&MentionItem) -> bool) -> bool {
        let mut changed = false;
        for item in &mut self.saved.mentions {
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
        let before = self.saved.mentions.len();
        self.saved.mentions.retain(|i| i.room != room);
        let mark = self.saved.read.remove(room);
        self.dirty |= mark.is_some() || self.saved.mentions.len() != before;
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
        let mut items = self.saved.mentions.clone();
        for room in new {
            if room.me_full_id == 0 || self.leaving.contains(&room.key) {
                continue;
            }
            if !room.deleted.is_empty() {
                items.retain(|i| i.room != room.key || !room.deleted.contains(&i.message));
            }
            let prev = old
                .iter()
                .find(|r| r.key == room.key && !r.messages.is_empty());
            // Messages up to here were read, on this device or (by the node's read position)
            // another one.
            let by_node = room
                .read_to
                .as_ref()
                .and_then(|k| room.messages.iter().position(|m| &m.key == k))
                .map_or(0, |at| at + 1);
            let here = self
                .saved
                .read
                .get(&room.key)
                .map_or(0, |mark| mark.first_after(room));
            let first_unread = by_node.max(here);
            // Whether that position was set before the messages new in this update came: then it
            // says nothing about them, however early their senders' clocks put them.
            let position_is_older = prev.is_some_and(|prev| {
                room.read_to
                    .as_ref()
                    .is_none_or(|k| prev.message_by_key(k).is_some())
            });
            for (at, m) in room.messages.iter().enumerate() {
                if m.author == room.me || m.pending.is_some() || !room.is_for_me(m) {
                    continue;
                }
                if let Some(item) = items
                    .iter_mut()
                    .find(|i| i.message == m.key && i.room == room.key)
                {
                    if m.edited {
                        item.snippet = model::preview(&m.text, SNIPPET_CHARS);
                    }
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
        if items != self.saved.mentions {
            self.saved.mentions = items;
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

    /// Mark read the mentions the open room's history shows, when the person can see them: the
    /// window is in front and nothing covers the history. Called once at the start of every
    /// frame, and only there: it goes by what the frame before drew. Returns whether that changed
    /// anything, and whether it needs another frame to know.
    pub fn read_mentions_on_screen(&mut self, in_front: bool) -> (bool, bool) {
        let frames = match self.inbox.drawn {
            Some((rev, n)) if rev == self.rooms_rev => n.saturating_add(1),
            _ => 0,
        };
        self.inbox.drawn = in_front.then_some((self.rooms_rev, frames));
        if !in_front
            || self.inbox.on_screen.is_empty()
            || self.dm.is_open()
            || self.modal_dialog_open()
            || self.switcher.is_some()
        {
            return (false, false);
        }
        if frames < SETTLE_FRAMES {
            return (false, true);
        }
        let Some(room) = self.room() else {
            return (false, false);
        };
        let shown: HashSet<&str> = self
            .inbox
            .items()
            .iter()
            .filter(|i| !i.read && i.room == room.key && self.inbox.on_screen.contains(&i.message))
            .filter(|i| self.history_row_in(room, &i.message, self.inbox.rows.as_ref()))
            .map(|i| i.message.as_str())
            .collect();
        if shown.is_empty() {
            return (false, false);
        }
        let shown: HashSet<String> = shown.into_iter().map(str::to_owned).collect();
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
