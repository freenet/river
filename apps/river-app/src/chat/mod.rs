//! The chat screen: rooms on the left, the open room's conversation in the middle, its members
//! on the right.
//!
//! The rooms come from a [`Source`]: the built-in example data ([`Source::Example`]), where
//! sending, replying, editing, deleting and reacting work in memory, or the user's real rooms
//! read from the node ([`Source::Node`], see `crate::rooms`), where each of those becomes a
//! [`Command`] for the background work, which sends it and shows it on its way. Selecting a
//! room and showing or hiding the members panel work either way. Creating a room, joining one
//! from an invite code and inviting someone are only for rooms from the node: each is a
//! [`Command`] too, and what became of it comes back as [`WorkView`]s and an invitation's link.

pub mod avatar_hue;
mod background;
mod conversation;
#[cfg(test)]
mod copy_tests;
mod details;
mod diagnostics;
mod dialog_kit;
pub mod discover;
#[cfg(test)]
mod discover_tests;
pub mod dm_archive;
pub mod dm_compose;
pub mod dm_invite;
pub mod dm_model;
pub mod dm_picker;
pub mod dm_purge;
pub mod dm_view;
pub mod dnd;
mod emoji;
pub mod example;
mod icons;
mod identity;
pub mod message_history;
#[cfg(test)]
mod message_history_tests;
/// What the identity dialogs say and hold, for tests that pin them to the web UI's.
pub mod identity_texts {
    pub use super::identity::{
        ALL_ROOMS_BACKUP, ALL_ROOMS_BACKUP_LINK, ALL_ROOMS_BACKUP_URL, EXPORT_INTRO,
        EXPORT_WARNING, IMPORT_INTRO, REPLACE_SESSIONS_WARNING, REPLACE_WARNING, Secret,
    };
}
#[cfg(test)]
mod dm_archive_tests;
#[cfg(test)]
mod dm_notify_tests;
#[cfg(test)]
mod dm_view_tests;
#[cfg(test)]
mod inbox_page_tests;
mod links;
pub(crate) mod markdown;
pub mod member_list;
mod member_modal;
mod mention;
pub mod mentions;
mod message_copy;
pub mod model;
pub(crate) mod name_tags;
pub(crate) mod newcomer_sponsor;
pub mod node_status;
pub(crate) mod node_ui;
mod notify_dialog;
pub mod overview;
mod quick_reply;
#[cfg(test)]
mod reply_jump_tests;
pub mod river_link;
mod scroll_memory;
#[cfg(test)]
mod scroll_memory_tests;
#[cfg(test)]
mod scroll_tests;
pub mod search;
pub mod settings;
#[cfg(test)]
mod settings_tests;
/// The web UI's share-link validator, compiled here unchanged so the two cannot disagree on
/// what a share link is (its tests, and the shared vector file, run here too).
#[path = "../../../../ui/src/util/share_link.rs"]
#[allow(dead_code)]
pub(crate) mod share_link;
pub mod shortcodes;
pub mod shortcuts;
pub(crate) mod style;
pub mod switcher;
#[cfg(test)]
mod tests;
mod update_view;
mod view;
pub(crate) mod visual_fold;
pub mod zoom;

/// See [`Chat::copy_slot`].
pub(super) type CopySlot = std::rc::Rc<std::cell::RefCell<Option<(String, String)>>>;

pub use background::{BackgroundHost, BackgroundUi, GraphicsChoice};

/// Wire the app-wide spellcheck flag and context-menu handlers onto a prose field (or its
/// wrapper) so only fields that check spelling offer Spellcheck in their context menu.
///
/// For `rune::text_input` elements this sets `.spellcheck(chat.spellcheck)` directly; `rune_kit`
/// `TextInput` / `TextArea` wrappers also need `.spellcheck(chat.spellcheck)` before `.build(k)`
/// so the inner input receives the flag.
pub(super) fn with_spellcheck_menu(el: rune::El, chat: &Chat) -> rune::El {
    el.spellcheck(chat.spellcheck)
        .on_spellcheck(chat.spellcheck, |s: &mut crate::RiverApp, on, _| {
            s.chat.set_spellcheck(on);
        })
        .on_spellcheck_languages(|s: &mut crate::RiverApp, tags, _| {
            s.chat.set_spellcheck_languages(tags);
        })
}

/// Serializes tests that change process-wide `rune::spell` language selection and resets it to
/// system defaults (`&[]`) when dropped.
#[cfg(test)]
pub(crate) struct SpellLangGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

#[cfg(test)]
impl SpellLangGuard {
    pub(crate) fn acquire() -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        Self(LOCK.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[cfg(test)]
impl Drop for SpellLangGuard {
    fn drop(&mut self) {
        rune::spell::set_languages(&[]);
    }
}
/// The link room details shares for a public room, for the join dialog's tests.
#[cfg(test)]
pub(crate) use details::public_room_link as details_public_room_link;
pub use diagnostics::{DiagnosticsUi, LogHost, LogState};
pub use dm_model::DmArrival;
/// The preference key of [`Chat::private_previews`], unchanged from before it had a switch.
pub const PREVIEWS_PREF: &str = "notification_previews";
/// The preference key of [`Chat::spellcheck`]: whether prose fields check spelling.
pub const SPELLCHECK_PREF: &str = "spellcheck";
/// The preference key of [`Chat::spellcheck_languages`]: chosen dictionary tags (empty = system).
pub const SPELLCHECK_LANGUAGES_PREF: &str = "spellcheck_languages";

pub use dnd::{DndUi, Schedule as DndSchedule, Settings as DndSettings};
pub use quick_reply::{MAX_REPLY_CHARS, ReplyRefusal};
use std::collections::{HashMap, HashSet};

use rune::TextEdit;

use crate::rooms::modes::NotificationMode;
use crate::rooms::work::{WorkState, WorkView};
use crate::rooms::{Action, Command};

pub use model::{Member, Message, Reaction, ReplyTo, Role, Room};
pub use view::{NARROW_WIDTH, view};

/// Where the chat screen's rooms come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Built-in example rooms. Nothing is read from or sent to Freenet.
    Example,
    /// The user's rooms, read from the local node. What the user does is sent to it.
    Node(LinkStatus),
}

/// What the composer is doing besides writing a new message.
#[derive(Clone, Debug, Default)]
pub enum Mode {
    #[default]
    Write,
    /// The next message replies to the message keyed so.
    Reply(String),
    /// The composer holds the text of your message keyed so; sending saves it. `draft` is what
    /// the composer held before, given back afterwards.
    Edit { key: String, draft: Box<TextEdit> },
    /// Asking whether to delete your message keyed so.
    Delete(String),
}

/// Where commands for the node go.
pub type Sink = Box<dyn Fn(Command)>;

/// Told the key of each room the window opens ([`Chat::set_view_hook`]).
pub type ViewHook = Box<dyn Fn(&str)>;

/// A dialog over the chat screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogKind {
    Create,
    Join,
    /// Import ID ([`identity`]).
    Import,
}

/// What the create and join dialogs hold.
pub struct Form {
    pub open: Option<DialogKind>,
    pub name: TextEdit,
    pub nickname: TextEdit,
    pub code: TextEdit,
    pub private: bool,
    /// "Anyone can join" is ticked in the create dialog (a public room only; ticking Private
    /// clears it), as in the web UI's create dialog. Off by default.
    pub anyone_can_join: bool,
    /// "List in Discover" is ticked in the create dialog (only while "Anyone can join" is
    /// ticked on a public room). Off by default.
    pub list_in_discover: bool,
    /// Create was pressed with "Anyone can join" ticked: the confirmation is showing. Nothing
    /// is created until it is confirmed.
    pub confirming_open: bool,
    /// What is pasted in the import dialog: an identity token, which is a private key.
    pub token: TextEdit,
    /// The import waiting for the user to confirm replacing an identity.
    pub replace: Option<identity::ReplaceConfirm>,
    /// Why what was entered can't be used, said in the dialog.
    pub error: Option<String>,
    /// What the join dialog makes of the code typed in it.
    pub join: JoinPreview,
    /// The nickname the join dialog filled in from the invitation, to tell it from one typed.
    pub generated_nickname: String,
    /// A hash of the code last decoded, so an edit that leaves it as it was (the cursor moving,
    /// a key that changed nothing) is not decoded again. Not the code, which is a credential.
    /// It only saves work and is not security-relevant: a collision would skip one re-decode of
    /// an edited code, and joining decodes the text again anyway.
    pub decoded_hash: Option<u64>,
    /// The room key of the invitation last decoded, so the preview can follow the room list.
    pub decoded_room: Option<String>,
    /// The join dialog was opened from a Discover card, with this link (that room's) filled in.
    /// The note it brings is shown only while the field still holds it.
    pub from_discover: Option<String>,
    /// In-app resolution state for a pasted 16-byte short room handle (`?room=<handle>`).
    pub short_resolve: Option<(crate::short_handle::ShortHandle, ShortLinkState)>,
    /// The join dialog asks only for another nickname, for this join ([`WorkView::id`]): the
    /// room was read, and a member of it uses the one given ([`WorkState::NameTaken`]).
    pub rejoin: Option<u64>,
}

/// In-app lookup status for a 16-byte short room handle in the join dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortLinkState {
    Resolving,
    Resolved(ed25519_dalek::VerifyingKey),
    Failed(String),
}

/// What the join dialog makes of the invite code or link typed in it. It holds nothing from the
/// invitation but the room's address (which is public), never the key or secrets it carries.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum JoinPreview {
    /// Nothing typed yet.
    #[default]
    Empty,
    /// What was typed can't be used, and why.
    Refused(String),
    /// An invitation to a room this window does not show.
    New {
        /// The room owner's key, as rooms are keyed.
        room: String,
    },
    /// An invitation to a room the user is a current member of.
    Member {
        /// The room's key.
        room: String,
        /// Its name.
        name: String,
    },
    /// A link to a room (`?room=<key>` or `?room=<handle>`), not an invitation. A room not in
    /// the list is joined from it ([`Chat::submit_join`]); a short handle is resolved in-app
    /// first.
    RoomLink {
        /// The `room=` value: the owner's key, or a short handle.
        target: String,
        /// The room's name, when it is already in the list (then the dialog opens it).
        name: Option<String>,
    },
    /// An invitation to a room that is in the list but the user is not a current member of
    /// (removed, banned, or their key not known here). This invitation is not used for it.
    Have {
        /// The room's key.
        room: String,
        /// Its name.
        name: String,
    },
}

impl Default for Form {
    fn default() -> Self {
        Form {
            open: None,
            name: TextEdit::new(""),
            nickname: TextEdit::new(""),
            code: TextEdit::new(""),
            private: false,
            anyone_can_join: false,
            list_in_discover: false,
            confirming_open: false,
            token: TextEdit::new(""),
            replace: None,
            error: None,
            join: JoinPreview::Empty,
            generated_nickname: String::new(),
            decoded_hash: None,
            decoded_room: None,
            from_discover: None,
            short_resolve: None,
            rejoin: None,
        }
    }
}

/// Where the invitation asked for in a room stands. Its `Debug` hides the link, which is a
/// credential.
#[derive(Clone, PartialEq, Eq)]
pub enum InviteState {
    Making,
    /// Made, and its link copied.
    Copied(String),
    Failed(String),
}

impl std::fmt::Debug for InviteState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InviteState::Making => f.write_str("Making"),
            InviteState::Copied(_) => f.write_str("Copied(<hidden>)"),
            InviteState::Failed(why) => f.debug_tuple("Failed").field(why).finish(),
        }
    }
}

/// The connection to the node behind [`Source::Node`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    /// The stored rooms are shown; the network's latest is still being fetched.
    Loading,
    /// Subscribed: new messages arrive as they are sent.
    Live,
    /// The connection was lost. The rooms shown are as last seen; River is reconnecting.
    Reconnecting,
}

/// Where the user had read a room up to, kept for rooms read from the node (which this app
/// does not write back): the time of the newest message then, and how many messages had that
/// exact time, so messages arriving later in the same minute still count as unread.
///
/// Never the time of a message dated ahead of the clock, which would hide everything arriving
/// until then: those are read one by one ([`Room::seen_ahead`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReadMark {
    time: u32,
    at_time: usize,
}

impl ReadMark {
    /// The mark of `room` read to its end. None for a room with no messages.
    fn of(room: &Room) -> Option<ReadMark> {
        room.last_message()?;
        let time = room
            .messages
            .iter()
            .rev()
            .find(|m| !room.ahead.contains(&m.key))
            // Every message is dated ahead: whatever else arrives is unread.
            .map_or(0, |m| m.time);
        // One dated ahead can share the minute (the tolerance ends inside it): it is read by
        // itself, and counted here it would stand for an arrival that sorts before it.
        let at_time = room
            .messages
            .iter()
            .filter(|m| m.time == time && !room.ahead.contains(&m.key))
            .count();
        Some(ReadMark { time, at_time })
    }

    /// Messages from others after this mark.
    fn unread(self, room: &Room) -> usize {
        let mut same = 0;
        let mut count = 0;
        for m in &room.messages {
            let after = if m.time == self.time {
                same += 1;
                same > self.at_time
            } else {
                m.time > self.time
            };
            if after && m.author != room.me && !room.seen_ahead.contains(&m.key) {
                count += 1;
            }
        }
        count
    }
}

type ImitationCacheEntry = (String, u64, u64, std::rc::Rc<member_modal::Imitations>);

/// A room's unread badge ([`Chat::badge_of`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoomBadge {
    /// Unread messages from others; 0 for a muted room.
    pub count: usize,
    /// Whether any of them is one the room's mode notifies for: the badge is drawn in the
    /// accent, else quiet.
    pub alerts: bool,
}

