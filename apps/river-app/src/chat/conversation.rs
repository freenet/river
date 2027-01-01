//! The open room's conversation: its header, the message history and the composer.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;

use rune::tok::TextStyle;
use rune::{Color, El, GrowthSpec, ScrollSpec, col, el, icon, row, text};
use rune_kit::{Kit, ScrollBar, ScrollBarStyle};

use super::emoji;
use super::icons;
use super::links;
use super::markdown;
use super::message_copy::{CopyItem, CopyQuote, format_messages_for_copy};
use super::model::{self, MINUTES_PER_DAY, Member, Message, Notice, Pending, Role, Room};
use super::style::{self as st, Palette};
use super::view::{HEADER_H, hline, label};
use super::{Chat, Mode};
use crate::RiverApp;
use crate::rooms::modes::NotificationMode;

const AVATAR: f32 = 36.0;
/// The ring around your own avatar sits this far outside the disc, and is this wide, as the
/// web UI's `outline: 1.5px; outline-offset: 2px`.
const RING_GAP: f32 = 2.0;
const RING_W: f32 = 1.5;
/// The avatar column of a message row.
const GUTTER: f32 = 60.0;
/// A message body's widest line: the web UI's `max-w-[76ch]` at 15 pixels.
const BODY_MAX_W: f32 = 604.0;
/// The history and composer column, centred on a wide window: the web UI's
/// `.conversation-column` (`60px + 76ch + 24px`).
pub(super) const COLUMN_MAX_W: f32 = GUTTER + BODY_MAX_W + 24.0;
/// The height the header's description is cut to while it is one line. Inline code and emoji
/// make a line a little taller than plain words, so it counts as more than one line only from
/// half as much again.
const DESCRIPTION_LINE_H: f32 = 18.0;
/// The tallest the whole description grows in the header before it scrolls (the web UI's
/// `max-h-48`); a short window or a tall draft allows it less.
const DESCRIPTION_MAX_H: f32 = 192.0;
/// The least height the whole description gets: three lines, enough to scroll it by.
const DESCRIPTION_MIN_H: f32 = 54.0;
/// The height of the room's name while it is one line, as [`HEADER_H`] allows for.
const TITLE_LINE_H: f32 = 24.0;
/// The side of the square button that opens and closes the description.
const DESCRIPTION_TOGGLE_W: f32 = 24.0;
/// The most lines the composer grows to before it scrolls.
const COMPOSER_MAX_LINES: usize = 8;

/// Heights in the last frame, which say how much room the history can give up.
#[derive(Clone, Copy)]
pub(super) struct Heights {
    pub window: f32,
    /// The composer's text field, which grows with the draft.
    pub field: f32,
    /// All of the composer: the field, its box, and the notes and bars above it.
    pub composer: f32,
    /// The room's name in the header.
    pub title: f32,
}

pub(super) fn conversation(
    chat: &Chat,
    room: &Room,
    narrow: bool,
    heights: Heights,
    p: &Palette,
    k: &Kit,
) -> El {
    let mut c = col()
        .key("conversation")
        // Escape abandons a reply or an edit wherever focus is in the conversation, not only
        // in the composer (a reply started with the mouse leaves focus on the message). Inner
        // handlers (the composer, the emoji panel) run first. Dialogs and menus live in the
        // overlay layer, outside this subtree, and take their own Escape.
        .on_key(|s: &mut RiverApp, ev, _| ev.key == rune::Key::Escape && s.chat.cancel_compose())
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .child(header(chat, room, narrow, heights, p, k))
        .child(hline(p));
    // Between the header and the history, which gives up the room.
    if let Some(panel) = super::search::search_panel(chat, heights.window, heights.field, p, k) {
        c = c.child(panel).child(hline(p));
    }
    c.child(history(chat, room, p, k))
        .child(composer(chat, room, p, k))
}

/// The room's name and description, and the members toggle. Like the web UI's header it spans
/// the whole conversation pane, left-aligned, rather than the centred message column.
fn header(chat: &Chat, room: &Room, narrow: bool, heights: Heights, p: &Palette, k: &Kit) -> El {
    let mut title = row().gap(8.0).center_y().min_w(0.0).child(
        // Up to two lines, then an ellipsis (freenet/river#1243). When it is cut short the hover
        // names the whole title, and still says what pressing it does, as the web UI's does.
        label(room.name.clone(), st::HEADER, p.text)
            .max_lines(2)
            .help_when_truncated(format!("{} (room details)", room.name))
            .key("room-title-text")
            .shrink(),
    );
    if room.private {
        title = title.child(
            row()
                .key("private-badge")
                .h(20.0)
                .px(6.0)
                .gap(4.0)
                .radius(4.0)
                .center_y()
                .border(1.0, p.line_strong)
                .child(icon(&icons::LOCK, 11.0).color(p.text_secondary))
                .child(label("PRIVATE", st::TAG, p.text_secondary)),
        );
    }
    // The name opens the room's details dialog, from the keyboard too.
    let title = title
        .key("room-title")
        .role("button")
        .label(format!("Room details: {}", room.name))
        .help("Room details")
        .focusable(true)
        .cursor(rune::Cursor::Pointer)
        .on_press(|s: &mut RiverApp| s.chat.open_details());
    let mut info = col().grow(1.0).min_w(0.0).gap(2.0).child(title);
    let described = !room.description.trim().is_empty();
    if described {
        info = info.child(description(chat, room, heights, p, k));
    }
    let open = chat.members_shown(narrow);
    let toggle = row()
        .key("toggle-members")
        .role("button")
        .label(if open { "Hide members" } else { "Show members" })
        .help(if open { "Hide members" } else { "Show members" })
        .h(32.0)
        .px(9.0)
        .gap(6.0)
        .radius(8.0)
        .center_y()
        .fill(if open { p.surface } else { Color::TRANSPARENT })
        .hover(p.surface_hover)
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut RiverApp| s.chat.toggle_members(narrow))
        .child(icon(&icons::USERS, 18.0).color(if open { p.text } else { p.text_secondary }))
        .child(label(
            room.members.len().to_string(),
            st::SMALL_STRONG,
            if open { p.text } else { p.text_secondary },
        ));
    // The room's notification mode, as the web UI's bell: struck through when muted. Opens the
    // dialog to change it.
    let mode = chat.mode_of(&room.key);
    let bell = Some({
        let title = super::notify_dialog::bell_title(mode);
        let muted = mode == NotificationMode::Muted;
        row()
            .key("notification-bell")
            .role("button")
            .label(title.clone())
            .help(title)
            .size(32.0, 32.0)
            .radius(8.0)
            .center()
            .hover(p.surface_hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut RiverApp| s.chat.open_notify_dialog())
            .child(
                icon(super::notify_dialog::bell(mode), 18.0).color(if muted {
                    p.text_muted
                } else {
                    p.text_secondary
                }),
            )
    });
    // The whole description makes the header tall: the name and the buttons then keep the
    // places they have in a header of the usual height, where they are centred.
    let tall = described && chat.description_open;
    let mut header = row()
        .key("room-header")
        .w_full()
        .min_h(HEADER_H)
        .py(if tall { 10.0 } else { 8.0 })
        .pl(20.0)
        .pr(12.0)
        .gap(16.0)
        .children(chat.inbox_return.then(|| {
            super::overview::back_button("inbox-back", p).mt(if tall { 6.0 } else { 0.0 })
        }))
        .child(info);
    header = if tall {
        header.items_start()
    } else {
        header.center_y()
    };
    let search = super::message_history::header_button(chat, p);
    for button in search.into_iter().chain(bell).chain([toggle]) {
        header = header.child(button.mt(if tall { 6.0 } else { 0.0 }));
    }
    header
}

/// The header's description: one line of markdown (links work there), with a chevron after it
/// when that hides any of the text. The chevron opens the whole description in place, wrapped,
/// scrolling past a height so the messages stay on screen, as in the web UI
/// (freenet/river#718). The room details dialog shows all of it too.
fn description(chat: &Chat, room: &Room, heights: Heights, p: &Palette, k: &Kit) -> El {
    let desc = room.description.as_str();
    let open = chat.description_open;
    let key = format!("description-{}", room.key);
    let md = |src: &str| markdown::render(src, false, st::SMALL, p.text_muted, key, p, k, true);
    // The first line that says something: a description may start with a blank line.
    let (first, rest) = first_line(desc);
    // Text after the first line is hidden whatever the width. When the first line cannot be drawn
    // as markdown, the words of the whole description are the one line: links do not work there,
    // and its lines run together, so a description of several lines has the chevron too.
    let (text, more_lines) = if open {
        let whole = Some(desc).filter(|d| markdown::is_cheap(d)).and_then(md);
        (whole.unwrap_or_else(|| plain(desc.to_owned(), p)), true)
    } else {
        let line = markdown::header_inline(first)
            .filter(|line| markdown::is_cheap(line))
            .and_then(|line| md(&line));
        match line {
            Some(line) => (line, hides_text(desc, first, rest)),
            None => {
                let several = desc.trim().contains(['\n', '\r']);
                (plain(one_line(desc), p), several)
            }
        }
    };
    // The text is laid out at its full height inside a box that cuts it, and reports that
    // height: more than a line means the box hides some. The chevron's width is kept free
    // whether or not it shows, so showing it cannot change what fits.
    let measured = room.key.clone();
    let text = col()
        .key(format!("description-text-{}-{open}", room.key))
        .w_full()
        .child(text)
        .on_layout_tx(move |s: &mut RiverApp, [_, _, _, h], tx: &mut rune::Tx| {
            if s.chat.description_h.0 == measured && s.chat.description_h.1 == h {
                // It only moved, as the open text does on every frame of a scroll.
                tx.live_only();
            } else {
                s.chat.description_h = (measured.clone(), h);
            }
        });
    let height = match &chat.description_h {
        (of, h) if *of == room.key => *h,
        _ => 0.0,
    };
    // The history keeps a readable height beside a tall composer or a name of two lines, down to
    // the least height this text can be read in.
    let spare = super::search::spare_h(heights.window, heights.composer) + DESCRIPTION_LINE_H
        - (heights.title - TITLE_LINE_H).max(0.0);
    let max_h = DESCRIPTION_MAX_H
        .min(heights.window * 0.3)
        .min(spare)
        .max(DESCRIPTION_MIN_H);
    let area = col().min_w(0.0).shrink();
    let area = if open {
        area.key("description-scroll")
            .max_h(max_h)
            .label("Room description")
            // A stop for the keyboard only while there is something to scroll.
            .focusable(height > max_h)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            // The faded edge says there is more to scroll to.
            .scroll_edge_fade(24.0)
            .child(text)
            .scroll_bar(k)
    } else {
        area.key("description-line")
            .max_h(DESCRIPTION_LINE_H)
            .clip_soft(0.0)
            .child(text)
    };
    let mut line = row()
        .key("description-open")
        .w_full()
        .min_w(0.0)
        .items_start()
        .child(area);
    if !open {
        // A press on the text between links opens the dialog; a link keeps its own press. The
        // whole text is for reading and scrolling, so a press on it does nothing.
        line = line
            .cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut RiverApp| s.chat.open_details());
    }
    if open || more_lines || height > DESCRIPTION_LINE_H * 1.5 {
        let name = if open {
            "Show less of the description"
        } else {
            "Show the whole description"
        };
        line = line.child(
            row()
                .key("description-toggle")
                .role("button")
                .label(name)
                .help(name)
                .expanded(open)
                .focusable(true)
                .size(DESCRIPTION_TOGGLE_W, DESCRIPTION_TOGGLE_W)
                // Centred on the first line, without making the header taller.
                .my((DESCRIPTION_LINE_H - DESCRIPTION_TOGGLE_W) / 2.0)
                .radius(6.0)
                .center()
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut RiverApp| s.chat.toggle_description())
                .child(
                    icon(
                        if open {
                            &icons::CHEVRON_UP
                        } else {
                            &icons::CHEVRON_DOWN
                        },
                        14.0,
                    )
                    .color(p.text_secondary),
                ),
        );
    } else {
        line = line.child(el().size(DESCRIPTION_TOGGLE_W, 1.0));
    }
    line
}

