//! The Message history dialog: the messages saved on the user's own node for one room
//! ([`crate::rooms::history`]), newest at the bottom, read as the reader scrolls up, and a search
//! over all of them. Read only. The web UI's is `ui/src/components/message_history_view.rs`.
//!
//! It opens from the search button in the room's header, from "Older messages" above a full
//! room's first message, and from the search panel, which only searches the room itself.

use std::borrow::Cow;
use std::collections::HashMap;

use river_core::history::{Record, member_text};
use rune::{El, GrowthSpec, ScrollSpec, TextEdit, Tx, col, row};
use rune_kit::{Kit, ScrollBar, TextInput};

use super::conversation::{day_divider_body, message_body, text_button};
use super::dialog_kit::{self as dk, DialogSpec};
use super::model::{self, MINUTES_PER_DAY, Message};
use super::style::{self as st, Palette};
use super::view::{id_tag, label};
use super::{Chat, dm_view, markdown, name_tags};
use crate::RiverApp;
use crate::rooms::history::{History, Page, PageState, Query};

/// What the dialog says about gaps, as the web UI's.
pub const NOTE: &str = "River saves the messages it sees while it is running. Any that came and \
    went while it was closed are missing.";
/// A row's height before it is measured.
const ROW_ESTIMATE: f32 = 64.0;
/// More is read once this many rows or fewer are left above the view.
const NEAR_OLDEST: usize = 8;
/// How much of a message a search result or a quote shows, in characters.
const SNIPPET_CHARS: usize = 240;

/// What reads the history for the dialog ([`History`] in the app).
pub trait HistoryHost {
    /// Read the newest messages of `room` that match `words` (all, when blank), and at least as
    /// far back as the message `until`. Returns the number its pages come with.
    fn open(&self, room: &str, words: &str, until: Option<&str>) -> u64;
    fn more(&self, run: u64);
    fn close(&self);
}

impl HistoryHost for History {
    fn open(&self, room: &str, words: &str, until: Option<&str>) -> u64 {
        let bytes = |s: &str| bs58::decode(s).into_vec().unwrap_or_default();
        History::open(
            self,
            Query {
                room: bytes(room),
                words: words.to_owned(),
                until: until.map(bytes),
            },
        )
    }
    fn more(&self, run: u64) {
        History::more(self, run);
    }
    fn close(&self) {
        History::close(self);
    }
}

/// The dialog's state on the chat screen.
#[derive(Default)]
pub struct HistoryUi {
    host: Option<Box<dyn HistoryHost>>,
    panel: Option<Panel>,
}

/// The dialog while it is open.
pub struct Panel {
    /// The room's key.
    room: String,
    pub query: TextEdit,
    run: u64,
    /// Newest first, as they are read.
    rows: Vec<Saved>,
    /// Where each message is in `rows`, by key.
    at: HashMap<String, usize>,
    pub state: PageState,
    /// The search result the reader asked to see among its neighbours.
    target: Option<String>,
    /// Changes with `rows`.
    version: u64,
}

/// A saved message as the dialog shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub key: String,
    pub author: String,
    /// The author's member id, and the start of it if another name looks like theirs.
    id: Vec<u8>,
    pub tag: Option<String>,
    /// Whether `author` is a name they chose.
    named: bool,
    /// As `Message::time`.
    pub time: u32,
    pub text: String,
    pub edited: bool,
    pub reply_to: Option<String>,
}

impl Saved {
    fn new(chat: &Chat, m: Record) -> Saved {
        use crate::rooms::room::shown_nickname;
        let key = |id: Vec<u8>| bs58::encode(id).into_string();
        let name = shown_nickname(&m.nickname);
        Saved {
            key: key(m.id),
            named: !name.is_empty(),
            author: if name.is_empty() {
                "Member".to_owned()
            } else {
                name
            },
            id: m.author,
            tag: None,
            time: dm_view::minutes(chat, u64::try_from(m.time / 1000).unwrap_or(0)),
            text: river_core::mention::render_plaintext_transformed(
                &m.text,
                |_| None,
                |name| shown_nickname(&name),
            ),
            edited: m.edited.is_some(),
            reply_to: m.reply_to.map(key),
        }
    }