pub struct Chat {
    pub source: Source,
    /// The node River uses, and the form that picks another.
    pub node: node_ui::NodeUi,
    /// The rooms, in the room list's order. Private so every change goes through
    /// [`Chat::set_rooms`], which keeps a room open whenever there is one.
    rooms: Vec<Room>,
    /// Monotonic revision bumped whenever `rooms` or any room inside it is mutated, so
    /// per-frame UI caches (history plan, member rows, imitations) validate in O(1).
    pub(super) rooms_rev: u64,
    /// The key of the open room. Rooms are looked up by key, so adding or removing other rooms
    /// never opens a different one.
    selected: String,
    /// The room that was open when the list last went empty, to reopen when it comes back.
    last_open: String,
    /// Set while a room snapshot settles which room is open: nothing is reported read until the
    /// room finally shown is known, so a room opened only on the way to it keeps its marker.
    reads_held: bool,
    /// What is typed in the open room's composer.
    pub composer: TextEdit,
    /// Unsent text in the other rooms' composers, by room key, so switching rooms never carries
    /// text from one room to another.
    drafts: HashMap<String, TextEdit>,
    /// Whether a wide window shows the members panel beside the conversation.
    pub members_open: bool,
    /// Whether a narrow window shows the members panel over the conversation. Separate from
    /// `members_open`, so a narrow window opens on the conversation however the wide one was left.
    pub members_overlay: bool,
    /// The link a right-click landed on, and where: the link menu (Open, Copy link) is open
    /// there. Cleared when the menu closes.
    pub link_menu: Option<(String, rune::PointerPress)>,
    /// The room a right-click on the room list landed on, and where: its menu (Move up, Move
    /// down) is open there. Cleared when the menu closes.
    pub room_menu: Option<(String, rune::PointerPress)>,
    /// Whether the window is known to be in front: what the user is reading. False until the
    /// shell reports a focus event, so a window that was never shown (started at login, in the
    /// tray) does not mark what arrives as read.
    window_front: bool,
    /// The newest message (`Message::key`) reported read for each room, so each is reported once.
    read_sent: HashMap<String, String>,
    /// Read positions reported with no sink to take them (tests): kept apart from `outgoing`,
    /// which holds what the user asked for.
    pub reported: Vec<Command>,
    /// The header shows the open room's whole description, not one line of it.
    pub description_open: bool,
    /// The full height the header's description was last laid out at, and the room (by key)
    /// it is of. Reported by the header, which hides what does not fit.
    description_h: (String, f32),
    /// The composer's emoji picker is open, and on which category.
    pub emoji_open: bool,
    pub emoji_category: usize,
    /// The highlighted row of the @mention popup, and the query it was moved under (a new query
    /// starts again at the top).
    mention_sel: (String, usize),
    /// The `@` (and what was typed after it) an Escape closed the popup at, closed until that word is gone.
    mention_off: Option<(usize, String)>,
    /// Whether the open room's history shows its newest message (the Latest button hides
    /// then). Reported by the history's scroll area.
    pub at_bottom: bool,
    /// Where the open history (the room's, or the direct-message thread's) is scrolled to.
    /// Written by the history's scroll area, read by the arrow keys (`history_arrow`).
    pub history_pos: std::rc::Rc<std::cell::RefCell<HistoryPos>>,
    /// The "N people joined" lines (by `Join::key`) opened to show who, as the web UI's
    /// `details` does. Not kept across runs.
    pub joins_open: std::collections::HashSet<String>,
    /// The member (by `Member::uid`) whose info dialog is open, in the open room.
    pub member_modal: Option<String>,
    /// The open dialog's member by full River id, when it was opened from somewhere that knows
    /// the member (a row, an author, an inviter). `member_modal` (the `uid` label) is kept for the
    /// moderation paths that look a member up by label; where two members share a label this
    /// says which of them the dialog shows.
    pub member_modal_full: Option<i64>,
    /// In the open member dialog: the deputy change being confirmed, by member (`Member::uid`)
    /// and whether it makes them a deputy (`true`) or ends that.
    pub deputy_confirm: Option<(String, bool)>,
    /// In the open member dialog: the member (`Member::uid`) whose ban is being confirmed.
    pub ban_confirm: Option<String>,
    /// What the open ban confirmation last showed about the room's other bans, and whether it
    /// has changed since the person last saw it (the next Confirm then only shows the new text).
    pub ban_seen: Option<model::BanPreview>,
    pub ban_changed: Option<std::time::Instant>,
    /// The room the open ban confirmation asked its question of.
    ban_room: Option<String>,
    /// What is typed in the nickname field of your own member info dialog.
    pub nickname: TextEdit,
    /// Why the nickname typed was refused when Save was pressed with nothing in it.
    pub nickname_error: Option<String>,
    /// The room details dialog, when open (in the open room).
    pub details: Option<details::DetailsForm>,
    /// Today's day number in message time (whose day 0 is `day_zero`).
    pub today: u32,
    /// The date of message time's day 0, in days since 1970-01-01, for the day headings.
    pub day_zero: i64,
    /// The time a message sent now is stamped with, in message time's minutes.
    /// Example data uses a fixed time; rooms read from the node use the clock
    /// ([`Chat::show_node_rooms`]).
    pub now: u32,
    /// Where each room was read up to on this device, by room key (rooms from the node only).
    read: HashMap<String, ReadMark>,
    /// [`Room::seen_ahead`] by room key, kept across the node's updates of the rooms.
    seen_ahead: HashMap<String, std::collections::BTreeSet<String>>,
    /// Whether rooms from the node have been shown yet, so the room the web UI had open opens
    /// only the first time.
    node_rooms_shown: bool,
    /// The node's list of rooms arrived, even an empty one.
    list_arrived: bool,
    /// What the rooms from the node are missing, for the room list and the empty screen.
    pub issues: crate::rooms::Issues,
    /// Replying, editing or deleting in the open room.
    pub mode: Mode,
    /// The message (by key) whose reaction picker is open.
    pub picker: Option<String>,
    /// Commands for the node, when there is no sink (tests); with one they go straight to it.
    pub outgoing: Vec<Command>,
    sink: Option<Sink>,
    /// Told each room opened, so the background work knows which room to keep fresh.
    view_hook: Option<ViewHook>,
    /// The create or join dialog.
    pub form: Form,
    /// Rooms being created or joined, and those that failed.
    pub work: Vec<WorkView>,
    /// Finished creates and joins already handled, so each opens its room once.
    opened: HashSet<u64>,
    /// A room just created or joined, to open as soon as it is in the list.
    open_when_shown: Option<String>,
    /// The invitation asked for, by the room it was asked for in.
    pub invite: Option<(String, InviteState)>,
    /// The "Back up identity" dialog, when open ([`identity`]).
    pub export: Option<identity::ExportDialog>,
    /// "Background and startup", when the shell offers it ([`background`]).
    pub background: Option<background::BackgroundUi>,
    /// "Diagnostics", when the shell keeps a log file ([`diagnostics`]).
    pub diagnostics: Option<diagnostics::DiagnosticsUi>,
    /// "Node status" ([`node_status`]).
    pub status: node_status::NodeStatusUi,
    /// Do not disturb: this device's switch and schedule ([`dnd`]).
    pub dnd: dnd::DndUi,
    /// Whether a private room's and a direct message's notification may show the sender and
    /// text: the `notification_previews` preference, off unless set in Settings > Notifications.
    pub private_previews: bool,
    /// Set when [`Chat::private_previews`] changed and has not been saved.
    previews_dirty: bool,
    /// Whether the last status was not live, so the next live update is catch-up rather than
    /// news (see [`Chat::show_node_rooms`]).
    catching_up: bool,
    /// Whether the last rooms shown were live and not a catch-up: the whole list, not a partial
    /// one while reconnecting.
    full_list: bool,
    /// Each room's notification mode by room key, shared with the web UI; a room not named is
    /// [`NotificationMode::default`] (`MentionsAndReplies`).
    modes: HashMap<String, NotificationMode>,
    /// Modes picked here that the node's updates have not echoed yet, so an update sent before
    /// the pick was taken does not put the old mode back on screen.
    picked: HashMap<String, NotificationMode>,
    /// The room whose notification dialog is open.
    notify_dialog: Option<String>,
    /// River's own updates and the settings dialog.
    pub update: crate::update::UpdateUi,
    /// The settings dialog: whether it is open and which section it shows.
    pub settings: settings::SettingsUi,
    /// The quick switcher (Ctrl+K), when open ([`switcher`]).
    pub switcher: Option<switcher::Switcher>,
    /// The message search panel (Ctrl+F), when open ([`search`]).
    pub search: Option<search::Search>,
    /// The members panel's search box ([`member_list`]); closed and cleared when the room changes.
    pub member_search: member_list::MemberSearch,
    /// Who imitates whom in the open room, with what it was computed for ([`Chat::imitations`]).
    imitation_cache: std::cell::RefCell<Option<ImitationCacheEntry>>,
    /// Cached virtual-row plan for the open room's conversation history.
    history_cache: std::cell::RefCell<Option<std::rc::Rc<conversation::HistoryPlan>>>,
    /// The transcript of the history's current selection, when it spans messages
    /// (`conversation::note_history_selection`): the drawn text it was made for, and the copy.
    copy_slot: CopySlot,
    /// Whether the window was last laid out narrow (set by the screen's layout hook), which
    /// decides which members flag shows the panel.
    pub(crate) narrow: bool,
    /// A message marked for a moment after a jump from the search panel.
    flash: Option<search::Flash>,
    /// A drag that began on a reply's strip travelled past a click.
    reply_dragged: bool,
    /// Whether the inbox page is open, in the conversation's place ([`overview`]).
    pub overview: bool,
    /// The inbox's tab.
    pub overview_tab: overview::Tab,
    /// The mention shown whole in the inbox (room and message key), since its room no longer
    /// holds it.
    overview_expanded: Option<(String, String)>,
    /// The composer had the keyboard when the inbox opened: closing it gives it back.
    overview_restore: bool,
    /// The direct-message thread the inbox was opened over: closing it goes back there.
    overview_under: Option<dm_view::Aside>,
    /// The mention last opened from the inbox, by its row's key: the keyboard goes back to it.
    overview_last: Option<String>,
    /// What is open was opened from the inbox, so its header leads back there and the inbox
    /// comes back as it was left.
    inbox_return: bool,
    /// When the inbox's chord last arrived, for [`switcher::chord_gate`].
    inbox_chord_at: Option<std::time::Instant>,
    /// The Mentions & Replies log, kept across restarts ([`mentions`]).
    pub inbox: mentions::InboxLog,
    /// A message to scroll to once the room it is in is on screen.
    reveal: Option<overview::Reveal>,
    /// Each room's scroll offset when it was left away from its end, and the one being restored.
    scroll_memory: scroll_memory::ScrollMemory,
    /// Why a reply typed into a notification was not sent, shown above the composer.
    reply_notices: std::collections::BTreeMap<String, String>,
    /// Rooms just joined whose name has not been checked against the other members' yet
    /// ([`name_tags`]), by room key.
    join_name_pending: HashSet<String>,
    /// Rooms where the name joined with is in use and the notice about it has not been
    /// dismissed, by room key ([`name_tags`]).
    join_name_notices: std::collections::BTreeSet<String>,
    /// When the switcher's chord last arrived, for [`switcher::chord_gate`].
    chord_at: Option<std::time::Instant>,
    /// `:shortcode:` autocomplete in the composer ([`shortcodes`]).
    shortcode: shortcodes::State,
    /// The window's zoom level, kept per device ([`zoom`]).
    pub zoom: zoom::Zoom,
    /// Light, dark or the system's appearance, kept per device ([`style::Mode`]).
    theme: style::Mode,
    theme_dirty: bool,
    /// Whether prose inputs check spelling (`SPELLCHECK_PREF`, on by default).
    pub spellcheck: bool,
    spellcheck_dirty: bool,
    /// Chosen dictionary tags (`SPELLCHECK_LANGUAGES_PREF`, empty = follow system languages).
    pub spellcheck_languages: Vec<String>,
    spellcheck_languages_dirty: bool,
    /// Whether the keyboard shortcuts page is open ([`shortcuts`]).
    pub shortcuts_open: bool,
    /// Direct messages: the rail's threads, the open thread and what has been read
    /// ([`dm_view`]).
    pub dm: dm_view::DmUi,
    /// The Discover rooms dialog ([`discover`]).
    pub discover: discover::DiscoverUi,
    /// The Message history dialog ([`message_history`]).
    pub history: message_history::HistoryUi,
    /// A modal notice shown when a River link in chat cannot be opened directly (`(title, body)`).
    pub link_notice: Option<(&'static str, String)>,
    /// What this device's avatar colours are made from ([`avatar_hue`]).
    pub avatar_seed: avatar_hue::AvatarSeed,
}

/// Snapshot of which chat dialog, overlay, sub-view, or composer mode is active for stale pop-up
/// menu detection.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PopupChatContext {
    form: Option<DialogKind>,
    overlays: u64,
    mode: std::mem::Discriminant<Mode>,
    mode_key: Option<String>,
    member_modal: Option<(String, Option<i64>)>,
    settings_section: settings::Section,
    export_state: Option<(String, std::mem::Discriminant<identity::ExportState>)>,
    zoom_percent: u16,
    zoom_drawn: u16,
}

/// Where the open history is scrolled to: which scroll view reported it, its offset from the top
/// in points, and the offset the arrow keys asked for that the view has not reported yet.
#[derive(Default)]
pub struct HistoryPos {
    key: String,
    offset: f32,
    /// The furthest offset the view reports it can scroll to.
    max: f32,
    /// How many reports the history has made, so a wait can tell a new one from an old one.
    reports: u64,
    pending: Option<f32>,
}

impl HistoryPos {
    #[cfg(test)]
    pub(super) fn key_for_test(&self) -> &str {
        &self.key
    }

    #[cfg(test)]
    pub(super) fn offset_for_test(&self) -> f32 {
        self.offset
    }

    /// The offset `step` points on from where the last arrow key went, or from the reported
    /// offset when none is waiting: held-key repeats arrive before the frame that reports the
    /// new offset, and they add up.
    pub(super) fn next_target(&mut self, step: f32) -> f32 {
        // Clamped to the ends, as the view clamps it: a press past an end must not leave a target
        // the next press in the other direction has to work back from.
        let target = (self.pending.unwrap_or(self.offset) + step).clamp(0.0, self.max.max(0.0));
        self.pending = Some(target);
        target
    }
}

impl Chat {
    /// The appearance setting.
    pub fn theme(&self) -> style::Mode {
        self.theme
    }

    /// Take the stored appearance. Not marked to save.
    pub fn load_theme(&mut self, stored: &str) {
        self.theme = style::Mode::from_name(stored);
    }

    /// Choose the appearance, saved like the zoom.
    pub fn set_theme(&mut self, theme: style::Mode) {
        if theme != self.theme {
            self.theme = theme;
            self.theme_dirty = true;
        }
    }

    /// Take what belongs to this device and not to the node from `old`, the chat being replaced
    /// for another node: its settings (appearance, size, do not disturb, avatar colours, ...),
    /// what the shell offers, and River's own updates. A change `old` had not saved yet is still
    /// saved.
    pub fn keep_device_settings(&mut self, old: &mut Chat) {
        std::mem::swap(&mut self.theme, &mut old.theme);
        std::mem::swap(&mut self.theme_dirty, &mut old.theme_dirty);
        std::mem::swap(&mut self.zoom, &mut old.zoom);
        std::mem::swap(&mut self.dnd, &mut old.dnd);
        std::mem::swap(&mut self.private_previews, &mut old.private_previews);
        std::mem::swap(&mut self.previews_dirty, &mut old.previews_dirty);
        std::mem::swap(&mut self.spellcheck, &mut old.spellcheck);
        std::mem::swap(&mut self.spellcheck_dirty, &mut old.spellcheck_dirty);
        std::mem::swap(
            &mut self.spellcheck_languages,
            &mut old.spellcheck_languages,
        );
        std::mem::swap(
            &mut self.spellcheck_languages_dirty,
            &mut old.spellcheck_languages_dirty,
        );
        std::mem::swap(&mut self.avatar_seed, &mut old.avatar_seed);
        // The Discover reader is not the node's: it reaches whichever node the link uses at
        // its next connection (it closes on close). Its index is Atlas's signed list, the same
        // from any node, and kept so a reopen that finds it unchanged still shows it.
        old.close_discover();
        std::mem::swap(&mut self.discover, &mut old.discover);
        self.history.take_host(&mut old.history);
        // The shell sets these once, at start.
        std::mem::swap(&mut self.background, &mut old.background);
        std::mem::swap(&mut self.diagnostics, &mut old.diagnostics);
        std::mem::swap(&mut self.update, &mut old.update);
        // These are about the previous node; the restart question names what was unsent there.
        self.update.node_version = None;
        self.update.node_note = None;
        self.update.confirm_restart = None;
    }

