//! Review tests for post-quantum room secrets and DMs (freenet/river#43):
//! keys that have the right shape but fail validation, the structural drops
//! `normalize_pq` makes on apply, `kem_key_upgrade`, the context a key wrap is
//! bound to, rotation by an owner who has not published a key, and the DM
//! refusal for a recipient without one.
//!
//! Every room-level case goes through `ChatRoomStateV1::apply_delta` or
//! `post_apply_cleanup` with owner-signed records, never through internals.
#![cfg(feature = "pq-kem-randomized")]

use ed25519_dalek::SigningKey;
use freenet_scaffold::ComposableState;
use river_core::pq_kem::{member_kem_public, parse_member_kem_public, CryptoError};
use river_core::pq_secrets::{
    build_member_key_wrap, held_secrets, open_member_key_wrap, open_secret_v2, owner_distribution,
    owner_holds_key, seal_secret_v2, secrets_for_member,
};
use river_core::pq_wire::kem_public_key_digest;
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::direct_messages::{
    compose_direct_message, open_direct_message, NO_PQ_KEY_REFUSAL,
};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersV1};
use river_core::room_state::member_info::{
    AuthorizedMemberInfo, MemberInfo, MemberInfoV1, PLACEHOLDER_NICKNAME,
};
use river_core::room_state::privacy::{PrivacyMode, RoomCipherSpec};
use river_core::room_state::secret::{
    AuthorizedEncryptedSecretForMember, AuthorizedEncryptedSecretForMemberV2,
    AuthorizedMemberKeyWrap, AuthorizedSecretVersionRecord, EncryptedSecretForMemberV1,
    MemberKeyWrapV1, RoomSecretsV1, SecretVersionRecordV1, SecretsDelta,
};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, SystemTime};

const SECRET: [u8; 32] = [0x5a; 32];
const NEXT: [u8; 32] = [0x6b; 32];

fn sk(b: u8) -> SigningKey {
    SigningKey::from_bytes(&[b; 32])
}
fn id(s: &SigningKey) -> MemberId {
    s.verifying_key().into()
}
fn kem(s: &SigningKey) -> Vec<u8> {
    member_kem_public(s).to_bytes()
}

fn info(s: &SigningKey, version: u32, key: Option<Vec<u8>>) -> AuthorizedMemberInfo {
    let mut i = MemberInfo::new_public(id(s), version, "n".to_string());
    i.kem_public_key = key;
    AuthorizedMemberInfo::new_with_member_key(i, s)
}

fn version_record(o: &SigningKey, version: u32) -> AuthorizedSecretVersionRecord {
    AuthorizedSecretVersionRecord::new(
        SecretVersionRecordV1 {
            version,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: (SystemTime::UNIX_EPOCH
                + Duration::from_secs(1_700_000_000 + version as u64))
            .into(),
        },
        o,
    )
}

fn member(o: &SigningKey, m: &SigningKey) -> AuthorizedMember {
    AuthorizedMember::new(
        Member {
            owner_member_id: id(o),
            invited_by: id(o),
            member_vk: m.verifying_key(),
        },
        o,
    )
}

struct Room {
    o: SigningKey,
    x: SigningKey,
    p: ChatRoomParametersV1,
}

impl Room {
    fn new() -> Self {
        let o = sk(1);
        Room {
            p: ChatRoomParametersV1 {
                owner: o.verifying_key(),
            },
            o,
            x: sk(2),
        }
    }

    /// A private room: owner O and member X, one secret version (0), the
    /// given `member_info` records, and v1 blobs at version 0 for both. The
    /// v1 blob at the current version keeps X from the inactivity prune, so
    /// whatever removes X's post-quantum records below is the rule under
    /// test, never X leaving.
    fn state(&self, owner_key: Option<Vec<u8>>, x_key: Option<Vec<u8>>) -> ChatRoomStateV1 {
        let s = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: id(&self.o),
                    configuration_version: 1,
                    privacy_mode: PrivacyMode::Private,
                    ..Default::default()
                },
                &self.o,
            ),
            members: MembersV1 {
                members: vec![member(&self.o, &self.x)],
            },
            member_info: MemberInfoV1 {
                member_info: vec![info(&self.o, 1, owner_key), info(&self.x, 1, x_key)],
            },
            secrets: RoomSecretsV1 {
                current_version: 0,
                versions: vec![version_record(&self.o, 0)],
                encrypted_secrets: vec![self.v1_blob(&self.o), self.v1_blob(&self.x)],
                ..Default::default()
            },
            ..Default::default()
        };
        let s = s.normalized(&self.p).unwrap();
        assert!(self.x_is_member(&s), "premise: X is a member");
        s
    }

    fn keyed(&self) -> ChatRoomStateV1 {
        self.state(Some(kem(&self.o)), Some(kem(&self.x)))
    }

    fn v1_blob(&self, m: &SigningKey) -> AuthorizedEncryptedSecretForMember {
        let (ciphertext, nonce, eph) =
            river_core::ecies::encrypt_secret_for_member(&SECRET, &m.verifying_key());
        AuthorizedEncryptedSecretForMember::new(
            EncryptedSecretForMemberV1 {
                member_id: id(m),
                secret_version: 0,
                ciphertext,
                nonce,
                sender_ephemeral_public_key: eph.to_bytes(),
                provider: id(&self.o),
            },
            &self.o,
        )
    }

    fn x_is_member(&self, s: &ChatRoomStateV1) -> bool {
        s.members
            .members
            .iter()
            .any(|m| m.member.id() == id(&self.x))
    }

    /// X's genuine wrap, and the shared key it carries.
    fn x_wrap(&self) -> (AuthorizedMemberKeyWrap, river_core::pq_kem::SharedKey) {
        build_member_key_wrap(&self.o, id(&self.x), &kem(&self.x)).unwrap()
    }

    fn apply(&self, s: &ChatRoomStateV1, delta: ChatRoomStateV1Delta) -> ChatRoomStateV1 {
        let mut out = s.clone();
        out.apply_delta(s, &self.p, &Some(delta))
            .expect("an owner-signed record never fails an apply");
        out.verify(&out, &self.p)
            .expect("verify accepts the result");
        let mut again = out.clone();
        again.merge_from(&self.p, &out).unwrap();
        assert_eq!(again, out, "the result is a fixpoint of merge(S, S)");
        out
    }
}

