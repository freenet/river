//! The inbox, a dialog of two tabs, opened from the room list or with Ctrl+I (Cmd+I on a Mac).
//!
//! **Unread**: every direct-message thread and every room with unread messages, each row with how
//! many are unread, how many of them mention you or reply to one of yours, and the newest one. A
//! click opens that room at the first mention (or the first unread message). "Mark all read"
//! clears every row.
//!
//! **Mentions**: each message that mentions you or replies to you, read ones too, from the log in
//! [`super::mentions`]. A click goes to that message and leaves the others as they are; one its
//! room no longer holds is shown whole in the list instead.
//!
//! What the Unread tab counts follows [`Chat::unread_of`], so it, the dock and tray badge and the
//! tray menu always agree: a muted room counts for nothing and is left out, a room in
//! "Mentions & replies only" counts just those messages. The room list's and the quick
//! switcher's badges count every unread message instead ([`Chat::badge_of`],
//! freenet/river#1254).
//!
//! The selection is a pure function ([`rows`]) over plain rooms, tested without a window.
//! [`Chat`] holds whether the inbox is open and acts on a choice; [`overview_dialog`] draws
//! it.

use rune::{El, Tx, col, el, row};
use rune_kit::{Button, ButtonVariant, Kit, ScrollBar};

use super::dialog_kit::DialogSpec;
use super::mentions::MentionItem;
use super::model::{self, Message, Room};
use super::style::{self as st, Palette};
use super::view::label;
use super::{Chat, icons};
use crate::RiverApp;
use crate::rooms::modes::NotificationMode;

/// How many characters of the newest message a row shows before cutting it.
const PREVIEW_CHARS: usize = 110;

/// The inbox's tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Unread,
    Mentions,
}

/// Whether `ev` is the chord that opens the inbox: Ctrl+I, or Cmd+I on macOS.
pub fn is_chord(ev: &rune::KeyEvent) -> bool {
    ev.is_command('i') && !ev.mods.alt && !ev.mods.shift
}

/// One room in the overview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverviewRow {
    pub key: String,
    pub name: String,
    pub private: bool,
    /// How many messages count as unread in this room, by its notification mode.
    pub unread: usize,
    /// How many of those mention you or reply to one of yours.
    pub mentions: usize,
    /// "Name: text" of the newest message that counts (the newest mention if there is one).
    pub preview: String,
    /// The key of the message a click scrolls to: the first mention, else the first unread.
    pub reveal: Option<String>,
}

/// The unread messages of `room` the node reports, taken as the newest ones from others
/// (the node says how many are unread, not which), oldest first.
fn newest_unread(room: &Room) -> Vec<&Message> {
    let mut v: Vec<&Message> = room
        .messages
        .iter()
        .rev()
        .filter(|m| m.author != room.me && m.pending.is_none())
        .take(room.unread)
        .collect();
    v.reverse();
    v
}

/// The overview row for `room` in `mode`, or `None` when nothing in it counts (read, or muted).
/// The count is the one [`Chat::unread_of`] gives.
pub fn row_of(room: &Room, mode: NotificationMode) -> Option<OverviewRow> {
    if mode == NotificationMode::Muted || room.unread == 0 {
        return None;
    }
    let unread_msgs = newest_unread(room);
    let mention_msgs: Vec<&Message> = unread_msgs
        .iter()
        .copied()
        .filter(|m| room.is_for_me(m))
        .collect();
    let (count, shown): (usize, &[&Message]) = match mode {
        NotificationMode::All => (room.unread, &unread_msgs),
        _ => (mention_msgs.len(), &mention_msgs),
    };
    if count == 0 {
        return None;
    }
    let newest = mention_msgs.last().or(shown.last()).copied();
    let first = mention_msgs.first().or(shown.first()).copied();
    Some(OverviewRow {
        key: room.key.clone(),
        name: room.name.clone(),
        private: room.private,
        unread: count,
        mentions: mention_msgs.len(),
        preview: newest
            .map(|m| {
                model::preview(
                    &format!("{}: {}", room.shown_name(m.author), m.text),
                    PREVIEW_CHARS,
                )
            })
            .unwrap_or_default(),
        reveal: first.map(|m| m.key.clone()),
    })
}

