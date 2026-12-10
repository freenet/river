//! The "NEW" marker on a newcomer's name, which is the Sponsor control for a viewer who can
//! sponsor them, and the "newcomers waiting" prompt at the top of the members panel
//! (freenet/river#1222). The web UI's `conversation/newcomer_sponsor.rs` and
//! `members/newcomer_prompt.rs`, in the same words.

use rune::{El, col, row};

use super::model::{Newcomer, NewcomerMark, Room};
use super::style::{self as st, Palette};
use super::view::label;
use crate::RiverApp;

/// What a plain marker says.
pub const INERT_TOOLTIP: &str =
    "New: joined without an invitation, limited until a member sponsors them";
/// What the marker says when a press sponsors them.
pub const SPONSOR_TOOLTIP: &str = "New: click to sponsor them as a full member";

/// What a marker says when the room is too full to sponsor anyone.
pub fn nearly_full_tooltip(held: usize, max: usize) -> String {
    format!(
        "New. The room is nearly full ({held} of {max} members), so new members can't be \
         sponsored."
    )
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
            format!("Sponsor {}. {INERT_TOOLTIP}", n.name),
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
        NewcomerMark::Sponsoring(_) => base.border(1.0, p.line_strong).child(label(
            "NEW · SPONSORING…".to_owned(),
            st::TAG,
            p.text_muted,
        )),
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
        Some((held, max)) => format!(
            "The room is nearly full ({held} of {max} members), so new members can't be \
             sponsored."
        ),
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
