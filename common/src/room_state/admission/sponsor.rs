//! Sponsoring a newcomer (freenet/river#1222): the check every client makes
//! before it signs, and the delta it sends. The web UI and the desktop app call
//! this module, so who may sponsor whom cannot drift between them. riverctl
//! (`member sponsor`) keeps its own copy until river-core's next release, and a
//! test there fails when the copy and this module disagree.
//!
//! A newcomer is a provisional member: a key admitted by proof of work, with a
//! provisional entry and no member record. Sponsoring signs an ordinary member
//! record for that key, invited by the sponsor. The record supersedes the
//! provisional entry; the newcomer keeps their key, `member_info` and messages.
//! The contract takes the record when its signer is the owner or a present
//! member, which is why any full member may sponsor, not only deputies.
//!
//! Client only: behind the `admission` feature, which the room-contract and
//! chat-delegate WASM builds do not enable, so none of this is compiled into
//! them.

use crate::room_state::member::{AuthorizedMember, Member, MemberId, MembersDelta};
use crate::room_state::{ChatRoomStateV1, ChatRoomStateV1Delta};
use ed25519_dalek::{SigningKey, VerifyingKey};
use std::fmt;

/// How long a click on Sponsor waits before anything is signed or sent, so the
/// sponsor can take it back (Undo). Every client uses this one value; 0 sends
/// at once. Nothing is signed during the window, so leaving the room or
/// closing the app in it cancels the sponsorship rather than sending it.
pub const SPONSOR_UNDO_WINDOW_MS: u64 = 5_000;

/// Why a sponsorship is not offered or not sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SponsorRefusal {
    /// The signer is neither the room owner nor a present member: the contract
    /// would skip the record. A newcomer cannot sponsor.
    NotASponsor,
    /// The target is not a present provisional entry, or already has a member
    /// record.
    NotANewcomer(MemberId),
    /// The target is banned, as a newcomer or as a member.
    Banned(MemberId),
    /// The target id names no single provisional key.
    NoSingleKey(MemberId),
    /// A key was given and the provisional entry carries another key with the
    /// same id.
    KeyMismatch(MemberId),
    /// The room holds 90% or more of `max_members`; the rest is kept for
    /// invited members.
    RoomNearlyFull { held: usize, max: usize },
}

/// Why nobody can be sponsored in a room this full, in the words every client
/// shows.
pub fn nearly_full_text(held: usize, max: usize) -> String {
    format!("The room is nearly full ({held} of {max} members), so new members can't be sponsored.")
}

/// The reason, in the words the web UI and the desktop app show: the one place
/// they are written.
impl fmt::Display for SponsorRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotASponsor => {
                f.write_str("Only the room's owner or a member can sponsor a newcomer.")
            }
            Self::NotANewcomer(_) => f.write_str("They are no longer a newcomer."),
            Self::Banned(_) => f.write_str("They are banned."),
            Self::NoSingleKey(_) | Self::KeyMismatch(_) => {
                f.write_str("Could not tell which newcomer they are.")
            }
            Self::RoomNearlyFull { held, max } => f.write_str(&nearly_full_text(*held, *max)),
        }
    }
}

impl std::error::Error for SponsorRefusal {}

/// Whether `sponsor_vk` may sign a member record in this room: the owner's key,
/// or the key of a present member record. A newcomer (provisional entry only)
/// may not.
pub fn can_sponsor(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    sponsor_vk: &VerifyingKey,
) -> bool {
    if sponsor_vk == owner_vk {
        return true;
    }
    state
        .members
        .members_by_member_id()
        .get(&MemberId::from(sponsor_vk))
        .is_some_and(|record| record.member.member_vk == *sponsor_vk)
}

/// `Some((held, max))` when the room holds 90% or more of `max_members`, where
/// sponsoring stops so the remaining places are kept for invited members.
pub fn room_nearly_full(state: &ChatRoomStateV1) -> Option<(usize, usize)> {
    let held = state.members.members.len();
    let max = state.configuration.configuration.max_members;
    (held.saturating_mul(10) >= max.saturating_mul(9)).then_some((held, max))
}