    /// The author with their tag, for plain text.
    fn shown(&self) -> String {
        name_tags::tagged(&self.author, self.tag.as_deref())
    }

    /// The start of the text on one line, without its markdown marks.
    fn snippet(&self) -> String {
        let text = if markdown::is_cheap(&self.text) {
            markdown::strip_with(&self.text, false)
        } else {
            self.text.clone()
        };
        let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        match line.char_indices().nth(SNIPPET_CHARS) {
            Some((end, _)) => format!("{}\u{2026}", &line[..end]),
            None => line,
        }
    }
}

impl HistoryUi {
    pub fn set_host(&mut self, host: Box<dyn HistoryHost>) {
        self.host = Some(host);
    }

    /// Whether there is a history to open. The example rooms have none.
    pub fn offered(&self) -> bool {
        self.host.is_some()
    }

    pub fn is_open(&self) -> bool {
        self.panel.is_some()
    }

    pub fn panel(&self) -> Option<&Panel> {
        self.panel.as_ref()
    }

    /// Keep the reader of `old`, the chat being replaced for another node: it reads whichever
    /// node is in use.
    pub(super) fn take_host(&mut self, old: &mut HistoryUi) {
        old.close();
        self.host = old.host.take();
    }

    fn close(&mut self) {
        if self.panel.take().is_some()
            && let Some(h) = &self.host
        {
            h.close();
        }
    }

    /// Read the panel's query from the start, as far back as its target.
    fn restart(&mut self) {
        let (Some(h), Some(p)) = (&self.host, &mut self.panel) else {
            return;
        };
        p.rows.clear();
        p.at.clear();
        p.version += 1;
        p.state = PageState::Loading;
        p.run = h.open(&p.room, &p.query.text, p.target.as_deref());
    }

    /// Read the next page, unless one is being read or there is none.
    fn more(&mut self) -> bool {
        let (Some(h), Some(p)) = (&self.host, &mut self.panel) else {
            return false;
        };
        if !matches!(p.state, PageState::More | PageState::Failed) {
            return false;
        }
        p.state = PageState::Loading;
        h.more(p.run);
        true
    }
}

impl Panel {
    fn searching(&self) -> bool {
        !self.query.text.trim().is_empty()
    }

    /// The messages listed, oldest first.
    pub fn listed(&self) -> impl Iterator<Item = &Saved> {
        self.rows.iter().rev()
    }

    /// The `i`th row from the top, which is the oldest.
    fn row(&self, i: usize) -> Option<(usize, &Saved)> {
        let at = self.rows.len().checked_sub(i + 1)?;
        Some((at, &self.rows[at]))
    }

    fn scroll_key(&self) -> String {
        format!("saved-scroll-{}", self.run)
    }

    fn status(&self) -> String {
        let count = self.rows.len();
        match (self.searching(), self.state) {
            (_, PageState::Failed) => "Some messages could not be read from your node.".into(),
            (true, PageState::Loading) => "Searching\u{2026}".into(),
            (true, _) if count == 0 => "No saved message matches.".into(),
            (true, PageState::More) => format!("The newest {count} matches"),
            (true, _) if count == 1 => "1 match".into(),
            (true, _) => format!("{count} matches"),
            (false, PageState::Loading) => "Loading\u{2026}".into(),
            (false, _) if count == 0 => "No messages saved yet.".into(),
            (false, PageState::More) => format!("The newest {count} saved messages"),
            (false, _) if count == 1 => "1 saved message".into(),
            (false, _) => format!("{count} saved messages"),
        }
    }
}

