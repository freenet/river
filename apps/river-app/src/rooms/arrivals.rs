//! When messages of a room reached this app, for the delay a message's time shows on hover: the
//! web UI's `receive_times.rs`.
//!
//! Kept in memory, for as long as the session runs. The web UI means to keep these for a day in
//! `localStorage`, which the page's sandbox denies it, so there too they last until a reload.

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use river_core::room_state::message::MessageId;

/// How long the arrival of a message the room no longer holds is remembered (the web UI's
/// `MAX_AGE_MS`), so one that comes back keeps its first arrival.
const KEEP_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, Default)]
pub struct Arrivals {
    /// The room's whole state has come from the network, so a later one the node sends is news.
    /// What the first one brings is history.
    pub(super) synced: bool,
    /// Milliseconds since 1970 by this computer's clock. The first arrival stands.
    at: HashMap<MessageId, i64>,
}

impl Arrivals {
    /// The messages in `new` arrived at `now`. `held` is what the room holds.
    pub fn record(
        &mut self,
        new: impl IntoIterator<Item = MessageId>,
        held: &HashSet<MessageId>,
        now: SystemTime,
    ) {
        let now = millis(now);
        for id in new {
            self.at.entry(id).or_insert(now);
        }
        self.at
            .retain(|id, at| held.contains(id) || now.saturating_sub(*at) < KEEP_MS);
    }

    /// Whole seconds between a message's signed time and its arrival, as the web UI's
    /// `get_delay_secs_from`: `None` when the arrival is not known, or came a second or more
    /// before the message was sent (one of the clocks is wrong).
    pub fn delay_secs(&self, id: &MessageId, sent: SystemTime) -> Option<u64> {
        let ms = self.at.get(id)?.saturating_sub(millis(sent));
        u64::try_from(ms / 1000).ok()
    }
}

/// Milliseconds since 1970, negative before it.
fn millis(t: SystemTime) -> i64 {
    let of = |d: std::time::Duration| i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => of(d),
        Err(e) => -of(e.duration()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(ms)
    }

    fn id(n: i64) -> MessageId {
        MessageId(freenet_scaffold::util::FastHash(n))
    }

    const T: u64 = 1_800_000_000_000;

    #[test]
    fn the_delay_is_whole_seconds_and_unknown_or_negative_ones_are_none() {
        let mut a = Arrivals::default();
        assert_eq!(a.delay_secs(&id(1), at(T)), None);
        a.record([id(1)], &HashSet::from([id(1)]), at(T));
        for (sent, want) in [
            (T - 12_999, Some(12)),
            (T - 12_000, Some(12)),
            (T - 999, Some(0)),
            (T, Some(0)),
            // Under a second ahead rounds to none at all, as in the web UI.
            (T + 999, Some(0)),
            (T + 1000, None),
            (T + 3_600_000, None),
        ] {
            assert_eq!(a.delay_secs(&id(1), at(sent)), want, "sent at {sent}");
        }
        // A signed time no clock would give does not panic. Windows cannot hold the first one: its
        // `SystemTime` ends about the year 30828.
        let far = [i64::MAX as u64, 900_000_000_000]
            .into_iter()
            .find_map(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs)))
            .expect("a far time this system can hold");
        assert_eq!(a.delay_secs(&id(1), far), None);
    }

    #[test]
    fn the_first_arrival_stands_and_a_message_long_gone_is_forgotten() {
        let mut a = Arrivals::default();
        let held = HashSet::from([id(1)]);
        a.record([id(1), id(2)], &held, at(T));
        a.record([id(1), id(2)], &held, at(T + 60_000));
        assert_eq!(a.delay_secs(&id(1), at(T)), Some(0));
        assert_eq!(a.delay_secs(&id(2), at(T)), Some(0));
        let day = KEEP_MS as u64;
        a.record([], &held, at(T + day - 1));
        assert_eq!(a.at.len(), 2);
        a.record([], &held, at(T + day));
        assert_eq!(a.delay_secs(&id(1), at(T)), Some(0), "still in the room");
        assert_eq!(a.delay_secs(&id(2), at(T)), None);
    }
}
