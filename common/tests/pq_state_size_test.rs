//! What the post-quantum records (freenet/river#43) cost in room state,
//! measured as encoded (ciborium) bytes against the X25519-only records they
//! replace. Run with `--nocapture` to see the table for a 200-member private
//! room holding 3 secret versions and 300 DMs. The assertions pin each
//! record's size to a narrow band, so a change to the wire layout shows up
//! here as a number, not as a surprise in a busy room.
#![cfg(all(feature = "pq-kem-randomized", feature = "ecies-client"))]

use ed25519_dalek::SigningKey;
use river_core::pq_kem::member_kem_public;
use river_core::pq_secrets::build_distribution;
use river_core::room_state::direct_messages::compose_direct_message;
use river_core::room_state::member::MemberId;
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
use river_core::room_state::secret::{
    AuthorizedEncryptedSecretForMember, EncryptedSecretForMemberV1, RoomSecretsV1,
};
use std::collections::BTreeMap;

const MEMBERS: usize = 200;
const VERSIONS: usize = 3;
const DMS: usize = 300;
const DM_BODY: usize = 200;

fn sk(i: usize) -> SigningKey {
    let mut seed = [0u8; 32];
    seed[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
    SigningKey::from_bytes(&seed)
}

fn cbor<T: serde::Serialize>(v: &T) -> usize {
    let mut out = Vec::new();
    ciborium::ser::into_writer(v, &mut out).unwrap();
    out.len()
}

fn info(s: &SigningKey, kem: Option<Vec<u8>>) -> AuthorizedMemberInfo {
    let mut i = MemberInfo::new_public(MemberId::from(&s.verifying_key()), 1, "nickname".into());
    i.kem_public_key = kem;
    AuthorizedMemberInfo::new_with_member_key(i, s)
}

#[test]
fn post_quantum_records_cost_what_the_wire_layout_says() {
    let owner = sk(0);
    let member = sk(1);

    // member_info: the published key is the whole difference.
    let info_old = cbor(&info(&member, None));
    let info_new = cbor(&info(&member, Some(member_kem_public(&member).to_bytes())));
    let info_extra = info_new - info_old;

    // Secrets: one wrap per member, then one v2 blob per (version, member),
    // against one v1 blob per (version, member).
    let secrets: BTreeMap<u32, [u8; 32]> = (0..VERSIONS as u32).map(|v| (v, [7u8; 32])).collect();
    let key = member_kem_public(&member).to_bytes();
    let d = build_distribution(
        &owner,
        &secrets,
        &[(
            MemberId::from(&member.verifying_key()),
            Some(key.as_slice()),
        )],
        &RoomSecretsV1::default(),
    );
    assert_eq!((d.wraps.len(), d.blobs.len()), (1, VERSIONS));
    let wrap = cbor(&d.wraps[0]);
    let blob_v2 = cbor(&d.blobs[0]);
    let (ciphertext, nonce, eph) =
        river_core::ecies::encrypt_secret_for_member(&[7u8; 32], &member.verifying_key());
    let blob_v1 = cbor(&AuthorizedEncryptedSecretForMember::new(
        EncryptedSecretForMemberV1 {
            member_id: MemberId::from(&member.verifying_key()),
            secret_version: 0,
            ciphertext,
            nonce,
            sender_ephemeral_public_key: eph.to_bytes(),
            provider: MemberId::from(&owner.verifying_key()),
        },
        &owner,
    ));

    // DMs: a v2 envelope against the v1 envelope for the same body.
    let body = vec![b'x'; DM_BODY];
    let dm_v2 = compose_direct_message(
        &owner,
        &member.verifying_key(),
        Some(&key),
        &owner.verifying_key(),
        1_700_000_000,
        1_700_000_000,
        &body,
    )
    .unwrap();
    let mut dm_v1 = dm_v2.clone();
    dm_v1.message.ciphertext =
        river_core::ecies::seal_dm_for_recipient(&member.verifying_key(), &body);
    let (dm_new, dm_old) = (cbor(&dm_v2), cbor(&dm_v1));

    let secrets_old = MEMBERS * VERSIONS * blob_v1;
    let secrets_new = MEMBERS * (wrap + VERSIONS * blob_v2);
    let room_old = MEMBERS * info_old + secrets_old + DMS * dm_old;
    let room_new = MEMBERS * info_new + secrets_new + DMS * dm_new;
    println!("per record (bytes): member_info {info_old} -> {info_new} (+{info_extra}), wrap {wrap}, blob v1 {blob_v1} -> v2 {blob_v2}, DM ({DM_BODY} B body) {dm_old} -> {dm_new}");
    println!(
        "{MEMBERS} members, {VERSIONS} versions, {DMS} DMs: member_info {} -> {} KiB, secrets {} -> {} KiB, DMs {} -> {} KiB, total {} -> {} KiB",
        MEMBERS * info_old / 1024,
        MEMBERS * info_new / 1024,
        secrets_old / 1024,
        secrets_new / 1024,
        DMS * dm_old / 1024,
        DMS * dm_new / 1024,
        room_old / 1024,
        room_new / 1024,
    );

    // The published key: 2-byte alg id + 32-byte X25519 + 1568-byte ML-KEM-1024
    // key, plus its CBOR byte-string header and the field.
    assert!(
        (1600..1640).contains(&info_extra),
        "member_info grew by {info_extra}"
    );
    // A wrap carries one 1612-byte KEM ciphertext.
    assert!((1612..1800).contains(&wrap), "wrap is {wrap} bytes");
    // A v2 blob holds no KEM ciphertext, only the sealed 32-byte secret, so it
    // must not cost more than the v1 blob it replaces by more than a little.
    assert!(
        blob_v2 < blob_v1 + 64,
        "v2 blob {blob_v2} against v1 {blob_v1}"
    );
    // A v2 envelope adds one KEM ciphertext and the magic, minus v1's 32-byte
    // ephemeral key.
    let envelope_extra = dm_v2.message.ciphertext.len() - dm_v1.message.ciphertext.len();
    assert!(
        (1580..1640).contains(&envelope_extra),
        "a v2 envelope adds {envelope_extra}"
    );
    // The ciphertext is a CBOR byte string, so the encoded DM grows by about
    // the envelope's growth (an array would cost about 2 bytes per byte).
    let dm_extra = dm_new - dm_old;
    assert!(
        dm_extra < envelope_extra + 16,
        "a v2 DM adds {dm_extra} encoded bytes for {envelope_extra} envelope bytes"
    );
    assert!(
        dm_new < dm_v2.message.ciphertext.len() + 200,
        "a v2 DM is {dm_new} bytes"
    );
}