/// The rows for `rooms`, each with its notification mode: rooms with mentions first, then more
/// unread first, then in the room list's order.
pub fn rows<'a>(rooms: impl IntoIterator<Item = (&'a Room, NotificationMode)>) -> Vec<OverviewRow> {
    let mut v: Vec<OverviewRow> = rooms
        .into_iter()
        .filter_map(|(r, mode)| row_of(r, mode))
        .collect();
    // Stable: equal rooms keep the room list's order.
    v.sort_by_key(|r| (r.mentions == 0, std::cmp::Reverse(r.unread)));
    v
}

/// The unread totals across all rooms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnreadSummary {
    /// Messages that count as unread, mentions included.
    pub total: usize,
    /// How many of them mention you or reply to one of yours.
    pub mentions: usize,
}

impl UnreadSummary {
    pub fn of(rows: &[OverviewRow]) -> Self {
        UnreadSummary {
            total: rows.iter().map(|r| r.unread).sum(),
            mentions: rows.iter().map(|r| r.mentions).sum(),
        }
    }
}

/// A message to scroll into view once its room is on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reveal {
    pub room: String,
    pub message: String,
    /// Frames to wait first: the room's history has to be laid out before it can be scrolled.
    wait: u8,
    /// Centre the message in the history (a jump from a quoted reply, as the web UI does)
    /// instead of only bringing it into view.
    centre: bool,
}

impl Reveal {
    /// A scroll to `message` in `room` that needs no wait: the room is already laid out.
    pub fn at_once(room: &str, message: &str) -> Self {
        Reveal {
            room: room.to_owned(),
            message: message.to_owned(),
            wait: 0,
            centre: false,
        }
    }

    /// [`Reveal::at_once`], centring the message in the history without a glide.
    pub fn centred(room: &str, message: &str) -> Self {
        Reveal {
            centre: true,
            ..Self::at_once(room, message)
        }
    }
}

impl Chat {
    /// The overview's rows now.
    pub fn overview_rows(&self) -> Vec<OverviewRow> {
        rows(self.rooms().iter().map(|r| (r, self.mode_of(&r.key))))
    }

    /// The unread totals across all rooms.
    pub fn unread_summary(&self) -> UnreadSummary {
        UnreadSummary::of(&self.overview_rows())
    }

    /// Open the inbox, or close it when it is open ([`Chat::open_overview`]).
    pub fn toggle_overview(&mut self) -> bool {
        if self.overview {
            self.close_overview();
            return true;
        }
        self.open_overview()
    }

    /// Open the inbox, on the Mentions tab when only that has something new. False (and nothing
    /// happens) while another dialog is up or there are no rooms. When it is open already nothing
    /// changes, so a held chord does not flicker it.
    pub fn open_overview(&mut self) -> bool {
        if self.overview {
            return true;
        }
        if self.other_dialog_open() || self.switcher.is_some() || self.rooms().is_empty() {
            return false;
        }
        self.emoji_open = false;
        self.picker = None;
        self.members_overlay = false;
        self.drop_search();
        self.overview_restore = std::mem::take(&mut self.composer.focused);
        self.overview_expanded = None;
        let nothing_unread = self.overview_rows().is_empty() && self.dm_unread_counted() == 0;
        self.overview_tab = if nothing_unread && self.unread_mentions() > 0 {
            Tab::Mentions
        } else {
            Tab::Unread
        };
        self.overview = true;
        true
    }

    /// Close the inbox, giving the keyboard back to the composer if it had it.
    pub fn close_overview(&mut self) {
        if std::mem::take(&mut self.overview) && std::mem::take(&mut self.overview_restore) {
            self.composer.focused = true;
        }
    }