/// The words of the whole description as one line.
fn one_line(desc: &str) -> String {
    // Markdown draws nothing for `[label]: address`, so a text with one is kept as written, as
    // the open description does. An image is drawn as its words, and can be such a label.
    let defines = markdown::is_cheap(desc) && {
        let words = markdown::images_to_text(desc);
        markdown::is_cheap(&words) && links::has_definitions(&words)
    };
    let joined = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let words = if defines {
        String::new()
    } else {
        joined(&markdown::strip(desc))
    };
    // Nor does it draw words after an opening code fence, which may be all there is.
    if words.is_empty() {
        joined(desc)
    } else {
        words
    }
}

/// The header's description where it cannot be drawn as markdown.
fn plain(text: String, p: &Palette) -> El {
    label(text, st::SMALL, p.text_muted).wrap_anywhere()
}

/// The first line of `desc` with text on it, and everything after that line. The line keeps its
/// indent, which can make it code.
fn first_line(desc: &str) -> (&str, &str) {
    let blank = desc.len() - desc.trim_start().len();
    let start = desc[..blank].rfind(['\n', '\r']).map_or(0, |i| i + 1);
    let desc = &desc[start..];
    let (first, rest) = desc.split_once('\n').unwrap_or((desc, ""));
    (first.trim_end(), rest)
}

/// Whether `rest`, the lines of `desc` after `first`, has text the header's one line leaves out.
/// Symbols alone may be markup (a rule) or text (`+++`): they are text when markdown draws them.
fn hides_text(desc: &str, first: &str, rest: &str) -> bool {
    says_something(rest)
        || (!rest.trim().is_empty() && markdown::strip(desc) != markdown::strip(first))
}

/// Whether `text` surely has something to read: more than the symbols that can be a rule, the
/// underline of a heading or an empty list item.
fn says_something(text: &str) -> bool {
    text.chars()
        .any(|c| !c.is_whitespace() && !matches!(c, '=' | '-' | '*' | '_' | '#' | '>' | '+'))
}

/// Estimated height in points of one unvisited row in the conversation history virtual list
/// (a day divider, join line, or message group).
const HISTORY_ROW_ESTIMATE: f32 = 72.0;

/// Rooms with more than this many messages + join lines use Rune's `virtual_rows` windowing so
/// multi-thousand-message rooms keep a bounded element tree. Smaller rooms still memoize every
/// row via `rune::memo`, while avoiding virtual height-estimate drift on exact scroll offsets.
const VIRTUALIZE_HISTORY_THRESHOLD: usize = 80;

/// Maximum consecutive messages placed into one virtualized group row. Longer single-author
/// runs (such as bot bursts) split into flush continuation chunks so virtualization stays fine-
/// grained and Tab focus at the bottom never pulls in rows far above the viewport.
const MAX_GROUP_MESSAGES: usize = 2;

pub(super) enum HistoryItem {
    Day {
        day: u32,
        spaced: bool,
    },
    Join {
        index: usize,
        spaced: bool,
    },
    Group {
        author: model::MemberId,
        range: Range<usize>,
        continuation: bool,
        spaced: bool,
    },
}

/// Flattened, cached row plan for the open room's virtualized conversation history.
pub(super) struct HistoryPlan {
    room_key: String,
    rooms_rev: u64,
    day_zero: i64,
    today: u32,
    version: u64,
    items: Vec<HistoryItem>,
    keys: Vec<String>,
    present: HashSet<model::MessageId>,
    member_by_id: HashMap<model::MemberId, usize>,
    msg_to_group: HashMap<String, String>,
}

impl HistoryPlan {
    fn build(room: &Room, rooms_rev: u64, day_zero: i64, today: u32, prev: Option<&Self>) -> Self {
        let present: HashSet<model::MessageId> = room.messages.iter().map(|m| m.id).collect();
        let mut member_by_id: HashMap<model::MemberId, usize> =
            HashMap::with_capacity(room.members.len());
        for (idx, m) in room.members.iter().enumerate() {
            member_by_id.entry(m.id).or_insert(idx);
        }
        let chunk_cap = if room.messages.len() + room.joins.len() > VIRTUALIZE_HISTORY_THRESHOLD {
            MAX_GROUP_MESSAGES
        } else {
            usize::MAX
        };
        let mut items = Vec::new();
        let mut keys = Vec::new();
        let mut msg_to_group = HashMap::with_capacity(room.messages.len());
        let mut day = None;
        let mut seen_days: HashMap<u32, usize> = HashMap::new();
        let push_day = |time: u32,
                        day: &mut Option<u32>,
                        seen_days: &mut HashMap<u32, usize>,
                        items: &mut Vec<HistoryItem>,
                        keys: &mut Vec<String>| {
            let d = time / MINUTES_PER_DAY;
            if *day != Some(d) {
                *day = Some(d);
                let spaced = !items.is_empty();
                items.push(HistoryItem::Day { day: d, spaced });
                let n = seen_days.entry(d).or_insert(0);
                *n += 1;
                if *n == 1 {
                    keys.push(format!("day-{d}"));
                } else {
                    keys.push(format!("day-{d}-{n}"));
                }
            }
        };
        let mut at = 0;
        let mut join_idx = 0;
        loop {
            while join_idx < room.joins.len()
                && room.joins[join_idx].before.min(room.messages.len()) <= at
            {
                let j = &room.joins[join_idx];
                push_day(j.time, &mut day, &mut seen_days, &mut items, &mut keys);
                let spaced = !items.is_empty();
                items.push(HistoryItem::Join {
                    index: join_idx,
                    spaced,
                });
                keys.push(format!("join-{}-item", j.key));
                join_idx += 1;
            }
            let end = room
                .joins
                .get(join_idx)
                .map_or(room.messages.len(), |j| j.before.min(room.messages.len()));
            if at >= room.messages.len() && join_idx >= room.joins.len() {
                break;
            }
            let mut offset = at;
            for group in model::groups(&room.messages[at..end]) {
                let len = group.messages.len();
                push_day(
                    group.messages[0].time,
                    &mut day,
                    &mut seen_days,
                    &mut items,
                    &mut keys,
                );
                let mut pos = 0;
                while pos < len {
                    let chunk_len = (len - pos).min(chunk_cap);
                    let chunk_start = offset + pos;
                    let chunk_end = chunk_start + chunk_len;
                    let chunk_first_key = room.messages[chunk_start].key.clone();
                    let continuation = pos > 0;
                    let spaced = !continuation && !items.is_empty();
                    for m in &room.messages[chunk_start..chunk_end] {
                        msg_to_group.insert(m.key.clone(), chunk_first_key.clone());
                    }
                    keys.push(format!("group-{chunk_first_key}"));
                    items.push(HistoryItem::Group {
                        author: group.author,
                        range: chunk_start..chunk_end,
                        continuation,
                        spaced,
                    });
                    pos += chunk_len;
                }
                offset += len;
            }
            at = end;
        }
        // Keep `version` unchanged across pure appends in the same room so Rune's
        // `virtual_rows_append_only` skips rekeying the prefix.
        let version = match prev {
            Some(p)
                if p.room_key == room.key
                    && p.keys.len() <= keys.len()
                    && keys[..p.keys.len()] == p.keys[..] =>
            {
                p.version
            }
            Some(p) => p.version.wrapping_add(1),
            None => 1,
        };
        HistoryPlan {
            room_key: room.key.clone(),
            rooms_rev,
            day_zero,
            today,
            version,
            items,
            keys,
            present,
            member_by_id,
            msg_to_group,
        }
    }

    fn member<'a>(&self, room: &'a Room, id: model::MemberId) -> Option<&'a Member> {
        self.member_by_id
            .get(&id)
            .and_then(|&idx| room.members.get(idx))
    }

    fn nickname<'a>(&self, room: &'a Room, id: model::MemberId) -> &'a str {
        self.member(room, id)
            .map_or("Unknown", |m| m.nickname.as_str())
    }

    /// [`Member::shown_name`]: the name with its tag when it collides (freenet/river#1213).
    fn shown_name(&self, room: &Room, id: model::MemberId) -> String {
        self.member(room, id)
            .map_or_else(|| "Unknown".to_owned(), Member::shown_name)
    }
}