    /// The hue of a member's avatar, by their [`Member::full_id`], in the room keyed `room`.
    pub(crate) fn avatar_hue(&self, room: &str, full_id: i64) -> u16 {
        self.avatar_seed.hue(room, full_id)
    }

    /// The appearance to save, once, if it changed since the last call.
    pub fn take_theme_dirty(&mut self) -> Option<&'static str> {
        std::mem::take(&mut self.theme_dirty).then_some(self.theme.name())
    }

    /// Turn spell checking on or off for prose inputs, marking it to save once.
    pub fn set_spellcheck(&mut self, on: bool) {
        if on != self.spellcheck {
            self.spellcheck = on;
            self.spellcheck_dirty = true;
        }
    }

    /// The spellcheck toggle to save, once, if it changed since the last call.
    pub fn take_spellcheck_dirty(&mut self) -> Option<bool> {
        std::mem::take(&mut self.spellcheck_dirty).then_some(self.spellcheck)
    }

    /// Keep and apply the chosen spellcheck dictionary tags, marking them to save once.
    pub fn set_spellcheck_languages(&mut self, tags: Vec<String>) {
        rune::spell::set_languages(&tags);
        if tags != self.spellcheck_languages {
            self.spellcheck_languages = tags;
            self.spellcheck_languages_dirty = true;
        }
    }

    /// The chosen dictionary tags to save, once, if they changed since the last call.
    pub fn take_spellcheck_languages_dirty(&mut self) -> Option<&[String]> {
        std::mem::take(&mut self.spellcheck_languages_dirty)
            .then_some(self.spellcheck_languages.as_slice())
    }

    /// The notification mode of the room keyed `room`.
    pub fn mode_of(&self, room: &str) -> NotificationMode {
        self.modes.get(room).copied().unwrap_or_default()
    }

    /// Take the modes the node says the rooms have. A pick made here stays until the node
    /// echoes it, or says it `settled` (stored, or failed); after that the node's word is
    /// shown, whatever it is.
    pub fn apply_modes(&mut self, modes: HashMap<String, NotificationMode>, settled: &[String]) {
        self.picked.retain(|room, mode| {
            !settled.contains(room) && modes.get(room).copied().unwrap_or_default() != *mode
        });
        self.modes = modes;
        for (room, mode) in &self.picked {
            self.modes.insert(room.clone(), *mode);
        }
    }

    /// Set the notification mode of the room keyed `room`, and close the dialog. For a room
    /// from the node it is sent to be stored beside the web UI's, so both apps share it.
    pub fn set_mode(&mut self, room: &str, mode: NotificationMode) {
        self.notify_dialog = None;
        if self.mode_of(room) == mode && !self.picked.contains_key(room) {
            return;
        }
        self.modes.insert(room.to_owned(), mode);
        if matches!(self.source, Source::Node(_)) {
            self.picked.insert(room.to_owned(), mode);
            self.emit(room.to_owned(), Action::SetNotificationMode { mode });
        }
    }

    /// Open the menu of the room keyed `key` at `press`.
    pub fn open_room_menu(&mut self, key: &str, press: rune::PointerPress) {
        if self.rooms.iter().any(|r| r.key == key) {
            self.room_menu = Some((key.to_owned(), press));
        }
    }

    /// Move the room keyed `key` one place up (`delta` -1) or down (1) in the list, as the web
    /// UI's drag does: shown at once, and for rooms from the node stored beside the web UI's
    /// order ([`Action::MoveRoom`]). A room at the end of the list stays.
    pub fn move_room(&mut self, key: &str, delta: i32) {
        self.room_menu = None;
        let Some(at) = self.rooms.iter().position(|r| r.key == key) else {
            return;
        };
        let to = at as i64 + i64::from(delta);
        if to < 0 || to >= self.rooms.len() as i64 {
            return;
        }
        // Moving up goes before the room above; moving down goes before the room two below, or to
        // the end when there is none.
        let before = if delta < 0 {
            Some(self.rooms[at - 1].key.clone())
        } else {
            self.rooms.get(at + 2).map(|r| r.key.clone())
        };
        let room = self.rooms.remove(at);
        self.rooms.insert(to as usize, room);
        self.bump_rooms_rev();
        if matches!(self.source, Source::Node(_)) {
            self.emit(key.to_owned(), Action::MoveRoom { before });
        }
    }

    /// Whether the room keyed `key` can move one place up or down in the list.
    pub fn can_move(&self, key: &str) -> (bool, bool) {
        let Some(at) = self.rooms.iter().position(|r| r.key == key) else {
            return (false, false);
        };
        (at > 0, at + 1 < self.rooms.len())
    }

    /// The window came to the front or went away.
    pub fn set_window_front(&mut self, front: bool) {
        let was = std::mem::replace(&mut self.window_front, front);
        self.report_read();
        // Away (or into the tray): what was held back for pacing is stored now.
        if was && !front && matches!(self.source, Source::Node(_)) {
            self.report(Command {
                room: String::new(),
                action: Action::FlushReads,
            });
        }
    }

    /// The open history now shows its newest message, or does not.
    pub fn set_at_bottom(&mut self, at: bool) {
        self.at_bottom = at;
        self.report_read();
    }

    /// Tell the node the open room is read up to its newest message, as the web UI does when the
    /// newest message is on screen in a window in front: only a room from the node, only with the
    /// history at its end, and not covered ([`Chat::room_covered`]). Each newest message is reported
    /// once; the writer decides how often it is stored ([`crate::rooms::work`]), and never moves
    /// the position back.
    fn report_read(&mut self) {
        if !matches!(self.source, Source::Node(_))
            || self.reads_held
            || !self.window_front
            || !self.at_bottom
            || self.room_covered()
        {
            return;
        }
        let Some(room) = self.room() else {
            return;
        };
        let key = room.key.clone();
        self.report_room_read(&key);
    }

    /// Tell the node the room keyed `room_key` is read up to its newest message, once per newest
    /// message. What [`Chat::report_read`] does for the open room once the window is in front;
    /// "Mark all as read" does it for each room it marks, whatever the window shows.
    pub(crate) fn report_room_read(&mut self, room_key: &str) {
        if !matches!(self.source, Source::Node(_)) || self.reads_held {
            return;
        }
        let Some(room) = self.rooms.iter().find(|r| r.key == room_key) else {
            return;
        };
        // Not a message of yours still on its way: the node does not have it yet.
        // Nor one dated ahead of the clock: the marker would hide what arrives until then.
        let Some(newest) = room
            .messages
            .iter()
            .rev()
            .find(|m| m.pending.is_none() && !room.ahead.contains(&m.key))
        else {
            return;
        };
        let (room_key, up_to) = (room.key.clone(), newest.key.clone());
        self.report_read_to(room_key, up_to);
    }

    /// Tell the node the room keyed `room_key` is read up to its message `up_to`, unless that was
    /// the last thing it was told.
    fn report_read_to(&mut self, room_key: String, up_to: String) {
        if !matches!(self.source, Source::Node(_)) || self.read_sent.get(&room_key) == Some(&up_to)
        {
            return;
        }
        self.read_sent.insert(room_key.clone(), up_to.clone());
        // Not something the user asked for: it goes beside `outgoing`, not in it.
        let command = Command {
            room: room_key,
            action: Action::MarkRead { up_to },
        };
        self.report(command);
    }

    /// Hand a command that is not the user's doing to the sink, beside `outgoing`.
    fn report(&mut self, command: Command) {
        match &self.sink {
            Some(sink) => sink(command),
            None => self.reported.push(command),
        }
    }

    /// Open the notification dialog of the open room.
    pub fn open_notify_dialog(&mut self) {
        if let Some(room) = self.room() {
            self.notify_dialog = Some(room.key.clone());
        }
    }

    pub fn close_notify_dialog(&mut self) {
        self.notify_dialog = None;
    }

    /// How many messages of `room` count as unread, by its mode, as the web UI's title does:
    /// all of them, only those that mention you or reply to yours, or none when muted.
    pub fn unread_of(&self, room: &Room) -> usize {
        match self.mode_of(&room.key) {
            NotificationMode::All => room.unread,
            NotificationMode::MentionsAndReplies => room.unread_for_me(room.unread),
            NotificationMode::Muted => 0,
        }
    }

    /// What the room's badge in the room list and the quick switcher shows: every unread
    /// message from others, whatever the room's mode, except in a muted room
    /// (freenet/river#1254). The mode decides only how loud the badge is: in the accent when
    /// [`Chat::unread_of`] counts any of them, else quiet. The dock and tray badge, the tray
    /// menu, the overview and notifications stay with [`Chat::unread_of`].
    pub fn badge_of(&self, room: &Room) -> RoomBadge {
        if self.mode_of(&room.key) == NotificationMode::Muted {
            return RoomBadge::default();
        }
        RoomBadge {
            count: room.unread,
            alerts: self.unread_of(room) > 0,
        }
    }

    /// Open the link menu for `url` at `press`: for a web link or a River share/node link,
    /// trimmed so Copy and Open act on the same text.
    pub fn open_link_menu(&mut self, url: &str, press: rune::PointerPress) {
        if markdown::openable(url) || river_link::parse_river_link(url).is_some() {
            self.link_menu = Some((url.trim().to_owned(), press));
        }
    }

    /// A chat screen showing `rooms`, with the first one open.
    pub fn new(source: Source, rooms: Vec<Room>, today: u32, day_zero: i64, now: u32) -> Self {
        let mut chat = Chat {
            source,
            rooms: Vec::new(),
            rooms_rev: 0,
            selected: String::new(),
            last_open: String::new(),
            reads_held: false,
            composer: TextEdit::new(""),
            drafts: HashMap::new(),
            members_open: true,
            members_overlay: false,
            link_menu: None,
            room_menu: None,
            window_front: false,
            read_sent: HashMap::new(),
            reported: Vec::new(),
            description_open: false,
            description_h: Default::default(),
            emoji_open: false,
            emoji_category: 0,
            mention_sel: (String::new(), 0),
            mention_off: None,
            at_bottom: true,
            history_pos: Default::default(),
            joins_open: Default::default(),
            member_modal: None,
            member_modal_full: None,
            deputy_confirm: None,
            ban_confirm: None,
            ban_seen: None,
            ban_changed: None,
            ban_room: None,
            nickname: TextEdit::new(""),
            nickname_error: None,
            details: None,
            today,
            day_zero,
            now,
            read: HashMap::new(),
            seen_ahead: HashMap::new(),
            node_rooms_shown: false,
            list_arrived: false,
            issues: Default::default(),
            mode: Mode::Write,
            picker: None,
            outgoing: Vec::new(),
            sink: None,
            view_hook: None,
            form: Form::default(),
            work: Vec::new(),
            opened: HashSet::new(),
            open_when_shown: None,
            invite: None,
            export: None,
            background: None,
            diagnostics: None,
            status: Default::default(),
            dnd: Default::default(),
            private_previews: false,
            previews_dirty: false,
            shortcode: Default::default(),
            zoom: Default::default(),
            theme: Default::default(),
            theme_dirty: false,
            spellcheck: true,
            spellcheck_dirty: false,
            spellcheck_languages: Vec::new(),
            spellcheck_languages_dirty: false,
            // Replaced by the stored one in the live app; should that ever be missed, colours
            // differ from run to run but are still nobody else's to work out.
            avatar_seed: avatar_hue::AvatarSeed::random(),
            shortcuts_open: false,
            dm: Default::default(),
            discover: Default::default(),
            history: Default::default(),
            link_notice: None,
            catching_up: true,
            full_list: false,
            modes: HashMap::new(),
            picked: HashMap::new(),
            notify_dialog: None,
            switcher: None,
            search: None,
            member_search: Default::default(),
            imitation_cache: Default::default(),
            history_cache: Default::default(),
            copy_slot: Default::default(),
            narrow: false,
            flash: None,
            reply_dragged: false,
            overview: false,
            overview_tab: Default::default(),
            overview_expanded: None,
            overview_restore: false,
            overview_under: None,
            overview_last: None,
            inbox_return: false,
            inbox_chord_at: None,
            inbox: Default::default(),
            reveal: None,
            scroll_memory: Default::default(),
            reply_notices: Default::default(),
            join_name_pending: HashSet::new(),
            join_name_notices: Default::default(),
            chord_at: None,
            node: Default::default(),
            update: Default::default(),
            settings: Default::default(),
        };
        chat.set_rooms(rooms);
        chat
    }

    pub fn example() -> Self {
        let data = example::data();
        let mut chat = Chat::new(
            Source::Example,
            data.rooms,
            data.today,
            data.day_zero,
            data.now,
        );
        chat.avatar_seed = avatar_hue::AvatarSeed::EXAMPLE;
        // Nothing is read from the network here, so Discover has nothing listed.
        chat.discover.index = river_discover::DiscoverIndex::Empty;
        chat
    }

    /// Test support: mark the first message of room `room` as not yet taken by the node.
    #[cfg(test)]
    pub(crate) fn mark_first_message_pending_for_test(
        &mut self,
        room: &str,
        pending: model::Pending,
    ) {
        if let Some(r) = self.rooms.iter_mut().find(|r| r.key == room)
            && let Some(m) = r.messages.first_mut()
        {
            m.pending = Some(pending);
            self.bump_rooms_rev();
        }
    }

    /// What quitting now would lose, in words, or `None`: messages (and other changes) still
    /// being sent or not yet taken, rooms being created or joined, and text in the composer or
    /// a saved draft. These live in memory only.
    pub fn unsent_summary(&self) -> Option<String> {
        let mut pending = self
            .rooms
            .iter()
            .map(|r| {
                r.messages.iter().filter(|m| m.pending.is_some()).count()
                    + usize::from(r.own_nickname.is_some())
                    + usize::from(r.details.rotation.is_some())
            })
            .sum::<usize>();
        pending += self
            .work
            .iter()
            .filter(|w| !matches!(w.state, WorkState::Done { .. }))
            .count();
        // Text in the composer or a draft, and text typed into a dialog or form that is open
        // (a new room, an invite code, an identity token, a room's details, a nickname).
        let form = &self.form;
        let nickname_edit = self.member_modal.is_some()
            && !self.nickname.text.trim().is_empty()
            && self
                .room()
                .is_some_and(|r| r.nickname(r.me) != self.nickname.text.trim());
        let text = !self.composer.text.trim().is_empty()
            || self.drafts.values().any(|d| !d.text.trim().is_empty())
            || (form.open.is_some()
                && [&form.name, &form.nickname, &form.code, &form.token]
                    .iter()
                    .any(|t| !t.text.trim().is_empty()))
            || self.details.as_ref().is_some_and(|d| d.has_edits())
            || nickname_edit;
        let mut parts = Vec::new();
        match pending {
            0 => {}
            1 => parts.push("1 message or change is still being sent.".to_string()),
            n => parts.push(format!("{n} messages or changes are still being sent.")),
        }
        if text {
            parts.push("You have text you have not sent.".to_string());
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    pub fn rooms(&self) -> &[Room] {
        &self.rooms
    }

    /// Give every room in `rooms` an explicit `All` mode, as if the user had picked it, so a
    /// fixture that counts every message still does now that a room with no entry is
    /// [`NotificationMode::MentionsAndReplies`]. Nothing is sent to be stored.
    #[cfg(test)]
    pub fn notify_all_in(&mut self, rooms: &[Room]) {
        for r in rooms {
            self.modes.insert(r.key.clone(), NotificationMode::All);
        }
    }

    pub(super) fn bump_rooms_rev(&mut self) {
        self.rooms_rev = self.rooms_rev.wrapping_add(1);
    }

    /// Replace the rooms. The open room stays open if it is still there. Otherwise the room
    /// that was open before the list last went empty opens, if it is back, and else the first
    /// room; either way through [`Chat::select`], so it is marked read and its draft comes back.
    ///
    /// Drafts are never dropped here. A list can refill in steps (empty, then some rooms, then
    /// all of them), and a room missing from one step may be in the next; a draft costs a few
    /// bytes, and losing typed text costs the user.
    pub fn set_rooms(&mut self, rooms: Vec<Room>) {
        self.apply_rooms(rooms);
        // Every way into the list, so a join's name is decided whichever path brings its room.
        self.check_join_names();
    }

    fn apply_rooms(&mut self, rooms: Vec<Room>) {
        let removed_or_shrunk = self.rooms.iter().any(|old| {
            rooms
                .iter()
                .find(|r| r.key == old.key)
                .is_none_or(|r| r.messages.len() < old.messages.len())
        });
        self.rooms = rooms;
        self.bump_rooms_rev();
        if removed_or_shrunk {
            markdown::clear_caches();
        }
        if self.full_list {
            self.scroll_memory.retain_rooms(&self.rooms);
        }
        // An export dialog is about one room: when that room leaves the list, the dialog and its
        // token go with it. Only a FULL list says so: a partial one while reconnecting or
        // catching up (see `show_node_rooms`) lacks rooms that are still there.
        if self.full_list
            && let Some(d) = &self.export
            && !self.rooms.iter().any(|r| r.key == d.room)
        {
            self.close_export();
        }
        // A join dialog open over a code or room link already parsed follows the list: a room
        // that arrived, or went (on a full list, not a partial reconnect snapshot), updates what
        // the dialog offers.
        if self.form.open == Some(DialogKind::Join) {
            if let Some(room) = self.form.decoded_room.clone() {
                self.form.join = self.join_preview_for(room);
            } else if let JoinPreview::RoomLink { target, .. } = &self.form.join {
                let target = target.clone();
                let updated = self.find_room_for_link(&target).map(|r| r.name.clone());
                if updated.is_some() {
                    self.cancel_short_resolve();
                    if let JoinPreview::RoomLink { name, .. } = &mut self.form.join {
                        *name = updated;
                    }
                } else if self.full_list {
                    if self.form.short_resolve.is_none()
                        && matches!(
                            river_link::RoomTarget::parse(&target),
                            Ok(river_link::RoomTarget::Handle(_))
                        )
                    {
                        // Room left the list while the join dialog was open on its short handle.
                        self.form.join = self.room_link_preview(target);
                    } else if let JoinPreview::RoomLink { name, .. } = &mut self.form.join {
                        *name = None;
                    }
                }
            }
        }
        self.dm_settle();
        if self.rooms.is_empty() {
            self.emoji_open = false;
            self.member_modal = None;
            self.clear_ban_confirm();
            self.details = None;
            // An empty list is often a reload on its way to the full one: keep the open room's
            // text as its draft, remember which room it was, and open nothing.
            let mut open = std::mem::replace(&mut self.composer, TextEdit::new(""));
            open.focused = false;
            let key = std::mem::take(&mut self.selected);
            if !key.is_empty() {
                self.park_draft(key.clone(), open);
                self.last_open = key;
            }
            return;
        }
        if self.room().is_none() {
            let back = self.rooms.iter().any(|r| r.key == self.last_open);
            let key = if back {
                self.last_open.clone()
            } else {
                self.rooms[0].key.clone()
            };
            if self.overview {
                // The inbox stays, and the room that is now under it stays unread.
                self.switch_to(&key);
            } else {
                self.select(&key);
            }
        }
        // A member who left, or a list that no longer has them, closes their dialog for good:
        // it does not come back if they reappear.
        if let Some(uid) = &self.member_modal
            && !self.room().is_some_and(|r| r.member_by_uid(uid).is_some())
        {
            self.member_modal = None;
            self.clear_ban_confirm();
        }
        if let Some(room) = &self.notify_dialog
            && !self.rooms.iter().any(|r| &r.key == room)
        {
            self.notify_dialog = None;
        }
        self.settle_details();
        self.settle_ban_confirm();
    }

    /// Show the user's rooms as read from the node, replacing what is shown. `open` is the room
    /// the web UI had open, opened the first time rooms arrive. `now` is the current time in
    /// message time (local minutes since 1970-01-01), which also sets today.
    ///
    /// A room's unread count comes from the node until the room is opened here; after that it
    /// counts from where it was read on this device, which the node may not have heard yet.
    pub fn show_node_rooms(
        &mut self,
        mut rooms: Vec<Room>,
        open: Option<&str>,
        status: LinkStatus,
        now: u32,
    ) -> Vec<crate::notify::Arrival> {
        // Only an update that follows a live one can carry news. The first rooms, the catch-up
        // that ends "Catching up", and what arrives after a reconnect are history, not messages
        // to interrupt the person with. So the first live update after any not-live one is
        // swallowed: a genuine message that lands in exactly that update is not notified (the
        // unread count and the title still show it). That is accepted: the alternative is a
        // burst of old messages after every reconnect.
        //
        // That swallowed update's arrivals are still returned, marked `quiet`: they count as
        // unread while the window is away, they just are not shown as notifications.
        let arrived = if status == LinkStatus::Live && self.node_rooms_shown {
            let quiet = self.catching_up;
            let mut arrived = crate::notify::arrivals(&self.rooms, &rooms, &|k| self.mode_of(k));
            arrived.iter_mut().for_each(|a| a.quiet = quiet);
            arrived
        } else {
            Vec::new()
        };
        self.full_list = status == LinkStatus::Live && !self.catching_up;
        self.catching_up = status != LinkStatus::Live;
        self.source = Source::Node(status);
        self.list_arrived = true;
        // The menu belongs to what was on screen; a new list may have removed it.
        self.link_menu = None;
        self.now = now;
        self.day_zero = 0;
        self.today = now / model::MINUTES_PER_DAY;
        for room in &mut rooms {
            if let Some(seen) = self.seen_ahead.get(&room.key) {
                room.seen_ahead = seen.clone();
            }
            if let Some(mark) = self.read.get(&room.key) {
                room.unread = mark.unread(room);
            } else if !room.seen_ahead.is_empty() {
                // The node counted these: it is not told of them.
                let from = room.read_to.as_ref().map_or(0, |r| r.shown);
                let seen = room.messages[from..]
                    .iter()
                    .filter(|m| m.author != room.me && room.seen_ahead.contains(&m.key))
                    .count();
                room.unread = room.unread.saturating_sub(seen);
            }
        }
        if self.full_list {
            self.inbox.settle_leaving(&rooms);
        }
        self.inbox.scan(&self.rooms, &rooms, now);
        let first = !self.node_rooms_shown && !rooms.is_empty();
        self.reads_held = true;
        self.set_rooms(rooms);
        if first {
            self.node_rooms_shown = true;
            if let Some(open) = open {
                self.select(open);
            }
        }
        // A room just created or joined opens once it is here.
        if let Some(key) = self.open_when_shown.clone()
            && self.rooms.iter().any(|r| r.key == key)
        {
            self.open_when_shown = None;
            self.select(&key);
        }
        // The open room is being read, so nothing in it is unread (a window that is away
        // counts what it missed itself, see `RiverApp::unread`). Not while a direct-message
        // thread or the inbox covers it.
        if !self.room_covered() {
            self.bump_rooms_rev();
            let open = self.selected.clone();
            self.read_to_end(&open);
        }
        self.reads_held = false;
        self.report_read();
        arrived
    }

    /// The connection's status changed without new rooms. Anything but live makes the next live
    /// update catch-up.
    pub fn note_status(&mut self, status: LinkStatus) {
        if let Source::Node(_) = self.source {
            self.source = Source::Node(status);
            self.catching_up |= status != LinkStatus::Live;
        }
    }

    /// Whether the rooms last shown are the whole list (live, not catching up).
    pub fn list_is_full(&self) -> bool {
        self.full_list
    }

    /// Unread messages across all rooms.
    pub fn unread_total(&self) -> usize {
        self.rooms.iter().map(|r| self.unread_of(r)).sum()
    }

    /// Up to `cap` rooms that count toward [`Chat::unread_total`], the one with the newest
    /// message first (rooms with no message last, then by key). A room [`Chat::unread_of`]
    /// gives nothing for (read, muted, or mentions-only with no mention) is not listed.
    ///
    /// `extra` is the open room's messages the window missed while away, `(room key, count)`:
    /// they are on the badge, so they are on that room's row.
    pub fn unread_rooms(&self, cap: usize, extra: (&str, usize)) -> Vec<crate::notify::UnreadRoom> {
        let mut v: Vec<(&Room, usize, Option<u32>)> = self
            .rooms
            .iter()
            .filter_map(|r| {
                let more = if r.key == extra.0 { extra.1 } else { 0 };
                let count = self.unread_of(r) + more;
                (count > 0).then(|| (r, count, r.messages.iter().map(|m| m.time).max()))
            })
            .collect();
        v.sort_by(|(a, _, ta), (b, _, tb)| tb.cmp(ta).then_with(|| a.key.cmp(&b.key)));
        v.into_iter()
            .take(cap)
            .map(|(r, count, _)| crate::notify::UnreadRoom {
                key: r.key.clone(),
                name: r.name.clone(),
                count,
            })
            .collect()
    }

    /// Mark the room keyed `key` read, without opening it.
    pub fn mark_read(&mut self, key: &str) {
        if self.read_to_end(key) == Some(true) {
            self.bump_rooms_rev();
        }
    }

    /// Everything in the room keyed `key` is read on this device. Whether anything in it was
    /// unread; None if there is no such room.
    fn read_to_end(&mut self, key: &str) -> Option<bool> {
        let room = self.rooms.iter_mut().find(|r| r.key == key)?;
        let was_unread = room.unread != 0;
        room.unread = 0;
        room.seen_ahead = room
            .messages
            .iter()
            .filter(|m| room.ahead.contains(&m.key) || room.seen_ahead.contains(&m.key))
            .map(|m| m.key.clone())
            .collect();
        if room.seen_ahead.is_empty() {
            self.seen_ahead.remove(key);
        } else {
            self.seen_ahead
                .insert(key.to_owned(), room.seen_ahead.clone());
        }
        if let Some(mark) = ReadMark::of(room) {
            self.read.insert(key.to_owned(), mark);
        }
        Some(was_unread)
    }

    /// Bring the room keyed `key` to the front, as a click on its notification does: open it,
    /// and show the conversation rather than the members panel on a narrow window. False if
    /// there is no such room.
    pub fn open_room(&mut self, key: &str) -> bool {
        if !self.rooms.iter().any(|r| r.key == key) {
            return false;
        }
        self.select(key);
        self.members_overlay = false;
        true
    }

    /// Change the rooms in place, then settle the open room as [`Chat::set_rooms`] does.
    pub fn edit_rooms(&mut self, f: impl FnOnce(&mut Vec<Room>)) {
        let before: Vec<(String, usize)> = self
            .rooms
            .iter()
            .map(|r| (r.key.clone(), r.messages.len()))
            .collect();
        let mut rooms = std::mem::take(&mut self.rooms);
        f(&mut rooms);
        let removed_or_shrunk = before.iter().any(|(key, len)| {
            rooms
                .iter()
                .find(|r| &r.key == key)
                .is_none_or(|r| r.messages.len() < *len)
        });
        self.set_rooms(rooms);
        if removed_or_shrunk {
            markdown::clear_caches();
        }
    }

    /// The open room. `None` only when there are no rooms.
    pub fn room(&self) -> Option<&Room> {
        self.rooms.iter().find(|r| r.key == self.selected)
    }

    fn room_mut(&mut self) -> Option<&mut Room> {
        self.bump_rooms_rev();
        self.rooms.iter_mut().find(|r| r.key == self.selected)
    }

    /// Open the room keyed `key`, marking it read. The composer's text stays with the room it
    /// was typed in. Unknown keys are ignored.
    pub fn select(&mut self, key: &str) {
        self.select_room(key);
        self.report_read();
    }

    fn select_room(&mut self, key: &str) {
        if key != self.selected {
            self.remember_scroll();
        }
        let Some(was_unread) = self.read_to_end(key) else {
            return;
        };
        if was_unread {
            self.bump_rooms_rev();
        }
        // Choosing a room shows its conversation, whatever thread was open, or the inbox.
        self.inbox_return = false;
        self.leave_overview();
        self.leave_dm();
        self.switch_to(key);
    }

    /// Make the room keyed `key` the open one, without marking it read.
    fn switch_to(&mut self, key: &str) {
        if key == self.selected {
            return;
        }
        // A reply, edit or deletion belongs to the room it was started in.
        self.cancel();
        self.emoji_open = false;
        self.description_open = false;
        // The new room's history reports where it stands once laid out.
        self.at_bottom = true;
        // A member's dialog, and the details dialog, belong to the room they were opened in.
        self.member_modal = None;
        self.clear_ban_confirm();
        self.notify_dialog = None;
        self.details = None;
        // The search lists the room it was opened in.
        self.drop_search();
        // So does the members box: a query left from another room would hide everyone here.
        // Not when the same room comes back after an empty reload of the list.
        if !(self.selected.is_empty() && key == self.last_open) {
            self.drop_member_search();
        }
        if self.selected.is_empty() {
            // Nothing was open, so what the composer holds belongs to no room yet: keep it,
            // unless it is empty and this room has a draft.
            if self.composer.text.is_empty()
                && let Some(draft) = self.drafts.remove(key)
            {
                self.composer = draft;
            }
            self.selected = key.to_owned();
            self.stage_restore();
            self.opened_room();
            return;
        }
        let incoming = self.drafts.remove(key).unwrap_or_else(|| TextEdit::new(""));
        let mut outgoing = std::mem::replace(&mut self.composer, incoming);
        outgoing.focused = false;
        self.park_draft(self.selected.clone(), outgoing);
        self.selected = key.to_owned();
        self.stage_restore();
        self.opened_room();
    }

    /// Send what the composer holds to the open room. Blank text sends nothing; otherwise the
    /// composer clears (keeping focus, so the next message can be typed straight away).
    ///
    /// In a reply or an edit it sends that instead; while a deletion is being asked about it
    /// sends nothing.
    pub fn send(&mut self) -> bool {
        let text = self.composer.text.trim().to_owned();
        if text.is_empty() || matches!(self.mode, Mode::Delete(_)) || self.over_limit() {
            return false;
        }
        self.mention_off = None;
        let Some(room) = self.actionable() else {
            return false;
        };
        let key = room.key.clone();
        let now = self.now;
        match (self.source, std::mem::take(&mut self.mode)) {
            (_, Mode::Delete(_)) => unreachable!("checked above"),
            (source, Mode::Edit { key: target, draft }) => {
                match source {
                    Source::Example => {
                        if let Some(room) = self.room_mut() {
                            room.edit(&target, &text);
                        }
                    }
                    Source::Node(_) => self.emit(key, Action::Edit { target, text }),
                }
                self.composer = *draft;
                self.focus_composer();
                return true;
            }
            (Source::Example, Mode::Reply(target)) => {
                if let Some(room) = self.room_mut() {
                    room.reply(&text, now, &target);
                }
            }
            (Source::Example, Mode::Write) => {
                if let Some(room) = self.room_mut() {
                    room.send(&text, now);
                }
            }
            (Source::Node(_), Mode::Reply(target)) => self.emit(
                key,
                Action::Send {
                    text,
                    reply_to: Some(target),
                },
            ),
            (Source::Node(_), Mode::Write) => self.emit(
                key,
                Action::Send {
                    text,
                    reply_to: None,
                },
            ),
        }
        clear_sent(&mut self.composer);
        true
    }

    /// What the composer would send, in the bytes the room measures against its size limit
    /// (the web UI's `measure_draft`: the encoded message body, so a reply, a private room's
    /// encryption and multi-byte characters all count), and that limit. `None` while deleting
    /// or with no open room, and for a room with no limit known.
    pub fn draft_size(&self) -> Option<(usize, usize)> {
        Self::size_of(self.room()?, &self.mode, self.composer.text.trim())
    }

    /// [`Chat::draft_size`] for `text` sent into `room` in `mode`.
    pub(crate) fn size_of(room: &Room, mode: &Mode, text: &str) -> Option<(usize, usize)> {
        use river_core::room_state::message::{MessageId, RoomMessageBody};
        let max = room.details.limits.max_message_size;
        if max == 0 {
            return None;
        }
        // Ids are 64-bit hashes that encode in nine bytes almost always; the longest form is
        // measured, so the count is never short.
        // Ids are 64-bit hashes that encode in nine bytes almost always; where the real id is
        // not known the longest form is measured, so the count is never short.
        let worst = || MessageId(freenet_scaffold::util::FastHash(i64::MAX));
        let wrap = |key: &str| room.wraps.as_ref()?.get(key);
        let bytes = match mode {
            Mode::Delete(_) => return None,
            Mode::Edit { key, .. } => RoomMessageBody::measure_edit(
                wrap(key).map_or_else(worst, |w| w.id.clone()),
                text,
                room.private,
            ),
            Mode::Reply(key) => match (&room.wraps, wrap(key)) {
                (_, Some(w)) => RoomMessageBody::measure_reply(
                    text,
                    w.id.clone(),
                    &w.author_name,
                    &w.preview,
                    room.private,
                ),
                // A node room that no longer shows the target: sending fails ("the message you
                // replied to is gone") and nothing is wrapped, so only the text counts.
                (Some(_), None) => RoomMessageBody::measure_text(text, room.private),
                // An example room, which sends nothing: as the view shows it.
                (None, None) => match room.message_by_key(key) {
                    Some(m) => RoomMessageBody::measure_reply(
                        text,
                        worst(),
                        room.nickname(m.author),
                        &m.text
                            .chars()
                            .take(model::REPLY_WRAP_CHARS)
                            .collect::<String>(),
                        room.private,
                    ),
                    None => RoomMessageBody::measure_text(text, room.private),
                },
            },
            Mode::Write => RoomMessageBody::measure_text(text, room.private),
        };
        Some((bytes, max))
    }

    /// Whether what the composer holds is too long for the room, so Send is refused.
    pub fn over_limit(&self) -> bool {
        self.draft_size().is_some_and(|(bytes, max)| bytes > max)
    }

    /// Start editing your newest message that can still be changed, as Up in an empty composer
    /// does in the web UI. Returns whether it did: not while replying or editing, or with nothing of yours to edit.
    pub fn edit_last(&mut self) -> bool {
        if !matches!(self.mode, Mode::Write) {
            return false;
        }
        // Your NEWEST message, whatever its state: one still on its way, one that failed, or one
        // this computer can't read is refused, never skipped for an older one.
        let Some(key) = self.actionable().and_then(|room| {
            room.messages
                .iter()
                .rev()
                .find(|m| m.author == room.me)
                .filter(|m| m.pending.is_none() && !m.source.is_empty())
                .map(|m| m.key.clone())
        }) else {
            return false;
        };
        self.start_edit(&key);
        true
    }

    /// Send commands for the node to `sink` from now on.
    pub fn set_sink(&mut self, sink: Sink) {
        self.sink = Some(sink);
    }

    /// Tell `hook` the key of the room open now, if any, and of every room opened from now on.
    pub fn set_view_hook(&mut self, hook: ViewHook) {
        if !self.selected.is_empty() {
            hook(&self.selected);
        }
        self.view_hook = Some(hook);
    }

    fn opened_room(&self) {
        if let Some(hook) = &self.view_hook {
            hook(&self.selected);
        }
    }

    fn emit(&mut self, room: String, action: Action) {
        let command = Command { room, action };
        match &self.sink {
            Some(sink) => sink(command),
            None => self.outgoing.push(command),
        }
    }

    /// The open room, if the user can act in it now.
    fn actionable(&self) -> Option<&Room> {
        self.room().filter(|r| r.send_block.is_none())
    }

    /// Your message keyed `target` in the open room, if it can be changed now (not one still
    /// on its way).
    fn own_sent(&self, target: &str) -> Option<&model::Message> {
        let room = self.actionable()?;
        room.message_by_key(target)
            .filter(|m| m.author == room.me && m.pending.is_none())
    }

    /// Reply to the message keyed `target` with the next message.
    pub fn start_reply(&mut self, target: &str) {
        if self.actionable().is_none() {
            return;
        }
        self.cancel();
        self.mode = Mode::Reply(target.to_owned());
        self.focus_composer();
    }

    /// Edit your message keyed `target` in the composer.
    pub fn start_edit(&mut self, target: &str) {
        // Not while something covers the room: its composer is not on screen.
        if self.room_covered() {
            return;
        }
        // As written, so the edit keeps the message's mentions.
        let Some(text) = self
            .own_sent(target)
            .map(|m| m.source.clone())
            .filter(|t| !t.is_empty())
        else {
            return;
        };
        self.cancel();
        let mut editing = TextEdit::new(&text);
        editing.focused = true;
        let draft = std::mem::replace(&mut self.composer, editing);
        self.mode = Mode::Edit {
            key: target.to_owned(),
            draft: Box::new(draft),
        };
    }

    /// Ask whether to delete your message keyed `target`.
    pub fn ask_delete(&mut self, target: &str) {
        if self.own_sent(target).is_none() {
            return;
        }
        self.cancel();
        self.mode = Mode::Delete(target.to_owned());
    }

    /// Delete the message the user was asked about.
    pub fn confirm_delete(&mut self) {
        let Mode::Delete(target) = std::mem::take(&mut self.mode) else {
            return;
        };
        let Some(room) = self.actionable() else {
            return;
        };
        let key = room.key.clone();
        match self.source {
            Source::Example => {
                if let Some(room) = self.room_mut() {
                    room.delete(&target);
                }
            }
            Source::Node(_) => self.emit(key, Action::Delete { target }),
        }
    }

    /// Stop replying, editing or deleting; an edit gives the composer its draft back.
    pub fn cancel(&mut self) {
        if let Mode::Edit { draft, .. } = std::mem::take(&mut self.mode) {
            self.composer = *draft;
        }
        self.picker = None;
        self.mention_off = None;
    }

    #[cfg(test)]
    pub(super) fn dialog_open_for_test(&self) -> bool {
        self.dialog_open()
    }

    /// A dialog, menu or picker is open over the window.
    fn dialog_open(&self) -> bool {
        self.form.open.is_some()
            || self.export.is_some()
            || self.dm.purge.confirming()
            || self.invite_picker_open()
            || self.node.form.is_some()
            || self.member_modal.is_some()
            || self.details.is_some()
            || self.notify_dialog.is_some()
            || self.switcher.is_some()
            || self.status.open
            || self.settings.open
            || self.discover.open
            || self.history.is_open()
            || self.shortcuts_open
            || self.link_menu.is_some()
            || self.link_notice.is_some()
            || self.picker.is_some()
    }

    /// Fine-grained overlay, dialog, sub-view, and composer-mode snapshot used to dismiss a stale
    /// Linux fallback context menu whenever the underlying chat surface changes.
    pub(crate) fn popup_context(&self) -> PopupChatContext {
        let mut overlays = 0u64;
        let flags = [
            self.export.is_some(),
            self.dm.purge.confirming(),
            self.invite_picker_open(),
            self.node.form.is_some(),
            self.node.form.as_ref().is_some_and(|f| f.confirm.is_some()),
            self.member_modal.is_some(),
            self.details.is_some(),
            self.notify_dialog.is_some(),
            self.switcher.is_some(),
            self.status.open,
            self.settings.open,
            self.settings.in_section,
            self.dnd.settings.schedule.is_some(),
            self.overview,
            self.overview_tab == overview::Tab::Mentions,
            self.discover.open,
            self.history.is_open(),
            self.shortcuts_open,
            self.link_menu.is_some(),
            self.room_menu.is_some(),
            self.picker.is_some(),
            self.members_overlay,
            self.members_open,
            self.narrow,
            self.member_search.open,
            self.search.is_some(),
            self.emoji_open,
            self.description_open,
            self.form.replace.is_some(),
            self.form.confirming_open,
            self.details.as_ref().is_some_and(|d| d.editing_description),
            self.details.as_ref().is_some_and(|d| d.leaving),
            self.details
                .as_ref()
                .is_some_and(|d| d.confirming.is_some()),
            self.details.as_ref().is_some_and(|d| d.technical_open),
            self.details
                .as_ref()
                .is_some_and(|d| d.admission_ask.is_some()),
            self.deputy_confirm.is_some(),
            self.ban_confirm.is_some(),
            self.link_notice.is_some(),
        ];
        debug_assert!(flags.len() <= u64::BITS as usize);
        for (i, &on) in flags.iter().enumerate() {
            if on {
                overlays |= 1u64 << i;
            }
        }
        let mode_key = match &self.mode {
            Mode::Write => None,
            Mode::Reply(k) | Mode::Edit { key: k, .. } | Mode::Delete(k) => Some(k.clone()),
        };
        PopupChatContext {
            form: self.form.open,
            overlays,
            mode: std::mem::discriminant(&self.mode),
            mode_key,
            member_modal: self
                .member_modal
                .as_ref()
                .map(|uid| (uid.clone(), self.member_modal_full)),
            settings_section: self.settings.section,
            export_state: self
                .export
                .as_ref()
                .map(|e| (e.room.clone(), std::mem::discriminant(&e.state))),
            zoom_percent: self.zoom.percent(),
            zoom_drawn: self.zoom.drawn(),
        }
    }

    /// Up and Down scroll the open history, or the inbox, by a line, as they scroll a web page,
    /// while nothing has keyboard focus (`tx.focused()` is none: the window hears a key first only then) and no
    /// dialog, popup or overlay is open. A click on message text leaves nothing focused (text
    /// is selectable, so it does not take focus), and this is what the arrows do then. With the
    /// history itself focused rune scrolls it, and a field keeps its own arrows.
    pub fn history_arrow(&mut self, ev: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
        const LINE: f32 = 40.0;
        let step = match ev.key {
            rune::Key::Up => -LINE,
            rune::Key::Down => LINE,
            _ => return false,
        };
        if ev.mods != rune::Mods::default()
            || tx.focused().is_some()
            || self.dialog_open()
            || self.members_overlay
            || self.emoji_open
        {
            return false;
        }
        let Some(key) = self.front_scroll_key() else {
            return false;
        };
        let mut pos = self.history_pos.borrow_mut();
        // Not drawn (yet): nothing to scroll, and the key is no use to anyone else.
        if pos.key != key {
            return false;
        }
        // Held-key repeats arrive before the frame that reports the new offset: they add up
        // from the last target, not from the old offset.
        let target = pos.next_target(step);
        tx.scroll_to_y(key, target);
        true
    }

    /// The key of the scroll view that fills the main pane: the inbox's, the open thread's or
    /// the open room's.
    fn front_scroll_key(&self) -> Option<String> {
        if self.overview {
            Some(overview::scroll_key(self.overview_tab).to_owned())
        } else if let Some((room, uid)) = self.dm.open_key() {
            Some(dm_view::scroll_key(room, uid))
        } else {
            self.room().map(|r| scroll_memory::scroll_key(&r.key))
        }
    }

    /// The scroll-offset handler of the history keyed `key`, which keeps `history_pos`.
    pub(super) fn history_probe(&self, key: String) -> impl Fn(rune::ScrollPos) + 'static {
        let at = self.history_pos.clone();
        move |p| {
            let mut pos = at.borrow_mut();
            let offset = p.offset[1];
            if pos.key != key || (pos.offset - offset).abs() > 0.01 {
                pos.pending = None;
            }
            if pos.key != key {
                pos.key.clone_from(&key);
            }
            pos.offset = offset;
            pos.max = p.max[1];
            pos.reports += 1;
        }
    }

    /// Escape with focus nowhere in particular (the window's key handler, and the conversation's
    /// when a control in it has focus): closes the emoji picker, then abandons a reply or an
    /// edit. Does nothing while a dialog or the narrow members panel is open, which take their
    /// own Escape. Returns whether it acted.
    pub fn escape(&mut self) -> bool {
        let covered_by_other = self.dialog_open();
        // The members box, when its field has the keyboard, takes Escape first, even inside a
        // narrow window's overlay: the first press closes the box, the next closes the overlay.
        if !covered_by_other && self.member_search_escape(true) {
            return true;
        }
        if covered_by_other || self.members_overlay {
            return false;
        }
        if self.overview {
            self.close_overview();
            return true;
        }
        // Back from a direct-message thread, as its Back button does.
        if self.dm.is_open() {
            self.back_from_dm();
            return true;
        }
        if self.search.is_some() {
            self.close_search();
            return true;
        }
        if self.member_search_escape(false) {
            return true;
        }
        if self.emoji_open {
            self.emoji_open = false;
            return true;
        }
        self.cancel_compose()
    }

    /// Abandon a reply or an edit in progress. Returns whether there was one.
    pub fn cancel_compose(&mut self) -> bool {
        let active = matches!(self.mode, Mode::Reply(_) | Mode::Edit { .. });
        if active {
            self.cancel();
        }
        active
    }

    /// Open or close the composer's emoji picker.
    pub fn toggle_emoji(&mut self) {
        self.emoji_open = !self.emoji_open;
        // The expanded description and the picker together would crowd a short window.
        if self.emoji_open {
            self.description_open = false;
        }
    }

    /// Show the open room's whole description in the header, or one line of it again. Whole, it
    /// takes the height the emoji picker or the search panel would.
    pub fn toggle_description(&mut self) {
        self.description_open = !self.description_open;
        if self.description_open {
            self.emoji_open = false;
            self.drop_search();
        }
    }

    /// Put `emoji` into the composer at the caret (in place of the selection) and give the
    /// composer back the focus; the picker stays open for more, as a person picks a few.
    pub fn insert_emoji(&mut self, emoji: &str) {
        if self.room().is_some_and(|r| r.send_block.is_some()) {
            return;
        }
        self.composer.insert(emoji);
        self.focus_composer();
    }

    /// Open or close the reaction picker on the message keyed `target`.
    pub fn toggle_picker(&mut self, target: &str) {
        self.picker = match &self.picker {
            Some(k) if k == target => None,
            _ if self.actionable().is_some() => Some(target.to_owned()),
            _ => None,
        };
    }

    /// React to the message keyed `target` with `emoji`; the same emoji as yours removes it.
    pub fn react(&mut self, target: &str, emoji: &str) {
        self.picker = None;
        let Some(room) = self.actionable() else {
            return;
        };
        let key = room.key.clone();
        match self.source {
            Source::Example => {
                if let Some(room) = self.room_mut() {
                    room.react(target, emoji);
                }
            }
            Source::Node(_) => self.emit(
                key,
                Action::React {
                    target: target.to_owned(),
                    emoji: emoji.to_owned(),
                },
            ),
        }
    }

    /// Stop the proof of work that would rejoin the open room; what waits for it is shown as not
    /// sent, with Retry.
    pub fn cancel_rejoin(&mut self) {
        if let Some(key) = self.room().map(|r| r.key.clone()) {
            self.emit(key, Action::CancelRejoin);
        }
    }

    /// Send a failed message or action in the open room again.
    pub fn retry(&mut self, entry: u64) {
        if let Some(key) = self.room().map(|r| r.key.clone()) {
            self.emit(key, Action::Retry { entry });
        }
    }

    /// Drop a failed message or action in the open room.
    pub fn discard(&mut self, entry: u64) {
        if let Some(key) = self.room().map(|r| r.key.clone()) {
            self.emit(key, Action::Discard { entry });
        }
    }

    /// Whether rooms can be created, joined and invited to: only rooms from the node.
    pub fn can_change_rooms(&self) -> bool {
        matches!(self.source, Source::Node(_))
    }

    /// Whether the rooms the user has are still being read or carried over, so an empty list
    /// does not mean there are none.
    pub fn looking_for_rooms(&self) -> bool {
        let arrived = self.list_arrived || self.source == Source::Node(LinkStatus::Live);
        self.can_change_rooms()
            && (!arrived || self.issues.older_rooms == crate::rooms::OlderRooms::Looking)
    }

    /// Open the create or join dialog, empty.
    pub fn open_dialog(&mut self, kind: DialogKind) {
        if !self.can_change_rooms() {
            return;
        }
        self.link_notice = None;
        self.cancel_short_resolve();
        self.form = Form {
            open: Some(kind),
            ..Form::default()
        };
        match kind {
            DialogKind::Create => self.form.name.focused = true,
            DialogKind::Join => self.form.code.focused = true,
            DialogKind::Import => self.form.token.focused = true,
        }
    }

    /// Open the info dialog of the member with `uid` in the open room.
    pub fn open_member(&mut self, uid: &str) {
        self.open_member_as(uid, None);
    }

    /// Open the dialog of the member with this full River id. Unlike [`Chat::open_member`] it
    /// shows exactly that member, whatever their `uid` label is shared with.
    pub fn open_member_full(&mut self, full_id: i64) {
        let Some(uid) = self
            .room()
            .and_then(|r| r.member_by_full_id(full_id))
            .map(|m| m.uid.clone())
        else {
            return;
        };
        self.open_member_as(&uid, Some(full_id));
    }

    fn open_member_as(&mut self, uid: &str, full: Option<i64>) {
        let found = self.room().and_then(|r| match full {
            Some(f) => r.member_by_full_id(f),
            None => r.member_by_uid(uid),
        });
        let Some(found) = found else {
            return;
        };
        let full = found.full_id;
        // Already open for this member: leave it as it is, so a nickname being typed stays.
        if self.member_modal.as_deref() == Some(uid) && self.member_modal_full == Some(full) {
            return;
        }
        // What else is open (opened from a message, which a dialog does not cover) closes.
        self.emoji_open = false;
        self.link_menu = None;
        self.notify_dialog = None;
        self.picker = None;
        let Some(member) = self.room().and_then(|r| r.member_by_full_id(full)) else {
            return;
        };
        // Your own dialog edits your nickname, starting from the one you chose; with none
        // chosen (the shown name is a stand-in) the field starts empty and ready to type.
        let mut edit = TextEdit::new(if member.claimed { &member.nickname } else { "" });
        edit.focused = member.id == self.room().map_or(0, |r| r.me);
        self.nickname = edit;
        self.nickname_error = None;
        self.deputy_confirm = None;
        self.clear_ban_confirm();
        self.details = None;
        self.member_modal = Some(uid.to_owned());
        self.member_modal_full = Some(full);
    }

    pub fn close_member(&mut self) {
        self.member_modal = None;
        self.member_modal_full = None;
        self.clear_ban_confirm();
        self.nickname_error = None;
        self.deputy_confirm = None;
    }

    /// Whether the open member dialog offers Ban for its member (the room's own gate).
    pub fn ban_allowed(&self) -> bool {
        let Some(uid) = self.member_modal.as_deref() else {
            return false;
        };
        self.room().is_some_and(|r| {
            r.member_by_uid(uid).is_some_and(|m| m.id != r.me)
                && r.ban_offers.get(uid) == Some(&model::BanOffer::Allowed)
        })
    }

    /// Ask to confirm banning the member in the open dialog. A room from the node is asked what
    /// the ban would do to its other bans (the room keeps a fixed number), and the confirmation
    /// waits for the answer.
    pub fn ask_ban(&mut self) {
        if !self.ban_allowed() {
            return;
        }
        self.ban_confirm = self.member_modal.clone();
        self.ban_seen = None;
        self.ban_changed = None;
        self.ban_room = self.room().map(|r| r.key.clone());
        if let (Some(uid), Some(key), Source::Node(_)) = (
            self.ban_confirm.clone(),
            self.ban_room.clone(),
            &self.source,
        ) {
            self.emit(key, Action::PreviewBan { target: uid });
        }
        self.settle_ban_confirm();
    }

    /// Close the ban confirmation, and tell the room it no longer needs to work out what the
    /// ban would do.
    pub(super) fn clear_ban_confirm(&mut self) {
        let was_open = self.ban_confirm.take().is_some();
        self.ban_seen = None;
        self.ban_changed = None;
        if let (true, Some(key), Source::Node(_)) = (was_open, self.ban_room.take(), &self.source) {
            self.emit(
                key,
                Action::PreviewBan {
                    target: String::new(),
                },
            );
        }
    }

    pub fn cancel_ban(&mut self) {
        self.clear_ban_confirm();
    }

    /// What the open confirmation knows of the ban's effect on the other bans: `None` until a
    /// room from the node has answered; example rooms have nothing to ask.
    pub fn ban_preview(&self) -> Option<&model::BanPreview> {
        let uid = self.ban_confirm.as_deref()?;
        self.room()?.ban_preview.get(uid)
    }

    /// Whether Confirm can be pressed: the answer is in (or there is nothing to ask) and the
    /// room would keep the ban.
    pub fn ban_ready(&self) -> bool {
        match (&self.source, self.ban_preview()) {
            (Source::Example, _) => true,
            (_, Some(p)) => !p.refused,
            (_, None) => false,
        }
    }

    /// After the rooms changed: if what the ban would do to the other bans is not what the
    /// person was shown, say so before anything is sent.
    pub(super) fn settle_ban_confirm(&mut self) {
        self.settle_ban_confirm_at(std::time::Instant::now());
    }

    /// [`Chat::settle_ban_confirm`] at `now`.
    pub fn settle_ban_confirm_at(&mut self, now_at: std::time::Instant) {
        if self.ban_confirm.is_none() {
            self.ban_seen = None;
            self.ban_changed = None;
            return;
        }
        let now = self.ban_preview().cloned();
        if self.ban_seen.is_some() && now != self.ban_seen {
            self.ban_changed = Some(now_at);
        }
        if now.is_some() {
            self.ban_seen = now;
        }
    }

    /// The confirmed ban goes to the node (rooms from the node), or is made in memory (example
    /// rooms), and the dialog closes, as the web UI's does. Nothing goes if the dialog no longer
    /// offers it. A ban that fails is said above the composer, with Retry and Discard.
    pub fn confirm_ban(&mut self) {
        self.confirm_ban_at(std::time::Instant::now());
    }

    /// How long changed text is on screen before a Confirm counts: a double click or a held key
    /// must not confirm what the person has not had time to read.
    pub const BAN_READ_TIME: std::time::Duration = std::time::Duration::from_millis(400);

    /// [`Chat::confirm_ban`] at `now`.
    pub fn confirm_ban_at(&mut self, now: std::time::Instant) {
        let Some(uid) = self.ban_confirm.clone() else {
            return;
        };
        if self.member_modal.as_deref() != Some(uid.as_str())
            || !self.ban_allowed()
            || !self.ban_ready()
        {
            if self.member_modal.as_deref() != Some(uid.as_str()) {
                self.clear_ban_confirm();
            }
            return;
        }
        // What the ban does to the other bans is not what the person was shown: the new text
        // is shown, and a press before it has been on screen for [`Chat::BAN_READ_TIME`] is
        // ignored instead of sending.
        if let Some(since) = self.ban_changed
            && now.saturating_duration_since(since) < Chat::BAN_READ_TIME
        {
            return;
        }
        self.clear_ban_confirm();
        let Some(key) = self.room().map(|r| r.key.clone()) else {
            return;
        };
        match self.source {
            Source::Example => {
                if let Some(r) = self.room_mut() {
                    r.members.retain(|m| m.uid != uid);
                }
            }
            Source::Node(_) => self.emit(key, Action::Ban { target: uid }),
        }
        self.close_member();
    }

    /// What the open member dialog offers about making this member your deputy, and what stops
    /// it now: the offer (as the web UI's deputy button decides it), then why it can't be used
    /// yet, if it can't.
    pub fn deputy_offer(&self) -> Option<(member_modal::DeputyOffer, Option<String>)> {
        let room = self.room()?;
        let m = room.member_by_uid(self.member_modal.as_deref()?)?;
        let offer = member_modal::deputy_offer(room, m)?;
        let sending = room
            .deputy_changes
            .iter()
            .any(|c| c.uid == m.uid && c.pending.failed.is_none());
        let why = if sending {
            Some("Sending\u{2026}".to_owned())
        } else if let Some(block) = &room.deputy_block {
            Some(block.clone())
        } else if offer == member_modal::DeputyOffer::Deputize && room.deputies_full {
            Some(crate::rooms::outbox::too_many_deputies())
        } else if offer == member_modal::DeputyOffer::Deputize {
            room.deputy_grant_block.clone()
        } else {
            None
        };
        Some((offer, why))
    }

    /// Ask to confirm making the member in the open dialog your deputy, or ending that.
    pub fn ask_deputy(&mut self) {
        if let Some(uid) = self.member_modal.clone()
            && let Some((offer, None)) = self.deputy_offer()
        {
            self.deputy_confirm = Some((uid, offer == member_modal::DeputyOffer::Deputize));
        }
    }

    /// Back out of the confirmation.
    pub fn cancel_deputy(&mut self) {
        self.deputy_confirm = None;
    }

    /// The confirmed change goes to the node (rooms from the node), or is made in memory
    /// (example rooms). Nothing goes if it is no longer what the dialog offers.
    pub fn confirm_deputy(&mut self) {
        let Some((uid, grant)) = self.deputy_confirm.take() else {
            return;
        };
        if self.member_modal.as_deref() != Some(uid.as_str()) {
            return;
        }
        let offered = match self.deputy_offer() {
            Some((offer, None)) => offer == member_modal::DeputyOffer::Deputize,
            _ => return,
        };
        if offered != grant {
            return;
        }
        let Some(key) = self.room().map(|r| r.key.clone()) else {
            return;
        };
        match self.source {
            Source::Example => {
                if let Some(m) = self
                    .room_mut()
                    .and_then(|r| r.members.iter_mut().find(|m| m.uid == uid))
                {
                    m.my_deputy = grant;
                }
            }
            Source::Node(_) => self.emit(key, Action::SetDeputy { target: uid, grant }),
        }
    }

    /// Try the deputy change of the open member that failed again, or drop it.
    pub fn retry_deputy(&mut self) {
        if let Some(entry) = self.deputy_change_entry() {
            self.retry(entry);
        }
    }

    pub fn discard_deputy(&mut self) {
        if let Some(entry) = self.deputy_change_entry() {
            self.discard(entry);
        }
    }

    fn deputy_change_entry(&self) -> Option<u64> {
        let uid = self.member_modal.as_deref()?;
        self.room()?
            .deputy_changes
            .iter()
            .find(|c| c.uid == uid)
            .map(|c| c.pending.entry)
    }

    /// Whether the open member dialog is yours.
    pub fn member_modal_is_me(&self) -> bool {
        self.room().is_some_and(|r| {
            self.member_modal
                .as_deref()
                .and_then(|uid| r.member_by_uid(uid))
                .is_some_and(|m| m.id == r.me)
        })
    }

    /// Why the nickname typed can't be saved, as the field is typed in: too long for the room,
    /// characters that don't show, or a name another current member uses. Nothing typed is not a
    /// problem yet, only on Save.
    pub fn nickname_problem(&self) -> Option<String> {
        let typed = self.nickname.text.trim();
        let room = self.room()?;
        if typed.is_empty() {
            return None;
        }
        crate::rooms::outbox::nickname_refusal_in(typed, room.nickname_limit)
            .or_else(|| name_tags::rename_refusal(typed, room))
    }

    /// Save the nickname typed as yours. What can't be used is said in the dialog, which stays
    /// open; the same name closes it; otherwise the change goes to the node (rooms from the
    /// node), and the dialog shows it on its way, or changes it in memory (example rooms).
    pub fn submit_nickname(&mut self) {
        if !self.member_modal_is_me() {
            return;
        }
        let Some(room) = self.room() else {
            return;
        };
        // The dialog says why, and Save is disabled.
        if room.send_block.is_some() || room.nickname_block.is_some() {
            return;
        }
        // One change at a time: wait for the node to take or refuse the last.
        if room
            .own_nickname
            .as_ref()
            .is_some_and(|p| p.failed.is_none())
        {
            return;
        }
        let typed = self.nickname.text.trim().to_owned();
        let refusal = crate::rooms::outbox::nickname_refusal_in(&typed, room.nickname_limit)
            .or_else(|| name_tags::rename_refusal(&typed, room));
        let key = room.key.clone();
        let me = room.me;
        // The name is compared as it is shown (the web UI's sanitiser, which also collapses
        // runs of spaces), so "Bob  Smith" is the name "Bob Smith" already is.
        let shown = visual_fold::sanitize_display_name(&typed);
        let same = room
            .member(me)
            .is_some_and(|m| m.claimed && m.nickname == shown);
        if refusal.is_some() {
            self.nickname_error = refusal;
            return;
        }
        self.nickname_error = None;
        if same {
            self.close_member();
            return;
        }
        // A new name is not the one the user joined with: nothing left to say about that one.
        self.forget_join_name(&key);
        match self.source {
            Source::Example => {
                if let Some(r) = self.room_mut()
                    && let Some(m) = r.members.iter_mut().find(|m| m.id == me)
                {
                    m.nickname = typed;
                    m.claimed = true;
                    m.named = true;
                    name_tags::tag_members(&mut r.members);
                }
                self.close_member();
            }
            Source::Node(_) => self.emit(key, Action::SetNickname { nickname: typed }),
        }
    }

    /// Try the nickname change that failed again.
    pub fn retry_nickname(&mut self) {
        if let Some(entry) = self
            .room()
            .and_then(|r| r.own_nickname.as_ref())
            .map(|p| p.entry)
        {
            self.retry(entry);
        }
    }

    /// Drop the nickname change that failed.
    pub fn discard_nickname(&mut self) {
        if let Some(entry) = self
            .room()
            .and_then(|r| r.own_nickname.as_ref())
            .map(|p| p.entry)
        {
            self.discard(entry);
        }
    }

    pub fn close_dialog(&mut self) {
        self.cancel_short_resolve();
        self.form = Form::default();
    }

    fn cancel_short_resolve(&mut self) {
        if matches!(
            self.form.short_resolve,
            Some((_, ShortLinkState::Resolving))
        ) {
            self.emit(String::new(), Action::CancelShortLink);
        }
        if self.form.short_resolve.take().is_some() {
            self.form.error = None;
        }
    }

    fn find_room_for_target(&self, target: &river_link::RoomTarget) -> Option<&Room> {
        self.rooms.iter().find(|r| {
            let Ok(bytes) = bs58::decode(&r.key).into_vec() else {
                return false;
            };
            let Ok(arr): Result<[u8; 32], _> = bytes.try_into() else {
                return false;
            };
            ed25519_dalek::VerifyingKey::from_bytes(&arr).is_ok_and(|vk| target.matches_owner(&vk))
        })
    }

    fn find_room_for_link(&self, target: &str) -> Option<&Room> {
        river_link::RoomTarget::parse(target)
            .ok()
            .and_then(|t| self.find_room_for_target(&t))
    }

    fn clear_menus_for_link(&mut self) {
        self.link_menu = None;
        self.room_menu = None;
        self.picker = None;
    }

    /// Dismiss open panels and dialogs before navigating to a room or opening the Join dialog
    /// from an in-app River link (`open_river_link`). Settings, details, and dialogs follow their
    /// standard close paths (preserving per-room composer drafts; discarding unsubmitted form
    /// fields when replacing a dialog).
    fn clear_overlays_for_link(&mut self) {
        self.clear_menus_for_link();
        self.link_notice = None;
        self.emoji_open = false;
        self.drop_search();
        self.close_member_search();
        self.close_details();
        self.close_member();
        self.clear_ban_confirm();
        // Plain modal/popover flags with no close side effects.
        self.deputy_confirm = None;
        self.close_notify_dialog();
        self.close_export();
        self.dm_purge_cancel();
        self.status.open = false;
        self.node.form = None;
        if self.settings.open {
            // Avoid restoring focus to the room composer right before opening another target.
            self.settings.restore_composer = false;
            self.close_settings();
        }
        self.close_discover();
        self.close_message_history();
        self.close_switcher();
        self.close_shortcuts();
        self.members_overlay = false;
        self.close_invite_picker();
        self.close_dialog();
    }

    /// Handle any recognised River room or invitation link in-app (valid, invalid, or
    /// example-mode). Returns `true` for every recognised River link so none falls back to the
    /// browser, or `false` when `url` is not a River room/invitation link.
    pub fn open_river_link(&mut self, url: &str) -> bool {
        use river_link::RiverLink;
        let Some(link) = river_link::parse_river_link(url) else {
            return false;
        };
        match link {
            RiverLink::InvalidRoom(why) => {
                self.clear_menus_for_link();
                self.link_notice = Some(("Invalid room link", why));
                true
            }
            RiverLink::Invitation(invite_link) => {
                if !self.can_change_rooms() {
                    self.clear_menus_for_link();
                    self.link_notice = Some((
                        "Can't accept invitation right now",
                        "Connect River Desktop to Freenet to accept an invitation link.".to_owned(),
                    ));
                    return true;
                }
                self.clear_overlays_for_link();
                self.open_dialog(DialogKind::Join);
                self.form.code.replace_text(&invite_link);
                self.form.code.focused = false;
                self.join_code_edited();
                true
            }
            RiverLink::Room(target) => {
                if let Some(key) = self.find_room_for_target(&target).map(|r| r.key.clone()) {
                    self.clear_overlays_for_link();
                    self.open_room(&key);
                    return true;
                }
                if !self.can_change_rooms() {
                    self.clear_menus_for_link();
                    self.link_notice = Some((
                        "Can't join rooms right now",
                        "Connect River Desktop to Freenet to open a link to a new room.".to_owned(),
                    ));
                    return true;
                }
                self.clear_overlays_for_link();
                let link = details::public_room_link(&target.as_param());
                self.open_dialog(DialogKind::Join);
                self.form.code.replace_text(&link);
                self.form.code.focused = false;
                self.form.nickname.focused = true;
                self.join_code_edited();
                true
            }
        }
    }

    /// Take the result of an in-app short room handle lookup started by the join dialog.
    pub fn apply_short_link(
        &mut self,
        handle: [u8; 16],
        result: Result<ed25519_dalek::VerifyingKey, String>,
    ) {
        if self.form.open != Some(DialogKind::Join) {
            return;
        }
        let Some((pending, ShortLinkState::Resolving)) = &self.form.short_resolve else {
            return;
        };
        if pending.0 != handle {
            return;
        }
        let handle = *pending;
        match result {
            Ok(owner_vk) => {
                self.form.short_resolve = Some((handle, ShortLinkState::Resolved(owner_vk)));
                self.form.error = None;
                let owner_b58 = bs58::encode(owner_vk.as_bytes()).into_string();
                let known_name = self
                    .rooms
                    .iter()
                    .find(|r| r.key == owner_b58)
                    .map(|r| r.name.clone());
                if let JoinPreview::RoomLink { name, .. } = &mut self.form.join {
                    *name = known_name;
                }
            }
            Err(why) => {
                self.form.short_resolve = Some((handle, ShortLinkState::Failed(why.clone())));
                self.form.error = Some(why);
            }
        }
    }

    /// Retry resolving a failed short room link in the join dialog.
    pub fn retry_short_link(&mut self) {
        if self.form.open != Some(DialogKind::Join) {
            return;
        }
        let Some((handle, ShortLinkState::Failed(_))) = &self.form.short_resolve else {
            return;
        };
        let handle = *handle;
        self.form.short_resolve = Some((handle, ShortLinkState::Resolving));
        self.form.error = None;
        self.emit(String::new(), Action::ResolveShortLink { handle: handle.0 });
    }

    /// Create the room the dialog describes. What can't be used is said in the dialog, which
    /// stays open; otherwise it closes and the room's progress shows in the room list.
    pub fn submit_create(&mut self) {
        let name = self.form.name.text.trim().to_owned();
        let nickname = self.form.nickname.text.trim().to_owned();
        if let Some(why) = crate::rooms::create::create_refusal(&name, &nickname) {
            self.form.error = Some(why);
            return;
        }
        let private = self.form.private;
        let anyone_can_join = self.form.anyone_can_join && !private;
        // An open room is asked about first, with what an unwatched one risks. While the question
        // shows, only its own button creates the room: Enter in a field does nothing more.
        if anyone_can_join {
            self.form.confirming_open = true;
            return;
        }
        self.create_now(name, nickname, private, false, false);
    }

    /// The owner confirmed creating a room anyone can join ("Create room anyone can join").
    pub fn confirm_create_open(&mut self) {
        if !(self.form.confirming_open && self.form.anyone_can_join && !self.form.private) {
            return;
        }
        let name = self.form.name.text.trim().to_owned();
        let nickname = self.form.nickname.text.trim().to_owned();
        if let Some(why) = crate::rooms::create::create_refusal(&name, &nickname) {
            self.form.confirming_open = false;
            self.form.error = Some(why);
            return;
        }
        let list_in_discover = self.form.list_in_discover;
        self.create_now(name, nickname, false, true, list_in_discover);
    }

    fn create_now(
        &mut self,
        name: String,
        nickname: String,
        private: bool,
        anyone_can_join: bool,
        list_in_discover: bool,
    ) {
        self.close_dialog();
        self.emit(
            String::new(),
            Action::CreateRoom {
                name,
                nickname,
                private,
                anyone_can_join,
                list_in_discover: list_in_discover && anyone_can_join && !private,
            },
        );
    }

    /// Tick or untick "Private room" in the create dialog. A private room cannot be opened to
    /// anyone, so ticking it clears "Anyone can join", as in the web UI.
    pub fn toggle_create_private(&mut self) {
        self.form.private = !self.form.private;
        if self.form.private {
            self.form.anyone_can_join = false;
            self.form.list_in_discover = false;
            self.form.confirming_open = false;
        }
    }

    /// Tick or untick "Anyone can join" in the create dialog. Unticking withdraws the question.
    pub fn toggle_create_anyone_can_join(&mut self) {
        if self.form.private {
            return;
        }
        self.form.anyone_can_join = !self.form.anyone_can_join;
        if !self.form.anyone_can_join {
            self.form.list_in_discover = false;
            self.form.confirming_open = false;
        }
    }

    /// Tick or untick "List in Discover" in the create dialog (only when public and open).
    pub fn toggle_create_list_in_discover(&mut self) {
        if self.form.private || !self.form.anyone_can_join {
            return;
        }
        self.form.list_in_discover = !self.form.list_in_discover;
    }

    /// Back from the open-room confirmation: nothing is created.
    pub fn back_from_open_confirm(&mut self) {
        self.form.confirming_open = false;
    }

    /// What the join dialog says of an invitation to the room keyed `room`, given the room list:
    /// a room you are a current member of, a listed room you are not (banned, or no longer in
    /// its member list), or a new one. Whether the room has you is the room's own answer
    /// ([`Room::not_member`]); a hold on sending for another reason does not make it not yours.
    fn join_preview_for(&self, room: String) -> JoinPreview {
        match self.rooms.iter().find(|r| r.key == room) {
            Some(known) if known.not_member => JoinPreview::Have {
                name: known.name.clone(),
                room,
            },
            Some(known) => JoinPreview::Member {
                name: known.name.clone(),
                room,
            },
            None => JoinPreview::New { room },
        }
    }

    fn room_link_preview(&mut self, target: String) -> JoinPreview {
        // A nickname generated for an invitation pasted before is not this join's: the link's
        // is generated from the key the join makes, unless one is typed (the web UI's default).
        if self.form.nickname.text == self.form.generated_nickname {
            self.form.nickname.replace_text("");
            self.form.generated_nickname.clear();
        }
        self.cancel_short_resolve();
        let parsed = match river_link::RoomTarget::parse(&target) {
            Ok(parsed) => parsed,
            Err(why) => return JoinPreview::Refused(why),
        };
        let known_name = self.find_room_for_target(&parsed).map(|r| r.name.clone());
        if known_name.is_none()
            && let river_link::RoomTarget::Handle(handle) = parsed
        {
            self.form.short_resolve = Some((handle, ShortLinkState::Resolving));
            self.emit(String::new(), Action::ResolveShortLink { handle: handle.0 });
        }
        JoinPreview::RoomLink {
            name: known_name,
            target,
        }
    }

    /// The code in the join dialog was edited: decide what it is, and offer the nickname the
    /// invitation's key gives (as the web UI does), unless one was typed.
    pub fn join_code_edited(&mut self) {
        use std::hash::{Hash, Hasher};
        let text = self.form.code.text.trim();
        if text.is_empty() {
            self.cancel_short_resolve();
            self.form.join = JoinPreview::Empty;
            self.form.decoded_hash = None;
            self.form.decoded_room = None;
            self.form.error = None;
            return;
        }
        // Decoding costs more the longer the paste: do it once per distinct text.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        let hash = hasher.finish();
        if self.form.decoded_hash == Some(hash) {
            return;
        }
        self.form.decoded_hash = Some(hash);
        self.form.decoded_room = None;
        self.form.error = None;
        let invitation = match crate::rooms::create::decode_invitation(&self.form.code.text) {
            Ok(i) => i,
            Err(why) => {
                self.form.join = match crate::rooms::create::room_link_target(&self.form.code.text)
                {
                    Some(target) => self.room_link_preview(target),
                    None => {
                        self.cancel_short_resolve();
                        JoinPreview::Refused(why)
                    }
                };
                return;
            }
        };
        self.cancel_short_resolve();
        let room = bs58::encode(invitation.room.to_bytes()).into_string();
        self.form.decoded_room = Some(room.clone());
        if self.rooms.iter().any(|r| r.key == room) {
            self.form.join = self.join_preview_for(room);
            return;
        }
        let generated =
            visual_fold::generate_default_nickname(&invitation.invitee.member.member_vk);
        let untouched = self.form.nickname.text.trim().is_empty()
            || self.form.nickname.text == self.form.generated_nickname;
        if untouched {
            self.form.nickname.replace_text(&generated);
            self.form.generated_nickname = generated;
        }
        self.form.join = JoinPreview::New { room };
    }

    /// Join the room the pasted invite code or link invites to; or, for a room the user is in
    /// already, open it.
    pub fn submit_join(&mut self) {
        if let Some(id) = self.form.rejoin {
            let nickname = self.form.nickname.text.trim().to_owned();
            if let Some(why) = crate::rooms::create::join_refusal(&nickname) {
                self.form.error = Some(why);
                return;
            }
            self.close_dialog();
            self.emit(String::new(), Action::JoinAs { id, nickname });
            return;
        }
        let invitation = match crate::rooms::create::decode_invitation(&self.form.code.text) {
            Ok(i) => i,
            Err(why) => {
                // A room link: a room in the list opens (matching either its full key or its
                // short handle); another named by its key or resolved short handle is joined here.
                if let Some(target) = crate::rooms::create::room_link_target(&self.form.code.text) {
                    if let Some(existing) = self.find_room_for_link(&target).map(|r| r.key.clone())
                    {
                        self.close_dialog();
                        self.open_room(&existing);
                        return;
                    }
                    let resolved_room = crate::rooms::create::room_link_key(&target).or(
                        match (
                            river_link::RoomTarget::parse(&target),
                            &self.form.short_resolve,
                        ) {
                            (
                                Ok(river_link::RoomTarget::Handle(target_handle)),
                                Some((resolved_handle, ShortLinkState::Resolved(vk))),
                            ) if *resolved_handle == target_handle => Some(*vk),
                            _ => None,
                        },
                    );
                    if let Some(room) = resolved_room {
                        let typed = self.form.nickname.text.trim().to_owned();
                        let nickname = (!typed.is_empty()).then_some(typed);
                        if let Some(why) = nickname
                            .as_deref()
                            .and_then(crate::rooms::create::join_refusal)
                        {
                            self.form.error = Some(why);
                            return;
                        }
                        self.close_dialog();
                        self.emit(String::new(), Action::JoinByLink { room, nickname });
                    } else if matches!(
                        self.form.short_resolve,
                        Some((_, ShortLinkState::Failed(_)))
                    ) {
                        self.retry_short_link();
                    } else if !matches!(
                        self.form.short_resolve,
                        Some((_, ShortLinkState::Resolving))
                    ) {
                        self.form.join = self.room_link_preview(target);
                    }
                    return;
                }
                self.form.error = Some(why);
                return;
            }
        };
        let room = bs58::encode(invitation.room.to_bytes()).into_string();
        // A room in the list is opened, not joined again, whether or not this computer's key is
        // a current member of it: the invitation is not used over a room this app already has.
        if self.rooms.iter().any(|r| r.key == room) {
            self.close_dialog();
            self.select(&room);
            return;
        }
        let nickname = self.form.nickname.text.trim().to_owned();
        if let Some(why) = crate::rooms::create::join_refusal(&nickname) {
            self.form.error = Some(why);
            return;
        }
        let code = river_core::invitation::invitation_text_from_paste(&self.form.code.text);
        // The paste box held a credential: it is emptied with the rest of the form.
        self.close_dialog();
        self.emit(
            String::new(),
            Action::Join {
                code: crate::rooms::InviteCode(code),
                nickname,
            },
        );
    }

    /// Take where creates and joins stand. One that finished opens its room once the room is
    /// in the list.
    pub fn show_work(&mut self, work: Vec<WorkView>) {
        for w in &work {
            if let WorkState::Done { room } = &w.state
                && self.opened.insert(w.id)
            {
                // A join (not a create) checks the name it joined with once its members are
                // known (freenet/river#1213).
                // A join into a room the user was already a member of keeps the name the room
                // held, which this join did not choose. A rejoin never shows an older banner.
                if w.room.is_some() && !w.joined_existing {
                    self.join_name_notices.remove(room);
                    self.join_name_pending.insert(room.clone());
                }
                if self.rooms.iter().any(|r| &r.key == room) {
                    self.select(room);
                } else {
                    self.open_when_shown = Some(room.clone());
                }
            }
        }
        // A join whose name is taken goes back to the name prompt, once each time it is refused
        // and not over a dialog that is open; its row offers the prompt as well.
        let refused = |w: &WorkView| matches!(w.state, WorkState::NameTaken { .. });
        let newly = work
            .iter()
            .find(|w| refused(w) && !self.work.iter().any(|old| old.id == w.id && refused(old)))
            .map(|w| w.id);
        self.work = work;
        if let Some(id) = self.form.rejoin
            && !self.work.iter().any(|w| w.id == id && refused(w))
        {
            self.close_dialog();
        }
        if let Some(id) = newly
            && self.form.open.is_none()
        {
            self.ask_join_name(id);
        }
        self.check_join_names();
    }

    /// Ask for another nickname for the join `id`, whose nickname a member of the room uses.
    pub fn ask_join_name(&mut self, id: u64) {
        let Some(nickname) = self.work.iter().find_map(|w| match &w.state {
            WorkState::NameTaken { nickname, .. } if w.id == id => Some(nickname.clone()),
            _ => None,
        }) else {
            return;
        };
        self.open_dialog(DialogKind::Join);
        if self.form.open != Some(DialogKind::Join) {
            return;
        }
        self.form.rejoin = Some(id);
        self.form.code.focused = false;
        self.form.nickname.replace_text(&nickname);
        self.form.nickname.focused = true;
    }

    pub fn retry_work(&mut self, id: u64) {
        self.emit(String::new(), Action::RetryWork { id });
    }

    pub fn dismiss_work(&mut self, id: u64) {
        self.work.retain(|w| w.id != id);
        self.emit(String::new(), Action::DismissWork { id });
    }

    /// Make an invitation to the open room; its link is copied when it comes back.
    pub fn invite(&mut self) {
        if !self.can_change_rooms() {
            return;
        }
        let Some(key) = self.room().map(|r| r.key.clone()) else {
            return;
        };
        self.invite = Some((key.clone(), InviteState::Making));
        self.emit(key, Action::Invite);
    }

    /// The invitation for the room keyed `room` came back. True when its link is to be copied.
    pub fn invitation_made(&mut self, room: String, link: Result<String, String>) -> bool {
        let copied = link.is_ok();
        self.invite = Some((
            room,
            match link {
                Ok(l) => InviteState::Copied(l),
                Err(why) => InviteState::Failed(why),
            },
        ));
        copied
    }

    /// The message to send with the open room's invitation, if one was made there: the web UI's
    /// ([`crate::rooms::create::invitation_message`]), naming the room.
    pub fn invite_message(&self) -> Option<String> {
        let InviteState::Copied(link) = self.open_invite()? else {
            return None;
        };
        let name = self.room().map(|r| r.name.as_str()).unwrap_or_default();
        Some(crate::rooms::create::invitation_message(name, link))
    }

    /// The invitation for the open room, if one was asked for there.
    pub fn open_invite(&self) -> Option<&InviteState> {
        let (room, state) = self.invite.as_ref()?;
        (self.room().map(|r| &r.key) == Some(room)).then_some(state)
    }

    /// Show or hide the members panel, in the layout the window is in now.
    pub fn toggle_members(&mut self, narrow: bool) {
        let open = if narrow {
            &mut self.members_overlay
        } else {
            &mut self.members_open
        };
        *open = !*open;
    }

    /// Whether the members panel shows, in a window that is `narrow` or not.
    pub fn members_shown(&self, narrow: bool) -> bool {
        if narrow {
            self.members_overlay
        } else {
            self.members_open
        }
    }
}