/// Every check before signing a sponsorship of `target` by `sponsor_vk`, and the
/// target's provisional key. `expected_vk`, when given, must be the key the
/// entry carries (a caller that names a full key means that exact key, not
/// another that hashes to the same id).
///
/// The checks, in order: the sponsor is the owner or a present member; the
/// target is a provisional entry with no member record; it is not banned in
/// either list; it has exactly one provisional key; that key is `expected_vk`;
/// the room is below 90% of `max_members`.
pub fn sponsor_preflight(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    sponsor_vk: &VerifyingKey,
    target: MemberId,
    expected_vk: Option<&VerifyingKey>,
) -> Result<VerifyingKey, SponsorRefusal> {
    if !can_sponsor(state, owner_vk, sponsor_vk) {
        return Err(SponsorRefusal::NotASponsor);
    }
    if target == MemberId::from(owner_vk)
        || state.members.members_by_member_id().contains_key(&target)
    {
        return Err(SponsorRefusal::NotANewcomer(target));
    }
    let keys: Vec<VerifyingKey> = state
        .provisional
        .entries
        .iter()
        .filter(|e| e.member_id() == target)
        .map(|e| e.provisional.member_vk)
        .collect();
    if keys.is_empty() {
        return Err(SponsorRefusal::NotANewcomer(target));
    }
    if is_banned(state, target) {
        return Err(SponsorRefusal::Banned(target));
    }
    let target_vk = match keys.as_slice() {
        [k] => *k,
        _ => return Err(SponsorRefusal::NoSingleKey(target)),
    };
    if expected_vk.is_some_and(|k| *k != target_vk) {
        return Err(SponsorRefusal::KeyMismatch(target));
    }
    if let Some((held, max)) = room_nearly_full(state) {
        return Err(SponsorRefusal::RoomNearlyFull { held, max });
    }
    Ok(target_vk)
}

/// Whether `target` is banned, as a newcomer (`provisional.bans`) or as a
/// member (the room's `bans`).
pub fn is_banned(state: &ChatRoomStateV1, target: MemberId) -> bool {
    state
        .provisional
        .bans
        .iter()
        .any(|b| b.ban.target == target)
        || state.bans.0.iter().any(|b| b.ban.banned_user == target)
}

/// The signed sponsorship: one ordinary member record for `target_vk`, invited
/// by the holder of `sponsor_key`. The newcomer's `member_info` and messages are
/// already in the room, so nothing else rides along.
pub fn sponsor_delta(
    owner_vk: &VerifyingKey,
    sponsor_key: &SigningKey,
    target_vk: VerifyingKey,
) -> ChatRoomStateV1Delta {
    let member = Member {
        owner_member_id: MemberId::from(owner_vk),
        invited_by: MemberId::from(&sponsor_key.verifying_key()),
        member_vk: target_vk,
    };
    ChatRoomStateV1Delta {
        members: Some(MembersDelta::new(vec![AuthorizedMember::new(
            member,
            sponsor_key,
        )])),
        ..Default::default()
    }
}

/// A newcomer as a client lists it for sponsoring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Newcomer {
    pub id: MemberId,
    pub vk: VerifyingKey,
}

/// What a reader may do about the room's newcomers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SponsorOffer {
    /// The reader cannot sponsor (a newcomer, or a reader with no key here):
    /// show no prompt and an inert marker.
    NotASponsor,
    /// The reader could sponsor, but the room is at 90% or more of
    /// `max_members`: show the marker inert, with this reason.
    RoomNearlyFull { held: usize, max: usize },
    /// The reader may sponsor these newcomers.
    Sponsor(Vec<Newcomer>),
}

