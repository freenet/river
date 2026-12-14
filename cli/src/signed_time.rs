//! Timestamps that get signed.
//!
//! River signs the CBOR of structs holding a `SignedTime` (`MessageV1.time`, `UserBan.banned_at`,
//! `SecretVersionRecordV1.created_at`). `SignedTime` keeps the exact `(secs, nanos)` pair, so a
//! verifier's decode and re-encode returns the signed bytes on every platform, Windows included
//! (freenet/river#971, #1018). For stamps this build makes, the whole-millisecond rounding here is
//! therefore no longer needed for signatures to verify. It stays for two reasons: it keeps stamps
//! compatible with the web UI's millisecond precision, and older Windows builds of riverctl and the
//! desktop app (which floor decoded times to 100ns) can only verify stamps that are whole
//! milliseconds.
//!
//! Never apply this to a timestamp that is already signed: it would change the signed bytes.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `t` truncated to a whole millisecond.
pub fn whole_millis(t: SystemTime) -> SystemTime {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => UNIX_EPOCH + trunc(d),
        Err(e) => UNIX_EPOCH - trunc(e.duration()),
    }
}

fn trunc(d: Duration) -> Duration {
    Duration::new(d.as_secs(), d.subsec_millis() * 1_000_000)
}

/// The current time, as a whole millisecond. Use for every signed timestamp.
// The one raw clock read for signed times; it is rounded on the next line.
#[allow(clippy::disallowed_methods)]
pub fn now() -> SystemTime {
    whole_millis(SystemTime::now())
}

/// `t` as a `chrono` time, for display. A time past chrono's range (a peer can sign any
/// `u64` of seconds) becomes the latest time chrono holds: `DateTime::from(SystemTime)`
/// panics there.
pub fn utc_datetime(t: river_core::SignedTime) -> chrono::DateTime<chrono::Utc> {
    let secs = i64::try_from(t.secs()).unwrap_or(i64::MAX);
    chrono::DateTime::from_timestamp(secs, t.nanos())
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)
}

/// `unix_secs` (seconds since the epoch, e.g. a DM timestamp) as a UTC datetime. Values beyond
/// chrono's range clamp to `MAX_UTC` instead of panicking in `DateTime::from(SystemTime)`.
pub fn utc_datetime_from_unix_secs(unix_secs: u64) -> chrono::DateTime<chrono::Utc> {
    let secs = i64::try_from(unix_secs).unwrap_or(i64::MAX);
    chrono::DateTime::from_timestamp(secs, 0).unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)
}

#[cfg(test)]
mod utc_datetime_tests {
    use super::{utc_datetime, utc_datetime_from_unix_secs};
    use chrono::{DateTime, Local, Utc};

    #[test]
    fn unix_secs_clamp_instead_of_panicking() {
        for secs in [u64::MAX, 1 << 63, i64::MAX as u64, u32::MAX as u64 * 1000] {
            let dt = utc_datetime_from_unix_secs(secs);
            let local: DateTime<Local> = dt.into();
            assert!(!local.format("%Y-%m-%d %H:%M:%S").to_string().is_empty());
        }
        assert_eq!(
            utc_datetime_from_unix_secs(u64::MAX),
            DateTime::<Utc>::MAX_UTC
        );
        assert_eq!(
            utc_datetime_from_unix_secs(1_700_000_000).timestamp(),
            1_700_000_000
        );
    }

    #[test]
    fn max_utc_converts_to_local_and_formats() {
        // The CLI's display paths (api.rs, commands/message.rs) do exactly this.
        let local: DateTime<Local> = utc_datetime(river_core::SignedTime::MAX).into();
        assert!(!local.format("%Y-%m-%d %H:%M:%S").to_string().is_empty());
        let local: DateTime<Local> = DateTime::<Utc>::MAX_UTC.into();
        assert!(!local.to_rfc3339().is_empty());
    }

    use river_core::SignedTime;

