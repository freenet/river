//! The Discover rooms dialog (freenet/river#1091): the public rooms Atlas lists, as the web UI's
//! Discover view shows them (`ui/src/components/discover.rs`), opened from the button beside
//! "Create room" in the room list's heading, where the web UI puts it.
//!
//! What each state of the index shows, how the search box and tag chips narrow the list, and
//! how Atlas's text is attributed are the web UI's own rules, shared through
//! [`river_discover::view`]. The index is read by [`crate::discover::Reader`] behind a
//! [`DiscoverHost`]; this module holds what the dialog shows and what a press does.
//!
//! # Where it differs from the web UI, and why
//!
//! - **A dialog, not the main pane.** Every other surface of this kind here (Settings, the
//!   overview, the switcher) is a dialog.
//! - **A card opens the join dialog with the room's link**, not a read-only viewer, which this
//!   app does not have. The join dialog then does what it does for any pasted room link: the
//!   person picks a nickname and presses Join, and a room anyone can join is joined
//!   (`create::link_join`, the web UI's join from the viewer). A room that is no longer open, or
//!   that nobody hosts, is found out only then, and shows as a failed join on its row in the
//!   room list with why; the web UI's viewer says so before anything is committed. A card for a
//!   room already in the list opens that room, as the web UI switches to it.
//! - **"Enter invite code or link"** under the empty panes, where the web UI only says to open
//!   a link: this app has no address bar to open one in. The empty panes' hint says "enter"
//!   rather than the web UI's "open it to read and join" for the same reason.
//! - **"In your list" on a card** for a room already in the list, since pressing it opens that
//!   room rather than joining; and the Close button every dialog here has.
//! - **"No index yet" reads as no rooms yet** (freenet/river#1030): when Atlas has never
//!   published its index pointer, the empty pane shows, not "unavailable". The web UI still
//!   shows its error there.

use rune::{El, TextEdit, col, icon, row};
use rune_kit::{Button, ButtonVariant, Kit, ScrollBar, TextInput};

use river_discover::atlas::RoomHit;
use river_discover::view::{
    DISCOVER_SUBTITLE, EMPTY_TITLE, HIDDEN_TITLE, LOADING_BODY, LOADING_TITLE, NO_MATCH, Pane,
    activity_label, attribution, availability_note, narrowed, pane, short_chips, tag_chips,
};
use river_discover::{DiscoverIndex, Unavailable};

use super::dialog_kit::{self as dk, DialogSpec};
use super::node_status::now_secs;
use super::style::{self as st, Palette};
use super::view::label;
use super::{Chat, DialogKind};
use crate::RiverApp;

/// The empty panes' hint. The web UI's (`river_discover::view::LINK_HINT`) says to open a link
/// "to read and join"; here a link can only be entered in the join dialog, to join.
pub const LINK_HINT: &str = "Have a link to a room? Enter it to join.";

/// The most cards the list lays out at once. Atlas may list up to 20,000 rooms; past this the
/// search box finds the rest, and the list says so.
pub const MAX_CARDS: usize = 100;

/// The most tag chips offered: the most listed ones, plus any switched on.
pub const MAX_CHIPS: usize = 30;

/// What reads the index for the dialog ([`crate::discover::Reader`] in the app).
pub trait DiscoverHost {
    fn open(&self);
    fn close(&self);
    fn retry(&self);
}

/// The dialog's state on the chat screen.
pub struct DiscoverUi {
    pub open: bool,
    /// What the reader knows of the index now.
    pub index: DiscoverIndex,
    /// The search box.
    pub query: TextEdit,
    /// The tag chips switched on.
    pub tags: Vec<String>,
    /// Every tag is offered, rather than one short row.
    pub all_tags: bool,
    host: Option<Box<dyn DiscoverHost>>,
}

impl Default for DiscoverUi {
    fn default() -> Self {
        DiscoverUi {
            open: false,
            index: DiscoverIndex::Loading,
            query: TextEdit::new(""),
            tags: Vec::new(),
            all_tags: false,
            host: None,
        }
    }
}

impl DiscoverUi {
    /// Read the index through `host` from now on.
    pub fn set_host(&mut self, host: Box<dyn DiscoverHost>) {
        self.host = Some(host);
    }

    /// The reader reached `view`.
    pub fn set_index(&mut self, view: DiscoverIndex) {
        self.index = view;
    }
}