impl HistoryPlan {
    /// The copy of a selection that reaches the body text of `keys`' messages (two or more):
    /// those messages whole, built from `room` as the conversation shows them. Built when the
    /// selection is made, not on every rebuild of the plan.
    fn transcript(&self, room: &Room, keys: &[String]) -> Option<String> {
        let wanted: HashSet<&str> = keys.iter().map(String::as_str).collect();
        let mut at: Vec<usize> = room
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| wanted.contains(m.key.as_str()))
            .map(|(i, _)| i)
            .collect();
        if at.len() < 2 {
            return None;
        }
        at.sort_unstable();
        // The groups the conversation draws: `model::groups` over the span, and a new one
        // wherever a join line sits between two messages.
        let (first, last) = (at[0], at[at.len() - 1]);
        let mut group_of = vec![0usize; last - first + 1];
        let mut next = 0usize;
        let mut idx = first;
        for g in model::groups(&room.messages[first..=last]) {
            next += 1;
            for _ in 0..g.messages.len() {
                group_of[idx - first] = next;
                idx += 1;
            }
        }
        let join_positions: HashSet<usize> = room.joins.iter().map(|j| j.before).collect();
        let joined_before = |i: usize| join_positions.contains(&i);
        let mut bump = 0usize;
        for i in first + 1..=last {
            if joined_before(i) {
                bump += 1;
            }
            group_of[i - first] += bump * 1_000_000;
        }
        let items: Vec<CopyItem> = at
            .iter()
            .map(|&i| {
                let m = &room.messages[i];
                CopyItem {
                    group: group_of[i - first],
                    author: self.shown_name(room, m.author),
                    time: model::clock(m.time),
                    quote: self.copy_quote(room, m),
                    text: m.text.clone(),
                }
            })
            .collect();
        Some(format_messages_for_copy(&items))
    }

    /// What the quote strip over a reply says, as `message_el` draws it: the author and the
    /// preview, or "Original message unavailable" when the target is not in the room.
    fn copy_quote(&self, room: &Room, m: &Message) -> Option<CopyQuote> {
        if m.reply_gone
            || m.reply_to
                .as_ref()
                .is_some_and(|r| !self.present.contains(&r.message))
        {
            return Some(CopyQuote {
                author: None,
                text: "Original message unavailable".to_owned(),
            });
        }
        m.reply_to.as_ref().map(|r| CopyQuote {
            author: Some(self.shown_name(room, r.author)),
            text: r.preview.clone(),
        })
    }
}

impl Chat {
    /// Called when the history's text selection changes: remembers the transcript for a
    /// selection that reaches the body text of two or more messages (`message_copy`), so the
    /// copy hook can answer without the room. Nothing is built while a drag is still going.
    pub(super) fn note_history_selection(&self, change: &rune::SelectionChange) {
        let mut slot = self.copy_slot.borrow_mut();
        *slot = None;
        if change.dragging() {
            return;
        }
        let Some(sel) = change.selection() else {
            return;
        };
        // Rune stopped collecting a very long selection: copy natively rather than a
        // transcript that skips messages.
        if sel.truncated() {
            return;
        }
        let keys = super::message_copy::picked_keys(sel);
        if keys.len() < 2 {
            return;
        }
        let Some(room) = self.room() else {
            return;
        };
        let plan = self.history_plan(room);
        if let Some(text) = plan.transcript(room, &keys) {
            *slot = Some((sel.text().to_owned(), text));
        }
    }
}

/// The transcript made for `selection`, when it is the selection last noted: the drawn text is
/// the same, so a selection changed since (and not yet heard) is left to Rune's copy.
fn copy_for_selection(slot: &super::CopySlot, selection: &rune::TextSelection) -> Option<String> {
    let held = slot.borrow();
    let (drawn, text) = held.as_ref()?;
    (drawn == selection.text()).then(|| text.clone())
}

impl Chat {
    pub(super) fn history_plan(&self, room: &Room) -> Rc<HistoryPlan> {
        let mut cache = self.history_cache.borrow_mut();
        if let Some(cached) = cache.as_ref()
            && cached.room_key == room.key
            && cached.rooms_rev == self.rooms_rev
            && cached.day_zero == self.day_zero
            && cached.today == self.today
        {
            return Rc::clone(cached);
        }
        let next = Rc::new(HistoryPlan::build(
            room,
            self.rooms_rev,
            self.day_zero,
            self.today,
            cache.as_deref(),
        ));
        *cache = Some(Rc::clone(&next));
        // A transcript made from the old rooms (a rename, an edit, a deleted target, a new
        // message) must not be pasted for the same selection.
        *self.copy_slot.borrow_mut() = None;
        next
    }

    /// The `first_key` of the message group holding `msg_key` in `room_key`, so `apply_reveal`
    /// can address an unmounted virtual row as `group-{first}/row-{msg}/msg-{msg}`.
    pub(super) fn history_group_for(&self, room_key: &str, msg_key: &str) -> Option<String> {
        let room = self.rooms().iter().find(|r| r.key == room_key)?;
        let plan = self.history_plan(room);
        plan.msg_to_group.get(msg_key).cloned()
    }

    /// Whether the history row holding `msg_key` is among `rows`, the rows in view. True for any
    /// message of a room short enough that every row is kept drawn.
    pub(super) fn history_row_in(
        &self,
        room: &Room,
        msg_key: &str,
        rows: Option<&std::ops::Range<usize>>,
    ) -> bool {
        if room.messages.len() + room.joins.len() <= VIRTUALIZE_HISTORY_THRESHOLD {
            return room.message_by_key(msg_key).is_some();
        }
        let plan = self.history_plan(room);
        let (Some(rows), Some(first)) = (rows, plan.msg_to_group.get(msg_key)) else {
            return false;
        };
        let key = format!("group-{first}");
        plan.keys
            .iter()
            .take(rows.end)
            .skip(rows.start)
            .any(|k| *k == key)
    }
}

fn history(chat: &Chat, room: &Room, p: &Palette, k: &Kit) -> El {
    if room.messages.is_empty() && room.joins.is_empty() {
        return col()
            .key("history-empty")
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .center()
            .gap(10.0)
            .child(
                el().size(56.0, 56.0)
                    .radius(16.0)
                    .center()
                    .fill(p.surface)
                    .border(1.0, p.line)
                    .child(icon(&icons::CHAT, 26.0).color(p.text_muted)),
            )
            .child(label("No messages yet", st::TITLE, p.text).mt(6.0))
            .child(label(
                format!("Be the first to say something in {}.", room.name),
                st::BODY,
                p.text_secondary,
            ));
    }
    let plan = chat.history_plan(room);
    let copy_slot = Rc::clone(&chat.copy_slot);
    let count = plan.items.len();
    let version = plan.version;
    let dark = st::is_dark();
    let room_key = room.key.clone();
    let items = if room.messages.len() + room.joins.len() > VIRTUALIZE_HISTORY_THRESHOLD {
        let plan_keys = Rc::clone(&plan);
        let plan_build = plan;
        col()
            .key("history")
            .w_full()
            .max_w(COLUMN_MAX_W)
            .self_center()
            .pt(16.0)
            .pb(26.0)
            .growth(GrowthSpec::default())
            .instant_changes()
            .virtual_rows(
                count,
                HISTORY_ROW_ESTIMATE,
                move |_s: &RiverApp, i: usize| Cow::Owned(plan_keys.keys[i].clone()),
                move |s: &RiverApp, i: usize| {
                    build_history_row(&s.chat, &room_key, &plan_build, i, dark)
                },
            )
            .virtual_rows_version(version)
            .virtual_rows_append_only()
            .on_visible_rows(|s: &mut RiverApp, rows| {
                s.chat.inbox.set_rows(rows);
                false
            })
    } else {
        let mut list = col()
            .key("history")
            .w_full()
            .max_w(COLUMN_MAX_W)
            .self_center()
            .pt(16.0)
            .pb(26.0);
        for i in 0..count {
            list = list.child(build_history_row(chat, &room_key, &plan, i, dark));
        }
        list
    };
    // Keyed by room, so each room's viewport is its own: a room opens at its newest message
    // instead of at the offset the previous room was scrolled to.
    let scroll_key = format!("history-scroll-{}", room.key);
    let mut frame = col()
        .key("history-frame")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(
            col()
                .key(scroll_key.clone())
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .children(super::message_history::older_button(chat, room, p))
                .child(
                    items
                        .selection_group(true)
                        // A selection across messages copies as a transcript (author,
                        // quote, text) built from the messages when it was made
                        // (`note_history_selection`); inside one message it is Rune's copy.
                        .on_selection_change(|s: &mut RiverApp, change, tx| {
                            tx.live_only();
                            s.chat.note_history_selection(change);
                        })
                        .selection_copy(move |sel| copy_for_selection(&copy_slot, sel)),
                )
                .scroll(ScrollSpec { stick_bottom: true })
                // Focusable, so a click on the history puts keyboard focus on it and Up and
                // Down scroll it by a line (rune does that for a focused scroll view), as in
                // the web UI where the arrows scroll the page when no field has focus.
                .focusable(true)
                .label("Conversation history")
                .scroll_edge_fade(40.0)
                .on_at_bottom(|s: &mut RiverApp, at| s.chat.set_at_bottom(at))
                .on_scroll_offset(chat.history_probe(scroll_key.clone()))
                .drawn_rect_into(&chat.inbox.view.0)
                // Room for the bar's track, so nothing at the right edge sits under it.
                .pr(ScrollBarStyle::from_kit(k).strip())
                .scroll_bar(k),
        );
    // Latest: the web UI's round button in the corner, while the newest message is off screen.
    if !chat.at_bottom {
        frame = frame.child(
            row()
                .key("latest")
                .role("button")
                .label("Scroll to latest message")
                .help("Latest")
                .size(40.0, 40.0)
                .radius(20.0)
                .center()
                .fill(p.surface)
                .border(1.0, p.line)
                .shadow(8.0, 24.0, p.shadow)
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .pin(None, None, Some(16.0), Some(16.0))
                .on_press_tx(move |_: &mut RiverApp, tx: &mut rune::Tx| {
                    tx.scroll_to_bottom(scroll_key.clone())
                })
                .child(icon(&icons::CHEVRON_DOWN, 18.0).color(p.text_muted)),
        );
    }
    frame
}