    /// A click on a row: close the overview, open that room, and scroll to `reveal` in it.
    pub fn overview_open(&mut self, room: &str, reveal: Option<&str>) {
        self.overview = false;
        // Computed before opening: opening a room marks it read. A thread over the room means
        // its history is not laid out.
        let already_open = self.visible_room().is_some_and(|r| r.key == room);
        if !self.open_room(room) {
            return;
        }
        self.reveal = reveal.map(|m| Reveal {
            centre: false,
            room: room.to_owned(),
            message: m.to_owned(),
            wait: if already_open { 0 } else { 1 },
        });
    }

    /// A click on a mention, which is read now; the others stay as they are. Goes to the message,
    /// or, when its room no longer holds it, shows what was kept of it (a second click folds it).
    pub fn open_mention(&mut self, room: &str, message: &str, now: std::time::Instant) {
        self.inbox
            .mark_read(|i| i.room == room && i.message == message);
        let held = self
            .rooms()
            .iter()
            .any(|r| r.key == room && r.message_by_key(message).is_some());
        if held {
            self.overview_open(room, Some(message));
            if let Some(r) = &mut self.reveal {
                r.centre = true;
            }
            self.flash_message(room, message, now);
        } else {
            let this = Some((room.to_owned(), message.to_owned()));
            self.overview_expanded = if self.overview_expanded == this {
                None
            } else {
                this
            };
        }
    }

    /// Mark read the rooms the overview lists, as opening each of them would, and no others: a
    /// muted room, or unread messages a mentions-only room does not count, stay as they are.
    ///
    /// Each room marked is also reported to the node as read up to its newest message, as
    /// opening it would, so the web UI and other devices agree and a refresh does not bring the
    /// count back.
    pub fn mark_all_read(&mut self) {
        let keys: Vec<String> = self.overview_rows().into_iter().map(|r| r.key).collect();
        for key in keys {
            self.mark_read(&key);
            self.report_room_read(&key);
        }
    }

    /// Wait at least one frame before the pending reveal scrolls.
    pub(super) fn delay_reveal(&mut self) {
        if let Some(r) = &mut self.reveal {
            r.wait = r.wait.max(1);
        }
    }

    /// The message waiting to be scrolled to, if any.
    pub fn pending_reveal(&self) -> Option<&Reveal> {
        self.reveal.as_ref()
    }

    /// Scroll a pending [`Reveal`] into view once its room's history is laid out. Called every
    /// frame; true while it is still waiting, so the caller asks for another frame.
    pub fn apply_reveal(&mut self, tx: &mut Tx) -> bool {
        let restoring = self.apply_restore(tx);
        self.apply_staged_reveal(tx) || restoring
    }

    fn apply_staged_reveal(&mut self, tx: &mut Tx) -> bool {
        let Some(r) = &mut self.reveal else {
            return false;
        };
        if self.selected != r.room {
            self.reveal = None;
            return false;
        }
        if r.wait > 0 {
            r.wait -= 1;
            return true;
        }
        let Some(r) = self.reveal.take() else {
            return false;
        };
        let scope = format!("history-scroll-{}", r.room);
        let row = match self.history_group_for(&r.room, &r.message) {
            Some(first) => format!("group-{first}/row-{0}/msg-{0}", r.message),
            None => format!("msg-{}", r.message),
        };
        if r.centre {
            tx.scroll_center_in_instant(scope, row);
        } else {
            tx.scroll_into_view_in(scope, row);
        }
        false
    }
}

impl RiverApp {
    /// Mark the listed rooms, the counted direct messages and the counted mentions read, and
    /// reset the count of what the window missed while away in the open room. `missed.0` (which
    /// room that count is for) is kept on purpose: the next arrival in the same room keeps
    /// counting from zero, and one in another room replaces it.
    pub(crate) fn mark_everything_read(&mut self) {
        self.chat.mark_all_read();
        self.chat.mark_all_dms_seen();
        self.chat.mark_mentions_read(false);
        // The open room has nothing unread of its own (it is being read), but what the window
        // missed while away is on the badge: it is read now, here and on the node.
        if self.missed.1 > 0 {
            let room = self.missed.0.clone();
            self.chat.report_room_read(&room);
        }
        self.missed.1 = 0;
        // The tray does this to a hidden window, which draws no frame to save it from.
        self.save_inbox();
    }
}