impl Chat {
    /// Open the history of the room shown, searching for `words`. False (nothing happens) while
    /// another dialog is up, or with no history to read.
    pub fn open_message_history(&mut self, words: &str) -> bool {
        if !self.history.offered() || self.other_dialog_open() || self.switcher.is_some() {
            return false;
        }
        let Some(room) = self.room().map(|r| r.key.clone()) else {
            return false;
        };
        self.drop_search();
        self.emoji_open = false;
        self.picker = None;
        self.members_overlay = false;
        self.composer.focused = false;
        let mut query = TextEdit::new(words);
        query.focused = true;
        self.history.panel = Some(Panel {
            room,
            query,
            run: 0,
            rows: Vec::new(),
            at: HashMap::new(),
            state: PageState::Loading,
            target: None,
            version: 0,
        });
        self.history.restart();
        true
    }

    pub fn close_message_history(&mut self) {
        self.history.close();
    }

    /// What is searched for changed.
    pub fn message_history_edited(&mut self) {
        if let Some(p) = &mut self.history.panel {
            p.target = None;
        }
        self.history.restart();
    }

    /// A search result was pressed: show it among its neighbours.
    pub fn message_history_show(&mut self, key: &str) {
        if let Some(p) = &mut self.history.panel {
            p.query.replace_text(String::new());
            p.target = Some(key.to_owned());
        }
        self.history.restart();
    }

    /// Messages arrived from the reader.
    pub fn message_history_page(&mut self, page: Page, tx: &mut Tx) {
        if let Some((scope, row)) = self.add_history_page(page) {
            tx.scroll_center_in_instant(scope, row);
        }
    }

    /// Take in a page. Returns the list and the row in it to scroll to, if the message the
    /// reader asked to see came with it.
    fn add_history_page(&mut self, page: Page) -> Option<(String, String)> {
        if self.history.panel.as_ref().map(|p| p.run) != Some(page.run) {
            return None;
        }
        let new: Vec<Saved> = page
            .records
            .into_iter()
            .map(|m| Saved::new(self, m))
            .collect();
        let p = self.history.panel.as_mut()?;
        let mut show = None;
        p.state = page.state;
        p.version += 1;
        for m in new {
            p.at.insert(m.key.clone(), p.rows.len());
            if p.target.as_ref() == Some(&m.key) {
                show = Some((p.scroll_key(), format!("saved-{}", m.key)));
            }
            p.rows.push(m);
        }
        self.tag_history();
        show
    }

    /// Tag the authors whose name looks like another author's, or another current member's.
    fn tag_history(&mut self) {
        let Some(p) = &self.history.panel else {
            return;
        };
        let room = self.rooms.iter().find(|r| r.key == p.room);
        let members: Vec<(Vec<u8>, &str)> = room
            .iter()
            .flat_map(|r| &r.members)
            .filter(|m| m.named)
            .map(|m| (m.full_id.to_be_bytes().to_vec(), m.nickname.as_str()))
            .collect();
        let people = members.iter().map(|(id, name)| (id.as_slice(), *name));
        let authors = p.rows.iter().filter(|m| m.named);
        let authors = authors.map(|m| (m.id.as_slice(), m.author.as_str()));
        let tags = name_tags::tags_by_name(people.chain(authors), member_text);
        let tags: Vec<Option<String>> = p
            .rows
            .iter()
            .map(|m| tags.get(&(m.id.as_slice(), m.author.as_str())).cloned())
            .collect();
        if let Some(p) = &mut self.history.panel {
            for (row, tag) in p.rows.iter_mut().zip(tags) {
                row.tag = tag;
            }
        }
    }

    /// Rows `shown` are on screen. Reads on when the oldest is near. Whether anything changed.
    fn message_history_shown(&mut self, shown: std::ops::Range<usize>) -> bool {
        let more = self.history.panel.as_ref().is_some_and(|p| {
            shown.start <= NEAR_OLDEST && !shown.is_empty() && p.state == PageState::More
        });
        more && self.history.more()
    }
}

/// The header's button.
pub(super) fn header_button(chat: &Chat, p: &Palette) -> Option<El> {
    chat.history.offered().then(|| {
        row()
            .key("message-history-button")
            .role("button")
            .label("Search and older messages")
            .help("Search and older messages")
            .size(32.0, 32.0)
            .radius(8.0)
            .center()
            .hover(p.surface_hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut RiverApp| {
                s.chat.open_message_history("");
            })
            .child(rune::icon(&super::icons::SEARCH, 18.0).color(p.text_secondary))
    })
}