/// What the dialog shows for `index`: the shared rule, except that an index Atlas has never
/// published is no rooms yet (freenet/river#1030), not a failure.
pub fn shown(index: &DiscoverIndex) -> Pane<'_> {
    match index {
        DiscoverIndex::Unavailable(Unavailable::PointerNeverPublished) => Pane::Empty,
        other => pane(other),
    }
}

/// The text the join dialog is opened with for a card: the room's share link, which it reads
/// as a link to that room.
pub fn card_link(owner_key: &str) -> String {
    super::details::public_room_link(owner_key)
}

impl Chat {
    /// Open the Discover dialog and start reading the index. False (nothing happens) while
    /// another dialog is up.
    pub fn open_discover(&mut self) -> bool {
        if self.other_dialog_open() || self.switcher.is_some() {
            return false;
        }
        self.emoji_open = false;
        self.picker = None;
        self.members_overlay = false;
        self.composer.focused = false;
        self.discover.open = true;
        self.discover.query.focused = true;
        match &self.discover.host {
            Some(h) => h.open(),
            // No reader, and nothing else says what to show (example rooms show none): this
            // build's Atlas trust anchor is unusable, as the web UI reports it.
            None if self.discover.index == DiscoverIndex::Loading => {
                self.discover.index = DiscoverIndex::Unavailable(Unavailable::BadAnchor)
            }
            None => {}
        }
        true
    }

    /// Close it and start over next time: the search and chips are cleared, as the web UI's are.
    pub fn close_discover(&mut self) {
        if !self.discover.open {
            return;
        }
        self.leave_discover();
        self.discover.query = TextEdit::new("");
        self.discover.tags.clear();
        self.discover.all_tags = false;
    }

    /// Close it for a room chosen in it: the reader stops retrying and drops its connection, but
    /// the search and chips stay, so opening it again goes on from the same list, as the web
    /// UI's "Back to Discover" does. A chip stays on show while it is on ([`Self::discover_chips`]).
    fn leave_discover(&mut self) {
        if !self.discover.open {
            return;
        }
        self.discover.open = false;
        if let Some(h) = &self.discover.host {
            h.close();
        }
    }

    /// The error pane's Retry: read again from the pointer. With no reader there is nothing
    /// to read with, and the error stays.
    pub fn discover_retry(&mut self) {
        let Some(h) = &self.discover.host else {
            return;
        };
        if matches!(self.discover.index, DiscoverIndex::Unavailable(_)) {
            self.discover.index = DiscoverIndex::Loading;
        }
        h.retry();
    }

    /// Switch a tag chip on or off.
    pub fn discover_toggle_tag(&mut self, tag: &str) {
        let tags = &mut self.discover.tags;
        match tags.iter().position(|t| same_tag(t, tag)) {
            Some(i) => {
                tags.remove(i);
            }
            None => tags.push(tag.to_owned()),
        }
    }

    /// The hits the dialog lists now: the index's, narrowed by the search box and the chips,
    /// one per room (a card's key is its room's).
    pub fn discover_shown(&self) -> Vec<&RoomHit> {
        let mut hits = match shown(&self.discover.index) {
            Pane::List(hits) => narrowed(
                hits,
                &self.discover.query.text,
                &self.discover.tags,
                now_secs(),
            ),
            _ => Vec::new(),
        };
        let mut seen = std::collections::HashSet::new();
        hits.retain(|h| seen.insert(h.owner_key.as_str()));
        hits
    }

    /// The chips offered: one short row, or the [`MAX_CHIPS`] most listed tags once all are
    /// asked for, and every one switched on
    /// besides, even one the index no longer lists (an update arrived while it was on), so a
    /// filter in force always has a chip to switch it off.
    pub fn discover_chips(&self, hits: &[RoomHit]) -> Vec<String> {
        let mut chips = if self.discover.all_tags {
            tag_chips(hits)
        } else {
            short_chips(hits, &self.discover.tags)
        };
        chips.truncate(MAX_CHIPS);
        for t in &self.discover.tags {
            if !chips.iter().any(|c| same_tag(c, t)) {
                chips.push(t.clone());
            }
        }
        chips
    }

