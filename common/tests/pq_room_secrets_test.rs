//! Post-quantum room-secret distribution in the room contract
//! (freenet/river#43): member key wraps and v2 blobs merge by the
//! merge-laws.md rules, a v1 blob is dropped once a v2 blob covers its
//! (version, member), records for a stale key or a removed member are dropped,
//! and a member holding only a v2 blob at the current version is exempt from
//! the inactivity prune, as a v1 holder is.
#![cfg(feature = "pq-kem")]

use ed25519_dalek::SigningKey;
use freenet_scaffold::ComposableState;
use river_core::pq_kem::member_kem_public;
use river_core::pq_secrets::{
    build_distribution, owner_distribution, secrets_for_member, PqDistribution,
};
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersV1};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, MemberInfoV1};
use river_core::room_state::privacy::{PrivacyMode, RoomCipherSpec};
use river_core::room_state::secret::{
    AuthorizedEncryptedSecretForMember, AuthorizedSecretVersionRecord, EncryptedSecretForMemberV1,
    RoomSecretsV1, SecretVersionRecordV1,
};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

fn sk(b: u8) -> SigningKey {
    SigningKey::from_bytes(&[b; 32])
}
fn id(s: &SigningKey) -> MemberId {
    s.verifying_key().into()
}

const SECRET: [u8; 32] = [0x5a; 32];

struct Room {
    o: SigningKey,
    x: SigningKey,
    p: ChatRoomParametersV1,
    /// Owner and X, both with published KEM keys, one secret version (0), no
    /// blobs yet.
    base: ChatRoomStateV1,
}

fn info(s: &SigningKey, version: u32, kem: Option<Vec<u8>>) -> AuthorizedMemberInfo {
    let mut i = MemberInfo::new_public(id(s), version, "n".to_string());
    i.kem_public_key = kem;
    AuthorizedMemberInfo::new_with_member_key(i, s)
}

fn room() -> Room {
    let (o, x) = (sk(1), sk(2));
    let owner = id(&o);
    let p = ChatRoomParametersV1 {
        owner: o.verifying_key(),
    };
    let record = AuthorizedSecretVersionRecord::new(
        SecretVersionRecordV1 {
            version: 0,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: (SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)).into(),
        },
        &o,
    );
    let base = ChatRoomStateV1 {
        configuration: AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: owner,
                configuration_version: 1,
                privacy_mode: PrivacyMode::Private,
                ..Default::default()
            },
            &o,
        ),
        members: MembersV1 {
            members: vec![AuthorizedMember::new(
                Member {
                    owner_member_id: owner,
                    invited_by: owner,
                    member_vk: x.verifying_key(),
                },
                &o,
            )],
        },
        member_info: MemberInfoV1 {
            member_info: vec![
                info(&o, 1, Some(member_kem_public(&o).to_bytes())),
                info(&x, 1, Some(member_kem_public(&x).to_bytes())),
            ],
        },
        secrets: RoomSecretsV1 {
            current_version: 0,
            versions: vec![record],
            ..Default::default()
        },
        ..Default::default()
    };
    Room { o, x, p, base }
}

fn distribution(r: &Room, state: &ChatRoomStateV1) -> PqDistribution {
    let keys: Vec<(MemberId, Option<Vec<u8>>)> = [&r.o, &r.x]
        .iter()
        .map(|s| {
            let k = state
                .member_info
                .canonical(id(s))
                .and_then(|i| i.member_info.kem_public_key.clone());
            (id(s), k)
        })
        .collect();
    let recipients: Vec<(MemberId, Option<&[u8]>)> =
        keys.iter().map(|(i, k)| (*i, k.as_deref())).collect();
    build_distribution(
        &r.o,
        &BTreeMap::from([(0, SECRET)]),
        &recipients,
        &state.secrets,
    )
}

fn with(mut s: ChatRoomStateV1, d: &PqDistribution) -> ChatRoomStateV1 {
    s.secrets.member_key_wraps.extend(d.wraps.iter().cloned());
    s.secrets
        .encrypted_secrets_v2
        .extend(d.blobs.iter().cloned());
    s
}