/// The overview's count badge (the room list draws its own, [`super::view::unread_badge`]).
pub(super) fn count_badge(n: usize, key: &str, p: &Palette) -> El {
    el().key(key.to_owned())
        .h(18.0)
        .min_w(20.0)
        .px(6.0)
        .radius(9.0)
        .center()
        .fill(p.accent_soft)
        .child(label(n.to_string(), st::BADGE, p.accent))
}

/// A badge of `n` mentions, in the accent.
fn mentions_badge(n: usize, text: String, key: &'static str, p: &Palette) -> Option<El> {
    (n > 0).then(|| {
        el().key(key)
            .h(18.0)
            .px(6.0)
            .radius(9.0)
            .center()
            .fill(p.accent)
            .child(label(text, st::BADGE, p.bg))
    })
}

/// The room list's entry that opens the inbox, with the unread mentions and the total unread
/// beside it.
pub(super) fn entry(chat: &Chat, p: &Palette) -> El {
    let total = chat.unread_total() + chat.dm_unread_counted();
    let mentions = chat.unread_mentions();
    let said = match mentions {
        0 => "Inbox".to_owned(),
        1 => "Inbox, 1 unread mention".to_owned(),
        n => format!("Inbox, {n} unread mentions"),
    };
    let mut r = row()
        .key("overview-open")
        .role("button")
        .label(said)
        .w_full()
        .h(40.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .cursor(rune::Cursor::Pointer)
        .on_press(|s: &mut RiverApp| {
            s.chat.toggle_overview();
        })
        .hover(p.row_hover)
        .child(rune::icon(&icons::BELL, 16.0).color(p.text_secondary))
        .child(
            label("Inbox", st::ROOM, p.text_secondary)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if let Some(b) = mentions_badge(
        mentions,
        format!("@ {mentions}"),
        "overview-unread-mentions",
        p,
    ) {
        r = r.child(b);
    }
    if total > 0 {
        r = r.child(count_badge(total, "overview-total", p));
    }
    r
}

fn overview_row(r: &OverviewRow, p: &Palette) -> El {
    let key = r.key.clone();
    let reveal = r.reveal.clone();
    let mut name = row().gap(6.0).center_y().min_w(0.0).child(
        label(r.name.clone(), st::ROOM_STRONG, p.text)
            .truncate()
            .shrink(),
    );
    if r.private {
        name = name.child(
            rune::icon(&icons::LOCK, 13.0)
                .color(p.text_muted)
                .label("Private"),
        );
    }
    let mut line = row()
        .key(format!("overview-row-{}", r.key))
        .role("button")
        .label(format!("{}, {} unread", r.name, r.unread))
        .w_full()
        .h(54.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .cursor(rune::Cursor::Pointer)
        .hover(p.row_hover)
        .on_press(move |s: &mut RiverApp| s.chat.overview_open(&key, reveal.as_deref()))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(name)
                .child(label(r.preview.clone(), st::SMALL, p.text_muted).truncate()),
        );
    let mentions = if r.mentions == 1 {
        "@ mention".to_owned()
    } else {
        format!("@ {} mentions", r.mentions)
    };
    if let Some(b) = mentions_badge(r.mentions, mentions, "overview-mentions", p) {
        line = line.child(b);
    }
    line.child(count_badge(r.unread, "overview-count", p))
}

fn mention_row(chat: &Chat, i: &MentionItem, r: &Room, p: &Palette) -> El {
    let held = r.message_by_key(&i.message).is_some();
    let open = chat
        .overview_expanded
        .as_ref()
        .is_some_and(|(room, message)| *room == i.room && *message == i.message);
    let day = |minutes: u32| chat.day_zero + i64::from(minutes / model::MINUTES_PER_DAY);
    let when = format!(
        "{} {}",
        model::day_label(day(i.time), chat.day_zero + i64::from(chat.today)),
        model::clock(i.time)
    );
    let what = if i.reply {
        "replied to you"
    } else {
        "mentioned you"
    };
    let (room, message) = (i.room.clone(), i.message.clone());
    let snippet = label(
        i.snippet.clone(),
        st::BODY,
        if i.read { p.text_muted } else { p.text },
    )
    .key("inbox-snippet");
    let mut body = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(
            row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(
                    label(i.author_name.clone(), st::ROOM_STRONG, p.text)
                        .truncate()
                        .shrink(),
                )
                .child(
                    label(format!("{what} in {}", r.name), st::SMALL, p.text_muted)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(label(when, st::SMALL, p.text_muted)),
        )
        .child(if open {
            snippet.wrap().w_full()
        } else {
            snippet.truncate()
        });
    if !held {
        body = body.child(label(
            "No longer in the room. River kept this copy.",
            st::SMALL,
            p.text_muted,
        ));
    }
    row()
        .key(format!("inbox-mention-{}-{}", i.room, i.message))
        .role("button")
        .label(format!(
            "{}{} {what} in {}: {}",
            if i.read { "" } else { "Unread. " },
            i.author_name,
            r.name,
            i.snippet
        ))
        .w_full()
        .px(12.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .radius(8.0)
        .cursor(rune::Cursor::Pointer)
        .hover(p.row_hover)
        .on_press(move |s: &mut RiverApp| {
            s.chat
                .open_mention(&room, &message, std::time::Instant::now())
        })
        // The dot's place is kept on a read row, so the text lines up.
        .child({
            let dot = el().size(7.0, 7.0).radius(3.5).a11y_hidden();
            if i.read {
                dot
            } else {
                dot.key("inbox-unread-dot").fill(p.accent)
            }
        })
        .child(body)
}

fn tab_button(tab: Tab, title: &str, count: usize, current: Tab, p: &Palette) -> El {
    let on = tab == current;
    let mut t = row()
        .key(match tab {
            Tab::Unread => "inbox-tab-unread",
            Tab::Mentions => "inbox-tab-mentions",
        })
        .role("tab")
        .label(format!("{title}, {count} unread"))
        .h(32.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .hover(p.row_hover)
        .cursor(rune::Cursor::Pointer)
        .focus_selected(on)
        .on_press(move |s: &mut RiverApp| s.chat.overview_tab = tab)
        .child(label(
            title,
            if on { st::ROOM_STRONG } else { st::ROOM },
            if on { p.text } else { p.text_secondary },
        ));
    if on {
        t = t.fill(p.surface_hover);
    }
    if count > 0 {
        t = t.child(count_badge(count, "inbox-tab-count", p));
    }
    t
}

/// "5 unread in 2 rooms, 1 mention, 3 direct messages".
fn summary_text(sum: UnreadSummary, rooms: usize, dms: usize) -> String {
    let many = |n: usize, one: &str| match n {
        1 => format!("1 {one}"),
        n => format!("{n} {one}s"),
    };
    if rooms == 0 && dms == 0 {
        return "You are all caught up.".to_owned();
    }
    if rooms == 0 {
        return format!("{} unread", many(dms, "direct message"));
    }
    let mut text = format!("{} unread in {}", sum.total, many(rooms, "room"));
    if sum.mentions > 0 {
        text += &format!(", {}", many(sum.mentions, "mention"));
    }
    if dms > 0 {
        text += &format!(", {}", many(dms, "direct message"));
    }
    text
}

/// The inbox as a dialog, when open.
pub(super) fn overview_dialog(chat: &Chat, k: &Kit, layer: &mut Vec<El>) {
    if !chat.overview {
        return;
    }
    let p = st::palette();
    let tab = chat.overview_tab;
    let rows = chat.overview_rows();
    // Drawn by the direct messages' own module: this one never reads a thread.
    let dms = chat.unread_dm_rows(&p);
    let sum = UnreadSummary::of(&rows);
    let dm_count = chat.dm_unread_counted();
    let no_dms = dms.is_empty();
    let unread_mentions = chat.unread_mentions();
    let tabs = row()
        .key("inbox-tabs")
        .role("tablist")
        .label("Inbox")
        .gap(4.0)
        .child(tab_button(
            Tab::Unread,
            "Unread",
            sum.total + dm_count,
            tab,
            &p,
        ))
        .child(tab_button(
            Tab::Mentions,
            "Mentions",
            unread_mentions,
            tab,
            &p,
        ));
    let mut list = col().w_full().gap(2.0);
    let (summary, mark, note) = match tab {
        Tab::Unread => {
            list = list.key("overview-rows");
            list = list.children(dms);
            for r in &rows {
                list = list.child(overview_row(r, &p));
            }
            let mark = Button::new("Mark all read")
                .variant(ButtonVariant::Ghost)
                .disabled(rows.is_empty() && no_dms)
                .on_press(|s: &mut RiverApp| s.mark_everything_read())
                .build(k)
                .key("overview-mark-all");
            (
                summary_text(sum, rows.len(), dm_count),
                mark,
                "Muted rooms are left out. Rooms set to mentions and replies only count just those.",
            )
        }
        Tab::Mentions => {
            list = list.key("inbox-mentions");
            let (mut any, mut any_unread) = (false, false);
            for (i, r) in chat.mentions() {
                any = true;
                any_unread |= !i.read;
                list = list.child(mention_row(chat, i, r, &p));
            }
            let mark = Button::new("Mark all read")
                .variant(ButtonVariant::Ghost)
                .disabled(!any_unread)
                // Those it lists: during a reconnect some rooms can be missing.
                .on_press(|s: &mut RiverApp| s.chat.mark_mentions_read(true))
                .build(k)
                .key("inbox-mentions-mark-all");
            let summary = match (any, unread_mentions) {
                (false, _) => "No mentions or replies yet.".to_owned(),
                (true, 0) if any_unread => "Unread only in muted rooms.".to_owned(),
                (true, 0) => "No unread mentions.".to_owned(),
                (true, 1) => "1 unread mention or reply".to_owned(),
                (true, n) => format!("{n} unread mentions and replies"),
            };
            (
                summary,
                mark,
                "The newest messages that mention you or reply to you, kept on this computer. \
                 Muted rooms are listed but not counted.",
            )
        }
    };
    let header = row()
        .key("overview-header")
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            label(summary, st::BODY, p.text_secondary)
                .key("overview-summary")
                .grow(1.0)
                .min_w(0.0),
        )
        .child(mark);
    DialogSpec::new("overview", "Inbox", |s: &mut RiverApp| {
        s.chat.close_overview()
    })
    .body_key("overview-body")
    .width(560.0)
    .child(tabs)
    .child(header)
    .child(
        list.scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .scroll_bar(k),
    )
    .child(
        label(note, st::SMALL, p.text_muted)
            .wrap()
            .w_full()
            .key("overview-note"),
    )
    .build(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::example;
    use crate::chat::model::mention_scheme;

    fn room(key: &str, unread: usize) -> Room {
        let mut r = example::data()
            .rooms
            .into_iter()
            .find(|r| r.key == "town-square")
            .expect("example room");
        r.key = key.into();
        r.name = key.into();
        r.unread = unread;
        r
    }

    #[test]
    fn a_read_room_has_no_row() {
        assert!(row_of(&room("a", 0), NotificationMode::All).is_none());
    }

    #[test]
    fn a_muted_room_has_no_row_whatever_it_holds() {
        assert!(row_of(&room("a", 3), NotificationMode::Muted).is_none());
    }

    #[test]
    fn all_mode_counts_every_unread_and_shows_the_newest() {
        let r = room("a", 2);
        let row = row_of(&r, NotificationMode::All).expect("row");
        assert_eq!(row.unread, 2);
        let others: Vec<_> = r.messages.iter().filter(|m| m.author != r.me).collect();
        let newest = others.last().unwrap();
        assert!(row.preview.starts_with(r.nickname(newest.author)));
        assert_eq!(
            row.reveal.as_deref(),
            Some(others[others.len() - 2].key.as_str())
        );
    }

    #[test]
    fn a_mention_is_counted_flagged_and_what_a_click_scrolls_to() {
        let mut r = room("a", 3);
        let others: Vec<usize> = r
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| m.author != r.me)
            .map(|(i, _)| i)
            .collect();
        let at = others[others.len() - 2];
        r.messages[at].md = format!("hi [@me]({}:self)", mention_scheme());
        let row = row_of(&r, NotificationMode::All).expect("row");
        assert_eq!(row.unread, 3);
        assert_eq!(row.mentions, 1);
        assert_eq!(row.reveal.as_deref(), Some(r.messages[at].key.as_str()));
        assert!(row.preview.contains(&r.messages[at].text));
    }

    #[test]
    fn mentions_only_mode_counts_just_the_mentions() {
        let mut r = room("a", 3);
        assert!(row_of(&r, NotificationMode::MentionsAndReplies).is_none());
        let last = r
            .messages
            .iter()
            .rposition(|m| m.author != r.me)
            .expect("a message from another");
        r.messages[last].md = format!("hi [@me]({}:self)", mention_scheme());
        let row = row_of(&r, NotificationMode::MentionsAndReplies).expect("row");
        assert_eq!((row.unread, row.mentions), (1, 1));
    }

    #[test]
    fn rooms_with_mentions_come_first_then_more_unread() {
        let plain_big = room("big", 3);
        let plain_small = room("small", 1);
        let mut mention = room("mention", 1);
        let last = mention
            .messages
            .iter()
            .rposition(|m| m.author != mention.me)
            .unwrap();
        mention.messages[last].md = format!("x [@me]({}:self)", mention_scheme());
        let order: Vec<String> = rows([
            (&plain_small, NotificationMode::All),
            (&plain_big, NotificationMode::All),
            (&mention, NotificationMode::All),
        ])
        .into_iter()
        .map(|r| r.key)
        .collect();
        assert_eq!(order, ["mention", "big", "small"]);
    }

    #[test]
    fn equal_rooms_keep_the_room_lists_order() {
        let a = room("a", 1);
        let b = room("b", 1);
        let order: Vec<String> = rows([(&a, NotificationMode::All), (&b, NotificationMode::All)])
            .into_iter()
            .map(|r| r.key)
            .collect();
        assert_eq!(order, ["a", "b"]);
    }

    #[test]
    fn the_summary_agrees_with_the_room_lists_counts_in_every_mode() {
        for mode in NotificationMode::ALL {
            let mut chat = Chat::example();
            let keys: Vec<String> = chat.rooms().iter().map(|r| r.key.clone()).collect();
            chat.edit_rooms(|rooms| {
                for r in rooms {
                    r.unread = 2;
                    // The newest message from someone else mentions you, so the two modes
                    // count differently (2 in All, 1 in mentions only).
                    if let Some(m) = r.messages.iter_mut().rev().find(|m| m.author != r.me) {
                        m.md = format!("hi [@me]({}:self)", mention_scheme());
                    }
                }
            });
            for k in &keys {
                chat.set_mode(k, mode);
            }
            // The open room was marked read when it was selected; the rest keep their counts.
            let by_rows: Vec<(String, usize)> = chat
                .overview_rows()
                .into_iter()
                .map(|r| (r.key, r.unread))
                .collect();
            for r in chat.rooms() {
                let want = chat.unread_of(r);
                let got = by_rows
                    .iter()
                    .find(|(k, _)| k == &r.key)
                    .map_or(0, |(_, n)| *n);
                assert_eq!(got, want, "{} in {mode:?}", r.key);
            }
            assert_eq!(chat.unread_summary().total, chat.unread_total());
            // Not all zero, or the comparison above would prove nothing.
            if mode != NotificationMode::Muted {
                assert!(chat.unread_total() > 0, "{mode:?}");
            }
        }
    }
}
