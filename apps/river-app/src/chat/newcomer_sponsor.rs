//! The "NEW" marker on a newcomer's name, which is the Sponsor control for a viewer who can
//! sponsor them, and the "newcomers waiting" prompt at the top of the members panel
//! (freenet/river#1222). The web UI's `conversation/newcomer_sponsor.rs` and
//! `members/newcomer_prompt.rs`, in the same words.
//!
//! A press is held for river-core's `SPONSOR_UNDO_WINDOW_MS` (5 s) with Undo, as the web UI
//! holds it: the marker shows it on its way and a line above the composer says "Sponsoring
//! NAME…" with Undo. Nothing is signed or handed to the outbox until the window ends, when one
//! [`Action::Sponsor`] goes out (the outbox signs it as it sends). Undo, leaving the room, or
//! quitting the app in the window cancels it with nothing signed or sent: the hold lives only
//! in [`Chat`]'s memory, which is the safer side for an act that cannot be taken back.
//!
//! The Undo line is shown above the composer of whichever room is open, for every sponsorship
//! held in any room (a line for another room's hold names that room), so switching rooms in the
//! window does not hide the only way to take it back. The hold is not cancelled by a switch.
//! While the room list is partial (reconnecting, catching up) a hold whose window ended and
//! whose room is not listed yet is kept and looked at again every [`RECHECK`], and goes out once
//! the room is listed; a full list without the room means it was left, and drops it. A room
//! that stays unlisted for [`PARTIAL_HOLD_MAX`] after the window ended drops it too, with a
//! notice that nothing was signed.

use std::time::{Duration, Instant};

use river_core::room_state::admission::sponsor::{SPONSOR_UNDO_WINDOW_MS, nearly_full_text};
use rune::{El, col, row};

use super::model::{Newcomer, NewcomerMark, Pending, Room};
use super::style::{self as st, Palette};
use super::view::label;
use super::{Chat, Source};
use crate::RiverApp;
use crate::rooms::Action;

/// What a plain marker says.
pub const INERT_TOOLTIP: &str =
    "New member: joined without an invitation, so they're limited until a member sponsors them.";
/// What the marker says when a press sponsors them.
pub const SPONSOR_TOOLTIP: &str = "New member: joined without an invitation, so they're limited until a member sponsors them. Click this tag to sponsor them.";

/// What the marker shows while a sponsorship is on its way: short, so the name beside it keeps
/// its width.
pub const SENDING: &str = "NEW · SENDING…";

/// What a marker says when the room is too full to sponsor anyone.
pub fn nearly_full_tooltip(held: usize, max: usize) -> String {
    format!("New. {}", nearly_full_text(held, max))
}

/// What a marker says, as a tooltip and to assistive technology.
fn words(n: &Newcomer) -> (String, String) {
    match &n.mark {
        NewcomerMark::Inert => (INERT_TOOLTIP.into(), INERT_TOOLTIP.into()),
        NewcomerMark::NearlyFull { held, max } => {
            let t = nearly_full_tooltip(*held, *max);
            (t.clone(), t)
        }
        NewcomerMark::Sponsor => (
            SPONSOR_TOOLTIP.into(),
            format!("Sponsor {} as a full member", n.name),
        ),
        NewcomerMark::Sponsoring(p) => match &p.failed {
            None => (
                format!("Sponsoring {}", n.name),
                format!("Sponsoring {}", n.name),
            ),
            Some(why) => {
                let t = format!("Not sponsored yet. {why} Click to try again.");
                (t.clone(), format!("Sponsor {} again. {why}", n.name))
            }
        },
    }
}

/// Whether a press of the marker sponsors them.
fn actionable(mark: &NewcomerMark) -> bool {
    match mark {
        NewcomerMark::Sponsor => true,
        NewcomerMark::Sponsoring(p) => p.failed.is_some(),
        NewcomerMark::Inert | NewcomerMark::NearlyFull { .. } => false,
    }
}