fn build_history_row(
    chat: &Chat,
    room_key: &str,
    plan: &HistoryPlan,
    index: usize,
    dark: bool,
) -> El {
    // Scroll-only remounts skip `view()`, so restore the window's theme before reading `palette()`.
    st::set_dark(dark);
    let p = st::palette();
    let k = Kit::neutral(dark);
    let Some(room) = chat.rooms().iter().find(|r| r.key == room_key) else {
        return el();
    };
    let Some(item) = plan.items.get(index) else {
        return el();
    };
    let row_key = &plan.keys[index];
    match item {
        HistoryItem::Day { day, spaced } => {
            let d = *day;
            let spaced = *spaced;
            let version = (dark, d, spaced, chat.day_zero, chat.today);
            rune::memo(row_key.clone(), version, || {
                let text = model::day_label(
                    chat.day_zero + i64::from(d),
                    chat.day_zero + i64::from(chat.today),
                );
                let div = day_divider_body(text, &p);
                // Virtual rows must carry vertical spacing inside their border box (padding, not
                // outer margin) because Rune's virtual prefix sums and `reveal_row` growth math
                // sum border-box heights only.
                if spaced {
                    col().w_full().pt(14.0).child(div)
                } else {
                    div
                }
            })
        }
        HistoryItem::Join {
            index: join_idx,
            spaced,
        } => {
            let Some(j) = room.joins.get(*join_idx) else {
                return el();
            };
            let spaced = *spaced;
            let open = j.names.len() > 2 && chat.joins_open.contains(&j.key);
            let mut h = std::collections::hash_map::DefaultHasher::new();
            dark.hash(&mut h);
            spaced.hash(&mut h);
            room.key.hash(&mut h);
            j.key.hash(&mut h);
            j.time.hash(&mut h);
            j.names.hash(&mut h);
            open.hash(&mut h);
            chat.day_zero.hash(&mut h);
            rune::memo(row_key.clone(), h.finish(), || {
                let body = join_el_body(chat, j, &p);
                if spaced {
                    col().w_full().pt(14.0).child(body)
                } else {
                    body
                }
            })
        }
        HistoryItem::Group {
            author,
            range,
            continuation,
            spaced,
        } => {
            let Some(messages) = room.messages.get(range.clone()) else {
                return el();
            };
            if messages.is_empty() {
                return el();
            }
            let continuation = *continuation;
            let spaced = *spaced;
            let imitations = chat.imitations();
            let author_id = *author;
            let author_member = plan.member(room, author_id);
            let authority = crate::address::current_authority();
            let mut h = std::collections::hash_map::DefaultHasher::new();
            dark.hash(&mut h);
            continuation.hash(&mut h);
            spaced.hash(&mut h);
            authority.hash(&mut h);
            room.key.hash(&mut h);
            chat.day_zero.hash(&mut h);
            room.me.hash(&mut h);
            room.send_block.is_some().hash(&mut h);
            author_id.hash(&mut h);
            author_hue(chat, room, author_member).hash(&mut h);
            if let Some(a) = author_member {
                true.hash(&mut h);
                a.nickname.hash(&mut h);
                a.tag.hash(&mut h);
                a.full_id.hash(&mut h);
                (a.role as u8).hash(&mut h);
                a.deputy_tooltip().hash(&mut h);
                format!("{:?}", room.newcomer(a.full_id)).hash(&mut h);
            } else {
                false.hash(&mut h);
            }
            author_member
                .and_then(|m| imitations.get(room, m.id))
                .map(|i| i.text)
                .hash(&mut h);
            let flashing = chat.flashing();
            let picker = chat.picker.as_deref();
            messages.len().hash(&mut h);
            for m in messages {
                m.key.hash(&mut h);
                m.id.hash(&mut h);
                m.time.hash(&mut h);
                m.delay_secs.hash(&mut h);
                m.md.hash(&mut h);
                m.text.hash(&mut h);
                m.source.is_empty().hash(&mut h);
                m.edited.hash(&mut h);
                m.reply_gone.hash(&mut h);
                if let Some(r) = &m.reply_to {
                    true.hash(&mut h);
                    r.message.hash(&mut h);
                    r.author.hash(&mut h);
                    plan.present.contains(&r.message).hash(&mut h);
                    plan.shown_name(room, r.author).hash(&mut h);
                    r.preview.hash(&mut h);
                } else {
                    false.hash(&mut h);
                }
                if let Some(pend) = &m.pending {
                    true.hash(&mut h);
                    pend.entry.hash(&mut h);
                    pend.retry.hash(&mut h);
                    pend.failed.hash(&mut h);
                } else {
                    false.hash(&mut h);
                }
                m.reactions.len().hash(&mut h);
                for r in &m.reactions {
                    r.emoji.hash(&mut h);
                    r.by.len().hash(&mut h);
                    r.by.contains(&room.me).hash(&mut h);
                    for id in &r.by {
                        plan.shown_name(room, *id).hash(&mut h);
                    }
                }
                (flashing == Some(m.key.as_str())).hash(&mut h);
                (picker == Some(m.key.as_str())).hash(&mut h);
            }
            rune::memo(row_key.clone(), h.finish(), || {
                let body = group_el_body(
                    chat,
                    room,
                    author_id,
                    messages,
                    continuation,
                    plan,
                    &imitations,
                    &p,
                    &k,
                );
                if spaced {
                    col().w_full().pt(14.0).child(body)
                } else {
                    body
                }
            })
        }
    }
}

/// A join line, as the web UI's `msg-event`: the icon in the avatar column, then one quiet line
/// with the names in bold and the time. It has no actions and nothing to press; three or more
/// people are named in its tooltip. Returned without an outer key because its `memo` wrapper
/// supplies `join-{key}-item`.
fn join_el_body(chat: &Chat, j: &model::Join, p: &Palette) -> El {
    let (mut line, bold) = j.line();
    let said = line.clone();
    line.push_str(" \u{b7} ");
    line.push_str(&model::clock(j.time));
    let spans = bold
        .into_iter()
        .map(|r| {
            rune::Span::new(r.start, r.end)
                .bold()
                .color(p.text_secondary)
        })
        .collect();
    let text = rune::rich(line, spans)
        .font(st::JOIN)
        .color(p.text_muted)
        .shrink()
        .selectable(true);
    let when = model::full_time(chat.day_zero, j.time);
    let key = format!("join-{}", j.key);
    let icon_cell = el()
        .w(GUTTER)
        .center()
        .child(icon(&icons::JOIN, 14.0).color(p.text_muted));
    // Three or more are counted, not named: pressing the line (or Space or Enter on it) lists
    // them, as the web UI's `details` does, and the names are in its label and tooltip too.
    let names = j.names.join(", ");
    let counted = j.names.len() > 2;
    let open = counted && chat.joins_open.contains(&j.key);
    let mut line_row = row()
        .key(key.clone())
        .w_full()
        .pt(3.0)
        .pb(3.0)
        .pr(24.0)
        .center_y()
        .child(icon_cell)
        .child(text);
    if counted {
        let toggle_key = j.key.clone();
        let toggle = move |s: &mut RiverApp| {
            if !s.chat.joins_open.remove(&toggle_key) {
                s.chat.joins_open.insert(toggle_key.clone());
            }
        };
        let on_enter = toggle.clone();
        line_row = line_row
            .role("button")
            .label(format!("{said} at {when}: {names}"))
            .help(names.clone())
            .focusable(true)
            .cursor(rune::Cursor::Pointer)
            .on_press(toggle)
            // Space presses a focused control; Return is the app's to take.
            .on_key(move |s: &mut RiverApp, ev, _| {
                let enter = ev.key == rune::Key::Enter && ev.mods == rune::Mods::default();
                if enter {
                    on_enter(s);
                }
                enter
            });
    } else {
        line_row = line_row.label(format!("{said} at {when}"));
    }
    // Always a column, so the line keeps its place in the tree (and the keyboard focus) when
    // the names open under it.
    let mut c = col().w_full().child(line_row);
    if open {
        c = c.child(
            row().w_full().pr(24.0).pb(3.0).child(el().w(GUTTER)).child(
                label(names, st::JOIN, p.text_muted)
                    .key(format!("{key}-names"))
                    .wrap()
                    .shrink()
                    .selectable(true),
            ),
        );
    }
    c
}

pub(super) fn day_divider_body(text: String, p: &Palette) -> El {
    row()
        .w_full()
        .px(24.0)
        .pt(12.0)
        .gap(14.0)
        .center_y()
        .child(el().grow(1.0).h(1.0).fill(p.line))
        .child(label(text, st::SMALL_STRONG, p.text_muted))
        .child(el().grow(1.0).h(1.0).fill(p.line))
}

/// The disc with a member's initials, in the hue [`Chat::avatar_hue`] gives them.
pub(super) fn avatar(member: Option<&Member>, hue: u16, size: f32) -> El {
    let name = member.map_or("?", |m| m.nickname.as_str());
    let (bg, fg) = st::avatar_colors(hue);
    el().size(size, size)
        .radius(size / 2.0)
        .center()
        .fill(bg)
        .child(
            text(model::initials(name))
                .font(TextStyle::new((size * 0.38).round(), 700.0))
                .color(fg),
        )
}

/// The hue of a message's author. The view lists everyone who wrote, so there is one.
fn author_hue(chat: &Chat, room: &Room, author: Option<&Member>) -> u16 {
    chat.avatar_hue(&room.key, author.map_or(0, |m| m.full_id))
}

