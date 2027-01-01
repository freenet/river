//! How active a listed room is, as Atlas last measured it.
//!
//! Mirrors the reading half of Atlas's `atlas-activity` crate (`activity/` in
//! freenet/atlas), for the same reason [`crate::atlas`] mirrors its index types.
//! Keep the two in step: a room should read the same on the Atlas site.
//!
//! People are lower bounds, since a room keeps only its most recent messages.
//! Message times are their senders' word, and identities are free, so anyone can
//! make a room look busy. This orders and describes rooms; it never vouches for
//! one.

use std::cmp::Ordering;

const DAY: u64 = 24 * 3600;
const WEEK: u64 = 7 * DAY;
const MONTH: u64 = 30 * DAY;

/// A measurement older than this says nothing.
const SHOWN_FOR_SECS: u64 = 2 * DAY;

/// The counts Atlas publishes: the highest of these that was reached.
const BANDS: [u32; 7] = [1, 2, 5, 10, 20, 50, 100];

/// One reading of a room, from the index entry's `ext.ac`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activity {
    /// When Atlas read the room, in Unix seconds.
    measured_at: u64,
    /// When the newest message kept by the room was sent, if it has one.
    last_message_at: Option<u64>,
    /// At least this many people posted in the week before `measured_at`.
    /// One of [`BANDS`], or 0.
    people: u32,
}

/// How recent the newest message is. Ordered from least to most active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Dormant,
    Quiet,
    /// Not measured lately: no reason to put it below a room known to be quiet.
    Unknown,
    Week,
    Today,
}

impl Activity {
    /// Parse `<read at>.<newest message, or 0>.<people>`. Further `.` fields,
    /// which a later Atlas may add, are ignored.
    pub fn decode(s: &str) -> Option<Self> {
        let mut parts = s.split('.');
        let mut next = || parts.next()?.parse::<u64>().ok();
        let (measured_at, last, people) = (next()?, next()?, next()?);
        if last > measured_at {
            return None;
        }
        let people = u32::try_from(people).ok()?;
        Some(Self {
            measured_at,
            last_message_at: (last > 0).then_some(last),
            people: BANDS.into_iter().rfind(|b| *b <= people).unwrap_or(0),
        })
    }

    fn level(&self, now: u64) -> Level {
        if now.saturating_sub(self.measured_at) > SHOWN_FOR_SECS {
            return Level::Unknown;
        }
        // A reader whose clock is behind sees the room as it was when measured.
        let now = now.max(self.measured_at);
        match self.last_message_at.map(|at| now - at) {
            Some(ago) if ago <= DAY => Level::Today,
            Some(ago) if ago <= WEEK => Level::Week,
            Some(ago) if ago <= MONTH => Level::Quiet,
            _ => Level::Dormant,
        }
    }
}

/// What a card says at `now` (Unix seconds), or `None` when Atlas has not
/// measured the room lately.
pub fn activity_label(activity: Option<&Activity>, now: u64) -> Option<String> {
    let a = activity?;
    let people = a.people;
    Some(match a.level(now) {
        Level::Unknown => return None,
        // One person is not worth a count, and could be more than one.
        Level::Today if people < 2 => "Active today".to_string(),
        Level::Today => format!("Active today · {people}+ people this week"),
        Level::Week if people < 2 => "Active this week".to_string(),
        Level::Week => format!("Active this week · {people}+ people"),
        Level::Quiet => "Quiet this week".to_string(),
        Level::Dormant => "No recent messages".to_string(),
    })
}

/// The most active first: by how recent the newest message is, then, for a room
/// active this week, by how many people posted.
pub fn most_active_first(a: Option<&Activity>, b: Option<&Activity>, now: u64) -> Ordering {
    let rank = |a: Option<&Activity>| match a.map(|a| (a.level(now), a.people)) {
        Some((level, people)) if level >= Level::Week => (level, people),
        Some((level, _)) => (level, 0),
        None => (Level::Unknown, 0),
    };
    rank(b).cmp(&rank(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn at(ago: u64, people: u32) -> Option<Activity> {
        Activity::decode(&format!("{NOW}.{}.{people}", NOW - ago))
    }

    fn label(a: Option<Activity>, now: u64) -> Option<String> {
        activity_label(a.as_ref(), now)
    }

    /// The same cases as Atlas's `the_words_follow_recency_and_band`.
    #[test]
    fn the_words_are_atlass() {
        for (ago, people, want) in [
            (0, 27, "Active today · 20+ people this week"),
            (DAY, 2, "Active today · 2+ people this week"),
            (3600, 1, "Active today"),
            (DAY + 1, 5, "Active this week · 5+ people"),
            (WEEK, 1, "Active this week"),
            (WEEK + 1, 0, "Quiet this week"),
            (MONTH, 0, "Quiet this week"),
            (MONTH + 1, 0, "No recent messages"),
            // Written as 0: no message at all.
            (NOW, 0, "No recent messages"),
        ] {
            assert_eq!(label(at(ago, people), NOW).as_deref(), Some(want));
        }
    }

    #[test]
    fn the_words_age_with_the_readers_clock_and_then_go() {
        let a = at(20 * 3600, 5);
        assert!(label(a, NOW + 5 * 3600)
            .unwrap()
            .starts_with("Active this week"));
        assert!(label(a, NOW + SHOWN_FOR_SECS).is_some());
        assert_eq!(label(a, NOW + SHOWN_FOR_SECS + 1), None);
        assert_eq!(label(a, 0), label(a, NOW), "a clock that is behind");
        assert_eq!(label(None, NOW), None);
    }

    #[test]
    fn nonsense_is_no_measurement() {
        for bad in [
            "",
            "1",
            "1.1",
            "a.b.c",
            "5.6.1",
            "-1.0.0",
            "5.4.99999999999",
        ] {
            assert_eq!(Activity::decode(bad), None, "{bad}");
        }
        assert!(Activity::decode("5.4.1.later").is_some());
    }

    /// From a signed index, and only for a room Atlas could read last time.
    #[test]
    fn a_listing_carries_the_reading_unless_the_room_is_unreachable() {
        use crate::atlas::fixtures::{build, owner_b58, room, verify_status};
        use crate::atlas::{search, RoomFilter};
        for (status, want) in [("live", at(60, 20)), ("unreachable", None)] {
            let mut e = room(1, 1, "Room", owner_b58(11));
            e.ext = Some([("ac".to_string(), format!("{NOW}.{}.20", NOW - 60))].into());
            e.verified.as_mut().unwrap().status = verify_status(status);
            let hits = search(&build(vec![e]).state, &RoomFilter::default());
            assert_eq!(hits[0].activity, want, "{status}");
        }
    }

    #[test]
    fn rooms_sort_by_recency_then_people_with_unmeasured_ones_above_quiet_ones() {
        let order = [
            at(60, 20),
            at(3600, 2),
            at(3 * DAY, 50),
            at(2 * DAY, 5),
            None,
            at(10 * DAY, 0),
            at(60 * DAY, 0),
        ];
        // How many posted says nothing about a room that has gone quiet.
        assert_eq!(
            most_active_first(at(10 * DAY, 50).as_ref(), at(10 * DAY, 0).as_ref(), NOW),
            Ordering::Equal
        );
        let mut sorted = order;
        sorted.reverse();
        sorted.sort_by(|a, b| most_active_first(a.as_ref(), b.as_ref(), NOW));
        assert_eq!(sorted, order);
        // Once it is too old, a measurement counts as none.
        let later = NOW + 3 * DAY;
        assert_eq!(
            most_active_first(order[0].as_ref(), None, later),
            Ordering::Equal
        );
    }
}
