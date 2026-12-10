//! "N newcomers waiting for a sponsor" at the top of the members panel
//! (freenet/river#1222).
//!
//! Shown only to a reader who can sponsor (the owner or a full member with a
//! key on this device): a newcomer sees none of it. Each newcomer's "new"
//! marker here is the same one-click Sponsor control as on their row and their
//! messages (`conversation::newcomer_sponsor`). When the room holds 90% or more
//! of its member limit the prompt still lists them, says why nobody can be
//! sponsored, and the markers are plain labels.

use super::NewcomerRow;
use crate::components::conversation::newcomer_sponsor::{self, MarkerMode, NewcomerMarker};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::member::MemberId;

/// One newcomer in the prompt.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct WaitingRow {
    id: MemberId,
    /// The name, with its member-ID tag when it collides (#1213).
    name: String,
    mode: MarkerMode,
}

/// The prompt's rows: the newcomers whose marker acts, or would act but for a
/// full room. Empty for a reader who cannot sponsor, so the prompt is hidden.
pub(super) fn waiting_rows(rows: &[NewcomerRow]) -> Vec<WaitingRow> {
    rows.iter()
        .filter(|r| !r.is_self && r.sponsor_mode != MarkerMode::Inert)
        .map(|r| WaitingRow {
            id: r.id,
            name: crate::util::name_collision::tagged(&r.name, r.id_tag.as_deref()),
            mode: r.sponsor_mode,
        })
        .collect()
}

/// The heading, counting the newcomers waiting.
pub(super) fn heading(waiting: usize) -> String {
    match waiting {
        1 => "1 newcomer waiting for a sponsor".to_string(),
        n => format!("{n} newcomers waiting for a sponsor"),
    }
}

#[component]
pub(super) fn NewcomerPrompt(room: VerifyingKey, rows: Vec<WaitingRow>) -> Element {
    // Sponsorships from this device still going out: the newcomer has left the
    // list (they are a member now), so they keep a "sponsoring" row here.
    let pending: Vec<(MemberId, String)> = newcomer_sponsor::sponsoring_in(&room)
        .into_iter()
        .filter(|(id, _)| !rows.iter().any(|r| r.id == *id))
        .collect();
    if rows.is_empty() && pending.is_empty() {
        return rsx! {};
    }
    let full = rows.iter().find_map(|r| match r.mode {
        MarkerMode::NearlyFull { held, max } => Some((held, max)),
        _ => None,
    });
    rsx! {
        section {
            "data-testid": "newcomers-waiting",
            "aria-labelledby": "newcomers-waiting-heading",
            class: "mx-2 mt-2 px-3 py-2 rounded-lg border border-border bg-surface flex-shrink-0",
            if !rows.is_empty() {
                h3 {
                    id: "newcomers-waiting-heading",
                    "data-testid": "newcomers-waiting-heading",
                    class: "text-[13px] font-semibold text-text",
                    "{heading(rows.len())}"
                }
                if let Some((held, max)) = full {
                    p {
                        "data-testid": "newcomers-waiting-full",
                        class: "text-[12px] text-text-muted mt-0.5",
                        "The room is nearly full ({held} of {max} members), so new members can't be sponsored."
                    }
                } else {
                    p { class: "text-[12px] text-text-muted mt-0.5",
                        "Click a newcomer's new tag to make them a full member. They keep their name and messages."
                    }
                }
            } else {
                h3 {
                    id: "newcomers-waiting-heading",
                    "data-testid": "newcomers-waiting-heading",
                    class: "text-[13px] font-semibold text-text",
                    "Sponsoring"
                }
            }
            ul { class: "mt-1.5 space-y-1 max-h-40 overflow-y-auto",
                for row in rows {
                    li {
                        key: "waiting-{row.id}",
                        "data-testid": "newcomer-waiting-{row.id}",
                        class: "flex items-center gap-2 min-w-0 text-[13.5px] text-text-secondary",
                        span { class: "truncate min-w-0", "{row.name}" }
                        NewcomerMarker {
                            testid: "newcomer-waiting-sponsor",
                            room: Some(room),
                            id: row.id,
                            name: row.name.clone(),
                            mode: row.mode,
                        }
                    }
                }
                for (id, name) in pending {
                    li {
                        key: "sponsoring-{id}",
                        "data-testid": "newcomer-waiting-{id}",
                        class: "flex items-center gap-2 min-w-0 text-[13.5px] text-text-secondary",
                        span { class: "truncate min-w-0", "{name}" }
                        NewcomerMarker {
                            testid: "newcomer-waiting-sponsor",
                            room: Some(room),
                            id,
                            name: name.clone(),
                            mode: MarkerMode::Sponsor,
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: u8, is_self: bool, mode: MarkerMode) -> NewcomerRow {
        NewcomerRow {
            id: MemberId::from(&ed25519_dalek::SigningKey::from_bytes(&[n; 32]).verifying_key()),
            name: format!("N{n}"),
            initials: String::new(),
            hue: None,
            is_self,
            id_tag: None,
            warning: None,
            can_ban: false,
            sponsor_mode: mode,
        }
    }

    #[test]
    fn a_reader_who_cannot_sponsor_gets_no_prompt() {
        let rows = vec![
            row(5, false, MarkerMode::Inert),
            row(6, true, MarkerMode::Inert),
        ];
        assert!(waiting_rows(&rows).is_empty());
    }

    #[test]
    fn a_sponsor_gets_every_sponsorable_newcomer_and_a_full_room_still_lists_them() {
        let rows = vec![
            row(5, false, MarkerMode::Sponsor),
            row(6, false, MarkerMode::Inert),
            row(7, false, MarkerMode::Sponsor),
        ];
        let w = waiting_rows(&rows);
        assert_eq!(w.len(), 2);
        assert_eq!(heading(w.len()), "2 newcomers waiting for a sponsor");
        assert_eq!(heading(1), "1 newcomer waiting for a sponsor");
        let full = vec![row(5, false, MarkerMode::NearlyFull { held: 9, max: 10 })];
        assert_eq!(waiting_rows(&full).len(), 1);
    }
}
