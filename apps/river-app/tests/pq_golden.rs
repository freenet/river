//! The desktop app signs post-quantum key wraps and secret blobs with the
//! same river-core code as the web UI and the chat delegate, but builds it
//! against `apps/Cargo.lock`, not the root lockfile. The wraps and blobs are
//! deterministic, and the room keeps one record per (member, version), so if
//! a crypto dependency resolved differently here the app and the delegate
//! would sign different records for one member and the member could be left
//! with a blob it cannot open. This pins the bytes under this lockfile to the
//! same golden values `pq_secrets::tests::golden_wrap_and_blob` pins under the
//! root one.

use ed25519_dalek::SigningKey;
use river_core::pq_kem::member_kem_public;
use river_core::pq_secrets::build_distribution;
use river_core::room_state::member::MemberId;
use std::collections::BTreeMap;

// Copied from common/src/pq_secrets.rs; the two must stay equal.
const GOLDEN_WRAP_CT: &str = "ebc5f283b0f1ae1442390d9bea69ddf1294169d5ae5252cb7f27ad30c58118f9";
const GOLDEN_BLOB_CT: &str = "1671a7e23aaa57ccb12fc2ad84d9744745ea3cfe6d03e4fa567e078b3d2a76aa";

#[test]
fn wraps_and_blobs_match_the_root_workspace_golden_bytes() {
    let owner = SigningKey::from_bytes(&[0x11; 32]);
    let m = SigningKey::from_bytes(&[0x22; 32]);
    let key = member_kem_public(&m).to_bytes();
    let secrets: BTreeMap<_, _> = [(4, [0x5au8; 32])].into();
    let d = build_distribution(
        &owner,
        &secrets,
        &[(MemberId::from(&m.verifying_key()), Some(key.as_slice()))],
        &Default::default(),
    );
    let h = |b: &[u8]| blake3::hash(b).to_hex().to_string();
    assert_eq!(h(&d.wraps[0].wrap.kem_ciphertext), GOLDEN_WRAP_CT);
    assert_eq!(h(&d.blobs[0].secret.ciphertext), GOLDEN_BLOB_CT);
}

/// The constants above are copies; this fails if the root ones change and
/// these do not.
#[test]
fn the_golden_values_are_the_root_workspace_ones() {
    let src = include_str!("../../../common/src/pq_secrets.rs");
    assert!(src.contains(GOLDEN_WRAP_CT), "GOLDEN_WRAP_CT drifted");
    assert!(src.contains(GOLDEN_BLOB_CT), "GOLDEN_BLOB_CT drifted");
}