fn secrets_delta(
    wraps: Vec<AuthorizedMemberKeyWrap>,
    blobs: Vec<AuthorizedEncryptedSecretForMemberV2>,
) -> ChatRoomStateV1Delta {
    ChatRoomStateV1Delta {
        secrets: Some(SecretsDelta {
            current_version: None,
            new_versions: vec![],
            new_encrypted_secrets: vec![],
            new_member_key_wraps: wraps,
            new_encrypted_secrets_v2: blobs,
        }),
        ..Default::default()
    }
}

fn wraps_of(s: &ChatRoomStateV1, m: MemberId) -> Vec<&AuthorizedMemberKeyWrap> {
    s.secrets
        .member_key_wraps
        .iter()
        .filter(|w| w.wrap.member_id == m)
        .collect()
}

fn blobs_of(s: &ChatRoomStateV1, m: MemberId) -> Vec<&AuthorizedEncryptedSecretForMemberV2> {
    s.secrets
        .encrypted_secrets_v2
        .iter()
        .filter(|b| b.secret.member_id == m)
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Keys of the right shape that fail validation
// ---------------------------------------------------------------------------

/// A real key whose X25519 half is replaced by the all-zero point, which is
/// of small order.
fn low_order_key(s: &SigningKey) -> Vec<u8> {
    let mut k = kem(s);
    k[6..38].fill(0);
    k
}

/// A real key whose first ML-KEM coefficient is 0xfff (>= q = 3329): the
/// 12-bit little-endian packing puts it in byte 0 and the low nibble of byte
/// 1 of the encapsulation key, which starts after the 6-byte tag and the
/// 32-byte X25519 key.
fn non_canonical_key(s: &SigningKey) -> Vec<u8> {
    let mut k = kem(s);
    k[38] = 0xff;
    k[39] |= 0x0f;
    k
}

#[test]
fn shaped_but_invalid_kem_keys_are_refused_everywhere() {
    let (o, a, y, z) = (sk(1), sk(2), sk(3), sk(4));
    let low = low_order_key(&y);
    let high = non_canonical_key(&z);
    for k in [&low, &high] {
        assert!(
            river_core::pq_wire::is_kem_public_key_shape(k),
            "premise: the contract's shape check accepts the key"
        );
    }
    // Each key fails the check it is meant to exercise, not some other.
    assert!(matches!(
        parse_member_kem_public(&low),
        Err(CryptoError::NonContributoryX25519)
    ));
    assert!(matches!(
        parse_member_kem_public(&high),
        Err(CryptoError::InvalidKey(_))
    ));

    for k in [&low, &high] {
        assert!(build_member_key_wrap(&o, id(&y), k).is_err());
        assert!(
            river_core::pq_dm::seal_dm_v2(&a.verifying_key(), &y.verifying_key(), k, b"x").is_err()
        );
        assert!(compose_direct_message(
            &a,
            &y.verifying_key(),
            Some(k),
            &o.verifying_key(),
            1_700_000_000,
            1_700_000_000,
            b"x",
        )
        .is_err());
    }

    // A room where Y and Z publish them: the owner's distribution seals to O
    // and X only, and lists Y and Z as invalid.
    let r = Room::new();
    let mut s = r.keyed();
    s.members.members.push(member(&o, &y));
    s.members.members.push(member(&o, &z));
    s.member_info.member_info.push(info(&y, 1, Some(low)));
    s.member_info.member_info.push(info(&z, 1, Some(high)));
    for new_version in [Some((1, &NEXT)), None] {
        let d = owner_distribution(&o, &s, new_version, &BTreeSet::new());
        let bad = [id(&y), id(&z)];
        assert!(d.wraps.iter().all(|w| !bad.contains(&w.wrap.member_id)));
        assert!(d.blobs.iter().all(|b| !bad.contains(&b.secret.member_id)));
        assert_eq!(
            d.invalid_key.iter().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from(bad),
            "{new_version:?}"
        );
        assert!(
            d.wraps.iter().any(|w| w.wrap.member_id == id(&r.x)),
            "a valid member alongside them is still served"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. normalize_pq structural drops, through apply
// ---------------------------------------------------------------------------

#[test]
fn a_wrap_for_another_key_than_the_members_is_dropped_on_apply() {
    let r = Room::new();
    let s = r.keyed();
    // Owner-signed, X's member id, but made for some other valid key.
    let (stray, _) = build_member_key_wrap(&r.o, id(&r.x), &kem(&sk(9))).unwrap();
    assert_ne!(
        stray.wrap.recipient_key_digest,
        kem_public_key_digest(&kem(&r.x))
    );
    let out = r.apply(&s, secrets_delta(vec![stray], vec![]));
    assert!(r.x_is_member(&out), "premise: X is still a member");
    assert!(wraps_of(&out, id(&r.x)).is_empty());

    // The control: X's genuine wrap is kept by the same apply.
    let (genuine, _) = r.x_wrap();
    let out = r.apply(&s, secrets_delta(vec![genuine.clone()], vec![]));
    assert_eq!(wraps_of(&out, id(&r.x)), vec![&genuine]);
}

#[test]
fn of_two_wraps_for_one_member_the_greater_signature_digest_wins_in_any_order() {
    let r = Room::new();
    let s = r.keyed();
    let (w1, _) = r.x_wrap();
    // A second owner-signed wrap for X's current key, with other (still
    // well-shaped) ciphertext bytes.
    let (other, _) = build_member_key_wrap(&r.o, id(&r.x), &kem(&sk(9))).unwrap();
    let w2 = AuthorizedMemberKeyWrap::new(
        MemberKeyWrapV1 {
            kem_ciphertext: other.wrap.kem_ciphertext.clone(),
            ..w1.wrap.clone()
        },
        &r.o,
    );
    assert_ne!(w1.digest(), w2.digest());
    let winner = if w1.digest() > w2.digest() { &w1 } else { &w2 };

    let mut results = vec![
        r.apply(&s, secrets_delta(vec![w1.clone(), w2.clone()], vec![])),
        r.apply(&s, secrets_delta(vec![w2.clone(), w1.clone()], vec![])),
    ];
    for (first, second) in [(&w1, &w2), (&w2, &w1)] {
        let held = r.apply(&s, secrets_delta(vec![first.clone()], vec![]));
        results.push(r.apply(&held, secrets_delta(vec![second.clone()], vec![])));
    }
    // A state holding both (verify accepts it), normalized by cleanup.
    for order in [[&w1, &w2], [&w2, &w1]] {
        let mut both = s.clone();
        both.secrets.member_key_wraps = order.iter().map(|w| (*w).clone()).collect();
        both.verify(&both, &r.p).unwrap();
        results.push(both.normalized(&r.p).unwrap());
    }
    for (i, out) in results.iter().enumerate() {
        assert_eq!(wraps_of(out, id(&r.x)), vec![winner], "case {i}");
    }
}

/// X holds its wrap but no v2 blob yet (its v1 blob keeps it in the room).
fn x_wrap_only(r: &Room) -> (ChatRoomStateV1, river_core::pq_kem::SharedKey) {
    let (wrap, shared) = r.x_wrap();
    let s = r.apply(&r.keyed(), secrets_delta(vec![wrap], vec![]));
    assert_eq!(wraps_of(&s, id(&r.x)).len(), 1, "premise: X holds its wrap");
    (s, shared)
}

#[test]
fn a_v2_blob_at_a_version_without_a_record_is_dropped() {
    let r = Room::new();
    let (s, shared) = x_wrap_only(&r);
    let digest = kem_public_key_digest(&kem(&r.x));
    let at = |v| seal_secret_v2(&r.o, &shared, id(&r.x), digest, v, &SECRET);
    let out = r.apply(&s, secrets_delta(vec![], vec![at(7)]));
    assert!(blobs_of(&out, id(&r.x)).is_empty());
    // The control: the same blob at the recorded version is kept.
    let out = r.apply(&s, secrets_delta(vec![], vec![at(0)]));
    assert_eq!(blobs_of(&out, id(&r.x)).len(), 1);
}

#[test]
fn a_v2_blob_with_the_wrong_ciphertext_length_is_dropped() {
    let r = Room::new();
    let (s, shared) = x_wrap_only(&r);
    let digest = kem_public_key_digest(&kem(&r.x));
    let good = seal_secret_v2(&r.o, &shared, id(&r.x), digest, 0, &SECRET);
    for len in [
        good.secret.ciphertext.len() - 1,
        good.secret.ciphertext.len() + 1,
    ] {
        let mut secret = good.secret.clone();
        secret.ciphertext.resize(len, 0);
        let bad = AuthorizedEncryptedSecretForMemberV2::new(secret, &r.o);
        let out = r.apply(&s, secrets_delta(vec![], vec![bad]));
        assert!(blobs_of(&out, id(&r.x)).is_empty(), "length {len}");
    }
}

#[test]
fn a_v1_blob_is_dropped_on_apply_once_a_v2_blob_covers_it() {
    let r = Room::new();
    let s = r.keyed();
    assert_eq!(
        s.secrets.encrypted_secrets.len(),
        2,
        "premise: two v1 blobs"
    );
    let (wrap, shared) = r.x_wrap();
    let digest = wrap.wrap.recipient_key_digest;
    let blob = seal_secret_v2(&r.o, &shared, id(&r.x), digest, 0, &SECRET);
    let out = r.apply(&s, secrets_delta(vec![wrap], vec![blob]));
    let v1: Vec<_> = out
        .secrets
        .encrypted_secrets
        .iter()
        .map(|b| b.secret.member_id)
        .collect();
    assert_eq!(v1, vec![id(&r.o)], "X's v1 blob goes, the owner's stays");
    assert_eq!(
        secrets_for_member(&r.x, &r.o.verifying_key(), &out.secrets).get(&0),
        Some(&SECRET)
    );
}

// ---------------------------------------------------------------------------
// 3. kem_key_upgrade
// ---------------------------------------------------------------------------

#[test]
fn kem_key_upgrade_republishes_the_record_with_the_key() {
    let (o, x, d) = (sk(1), sk(2), sk(3));
    let wanted = river_core::pq_kem::published_kem_public_key(&x);
    assert!(wanted.is_some());

    // Absent: nothing to upgrade.
    let only_owner = MemberInfoV1 {
        member_info: vec![info(&o, 1, None)],
    };
    assert!(only_owner.kem_key_upgrade(&x).is_none());

    // Already right.
    let right = MemberInfoV1 {
        member_info: vec![info(&x, 4, wanted.clone())],
    };
    assert!(right.kem_key_upgrade(&x).is_none());

    // Missing, or a stale key: version + 1, everything else kept.
    let sealed_nick = MemberInfo::new_private(id(&x), 5, vec![9; 20], [3; 12], 0, 4);
    let public_nick = MemberInfo::new_public(id(&x), 5, "nick".to_string());
    for (mut base, key) in [
        (sealed_nick.clone(), None),
        (public_nick.clone(), None),
        (public_nick, Some(kem(&sk(9)))),
    ] {
        base.deputies = vec![id(&d)];
        base.kem_public_key = key;
        let held = MemberInfoV1 {
            member_info: vec![AuthorizedMemberInfo::new_with_member_key(base.clone(), &x)],
        };
        let up = held.kem_key_upgrade(&x).expect("an upgrade");
        assert_eq!(up.member_info.version, 6);
        assert_eq!(up.member_info.member_id, id(&x));
        assert_eq!(up.member_info.preferred_nickname, base.preferred_nickname);
        assert_eq!(up.member_info.deputies, vec![id(&d)]);
        assert_eq!(up.member_info.kem_public_key, wanted);
        up.verify_signature_with_key(&x.verifying_key())
            .expect("self-signed by the member");
    }

    // At u32::MAX there is no next version.
    let mut maxed = MemberInfo::new_public(id(&x), u32::MAX, "n".to_string());
    maxed.kem_public_key = None;
    let at_max = MemberInfoV1 {
        member_info: vec![AuthorizedMemberInfo::new_with_member_key(maxed, &x)],
    };
    assert!(at_max.kem_key_upgrade(&x).is_none());

    // Applied to a room, the upgrade is the canonical record and there is
    // nothing left to upgrade.
    let r = Room::new();
    let s = r.state(Some(kem(&r.o)), None);
    let up = s.member_info.kem_key_upgrade(&r.x).expect("an upgrade");
    let out = r.apply(
        &s,
        ChatRoomStateV1Delta {
            member_info: Some(vec![up]),
            ..Default::default()
        },
    );
    assert_eq!(
        out.member_info.kem_public_key_of(id(&r.x)),
        wanted.as_deref()
    );
    assert!(out.member_info.kem_key_upgrade(&r.x).is_none());
}

// ---------------------------------------------------------------------------
// 4. What a wrap is bound to
// ---------------------------------------------------------------------------

#[test]
fn a_wrap_opens_only_for_its_member_id_and_room() {
    let (o, a, b, other_owner) = (sk(1), sk(2), sk(3), sk(7));
    let o_vk = o.verifying_key();
    let (wrap, shared) = build_member_key_wrap(&o, id(&a), &kem(&a)).unwrap();
    let blob = seal_secret_v2(
        &o,
        &shared,
        id(&a),
        wrap.wrap.recipient_key_digest,
        0,
        &SECRET,
    );
    let opened = open_member_key_wrap(&a, &o_vk, &wrap.wrap).unwrap();
    assert_eq!(*opened, *shared);
    assert_eq!(
        open_secret_v2(&opened, &o_vk, &blob.secret).unwrap(),
        SECRET
    );

    // The same bytes presented as B's wrap.
    let as_b = MemberKeyWrapV1 {
        member_id: id(&b),
        ..wrap.wrap.clone()
    };
    if let Ok(k) = open_member_key_wrap(&b, &o_vk, &as_b) {
        assert_ne!(*k, *shared, "B must not recover A's key");
    }
    // A, reading the wrap under B's id: decapsulation succeeds (rejection
    // is implicit) but the member id is in the KEM context, so the key is
    // another one and A's blob does not open with it.
    let k = open_member_key_wrap(&a, &o_vk, &as_b).unwrap();
    assert_ne!(*k, *shared);
    assert!(open_secret_v2(&k, &o_vk, &blob.secret).is_err());

    // Moved to another room (another owner).
    let other_vk = other_owner.verifying_key();
    let k = open_member_key_wrap(&a, &other_vk, &wrap.wrap).unwrap();
    assert_ne!(*k, *shared);
    assert!(open_secret_v2(&k, &other_vk, &blob.secret).is_err());
    assert!(open_secret_v2(&k, &o_vk, &blob.secret).is_err());
}

// ---------------------------------------------------------------------------
// 5. Rotation by an owner whose record lacks the key
// ---------------------------------------------------------------------------

#[test]
fn an_owner_without_a_key_seals_nothing_until_its_record_carries_it() {
    let r = Room::new();
    // Owner record present but without the key.
    let keyless = r.state(None, Some(kem(&r.x)));
    assert!(
        keyless.member_info.kem_public_key_of(id(&r.o)).is_none(),
        "premise: the owner's record has no key"
    );
    // No owner record at all.
    let mut absent = r.keyed();
    absent
        .member_info
        .member_info
        .retain(|i| i.member_info.member_id != id(&r.o));
    assert!(absent.member_info.canonical(id(&r.o)).is_none());

    for (name, s) in [("keyless", &keyless), ("no record", &absent)] {
        for new_version in [Some((1, &NEXT)), None] {
            let d = owner_distribution(&r.o, s, new_version, &BTreeSet::new());
            assert!(d.owner_key_pending, "{name}: pending");
            assert!(d.wraps.is_empty() && d.blobs.is_empty(), "{name}: empty");
            assert!(d.is_empty(), "{name}: is_empty");
            assert!(d.missing_key.is_empty() && d.invalid_key.is_empty());
        }
    }

    // Once the owner's record carries the key the same rotation seals to it,
    // and the owner reads the version it rotated to without any member_info
    // in the delta.
    let s = r.keyed();
    let d = owner_distribution(&r.o, &s, Some((1, &NEXT)), &BTreeSet::new());
    assert!(!d.owner_key_pending);
    assert!(!d.is_empty());
    assert!(d.wraps.iter().any(|w| w.wrap.member_id == id(&r.o)));
    let delta = ChatRoomStateV1Delta {
        secrets: Some(SecretsDelta {
            current_version: Some(1),
            new_versions: vec![version_record(&r.o, 1)],
            new_encrypted_secrets: vec![],
            new_member_key_wraps: d.wraps.clone(),
            new_encrypted_secrets_v2: d.blobs.clone(),
        }),
        ..Default::default()
    };
    let o_vk = r.o.verifying_key();
    let both = BTreeMap::from([(0, SECRET), (1, NEXT)]);
    let with = r.apply(&s, delta);
    assert_eq!(secrets_for_member(&r.o, &o_vk, &with.secrets), both);
    assert_eq!(secrets_for_member(&r.x, &o_vk, &with.secrets), both);
    assert!(owner_distribution(&r.o, &with, None, &BTreeSet::new()).is_empty());
}

/// The owner's own wrap and v2 blob are sealed to the key in the owner's canonical
/// record like any member's. While that record carries no key (a keyless record,
/// or none at all) a delta carrying them is dropped by `normalize_pq`, so a
/// delegate or another device that sealed them earlier cannot leave records the
/// room cannot tie to a published key. Once the record carries the key they are kept.
#[test]
fn the_owners_own_wrap_and_blob_are_dropped_while_its_record_is_keyless() {
    let r = Room::new();
    let owner_key = kem(&r.o);
    let digest = kem_public_key_digest(&owner_key);
    let (wrap, shared) = build_member_key_wrap(&r.o, id(&r.o), &owner_key).unwrap();
    let blob = seal_secret_v2(&r.o, &shared, id(&r.o), digest, 0, &SECRET);
    let delta = || secrets_delta(vec![wrap.clone()], vec![blob.clone()]);

    // Owner record present but keyless.
    let keyless = r.state(None, Some(kem(&r.x)));
    assert!(keyless.member_info.kem_public_key_of(id(&r.o)).is_none());
    // No owner record at all.
    let mut absent = r.keyed();
    absent
        .member_info
        .member_info
        .retain(|i| i.member_info.member_id != id(&r.o));
    assert!(absent.member_info.canonical(id(&r.o)).is_none());

    for (name, s) in [("keyless", &keyless), ("no record", &absent)] {
        let out = r.apply(s, delta());
        assert!(wraps_of(&out, id(&r.o)).is_empty(), "{name}: wrap dropped");
        assert!(blobs_of(&out, id(&r.o)).is_empty(), "{name}: blob dropped");
    }

    // The control: the same delta on a state whose owner record carries the
    // key keeps both.
    let out = r.apply(&r.keyed(), delta());
    assert_eq!(wraps_of(&out, id(&r.o)), vec![&wrap]);
    assert_eq!(blobs_of(&out, id(&r.o)).len(), 1);
}

// ---------------------------------------------------------------------------
// 7. DMs
// ---------------------------------------------------------------------------

#[test]
fn a_dm_needs_the_recipients_key_and_opens_only_for_the_recipient() {
    let (o, a, b, c) = (sk(1), sk(2), sk(3), sk(4));
    let now = 1_700_000_000;
    let compose = |key: Option<&[u8]>| {
        compose_direct_message(
            &a,
            &b.verifying_key(),
            key,
            &o.verifying_key(),
            now,
            now,
            b"hello",
        )
    };
    assert_eq!(compose(None).unwrap_err(), NO_PQ_KEY_REFUSAL);

    let msg = compose(Some(&kem(&b))).unwrap();
    assert!(river_core::pq_dm::is_dm_v2(&msg.message.ciphertext));
    assert_eq!(
        open_direct_message(&b, &a.verifying_key(), &msg).unwrap(),
        b"hello"
    );
    assert!(open_direct_message(&c, &a.verifying_key(), &msg).is_err());
}

// ---------------------------------------------------------------------------
// 8. Placeholder nickname re-seal, owner_holds_key, stale wraps
// ---------------------------------------------------------------------------

const PLACEHOLDER: &str = PLACEHOLDER_NICKNAME;
const MAX_NICK: usize = 32;

/// X's record at `version`, nickname `plain` sealed under `secret_version`, with
/// X's published key and one deputy.
fn x_sealed_record(
    x: &SigningKey,
    version: u32,
    plain: &str,
    secret_version: u32,
    secret: &[u8; 32],
) -> AuthorizedMemberInfo {
    let mut i = MemberInfo::new_public(id(x), version, String::new());
    i.preferred_nickname = river_core::ecies::seal_bytes(plain.as_bytes(), secret, secret_version);
    i.deputies = vec![id(&sk(3))];
    i.kem_public_key = Some(kem(x));
    AuthorizedMemberInfo::new_with_member_key(i, x)
}

fn records(rec: AuthorizedMemberInfo) -> MemberInfoV1 {
    MemberInfoV1 {
        member_info: vec![rec],
    }
}

fn held_v0_v1() -> HashMap<u32, [u8; 32]> {
    HashMap::from([(0, SECRET), (1, NEXT)])
}

#[test]
fn placeholder_nickname_reseal_replaces_the_placeholder_once_the_current_secret_is_held() {
    let x = sk(2);
    let held = held_v0_v1();
    let at_v0 = records(x_sealed_record(&x, 0, PLACEHOLDER, 0, &SECRET));

    let out = at_v0
        .placeholder_nickname_reseal(&x, &held, 1, MAX_NICK, "alice")
        .expect("placeholder at v0 with v1 held is replaced");
    assert_eq!(out.member_info.version, 1);
    assert_eq!(out.member_info.member_id, id(&x));
    assert_eq!(out.member_info.deputies, vec![id(&sk(3))], "deputies kept");
    assert_eq!(out.member_info.kem_public_key, Some(kem(&x)), "key kept");
    match &out.member_info.preferred_nickname {
        river_core::room_state::privacy::SealedBytes::Private { secret_version, .. } => {
            assert_eq!(*secret_version, 1, "sealed under the current secret")
        }
        other => panic!("expected a sealed nickname, got {other:?}"),
    }
    let opened =
        river_core::ecies::unseal_bytes_with_secrets(&out.member_info.preferred_nickname, &held)
            .unwrap();
    assert_eq!(opened, b"alice");
    out.verify_signature_with_key(&x.verifying_key())
        .expect("self-signed by the member");

    // Run again on the result: nothing left to do (no loop).
    let again = records(out);
    assert!(again
        .placeholder_nickname_reseal(&x, &held, 1, MAX_NICK, "alice")
        .is_none());
}

#[test]
fn placeholder_nickname_reseal_leaves_everything_else_alone() {
    let x = sk(2);
    let held = held_v0_v1();
    let reseal = |m: &MemberInfoV1, held: &HashMap<u32, [u8; 32]>, cur: u32, chosen: &str| {
        m.placeholder_nickname_reseal(&x, held, cur, MAX_NICK, chosen)
    };
    let at_v0 = records(x_sealed_record(&x, 0, PLACEHOLDER, 0, &SECRET));
    // Control: this fixture does fire.
    assert!(reseal(&at_v0, &held, 1, "alice").is_some());

    // A name that is not the placeholder.
    let other = records(x_sealed_record(&x, 0, "Bobby", 0, &SECRET));
    assert!(reseal(&other, &held, 1, "alice").is_none());

    // Already sealed at the current version.
    let current = records(x_sealed_record(&x, 0, PLACEHOLDER, 1, &NEXT));
    assert!(reseal(&current, &held, 1, "alice").is_none());

    // Chosen is the placeholder itself.
    assert!(reseal(&at_v0, &held, 1, PLACEHOLDER).is_none());

    // The current secret is not held.
    let only_v0 = HashMap::from([(0, SECRET)]);
    assert!(reseal(&at_v0, &only_v0, 1, "alice").is_none());

    // The old secret is not held either, so the name cannot be read.
    let only_v1 = HashMap::from([(1, NEXT)]);
    assert!(reseal(&at_v0, &only_v1, 1, "alice").is_none());

    // A public record.
    let public = records(AuthorizedMemberInfo::new_with_member_key(
        MemberInfo::new_public(id(&x), 4, PLACEHOLDER.to_string()),
        &x,
    ));
    assert!(reseal(&public, &held, 1, "alice").is_none());

    // No record at all.
    assert!(reseal(&MemberInfoV1::default(), &held, 1, "alice").is_none());

    // A record the member has edited since its join (version 1 or more):
    // "Member" there is a name they chose, never a placeholder.
    let edited = records(x_sealed_record(&x, 1, PLACEHOLDER, 0, &SECRET));
    assert!(reseal(&edited, &held, 1, "alice").is_none());
}

#[test]
fn placeholder_nickname_reseal_refuses_a_chosen_name_over_the_room_limit() {
    let x = sk(2);
    let held = held_v0_v1();
    let at_v0 = records(x_sealed_record(&x, 0, PLACEHOLDER, 0, &SECRET));
    let at_limit = "a".repeat(MAX_NICK);
    let over = "a".repeat(MAX_NICK + 1);
    // Control: a name of exactly the limit is sealed.
    assert!(at_v0
        .placeholder_nickname_reseal(&x, &held, 1, MAX_NICK, &at_limit)
        .is_some());
    // One byte over is never signed: the room would reject the record.
    assert!(at_v0
        .placeholder_nickname_reseal(&x, &held, 1, MAX_NICK, &over)
        .is_none());
}

#[test]
fn placeholder_nickname_reseal_fires_for_a_shared_placeholder_under_any_older_version() {
    // Another client (UI, riverctl or the desktop app) sealed the shared
    // placeholder under an old version: whichever client heals it next
    // replaces it, so no client's default handle is ever matched.
    let x = sk(2);
    let held = HashMap::from([(0, SECRET), (1, NEXT), (2, [0x7c; 32])]);
    for old in [0u32, 1] {
        let secret = if old == 0 { SECRET } else { NEXT };
        let rec = records(x_sealed_record(&x, 0, PLACEHOLDER_NICKNAME, old, &secret));
        let out = rec
            .placeholder_nickname_reseal(&x, &held, 2, MAX_NICK, "alice")
            .unwrap_or_else(|| panic!("placeholder at v{old} is replaced"));
        let opened = river_core::ecies::unseal_bytes_with_secrets(
            &out.member_info.preferred_nickname,
            &held,
        )
        .unwrap();
        assert_eq!(opened, b"alice");
    }
    // A client-specific default handle is not recognised.
    let handle = records(x_sealed_record(&x, 0, "Member-abc", 0, &SECRET));
    assert!(handle
        .placeholder_nickname_reseal(&x, &held, 2, MAX_NICK, "alice")
        .is_none());
}

#[test]
fn own_record_if_missing_is_a_first_keyed_record_and_none_once_one_exists() {
    use river_core::room_state::privacy::SealedBytes;
    let x = sk(2);
    let public = Configuration {
        max_nickname_size: MAX_NICK,
        ..Default::default()
    };
    let empty = MemberInfoV1::default();
    let rec = empty
        .own_record_if_missing(&x, &public, Some("Xavier"), None, 0)
        .expect("no record: a first one");
    assert_eq!(rec.member_info.member_id, id(&x));
    assert_eq!(rec.member_info.version, 0);
    assert_eq!(rec.member_info.kem_public_key, Some(kem(&x)));
    assert!(rec.member_info.deputies.is_empty());
    assert_eq!(
        rec.member_info.preferred_nickname,
        SealedBytes::public(b"Xavier".to_vec())
    );
    rec.verify_signature_with_key(&x.verifying_key())
        .expect("self-signed");

    // A canonical record of any kind (even keyless) means None.
    assert!(records(rec)
        .own_record_if_missing(&x, &public, Some("Xavier"), None, 0)
        .is_none());
    assert!(records(info(&x, 1, None))
        .own_record_if_missing(&x, &public, Some("Xavier"), None, 0)
        .is_none());
    // Another member's record does not count.
    assert!(records(info(&sk(3), 1, None))
        .own_record_if_missing(&x, &public, Some("Xavier"), None, 0)
        .is_some());
}

/// Every client builds the owner's first record through this one function,
/// so they agree on the name: the chosen one when it fits, else the shared
/// placeholder, else nothing; never a client-specific default handle.
#[test]
fn own_record_if_missing_names_the_record_the_same_way_for_every_client() {
    use river_core::room_state::privacy::{PrivacyMode, SealedBytes};
    let x = sk(2);
    let empty = MemberInfoV1::default();
    let name = |cfg: &Configuration, chosen: Option<&str>| {
        empty
            .own_record_if_missing(&x, cfg, chosen, None, 0)
            .map(|r| r.member_info.preferred_nickname)
    };
    let cfg = |max| Configuration {
        max_nickname_size: max,
        ..Default::default()
    };
    let public = |n: &str| Some(SealedBytes::public(n.as_bytes().to_vec()));
    // At the limit: kept. One byte over: the placeholder instead.
    assert_eq!(name(&cfg(6), Some("Xavier")), public("Xavier"));
    assert_eq!(
        name(&cfg(5), Some("Xavier")),
        None,
        "not even the placeholder fits"
    );
    assert_eq!(name(&cfg(6), Some("Xavier1")), public(PLACEHOLDER));
    assert_eq!(name(&cfg(MAX_NICK), None), public(PLACEHOLDER));
    // A room whose limit is under the placeholder's length: nothing signed.
    assert_eq!(name(&cfg(PLACEHOLDER.len() - 1), None), None);

    // Private: sealed under the current secret given, and nothing without it.
    let private = Configuration {
        max_nickname_size: MAX_NICK,
        privacy_mode: PrivacyMode::Private,
        ..Default::default()
    };
    assert_eq!(
        name(&private, Some("Xavier")),
        None,
        "no current secret, no record"
    );
    let rec = empty
        .own_record_if_missing(&x, &private, Some("Xavier"), Some((NEXT, 1)), 1)
        .unwrap();
    match &rec.member_info.preferred_nickname {
        SealedBytes::Private { secret_version, .. } => assert_eq!(*secret_version, 1),
        other => panic!("expected a sealed nickname, got {other:?}"),
    }
    let opened = river_core::ecies::unseal_bytes_with_secrets(
        &rec.member_info.preferred_nickname,
        &HashMap::from([(1, NEXT)]),
    )
    .unwrap();
    assert_eq!(opened, b"Xavier");

    // A secret older than the room's current version is refused: members
    // banned at the newer rotation still hold it.
    assert!(empty
        .own_record_if_missing(&x, &private, Some("Xavier"), Some((NEXT, 1)), 2)
        .is_none());
    // The version a rotation is about to publish is accepted.
    assert!(empty
        .own_record_if_missing(&x, &private, Some("Xavier"), Some((NEXT, 3)), 2)
        .is_some());
}

#[test]
fn held_secrets_prefers_records_and_fills_gaps_from_the_invitation() {
    let r = Room::new();
    let owner_vk = r.o.verifying_key();
    let (wrap, shared) = r.x_wrap();
    let digest = kem_public_key_digest(&kem(&r.x));
    let s = RoomSecretsV1 {
        member_key_wraps: vec![wrap],
        encrypted_secrets_v2: vec![seal_secret_v2(&r.o, &shared, id(&r.x), digest, 1, &NEXT)],
        ..Default::default()
    };
    let other = [0xee; 32];
    let third = [0x11; 32];
    // The invitation disagrees about v1 and adds v0.
    let invitation = HashMap::from([(1u32, other), (0u32, SECRET)]);
    let held = held_secrets(&r.x, &owner_vk, &s, &invitation);
    assert_eq!(held, HashMap::from([(0, SECRET), (1, NEXT)]));
    // Only gaps are filled: a version the invitation alone holds is kept.
    let held = held_secrets(&r.x, &owner_vk, &s, &HashMap::from([(5u32, third)]));
    assert_eq!(held, HashMap::from([(1, NEXT), (5, third)]));
    // Nothing from the records and nothing from the invitation.
    assert!(held_secrets(&r.x, &owner_vk, &RoomSecretsV1::default(), &HashMap::new()).is_empty());
}

#[test]
fn owner_holds_key_needs_a_record_carrying_the_owners_key() {
    let r = Room::new();
    // No owner record at all.
    let mut none = r.keyed();
    none.member_info
        .member_info
        .retain(|i| i.member_info.member_id != id(&r.o));
    assert!(!owner_holds_key(&r.o, &none));
    // A record without the key.
    assert!(!owner_holds_key(&r.o, &r.state(None, Some(kem(&r.x)))));
    // A record with another key.
    assert!(!owner_holds_key(
        &r.o,
        &r.state(Some(kem(&sk(9))), Some(kem(&r.x)))
    ));
    // A keyed record.
    assert!(owner_holds_key(&r.o, &r.keyed()));
}

#[test]
fn secrets_for_member_opens_past_a_stale_wrap_listed_first() {
    let r = Room::new();
    let owner_vk = r.o.verifying_key();
    let (stale, _) = build_member_key_wrap(&r.o, id(&r.x), &kem(&sk(9))).unwrap();
    let (genuine, shared) = r.x_wrap();
    let blob = seal_secret_v2(
        &r.o,
        &shared,
        id(&r.x),
        kem_public_key_digest(&kem(&r.x)),
        1,
        &NEXT,
    );
    let s = RoomSecretsV1 {
        member_key_wraps: vec![stale, genuine],
        encrypted_secrets_v2: vec![blob],
        ..Default::default()
    };
    assert_eq!(
        secrets_for_member(&r.x, &owner_vk, &s),
        BTreeMap::from([(1, NEXT)]),
        "every wrap is tried, so one sealed to an older key does not hide the secret"
    );
}

#[test]
fn an_unserved_member_with_an_invalid_key_does_not_keep_the_distribution_busy() {
    let r = Room::new();
    let y = sk(3);
    let mut s = r.keyed();
    s.members.members.push(member(&r.o, &y));
    s.member_info
        .member_info
        .push(info(&y, 1, Some(low_order_key(&y))));
    // Serve everyone who can be served.
    let d = owner_distribution(&r.o, &s, None, &BTreeSet::new());
    assert!(!d.is_empty(), "premise: the owner and X are unserved");
    assert_eq!(d.invalid_key, vec![id(&y)], "premise: Y's key is invalid");
    s.secrets.member_key_wraps.extend(d.wraps);
    s.secrets.encrypted_secrets_v2.extend(d.blobs);
    // Y stays unserved for good, which must not re-trigger work each time.
    assert!(owner_distribution(&r.o, &s, None, &BTreeSet::new()).is_empty());
}