/// The room's newcomers in the room's order: a provisional entry with no member
/// record, not the owner, not banned in either list, and the only entry for its
/// id. Exactly the targets [`sponsor_preflight`] accepts, apart from the
/// sponsor and capacity checks.
pub fn sponsorable_newcomers(state: &ChatRoomStateV1, owner_vk: &VerifyingKey) -> Vec<Newcomer> {
    let owner = MemberId::from(owner_vk);
    let members = state.members.members_by_member_id();
    let mut count: std::collections::HashMap<MemberId, usize> = std::collections::HashMap::new();
    for e in &state.provisional.entries {
        *count.entry(e.member_id()).or_default() += 1;
    }
    state
        .provisional
        .entries
        .iter()
        .map(|e| Newcomer {
            id: e.member_id(),
            vk: e.provisional.member_vk,
        })
        .filter(|n| {
            n.id != owner
                && !members.contains_key(&n.id)
                && count.get(&n.id) == Some(&1)
                && !is_banned(state, n.id)
        })
        .collect()
}

/// What `reader_vk` (`None`: no key for this room) is offered.
pub fn sponsor_offer(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    reader_vk: Option<&VerifyingKey>,
) -> SponsorOffer {
    let Some(reader_vk) = reader_vk else {
        return SponsorOffer::NotASponsor;
    };
    if !can_sponsor(state, owner_vk, reader_vk) {
        return SponsorOffer::NotASponsor;
    }
    if let Some((held, max)) = room_nearly_full(state) {
        return SponsorOffer::RoomNearlyFull { held, max };
    }
    SponsorOffer::Sponsor(sponsorable_newcomers(state, owner_vk))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room_state::ban::{AuthorizedUserBan, UserBan};
    use crate::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use crate::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use crate::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    use crate::room_state::provisional::{
        leading_zero_bits, pow_hash, AdmissionEvidence, AuthorizedProvisionalBan,
        AuthorizedProvisionalMember, PowPolicy, ProvisionalBan, ProvisionalDelta,
        ProvisionalMember, PublicRoomPolicy,
    };
    use crate::room_state::ChatRoomParametersV1;
    use freenet_scaffold::ComposableState;

    fn key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }

    fn msg(owner: &SigningKey, k: &SigningKey, t: u64) -> AuthorizedMessageV1 {
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: id(owner),
                author: id(k),
                time: (std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000 + t))
                    .into(),
                content: RoomMessageBody::public("hi".to_string()),
            },
            k,
        )
    }

    /// A newcomer's join: an entry with 4 bits of work, its `member_info` and a
    /// first message (an entry is held only with a recent message).
    fn join_delta(
        owner_vk: &VerifyingKey,
        owner: &SigningKey,
        k: &SigningKey,
        t: u64,
    ) -> ChatRoomStateV1Delta {
        let nonce = (0u64..)
            .find(|n| leading_zero_bits(&pow_hash(owner_vk, &k.verifying_key(), 1, *n)) >= 4)
            .unwrap();
        ChatRoomStateV1Delta {
            provisional: Some(ProvisionalDelta {
                entries: vec![AuthorizedProvisionalMember::new(
                    owner_vk,
                    ProvisionalMember {
                        member_vk: k.verifying_key(),
                        evidence: AdmissionEvidence::Pow { nonce },
                    },
                    k,
                )],
                bans: vec![],
            }),
            member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                MemberInfo::new_public(id(k), 1, format!("newcomer{t}")),
                k,
            )]),
            recent_messages: Some(vec![msg(owner, k, t)]),
            ..Default::default()
        }
    }

    /// A public room owned by `owner` at 4 bits of work, with one invited member
    /// `member` and two newcomers `a` and `b`.
    struct Fixture {
        owner: SigningKey,
        member: SigningKey,
        a: SigningKey,
        b: SigningKey,
        state: ChatRoomStateV1,
    }

    fn fixture() -> Fixture {
        let owner = key(200);
        let owner_vk = owner.verifying_key();
        let member = key(1);
        let a = key(10);
        let b = key(11);
        let config = Configuration {
            owner_member_id: id(&owner),
            max_recent_messages: 40,
            max_members: 20,
            public_admission: Some(PublicRoomPolicy {
                listed: false,
                max_provisional: 5,
                max_provisional_messages: 20,
                max_provisional_bans: 5,
                pow: Some(PowPolicy {
                    difficulty_bits: 4,
                    epoch: 1,
                }),
            }),
            ..Default::default()
        };
        let mut state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, &owner),
            ..Default::default()
        };
        let invite = ChatRoomStateV1Delta {
            members: Some(MembersDelta::new(vec![AuthorizedMember::new(
                Member {
                    owner_member_id: id(&owner),
                    invited_by: id(&owner),
                    member_vk: member.verifying_key(),
                },
                &owner,
            )])),
            member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                MemberInfo::new_public(id(&member), 1, "member".to_string()),
                &member,
            )]),
            // A bare invite is pruned for inactivity, so the member posts.
            recent_messages: Some(vec![msg(&owner, &member, 1)]),
            ..Default::default()
        };
        apply(&mut state, &owner_vk, invite);
        apply(&mut state, &owner_vk, join_delta(&owner_vk, &owner, &a, 5));
        apply(&mut state, &owner_vk, join_delta(&owner_vk, &owner, &b, 6));
        assert_eq!(
            state.provisional.entries.len(),
            2,
            "both newcomers admitted"
        );
        assert_eq!(state.members.members.len(), 1);
        Fixture {
            owner,
            member,
            a,
            b,
            state,
        }
    }

    fn set_max(f: &mut Fixture, max: usize) {
        let mut config = f.state.configuration.configuration.clone();
        config.max_members = max;
        f.state.configuration = AuthorizedConfigurationV1::new(config, &f.owner);
    }

    fn id(k: &SigningKey) -> MemberId {
        MemberId::from(&k.verifying_key())
    }

    #[test]
    fn owner_and_full_member_may_sponsor_a_newcomer() {
        let f = fixture();
        let owner_vk = f.owner.verifying_key();
        for sponsor in [&f.owner, &f.member] {
            let vk = sponsor_preflight(
                &f.state,
                &owner_vk,
                &sponsor.verifying_key(),
                id(&f.a),
                None,
            )
            .expect("allowed");
            assert_eq!(vk, f.a.verifying_key());
            let ok = sponsor_preflight(
                &f.state,
                &owner_vk,
                &sponsor.verifying_key(),
                id(&f.a),
                Some(&f.a.verifying_key()),
            );
            assert_eq!(ok, Ok(f.a.verifying_key()));
        }
    }

    #[test]
    fn a_newcomer_or_a_stranger_cannot_sponsor() {
        let f = fixture();
        let owner_vk = f.owner.verifying_key();
        // A newcomer: provisional entry only.
        assert_eq!(
            sponsor_preflight(&f.state, &owner_vk, &f.b.verifying_key(), id(&f.a), None),
            Err(SponsorRefusal::NotASponsor)
        );
        // A key the room does not know.
        assert_eq!(
            sponsor_preflight(&f.state, &owner_vk, &key(9).verifying_key(), id(&f.a), None),
            Err(SponsorRefusal::NotASponsor)
        );
        assert_eq!(
            sponsor_offer(&f.state, &owner_vk, Some(&f.b.verifying_key())),
            SponsorOffer::NotASponsor
        );
        assert_eq!(
            sponsor_offer(&f.state, &owner_vk, None),
            SponsorOffer::NotASponsor
        );
    }

    #[test]
    fn members_owner_and_unknown_ids_are_not_newcomers() {
        let f = fixture();
        let owner_vk = f.owner.verifying_key();
        let me = f.owner.verifying_key();
        for target in [id(&f.member), id(&f.owner), id(&key(9))] {
            assert_eq!(
                sponsor_preflight(&f.state, &owner_vk, &me, target, None),
                Err(SponsorRefusal::NotANewcomer(target))
            );
        }
        // A member record beside a newcomer entry for the same key (a state the room
        // never keeps, built by hand): a member already, so not sponsored again.
        let mut both = f.state.clone();
        both.members.members.push(AuthorizedMember::new(
            Member {
                owner_member_id: id(&f.owner),
                invited_by: id(&f.owner),
                member_vk: f.a.verifying_key(),
            },
            &f.owner,
        ));
        assert_eq!(
            sponsor_preflight(&both, &owner_vk, &me, id(&f.a), None),
            Err(SponsorRefusal::NotANewcomer(id(&f.a)))
        );
    }

    #[test]
    fn a_banned_newcomer_is_refused_in_either_ban_list() {
        let f = fixture();
        let owner_vk = f.owner.verifying_key();
        let me = f.owner.verifying_key();

        let mut provisional_ban = f.state.clone();
        provisional_ban
            .provisional
            .bans
            .push(AuthorizedProvisionalBan::new(
                &owner_vk,
                ProvisionalBan {
                    banned_by: id(&f.owner),
                    banned_at: std::time::SystemTime::UNIX_EPOCH.into(),
                    target: id(&f.a),
                },
                &f.owner,
            ));
        let mut member_ban = f.state.clone();
        member_ban.bans.0.push(AuthorizedUserBan::new(
            UserBan {
                owner_member_id: id(&f.owner),
                banned_at: std::time::SystemTime::UNIX_EPOCH.into(),
                banned_user: id(&f.a),
            },
            id(&f.owner),
            &f.owner,
        ));
        for state in [&provisional_ban, &member_ban] {
            assert_eq!(
                sponsor_preflight(state, &owner_vk, &me, id(&f.a), None),
                Err(SponsorRefusal::Banned(id(&f.a)))
            );
            let offer = sponsor_offer(state, &owner_vk, Some(&me));
            assert_eq!(
                offer,
                SponsorOffer::Sponsor(vec![Newcomer {
                    id: id(&f.b),
                    vk: f.b.verifying_key()
                }])
            );
        }
    }

    #[test]
    fn every_refusal_has_one_wording_for_every_client() {
        let a = MemberId::from(&SigningKey::from_bytes(&[3; 32]).verifying_key());
        assert_eq!(
            SponsorRefusal::NoSingleKey(a).to_string(),
            "Could not tell which newcomer they are."
        );
        assert_eq!(
            SponsorRefusal::KeyMismatch(a).to_string(),
            SponsorRefusal::NoSingleKey(a).to_string()
        );
        assert_eq!(
            SponsorRefusal::RoomNearlyFull { held: 9, max: 10 }.to_string(),
            nearly_full_text(9, 10)
        );
        assert!(nearly_full_text(9, 10).contains("(9 of 10 members)"));
        for why in [
            SponsorRefusal::NotASponsor,
            SponsorRefusal::NotANewcomer(a),
            SponsorRefusal::Banned(a),
        ] {
            let text = why.to_string();
            assert!(text.ends_with('.') && !text.contains('\u{2014}'), "{text}");
        }
    }

    #[test]
    fn two_entries_for_one_id_are_not_a_single_key() {
        let mut f = fixture();
        let owner_vk = f.owner.verifying_key();
        let dup = f.state.provisional.entries[0].clone();
        assert_eq!(dup.member_id(), id(&f.a));
        f.state.provisional.entries.push(dup);
        assert_eq!(
            sponsor_preflight(&f.state, &owner_vk, &owner_vk, id(&f.a), None),
            Err(SponsorRefusal::NoSingleKey(id(&f.a)))
        );
        assert!(!sponsorable_newcomers(&f.state, &owner_vk)
            .iter()
            .any(|n| n.id == id(&f.a)));
    }

    #[test]
    fn a_named_key_must_be_the_entrys_key() {
        let f = fixture();
        let owner_vk = f.owner.verifying_key();
        assert_eq!(
            sponsor_preflight(
                &f.state,
                &owner_vk,
                &owner_vk,
                id(&f.a),
                Some(&f.b.verifying_key())
            ),
            Err(SponsorRefusal::KeyMismatch(id(&f.a)))
        );
    }

    #[test]
    fn refuses_at_ninety_percent_of_max_members() {
        let mut f = fixture();
        let owner_vk = f.owner.verifying_key();
        // 1 member held. 1 of 2 is below 90%.
        set_max(&mut f, 2);
        assert!(sponsor_preflight(&f.state, &owner_vk, &owner_vk, id(&f.a), None).is_ok());
        assert!(room_nearly_full(&f.state).is_none());
        // 1 of 1 is full.
        set_max(&mut f, 1);
        assert_eq!(
            sponsor_preflight(&f.state, &owner_vk, &owner_vk, id(&f.a), None),
            Err(SponsorRefusal::RoomNearlyFull { held: 1, max: 1 })
        );
        assert_eq!(
            sponsor_offer(&f.state, &owner_vk, Some(&owner_vk)),
            SponsorOffer::RoomNearlyFull { held: 1, max: 1 }
        );
        // The boundary: 9 of 10 refuses (exactly 90%), 9 of 11 does not.
        for n in 0..8u8 {
            f.state.members.members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: id(&f.owner),
                    invited_by: id(&f.owner),
                    member_vk: key(100 + n).verifying_key(),
                },
                &f.owner,
            ));
        }
        assert_eq!(f.state.members.members.len(), 9);
        set_max(&mut f, 10);
        assert_eq!(
            sponsor_preflight(&f.state, &owner_vk, &owner_vk, id(&f.a), None),
            Err(SponsorRefusal::RoomNearlyFull { held: 9, max: 10 })
        );
        set_max(&mut f, 11);
        assert!(sponsor_preflight(&f.state, &owner_vk, &owner_vk, id(&f.a), None).is_ok());
        assert!(matches!(
            sponsor_offer(&f.state, &owner_vk, Some(&owner_vk)),
            SponsorOffer::Sponsor(_)
        ));
    }

    #[test]
    fn the_delta_is_one_member_record_signed_by_the_sponsor() {
        let f = fixture();
        let owner_vk = f.owner.verifying_key();
        let delta = sponsor_delta(&owner_vk, &f.member, f.a.verifying_key());
        let added = &delta.members.as_ref().expect("members delta").added();
        assert_eq!(added.len(), 1);
        let record = &added[0];
        assert_eq!(record.member.member_vk, f.a.verifying_key());
        assert_eq!(record.member.invited_by, id(&f.member));
        assert_eq!(record.member.owner_member_id, id(&f.owner));
        assert!(record.verify_signature(&f.member.verifying_key()).is_ok());
        // Nothing else rides along.
        let only_members = ChatRoomStateV1Delta {
            members: delta.members.clone(),
            ..Default::default()
        };
        assert_eq!(delta, only_members);
    }

    fn apply(state: &mut ChatRoomStateV1, owner_vk: &VerifyingKey, delta: ChatRoomStateV1Delta) {
        let parent = state.clone();
        state
            .apply_delta(
                &parent,
                &ChatRoomParametersV1 { owner: *owner_vk },
                &Some(delta),
            )
            .expect("the sponsorship applies");
    }

    #[test]
    fn a_sponsored_newcomer_becomes_a_member_and_leaves_the_newcomer_list() {
        let f = fixture();
        let owner_vk = f.owner.verifying_key();
        let mut state = f.state.clone();
        let vk = sponsor_preflight(&state, &owner_vk, &f.member.verifying_key(), id(&f.a), None)
            .unwrap();
        apply(
            &mut state,
            &owner_vk,
            sponsor_delta(&owner_vk, &f.member, vk),
        );
        assert!(state.members.members_by_member_id().contains_key(&id(&f.a)));
        assert!(!sponsorable_newcomers(&state, &owner_vk)
            .iter()
            .any(|n| n.id == id(&f.a)));
        // A second sponsorship is refused before it is signed.
        assert_eq!(
            sponsor_preflight(&state, &owner_vk, &owner_vk, id(&f.a), None),
            Err(SponsorRefusal::NotANewcomer(id(&f.a)))
        );
    }

    fn records_for(state: &ChatRoomStateV1, target: MemberId) -> Vec<&AuthorizedMember> {
        state
            .members
            .members
            .iter()
            .filter(|m| m.member.id() == target)
            .collect()
    }

    /// Two members sponsor the same newcomer at once. Every order of applying
    /// the two deltas, and both in one delta, ends with exactly one member
    /// record for the newcomer's key, no error, and no newcomer entry left
    /// offered.
    ///
    /// The record kept is the first one a peer took: the members summary
    /// carries ids only, so two peers that took different records keep their
    /// own (`merge-laws.md`, "A `MemberId` is a non-cryptographic hash"). Both
    /// name the same key, so the newcomer is a full member on both; only the
    /// recorded inviter differs. Within one delta the lower record digest wins,
    /// whatever the order.
    #[test]
    fn two_concurrent_sponsorships_converge_to_one_membership() {
        let f = fixture();
        let owner_vk = f.owner.verifying_key();
        let vk = f.a.verifying_key();
        let by_owner = sponsor_delta(&owner_vk, &f.owner, vk);
        let by_member = sponsor_delta(&owner_vk, &f.member, vk);

        let mut first_owner = f.state.clone();
        apply(&mut first_owner, &owner_vk, by_owner.clone());
        apply(&mut first_owner, &owner_vk, by_member.clone());
        let mut first_member = f.state.clone();
        apply(&mut first_member, &owner_vk, by_member.clone());
        apply(&mut first_member, &owner_vk, by_owner.clone());

        for state in [&first_owner, &first_member] {
            let records = records_for(state, id(&f.a));
            assert_eq!(records.len(), 1, "one membership record");
            assert_eq!(records[0].member.member_vk, vk);
            assert_eq!(state.members.members.len(), 2);
            assert!(!sponsorable_newcomers(state, &owner_vk)
                .iter()
                .any(|n| n.id == id(&f.a)));
            // The merged state is valid.
            state
                .verify(state, &ChatRoomParametersV1 { owner: owner_vk })
                .expect("valid");
        }
        // Idempotent: re-applying either changes nothing.
        let mut again = first_owner.clone();
        apply(&mut again, &owner_vk, by_member.clone());
        apply(&mut again, &owner_vk, by_owner.clone());
        assert_eq!(again, first_owner);

        // Both in one delta, in either order: the same record.
        let both = |x: &ChatRoomStateV1Delta, y: &ChatRoomStateV1Delta| {
            let mut added = x.members.clone().unwrap().added().to_vec();
            added.extend(y.members.clone().unwrap().added().iter().cloned());
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(added)),
                ..Default::default()
            }
        };
        let mut xy = f.state.clone();
        apply(&mut xy, &owner_vk, both(&by_owner, &by_member));
        let mut yx = f.state.clone();
        apply(&mut yx, &owner_vk, both(&by_member, &by_owner));
        assert_eq!(xy.members, yx.members);
        assert_eq!(records_for(&xy, id(&f.a)).len(), 1);
    }

    /// The full-state merge of two peers that each took a different sponsorship.
    #[test]
    fn merging_two_peers_that_took_different_sponsorships_keeps_one_record_each() {
        let f = fixture();
        let owner_vk = f.owner.verifying_key();
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let vk = f.a.verifying_key();
        let mut peer_x = f.state.clone();
        apply(
            &mut peer_x,
            &owner_vk,
            sponsor_delta(&owner_vk, &f.owner, vk),
        );
        let mut peer_y = f.state.clone();
        apply(
            &mut peer_y,
            &owner_vk,
            sponsor_delta(&owner_vk, &f.member, vk),
        );

        let mut xy = peer_x.clone();
        xy.merge(&xy.clone(), &params, &peer_y).expect("merge");
        let mut yx = peer_y.clone();
        yx.merge(&yx.clone(), &params, &peer_x).expect("merge");
        for state in [&xy, &yx] {
            let records = records_for(state, id(&f.a));
            assert_eq!(records.len(), 1, "no duplicate member");
            assert_eq!(records[0].member.member_vk, vk);
            state.verify(state, &params).expect("valid");
        }
    }
}