/// Empties a box whose text was just sent, and drops a direction Ctrl+Shift forced on it (Rune
/// runs that chord on Windows when a right-to-left layout is installed), so the next message
/// starts in its natural direction. freenet/river#955.
pub(crate) fn clear_sent(edit: &mut rune::TextEdit) {
    edit.clear();
    edit.clear_dir();
}

#[cfg(test)]
mod state_tests {
    use super::*;

    fn counts(c: &Chat) -> Vec<usize> {
        c.rooms().iter().map(|r| r.messages.len()).collect()
    }

    #[test]
    fn selecting_marks_the_room_read() {
        let mut chat = Chat::example();
        let i = chat
            .rooms()
            .iter()
            .position(|r| r.unread > 0)
            .expect("the example has an unread room");
        let key = chat.rooms()[i].key.clone();
        chat.select(&key);
        assert_eq!(chat.room().unwrap().key, key);
        assert_eq!(chat.rooms()[i].unread, 0);
        chat.select("no-such-room");
        assert_eq!(chat.room().unwrap().key, key);
    }

    #[test]
    fn the_first_room_opens_read() {
        let mut data = example::data();
        data.rooms[0].unread = 3;
        let first = data.rooms[0].key.clone();
        let chat = Chat::new(Source::Example, data.rooms, 0, 0, 0);
        assert_eq!(chat.room().unwrap().key, first);
        assert_eq!(chat.room().unwrap().unread, 0);
    }