/// The marker for the member with this full id, keyed `newcomer-mark-{place}-{full_id}` (a
/// message's place names its group, so each group's marker has a key of its own), or
/// `None` when they are not a newcomer. A real control (focusable, Enter presses it) only when
/// a press sponsors them; otherwise a plain tag.
pub fn marker(room: &Room, full_id: i64, place: &str, p: &Palette) -> Option<El> {
    let n = room.newcomer(full_id)?;
    let (tooltip, name) = words(n);
    let key = format!("newcomer-mark-{place}-{full_id}");
    let base = row()
        .key(key)
        .h(18.0)
        .px(5.0)
        .radius(4.0)
        .center()
        .label(name)
        .help(tooltip);
    Some(match &n.mark {
        mark if actionable(mark) => {
            let again = matches!(mark, NewcomerMark::Sponsoring(_));
            base.role("button")
                .focusable(true)
                .border(1.0, p.accent_line)
                .fill(p.accent_soft)
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut RiverApp| s.chat.sponsor(full_id))
                // Space presses a focused button; Enter does too, as the web UI's button.
                .on_key(move |s: &mut RiverApp, ev, _| {
                    let enter = ev.key == rune::Key::Enter;
                    if enter {
                        s.chat.sponsor(full_id);
                    }
                    enter
                })
                .child(label(
                    if again {
                        "NEW · SPONSOR AGAIN".to_owned()
                    } else {
                        "NEW · SPONSOR".to_owned()
                    },
                    st::TAG,
                    p.accent,
                ))
        }
        NewcomerMark::Sponsoring(_) => {
            base.border(1.0, p.line_strong)
                .child(label(SENDING.to_owned(), st::TAG, p.text_muted))
        }
        _ => base.border(1.0, p.line_strong).child(label(
            "NEW".to_owned(),
            st::TAG,
            p.text_secondary,
        )),
    })
}

/// The heading of the prompt for `n` newcomers.
pub fn heading(n: usize) -> String {
    if n == 1 {
        "1 newcomer waiting for a sponsor".into()
    } else {
        format!("{n} newcomers waiting for a sponsor")
    }
}

/// The help line under the heading when a press sponsors.
pub const HELP: &str =
    "Click a newcomer's NEW tag to make them a full member. They keep their name and messages.";

/// The "newcomers waiting" prompt for the top of the members panel: for a viewer who can
/// sponsor (or could, but for a full room), the newcomers with their markers, and those being
/// sponsored. `None` for anyone else, and when nobody waits.
pub fn prompt(room: &Room, p: &Palette) -> Option<El> {
    let shown: Vec<&Newcomer> = room
        .newcomers
        .iter()
        .filter(|n| !matches!(n.mark, NewcomerMark::Inert))
        .collect();
    if shown.is_empty() {
        return None;
    }
    let waiting = shown
        .iter()
        .filter(|n| !matches!(&n.mark, NewcomerMark::Sponsoring(q) if q.failed.is_none()))
        .count();
    let full = shown.iter().find_map(|n| match n.mark {
        NewcomerMark::NearlyFull { held, max } => Some((held, max)),
        _ => None,
    });
    let mut c = col()
        .key("newcomers-waiting")
        .w_full()
        .mx(8.0)
        .mt(8.0)
        .padding(10.0)
        .gap(6.0)
        .radius(8.0)
        .border(1.0, p.line_strong)
        .child(
            label(
                if waiting == 0 {
                    "Sponsoring".to_owned()
                } else {
                    heading(waiting)
                },
                st::SMALL,
                p.text,
            )
            .key("newcomers-waiting-heading"),
        );
    let help = match full {
        Some((held, max)) => nearly_full_text(held, max),
        None => HELP.to_owned(),
    };
    c = c.child(
        label(help, st::SMALL, p.text_muted)
            .wrap()
            .w_full()
            .key("newcomers-waiting-help"),
    );
    for n in shown {
        let mut r = row()
            .key(format!("newcomer-waiting-{}", n.full_id))
            .w_full()
            .gap(8.0)
            .center_y()
            .child(
                label(n.name.clone(), st::SMALL, p.text_secondary)
                    .truncate()
                    .shrink(),
            );
        if let Some(m) = marker(room, n.full_id, "waiting", p) {
            r = r.child(rune::spacer()).child(m);
        }
        c = c.child(r);
    }
    Some(c)
}

/// How long a press waits for Undo before it is sent: the window every client uses.
pub const UNDO_WINDOW: Duration = Duration::from_millis(SPONSOR_UNDO_WINDOW_MS);

/// How long a hold whose room is not listed yet (a partial list) waits before it is looked at again.
pub const RECHECK: Duration = Duration::from_secs(1);

