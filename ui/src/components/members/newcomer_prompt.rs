//! "N newcomers waiting for a sponsor" at the top of the members panel
//! (freenet/river#1222).
//!
//! Shown only to a reader who can sponsor (the owner or a full member with a
//! key on this device): a newcomer sees none of it. Each waiting newcomer gets
//! an explicit Sponsor button (`conversation::newcomer_sponsor` with
//! `explicit: true`) and either a Jump-to-message link for their newest visible
//! message or a note when none is visible. When the room holds 90% or more of
//! its member limit the prompt still lists them and says why nobody can be
//! sponsored, omitting the Sponsor button.

use super::NewcomerRow;
use crate::components::conversation::newcomer_sponsor::{self, MarkerMode, NewcomerMarker};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::member::MemberId;
use river_core::room_state::message::{MessageId, MessagesV1};
use std::collections::HashMap;

pub(crate) const WAITING_HELP: &str =
    "Click Sponsor to make a newcomer a full member. They keep their name and messages.";
pub(crate) const JUMP_TO_MESSAGE: &str = "Jump to message";
pub(crate) const NO_VISIBLE_MESSAGES: &str = "No visible messages";

/// Newest visible non-event message ID per author in `messages` (`display_messages()`).
pub(crate) fn latest_visible_messages(messages: &MessagesV1) -> HashMap<MemberId, MessageId> {
    let mut latest: HashMap<
        MemberId,
        (river_core::room_state::message::MessageOrderKey, MessageId),
    > = HashMap::new();
    for m in messages
        .display_messages()
        .filter(|m| !m.message.content.is_event())
    {
        let key = m.order_key();
        let id = m.id();
        match latest.get_mut(&m.message.author) {
            Some(entry) if entry.0 >= key => {}
            Some(entry) => *entry = (key, id),
            None => {
                latest.insert(m.message.author, (key, id));
            }
        }
    }
    latest
        .into_iter()
        .map(|(author, (_, id))| (author, id))
        .collect()
}