    #[test]
    fn out_of_range_times_clamp_instead_of_panicking() {
        for t in [
            SignedTime::MAX,
            SignedTime::new(1 << 63, 0).unwrap(),
            SignedTime::new(i64::MAX as u64, 5).unwrap(),
        ] {
            assert_eq!(utc_datetime(t), chrono::DateTime::<chrono::Utc>::MAX_UTC);
        }
        let t = SignedTime::new(1_700_000_000, 123_456_789).unwrap();
        assert_eq!(utc_datetime(t).timestamp(), 1_700_000_000);
        assert_eq!(utc_datetime(t).timestamp_subsec_nanos(), 123_456_789);
        assert_eq!(utc_datetime(SignedTime::UNIX_EPOCH).timestamp(), 0);
        // In chrono's range: exact.
        let far = SignedTime::new(u32::MAX as u64 * 1000, 0).unwrap();
        assert_eq!(utc_datetime(far).timestamp(), u32::MAX as i64 * 1000);
    }
}

/// How far ahead of the sender's clock a stamp may be pushed.
///
/// Deliberately larger than the display clamp in `ui/src/components/conversation.rs`
/// (`CLOCK_SKEW_TOLERANCE_SECS`, 60 s). A stamp more than 60 s ahead of real time shows with the "~"
/// clamp mark, which is accurate: the stamp is ahead of real time. Five minutes is the bound on
/// how far one future-dated or hostile message can drag every later send.
pub const SEND_FUTURE_CAP: Duration = Duration::from_secs(5 * 60);

/// The stamp for a message sent at `now`, given the newest message time the sender holds
/// (freenet/river#1253): `max(now, newest + 1 ms)`, at most [`SEND_FUTURE_CAP`] past `now`.
/// Without it a reply sorts above a message whose author's clock runs ahead, because the room
/// orders by `(time, id)`. Whole milliseconds. The same function, with the same vectors, is in
/// `ui/src/util/send_time.rs` and in the other native client; change all three together.
pub fn send_time(now: SystemTime, newest_visible: Option<river_core::SignedTime>) -> SystemTime {
    let now = whole_millis(now);
    let Some(newest) = newest_visible else {
        return now;
    };
    let cap = now + SEND_FUTURE_CAP;
    // Rounded down first, so the +1 ms is strictly after `newest` even for a sub-millisecond time.
    let after = newest
        .whole_millis()
        .checked_add(Duration::from_millis(1))
        .map(SystemTime::from);
    match after {
        Some(a) if a > now => a.min(cap),
        Some(_) => now,
        None => cap,
    }
}

/// The largest message time in `state`.
pub fn newest_message_time(
    state: &river_core::room_state::ChatRoomStateV1,
) -> Option<river_core::SignedTime> {
    state
        .recent_messages
        .messages
        .iter()
        .map(|m| m.message.time)
        .max()
}

#[cfg(test)]
mod send_time_tests {
    use super::*;
    use river_core::SignedTime;

    const NOW: u64 = 1_800_000_000_000;

    /// `(now_ms, newest_ms, expected_ms)`. Identical in the web UI and the other native client.
    const VECTORS: &[(u64, Option<u64>, u64)] = &[
        (NOW, None, NOW),
        (NOW, Some(NOW + 30_000), NOW + 30_001),
        (NOW, Some(NOW - 5_000), NOW),
        (NOW, Some(NOW - 1), NOW),
        (NOW, Some(NOW), NOW + 1),
        (NOW, Some(NOW + 3_600_000), NOW + 300_000),
        (NOW, Some(NOW + 299_999), NOW + 300_000),
        (NOW, Some(NOW + 300_000), NOW + 300_000),
    ];

    fn sys(ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(ms)
    }

    fn signed(ms: u64) -> SignedTime {
        sys(ms).into()
    }

    #[test]
    fn shared_vectors() {
        for &(now, newest, want) in VECTORS {
            assert_eq!(
                send_time(sys(now), newest.map(signed)),
                sys(want),
                "now={now} newest={newest:?}"
            );
        }
    }

    #[test]
    fn a_sub_millisecond_newest_is_beaten_and_a_maximal_one_capped() {
        let newest = SignedTime::new(NOW / 1000 + 10, 500_900_000).unwrap();
        let t = SignedTime::from(send_time(sys(NOW), Some(newest)));
        assert!(t > newest);
        assert_eq!(t, t.whole_millis());
        assert_eq!(
            send_time(sys(NOW), Some(SignedTime::MAX)),
            sys(NOW + 300_000)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
    use river_core::room_state::member::MemberId;
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};

    /// Not a multiple of 100 ns, as `SystemTime::now()` is on Linux and macOS.
    fn awkward() -> SystemTime {
        UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789)
    }

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    #[derive(serde::Serialize)]
    struct RawTime {
        secs_since_epoch: u64,
        nanos_since_epoch: u32,
    }

