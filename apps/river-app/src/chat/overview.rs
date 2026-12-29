//! The inbox, a page of two tabs in the conversation's place, opened from its entry above the
//! room list or with Ctrl+I (Cmd+I on a Mac).
//!
//! It covers the open room ([`Chat::room_covered`]), which is then not being read. Ctrl+I again,
//! or Escape, goes back to what it was opened over; choosing any room or thread leaves it. What
//! was opened from it has a button in its header that leads back to the same tab, scrolled as it
//! was, and so does the entry, or Ctrl+I, until something else is opened.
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
//! [`Chat`] holds whether the inbox is open and acts on a choice; [`page`] draws it.

use rune::{El, Tx, col, el, row};
use rune_kit::{Button, ButtonVariant, Kit, ScrollBar, ScrollBarStyle};

use super::conversation::COLUMN_MAX_W;
use super::mentions::MentionItem;
use super::model::{self, Message, Room};
use super::style::{self as st, Palette};
use super::view::{HEADER_H, hline, label};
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

/// The key of a tab's scroll view.
pub(super) fn scroll_key(tab: Tab) -> &'static str {
    match tab {
        Tab::Unread => "overview-rows",
        Tab::Mentions => "inbox-mentions",
    }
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

    /// Whether something is in front that the inbox must neither open nor close behind.
    fn overview_blocked(&self) -> bool {
        self.other_dialog_open() || self.invite_picker_open() || self.switcher.is_some()
    }

    /// Open the inbox, or close it when it is open ([`Chat::open_overview`]). False (and nothing
    /// happens) while a dialog is up.
    pub fn toggle_overview(&mut self) -> bool {
        if self.overview_blocked() {
            return false;
        }
        if self.overview {
            self.close_overview();
            return true;
        }
        self.open_overview()
    }

    /// The chord arrived at `now`: opens or closes the inbox, unless it is a held key repeating
    /// ([`super::switcher::CHORD_QUIET`]).
    pub fn overview_chord(&mut self, now: std::time::Instant) {
        if super::switcher::chord_gate(&mut self.inbox_chord_at, now) {
            self.toggle_overview();
            // Leaving the page forgot the time, which here would let a held key open it again.
            self.inbox_chord_at = Some(now);
        }
    }

    /// Open the inbox: as it was left when what is open was opened from it, else afresh, on the
    /// Mentions tab when only that has something new. False (and nothing happens) while a dialog
    /// is up or there are no rooms.
    pub fn open_overview(&mut self) -> bool {
        if self.overview {
            return true;
        }
        if self.overview_blocked() || self.rooms().is_empty() {
            return false;
        }
        let resume = std::mem::take(&mut self.inbox_return);
        self.remember_scroll();
        self.emoji_open = false;
        self.picker = None;
        self.members_overlay = false;
        // The searches close too: the composer gets back from the inbox what they would give it.
        let from_search = self.search.as_ref().is_some_and(|s| s.restore_composer);
        self.drop_search();
        let from_members = self.dismiss_member_search();
        self.overview_restore =
            std::mem::take(&mut self.composer.focused) || from_search || from_members;
        self.overview_under = self.set_dm_aside();
        if !resume {
            self.overview_expanded = None;
            self.overview_last = None;
            self.scroll_memory.inbox = Default::default();
            let nothing_unread = self.overview_rows().is_empty() && self.dm_unread_counted() == 0;
            self.overview_tab = if nothing_unread && self.unread_mentions() > 0 {
                Tab::Mentions
            } else {
                Tab::Unread
            };
        }
        self.overview = true;
        self.stage_inbox_restore();
        true
    }

    /// Show the tab `tab`, scrolled as it was left.
    fn show_inbox_tab(&mut self, tab: Tab) {
        if tab == self.overview_tab {
            return;
        }
        self.remember_inbox_scroll();
        self.overview_tab = tab;
        self.stage_inbox_restore();
    }

    /// Whether what is open was opened from the inbox.
    #[cfg(test)]
    pub fn leads_to_inbox(&self) -> bool {
        self.inbox_return
    }

    /// Back to the inbox from what was opened from it, which is done with: closing the inbox then
    /// shows the room. False when nothing was opened from it, or a dialog is up.
    pub(super) fn back_to_inbox(&mut self) -> bool {
        if !self.inbox_return || !self.open_overview() {
            return false;
        }
        self.drop_thread_under(None);
        true
    }

    /// What gets the keyboard when the chord opens the inbox: the mention last opened from it,
    /// else the first row. None when there is no row, or where that would scroll the list away
    /// from where it was left.
    pub(super) fn inbox_focus(&self) -> Option<String> {
        let empty = match self.overview_tab {
            Tab::Unread => self.overview_rows().is_empty() && self.unread_dms().is_empty(),
            Tab::Mentions => {
                let last = self.overview_last.as_ref();
                if let Some(last) = last
                    && self
                        .mentions()
                        .any(|(i, _)| mention_key(&i.room, &i.message) == *last)
                {
                    return Some(last.clone());
                }
                self.mentions().next().is_none()
            }
        };
        let at_top = self.scroll_memory.inbox[self.overview_tab as usize] <= 0.0;
        (at_top && !empty).then(|| "inbox-list".to_owned())
    }

    /// Give the keyboard a place once a key has opened or closed the inbox or a thread: what had
    /// it is no longer drawn, and rune would hand it to a neighbour, such as a sidebar button.
    pub(crate) fn settle_inbox_focus(&self, tx: &mut Tx) {
        if self.overview {
            match self.inbox_focus() {
                Some(row) => tx.focus(row, true),
                None => tx.blur(),
            }
            return;
        }
        let in_box = if self.dm.is_open() {
            self.dm.box_focused()
        } else {
            self.composer.focused
        };
        if !in_box {
            tx.blur();
        }
    }

    /// [`Chat::settle_inbox_focus`] for a button, which may have been clicked: the inbox's list
    /// then takes no focus, so the arrows scroll it.
    pub(super) fn settle_focus_after_press(&self, tx: &mut Tx) {
        if self.overview && !tx.focus_visible() {
            tx.blur();
        } else {
            self.settle_inbox_focus(tx);
        }
    }

    /// Stop showing the inbox, whatever the reason: the one place `overview` is cleared.
    pub(super) fn leave_overview(&mut self) {
        if !self.overview {
            return;
        }
        self.remember_inbox_scroll();
        self.overview = false;
        self.overview_restore = false;
        self.overview_under = None;
        self.inbox_chord_at = None;
        // The room's history is drawn afresh, back where it was left.
        self.stage_restore();
    }

    /// Close the inbox: back to the thread it was opened over, or to the room, whose composer
    /// gets the keyboard back if it had it.
    pub fn close_overview(&mut self) {
        if !self.overview {
            return;
        }
        let mut restore = self.overview_restore;
        let under = self.overview_under.take();
        self.leave_overview();
        if let Some(thread) = under {
            if self.bring_dm_back(&thread) {
                return;
            }
            restore |= thread.restore_composer;
        }
        // The room is in front again: what arrived in it meanwhile is being read now.
        if let Some(key) = self.room().map(|r| r.key.clone()) {
            self.mark_read(&key);
        }
        self.report_read();
        if restore
            && self.actionable().is_some()
            && !self.modal_dialog_open()
            && self.switcher.is_none()
        {
            self.focus_composer();
        }
    }

    /// Forget the thread the inbox was opened over (`only` that one, if given): closing the inbox
    /// then shows the room, whose composer gets the keyboard the thread would have given it.
    pub(super) fn drop_thread_under(&mut self, only: Option<(&str, &str)>) {
        let under = self
            .overview_under
            .take_if(|t| only.is_none_or(|only| t.key() == only));
        if let Some(thread) = under {
            self.overview_restore |= thread.restore_composer;
        }
    }

    /// A click on a row: open that room, and scroll to `reveal` in it. It leads back to the inbox.
    pub fn overview_open(&mut self, room: &str, reveal: Option<&str>) {
        let from_inbox = self.overview;
        if self.open_room_at(room, reveal) {
            self.inbox_return = from_inbox;
        }
    }

    /// Open the room keyed `room` and scroll to `reveal` in it. False when it is gone.
    pub(super) fn open_room_at(&mut self, room: &str, reveal: Option<&str>) -> bool {
        // Computed before opening: opening a room marks it read. A thread or the inbox over the
        // room means its history is not laid out.
        let already_open = self.visible_room().is_some_and(|r| r.key == room);
        if !self.open_room(room) {
            return false;
        }
        self.reveal = reveal.map(|m| Reveal {
            centre: false,
            room: room.to_owned(),
            message: m.to_owned(),
            wait: if already_open { 0 } else { 1 },
        });
        true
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
            self.overview_last = Some(mention_key(room, message));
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

/// The entry above the room list that opens the inbox, with the unread mentions and the total
/// unread beside it. Drawn as the selected room is while the inbox is open.
pub(super) fn entry(chat: &Chat, p: &Palette) -> El {
    let total = chat.unread_total() + chat.dm_unread_counted();
    let mentions = chat.unread_mentions();
    let said = match mentions {
        0 => "Inbox".to_owned(),
        1 => "Inbox, 1 unread mention".to_owned(),
        n => format!("Inbox, {n} unread mentions"),
    };
    let on = chat.overview;
    let color = if on { p.text } else { p.text_secondary };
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
        .focusable(true)
        .a11y_selected(on)
        .keeps_text_selection()
        .child(rune::icon(&icons::BELL, 16.0).color(color))
        .child(
            label("Inbox", if on { st::ROOM_STRONG } else { st::ROOM }, color)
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
    r = if on {
        r.fill(p.surface)
    } else {
        r.hover(p.row_hover)
    };
    // The keyboard stays on the entry only when it pressed it, as on a room's row.
    pressed(r, |s, tx| {
        s.dismiss_popup_menu(tx);
        s.chat.open_overview();
        if !tx.focus_visible() {
            tx.blur();
        }
    })
}

/// `e` does `act` when it is clicked, or pressed with Space or Enter.
pub(super) fn pressed(e: El, act: impl Fn(&mut RiverApp, &mut Tx) + Clone + 'static) -> El {
    let enter = act.clone();
    e.focusable(true)
        .on_press_tx(act)
        .on_key(move |s: &mut RiverApp, ev, tx| {
            let is = ev.key == rune::Key::Enter && ev.mods == rune::Mods::default();
            if is {
                enter(s, tx);
            }
            is
        })
}

/// In the header of what was opened from the inbox: back to it.
pub(super) fn back_button(key: &'static str, p: &Palette) -> El {
    let button = row()
        .key(key)
        .role("button")
        .label("Back to the inbox")
        .help(format!(
            "Back to the inbox ({})",
            super::shortcuts::shown("Mod+I", cfg!(target_os = "macos"))
        ))
        .h(32.0)
        .pl(6.0)
        .pr(10.0)
        .gap(4.0)
        .center_y()
        .radius(8.0)
        .cursor(rune::Cursor::Pointer)
        .hover(p.surface_hover)
        .child(rune::icon(&icons::CHEVRON_LEFT, 16.0).color(p.text_secondary))
        .child(label("Inbox", st::SMALL_STRONG, p.text_secondary));
    pressed(button, |s, tx| {
        s.chat.back_to_inbox();
        s.chat.settle_focus_after_press(tx);
    })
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
        .focusable(true)
        .hover(p.row_hover)
        .on_press_tx(move |s: &mut RiverApp, tx: &mut Tx| {
            s.chat.overview_open(&key, reveal.as_deref());
            s.chat.settle_inbox_focus(tx);
        })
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

fn mention_key(room: &str, message: &str) -> String {
    format!("inbox-mention-{room}-{message}")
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
        .key(mention_key(&i.room, &i.message))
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
        .focusable(true)
        .hover(p.row_hover)
        .on_press_tx(move |s: &mut RiverApp, tx: &mut Tx| {
            s.chat
                .open_mention(&room, &message, std::time::Instant::now());
            // Else the row unfolded or folded, and keeps the keyboard.
            if !s.chat.overview {
                s.chat.settle_inbox_focus(tx);
            }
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
        .a11y_selected(on)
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
    // As the inbox's entry: a click leaves the arrows to scroll the list.
    pressed(t, move |s, tx| {
        s.chat.show_inbox_tab(tab);
        if !tx.focus_visible() {
            tx.blur();
        }
    })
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

/// The inbox's page, in the conversation's place.
pub(super) fn page(chat: &Chat, p: &Palette, k: &Kit) -> El {
    let tab = chat.overview_tab;
    let rows = chat.overview_rows();
    // Drawn by the direct messages' own module: this one never reads a thread.
    let dms = chat.unread_dm_rows(p);
    let sum = UnreadSummary::of(&rows);
    let dm_count = chat.dm_unread_counted();
    let no_dms = dms.is_empty();
    let unread_mentions = chat.unread_mentions();
    let tabs = row()
        .key("inbox-tabs")
        .role("tablist")
        .label("Inbox")
        .focus_group()
        .gap(4.0)
        .child(tab_button(
            Tab::Unread,
            "Unread",
            sum.total + dm_count,
            tab,
            p,
        ))
        .child(tab_button(
            Tab::Mentions,
            "Mentions",
            unread_mentions,
            tab,
            p,
        ));
    // One Tab stop, as the room list: Up and Down move among the rows, Enter opens one.
    let mut list = col()
        .key("inbox-list")
        .role("list")
        .focus_group()
        .w_full()
        .gap(2.0);
    let (summary, mark, note) = match tab {
        Tab::Unread => {
            list = list.children(dms);
            for r in &rows {
                list = list.child(overview_row(r, p));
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
            let (mut any, mut any_unread) = (false, false);
            for (i, r) in chat.mentions() {
                any = true;
                any_unread |= !i.read;
                list = list.child(mention_row(chat, i, r, p));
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
    // The same width as the conversation's column, so a line stays short enough to read.
    let column = |e: El| e.w_full().max_w(COLUMN_MAX_W).self_center().px(12.0);
    let header = row()
        .key("inbox-header")
        .w_full()
        .min_h(HEADER_H)
        .px(20.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(label("Inbox", st::HEADER, p.text).key("inbox-title"))
                .child(
                    label(summary, st::SMALL, p.text_muted)
                        .key("overview-summary")
                        .truncate(),
                ),
        );
    let bar = column(row())
        .key("inbox-bar")
        .py(8.0)
        .gap(12.0)
        .center_y()
        .child(tabs)
        .child(rune::spacer())
        .child(mark);
    let key = scroll_key(tab);
    let content = column(col()).pt(4.0).pb(24.0).gap(16.0).child(list).child(
        label(note, st::SMALL, p.text_muted)
            .wrap()
            .w_full()
            .px(12.0)
            .key("overview-note"),
    );
    col()
        .key("inbox-page")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .child(header)
        .child(hline(p))
        .child(bar)
        .child(
            col()
                .key(key)
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .child(content)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .on_scroll_offset(chat.history_probe(key.to_owned()))
                .pr(ScrollBarStyle::from_kit(k).strip())
                .scroll_bar(k),
        )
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
