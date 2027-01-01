//! The "NEW" marker on a newcomer's name, which is the Sponsor control for a viewer who can
//! sponsor them, and the "newcomers waiting" prompt at the top of the members panel
//! (freenet/river#1222). The web UI's `conversation/newcomer_sponsor.rs` and
//! `members/newcomer_prompt.rs`, in the same words.
//!
//! A press sponsors at once: Ian decided the old 5 s Undo window was over-cautious. The
//! marker shows "NEW · SENDING…" as soon as the press is taken (the web UI also toasts
//! "Sponsoring NAME…"), one [`Action::Sponsor`] goes out (the outbox signs it as it sends),
//! and a press on a marker already on its way does nothing, so a double click sends one.
//! Once it goes through, they are a member: the marker goes, and nothing is left to dismiss.

use river_core::room_state::admission::sponsor::nearly_full_text;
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
/// What the explicit Sponsor button in the waiting list says.
pub const WAITING_SPONSOR_TOOLTIP: &str = "New member: joined without an invitation, so they're limited until a member sponsors them. Click to sponsor them.";

/// What the marker shows while a sponsorship is on its way: short, so the name beside it keeps
/// its width.
pub const SENDING: &str = "NEW · SENDING…";
/// What the marker shows once a sponsorship was sent and the room does not show it: River does
/// not send it again by itself, and dismissing its notice makes the marker a control again.
pub const NOT_CONFIRMED: &str = "NEW · NOT CONFIRMED";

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
            Some(why) if !p.retry => {
                let t = format!(
                    "Sponsorship not confirmed. {why} To try again, dismiss its notice first."
                );
                (t, format!("Sponsorship of {} not confirmed. {why}", n.name))
            }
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
        NewcomerMark::Sponsoring(p) => p.failed.is_some() && p.retry,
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
        NewcomerMark::Sponsoring(q) => {
            let text = if q.failed.is_some() {
                NOT_CONFIRMED
            } else {
                SENDING
            };
            base.border(1.0, p.line_strong)
                .child(label(text.to_owned(), st::TAG, p.text_muted))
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
    "Click Sponsor to make a newcomer a full member. They keep their name and messages.";
pub const JUMP_TO_MESSAGE: &str = "Jump to message";
pub const NO_VISIBLE_MESSAGES: &str = "No visible messages";

/// Explicit action button in the waiting-for-sponsor list (`Sponsor`, `Sponsoring…`, or `Retry`).
/// Omitted when the room is nearly full (the prompt help line already explains why).
fn waiting_button(n: &Newcomer, p: &Palette) -> Option<El> {
    let full_id = n.full_id;
    let key = format!("newcomer-mark-waiting-{full_id}");
    match &n.mark {
        NewcomerMark::Sponsor => Some(
            row()
                .key(key)
                .h(22.0)
                .px(8.0)
                .radius(5.0)
                .center()
                .role("button")
                .focusable(true)
                .label(format!("Sponsor {} as a full member", n.name))
                .help(WAITING_SPONSOR_TOOLTIP)
                .border(1.0, p.accent_line)
                .fill(p.accent_soft)
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut RiverApp| s.chat.sponsor(full_id))
                .on_key(move |s: &mut RiverApp, ev, _| {
                    let enter = ev.key == rune::Key::Enter;
                    if enter {
                        s.chat.sponsor(full_id);
                    }
                    enter
                })
                .child(label("Sponsor".to_owned(), st::SMALL_STRONG, p.accent)),
        ),
        mark @ NewcomerMark::Sponsoring(_) if actionable(mark) => {
            let (tooltip, name) = words(n);
            Some(
                row()
                    .key(key)
                    .h(22.0)
                    .px(8.0)
                    .radius(5.0)
                    .center()
                    .role("button")
                    .focusable(true)
                    .label(name)
                    .help(tooltip)
                    .border(1.0, p.accent_line)
                    .fill(p.accent_soft)
                    .hover(p.surface_hover)
                    .cursor(rune::Cursor::Pointer)
                    .on_press(move |s: &mut RiverApp| s.chat.sponsor(full_id))
                    .on_key(move |s: &mut RiverApp, ev, _| {
                        let enter = ev.key == rune::Key::Enter;
                        if enter {
                            s.chat.sponsor(full_id);
                        }
                        enter
                    })
                    .child(label("Retry".to_owned(), st::SMALL_STRONG, p.accent)),
            )
        }
        NewcomerMark::Sponsoring(q) => {
            let (tooltip, name) = words(n);
            let text = if q.failed.is_some() {
                "Not confirmed"
            } else {
                "Sponsoring…"
            };
            Some(
                row()
                    .key(key)
                    .h(22.0)
                    .px(8.0)
                    .radius(5.0)
                    .center()
                    .label(name)
                    .help(tooltip)
                    .border(1.0, p.line_strong)
                    .child(label(text.to_owned(), st::SMALL, p.text_muted)),
            )
        }
        NewcomerMark::Inert | NewcomerMark::NearlyFull { .. } => None,
    }
}