    #[test]
    fn the_open_room_is_kept_by_key_when_rooms_move() {
        let mut chat = Chat::example();
        chat.select(example::PRIVATE_ROOM);
        chat.edit_rooms(|rooms| rooms.reverse());
        assert_eq!(chat.room().unwrap().key, example::PRIVATE_ROOM);
    }

    #[test]
    fn removing_the_open_room_opens_the_first_one() {
        let mut chat = Chat::example();
        chat.select(example::PRIVATE_ROOM);
        chat.composer.replace_text("typed in the room that goes");
        chat.edit_rooms(|rooms| {
            rooms.retain(|r| r.key != example::PRIVATE_ROOM);
            rooms.rotate_left(1);
            rooms[0].unread = 2;
        });
        let first = chat.rooms()[0].key.clone();
        assert_eq!(chat.room().unwrap().key, first);
        assert_eq!(chat.room().unwrap().unread, 0);
        // The gone room's draft does not follow into the room that opened.
        assert_eq!(chat.composer.text, "");
        chat.composer.replace_text("hello");
        assert!(chat.send());
        assert_eq!(chat.room().unwrap().last_message().unwrap().text, "hello");
    }

    #[test]
    fn with_no_rooms_nothing_is_open_until_rooms_arrive() {
        let mut chat = Chat::new(Source::Example, Vec::new(), 0, 0, 0);
        assert!(chat.room().is_none());
        // Text in the composer, so only the missing room can stop the send.
        chat.composer.replace_text("into the void");
        assert!(!chat.send());
        chat.set_rooms(example::data().rooms);
        assert!(chat.room().is_some());
        assert!(chat.send());
    }