    /// A card was pressed: a room in the list opens; another is offered in the join dialog,
    /// with its link filled in.
    pub fn discover_choose(&mut self, owner_key: &str) {
        if self.rooms().iter().any(|r| r.key == owner_key) {
            self.leave_discover();
            self.open_room(owner_key);
            return;
        }
        if !self.can_change_rooms() {
            return;
        }
        self.leave_discover();
        self.open_dialog(DialogKind::Join);
        self.form.code.replace_text(card_link(owner_key));
        self.form.code.focused = false;
        self.form.nickname.focused = true;
        self.form.from_discover = Some(card_link(owner_key));
        self.join_code_edited();
    }

    /// "Enter invite code or link" under the empty panes: the join dialog, empty.
    pub fn discover_enter_link(&mut self) {
        if !self.can_change_rooms() {
            return;
        }
        self.close_discover();
        self.open_dialog(DialogKind::Join);
    }
}

/// A pane's title and body, centred, as the web UI's `Notice`.
fn notice(key: &'static str, title: &str, body: &str, p: &Palette) -> El {
    let mut c = col()
        .key(key)
        .role("status")
        .w_full()
        .py(28.0)
        .gap(6.0)
        .center()
        .child(
            label(title.to_owned(), st::HEADER_SMALL, p.text)
                .wrap()
                .key(format!("{key}-title")),
        );
    if !body.is_empty() {
        c = c.child(
            label(body.to_owned(), st::BODY, p.text_secondary)
                .wrap()
                .key(format!("{key}-body")),
        );
    }
    c
}

fn enter_link_button(chat: &Chat, k: &Kit) -> El {
    Button::new("Enter invite code or link")
        .variant(ButtonVariant::Ghost)
        .disabled(!chat.can_change_rooms())
        .on_press(|s: &mut RiverApp| s.chat.discover_enter_link())
        .build(k)
        .key("discover-enter-link")
}

