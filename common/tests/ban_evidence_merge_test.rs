//! Two peers that hold different invite records for members who left keep the
//! same ban evidence, and so the same bans, whichever merges first.

use ed25519_dalek::SigningKey;
use freenet_scaffold::ComposableState;
use rand::{rngs::StdRng, Rng, SeedableRng};
use river_core::room_state::ban::{AuthorizedUserBan, BansV1, UserBan};
use river_core::room_state::ban_evidence::evidence_digest;
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};
use std::time::SystemTime;

fn sk(rng: &mut StdRng) -> SigningKey {
    SigningKey::from_bytes(&rng.gen())
}

fn id(s: &SigningKey) -> MemberId {
    s.verifying_key().into()
}

/// A room whose `keys` have all left; each issued one ban on an absent id.
struct Left {
    params: ChatRoomParametersV1,
    owner: SigningKey,
    keys: Vec<SigningKey>,
    bans: Vec<AuthorizedUserBan>,
}

impl Left {
    fn new(rng: &mut StdRng, n: usize) -> Self {
        let owner = sk(rng);
        let keys: Vec<SigningKey> = (0..n).map(|_| sk(rng)).collect();
        let bans = keys
            .iter()
            .map(|k| {
                AuthorizedUserBan::new(
                    UserBan {
                        owner_member_id: id(&owner),
                        banned_at: SystemTime::UNIX_EPOCH.into(),
                        banned_user: id(&sk(rng)),
                    },
                    id(k),
                    k,
                )
            })
            .collect();
        Left {
            params: ChatRoomParametersV1 {
                owner: owner.verifying_key(),
            },
            owner,
            keys,
            bans,
        }
    }

    /// Member `who`'s record signed by member `by`, or by the owner.
    fn record(&self, who: usize, by: Option<usize>) -> AuthorizedMember {
        let by = by.map_or(&self.owner, |i| &self.keys[i]);
        AuthorizedMember::new(
            Member {
                owner_member_id: id(&self.owner),
                invited_by: id(by),
                member_vk: self.keys[who].verifying_key(),
            },
            by,
        )
    }

    /// The state of a peer that holds `invites` (member, inviter) as
    /// evidence, as cleanup leaves it.
    fn peer(&self, invites: &[(usize, Option<usize>)]) -> ChatRoomStateV1 {
        let mut s = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: id(&self.owner),
                    max_members: 10,
                    max_user_bans: 50,
                    ..Default::default()
                },
                &self.owner,
            ),
            bans: BansV1(self.bans.clone()),
            ..Default::default()
        };
        s.ban_evidence.members = invites.iter().map(|(w, by)| self.record(*w, *by)).collect();
        let s = s.normalized(&self.params).unwrap();
        s.verify(&s, &self.params).unwrap();
        s
    }

    /// `a` after merging `b`, checked to be valid and to have lost no ban
    /// that either held.
    fn merge(&self, a: &ChatRoomStateV1, b: &ChatRoomStateV1, what: &str) -> ChatRoomStateV1 {
        let mut m = a.clone();
        m.merge_from(&self.params, b).unwrap();
        m.verify(&m, &self.params).unwrap();
        for ban in a.bans.0.iter().chain(&b.bans.0) {
            assert!(m.bans.0.contains(ban), "{what}: a ban was lost");
        }
        m
    }
}

/// A member this peer knows four invites deep arrives with a record from the
/// owner, and with a member they invited, who is too deep below the old one.
#[test]
fn a_shallower_record_brings_the_members_below_it() {
    // The deep record has the lower digest, so a rule that goes by digest
    // alone keeps it and fails here.
    let room = (0..)
        .map(|seed| Left::new(&mut StdRng::seed_from_u64(seed), 5))
        .find(|r| evidence_digest(&r.record(3, Some(2))) < evidence_digest(&r.record(3, None)))
        .unwrap();
    let deep = room.peer(&[(0, None), (1, Some(0)), (2, Some(1)), (3, Some(2))]);
    let shallow = room.peer(&[(3, None), (4, Some(3))]);
    let one = room.merge(&deep, &shallow, "deep first");
    let two = room.merge(&shallow, &deep, "shallow first");
    assert_eq!(one, two);
    assert_eq!(one.bans.0.len(), 5);
    assert!(one.ban_evidence.members.contains(&room.record(3, None)));
}

/// Two members each invited under the other on different peers.
#[test]
fn crossed_invitations_converge() {
    let room = Left::new(&mut StdRng::seed_from_u64(2), 2);
    let a = room.peer(&[(0, None), (1, Some(0))]);
    let b = room.peer(&[(1, None), (0, Some(1))]);
    let m = room.merge(&a, &b, "a first");
    assert_eq!(m, room.merge(&b, &a, "b first"));
    for who in 0..2 {
        assert!(m.ban_evidence.members.contains(&room.record(who, None)));
    }
}

/// Peers holding random records for the same members, up to two records for
/// each and mutual invitations among them: both directions of an exchange
/// agree, no ban is lost, and three peers agree after they have heard from
/// each other. `EVIDENCE_SEEDS` runs more.
#[test]
fn peers_with_rival_records_converge_and_lose_no_ban() {
    let seeds: u64 = std::env::var("EVIDENCE_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(400);
    let mut rivals = 0;
    for seed in 0..seeds {
        let rng = &mut StdRng::seed_from_u64(seed);
        let n = rng.gen_range(3..8);
        let room = Left::new(rng, n);
        let invites: Vec<[Option<usize>; 2]> = (0..n)
            .map(|who| {
                [(); 2].map(|_| {
                    let by = rng.gen_range(0..n);
                    (by != who && rng.gen_bool(0.75)).then_some(by)
                })
            })
            .collect();
        let mut peer = || {
            let held: Vec<(usize, Option<usize>)> = (0..n)
                .filter(|_| rng.gen_bool(0.8))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|who| (who, invites[who][rng.gen_range(0..2)]))
                .collect();
            room.peer(&held)
        };
        let (a, b, c) = (peer(), peer(), peer());
        let what = format!("seed {seed}");
        let ab = room.merge(&a, &b, &what);
        assert_eq!(ab, room.merge(&b, &a, &what), "{what}");
        rivals += usize::from(a.ban_evidence.members.iter().any(|x| {
            b.ban_evidence
                .members
                .iter()
                .any(|y| x.member.id() == y.member.id() && x != y)
        }));
        let cb = room.merge(&c, &b, &what);
        let (x, y) = (room.merge(&ab, &c, &what), room.merge(&cb, &a, &what));
        assert_eq!(
            room.merge(&x, &y, &what),
            room.merge(&y, &x, &what),
            "{what}: three peers"
        );
    }
    assert!(rivals as u64 > seeds / 4, "premise: {rivals} rival pairs");
}