    #[test]
    fn a_reload_through_an_empty_list_keeps_drafts_and_marks_the_open_room_read() {
        let mut chat = Chat::example();
        let a = chat.room().unwrap().key.clone();
        let b = example::PRIVATE_ROOM;
        chat.composer.replace_text("draft in A");
        chat.select(b);
        chat.composer.replace_text("draft in B");
        chat.composer.focused = true;
        chat.set_rooms(Vec::new());
        assert!(chat.room().is_none());
        assert_eq!(chat.composer.text, "");
        let mut rooms = example::data().rooms;
        for r in &mut rooms {
            r.unread = r.from_others().min(1);
        }
        chat.set_rooms(rooms);
        // The room that was open reopens, read, with its draft, and does not take focus.
        assert_eq!(chat.room().unwrap().key, b);
        assert_eq!(chat.room().unwrap().unread, 0);
        assert_eq!(chat.composer.text, "draft in B");
        assert!(!chat.composer.focused);
        chat.select(&a);
        assert_eq!(chat.composer.text, "draft in A");
    }

    #[test]
    fn a_list_that_refills_in_steps_keeps_every_draft() {
        let mut chat = Chat::example();
        let all = example::data().rooms;
        let b = example::PRIVATE_ROOM;
        chat.select(b);
        chat.composer.replace_text("draft in B");
        chat.composer.focused = true;
        chat.set_rooms(Vec::new());
        // First only the other rooms come back, then B too.
        chat.set_rooms(all.iter().filter(|r| r.key != b).cloned().collect());
        assert_ne!(chat.room().unwrap().key, b);
        assert_eq!(chat.composer.text, "");
        chat.set_rooms(all);
        chat.select(b);
        assert_eq!(chat.composer.text, "draft in B");
        assert!(!chat.composer.focused);
    }