/// One newcomer in the prompt.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct WaitingRow {
    id: MemberId,
    /// The name, with its member-ID tag when it collides (#1213).
    name: String,
    mode: MarkerMode,
    latest_message: Option<MessageId>,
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
            latest_message: r.latest_message.clone(),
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
pub(super) fn NewcomerPrompt(
    room: VerifyingKey,
    rows: Vec<WaitingRow>,
    /// Lookup for in-flight sponsoring rows after the newcomer has left `rows`.
    #[props(default)]
    latest_messages: HashMap<MemberId, MessageId>,
) -> Element {
    // Sponsorships from this device still going out: the newcomer has left the
    // list (they are a member now), so they keep a "sponsoring" row here. One
    // keyed list, so the row (and the focus on its marker) stays put.
    let pending: Vec<WaitingRow> = newcomer_sponsor::sponsoring_in(&room)
        .into_iter()
        .filter(|(id, _)| !rows.iter().any(|r| r.id == *id))
        .map(|(id, name)| WaitingRow {
            latest_message: latest_messages.get(&id).cloned(),
            id,
            name,
            mode: MarkerMode::Sponsor,
        })
        .collect();
    if rows.is_empty() && pending.is_empty() {
        return rsx! {};
    }
    let waiting = rows.len();
    let shown: Vec<WaitingRow> = rows.iter().cloned().chain(pending).collect();
    let full = rows.iter().find_map(|r| match r.mode {
        MarkerMode::NearlyFull { held, max } => Some((held, max)),
        _ => None,
    });
    rsx! {
        section {
            "data-testid": "newcomers-waiting",
            "aria-labelledby": "newcomers-waiting-heading",
            class: "mx-2 mt-2 px-3 py-2 rounded-lg border border-border bg-surface flex-shrink-0",
            if waiting > 0 {
                h3 {
                    id: "newcomers-waiting-heading",
                    "data-testid": "newcomers-waiting-heading",
                    class: "text-[13px] font-semibold text-text",
                    "{heading(waiting)}"
                }
                if let Some((held, max)) = full {
                    p {
                        "data-testid": "newcomers-waiting-full",
                        class: "text-[12px] text-text-muted mt-0.5",
                        "{river_core::room_state::admission::sponsor::nearly_full_text(held, max)}"
                    }
                } else {
                    p { class: "text-[12px] text-text-muted mt-0.5",
                        "{WAITING_HELP}"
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
                for row in shown {
                    li {
                        key: "waiting-{row.id}",
                        "data-testid": "newcomer-waiting-{row.id}",
                        // Taller rows on a touch screen, so the marker's hit
                        // area has the row to itself.
                        class: "flex flex-col gap-0.5 min-w-0 py-0.5 pointer-coarse:min-h-11 text-[13.5px] text-text-secondary",
                        div { class: "flex items-center justify-between gap-2 min-w-0",
                            span { class: "truncate min-w-0", "{row.name}" }
                            NewcomerMarker {
                                testid: "newcomer-waiting-sponsor",
                                room: Some(room),
                                id: row.id,
                                name: row.name.clone(),
                                mode: row.mode,
                                explicit: true,
                            }
                        }
                        if let Some(msg_id) = row.latest_message.clone() {
                            button {
                                r#type: "button",
                                "data-testid": "newcomer-waiting-jump",
                                "aria-label": "{JUMP_TO_MESSAGE} from {row.name}",
                                class: "self-start text-left text-[11.5px] font-medium text-[var(--color-link)] hover:underline cursor-pointer pointer-coarse:py-1",
                                onclick: move |_| {
                                    crate::components::conversation::jump_to_newcomer_message(room, &msg_id);
                                },
                                "{JUMP_TO_MESSAGE}"
                            }
                        } else {
                            p {
                                "data-testid": "newcomer-waiting-no-messages",
                                class: "text-[11.5px] text-text-muted",
                                "{NO_VISIBLE_MESSAGES}"
                            }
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
            latest_message: None,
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

    #[test]
    fn waiting_prompt_copy_matches_shared_vectors_and_has_no_em_dashes() {
        let v: serde_json::Value = serde_json::from_str(include_str!(
            "../conversation/newcomer-warning-vectors.json"
        ))
        .unwrap();
        assert_eq!(v["waiting_help"], WAITING_HELP);
        assert_eq!(v["jump_to_message"], JUMP_TO_MESSAGE);
        assert_eq!(v["no_visible_messages"], NO_VISIBLE_MESSAGES);
        for s in [WAITING_HELP, JUMP_TO_MESSAGE, NO_VISIBLE_MESSAGES] {
            assert!(!s.contains('\u{2014}'), "{s}");
        }
    }

    #[test]
    fn latest_visible_messages_picks_newest_non_event_display_message_and_skips_actions_or_deleted()
    {
        use freenet_scaffold::util::FastHash;
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        let sk_a = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        let sk_b = ed25519_dalek::SigningKey::from_bytes(&[6; 32]);
        let sk_c = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let a = MemberId::from(&sk_a.verifying_key());
        let b = MemberId::from(&sk_b.verifying_key());
        let c = MemberId::from(&sk_c.verifying_key());
        let mk =
            |sk: &ed25519_dalek::SigningKey, author: MemberId, t: u64, body: RoomMessageBody| {
                AuthorizedMessageV1::new(
                    MessageV1 {
                        room_owner: MemberId(FastHash(1)),
                        author,
                        time: river_core::SignedTime::new(t, 0).unwrap(),
                        content: body,
                    },
                    sk,
                )
            };
        let a_old = mk(&sk_a, a, 10, RoomMessageBody::public("hello".into()));
        let a_new = mk(&sk_a, a, 20, RoomMessageBody::public("newest".into()));
        let a_event = mk(&sk_a, a, 25, RoomMessageBody::join_event());
        let b_del = mk(&sk_b, b, 15, RoomMessageBody::public("deleted".into()));
        let c_react = mk(
            &sk_c,
            c,
            30,
            RoomMessageBody::reaction(a_new.id(), "👍".into()),
        );
        let mut messages = MessagesV1 {
            messages: vec![a_old, a_new.clone(), a_event, b_del.clone(), c_react],
            ..Default::default()
        };
        messages.actions_state.deleted.insert(b_del.id());
        let latest = latest_visible_messages(&messages);
        assert_eq!(latest.get(&a), Some(&a_new.id()));
        assert_eq!(latest.get(&b), None, "deleted message is not visible");
        assert_eq!(latest.get(&c), None, "reaction record is not visible");
    }

    #[test]
    fn waiting_rows_carry_each_newcomers_latest_visible_message() {
        use freenet_scaffold::util::FastHash;
        let mut r_with = row(5, false, MarkerMode::Sponsor);
        let msg_id = MessageId(FastHash(42));
        r_with.latest_message = Some(msg_id.clone());
        let r_without = row(6, false, MarkerMode::Sponsor);
        let w = waiting_rows(&[r_with, r_without]);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].latest_message, Some(msg_id));
        assert_eq!(w[1].latest_message, None);
    }
}