/// An outlined small-caps tag after a name ("OWNER").
fn tag(s: &str, p: &Palette) -> El {
    row()
        .key(format!("tag-{}", s.to_lowercase()))
        .h(18.0)
        .px(5.0)
        .radius(4.0)
        .center()
        .border(1.0, p.line_strong)
        .child(label(s.to_owned(), st::TAG, p.text_secondary))
}

/// The "DEPUTY" tag after a deputy's name: the web UI's `message-author-deputy-badge`, the same
/// outlined small caps as the OWNER tag with the shield before the word. `tooltip` says who
/// appointed them and whether they can ban you.
fn deputy_tag(tooltip: String, p: &Palette) -> El {
    row()
        .key("tag-deputy")
        .h(18.0)
        .px(5.0)
        .gap(3.0)
        .radius(4.0)
        .center()
        .border(1.0, p.line_strong)
        .label(tooltip.clone())
        .help(tooltip)
        .child(icon(&icons::SHIELD, 11.0).color(p.text_secondary))
        .child(label("DEPUTY".to_owned(), st::TAG, p.text_secondary))
}

/// One author's run of messages. Each message is its own row, as in the web UI: the first
/// carries the avatar and the name line, and the others show their time in the gutter while
/// the pointer is over them. Returned without an outer key because its `memo` wrapper supplies
/// `group-{first.key}`.
#[allow(clippy::too_many_arguments)]
fn group_el_body(
    chat: &Chat,
    room: &Room,
    author_id: model::MemberId,
    messages: &[Message],
    continuation: bool,
    plan: &HistoryPlan,
    imitations: &super::member_modal::Imitations,
    p: &Palette,
    k: &Kit,
) -> El {
    let first = &messages[0];
    let author = plan.member(room, author_id);
    let mine = author_id == room.me;
    let (mut face, mut name_row) = if continuation {
        (None, None)
    } else {
        let mut face = avatar(author, author_hue(chat, room, author), AVATAR);
        if mine {
            // Your own avatar has a ring around it, outside the disc.
            let outer = AVATAR + 2.0 * (RING_GAP + RING_W);
            face = el()
                .size(outer, outer)
                .radius(outer / 2.0)
                .center()
                .border(RING_W, p.accent)
                .child(face);
        }
        // The avatar and the name open the author's dialog, as in the web UI.
        let author_uid = author.map(|m| m.full_id);
        let author_name = plan.nickname(room, author_id);
        // The member-ID tag when another member's name looks the same (freenet/river#1213).
        let author_tag = author.and_then(|m| m.tag.as_deref());
        let author_label = super::name_tags::tagged(author_name, author_tag);
        if let Some(uid) = author_uid {
            face = face
                .key(format!("author-avatar-{}", first.key))
                .role("button")
                .label(format!("Member info: {author_label}"))
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut RiverApp| s.chat.open_member_full(uid));
        }
        let mut name = label(
            author_name.to_owned(),
            st::NAME,
            if mine { p.accent } else { p.text },
        );
        if let Some(uid) = author_uid {
            name = name
                .key(format!("author-name-{}", first.key))
                .role("button")
                .label(format!("Member info: {author_label}"))
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut RiverApp| s.chat.open_member_full(uid));
        }
        let mut name_row = row().gap(8.0).center_y().child(name);
        if let Some(t) = author_tag {
            name_row = name_row.child(super::view::id_tag(
                format!("author-id-tag-{}", first.key),
                author.map_or("", |m| m.nickname.as_str()),
                t,
                p,
            ));
        }
        if author.is_some_and(|m| m.role == Role::Owner) {
            name_row = name_row.child(tag("OWNER", p));
        } else if let Some(tooltip) = author.and_then(Member::deputy_tooltip) {
            name_row = name_row.child(deputy_tag(tooltip, p));
        }
        // A newcomer's NEW marker, which sponsors them for a viewer who can
        // (freenet/river#1222).
        if let Some(mark) = author.and_then(|m| {
            super::newcomer_sponsor::marker(room, m.full_id, &format!("message-{}", first.key), p)
        }) {
            name_row = name_row.child(mark);
        }
        // The web UI's `message-author-impersonation-warning`: after the role tags (a deputy's name
        // can collide with another's, so both can show), the sign and "Similar name", the tooltip
        // the full sentence.
        if let Some(i) = author.and_then(|m| imitations.get(room, m.id)) {
            name_row = name_row.child(
                row()
                    .key(format!("author-impersonation-{}", first.key))
                    .gap(4.0)
                    .center_y()
                    // The sentence is on the sign, as the web UI's `aria-label` is, so a screen
                    // reader finds it where the warning is.
                    .child(
                        label("\u{26a0}".to_owned(), st::SMALL_STRONG, p.warning_text)
                            .key(format!("author-impersonation-sign-{}", first.key))
                            .label(i.text)
                            .help(i.text),
                    )
                    .child(
                        label("Similar name".to_owned(), st::SMALL_STRONG, p.warning_text)
                            .help(i.text),
                    ),
            );
        }
        name_row = name_row.child(
            label(model::clock(first.time), st::SMALL, p.text_muted)
                .key(format!("time-{}", first.key))
                .help(model::time_help(chat.day_zero, first)),
        );
        (Some(face), Some(name_row))
    };
    let mut rows = col().w_full().radius(8.0);
    if mine {
        rows = rows.fill(p.own_row);
    }
    for (i, m) in messages.iter().enumerate() {
        let is_first = i == 0 && !continuation;
        let (gutter, content) = if is_first {
            (
                row()
                    .w(GUTTER)
                    .justify_center()
                    .pt(2.0)
                    .child(face.take().unwrap_or_else(el)),
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(4.0)
                    .child(name_row.take().unwrap_or_else(row))
                    .child(message_el(chat, room, m, plan, p, k)),
            )
        } else {
            (
                row().w(GUTTER).justify_center().pt(4.0).child(
                    label(model::clock(m.time), st::GUTTER_TIME, p.text_muted)
                        .key(format!("time-{}", m.key))
                        .help(model::time_help(chat.day_zero, m))
                        .group_opacity(0.0, 1.0),
                ),
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .child(message_el(chat, room, m, plan, p, k)),
            )
        };
        let flashing = chat.flashing() == Some(m.key.as_str());
        let mut line = row()
            .key(format!("row-{}", m.key))
            .w_full()
            .pt(if is_first { 6.0 } else { 3.0 })
            .pb(3.0)
            .pr(24.0)
            .radius(8.0)
            .items_start()
            .hover_group()
            .hover(if mine { p.own_row_hover } else { p.row_hover })
            .child(gutter)
            .child(content);
        if flashing {
            // Just jumped to from the search panel: marked until it fades out.
            line = line.fill(p.accent_soft);
        }
        if let Some(bar) = actions(chat, room, m, p) {
            line = line.child(bar);
        }
        rows = rows.child(line);
    }
    rows
}

/// A small icon button on a message's action bar.
fn action_button(
    key: String,
    name: &'static str,
    glyph: &'static rune::Icon,
    p: &Palette,
    press: impl Fn(&mut RiverApp) + 'static,
) -> El {
    row()
        .key(key)
        .role("button")
        .label(name)
        .help(name)
        .size(28.0, 28.0)
        .radius(6.0)
        .center()
        .hover(p.surface_hover)
        .cursor(rune::Cursor::Pointer)
        .on_press(press)
        .child(icon(glyph, 15.0).color(p.text_secondary))
}

/// React, Reply, and for your own messages Edit and Delete, shown while the pointer is over
/// the message, as the web UI's action cluster. `None` where the user can't act, and on a
/// message still on its way.
fn actions(chat: &Chat, room: &Room, m: &Message, p: &Palette) -> Option<El> {
    if room.send_block.is_some() || m.pending.is_some() {
        return None;
    }
    let k = &m.key;
    let mut bar = row()
        .key(format!("actions-{k}"))
        .gap(2.0)
        .padding(2.0)
        .radius(8.0)
        .fill(p.surface)
        .border(1.0, p.line)
        .pin(None, Some(-12.0), Some(16.0), None);
    // Always shown while its picker is open, so the picker stays tied to what opened it.
    if chat.picker.as_deref() != Some(k.as_str()) {
        bar = bar.group_opacity(0.0, 1.0);
    }
    let key = k.clone();
    bar = bar.child(action_button(
        format!("react-{k}"),
        "React",
        &icons::SMILE,
        p,
        move |s| s.chat.toggle_picker(&key),
    ));
    let key = k.clone();
    bar = bar.child(action_button(
        format!("reply-{k}"),
        "Reply",
        &icons::REPLY,
        p,
        move |s| s.chat.start_reply(&key),
    ));
    if m.author == room.me && !m.source.is_empty() {
        let key = k.clone();
        bar = bar.child(action_button(
            format!("edit-{k}"),
            "Edit",
            &icons::EDIT,
            p,
            move |s| s.chat.start_edit(&key),
        ));
    }
    if m.author == room.me {
        let key = k.clone();
        bar = bar.child(action_button(
            format!("delete-{k}"),
            "Delete",
            &icons::TRASH,
            p,
            move |s| s.chat.ask_delete(&key),
        ));
    }
    Some(bar)
}

/// The web UI's frequent reactions (`FREQUENT_EMOJIS` in
/// `ui/src/components/conversation/emoji_picker.rs`).
const QUICK_REACTIONS: &[&str] = &[
    "👍", "❤️", "😂", "👀", "🔥", "😮", "😢", "😡", "🎉", "🤔", "👋", "✅", "💯", "🙏", "😍", "👏",
];

/// The open reaction picker, mounted in the window's overlay layer under the message it
/// reacts to. The surface is modal with click-outside: Escape or a press anywhere outside it
/// closes it without reacting, and that press goes no further (another message's React button
/// needs a second press). Not shown where the message can't be reacted to.
pub(super) fn picker_overlay(chat: &Chat, room: &Room, p: &Palette, k: &Kit, layer: &mut Vec<El>) {
    let Some(m) = chat
        .picker
        .as_deref()
        .and_then(|key| room.messages.iter().find(|m| m.key == key))
        .filter(|m| room.send_block.is_none() && m.pending.is_none())
    else {
        return;
    };
    let surface = picker(room, m, p).modal(true, |s: &mut RiverApp| s.chat.picker = None);
    layer.push(rune_kit::popover::anchored(
        k,
        surface,
        &format!("msg-{}", m.key),
        rune_kit::Placement::BottomStart,
        4.0,
    ));
}