fn v1_blob(r: &Room, member: &SigningKey) -> AuthorizedEncryptedSecretForMember {
    let (ciphertext, nonce, eph) =
        river_core::ecies::encrypt_secret_for_member(&SECRET, &member.verifying_key());
    AuthorizedEncryptedSecretForMember::new(
        EncryptedSecretForMemberV1 {
            member_id: id(member),
            secret_version: 0,
            ciphertext,
            nonce,
            sender_ephemeral_public_key: eph.to_bytes(),
            provider: id(&r.o),
        },
        &r.o,
    )
}

fn merge(p: &ChatRoomParametersV1, a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> ChatRoomStateV1 {
    let mut out = a.clone();
    out.merge_from(p, b)
        .expect("a validly signed record never fails a merge");
    out
}

/// Both directions agree, the result is a fixpoint, and it passes the
/// contract's whole-state check.
fn settled(r: &Room, a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> ChatRoomStateV1 {
    let ab = merge(&r.p, a, b);
    assert_eq!(ab, merge(&r.p, b, a), "merge is commutative");
    assert_eq!(merge(&r.p, &ab, &ab), ab, "merge(S, S) is a fixpoint");
    ab.verify(&ab, &r.p).expect("verify accepts the merge");
    ab
}

#[test]
fn members_read_the_secret_through_their_wrap() {
    let r = room();
    let d = distribution(&r, &r.base);
    assert_eq!((d.wraps.len(), d.blobs.len()), (2, 2));
    let s = settled(&r, &r.base, &with(r.base.clone(), &d));
    assert_eq!(s.secrets.member_key_wraps.len(), 2);
    for m in [&r.o, &r.x] {
        let got = secrets_for_member(m, &r.o.verifying_key(), &s.secrets);
        assert_eq!(got.get(&0), Some(&SECRET));
    }
}

#[test]
fn a_v1_blob_is_dropped_once_a_v2_blob_covers_it() {
    let r = room();
    let mut old = r.base.clone();
    old.secrets.encrypted_secrets = vec![v1_blob(&r, &r.o), v1_blob(&r, &r.x)];
    // Only X gets v2: the owner's v1 blob must stay.
    let mut d = distribution(&r, &r.base);
    d.wraps.retain(|w| w.wrap.member_id == id(&r.x));
    d.blobs.retain(|b| b.secret.member_id == id(&r.x));
    let s = settled(&r, &old, &with(r.base.clone(), &d));
    let v1: Vec<_> = s
        .secrets
        .encrypted_secrets
        .iter()
        .map(|b| b.secret.member_id)
        .collect();
    assert_eq!(v1, vec![id(&r.o)]);
    assert_eq!(
        secrets_for_member(&r.x, &r.o.verifying_key(), &s.secrets).get(&0),
        Some(&SECRET)
    );
}

/// X publishes a new key. The wrap and blob made for the old key are
/// dropped wherever they are held, and the ones for the new key are kept.
///
/// The new key is chosen so that the STALE wrap and blob carry the greater
/// signature digests: a rule that picked by digest alone, or that let an
/// arriving record for another key replace a held one, then keeps the stale
/// record (or loses the fresh one) every time, not half the time.
#[test]
fn records_for_a_stale_key_are_dropped() {
    let r = room();
    let stale_d = distribution(&r, &r.base);
    let stale = with(r.base.clone(), &stale_d);
    let x_wrap = |d: &PqDistribution| {
        d.wraps
            .iter()
            .find(|w| w.wrap.member_id == id(&r.x))
            .unwrap()
            .digest()
    };
    let x_blob = |d: &PqDistribution| {
        d.blobs
            .iter()
            .find(|b| b.secret.member_id == id(&r.x))
            .unwrap()
            .digest()
    };

    let (rekeyed, other_key, fresh_d) = (50u8..250)
        .find_map(|seed| {
            let mut rekeyed = r.base.clone();
            let key = member_kem_public(&sk(seed)).to_bytes();
            rekeyed.member_info.member_info[1] = info(&r.x, 2, Some(key.clone()));
            let d = distribution(&r, &rekeyed);
            (x_wrap(&stale_d) > x_wrap(&d) && x_blob(&stale_d) > x_blob(&d))
                .then_some((rekeyed, key, d))
        })
        .expect("a key whose records rank below the stale ones");
    let fresh = with(rekeyed, &fresh_d);

    let s = settled(&r, &stale, &fresh);
    let digest = river_core::pq_wire::kem_public_key_digest(&other_key);
    let xw: Vec<_> = s
        .secrets
        .member_key_wraps
        .iter()
        .filter(|w| w.wrap.member_id == id(&r.x))
        .collect();
    assert_eq!(xw.len(), 1);
    assert_eq!(xw[0].wrap.recipient_key_digest, digest);
    assert!(s
        .secrets
        .encrypted_secrets_v2
        .iter()
        .filter(|b| b.secret.member_id == id(&r.x))
        .all(|b| b.secret.recipient_key_digest == digest));
}

/// X withdraws the key. X stays a member (a v1 blob at the current version
/// exempts X from the prune), so what removes X's wrap and v2 blob is the
/// key check itself, not X leaving.
#[test]
fn a_wrap_for_a_member_without_a_key_is_not_kept() {
    let r = room();
    let d = distribution(&r, &r.base);
    let mut no_key = r.base.clone();
    no_key.member_info.member_info[1] = info(&r.x, 2, None);
    no_key.secrets.encrypted_secrets = vec![v1_blob(&r, &r.x)];
    let mut keyed = with(r.base.clone(), &d);
    keyed.secrets.encrypted_secrets = vec![v1_blob(&r, &r.x)];
    let s = settled(&r, &no_key, &keyed);
    assert!(
        s.members.members.iter().any(|m| m.member.id() == id(&r.x)),
        "premise: X is still a member"
    );
    assert!(s
        .secrets
        .member_key_wraps
        .iter()
        .all(|w| w.wrap.member_id != id(&r.x)));
    assert!(s
        .secrets
        .encrypted_secrets_v2
        .iter()
        .all(|b| b.secret.member_id != id(&r.x)));
}

/// X has authored nothing. Holding a v2 blob at the current version keeps X
/// from the inactivity prune, exactly as a v1 blob does, and dropping X's
/// records goes with dropping X.
#[test]
fn a_v2_blob_at_the_current_version_exempts_from_the_prune() {
    let r = room();
    let s = with(r.base.clone(), &distribution(&r, &r.base));
    let mut cleaned = s.clone();
    cleaned.post_apply_cleanup(&r.p).unwrap();
    assert!(cleaned
        .members
        .members
        .iter()
        .any(|m| m.member.id() == id(&r.x)));

    // Without any blob for X, X is pruned, and so is anything wrapped to X.
    let mut bare = r.base.clone();
    bare.post_apply_cleanup(&r.p).unwrap();
    assert!(bare.members.members.is_empty());
}

/// `has_complete_distribution` counts a v2 blob at the current version, as
/// it counts a v1 blob, and a member with no blob there is incomplete.
/// The owner's fast path (nothing to do when every keyed member holds a wrap
/// and a v2 blob for EVERY version) must not fire for a member who holds the
/// older version but not the newest.
#[test]
fn a_member_missing_only_the_newest_version_is_served() {
    let r = room();
    let mut s = r.base.clone();
    s.secrets.versions.push(AuthorizedSecretVersionRecord::new(
        SecretVersionRecordV1 {
            version: 1,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: (SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_050)).into(),
        },
        &r.o,
    ));
    s.secrets.current_version = 1;
    let keys: Vec<(MemberId, Vec<u8>)> = [&r.o, &r.x]
        .iter()
        .map(|k| (id(k), member_kem_public(k).to_bytes()))
        .collect();
    let recipients: Vec<(MemberId, Option<&[u8]>)> =
        keys.iter().map(|(i, k)| (*i, Some(k.as_slice()))).collect();
    let full = build_distribution(
        &r.o,
        &BTreeMap::from([(0, SECRET), (1, [0x6b; 32])]),
        &recipients,
        &s.secrets,
    );
    let none = BTreeSet::new();

    // Control: everyone holds everything, so the fast path returns nothing.
    let complete = with(s.clone(), &full);
    let d = owner_distribution(&r.o, &complete, None, &none);
    assert!(d.wraps.is_empty() && d.blobs.is_empty(), "control");

    // X holds the wrap and the v0 blob, but not the v1 blob.
    let mut partial = s.clone();
    partial
        .secrets
        .member_key_wraps
        .extend(full.wraps.iter().cloned());
    partial.secrets.encrypted_secrets_v2.extend(
        full.blobs
            .iter()
            .filter(|b| !(b.secret.member_id == id(&r.x) && b.secret.secret_version == 1))
            .cloned(),
    );
    let d = owner_distribution(&r.o, &partial, None, &none);
    assert!(
        d.blobs
            .iter()
            .any(|b| b.secret.member_id == id(&r.x) && b.secret.secret_version == 1),
        "X is owed the v1 blob"
    );
}

#[test]
fn a_complete_distribution_counts_v2_blobs() {
    let r = room();
    let mut s = r.base.clone();
    s.secrets.versions.push(AuthorizedSecretVersionRecord::new(
        SecretVersionRecordV1 {
            version: 1,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: (SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_050)).into(),
        },
        &r.o,
    ));
    s.secrets.current_version = 1;
    let keys: Vec<(MemberId, Vec<u8>)> = [&r.o, &r.x]
        .iter()
        .map(|k| (id(k), member_kem_public(k).to_bytes()))
        .collect();
    let recipients: Vec<(MemberId, Option<&[u8]>)> =
        keys.iter().map(|(i, k)| (*i, Some(k.as_slice()))).collect();
    let members: std::collections::HashMap<MemberId, &AuthorizedMember> = s
        .members
        .members
        .iter()
        .map(|m| (m.member.id(), m))
        .collect();
    assert!(
        !s.secrets.has_complete_distribution(&members),
        "no blob at the current version"
    );
    // v2 blobs at the OLD version only: still incomplete, so a check that
    // counted v2 blobs at any version would fail here.
    let v0 = build_distribution(
        &r.o,
        &BTreeMap::from([(0, SECRET)]),
        &recipients,
        &s.secrets,
    );
    let only_v0 = with(s.clone(), &v0);
    assert!(
        only_v0
            .secrets
            .encrypted_secrets_v2
            .iter()
            .any(|b| b.secret.secret_version == 0),
        "premise: v2 blobs at version 0"
    );
    let members_v0: std::collections::HashMap<MemberId, &AuthorizedMember> = only_v0
        .members
        .members
        .iter()
        .map(|m| (m.member.id(), m))
        .collect();
    assert!(
        !only_v0.secrets.has_complete_distribution(&members_v0),
        "v2 blobs at an older version do not complete the current one"
    );
    let d = build_distribution(
        &r.o,
        &BTreeMap::from([(0, SECRET), (1, [0x6b; 32])]),
        &recipients,
        &s.secrets,
    );
    assert!(d.missing_key.is_empty());
    let s = with(s, &d);
    assert!(s.secrets.encrypted_secrets.is_empty(), "premise: v2 only");
    let members: std::collections::HashMap<MemberId, &AuthorizedMember> = s
        .members
        .members
        .iter()
        .map(|m| (m.member.id(), m))
        .collect();
    assert!(s.secrets.has_complete_distribution(&members));
}