/// Above the first message of a room that is full, which has dropped the ones before it.
pub(super) fn older_button(chat: &Chat, room: &model::Room, p: &Palette) -> Option<El> {
    (room.full && chat.history.offered()).then(|| {
        row().w_full().justify_center().pt(12.0).child(text_button(
            "older-messages".into(),
            "Older messages",
            p.accent,
            |s: &mut RiverApp| {
                s.chat.open_message_history("");
            },
        ))
    })
}

fn saved_row(chat: &Chat, i: usize, p: &Palette, k: &Kit) -> El {
    let Some(panel) = &chat.history.panel else {
        return rune::el();
    };
    let Some((at, m)) = panel.row(i) else {
        return rune::el();
    };
    let day = |m: &Saved| m.time / MINUTES_PER_DAY;
    let mut out = col().key(format!("saved-{}", m.key)).w_full();
    if panel.rows.get(at + 1).map(day) != Some(day(m)) {
        let text = model::day_label(
            chat.day_zero + i64::from(day(m)),
            chat.day_zero + i64::from(chat.today),
        );
        out = out.child(day_divider_body(text, p));
    }
    let mut head = row().gap(8.0).center_y().child(
        label(m.author.clone(), st::ROOM_STRONG, p.text)
            .truncate()
            .shrink(),
    );
    if let Some(tag) = &m.tag {
        head = head.child(id_tag(format!("saved-tag-{}", m.key), &m.author, tag, p));
    }
    head = head.child(
        label(model::clock(m.time), st::SMALL, p.text_muted)
            .help(model::full_time(chat.day_zero, m.time)),
    );
    let mut body = col()
        .w_full()
        .px(8.0)
        .py(6.0)
        .gap(2.0)
        .radius(8.0)
        .child(head);
    if panel.searching() {
        let key = m.key.clone();
        body = body
            .key(format!("saved-match-{}", m.key))
            .role("button")
            .label(format!("{}: {}", m.shown(), m.snippet()))
            .help("Show in history")
            .focusable(true)
            .cursor(rune::Cursor::Pointer)
            .hover(p.surface_hover)
            .on_press(move |s: &mut RiverApp| s.chat.message_history_show(&key))
            .child(
                label(m.snippet(), st::MESSAGE, p.message)
                    .wrap()
                    .max_lines(3)
                    .w_full(),
            );
        return out.child(body);
    }
    if let Some(quoted) = m.reply_to.as_ref().and_then(|q| panel.at.get(q)) {
        let quoted = &panel.rows[*quoted];
        body = body.child(
            label(
                format!("Reply to {}: {}", quoted.shown(), quoted.snippet()),
                st::SMALL,
                p.text_muted,
            )
            .truncate()
            .w_full(),
        );
    }
    if panel.target.as_ref() == Some(&m.key) {
        body = body.fill(p.accent_soft);
    }
    let drawn = Message {
        id: 0,
        key: m.key.clone(),
        author: 0,
        time: m.time,
        delay_secs: None,
        text: m.text.clone(),
        source: String::new(),
        md: m.text.clone(),
        reply_to: None,
        reply_gone: false,
        reactions: Vec::new(),
        edited: m.edited,
        pending: None,
    };
    out.child(body.child(message_body(&drawn, p, k)))
}