fn picker(room: &Room, m: &Message, p: &Palette) -> El {
    let mine = room.own_reaction(&m.key);
    let banner = room.reaction_picker_eviction_warning(mine.is_some());
    let mut strip = row().gap(2.0).flex_wrap();
    for (i, emoji) in QUICK_REACTIONS.iter().enumerate() {
        let (key, e) = (m.key.clone(), (*emoji).to_owned());
        let current = mine == Some(*emoji);
        let mut btn = row()
            .key(format!("pick-{}-{i}", m.key))
            .role("button")
            .label(format!("React with {emoji}"))
            .size(32.0, 32.0)
            .radius(6.0)
            .center()
            .fill(if current {
                p.accent_soft
            } else {
                Color::TRANSPARENT
            })
            .hover(p.surface_hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut RiverApp| s.chat.react(&key, &e))
            .child(label((*emoji).to_owned(), st::EMOJI, p.text));
        if let Some(warn) = room.reaction_eviction_warning(mine.is_some(), current) {
            btn = btn.help(warn);
        }
        strip = strip.child(btn);
    }
    if let Some(warn) = banner {
        col()
            .key(format!("picker-{}", m.key))
            .max_w(BODY_MAX_W)
            .gap(4.0)
            .padding(6.0)
            .radius(10.0)
            .fill(p.surface)
            .border(1.0, p.line_strong)
            .child(strip)
            .child(
                label(warn.to_owned(), st::SMALL, p.warning_text)
                    .key(format!("picker-eviction-warning-{}", m.key))
                    .wrap()
                    .w_full()
                    .px(4.0),
            )
    } else {
        strip
            .key(format!("picker-{}", m.key))
            .max_w(BODY_MAX_W)
            .padding(4.0)
            .radius(10.0)
            .fill(p.surface)
            .border(1.0, p.line_strong)
    }
}

/// Under a message of yours that the node has not taken: "Sending…", or why it was not sent
/// with Retry and Discard.
fn delivery(pending: &Pending, p: &Palette) -> El {
    let Some(reason) = &pending.failed else {
        return row()
            .key("sending")
            .child(label("Sending…", st::SMALL, p.text_muted));
    };
    let entry = pending.entry;
    let mut choices = row().gap(12.0);
    if pending.retry {
        choices = choices.child(text_button(
            format!("retry-{entry}"),
            "Retry",
            p.accent,
            move |s| s.chat.retry(entry),
        ));
    }
    choices = choices.child(text_button(
        format!("discard-{entry}"),
        "Discard",
        p.text_secondary,
        move |s| s.chat.discard(entry),
    ));
    col()
        .key("not-sent")
        .max_w(BODY_MAX_W)
        .gap(4.0)
        .child(
            // A reason that can't be retried says for itself what became of it.
            label(
                if pending.retry {
                    format!("Not sent. {reason}")
                } else {
                    reason.clone()
                },
                st::SMALL,
                p.danger,
            )
            .wrap()
            .w_full(),
        )
        .child(choices)
}

/// A pressable word, for small inline choices.
pub(super) fn text_button(
    key: String,
    name: &'static str,
    color: Color,
    press: impl Fn(&mut RiverApp) + 'static,
) -> El {
    row()
        .key(key)
        .role("button")
        .label(name)
        .cursor(rune::Cursor::Pointer)
        .on_press(press)
        .child(label(name, st::SMALL_STRONG, color))
}

fn message_el(
    chat: &Chat,
    room: &Room,
    m: &Message,
    plan: &HistoryPlan,
    p: &Palette,
    k: &Kit,
) -> El {
    let mut c = col().key(format!("msg-{}", m.key)).w_full().gap(5.0);
    if m.author != room.me && room.is_for_me(m) {
        // A mention counts as read once it was in view (`Chat::read_mentions_on_screen`), which
        // looks where this was drawn. Not `on_visible`: that goes by the window, and a message
        // scrolled behind the composer or the header is still inside the window.
        c = c
            .drawn_rect_into(&chat.inbox.rect_of(&m.key))
            .on_drawn_layout_tx(|_: &mut RiverApp, _, tx| {
                tx.live_only();
                tx.wake_after(super::mentions::LOOK_AGAIN);
            });
    }
    // As the web UI: a quote of a message that is in the room jumps to it; a reply whose
    // target is not (pruned, deleted, moderated) says so and is not pressable. The web UI
    // shows no author or preview then either.
    if m.reply_gone
        || m.reply_to
            .as_ref()
            .is_some_and(|r| !plan.present.contains(&r.message))
    {
        c = c.child(
            row()
                .key("reply")
                .max_w(BODY_MAX_W)
                .gap(6.0)
                .center_y()
                .min_w(0.0)
                .child(icon(&icons::REPLY, 13.0).color(p.text_muted))
                .child(
                    label("Original message unavailable", st::QUOTE, p.quote)
                        .truncate()
                        .shrink(),
                ),
        );
    } else if let Some(reply) = &m.reply_to {
        let author = plan.shown_name(room, reply.author);
        let target = reply.message;
        let line = format!("{author}  {}", reply.preview);
        let text = rune::rich(
            line,
            vec![
                rune::Span::new(0, author.len())
                    .bold()
                    .color(p.text_secondary),
            ],
        )
        .font(st::QUOTE)
        .color(p.quote)
        .truncate()
        .shrink();
        let strip = row()
            .key("reply")
            .max_w(BODY_MAX_W)
            .gap(6.0)
            .center_y()
            .min_w(0.0)
            .child(icon(&icons::REPLY, 13.0).color(p.text_muted))
            .child(text)
            .role("button")
            .label(format!("Jump to the message from {author}"))
            .focusable(true)
            .help("Jump to the original message")
            .radius(4.0)
            // Padding with a matching negative margin keeps the text where the body's is while
            // the hover fill extends past it.
            .px(4.0)
            .ml(-4.0)
            .py(1.0)
            .hover(p.surface_hover)
            .cursor(rune::Cursor::Pointer)
            // A drag that began here (to select the quote) must not jump when it ends over
            // the strip: Rune runs a press after a drag, so the drag marks itself.
            .on_drag(|s: &mut RiverApp, d: &mut rune::Drag, _| {
                s.chat.reply_press_drag(d);
            })
            .on_press(move |s: &mut RiverApp| {
                if !s.chat.reply_press_was_drag() {
                    s.chat.reply_jump(target, std::time::Instant::now());
                }
            })
            // Space presses a focused control; Return is the app's to take (as the archive
            // button does), and an HTML button takes it too.
            .on_key(move |s: &mut RiverApp, ev, _| {
                let enter = ev.key == rune::Key::Enter && ev.mods == rune::Mods::default();
                if enter {
                    s.chat.reply_jump(target, std::time::Instant::now());
                }
                enter
            });
        c = c.child(strip);
    }
    c = c.child(message_body(m, p, k));
    if let Some(pending) = &m.pending {
        c = c.child(delivery(pending, p));
    }
    // Pressing a reaction toggles yours: the same emoji removes it, another replaces it.
    let can_react = room.send_block.is_none() && m.pending.is_none();
    if !m.reactions.is_empty() {
        let mut pills = row().key("reactions").gap(5.0).pt(2.0).flex_wrap();
        for r in &m.reactions {
            let mine = r.by.contains(&room.me);
            // Who reacted, as the web UI's chip tooltip.
            let names =
                r.by.iter()
                    .map(|id| plan.shown_name(room, *id))
                    .collect::<Vec<_>>()
                    .join(", ");
            let own = room.own_reaction(&m.key);
            let base_help = if mine {
                format!("{names} (click to remove)")
            } else {
                names
            };
            let pill_help = match can_react
                .then(|| room.reaction_eviction_warning(own.is_some(), mine))
                .flatten()
            {
                Some(warn) => format!("{base_help}. {warn}"),
                None => base_help,
            };
            let mut pill = row().help(pill_help);
            if can_react {
                let (key, e) = (m.key.clone(), r.emoji.clone());
                pill = pill
                    .role("button")
                    .label(if mine {
                        format!("Remove your {} reaction", r.emoji)
                    } else {
                        format!("React with {}", r.emoji)
                    })
                    .cursor(rune::Cursor::Pointer)
                    .on_press(move |s: &mut RiverApp| s.chat.react(&key, &e));
            }
            pills = pills.child(
                pill.key(format!("reaction-{}-{}", m.key, r.emoji))
                    .h(26.0)
                    .px(8.0)
                    .gap(5.0)
                    .radius(13.0)
                    .center_y()
                    .fill(if mine { p.accent_soft } else { p.rail })
                    .border(1.0, if mine { p.accent_line } else { p.line })
                    .child(label(r.emoji.clone(), st::EMOJI, p.text))
                    .child(label(
                        r.by.len().to_string(),
                        st::SMALL_STRONG,
                        if mine { p.accent } else { p.text_secondary },
                    )),
            );
        }
        c = c.child(pills);
    }
    c
}