/// How long after its window ended a hold waits for a room the partial list does not show,
/// before it is dropped with a notice.
pub const PARTIAL_HOLD_MAX: Duration = Duration::from_secs(120);

/// The key of the notice for dropped holds, among the lines above the composer
/// ([`Chat::reply_notices`]).
pub(super) const DROPPED_NOTICE: &str = "sponsor-dropped";

/// A sponsorship pressed and not sent yet.
#[derive(Clone, Debug)]
pub struct Hold {
    /// The room's key.
    room: String,
    full_id: i64,
    name: String,
    /// The room's name as last listed.
    room_name: String,
    /// When the window ends.
    ends: Instant,
    /// When it goes out, or is looked at again.
    due: Instant,
    /// The marker the room's latest view gave this newcomer, put back on Undo (the room view
    /// is the current one, not the one at the press).
    was: NewcomerMark,
}

/// What the marker shows while a sponsorship is held or on its way.
fn on_its_way() -> NewcomerMark {
    NewcomerMark::Sponsoring(Pending {
        entry: 0,
        failed: None,
        retry: false,
    })
}

impl Chat {
    /// [`Chat::sponsor`] at `now`.
    pub fn sponsor_at(&mut self, full_id: i64, now: Instant) {
        let Some(room) = self.room() else {
            return;
        };
        let Some(n) = room.newcomer(full_id) else {
            return;
        };
        let offered = match &n.mark {
            NewcomerMark::Sponsor => true,
            NewcomerMark::Sponsoring(p) => p.failed.is_some(),
            _ => false,
        };
        let key = room.key.clone();
        let held = self
            .sponsor_holds
            .iter()
            .any(|h| h.room == key && h.full_id == full_id);
        if !offered || held {
            return;
        }
        let (name, was) = (n.name.clone(), n.mark.clone());
        let room_name = room.name.clone();
        match self.source {
            Source::Example => {
                if let Some(r) = self.room_mut() {
                    r.newcomers.retain(|n| n.full_id != full_id);
                }
            }
            Source::Node(_) => {
                if self.sponsor_window.is_zero() {
                    self.emit(key, Action::Sponsor { target: full_id });
                } else {
                    self.sponsor_holds.push(Hold {
                        room: key,
                        full_id,
                        name,
                        room_name,
                        ends: now + self.sponsor_window,
                        due: now + self.sponsor_window,
                        was,
                    });
                }
                // Shown as on its way at once, before the background answers with a view.
                if let Some(n) = self
                    .room_mut()
                    .and_then(|r| r.newcomers.iter_mut().find(|n| n.full_id == full_id))
                {
                    n.mark = on_its_way();
                }
            }
        }
    }

    /// Take back the held sponsorship of `full_id` in the room keyed `room`: nothing is sent.
    pub fn undo_sponsor(&mut self, room: &str, full_id: i64) {
        let Some(i) = self
            .sponsor_holds
            .iter()
            .position(|h| h.room == room && h.full_id == full_id)
        else {
            return;
        };
        let hold = self.sponsor_holds.remove(i);
        if let Some(n) = self
            .rooms
            .iter_mut()
            .find(|r| r.key == room)
            .and_then(|r| r.newcomers.iter_mut().find(|n| n.full_id == full_id))
        {
            n.mark = hold.was;
        }
        self.bump_rooms_rev();
    }

    /// Cancel every sponsorship held in the room keyed `room` (it is being left).
    pub(super) fn cancel_sponsor_holds(&mut self, room: &str) {
        self.sponsor_holds.retain(|h| h.room != room);
    }

    /// Send each held sponsorship whose window has ended at `now`, once. True when one went;
    /// and how long until the next is due.
    pub fn sponsor_tick(&mut self, now: Instant) -> (bool, Option<Duration>) {
        let (due, wait): (Vec<Hold>, Vec<Hold>) = std::mem::take(&mut self.sponsor_holds)
            .into_iter()
            .partition(|h| h.due <= now);
        self.sponsor_holds = wait;
        let mut sent = false;
        for mut h in due {
            if self.rooms.iter().any(|r| r.key == h.room) {
                sent = true;
                self.emit(h.room, Action::Sponsor { target: h.full_id });
            } else if !self.full_list {
                // A partial list lacks rooms still there: keep it until the room is
                // listed, within a bound.
                if now >= h.ends + PARTIAL_HOLD_MAX {
                    self.note_dropped(&h);
                } else {
                    h.due = now + RECHECK;
                    self.sponsor_holds.push(h);
                }
            }
            // Else a full list without the room: it was left, and nothing goes out.
        }
        let next = self
            .sponsor_holds
            .iter()
            .map(|h| h.due.saturating_duration_since(now))
            .min();
        (sent, next)
    }