    #[test]
    fn each_room_keeps_its_own_draft() {
        let mut chat = Chat::example();
        let a = chat.room().unwrap().key.clone();
        let b = example::PRIVATE_ROOM;
        chat.composer.replace_text("for A");
        chat.select(b);
        assert_eq!(chat.composer.text, "");
        // B's own text goes to B, and A's draft goes nowhere.
        chat.composer.replace_text("for B");
        let before = counts(&chat);
        assert!(chat.send());
        let after = counts(&chat);
        let bi = chat.rooms().iter().position(|r| r.key == b).unwrap();
        for (i, (x, y)) in before.iter().zip(&after).enumerate() {
            assert_eq!(*y, x + usize::from(i == bi));
        }
        assert_eq!(chat.room().unwrap().last_message().unwrap().text, "for B");
        chat.select(&a);
        assert_eq!(chat.composer.text, "for A");
        assert!(!chat.composer.focused);
    }

    #[test]
    fn example_unread_counts_are_possible() {
        for room in Chat::example().rooms() {
            assert!(room.unread <= room.from_others(), "{}", room.key);
        }
    }

    #[test]
    fn blank_messages_are_not_sent() {
        let mut chat = Chat::example();
        let before = chat.room().unwrap().messages.len();
        chat.composer.replace_text("   \n ");
        assert!(!chat.send());
        assert_eq!(chat.room().unwrap().messages.len(), before);
    }