/// A message's text, with any web links in it styled and pressable.
pub(super) fn message_body(m: &Message, p: &Palette, k: &Kit) -> El {
    // Markdown that cannot be made safe to draw (`None`) falls back to the plain text.
    if !m.md.is_empty()
        && markdown::is_cheap(&m.md)
        && let Some(body) = markdown_body(m, p, k)
    {
        return body;
    }
    let mut content = m.text.clone();
    // Only URLs that pass the same checks as the markdown path, each to where it is safe to go
    // (a gateway URL opens on this node).
    let links: Vec<(std::ops::Range<usize>, String)> = model::links(&m.text)
        .into_iter()
        .filter_map(|r| links::plain_link_target(&m.text[r.clone()]).map(|u| (r, u)))
        .collect();
    let mut spans: Vec<rune::Span> = links
        .iter()
        .map(|(r, _)| {
            rune::Span::new(r.start, r.end)
                .color(p.accent)
                .underline(p.accent_line)
        })
        .collect();
    if m.edited {
        let start = content.len() + 2;
        content.push_str("  (edited)");
        spans.push(
            rune::Span::new(start, content.len())
                .color(p.text_muted)
                .size(12.0),
        );
    }
    let mut body = rune::rich(content, spans)
        .key(super::message_copy::BODY_KEY)
        .font(st::MESSAGE)
        .color(p.message)
        .w_full()
        .max_w(BODY_MAX_W)
        .selectable(true);
    for (r, url) in links {
        body = body.link(rune::Link::new(r, url).hover(rune::LinkPaint::new().underline(p.accent)));
    }
    body.on_link(|s: &mut RiverApp, url: &str, tx: &mut rune::Tx| {
        if s.chat.open_river_link(url) {
            return;
        }
        if markdown::openable(url) {
            let _ = tx.open_url(url.trim());
        }
    })
}

/// A message as markdown, then the `(edited)` mark under it.
fn markdown_body(m: &Message, p: &Palette, k: &Kit) -> Option<El> {
    let rendered = markdown::render(
        &m.md,
        true,
        st::MESSAGE,
        p.message,
        format!("md-{}", m.key),
        p,
        k,
        false,
    )?;
    // The history is one selection group, so a drag from one message into another selects
    // across them as in a browser; the message's own group would end the selection at its edge.
    let mut body = col()
        .key(super::message_copy::BODY_KEY)
        .w_full()
        .max_w(BODY_MAX_W)
        .child(rendered.selection_group(false));
    if m.edited {
        body = body.child(label("(edited)", st::SMALL, p.text_muted));
    }
    Some(body)
}

/// The composer's keys, in this order, each consuming the key when it acts:
///
/// 1. The @mention popup (`mention_key`, #914), whenever it is open, then the `:shortcode:` popup
///    (`shortcode_key`). They come first: Esc, Up and Enter belong to a popup while it is open.
/// 2. Escape: closes the emoji picker, and only then abandons a reply or an edit.
/// 3. Up in an empty composer: edits your last message.
pub(super) fn composer_key(s: &mut RiverApp, ev: &rune::KeyEvent) -> bool {
    // 1.
    s.chat.mention_sync();
    if s.chat.mention_key(ev) {
        return true;
    }
    // The `:shortcode:` popup is the mention popup's sibling; the two never open together.
    s.chat.shortcode_sync();
    if s.chat.shortcode_key(ev) {
        return true;
    }
    // 2.
    if ev.key == rune::Key::Escape {
        if s.chat.emoji_open {
            s.chat.emoji_open = false;
            return true;
        }
        if s.chat.cancel_compose() {
            return true;
        }
    }
    // 3.
    ev.key == rune::Key::Up && s.chat.composer.text.is_empty() && s.chat.edit_last()
}

fn composer(chat: &Chat, room: &Room, p: &Palette, k: &Kit) -> El {
    let can_send = room.send_block.is_none();
    let draft_size = chat.draft_size();
    let over = draft_size.is_some_and(|(bytes, max)| bytes > max);
    let has_text = can_send && !over && !chat.composer.text.trim().is_empty();
    let placeholder = format!("Message {}", room.name);
    // A multi-line field that grows with its text (up to eight lines), so Shift+Enter (or
    // Option+Enter) inserts a newline and plain Enter sends, as in the web UI. A word wider than
    // the box (a pasted URL) breaks onto the next line: the box scrolls only up and down, so a
    // word left on one line would carry the caret out of sight past its right edge.
    let mut input = super::with_spellcheck_menu(
        rune::text_input(&chat.composer, st::MESSAGE.lh(24.0))
            .key("composer-field")
            .wrap_anywhere()
            .w_full()
            .color(p.text)
            .placeholder(placeholder, p.text_muted)
            .caret(p.text, k.selection())
            .label("Message"),
        chat,
    );
    if can_send {
        input = input
            .on_input_key(|s: &mut RiverApp, ev, _| composer_key(s, ev))
            .on_edit(|s: &mut RiverApp| &mut s.chat.composer)
            .on_submit(|s: &mut RiverApp, _| {
                s.chat.send();
            });
    }
    // role "textbox" makes a press anywhere in the box (its padding too) focus the editor.
    let field = row()
        .key("composer-input")
        .role("textbox")
        .grow(1.0)
        .min_w(0.0)
        .px(8.0)
        .py(6.0)
        .child(rune::auto_grow(input, 1, COMPOSER_MAX_LINES));
    let mut send = row()
        .key("send")
        .role("button")
        .label("Send")
        .help("Send")
        .size(36.0, 36.0)
        .radius(8.0)
        .center()
        .hover(p.surface_hover)
        .cursor(rune::Cursor::Pointer)
        .on_press(|s: &mut RiverApp| {
            s.chat.send();
        })
        .child(icon(&icons::SEND, 20.0).color(if has_text { p.accent } else { p.text_muted }));
    if over {
        send = send.disabled(true).opacity(0.45);
    }
    if can_send
        && over
        && let Some((_, max)) = draft_size
    {
        send = send.help(format!("Message exceeds the {max} byte limit"));
    }
    let emoji = {
        let open = chat.emoji_open;
        row()
            .key("emoji")
            .role("button")
            .label(if open { "Close emoji picker" } else { "Emoji" })
            .help("Emoji")
            .size(36.0, 36.0)
            .radius(8.0)
            .center()
            .fill(if open {
                p.surface_hover
            } else {
                Color::TRANSPARENT
            })
            .hover(p.surface_hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut RiverApp| s.chat.toggle_emoji())
            .child(icon(&icons::SMILE, 19.0).color(if open { p.text } else { p.text_muted }))
    };
    let mut column = col()
        .key("composer")
        .w_full()
        .max_w(COLUMN_MAX_W)
        .self_center()
        .px(20.0)
        .pt(4.0)
        .pb(18.0)
        .gap(6.0);
    for n in &room.notices {
        column = column.child(notice(n, p));
    }
    // Told once after a join under a name another member already uses; information, so muted
    // (freenet/river#1213).
    if chat.join_name_notice(&room.key) {
        let key = room.key.clone();
        column = column.child(
            col()
                .key("join-name-notice")
                .w_full()
                .gap(4.0)
                .px(12.0)
                .py(8.0)
                .radius(8.0)
                .border(1.0, p.line_strong)
                .child(
                    label(
                        super::name_tags::NAME_TAKEN_ON_JOIN.to_owned(),
                        st::SMALL,
                        p.text_muted,
                    )
                    .wrap()
                    .w_full(),
                )
                .child(text_button(
                    "join-name-notice-dismiss".to_owned(),
                    "Dismiss",
                    p.text_secondary,
                    move |s| s.chat.dismiss_join_name_notice(&key),
                )),
        );
    }
    for (key, said) in chat.reply_notices(&room.key) {
        let key = key.to_owned();
        column = column.child(
            col()
                .key("reply-notice")
                .w_full()
                .gap(4.0)
                .px(12.0)
                .py(8.0)
                .radius(8.0)
                .border(1.0, p.line_strong)
                .child(label(said.to_owned(), st::SMALL, p.danger).wrap().w_full())
                .child(text_button(
                    "reply-notice-dismiss".to_owned(),
                    "Dismiss",
                    p.text_secondary,
                    move |s| s.chat.dismiss_reply_notice(&key),
                )),
        );
    }
    if let Some(reason) = &room.send_block {
        // A reader who cannot write gets this notice in place of the composer, not a greyed
        // box (freenet/river#1238). The messages above keep their normal look.
        column = column.child(read_only_notice(reason, p));
    } else {
        if let Some(rejoin) = &room.rejoin {
            column = column.child(rejoin_note(rejoin, p));
        }
        if let Some(bar) = mode_bar(chat, room, p) {
            column = column.child(bar);
        }
    }
    // A newcomer is told what the room keeps of their messages before it drops one, as the web
    // UI tells them above its composer.
    if can_send && let Some(note) = &room.newcomer_note {
        // Before the note: the next send would drop their oldest message (when editing,
        // `Mode::Edit` shows the edit-specific eviction warning in the mode bar instead).
        if !matches!(chat.mode, Mode::Edit { .. })
            && let Some(warning) = &room.newcomer_send_warning
        {
            column = column.child(
                label(warning.clone(), st::SMALL, p.warning_text)
                    .key("newcomer-send-warning")
                    .wrap()
                    .w_full()
                    .px(4.0),
            );
        }
        column = column.child(
            label(note.clone(), st::SMALL, p.text_muted)
                .key("newcomer-note")
                .wrap()
                .w_full()
                .px(4.0),
        );
        column = column.child(
            label(
                crate::rooms::outbox::SPONSOR_EXPLAINER,
                st::SMALL,
                p.text_muted,
            )
            .key("newcomer-sponsor-explainer")
            .wrap()
            .w_full()
            .px(4.0),
        );
    }
    if chat.emoji_open && can_send {
        column = column.child(emoji_panel(chat, p, k));
    }
    if can_send {
        column = column.child(
            row()
                .key("composer-box")
                .w_full()
                .min_h(50.0)
                .px(6.0)
                .gap(4.0)
                .items_end()
                .py(7.0)
                .radius(12.0)
                .fill(p.surface)
                .border(
                    1.0,
                    if chat.composer.focused {
                        p.text_muted
                    } else {
                        p.line
                    },
                )
                .shadow(8.0, 24.0, p.shadow)
                .child(emoji)
                .child(field)
                .child(send),
        );
    }
    // The byte counter, as the web UI's: from 80% of the room's limit, and in the danger colour
    // with the reason once over it.
    if can_send
        && let Some((bytes, max)) = draft_size
        && bytes > max / 5 * 4
    {
        column = column.child(if bytes > max {
            label(
                format!("Message too long \u{2014} {bytes}/{max} bytes"),
                st::SMALL,
                p.danger,
            )
            .key("byte-counter")
            .self_end()
            .pr(4.0)
        } else {
            label(format!("{bytes}/{max}"), st::SMALL, p.text_muted)
                .key("byte-counter")
                .self_end()
                .pr(4.0)
        });
    }
    column
}