/// The post-quantum switch in a room whose quiet member X has not updated:
/// version 0 was sealed X25519-only to the owner and X, then the owner's
/// updated client rotated to version 1, which reaches only members with a
/// published key, so not X. X has authored nothing and holds no current
/// secret, so cleanup removes X like any inactive member. A removed member of
/// a private room cannot rejoin by posting (posting needs the current
/// secret); once updated they can rejoin through a direct message, else they
/// need a new invitation. Decided by Ian, 2026-12-06, after an
/// exemption was weighed and dropped (private-rooms.md): no contract rule
/// for the transition.
#[test]
fn a_quiet_member_without_a_key_is_removed_at_the_first_rotation() {
    let r = room();
    let mut s = r.base.clone();
    // X's record predates the key.
    s.member_info.member_info[1] = info(&r.x, 1, None);
    s.secrets.encrypted_secrets = vec![v1_blob(&r, &r.o), v1_blob(&r, &r.x)];
    // Before the rotation X holds the current version, so is kept.
    let mut before = s.clone();
    before.post_apply_cleanup(&r.p).unwrap();
    assert!(before
        .members
        .members
        .iter()
        .any(|m| m.member.id() == id(&r.x)));

    s.secrets.versions.push(AuthorizedSecretVersionRecord::new(
        SecretVersionRecordV1 {
            version: 1,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: (SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_050)).into(),
        },
        &r.o,
    ));
    s.secrets.current_version = 1;
    let owner_key = member_kem_public(&r.o).to_bytes();
    let rotation = build_distribution(
        &r.o,
        &BTreeMap::from([(0, SECRET), (1, [0x6b; 32])]),
        &[(id(&r.o), Some(&owner_key)), (id(&r.x), None)],
        &s.secrets,
    );
    assert_eq!(
        rotation.missing_key,
        vec![id(&r.x)],
        "premise: X gets nothing"
    );
    let mut s = with(s, &rotation);
    s.post_apply_cleanup(&r.p).unwrap();
    assert!(
        s.members.members.is_empty(),
        "a quiet member without a key is removed at the first rotation"
    );
    assert_eq!(merge(&r.p, &s, &s), s, "a fixpoint");
}