/// Whether two spellings are one tag, folded as [`narrow`] and [`tag_chips`] fold them.
fn same_tag(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// An element key for `text`: `/` separates the parts of a key path, so it is not kept.
fn key_part(text: &str) -> String {
    text.replace('/', "_")
}

fn chip(tag: &str, on: bool, p: &Palette) -> El {
    let toggle = tag.to_owned();
    let (ink, line, fill) = if on {
        (p.accent, p.accent, Some(p.accent_soft))
    } else {
        (p.text_muted, p.line_strong, None)
    };
    let mut c = row()
        .key(format!("discover-tag-{}", key_part(tag)))
        .role("switch")
        .checked(on)
        .label(tag.to_owned())
        .focusable(true)
        .h(24.0)
        .px(10.0)
        .radius(12.0)
        .center()
        .border(1.0, line)
        .cursor(rune::Cursor::Pointer)
        .hover(p.surface_hover)
        .on_press(move |s: &mut RiverApp| s.chat.discover_toggle_tag(&toggle))
        .child(label(tag.to_owned(), st::SMALL, ink));
    if let Some(f) = fill {
        c = c.fill(f);
    }
    c
}

/// Shows every tag, or the short row again.
fn more_tags(all: bool, p: &Palette) -> El {
    let words = if all { "Fewer tags" } else { "More tags" };
    row()
        .key("discover-tags-more")
        .role("button")
        .label(words)
        .focusable(true)
        .h(24.0)
        .px(10.0)
        .radius(12.0)
        .center()
        .cursor(rune::Cursor::Pointer)
        .hover(p.surface_hover)
        .on_press(|s: &mut RiverApp| s.chat.discover.all_tags ^= true)
        .child(label(words, st::SMALL, p.accent))
}

fn small_tag(text: String, p: &Palette) -> El {
    row()
        .h(20.0)
        .px(8.0)
        .radius(10.0)
        .center()
        .border(1.0, p.line)
        .child(label(text, st::SMALL, p.text_muted))
}

/// One listed room. Directory attribution appears once in the dialog subtitle;
/// any snippet carries its own attribution below it.
fn card(hit: &RoomHit, member: bool, p: &Palette) -> El {
    let owner = hit.owner_key.clone();
    let mut title = col().grow(1.0).min_w(0.0).child(
        label(hit.title.clone(), st::ROOM_STRONG, p.text)
            .wrap()
            .w_full()
            .key(format!("discover-card-title-{}", hit.owner_key)),
    );
    if let Some(activity) = activity_label(hit.activity.as_ref(), now_secs()) {
        title = title.gap(4.0).child(
            label(activity, st::SMALL, p.text_muted)
                .wrap()
                .w_full()
                .key(format!("discover-card-activity-{}", hit.owner_key)),
        );
    }
    let mut side = col().gap(4.0);
    if hit.featured {
        side = side.child(
            row()
                .h(20.0)
                .px(8.0)
                .radius(10.0)
                .center()
                .fill(p.accent_soft)
                .child(label("Featured", st::SMALL, p.accent))
                .key(format!("discover-card-featured-{}", hit.owner_key)),
        );
    }
    if member {
        side = side.child(label("In your list", st::SMALL, p.text_muted));
    }
    if let Some(note) = availability_note(hit.availability) {
        side = side.child(
            label(note, st::SMALL, p.text_muted)
                .key(format!("discover-card-unavailable-{}", hit.owner_key)),
        );
    }
    let mut c = col()
        .key(format!("discover-card-{}", hit.owner_key))
        .role("button")
        .label(hit.title.clone())
        .focusable(true)
        .w_full()
        .px(14.0)
        .py(14.0)
        .gap(8.0)
        .radius(12.0)
        .fill(p.surface)
        .border(1.0, p.line)
        .cursor(rune::Cursor::Pointer)
        .hover(p.surface_hover)
        .on_press(move |s: &mut RiverApp| s.chat.discover_choose(&owner))
        .child(row().w_full().gap(8.0).child(title).child(side));
    if !hit.snippet.is_empty() {
        c = c
            .child(
                label(hit.snippet.clone(), st::BODY, p.text)
                    .wrap()
                    .w_full()
                    .key(format!("discover-card-snippet-{}", hit.owner_key)),
            )
            .child(label(
                attribution(hit.snippet_source),
                st::SMALL,
                p.text_muted,
            ));
    }
    if !hit.tags.is_empty() {
        c = c.child(
            row()
                .w_full()
                .gap(4.0)
                .flex_wrap()
                .children(hit.tags.iter().map(|t| small_tag(t.clone(), p))),
        );
    }
    c
}

pub(super) fn discover_dialog(chat: &Chat, win_h: f32, k: &Kit, layer: &mut Vec<El>) {
    if !chat.discover.open {
        return;
    }
    let p = st::palette();
    let index = &chat.discover.index;
    let mut body = DialogSpec::new("discover", "Discover rooms", |s: &mut RiverApp| {
        s.chat.close_discover()
    })
    .subtitle(DISCOVER_SUBTITLE)
    .body_key("discover-body")
    .width(560.0);
    match shown(index) {
        Pane::Loading => {
            body = body.child(notice("discover-loading", LOADING_TITLE, LOADING_BODY, &p));
        }
        Pane::Error(message) => {
            body = body.child(dk::notice(
                dk::NoticeKind::Warning,
                "discover-error",
                vec![
                    label(message, st::BODY, p.text).wrap().w_full(),
                    Button::new("Retry")
                        .variant(ButtonVariant::Ghost)
                        .on_press(|s: &mut RiverApp| s.chat.discover_retry())
                        .build(k)
                        .key("discover-retry"),
                ],
            ));
        }
        Pane::Empty => {
            body = body
                .child(notice("discover-empty", EMPTY_TITLE, LINK_HINT, &p))
                .child(
                    row()
                        .w_full()
                        .justify_center()
                        .child(enter_link_button(chat, k)),
                );
        }
        Pane::Hidden => {
            body = body
                .child(notice("discover-hidden", HIDDEN_TITLE, LINK_HINT, &p))
                .child(
                    row()
                        .w_full()
                        .justify_center()
                        .child(enter_link_button(chat, k)),
                );
        }
        Pane::List(hits) => {
            let search = row()
                .key("discover-search-row")
                .role("search")
                .label("Search rooms")
                .w_full()
                .gap(8.0)
                .center_y()
                .child(icon(&rune_kit::glyphs::SEARCH, 15.0).color(p.text_muted))
                .child(
                    TextInput::new(&chat.discover.query)
                        .placeholder("Search rooms")
                        .width(None)
                        .on_edit(|s: &mut RiverApp| &mut s.chat.discover.query)
                        .build(k)
                        .key("discover-search")
                        .grow(1.0)
                        .min_w(0.0),
                );
            body = body.child(search);
            let chips = chat.discover_chips(hits);
            let all_tags = chat.discover.all_tags;
            // Nothing more to show: no button for it.
            let more = all_tags
                || tag_chips(hits)
                    .iter()
                    .any(|t| !chips.iter().any(|c| same_tag(c, t)));
            if !chips.is_empty() {
                body = body.child(
                    row()
                        .key("discover-tags")
                        .w_full()
                        .gap(6.0)
                        .flex_wrap()
                        .children(chips.iter().map(|t| {
                            let on = chat.discover.tags.iter().any(|s| same_tag(s, t));
                            chip(t, on, &p)
                        }))
                        .children(more.then(|| more_tags(all_tags, &p))),
                );
            }
            let list = chat.discover_shown();
            if list.is_empty() {
                body = body.child(
                    label(NO_MATCH, st::BODY, p.text_muted)
                        .key("discover-no-match")
                        .role("status")
                        .wrap()
                        .w_full(),
                );
            } else {
                let keys: std::collections::HashSet<&str> =
                    chat.rooms().iter().map(|r| r.key.as_str()).collect();
                let mut cards = col().key("discover-list").w_full().gap(10.0).children(
                    list.iter()
                        .take(MAX_CARDS)
                        .map(|h| card(h, keys.contains(h.owner_key.as_str()), &p)),
                );
                if list.len() > MAX_CARDS {
                    cards = cards.child(
                        label(
                            format!(
                                "Showing {MAX_CARDS} of {} rooms. Search to find the others.",
                                list.len()
                            ),
                            st::SMALL,
                            p.text_muted,
                        )
                        .key("discover-more")
                        .wrap()
                        .w_full(),
                    );
                }
                body = body.child(
                    cards
                        .scroll(rune::ScrollSpec {
                            stick_bottom: false,
                        })
                        .shrink()
                        .min_h(0.0)
                        .max_h((win_h - 260.0).max(200.0))
                        .scroll_bar(k),
                );
            }
        }
    }
    body.footer(dk::close_footer(k, "discover-close", |s: &mut RiverApp| {
        s.chat.close_discover()
    }))
    .build(k, layer);
}

/// Listings for the scenes: two rooms anyone could join, one of them featured, one Atlas could
/// not reach lately, and one whose owner key is an example room's (so it is in the list).
pub fn example_hits(member_key: &str) -> Vec<RoomHit> {
    use river_discover::activity::Activity;
    use river_discover::atlas::{Availability, TextSource};
    // Read by Atlas a minute ago, the newest message `ago` seconds before that.
    let active = |ago: u64, people: u32| {
        let read = now_secs().saturating_sub(60);
        Activity::decode(&format!("{read}.{}.{people}", read.saturating_sub(ago)))
    };
    let hit = |owner: &str, title: &str, snippet: &str, tags: &[&str]| RoomHit {
        owner_key: owner.to_owned(),
        subject_id: owner.to_owned(),
        title: title.to_owned(),
        snippet: snippet.to_owned(),
        snippet_source: Some(TextSource::Curator),
        tags: tags.iter().map(|t| (*t).to_owned()).collect(),
        featured: false,
        added_at: 0,
        availability: Availability::Live,
        last_verified_at: Some(1),
        landing: Some("general".to_owned()),
        has_adult_sections: Some(false),
        config_version: None,
        activity: None,
    };
    let mut open = hit(
        "6MpL9vJ2k1cQw8rT5yZ3nB7xH4dF2aS9uE1oG6iK8mN",
        "Freenet Official",
        "Questions, news and help with Freenet and River.",
        &["freenet", "help"],
    );
    open.featured = true;
    open.activity = active(600, 20);
    let mut garden = hit(
        "9QwE2rT6yU1iO5pA8sD3fG7hJ4kL2zX6cV9bN1mQ3wE",
        "Slow Gardening",
        "Seeds, soil and patience.",
        &["hobby", "chat"],
    );
    garden.snippet_source = Some(TextSource::Llm);
    garden.activity = active(3 * 86_400, 2);
    let mut far = hit(
        "3ZxC5vB8nM2aS6dF9gH1jK4lQ7wE3rT6yU9iO2pA5sD",
        "Local History",
        "Old maps and the stories behind them.",
        &["history"],
    );
    far.availability = Availability::Unreachable;
    let mut member = hit(
        member_key,
        "Town Square",
        "A room you are already in.",
        &["chat"],
    );
    member.activity = active(12 * 86_400, 0);
    vec![open, garden, far, member]
}