    /// Say that a hold was dropped unsent because its room stayed out of reach.
    fn note_dropped(&mut self, h: &Hold) {
        let room = if h.room_name.is_empty() {
            "another room"
        } else {
            &h.room_name
        };
        let line = format!("Not sponsored: {room} was not reachable. Nothing was signed.");
        let said = self
            .reply_notices
            .entry(DROPPED_NOTICE.to_owned())
            .or_default();
        if !said.is_empty() {
            said.push(' ');
        }
        said.push_str(&line);
    }

    /// After the rooms changed: a held sponsorship keeps its marker on its way, and one whose
    /// room left the whole list, or whose newcomer is no newcomer any more, is dropped unsent.
    pub(super) fn settle_sponsor_holds(&mut self) {
        if self.sponsor_holds.is_empty() {
            return;
        }
        let full = self.full_list;
        let rooms = &mut self.rooms;
        self.sponsor_holds.retain_mut(|h| {
            let Some(room) = rooms.iter_mut().find(|r| r.key == h.room) else {
                // A partial list while catching up lacks rooms still there.
                return !full;
            };
            h.room_name.clone_from(&room.name);
            match room.newcomers.iter_mut().find(|n| n.full_id == h.full_id) {
                Some(n) => {
                    // What the view says now is what Undo puts back.
                    if n.mark != on_its_way() {
                        h.was = n.mark.clone();
                    }
                    n.mark = on_its_way();
                    true
                }
                None => false,
            }
        });
    }

    /// The sponsorships held in the room keyed `room`, as (full id, name).
    pub fn sponsor_holds_in(&self, room: &str) -> Vec<(i64, String)> {
        self.sponsor_holds
            .iter()
            .filter(|h| h.room == room)
            .map(|h| (h.full_id, h.name.clone()))
            .collect()
    }

    /// Every held sponsorship, in every room, for the Undo lines.
    pub fn sponsor_holds_all(&self) -> Vec<HeldSponsorship> {
        self.sponsor_holds
            .iter()
            .map(|h| HeldSponsorship {
                room: h.room.clone(),
                room_name: self
                    .rooms
                    .iter()
                    .find(|r| r.key == h.room)
                    .map(|r| r.name.clone())
                    .or_else(|| (!h.room_name.is_empty()).then(|| h.room_name.clone())),
                full_id: h.full_id,
                name: h.name.clone(),
            })
            .collect()
    }
}

/// A held sponsorship, for its Undo line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldSponsorship {
    /// The room's key.
    pub room: String,
    /// The room's name: as listed, else as last known.
    pub room_name: Option<String>,
    pub full_id: i64,
    pub name: String,
}

/// The line above the composer for a held sponsorship: "Sponsoring NAME…" and Undo, with the
/// room's name when it is not the open one. Keyed by the member's id for the open room, and
/// also by the room for another (the same person can be held in two rooms).
pub fn undo_notice(open_room: &str, h: &HeldSponsorship, p: &Palette) -> El {
    let (room, full_id) = (h.room.clone(), h.full_id);
    let here = h.room == open_room;
    let id_key = if here {
        format!("{full_id}")
    } else {
        format!("{}-{full_id}", h.room)
    };
    let text = match (&h.room_name, here) {
        (_, true) => format!("Sponsoring {}…", h.name),
        (Some(room_name), false) => format!("Sponsoring {} in {room_name}…", h.name),
        (None, false) => format!("Sponsoring {} in another room…", h.name),
    };
    row()
        .key(format!("sponsor-hold-{id_key}"))
        .w_full()
        .gap(12.0)
        .px(12.0)
        .py(6.0)
        .radius(8.0)
        .center_y()
        .border(1.0, p.line_strong)
        .child(
            label(text, st::SMALL, p.text_secondary)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(super::conversation::text_button(
            format!("sponsor-undo-{id_key}"),
            "Undo",
            p.accent,
            move |s| s.chat.undo_sponsor(&room, full_id),
        ))
}