/// A ban removes its target in `post_apply_cleanup`, after the secrets field
/// has applied, so it is cleanup that must drop the target's wrap and v2
/// blobs; otherwise the next apply drops them and the state is not a
/// fixpoint of `merge(S, S)`.
#[test]
fn cleanup_drops_the_records_of_a_member_it_removes() {
    use river_core::room_state::ban::{AuthorizedUserBan, BansV1, UserBan};
    let r = room();
    let mut s = with(r.base.clone(), &distribution(&r, &r.base));
    s.bans = BansV1(vec![AuthorizedUserBan::new(
        UserBan {
            owner_member_id: id(&r.o),
            banned_at: (SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_100)).into(),
            banned_user: id(&r.x),
        },
        id(&r.o),
        &r.o,
    )]);
    s.post_apply_cleanup(&r.p).unwrap();
    assert!(s.members.members.is_empty(), "premise: the ban removed X");
    assert!(s
        .secrets
        .member_key_wraps
        .iter()
        .all(|w| w.wrap.member_id == id(&r.o)));
    assert!(s
        .secrets
        .encrypted_secrets_v2
        .iter()
        .all(|b| b.secret.member_id == id(&r.o)));
    assert_eq!(merge(&r.p, &s, &s), s);
}

#[test]
fn a_room_without_pq_records_encodes_as_before() {
    // The pre-#43 shape, field for field: a room without post-quantum
    // records must encode byte-identically to it.
    #[derive(serde::Serialize)]
    struct Legacy<'a> {
        current_version: u32,
        versions: &'a Vec<AuthorizedSecretVersionRecord>,
        encrypted_secrets: &'a Vec<AuthorizedEncryptedSecretForMember>,
    }
    let r = room();
    let mut secrets = r.base.secrets.clone();
    secrets.encrypted_secrets = vec![v1_blob(&r, &r.x)];
    let mut enc = Vec::new();
    ciborium::ser::into_writer(&secrets, &mut enc).unwrap();
    let mut legacy = Vec::new();
    ciborium::ser::into_writer(
        &Legacy {
            current_version: secrets.current_version,
            versions: &secrets.versions,
            encrypted_secrets: &secrets.encrypted_secrets,
        },
        &mut legacy,
    )
    .unwrap();
    assert_eq!(enc, legacy);
}