/// The "newcomers waiting" prompt for the top of the members panel: for a viewer who can
/// sponsor (or could, but for a full room), the newcomers with their Sponsor button and
/// message state, and those being sponsored. `None` for anyone else, and when nobody waits.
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
        .gap(8.0)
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
        let mut top = row().w_full().gap(8.0).center_y().child(
            label(n.name.clone(), st::SMALL, p.text_secondary)
                .truncate()
                .shrink(),
        );
        if let Some(btn) = waiting_button(n, p) {
            top = top.child(rune::spacer()).child(btn);
        }
        let status = match n.latest_message {
            Some(msg_id) => row()
                .key(format!("newcomer-jump-{}", n.full_id))
                .role("button")
                .focusable(true)
                .label(format!("{JUMP_TO_MESSAGE} from {}", n.name))
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut RiverApp| s.chat.jump_to_newcomer_message(msg_id))
                .on_key(move |s: &mut RiverApp, ev, _| {
                    let enter = ev.key == rune::Key::Enter;
                    if enter {
                        s.chat.jump_to_newcomer_message(msg_id);
                    }
                    enter
                })
                .child(label(JUMP_TO_MESSAGE.to_owned(), st::TAG, p.accent)),
            None => row().w_full().child(
                label(NO_VISIBLE_MESSAGES.to_owned(), st::TAG, p.text_muted)
                    .wrap()
                    .w_full(),
            ),
        };
        c = c.child(
            col()
                .key(format!("newcomer-waiting-{}", n.full_id))
                .w_full()
                .gap(2.0)
                .child(top)
                .child(status),
        );
    }
    Some(c)
}

/// What the marker shows while a sponsorship is on its way.
fn on_its_way() -> NewcomerMark {
    NewcomerMark::Sponsoring(Pending {
        entry: 0,
        failed: None,
        retry: false,
    })
}

impl Chat {
    /// Jump from the waiting list to a newcomer's latest visible message, closing any narrow
    /// members overlay so the highlighted message is visible.
    pub fn jump_to_newcomer_message(&mut self, target: super::model::MessageId) {
        self.members_overlay = false;
        self.reply_jump(target, std::time::Instant::now());
    }

    /// Sponsor the newcomer with this full id in the open room, if their marker offers it.
    pub fn sponsor(&mut self, full_id: i64) {
        let Some(room) = self.room() else {
            return;
        };
        let Some(n) = room.newcomer(full_id) else {
            return;
        };
        if !actionable(&n.mark) {
            return;
        }
        let key = room.key.clone();
        match self.source {
            Source::Example => {
                if let Some(r) = self.room_mut() {
                    r.newcomers.retain(|n| n.full_id != full_id);
                }
            }
            Source::Node(_) => {
                self.emit(key, Action::Sponsor { target: full_id });
                // Shown as on its way at once, before the background answers with a view,
                // so a second press finds nothing to offer.
                if let Some(n) = self
                    .room_mut()
                    .and_then(|r| r.newcomers.iter_mut().find(|n| n.full_id == full_id))
                {
                    n.mark = on_its_way();
                }
            }
        }
    }
}
