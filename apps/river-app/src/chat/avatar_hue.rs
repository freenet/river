//! Which of ten hues each member's avatar is drawn in.
//!
//! As in the web UI (`ui/src/avatar_salt.rs`), the hue is a BLAKE3 keyed hash of who the member
//! is, under a salt only this device knows, so nobody can work out or choose the colour a
//! particular person sees for a key. Colour is a weak hint, not an identity check: one guess in
//! ten matches.
//!
//! What is hashed is the member's full River id ([`super::model::Member::full_id`], a hash of
//! their key), never the view's own small `id`: that is a position in the member list, so
//! someone joining or leaving gives other people a new one (freenet/river#1295). It is the id
//! and not the key because the id is also known for someone who has left but whose messages
//! remain, and for the other person in a direct-message thread.
//!
//! The salt comes from a random seed kept in this app's preferences ([`SEED_PREF`]), and
//! differs per room, so a person's colour in one room says nothing about their key in another.
//! It must never come from the user's signing key: whoever invited them generated that key and
//! could compute it. The web UI keeps a seed of its own in the chat delegate, so the two apps
//! draw a member in different hues.

/// The preference the seed is kept under, in base58.
pub const SEED_PREF: &str = "avatar_colour_seed";

/// Hashed ahead of the room key to make a room's salt.
const ROOM_SALT_DOMAIN: &[u8] = b"freenet river desktop avatar colour salt v1";

/// How many hues there are, and the degrees between two of them (the web UI's
/// `AVATAR_HUE_STEPS`): closer ones look the same at the avatars' low chroma.
const STEPS: u16 = 10;
const STEP_DEGREES: u16 = 360 / STEPS;

/// This device's secret for avatar colours.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AvatarSeed([u8; 32]);

/// Redacted: whoever has the seed can aim a colour at this user.
impl std::fmt::Debug for AvatarSeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AvatarSeed(..)")
    }
}

impl AvatarSeed {
    /// The example rooms' seed, fixed so snapshots do not change from run to run, and chosen
    /// so that no two people in an example room share a hue.
    pub const EXAMPLE: AvatarSeed = {
        let mut seed = [0; 32];
        seed[0] = 9;
        AvatarSeed(seed)
    };

    pub fn random() -> Self {
        use rand::RngCore;
        let mut seed = [0; 32];
        rand::thread_rng().fill_bytes(&mut seed);
        AvatarSeed(seed)
    }

    /// As [`SEED_PREF`] holds it.
    pub fn encode(&self) -> String {
        bs58::encode(self.0).into_string()
    }

    /// `None` for anything [`AvatarSeed::encode`] did not write.
    pub fn decode(stored: &str) -> Option<Self> {
        let bytes = bs58::decode(stored).into_vec().ok()?;
        bytes.try_into().ok().map(AvatarSeed)
    }

    /// The hue, in degrees, of the member with this full id in the room keyed `room`.
    pub fn hue(&self, room: &str, full_id: i64) -> u16 {
        let mut salt = blake3::Hasher::new_keyed(&self.0);
        salt.update(ROOM_SALT_DOMAIN);
        salt.update(room.as_bytes());
        let hash = blake3::keyed_hash(salt.finalize().as_bytes(), &full_id.to_le_bytes());
        let mut head = [0; 8];
        head.copy_from_slice(&hash.as_bytes()[..8]);
        (u64::from_le_bytes(head) % u64::from(STEPS)) as u16 * STEP_DEGREES
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn a_hue_depends_on_the_seed_the_room_and_the_member() {
        let hues = |seed: AvatarSeed, room: &str| -> Vec<u16> {
            (0..64).map(|id| seed.hue(room, id)).collect()
        };
        let (a, b) = (AvatarSeed([1; 32]), AvatarSeed([2; 32]));
        assert_eq!(hues(a, "room"), hues(a, "room"));
        assert_ne!(hues(a, "room"), hues(b, "room"));
        assert_ne!(hues(a, "room"), hues(a, "other"));
        // All ten hues are used, and nothing between them.
        let used: BTreeSet<u16> = hues(a, "room").into_iter().collect();
        assert_eq!(
            used,
            (0..STEPS)
                .map(|n| n * STEP_DEGREES)
                .collect::<BTreeSet<_>>()
        );
    }

    /// A release that computed hues differently would change everyone's colours at once.
    #[test]
    fn the_hues_of_a_stored_seed_do_not_change_between_releases() {
        let seed = AvatarSeed([1; 32]);
        let hues: Vec<u16> = [i64::MIN, -1, 0, 1, i64::MAX]
            .map(|id| seed.hue("room", id))
            .to_vec();
        assert_eq!(hues, [324, 72, 108, 288, 108]);
    }

    #[test]
    fn a_seed_reads_back_as_written_and_never_prints() {
        let seed = AvatarSeed::random();
        assert_ne!(seed, AvatarSeed::random());
        assert_eq!(AvatarSeed::decode(&seed.encode()), Some(seed));
        for bad in ["", "0OIl", "abc"] {
            assert_eq!(AvatarSeed::decode(bad), None, "{bad:?}");
        }
        assert_eq!(format!("{seed:?}"), "AvatarSeed(..)");
    }

    #[test]
    fn no_two_people_in_an_example_room_share_a_hue() {
        let rooms = crate::chat::example::data().rooms;
        for r in &rooms {
            let hues: BTreeSet<u16> = r
                .members
                .iter()
                .map(|m| AvatarSeed::EXAMPLE.hue(&r.key, m.full_id))
                .collect();
            assert_eq!(hues.len(), r.members.len(), "{}", r.key);
        }
    }
}