    fn done(id: u64, room: &str) -> Vec<WorkView> {
        vec![WorkView {
            id,
            what: String::new(),
            room: None,
            joined_existing: false,
            state: WorkState::Done { room: room.into() },
        }]
    }

    #[test]
    fn a_room_just_created_or_joined_opens_once_it_is_in_the_list_and_only_once() {
        let target = example::PRIVATE_ROOM;
        let without: Vec<Room> = example::data()
            .rooms
            .into_iter()
            .filter(|r| r.key != target)
            .collect();
        let mut chat = Chat::new(Source::Node(LinkStatus::Live), Vec::new(), 0, 0, 0);
        chat.show_node_rooms(without.clone(), None, LinkStatus::Live, 0);
        let first = chat.room().unwrap().key.clone();
        // Finished before the list has it: opens when it arrives.
        chat.show_work(done(1, target));
        assert_eq!(chat.room().unwrap().key, first);
        chat.show_node_rooms(example::data().rooms, None, LinkStatus::Live, 0);
        assert_eq!(chat.room().unwrap().key, target);
        // The same report again does not take the user back to it.
        chat.select(&first);
        chat.show_work(done(1, target));
        chat.show_node_rooms(example::data().rooms, None, LinkStatus::Live, 0);
        assert_eq!(chat.room().unwrap().key, first);
        // Finished with the room already listed: opens at once.
        chat.show_work(done(2, target));
        assert_eq!(chat.room().unwrap().key, target);
    }

    /// An invite code is a credential: a command carrying one never prints it.
    #[test]
    fn a_join_command_does_not_print_its_invite_code() {
        let command = Command {
            room: String::new(),
            action: Action::Join {
                code: crate::rooms::InviteCode("SECRETCODE".into()),
                nickname: "Bea".into(),
            },
        };
        let shown = format!("{command:?}");
        assert!(!shown.contains("SECRETCODE"), "{shown}");
    }

    /// The background work is told which room the window shows (freenet/river#971): the one
    /// open when the hook is set, then each room opened, and not the same room again.
    #[test]
    fn the_view_hook_hears_each_room_opened() {
        let mut chat = Chat::example();
        let heard = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let first = chat.room().unwrap().key.clone();
        let other = chat
            .rooms
            .iter()
            .find(|r| r.key != first)
            .unwrap()
            .key
            .clone();
        let log = heard.clone();
        chat.set_view_hook(Box::new(move |k| log.borrow_mut().push(k.to_owned())));
        chat.select(&first);
        chat.select(&other);
        assert_eq!(*heard.borrow(), [first, other]);
        assert!(chat.outgoing.is_empty(), "not a command the user sent");
    }

    #[test]
    fn example_rooms_cannot_be_created_joined_or_invited_to() {
        let mut chat = Chat::example();
        chat.open_dialog(DialogKind::Create);
        assert!(chat.form.open.is_none());
        chat.invite();
        assert!(chat.outgoing.is_empty() && chat.invite.is_none());
    }

    #[test]
    fn an_invitation_shows_only_in_the_room_it_was_made_for() {
        let mut chat = Chat::new(
            Source::Node(LinkStatus::Live),
            example::data().rooms,
            0,
            0,
            0,
        );
        let open = chat.room().unwrap().key.clone();
        chat.invite();
        assert_eq!(chat.open_invite(), Some(&InviteState::Making));
        assert!(chat.invitation_made(open.clone(), Ok("link".into())));
        assert_eq!(
            chat.open_invite(),
            Some(&InviteState::Copied("link".into()))
        );
        chat.select(example::PRIVATE_ROOM);
        assert_eq!(chat.open_invite(), None);
        assert!(!chat.invitation_made(open, Err("no".into())));
    }
}