    /// `MessageV1` as the signer's CBOR holds it, with the time written as raw numbers so it is
    /// not floored to this platform's clock resolution before it is signed.
    #[derive(serde::Serialize)]
    struct RawMessage {
        room_owner: MemberId,
        author: MemberId,
        time: RawTime,
        content: RoomMessageBody,
    }

    #[derive(serde::Serialize)]
    struct RawBan {
        owner_member_id: MemberId,
        banned_at: RawTime,
        banned_user: MemberId,
    }

    fn raw(nanos: u32) -> RawTime {
        RawTime {
            secs_since_epoch: 1_700_000_000,
            nanos_since_epoch: nanos,
        }
    }

    fn cbor<T: serde::Serialize>(v: &T) -> Vec<u8> {
        let mut out = Vec::new();
        ciborium::ser::into_writer(v, &mut out).unwrap();
        out
    }

    /// What a verifier does: decode the signed bytes into the real struct.
    fn decoded_message(bytes: &[u8], sig: ed25519_dalek::Signature) -> AuthorizedMessageV1 {
        let m: MessageV1 = ciborium::de::from_reader(bytes).unwrap();
        AuthorizedMessageV1::with_signature(m, sig)
    }

    fn decoded_ban(bytes: &[u8], by: MemberId, sig: ed25519_dalek::Signature) -> AuthorizedUserBan {
        let b: UserBan = ciborium::de::from_reader(bytes).unwrap();
        AuthorizedUserBan::with_signature(b, by, sig)
    }

    fn signed_raw(
        nanos: u32,
    ) -> (
        SigningKey,
        Vec<u8>,
        ed25519_dalek::Signature,
        Vec<u8>,
        ed25519_dalek::Signature,
    ) {
        use ed25519_dalek::Signer;
        let sk = key();
        let me = MemberId::from(sk.verifying_key());
        let other = MemberId::from(&SigningKey::from_bytes(&[9u8; 32]).verifying_key());
        let m = cbor(&RawMessage {
            room_owner: me,
            author: me,
            time: raw(nanos),
            content: RoomMessageBody::public("hi".to_string()),
        });
        let b = cbor(&RawBan {
            owner_member_id: me,
            banned_at: raw(nanos),
            banned_user: other,
        });
        let (ms, bs) = (sk.sign(&m), sk.sign(&b));
        (sk, m, ms, b, bs)
    }

    #[test]
    fn a_time_with_nanoseconds_signed_by_another_platform_verifies_after_decode() {
        // 123_456_789 ns is what `SystemTime::now()` gives on Linux, not a multiple of 100.
        let (sk, m, ms, b, bs) = signed_raw(123_456_789);
        let me = MemberId::from(sk.verifying_key());
        decoded_message(&m, ms)
            .validate(&sk.verifying_key())
            .unwrap();
        decoded_ban(&b, me, bs)
            .verify_signature(&sk.verifying_key())
            .unwrap();
    }

    #[test]
    fn a_whole_millisecond_verifies_after_decode() {
        let (sk, m, ms, b, bs) = signed_raw(123_000_000);
        let me = MemberId::from(sk.verifying_key());
        decoded_message(&m, ms)
            .validate(&sk.verifying_key())
            .unwrap();
        decoded_ban(&b, me, bs)
            .verify_signature(&sk.verifying_key())
            .unwrap();
    }

    #[test]
    fn rounding_truncates_and_is_idempotent() {
        let t = whole_millis(awkward());
        assert_eq!(t, UNIX_EPOCH + Duration::new(1_700_000_000, 123_000_000));
        assert_eq!(whole_millis(t), t);
        let before = UNIX_EPOCH - Duration::new(5, 123_456_789);
        // Truncation is toward the epoch, as for a time after it.
        assert_eq!(
            whole_millis(before),
            UNIX_EPOCH - Duration::new(5, 123_000_000)
        );
        assert_eq!(whole_millis(whole_millis(before)), whole_millis(before));
    }

    #[test]
    fn now_is_a_whole_millisecond() {
        for _ in 0..1000 {
            let d = now().duration_since(UNIX_EPOCH).unwrap();
            assert_eq!(d.subsec_nanos() % 1_000_000, 0);
        }
    }
}