/// The owner's rotation from a room that holds only v1 blobs: every member
/// with a published key gets a wrap and a v2 blob for each version the owner
/// can read, a member without a key gets nothing until it publishes one, and
/// a second pass has nothing left to send.
#[test]
fn owner_distribution_upgrades_a_v1_room_and_skips_members_without_a_key() {
    use river_core::pq_secrets::owner_distribution;
    const NEXT: [u8; 32] = [0x6b; 32];
    let r = room();
    let y = sk(3);
    let mut state = r.base.clone();
    state.secrets.encrypted_secrets = vec![v1_blob(&r, &r.o), v1_blob(&r, &r.x)];
    state.members.members.push(AuthorizedMember::new(
        Member {
            owner_member_id: id(&r.o),
            invited_by: id(&r.o),
            member_vk: y.verifying_key(),
        },
        &r.o,
    ));
    state.member_info.member_info.push(info(&y, 1, None));
    state
        .secrets
        .versions
        .push(AuthorizedSecretVersionRecord::new(
            SecretVersionRecordV1 {
                version: 1,
                cipher_spec: RoomCipherSpec::Aes256Gcm,
                created_at: (SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_100)).into(),
            },
            &r.o,
        ));
    state.secrets.current_version = 1;

    let d = owner_distribution(&r.o, &state, Some((1, &NEXT)), &BTreeSet::new());
    let banning_x = owner_distribution(&r.o, &state, Some((1, &NEXT)), &BTreeSet::from([id(&r.x)]));
    assert!(banning_x.wraps.iter().all(|w| w.wrap.member_id == id(&r.o)));
    assert!(banning_x
        .blobs
        .iter()
        .all(|b| b.secret.member_id == id(&r.o)));
    assert_eq!(d.missing_key, vec![id(&y)]);
    assert_eq!(
        (d.wraps.len(), d.blobs.len()),
        (2, 4),
        "O and X, versions 0 and 1"
    );
    assert!(d.blobs.iter().all(|b| b.secret.member_id != id(&y)));
    let s = settled(&r, &state, &with(state.clone(), &d));
    for m in [&r.o, &r.x] {
        let got = secrets_for_member(m, &r.o.verifying_key(), &s.secrets);
        assert_eq!(got, BTreeMap::from([(0, SECRET), (1, NEXT)]));
    }
    assert!(
        s.secrets.encrypted_secrets.is_empty(),
        "v2 covers every v1 blob"
    );
    assert!(owner_distribution(&r.o, &s, None, &BTreeSet::new()).is_empty());

    // With no blob at the current version and no messages, Y is pruned for
    // inactivity, as an invitee without a blob always was.
    assert!(s.members.members.iter().all(|m| m.member.id() != id(&y)));

    // Y comes back (as a rejoin bundle does) with its key published: the
    // next pass back-fills Y alone, and Y's blob at the current version then
    // keeps it in the room.
    let mut s2 = s.clone();
    s2.members.members.push(AuthorizedMember::new(
        Member {
            owner_member_id: id(&r.o),
            invited_by: id(&r.o),
            member_vk: y.verifying_key(),
        },
        &r.o,
    ));
    s2.member_info
        .member_info
        .push(info(&y, 2, Some(member_kem_public(&y).to_bytes())));
    let d2 = owner_distribution(&r.o, &s2, None, &BTreeSet::new());
    assert!(d2.missing_key.is_empty());
    assert_eq!((d2.wraps.len(), d2.blobs.len()), (1, 2));
    let s3 = settled(&r, &s2, &with(s2.clone(), &d2));
    assert!(s3.members.members.iter().any(|m| m.member.id() == id(&y)));
    assert_eq!(
        secrets_for_member(&y, &r.o.verifying_key(), &s3.secrets),
        BTreeMap::from([(0, SECRET), (1, NEXT)])
    );
}

/// A v1 blob that does not decrypt under the member's key (damaged, or
/// sealed to another key) is skipped: reading secrets never panics on room
/// state the member did not write.
#[test]
fn a_damaged_v1_blob_is_skipped_not_fatal() {
    let r = room();
    let mut blob = v1_blob(&r, &r.x);
    blob.secret.ciphertext.iter_mut().for_each(|b| *b ^= 0xff);
    let mut secrets = r.base.secrets.clone();
    secrets.encrypted_secrets = vec![blob];
    assert!(secrets_for_member(&r.x, &r.o.verifying_key(), &secrets).is_empty());
}
