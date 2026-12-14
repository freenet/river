//! The time a message this client sends is stamped with (freenet/river#1253).
//!
//! The room orders messages by `(time, id)`, and `time` is the sender's own clock. When the author
//! of a message runs ahead of the person replying, the reply used to sort ABOVE what it answers.
//! A sent message is therefore stamped `max(now, newest_visible + 1 ms)`, never more than
//! [`SEND_FUTURE_CAP`] ahead of `now`, so one future-dated or hostile message cannot drag every
//! later send forward.
//!
//! Client-only: nothing here is in the room contract. The desktop app
//! (`apps/river-app/src/signed_time.rs`) and riverctl (`cli/src/signed_time.rs`) carry the same
//! function and the same `VECTORS` table; change all three together.

use river_core::room_state::message::AuthorizedMessageV1;
use river_core::room_state::ChatRoomStateV1;
use river_core::SignedTime;
use std::time::Duration;

/// How far ahead of the sender's clock a stamp may be pushed.
///
/// Deliberately larger than the display clamp in `ui/src/components/conversation.rs`
/// (`CLOCK_SKEW_TOLERANCE_SECS`, 60 s). A stamp more than 60 s ahead of real time shows with the "~"
/// clamp mark, which is accurate: the stamp is ahead of real time. Five minutes is the bound on
/// how far one future-dated or hostile message can drag every later send.
pub const SEND_FUTURE_CAP: Duration = Duration::from_secs(5 * 60);

/// The stamp for a message sent at `now`, given the newest message time the sender holds.
/// Whole milliseconds.
pub fn send_time(now: SignedTime, newest_visible: Option<SignedTime>) -> SignedTime {
    let now = now.whole_millis();
    let Some(newest) = newest_visible else {
        return now;
    };
    let cap = now.checked_add(SEND_FUTURE_CAP).unwrap_or(now);
    // Rounded down first, so the +1 ms is strictly after `newest` even for a sub-millisecond time.
    let after = newest
        .whole_millis()
        .checked_add(Duration::from_millis(1))
        .unwrap_or(cap);
    if after <= now {
        now
    } else {
        after.min(cap)
    }
}

/// The largest message time in `state`.
pub fn newest_message_time(state: &ChatRoomStateV1) -> Option<SignedTime> {
    state
        .recent_messages
        .messages
        .iter()
        .map(|m| m.message.time)
        .max()
}

/// Put `message` where the room's `(time, id)` sort would (the sort in `MessagesV1::apply_delta`),
/// not at the end.
pub fn insert_in_order(messages: &mut Vec<AuthorizedMessageV1>, message: AuthorizedMessageV1) {
    let key = message.order_key();
    let at = messages.partition_point(|m| m.order_key() <= key);
    messages.insert(at, message);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    /// `(now_ms, newest_ms, expected_ms)`. Identical in the desktop app and riverctl.
    pub(crate) const VECTORS: &[(u64, Option<u64>, u64)] = &[
        // (d) an empty room
        (NOW, None, NOW),
        // (a) the sender's clock is behind: newest is 30 s ahead
        (NOW, Some(NOW + 30_000), NOW + 30_001),
        // (b) normal or ahead
        (NOW, Some(NOW - 5_000), NOW),
        (NOW, Some(NOW - 1), NOW),
        (NOW, Some(NOW), NOW + 1),
        // (c) the cap
        (NOW, Some(NOW + 3_600_000), NOW + 300_000),
        (NOW, Some(NOW + 299_999), NOW + 300_000),
        (NOW, Some(NOW + 300_000), NOW + 300_000),
    ];

    fn ms(v: u64) -> SignedTime {
        SignedTime::new(v / 1000, (v % 1000) as u32 * 1_000_000).unwrap()
    }

    #[test]
    fn shared_vectors() {
        for &(now, newest, want) in VECTORS {
            assert_eq!(
                send_time(ms(now), newest.map(ms)),
                ms(want),
                "now={now} newest={newest:?}"
            );
        }
    }

    #[test]
    fn a_sub_millisecond_newest_is_still_beaten_and_the_stamp_is_whole_millis() {
        let newest = SignedTime::new(NOW / 1000 + 10, 500_900_000).unwrap();
        let t = send_time(ms(NOW), Some(newest));
        assert!(t > newest);
        assert_eq!(t, t.whole_millis());
    }

    #[test]
    fn a_maximal_newest_is_capped_not_overflowed() {
        assert_eq!(send_time(ms(NOW), Some(SignedTime::MAX)), ms(NOW + 300_000));
    }

    fn message(sk: &ed25519_dalek::SigningKey, secs: u64, text: &str) -> AuthorizedMessageV1 {
        use river_core::room_state::member::MemberId;
        use river_core::room_state::message::{MessageV1, RoomMessageBody};
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId::from(&sk.verifying_key()),
                author: MemberId::from(&sk.verifying_key()),
                time: SignedTime::new(secs, 0).unwrap(),
                content: RoomMessageBody::public(text.into()),
            },
            sk,
        )
    }

    #[test]
    fn insert_in_order_matches_the_room_sort() {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let mut v = vec![message(&sk, 10, "a"), message(&sk, 30, "c")];
        insert_in_order(&mut v, message(&sk, 20, "b"));
        insert_in_order(&mut v, message(&sk, 5, "z"));
        insert_in_order(&mut v, message(&sk, 40, "d"));
        let times: Vec<u64> = v.iter().map(|m| m.message.time.secs()).collect();
        assert_eq!(times, [5, 10, 20, 30, 40]);
        let mut sorted = v.clone();
        sorted.sort_by_key(|m| m.order_key());
        assert_eq!(v, sorted);
    }
}
