//! `MemberInfo::kem_public_key` (post-quantum room secrets and DMs,
//! freenet/river#43). The contract checks only the key's shape
//! (`pq_wire::is_kem_public_key_shape`); a record whose key is the wrong shape
//! is handled like an over-ceiling nickname: skipped on arrival, dropped where
//! held, never an error, and both merge directions agree.

use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_scaffold::ComposableState;
use river_core::pq_wire;
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersV1};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, MemberInfoV1};
use river_core::room_state::message::{
    AuthorizedMessageV1, MessageV1, MessagesV1, RoomMessageBody,
};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};
use std::time::{Duration, SystemTime};

fn sk(b: u8) -> SigningKey {
    SigningKey::from_bytes(&[b; 32])
}
fn id(s: &SigningKey) -> MemberId {
    s.verifying_key().into()
}
fn rec(owner: MemberId, vk: VerifyingKey, inviter_sk: &SigningKey) -> AuthorizedMember {
    AuthorizedMember::new(
        Member {
            owner_member_id: owner,
            invited_by: owner,
            member_vk: vk,
        },
        inviter_sk,
    )
}

/// A byte string with River's KEM tag and exact length. The contract never
/// decodes the body, so its contents do not matter here.
fn shaped_key(fill: u8) -> Vec<u8> {
    let mut v = vec![fill; pq_wire::KEM_PUBLIC_KEY_LEN];
    v[0..2].copy_from_slice(&pq_wire::KEM_ALG_X25519_MLKEM1024.to_be_bytes());
    v[2..6].copy_from_slice(&(pq_wire::KEM_PUBLIC_KEY_BODY_LEN as u32).to_be_bytes());
    v
}

fn info(s: &SigningKey, version: u32, key: Option<Vec<u8>>) -> AuthorizedMemberInfo {
    let mut i = MemberInfo::new_public(id(s), version, "x".to_string());
    i.kem_public_key = key;
    AuthorizedMemberInfo::new_with_member_key(i, s)
}

struct Room {
    x: SigningKey,
    p: ChatRoomParametersV1,
    base: ChatRoomStateV1,
}

fn room() -> Room {
    let (o, x) = (sk(1), sk(2));
    let owner = id(&o);
    let p = ChatRoomParametersV1 {
        owner: o.verifying_key(),
    };
    let base = ChatRoomStateV1 {
        configuration: AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: owner,
                configuration_version: 1,
                ..Default::default()
            },
            &o,
        ),
        members: MembersV1 {
            members: vec![rec(owner, x.verifying_key(), &o)],
        },
        recent_messages: MessagesV1 {
            messages: vec![AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: owner,
                    author: id(&x),
                    time: (SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)).into(),
                    content: RoomMessageBody::public("hi".to_string()),
                },
                &x,
            )],
            ..Default::default()
        },
        ..Default::default()
    };
    Room { x, p, base }
}

fn holding(r: &Room, records: Vec<AuthorizedMemberInfo>) -> ChatRoomStateV1 {
    let mut s = r.base.clone();
    s.member_info = MemberInfoV1 {
        member_info: records,
    };
    s.verify(&s, &r.p).expect("premise: verify accepts it");
    s
}

fn merge(p: &ChatRoomParametersV1, a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> ChatRoomStateV1 {
    let mut x = a.clone();
    x.merge_from(p, b)
        .expect("a validly signed record never fails a merge");
    x
}

#[test]
fn a_well_shaped_key_is_kept_and_wins_by_version() {
    let r = room();
    let old = info(&r.x, 1, None);
    let new = info(&r.x, 2, Some(shaped_key(7)));
    let a = holding(&r, vec![old]);
    let b = holding(&r, vec![new.clone()]);
    let ab = merge(&r.p, &a, &b);
    assert_eq!(ab, merge(&r.p, &b, &a));
    assert_eq!(ab.member_info.canonical(id(&r.x)), Some(&new));
    assert_eq!(merge(&r.p, &ab, &ab), ab);
}

/// A record whose key has the wrong algorithm or length is not kept, even
/// though it outranks the held record, and the merge does not fail.
#[test]
fn a_misshaped_key_is_dropped_in_both_directions() {
    let r = room();
    let good = info(&r.x, 1, Some(shaped_key(3)));
    let mut wrong_alg = shaped_key(4);
    wrong_alg[1] = 0x01; // 0x0101, the ML-KEM-768 suite River does not use
    let mut too_long = shaped_key(5);
    too_long.push(0);
    for bad_key in [wrong_alg, too_long, vec![1, 2, 3]] {
        let bad = info(&r.x, 9, Some(bad_key));
        let a = holding(&r, vec![good.clone()]);
        let b = holding(&r, vec![bad]);
        let ab = merge(&r.p, &a, &b);
        let ba = merge(&r.p, &b, &a);
        assert_eq!(ab, ba);
        assert_eq!(ab.member_info.canonical(id(&r.x)), Some(&good));
        assert_eq!(merge(&r.p, &ab, &ab), ab);
        // The summary advertises the kept record, not the dropped one.
        let summary = ab.member_info.summarize(&ab, &r.p);
        assert_eq!(summary.get(&id(&r.x)).map(|(v, _)| *v), Some(1));
    }
}

/// The key costs its length plus a small CBOR header, written as a byte
/// string (not a per-byte integer array, which would roughly double it).
#[test]
fn the_key_is_encoded_as_a_cbor_byte_string() {
    let r = room();
    // The signed MemberInfo alone: the signature beside it is a CBOR array
    // whose length varies with its bytes, which would blur the measurement.
    let enc = |i: &AuthorizedMemberInfo| {
        let mut out = Vec::new();
        ciborium::ser::into_writer(&i.member_info, &mut out).unwrap();
        out.len()
    };
    let without = enc(&info(&r.x, 1, None));
    let with = enc(&info(&r.x, 1, Some(shaped_key(0xff))));
    // 15-byte field name (1 header + 14), 3-byte bstr header, 1612-byte key.
    // A per-byte integer array would cost about twice the key length.
    assert_eq!(with - without, 15 + 3 + pq_wire::KEM_PUBLIC_KEY_LEN);
    // Round-trips, including through decode.
    let rec = info(&r.x, 1, Some(shaped_key(0xff)));
    let mut out = Vec::new();
    ciborium::ser::into_writer(&rec, &mut out).unwrap();
    let back: AuthorizedMemberInfo = ciborium::de::from_reader(&out[..]).unwrap();
    assert_eq!(back, rec);
}
