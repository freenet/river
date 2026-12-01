//! Explaining the newcomer message limit (freenet/river#1119).
//!
//! In an open-admission room a newcomer (a provisional member, no invitation)
//! keeps at most their newest [`PROVISIONAL_MESSAGES_PER_AUTHOR`] messages until
//! a member sponsors them. The room enforces that when it applies a new message,
//! and the oldest one simply leaves the list. This module says so, in two places
//! near the composer, to provisional members only:
//!
//! * a one-line note;
//! * a line for each of this device's own messages the room dropped for that
//!   reason, so it does not vanish unexplained.
//!
//! A dropped message is not necessarily gone for good: once the author is
//! sponsored the cap no longer applies, and a message a peer still holds can
//! come back (observed in the River Lobby, #1119). The wording never says it is
//! deleted.
//!
//! Which messages were dropped is known exactly where this device applies its
//! own message (`outbox_commit::apply_entry`): the author's own messages before
//! and after that one apply, while the author is a provisional member and ends
//! holding exactly the cap. Nothing else drops a message at that moment except a
//! full history window, which does not leave the author at the cap; a message
//! that dropped before this session, or on another device, is not shown.

use crate::components::app::ROOMS;
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::message::MessageId;
use river_core::room_state::provisional::PROVISIONAL_MESSAGES_PER_AUTHOR;
use std::collections::{HashMap, HashSet};

/// The note under which a newcomer writes.
pub(crate) fn newcomer_note() -> String {
    format!(
        "Newcomers keep their {PROVISIONAL_MESSAGES_PER_AUTHOR} latest messages until a member sponsors them."
    )
}

/// Shown beside a dropped message of the reader's own.
pub(crate) fn dropped_line() -> String {
    format!(
        "Dropped for now: newcomers keep {PROVISIONAL_MESSAGES_PER_AUTHOR} messages until a member sponsors them."
    )
}

/// How many dropped messages are kept for a room (the newest).
const KEEP_DROPPED: usize = 5;

/// The reader's own messages the room dropped for the newcomer cap this
/// session, per room, oldest first. Memory only.
pub(crate) static NEWCOMER_DROPPED: GlobalSignal<HashMap<VerifyingKey, Vec<String>>> =
    Global::new(HashMap::new);

/// An own plain-text message the room held: its id and text.
pub(crate) type OwnMessage = (MessageId, String);

/// The messages this apply dropped for the newcomer cap: those held `before`
/// that are not held `after`, when the author now holds exactly the cap (so the
/// cap, not the history window, is what removed them). `after_ids` are all the
/// author's message ids held after the apply, actions included, which is what
/// the cap counts.
pub(crate) fn cap_dropped(
    before: &[OwnMessage],
    after_ids: &HashSet<MessageId>,
    cap: usize,
) -> Vec<String> {
    if after_ids.len() != cap {
        return Vec::new();
    }
    before
        .iter()
        .filter(|(id, _)| !after_ids.contains(id))
        .map(|(_, text)| text.clone())
        .collect()
}

/// Remember dropped messages for `room`, keeping the newest few.
pub(crate) fn record_dropped(room: VerifyingKey, texts: Vec<String>) {
    if texts.is_empty() {
        return;
    }
    crate::util::defer(move || {
        NEWCOMER_DROPPED.with_mut(|all| {
            let list = all.entry(room).or_default();
            list.extend(texts);
            let excess = list.len().saturating_sub(KEEP_DROPPED);
            list.drain(..excess);
        });
    });
}

/// The note and the dropped lines, for a provisional member of `room`. Nothing
/// for anyone else (an invited member, the owner, a visitor).
#[component]
pub(super) fn NewcomerLimitNotice(room: VerifyingKey) -> Element {
    crate::util::signal_guard::anchor();
    let provisional = match ROOMS.try_read() {
        Ok(rooms) => rooms
            .map
            .get(&room)
            .is_some_and(|r| r.is_self_provisional()),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            return rsx! {};
        }
    };
    if !provisional {
        return rsx! {};
    }
    let dropped: Vec<String> = NEWCOMER_DROPPED
        .try_read()
        .ok()
        .and_then(|all| all.get(&room).cloned())
        .unwrap_or_default();
    let note = newcomer_note();
    let line = dropped_line();
    rsx! {
        div { class: "px-4 pb-1 text-xs text-text-muted",
            "data-testid": "newcomer-limit-section",
            for (i , text) in dropped.iter().enumerate() {
                p {
                    key: "{i}",
                    class: "mb-1 [overflow-wrap:anywhere]",
                    "data-testid": "newcomer-dropped-message",
                    span { class: "font-medium", "{line}" }
                    " \u{201C}{text}\u{201D}"
                }
            }
            p { "data-testid": "newcomer-limit-note", "{note}" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freenet_scaffold::util::FastHash;

    fn id(n: i64) -> MessageId {
        MessageId(FastHash(n))
    }

    fn own(ids: &[i64]) -> Vec<OwnMessage> {
        ids.iter().map(|n| (id(*n), format!("m{n}"))).collect()
    }

    fn held(ids: &[i64]) -> HashSet<MessageId> {
        ids.iter().map(|n| id(*n)).collect()
    }

    #[test]
    fn the_third_message_drops_the_oldest() {
        let before = own(&[1, 2]);
        assert_eq!(
            cap_dropped(&before, &held(&[2, 3]), 2),
            vec!["m1".to_string()]
        );
    }

    #[test]
    fn nothing_dropped_below_the_cap_or_when_the_author_does_not_end_at_it() {
        // A second message: nothing left the list.
        assert!(cap_dropped(&own(&[1]), &held(&[1, 2]), 2).is_empty());
        // A message that left while the author holds fewer than the cap: the
        // history window or something else removed it, not the cap.
        assert!(cap_dropped(&own(&[1, 2]), &held(&[2]), 2).is_empty());
    }

    #[test]
    fn the_wording_names_the_cap_and_never_says_deleted() {
        for text in [newcomer_note(), dropped_line()] {
            assert!(text.contains('2'), "{text}");
            assert!(text.contains("sponsors"), "{text}");
            for banned in ["deleted", "gone", "removed", "lost"] {
                assert!(!text.to_lowercase().contains(banned), "{text}");
            }
        }
        assert_eq!(PROVISIONAL_MESSAGES_PER_AUTHOR, 2);
    }
}