pub(super) fn message_history_dialog(chat: &Chat, win_h: f32, k: &Kit, layer: &mut Vec<El>) {
    let Some(panel) = &chat.history.panel else {
        return;
    };
    let p = st::palette();
    let name = chat
        .rooms()
        .iter()
        .find(|r| r.key == panel.room)
        .map(|r| r.name.clone())
        .unwrap_or_default();
    let input = TextInput::new(&panel.query)
        .placeholder("Search messages and names")
        .width(None)
        .on_edit(|s: &mut RiverApp| &mut s.chat.history.panel.as_mut().expect("open").query)
        .on_change(|s: &mut RiverApp, _| s.chat.message_history_edited())
        .build(k)
        .key("message-history-search")
        .w_full();
    let mut status = row().w_full().gap(8.0).center_y().child(
        label(panel.status(), st::SMALL, p.text_muted)
            .key("message-history-status")
            .role("status"),
    );
    if panel.state == PageState::Failed {
        status = status.child(text_button(
            "message-history-retry".into(),
            "Try again",
            p.accent,
            |s: &mut RiverApp| {
                s.chat.history.more();
            },
        ));
    }
    let dark = st::is_dark();
    let rows = col()
        .key("message-history-list")
        .w_full()
        .growth(GrowthSpec::default())
        .instant_changes()
        .virtual_rows(
            panel.rows.len(),
            ROW_ESTIMATE,
            |s: &RiverApp, i: usize| {
                let panel = s.chat.history.panel.as_ref();
                Cow::Owned(match panel.and_then(|p| p.row(i)) {
                    Some((_, m)) => format!("saved-{}", m.key),
                    None => format!("saved-gone-{i}"),
                })
            },
            move |s: &RiverApp, i: usize| {
                // Rows mounted by a scroll do not go through the view, which sets the theme.
                st::set_dark(dark);
                saved_row(&s.chat, i, &st::palette(), &Kit::neutral(dark))
            },
        )
        .virtual_rows_version(panel.version)
        .on_visible_rows(|s: &mut RiverApp, rows| s.chat.message_history_shown(rows));
    let list = col()
        .key(panel.scroll_key())
        .w_full()
        .h((win_h - 300.0).max(120.0))
        .shrink()
        .min_h(0.0)
        .child(rows)
        .scroll(ScrollSpec { stick_bottom: true })
        .focusable(true)
        .label("Saved messages")
        .scroll_bar(k);
    DialogSpec::new("message-history", "Message history", |s: &mut RiverApp| {
        s.chat.close_message_history()
    })
    .subtitle(name)
    .body_key("message-history-body")
    .width(640.0)
    .child(input)
    .child(
        label(NOTE, st::SMALL, p.text_muted)
            .wrap()
            .w_full()
            .key("message-history-note"),
    )
    .child(status)
    .child(list)
    .footer(dk::close_footer(
        k,
        "message-history-close",
        |s: &mut RiverApp| s.chat.close_message_history(),
    ))
    .build(k, layer);
}

/// Open the history of the room shown with some example messages in it, for the scenes.
pub fn example(chat: &mut Chat, words: &str) {
    struct Nothing;
    impl HistoryHost for Nothing {
        fn open(&self, _: &str, _: &str, _: Option<&str>) -> u64 {
            1
        }
        fn more(&self, _: u64) {}
        fn close(&self) {}
    }
    chat.history.set_host(Box::new(Nothing));
    chat.open_message_history(words);
    let texts = [
        "Has anyone tried the new build on a **phone**?",
        "Yes, it opens quickly and keeps its place when I come back.",
        "I wrote down the steps: first `freenet update`, then open River again.",
        "Thanks, that worked.",
    ];
    let people = ["Mara", "Theo", "Ines"];
    let Some(panel) = &mut chat.history.panel else {
        return;
    };
    let now = chat.today * MINUTES_PER_DAY;
    for n in 0..40u32 {
        let text = texts[n as usize % texts.len()];
        let m = Saved {
            id: Vec::new(),
            tag: None,
            named: true,
            key: format!("example-{n}"),
            author: people[n as usize % people.len()].into(),
            time: now.saturating_sub(n * 131),
            text: text.into(),
            edited: n == 2,
            reply_to: (n % 4 == 0).then(|| format!("example-{}", n + 1)),
        };
        let found = words
            .split_whitespace()
            .all(|w| m.text.to_lowercase().contains(w) || m.author.to_lowercase().contains(w));
        if found {
            panel.at.insert(m.key.clone(), panel.rows.len());
            panel.rows.push(m);
        }
    }
    panel.state = PageState::Done;
    panel.version += 1;
}