/// The notice that takes the composer's place for someone who can read the room but not write
/// in it: the reason, said in full, on a quiet surface (the web UI's read-only notice).
fn read_only_notice(reason: &str, p: &Palette) -> El {
    col()
        .key("send-block")
        .role("status")
        .w_full()
        .px(14.0)
        .py(10.0)
        .radius(12.0)
        .fill(p.surface)
        .border(1.0, p.line)
        .child(
            label(reason.to_owned(), st::SMALL, p.text_secondary)
                .wrap()
                .w_full(),
        )
}

/// What the composer says to a newcomer the room pruned: what their next message does, and
/// while its proof of work is solved, how far along it is, what waits for it, and Cancel.
/// Where the proof stands, in the web UI's plain words ("proving you are not a bot", not "proof
/// of work"). `first`: a room joined from its link, which the proof joins for the first time.
pub(super) fn proof_line(proof: crate::chat::model::Proof, first: bool) -> String {
    use crate::chat::model::Proof;
    let (doing, does) = if first {
        ("Joining", "joining")
    } else {
        ("Rejoining", "rejoining")
    };
    match proof {
        Proof::Starting => format!("{doing}: proving you are not a bot"),
        // Written out in full: the web UI's test reads the rejoin line from this source
        // (`viewed_room::rejoin_wording_tests`).
        Proof::Working(percent) if first => {
            format!("Joining: proving you are not a bot (about {percent}%)")
        }
        Proof::Working(percent) => {
            format!("Rejoining: proving you are not a bot (about {percent}%)")
        }
        Proof::Paused(percent) => {
            format!("{doing} is paused until River reconnects: about {percent}% done")
        }
        Proof::BehindAnotherRoom => {
            format!("{doing} starts when another room finishes {does}")
        }
        Proof::WaitingForConnection => format!("{doing} starts once River reconnects"),
    }
}

fn rejoin_note(rejoin: &crate::chat::model::Rejoin, p: &Palette) -> El {
    let mut note = col().key("rejoin-note").w_full().gap(4.0).px(4.0).child(
        label(rejoin.note.clone(), st::SMALL, p.text_secondary)
            .key("rejoin-text")
            .wrap()
            .w_full(),
    );
    if let Some(proof) = rejoin.proof {
        for text in &rejoin.waiting {
            note = note.child(
                label(format!("Waiting to send: {text}"), st::SMALL, p.text_muted)
                    .key("rejoin-waiting")
                    .wrap()
                    .w_full(),
            );
        }
        note = note.child(
            row()
                .key("rejoin-progress")
                .w_full()
                .gap(8.0)
                .items_center()
                .child(
                    label(proof_line(proof, rejoin.first), st::SMALL, p.text_secondary)
                        .key("rejoin-progress-text")
                        .grow(1.0),
                )
                .child(text_button(
                    "rejoin-cancel".to_owned(),
                    "Cancel",
                    p.text_secondary,
                    |s| s.chat.cancel_rejoin(),
                )),
        );
    }
    note
}

/// The composer's emoji picker: the web UI's categories as a row of tabs, and the chosen
/// category's emoji below, scrolling when there are more than fit.
fn emoji_panel(chat: &Chat, p: &Palette, k: &Kit) -> El {
    let cats = emoji::EMOJI_CATEGORIES;
    let current = chat.emoji_category.min(cats.len() - 1);
    let mut tabs = row().key("emoji-tabs").gap(2.0);
    for (i, (name, glyph, _)) in cats.iter().enumerate() {
        tabs = tabs.child(
            row()
                .key(format!("emoji-tab-{name}"))
                .role("button")
                .label(format!("{name} emoji"))
                .size(34.0, 30.0)
                .radius(6.0)
                .center()
                .fill(if i == current {
                    p.accent_soft
                } else {
                    Color::TRANSPARENT
                })
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut RiverApp| s.chat.emoji_category = i)
                .child(label((*glyph).to_owned(), st::EMOJI, p.text)),
        );
    }
    let mut grid = row().key("emoji-grid").gap(2.0).flex_wrap().w_full();
    for (i, e) in cats[current].2.iter().enumerate() {
        let picked = (*e).to_owned();
        grid = grid.child(
            row()
                .key(format!("emoji-{current}-{i}"))
                .role("button")
                .label((*e).to_owned())
                .size(34.0, 34.0)
                .radius(6.0)
                .center()
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut RiverApp| s.chat.insert_emoji(&picked))
                .child(label((*e).to_owned(), st::EMOJI, p.text)),
        );
    }
    col()
        .key("emoji-panel")
        .on_key(|s: &mut RiverApp, ev, _| {
            let esc = ev.key == rune::Key::Escape;
            if esc {
                s.chat.emoji_open = false;
            }
            esc
        })
        .w_full()
        .gap(6.0)
        .padding(8.0)
        .radius(12.0)
        .fill(p.surface)
        .border(1.0, p.line_strong)
        .shadow(8.0, 24.0, p.shadow)
        .child(tabs)
        .child(
            col()
                .key("emoji-scroll")
                .w_full()
                .max_h(200.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(grid)
                .scroll_bar(k),
        )
}

/// The @mention popup, floating above the composer: the members the typed `@query` matches.
/// It takes no focus, so typing carries on in the composer while it is open.
pub(super) fn mention_overlay(chat: &Chat, k: &Kit, layer: &mut Vec<El>) {
    let Some(popup) = chat.mention_popup() else {
        return;
    };
    let items = popup.candidates.iter().map(|c| {
        // Two members with one name look the same, so say which is which: by the member-ID tag
        // every name surface shows (freenet/river#1213), else by the member ID.
        let item = rune_kit::PopupItem::new(c.uid.clone(), format!("@{}", c.name));
        if let Some(tag) = &c.tag {
            item.description(tag.clone())
        } else if c.duplicate {
            item.description(c.uid.clone())
        } else {
            item
        }
    });
    rune_kit::PopupList::new("mention-popup", "composer-box")
        .label("Mention a member")
        .width(280.0)
        .items(items)
        .active(Some(popup.selected))
        .on_active(|s: &mut RiverApp, i| s.chat.mention_highlight(i))
        .on_choose(|s: &mut RiverApp, uid: &str, _: &mut rune::Tx| s.chat.mention_pick_uid(uid))
        .build(k, layer);
}

/// A failed edit, deletion or reaction, with Retry (when it can be sent again) and Dismiss.
fn notice(n: &Notice, p: &Palette) -> El {
    let entry = n.entry;
    let mut choices = row().gap(12.0);
    if n.retry {
        choices = choices.child(text_button(
            format!("retry-{entry}"),
            "Retry",
            p.accent,
            move |s| s.chat.retry(entry),
        ));
    }
    choices = choices.child(text_button(
        format!("dismiss-{entry}"),
        "Dismiss",
        p.text_secondary,
        move |s| s.chat.discard(entry),
    ));
    col()
        .key(format!("notice-{entry}"))
        .w_full()
        .gap(4.0)
        .px(12.0)
        .py(8.0)
        .radius(8.0)
        .border(1.0, p.line_strong)
        .child(label(n.text.clone(), st::SMALL, p.danger).wrap().w_full())
        .child(choices)
}

/// Mode bar pairing a status line with a newcomer eviction warning below it.
fn bar_with_warning(key: &str, text: String, warning_key: &str, warning: &str, p: &Palette) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .gap(12.0)
        .px(12.0)
        .py(6.0)
        .radius(8.0)
        .center_y()
        .fill(p.surface)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(label(text, st::SMALL, p.text_secondary).truncate())
                .child(
                    label(warning.to_owned(), st::SMALL, p.warning_text)
                        .key(warning_key.to_owned())
                        .wrap()
                        .w_full(),
                ),
        )
}

/// Above the composer: what it is replying to, that it is editing, or the delete question.
fn mode_bar(chat: &Chat, room: &Room, p: &Palette) -> Option<El> {
    let bar = |key: &str, text: String| {
        row()
            .key(key.to_owned())
            .w_full()
            .gap(12.0)
            .px(12.0)
            .py(6.0)
            .radius(8.0)
            .center_y()
            .fill(p.surface)
            .child(
                label(text, st::SMALL, p.text_secondary)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
    };
    let cancel = || {
        text_button("cancel".to_owned(), "Cancel", p.text_secondary, |s| {
            s.chat.cancel()
        })
    };
    match &chat.mode {
        Mode::Write => None,
        Mode::Reply(key) => {
            let target = room.message_by_key(key);
            let who = target.map_or_else(|| "a message".to_owned(), |m| room.shown_name(m.author));
            let what = target
                .map(|m| model::preview(&m.text, 80))
                .unwrap_or_default();
            Some(bar("replying", format!("Replying to {who}: {what}")).child(cancel()))
        }
        Mode::Edit {
            key: target_key, ..
        } => {
            let prompt = "Editing your message. Send saves it.".to_owned();
            let row_el = match room.edit_eviction_warning(target_key) {
                Some(warn) => bar_with_warning("editing", prompt, "edit-eviction-warning", warn, p),
                None => bar("editing", prompt),
            };
            Some(row_el.child(cancel()))
        }
        Mode::Delete(target_key) => {
            let prompt = "Delete this message for everyone in the room?".to_owned();
            let row_el = match room.delete_eviction_warning(target_key) {
                Some(warn) => {
                    bar_with_warning("deleting", prompt, "delete-eviction-warning", warn, p)
                }
                None => bar("deleting", prompt),
            };
            Some(
                row_el
                    .child(text_button(
                        "confirm-delete".to_owned(),
                        "Delete",
                        p.danger,
                        |s| s.chat.confirm_delete(),
                    ))
                    .child(cancel()),
            )
        }
    }
}
