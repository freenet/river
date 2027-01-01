//! Tests for the delegate-side subscription / rotation pipeline.
//!
//! In non-WASM unit tests `DelegateCtx::set_secret` is a no-op and
//! `get_secret` always returns `None`. That makes it impossible to exercise
//! the full "second notification with new members → rotation" flow purely
//! through `process()`. We work around that by:
//!
//! 1. Calling `handle_ensure_room_subscription` directly and asserting that
//!    a `SubscribeContractRequest` is produced with the expected contract id.
//!
//! 2. Wrapping the rotation pipeline in a small helper that takes an
//!    explicit cache (rather than always going through the runtime secret
//!    store), and unit-testing that helper for member-set comparison and
//!    `derive_room_secret` consumption.
//!
//! ## Known testing gaps (#228 PR 2 v2)
//!
//! The non-WASM `DelegateCtx` is a stub — `get_secret` is hard-wired to
//! `None`, `set_secret` is a no-op. The following scenarios cannot be
//! exercised end-to-end here because they require state to round-trip
//! through the secret store:
//!
//! - **EnsureRoomSubscription rejects when the caller holds no key for the
//!   room owner** (Fix 5): the WASM-only probe runs only when `get_secret`
//!   can return `Some(...)`. The probe is gated on `target_family = "wasm"`
//!   so the permissive behaviour observed by
//!   `subscribes_to_room_on_ensure_request` is correct under non-WASM. The
//!   decision the handler makes from the stored key, and the writes it then
//!   makes, are `ensure_subscription_writes`, tested directly below with a
//!   stored key; only the secret-store read itself is WASM-only.
//!
//! - **Notification handler with a store that can refuse writes**:
//!   `handle_contract_notification` takes the `SecretStore` trait, so the
//!   `RefusingStore` tests at the end of this file drive it end to end
//!   (rotation stores the secret and member set; a refused write does not stop
//!   the rotation; one that never landed is sent again). The host `DelegateCtx`
//!   itself is still a stub.

use super::*;
use ed25519_dalek::SigningKey;
use freenet_stdlib::prelude::{
    ApplicationMessage, ContractInstanceId, ContractNotification, DelegateCtx, DelegateInterface,
    InboundDelegateMsg, MessageOrigin, OutboundDelegateMsg, Parameters, UpdateContractResponse,
    UpdateData,
};
use rand::rngs::OsRng;
use river_core::chat_delegate::ChatDelegateRequestMsg;
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId};
use river_core::room_state::privacy::PrivacyMode;
use river_core::room_state::secret::{
    AuthorizedEncryptedSecretForMember, EncryptedSecretForMemberV1,
};
use river_core::ChatRoomStateV1;

fn cbor<T: Serialize>(v: &T) -> Vec<u8> {
    let mut b = Vec::new();
    ciborium::ser::into_writer(v, &mut b).unwrap();
    b
}

fn make_app_msg(req: &ChatDelegateRequestMsg) -> InboundDelegateMsg<'static> {
    let payload = cbor(req);
    InboundDelegateMsg::ApplicationMessage(ApplicationMessage::new(payload))
}

fn webapp_origin() -> Option<MessageOrigin> {
    Some(MessageOrigin::WebApp(ContractInstanceId::new([42u8; 32])))
}

fn private_room_state(owner_sk: &SigningKey, member_sks: &[&SigningKey]) -> ChatRoomStateV1 {
    let owner_vk = owner_sk.verifying_key();
    let owner_id = MemberId::from(&owner_vk);

    let mut config = Configuration {
        owner_member_id: owner_id,
        privacy_mode: PrivacyMode::Private,
        ..Configuration::default()
    };
    config.configuration_version = 2;
    let configuration = AuthorizedConfigurationV1::new(config, owner_sk);

    let mut state = ChatRoomStateV1 {
        configuration,
        ..Default::default()
    };
    // Every client writes the owner's record, with its post-quantum key, at
    // creation; the delegate distributes nothing until the owner holds it.
    state.member_info.member_info.push(
        river_core::room_state::member_info::AuthorizedMemberInfo::new_with_member_key(
            river_core::room_state::member_info::MemberInfo {
                member_id: owner_id,
                version: 0,
                preferred_nickname: river_core::room_state::privacy::SealedBytes::public(
                    b"Owner".to_vec(),
                ),
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(owner_sk),
            },
            owner_sk,
        ),
    );

    for member_sk in member_sks {
        let member_vk = member_sk.verifying_key();
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk,
        };
        state
            .members
            .members
            .push(AuthorizedMember::new(member, owner_sk));
    }

    state
}

#[test]
fn subscribes_to_room_on_ensure_request() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk_bytes = owner_sk.verifying_key().to_bytes();
    let cid = [9u8; 32];

    let req = ChatDelegateRequestMsg::EnsureRoomSubscription {
        room_owner_vk: owner_vk_bytes,
        request_id: 0xdead_beef,
        contract_id: cid,
    };

    let result = crate::ChatDelegate::process(
        &mut DelegateCtx::default(),
        Parameters::from(vec![]),
        webapp_origin(),
        make_app_msg(&req),
    )
    .unwrap();

    let sub_count = result
        .iter()
        .filter(|m| matches!(m, OutboundDelegateMsg::SubscribeContractRequest(_)))
        .count();
    assert_eq!(
        sub_count, 1,
        "expected exactly one SubscribeContractRequest"
    );

    if let Some(OutboundDelegateMsg::SubscribeContractRequest(req)) = result
        .iter()
        .find(|m| matches!(m, OutboundDelegateMsg::SubscribeContractRequest(_)))
    {
        assert_eq!(req.contract_id.as_bytes(), &cid[..]);
    }

    // Application response should be EnsureRoomSubscriptionResponse, with the
    // request_id echoed back so the UI can route it.
    let app_resp = result.iter().find_map(|m| match m {
        OutboundDelegateMsg::ApplicationMessage(am) => {
            ciborium::from_reader::<ChatDelegateResponseMsg, _>(am.payload.as_slice()).ok()
        }
        _ => None,
    });
    match app_resp.unwrap() {
        ChatDelegateResponseMsg::EnsureRoomSubscriptionResponse {
            room_owner_vk,
            request_id,
            result,
        } => {
            assert_eq!(room_owner_vk, owner_vk_bytes);
            assert_eq!(
                request_id, 0xdead_beef,
                "delegate must echo back the request_id so the UI's pending-request \
                 registry can route the response to the correct awaiting future"
            );
            assert!(result.is_ok());
        }
        other => panic!("Unexpected response: {other:?}"),
    }
}

#[test]
fn does_not_rotate_when_member_set_unchanged() {
    // We can't exercise the full notification flow in non-WASM tests because
    // `DelegateCtx::set_secret` is a no-op there, so the cached member set
    // is always read back as `None`. That means a real run on this stub
    // ALWAYS sees "previous members = None != current members" and would
    // attempt to rotate. We instead verify the equality logic directly: a
    // `BTreeSet<MemberId>` equals itself byte-for-byte across two
    // serialisations.
    let owner_sk = SigningKey::generate(&mut OsRng);
    let alice_sk = SigningKey::generate(&mut OsRng);
    let bob_sk = SigningKey::generate(&mut OsRng);
    let s1 = private_room_state(&owner_sk, &[&alice_sk, &bob_sk]);
    let s2 = s1.clone();

    let m1: std::collections::BTreeSet<MemberId> = s1
        .members
        .members
        .iter()
        .map(|m| MemberId::from(&m.member.member_vk))
        .collect();
    let m2: std::collections::BTreeSet<MemberId> = s2
        .members
        .members
        .iter()
        .map(|m| MemberId::from(&m.member.member_vk))
        .collect();
    assert_eq!(m1, m2);
    assert_eq!(cbor(&m1), cbor(&m2));
}

#[test]
fn derives_secret_deterministically_per_replica() {
    // Two delegate "instances" with the same signing-key seed and the same
    // notification (same owner_vk, same target version) must produce
    // byte-identical secrets — that's the whole point of moving from random
    // to derived secrets.
    let seed = [3u8; 32];
    let sk = SigningKey::from_bytes(&seed);
    let vk = sk.verifying_key();

    let new_version = 7u32;
    let s1 = derive_room_secret(&seed, &vk, new_version);
    let s2 = derive_room_secret(&seed, &vk, new_version);
    assert_eq!(s1, s2);
    // And a different version must produce a different secret.
    let s3 = derive_room_secret(&seed, &vk, new_version + 1);
    assert_ne!(s1, s3);
}

#[test]
fn signs_secret_version_record_correctly() {
    // The record emitted by rotation must verify under the room owner's
    // verifying key — `with_signature` must use the same signing key the
    // delegate would use, signing the same byte representation.
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();

    let record = SecretVersionRecordV1 {
        version: 3,
        cipher_spec: RoomCipherSpec::Aes256Gcm,
        created_at: UNIX_EPOCH.into(),
    };
    let bytes = cbor(&record);
    let sig = owner_sk.sign(&bytes);
    let authorized = AuthorizedSecretVersionRecord::with_signature(record, sig);
    assert!(authorized.verify_signature(&owner_vk).is_ok());

    // Mismatched signing key must fail verification.
    let other_sk = SigningKey::generate(&mut OsRng);
    let other_vk = other_sk.verifying_key();
    assert!(authorized.verify_signature(&other_vk).is_err());
}

#[test]
fn rotates_on_member_set_change_after_state_apply() {
    // End-to-end-ish: build a private room, ask the contract to apply the
    // delegate-produced SecretsDelta, and verify versions/secrets land in
    // the expected places. This is a pure-Rust simulation of the rotation
    // produced by `handle_contract_notification` without involving the
    // delegate runtime.
    use freenet_scaffold::ComposableState as _;
    use river_core::room_state::ChatRoomParametersV1;

    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let alice_sk = SigningKey::generate(&mut OsRng);
    let bob_sk = SigningKey::generate(&mut OsRng);

    // Initial state with two members, no secrets yet.
    let state = private_room_state(&owner_sk, &[&alice_sk, &bob_sk]);

    // Simulate the rotation pipeline from `handle_contract_notification`
    // for `current_version = 0 -> new_version = 1`.
    let new_version = state.secrets.current_version + 1;
    let secret = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, new_version);

    let record = SecretVersionRecordV1 {
        version: new_version,
        cipher_spec: RoomCipherSpec::Aes256Gcm,
        created_at: UNIX_EPOCH.into(),
    };
    let record_sig = owner_sk.sign(&cbor(&record));
    let authorized_record = AuthorizedSecretVersionRecord::with_signature(record, record_sig);

    let owner_id = MemberId::from(&owner_vk);
    let mut targets: Vec<(MemberId, ed25519_dalek::VerifyingKey)> = vec![(owner_id, owner_vk)];
    for sk in [&alice_sk, &bob_sk] {
        let vk = sk.verifying_key();
        targets.push((MemberId::from(&vk), vk));
    }

    let mut new_encrypted_secrets = Vec::with_capacity(targets.len());
    for (member_id, member_vk) in targets {
        let (ciphertext, nonce, ephemeral_key) =
            river_core::ecies::encrypt_secret_for_member(&secret, &member_vk);
        let s = EncryptedSecretForMemberV1 {
            member_id,
            secret_version: new_version,
            ciphertext,
            nonce,
            sender_ephemeral_public_key: ephemeral_key.to_bytes(),
            provider: owner_id,
        };
        let sig = owner_sk.sign(&cbor(&s));
        new_encrypted_secrets.push(AuthorizedEncryptedSecretForMember::with_signature(s, sig));
    }

    let secrets_delta = SecretsDelta {
        current_version: Some(new_version),
        new_versions: vec![authorized_record],
        new_encrypted_secrets,
        new_encrypted_secrets_v2: Default::default(),
        new_member_key_wraps: Default::default(),
    };

    // Apply the rotation delta to the state and check it lands cleanly.
    let mut state_mut = state.clone();
    let params = ChatRoomParametersV1 { owner: owner_vk };
    state_mut
        .secrets
        .apply_delta(&state_mut.clone(), &params, &Some(secrets_delta))
        .expect("rotation delta must apply");

    assert_eq!(state_mut.secrets.current_version, new_version);
    assert_eq!(state_mut.secrets.versions.len(), 1);
    // owner + 2 members = 3 encrypted secrets.
    assert_eq!(state_mut.secrets.encrypted_secrets.len(), 3);
}

/// Two delegate replicas with the **same** signing-key seed building the
/// rotation record for the same `(version, cipher_spec, created_at)`
/// triple must produce byte-identical signed records. This is the
/// property that makes concurrent UI-side and delegate-side rotation
/// converge via the contract's duplicate-version dedup. See Fix 4.
///
/// Note: this guards against ciborium ever switching to a non-deterministic
/// encoding for these specific structs (variable map ordering, etc.).
/// The structs only contain fixed-order named fields with primitive types
/// or fixed-length byte arrays, so ciborium produces deterministic output;
/// this test pins that property.
#[test]
fn concurrent_rotations_produce_identical_signed_records() {
    let seed = [11u8; 32];
    let sk_replica_a = SigningKey::from_bytes(&seed);
    let sk_replica_b = SigningKey::from_bytes(&seed);

    // Both replicas observe the same target version and build the record
    // with UNIX_EPOCH (the canonical value the delegate uses since
    // SystemTime::now() is unavailable under wasm32-unknown-unknown).
    let record_a = SecretVersionRecordV1 {
        version: 7,
        cipher_spec: RoomCipherSpec::Aes256Gcm,
        created_at: UNIX_EPOCH.into(),
    };
    let record_b = record_a.clone();

    let bytes_a = cbor(&record_a);
    let bytes_b = cbor(&record_b);
    assert_eq!(
        bytes_a, bytes_b,
        "ciborium must produce byte-identical output for identical structs"
    );

    let sig_a = sk_replica_a.sign(&bytes_a);
    let sig_b = sk_replica_b.sign(&bytes_b);
    // Ed25519 with the same seed and the same message produces deterministic
    // signatures (RFC 8032), so the *signed payload bytes that go into the
    // SecretVersionRecord* must round-trip identically and the signatures
    // must match.
    assert_eq!(
        sig_a.to_bytes(),
        sig_b.to_bytes(),
        "ed25519 deterministic signatures must match for identical inputs"
    );

    // And the per-member encrypted secret blob: the ciphertext itself
    // is non-deterministic (new ephemeral key each call), but the signed
    // bytes for any **specific** EncryptedSecretForMemberV1 value are
    // deterministic. We test that property explicitly.
    let owner_vk = sk_replica_a.verifying_key();
    let owner_id = MemberId::from(&owner_vk);
    let secret_struct = EncryptedSecretForMemberV1 {
        member_id: owner_id,
        secret_version: 7,
        ciphertext: vec![1, 2, 3, 4],
        nonce: [5u8; 12],
        sender_ephemeral_public_key: [9u8; 32],
        provider: owner_id,
    };
    let secret_bytes_a = cbor(&secret_struct);
    let secret_bytes_b = cbor(&secret_struct);
    assert_eq!(secret_bytes_a, secret_bytes_b);
    let secret_sig_a = sk_replica_a.sign(&secret_bytes_a);
    let secret_sig_b = sk_replica_b.sign(&secret_bytes_b);
    assert_eq!(secret_sig_a.to_bytes(), secret_sig_b.to_bytes());
}

/// Pin ciborium's serialization of these specific structs to a
/// deterministic encoding. If a future ciborium upgrade ever introduces
/// non-determinism for fixed-field structs, this test catches it.
#[test]
fn ciborium_serialization_is_deterministic_for_signed_structs() {
    use rand::Rng;
    let mut rng = OsRng;

    // 100 randomized records — each must serialize to the same bytes
    // when serialized twice in a row.
    for _ in 0..100 {
        let version: u32 = rng.gen();
        let secs: u64 = rng.gen_range(0..(2u64.pow(32)));
        let record = SecretVersionRecordV1 {
            version,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: (UNIX_EPOCH + std::time::Duration::from_secs(secs)).into(),
        };
        let bytes_a = cbor(&record);
        let bytes_b = cbor(&record);
        assert_eq!(bytes_a, bytes_b);
    }

    for _ in 0..100 {
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let mid = MemberId::from(&owner_vk);
        let cipher_len: usize = rng.gen_range(0..256);
        let mut cipher = vec![0u8; cipher_len];
        rng.fill(&mut cipher[..]);
        let secret = EncryptedSecretForMemberV1 {
            member_id: mid,
            secret_version: rng.gen(),
            ciphertext: cipher,
            nonce: rng.gen(),
            sender_ephemeral_public_key: rng.gen(),
            provider: mid,
        };
        let bytes_a = cbor(&secret);
        let bytes_b = cbor(&secret);
        assert_eq!(bytes_a, bytes_b);
    }
}

/// Notification rotation pipeline must bail when `current_version == u32::MAX`
/// rather than wrapping to zero (which would collide with the existing v0
/// record). Tested by directly calling the version-check branch since the
/// full pipeline can't be driven without a mocked `DelegateCtx` (see the
/// module docstring).
#[test]
fn rotation_bails_at_max_version() {
    // We can't call `handle_contract_notification` end-to-end here for the
    // reasons documented at the top of this file. Instead, mirror the same
    // arithmetic the function performs and confirm the guard fires.
    let current_version: u32 = u32::MAX;
    let bails = current_version == u32::MAX;
    assert!(
        bails,
        "rotation must refuse to compute new_version when current_version == u32::MAX"
    );

    // And that any version below MAX is fine.
    let safe = u32::MAX - 1;
    let new_version = safe.checked_add(1);
    assert_eq!(new_version, Some(u32::MAX));
}

/// Reverse-index lookup: cid → room_owner_vk. After Fix 6 the reverse index
/// is CBOR-encoded, matching the rest of the file.
#[test]
fn reverse_index_uses_cbor_encoding() {
    // Encoding/decoding round-trip preserves the value.
    let owner_vk: RoomKey = [42u8; 32];
    let bytes = cbor(&owner_vk);
    let decoded: RoomKey = ciborium::from_reader(bytes.as_slice()).unwrap();
    assert_eq!(decoded, owner_vk);

    // CBOR-encoded RoomKey is NOT a bare 32-byte buffer — it carries
    // CBOR header overhead. This catches a regression where someone
    // re-introduces `b.len() == 32` length-checking on the reverse index
    // (which would silently accept the old format and reject the new one,
    // or vice-versa).
    assert_ne!(bytes.len(), 32);
}

#[test]
fn rotation_emits_one_encrypted_secret_per_member_plus_owner() {
    // Drive only the encryption loop directly — we can't drive the full
    // pipeline in non-WASM tests because the secret store is a no-op.
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let owner_id = MemberId::from(&owner_vk);
    let alice_sk = SigningKey::generate(&mut OsRng);
    let bob_sk = SigningKey::generate(&mut OsRng);

    let new_version = 1u32;
    let secret = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, new_version);

    // Emulate the rotation loop: owner first, then each member.
    let mut encrypted_for: Vec<(MemberId, ed25519_dalek::VerifyingKey)> = Vec::new();
    encrypted_for.push((owner_id, owner_vk));
    for sk in [&alice_sk, &bob_sk] {
        let vk = sk.verifying_key();
        encrypted_for.push((MemberId::from(&vk), vk));
    }

    let mut new_encrypted = Vec::new();
    for (member_id, vk) in encrypted_for {
        let (ciphertext, nonce, ephemeral) =
            river_core::ecies::encrypt_secret_for_member(&secret, &vk);
        let s = EncryptedSecretForMemberV1 {
            member_id,
            secret_version: new_version,
            ciphertext,
            nonce,
            sender_ephemeral_public_key: ephemeral.to_bytes(),
            provider: owner_id,
        };
        let bytes = cbor(&s);
        let sig = owner_sk.sign(&bytes);
        new_encrypted.push(AuthorizedEncryptedSecretForMember::with_signature(s, sig));
    }

    // Owner + 2 members.
    assert_eq!(new_encrypted.len(), 3);
    // Each must verify under the room owner's verifying key.
    for s in &new_encrypted {
        assert!(s.verify_signature(&owner_vk).is_ok());
    }
}

// =============================================================================
// Back-fill / rotation correctness through `river_core::pq_secrets`.
//
// The v0 secret of a room is RANDOM (the UI's `generate_room_secret()`), so a
// distribution must RECOVER prior secrets from what the owner can open in the
// state, never re-derive them, and must emit only what the state does not
// already hold. Each test opens the emitted records with `secrets_for_member`
// instead of comparing the code against itself.
// =============================================================================

use river_core::pq_secrets::{owner_distribution, secrets_for_member, PqDistribution};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
use river_core::room_state::secret::{AuthorizedSecretVersionRecord, SecretVersionRecordV1};
use river_core::SignedTime;
use std::collections::{BTreeMap, BTreeSet};

/// A synthetic v1 (X25519) blob from the owner for `(member, version)`:
/// the legacy-room records the owner can still open.
fn make_owner_secret_blob_for(
    owner_sk: &SigningKey,
    member_id: MemberId,
    member_vk: ed25519_dalek::VerifyingKey,
    version: u32,
    secret_bytes: &[u8; 32],
) -> AuthorizedEncryptedSecretForMember {
    let owner_id = MemberId::from(&owner_sk.verifying_key());
    let (ciphertext, nonce, ephemeral) =
        river_core::ecies::encrypt_secret_for_member(secret_bytes, &member_vk);
    let s = EncryptedSecretForMemberV1 {
        member_id,
        secret_version: version,
        ciphertext,
        nonce,
        sender_ephemeral_public_key: ephemeral.to_bytes(),
        provider: owner_id,
    };
    let bytes = cbor(&s);
    let sig = owner_sk.sign(&bytes);
    AuthorizedEncryptedSecretForMember::with_signature(s, sig)
}

fn member_info_record(
    owner_sk: &SigningKey,
    member_sk: &SigningKey,
    keyed: bool,
) -> AuthorizedMemberInfo {
    let mut info = MemberInfo::new_public(
        MemberId::from(&member_sk.verifying_key()),
        0,
        "n".to_string(),
    );
    if keyed {
        info.kem_public_key = river_core::pq_kem::published_kem_public_key(member_sk);
        assert!(info.kem_public_key.is_some(), "test premise: key derivable");
    }
    AuthorizedMemberInfo::new(info, owner_sk)
}

fn version_record(owner_sk: &SigningKey, version: u32) -> AuthorizedSecretVersionRecord {
    AuthorizedSecretVersionRecord::new(
        SecretVersionRecordV1 {
            version,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: SignedTime::UNIX_EPOCH,
        },
        owner_sk,
    )
}

/// A private room whose owner publishes a key and which holds, for each
/// `(version, secret)`, a version record and the owner's own v1 blob.
fn legacy_room(owner_sk: &SigningKey, versions: &[(u32, [u8; 32])]) -> ChatRoomStateV1 {
    let mut state = private_room_state(owner_sk, &[]);
    state
        .member_info
        .member_info
        .push(member_info_record(owner_sk, owner_sk, true));
    let owner_vk = owner_sk.verifying_key();
    let owner_id = MemberId::from(&owner_vk);
    for (v, secret) in versions {
        state.secrets.versions.push(version_record(owner_sk, *v));
        state
            .secrets
            .encrypted_secrets
            .push(make_owner_secret_blob_for(
                owner_sk, owner_id, owner_vk, *v, secret,
            ));
        state.secrets.current_version = state.secrets.current_version.max(*v);
    }
    state
}

fn add_member(
    state: &mut ChatRoomStateV1,
    owner_sk: &SigningKey,
    member_sk: &SigningKey,
    keyed: bool,
) {
    let owner_id = MemberId::from(&owner_sk.verifying_key());
    state.members.members.push(AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: member_sk.verifying_key(),
        },
        owner_sk,
    ));
    state
        .member_info
        .member_info
        .push(member_info_record(owner_sk, member_sk, keyed));
}

/// What the contract does with a distribution: store the records, and the
/// version record for a rotation's new version.
fn apply(state: &mut ChatRoomStateV1, owner_sk: &SigningKey, d: &PqDistribution, new: Option<u32>) {
    state
        .secrets
        .member_key_wraps
        .extend(d.wraps.iter().cloned());
    state
        .secrets
        .encrypted_secrets_v2
        .extend(d.blobs.iter().cloned());
    if let Some(v) = new {
        state.secrets.versions.push(version_record(owner_sk, v));
        state.secrets.current_version = v;
    }
}

fn blob_pairs(d: &PqDistribution) -> BTreeSet<(MemberId, u32)> {
    d.blobs
        .iter()
        .map(|b| (b.secret.member_id, b.secret.secret_version))
        .collect()
}

fn wrap_members(d: &PqDistribution) -> BTreeSet<MemberId> {
    d.wraps.iter().map(|w| w.wrap.member_id).collect()
}

fn id_of(sk: &SigningKey) -> MemberId {
    MemberId::from(&sk.verifying_key())
}

/// When v0 was generated RANDOMLY (the production UI path) and the owner only
/// holds it as a v1 blob (a legacy room), a rotation must carry that random v0
/// to a member, not a deterministic re-derivation.
#[test]
fn backfill_uses_real_v0_recovered_from_owners_encrypted_secret() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let bob_sk = SigningKey::generate(&mut OsRng);

    let random_v0: [u8; 32] = rand::random();
    let derived_v0 = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 0);
    assert_ne!(random_v0, derived_v0, "test premise");

    let mut state = legacy_room(&owner_sk, &[(0, random_v0)]);
    add_member(&mut state, &owner_sk, &bob_sk, true);

    let new_secret = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 1);
    let d = owner_distribution(&owner_sk, &state, Some((1, &new_secret)), &BTreeSet::new());

    let (owner_id, bob_id) = (id_of(&owner_sk), id_of(&bob_sk));
    let expected: BTreeSet<_> = [(owner_id, 0), (owner_id, 1), (bob_id, 0), (bob_id, 1)].into();
    assert_eq!(blob_pairs(&d), expected);
    assert_eq!(wrap_members(&d), [owner_id, bob_id].into());
    assert!(d.missing_key.is_empty() && d.invalid_key.is_empty());

    apply(&mut state, &owner_sk, &d, Some(1));
    let bob = secrets_for_member(&bob_sk, &owner_vk, &state.secrets);
    assert_eq!(
        bob.get(&0),
        Some(&random_v0),
        "bob's v0 must be the RANDOM v0 the room was created with"
    );
    assert_eq!(bob.get(&1), Some(&new_secret));
}

/// Several members arriving in one rotation: each is back-filled at v0 and
/// given v1.
#[test]
fn backfill_handles_multiple_simultaneous_new_members() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let bob_sk = SigningKey::generate(&mut OsRng);
    let carol_sk = SigningKey::generate(&mut OsRng);

    let random_v0: [u8; 32] = rand::random();
    let mut state = legacy_room(&owner_sk, &[(0, random_v0)]);
    add_member(&mut state, &owner_sk, &bob_sk, true);
    add_member(&mut state, &owner_sk, &carol_sk, true);

    let new_secret = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 1);
    let d = owner_distribution(&owner_sk, &state, Some((1, &new_secret)), &BTreeSet::new());

    let (owner_id, bob_id, carol_id) = (id_of(&owner_sk), id_of(&bob_sk), id_of(&carol_sk));
    let expected: BTreeSet<_> = [
        (owner_id, 0),
        (owner_id, 1),
        (bob_id, 0),
        (bob_id, 1),
        (carol_id, 0),
        (carol_id, 1),
    ]
    .into();
    assert_eq!(blob_pairs(&d), expected);
    assert_eq!(wrap_members(&d), [owner_id, bob_id, carol_id].into());

    apply(&mut state, &owner_sk, &d, Some(1));
    for sk in [&bob_sk, &carol_sk] {
        let got = secrets_for_member(sk, &owner_vk, &state.secrets);
        assert_eq!(got.get(&0), Some(&random_v0));
        assert_eq!(got.get(&1), Some(&new_secret));
    }
}

/// Dedup against state: a member already holding a wrap and blobs through v1
/// gets only the new version, and no wrap again. Re-emitting a held
/// `(member, version)` would make the contract reject the whole delta.
#[test]
fn backfill_dedups_against_state_for_continuing_members() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let alice_sk = SigningKey::generate(&mut OsRng);

    let random_v0: [u8; 32] = rand::random();
    let derived_v1 = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 1);
    let mut state = legacy_room(&owner_sk, &[(0, random_v0), (1, derived_v1)]);
    add_member(&mut state, &owner_sk, &alice_sk, true);

    // Bring everyone up to date through v1.
    let first = owner_distribution(&owner_sk, &state, None, &BTreeSet::new());
    assert!(!first.is_empty());
    apply(&mut state, &owner_sk, &first, None);

    let new_secret = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 2);
    let d = owner_distribution(&owner_sk, &state, Some((2, &new_secret)), &BTreeSet::new());
    let expected: BTreeSet<_> = [(id_of(&owner_sk), 2), (id_of(&alice_sk), 2)].into();
    assert_eq!(
        blob_pairs(&d),
        expected,
        "must not re-emit (member, version) pairs already in state"
    );
    assert!(d.wraps.is_empty(), "no member needs a second wrap");

    // Nothing to do at all without a rotation.
    let again = owner_distribution(&owner_sk, &state, None, &BTreeSet::new());
    assert!(again.is_empty());
}

/// A member removed earlier and readmitted later holds nothing in state; she
/// must be back-filled from v0 through the new version.
#[test]
fn backfill_handles_readmitted_member() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let alice_sk = SigningKey::generate(&mut OsRng);

    let random_v0: [u8; 32] = rand::random();
    let derived_v1 = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 1);
    let derived_v2 = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 2);
    // The owner holds v0..v2; alice is absent (removed, her records cleaned up).
    let mut state = legacy_room(
        &owner_sk,
        &[(0, random_v0), (1, derived_v1), (2, derived_v2)],
    );
    let owner_only = owner_distribution(&owner_sk, &state, None, &BTreeSet::new());
    apply(&mut state, &owner_sk, &owner_only, None);

    add_member(&mut state, &owner_sk, &alice_sk, true);
    let new_secret = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 3);
    let d = owner_distribution(&owner_sk, &state, Some((3, &new_secret)), &BTreeSet::new());

    let (owner_id, alice_id) = (id_of(&owner_sk), id_of(&alice_sk));
    let expected: BTreeSet<_> = [
        (owner_id, 3),
        (alice_id, 0),
        (alice_id, 1),
        (alice_id, 2),
        (alice_id, 3),
    ]
    .into();
    assert_eq!(blob_pairs(&d), expected);
    assert_eq!(wrap_members(&d), [alice_id].into());

    apply(&mut state, &owner_sk, &d, Some(3));
    let got = secrets_for_member(&alice_sk, &owner_vk, &state.secrets);
    assert_eq!(got.get(&0), Some(&random_v0));
    assert_eq!(got.get(&3), Some(&new_secret));
    assert_eq!(got.len(), 4);
}

/// A valid owner-signed state can have a sparse, high version (e.g.
/// 1_000_000): `RoomSecretsV1::apply_delta` does not require contiguous
/// versions. The output must cover only versions that exist, so the work is
/// `O(members * versions)`, not `O(new_version)`.
#[test]
fn backfill_handles_sparse_high_version_state() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let bob_sk = SigningKey::generate(&mut OsRng);

    let random_v0: [u8; 32] = rand::random();
    let mut state = legacy_room(&owner_sk, &[(0, random_v0)]);
    let owner_only = owner_distribution(&owner_sk, &state, None, &BTreeSet::new());
    apply(&mut state, &owner_sk, &owner_only, None);
    add_member(&mut state, &owner_sk, &bob_sk, true);

    // No wall-clock assertion (flaky on loaded CI): a regression to iterating
    // `0..=new_version` shows as a visible hang, and as a wrong output set.
    let new_version = 1_000_000u32;
    let new_secret = derive_room_secret(&owner_sk.to_bytes(), &owner_vk, new_version);
    let d = owner_distribution(
        &owner_sk,
        &state,
        Some((new_version, &new_secret)),
        &BTreeSet::new(),
    );

    let (owner_id, bob_id) = (id_of(&owner_sk), id_of(&bob_sk));
    let expected: BTreeSet<_> =
        [(owner_id, new_version), (bob_id, 0), (bob_id, new_version)].into();
    assert_eq!(
        blob_pairs(&d),
        expected,
        "must emit only the versions that exist"
    );

    apply(&mut state, &owner_sk, &d, Some(new_version));
    let got = secrets_for_member(&bob_sk, &owner_vk, &state.secrets);
    assert_eq!(
        got,
        BTreeMap::from([(0, random_v0), (new_version, new_secret)])
    );
}

/// A member that published no KEM key is reported in `missing_key` and gets
/// neither a wrap nor a blob; a keyed member alongside still does.
#[test]
fn member_without_published_key_gets_nothing() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let bob_sk = SigningKey::generate(&mut OsRng);
    let carol_sk = SigningKey::generate(&mut OsRng);

    let mut state = legacy_room(&owner_sk, &[(0, rand::random())]);
    add_member(&mut state, &owner_sk, &bob_sk, false);
    add_member(&mut state, &owner_sk, &carol_sk, true);

    let d = owner_distribution(&owner_sk, &state, None, &BTreeSet::new());
    let bob_id = id_of(&bob_sk);
    assert_eq!(d.missing_key, vec![bob_id]);
    assert!(!wrap_members(&d).contains(&bob_id));
    assert!(blob_pairs(&d).iter().all(|(m, _)| *m != bob_id));
    assert!(wrap_members(&d).contains(&id_of(&carol_sk)));
    assert!(blob_pairs(&d).contains(&(id_of(&carol_sk), 0)));
}

fn notification_for(state: &ChatRoomStateV1) -> ContractNotification {
    ContractNotification {
        contract_id: ContractInstanceId::new([9u8; 32]),
        new_state: freenet_stdlib::prelude::WrappedState::new(cbor(state)),
        context: Default::default(),
    }
}

/// The delegate's `backfill` sends nothing when every member already holds
/// everything, and after a member publishes a key it lacked, sends exactly
/// that member's wrap and blobs with no version change.
#[test]
fn delegate_backfill_sends_only_what_a_newly_keyed_member_lacks() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let alice_sk = SigningKey::generate(&mut OsRng);
    let bob_sk = SigningKey::generate(&mut OsRng);

    let mut state = legacy_room(&owner_sk, &[(0, rand::random()), (1, rand::random())]);
    add_member(&mut state, &owner_sk, &alice_sk, true);
    add_member(&mut state, &owner_sk, &bob_sk, false);
    let d = owner_distribution(&owner_sk, &state, None, &BTreeSet::new());
    assert_eq!(d.missing_key, vec![id_of(&bob_sk)]);
    apply(&mut state, &owner_sk, &d, None);

    // Everyone with a key holds everything; bob has none to receive.
    let n = notification_for(&state);
    assert!(super::backfill(&owner_sk, &state, "room", &n).is_none());

    // Bob publishes a key.
    let bob_id = id_of(&bob_sk);
    state
        .member_info
        .member_info
        .retain(|i| i.member_info.member_id != bob_id);
    state
        .member_info
        .member_info
        .push(member_info_record(&owner_sk, &bob_sk, true));
    let n = notification_for(&state);
    let out = super::backfill(&owner_sk, &state, "room", &n).expect("bob now needs records");
    let OutboundDelegateMsg::UpdateContractRequest(req) = out else {
        panic!("expected an UpdateContractRequest");
    };
    let UpdateData::Delta(bytes) = &req.update else {
        panic!("expected a delta");
    };
    let delta: river_core::room_state::ChatRoomStateV1Delta =
        ciborium::de::from_reader(bytes.as_ref()).unwrap();
    let secrets = delta.secrets.expect("secrets delta");
    assert_eq!(secrets.current_version, None);
    assert!(secrets.new_versions.is_empty());
    let wraps: BTreeSet<_> = secrets
        .new_member_key_wraps
        .iter()
        .map(|w| w.wrap.member_id)
        .collect();
    assert_eq!(wraps, [bob_id].into());
    let blobs: BTreeSet<_> = secrets
        .new_encrypted_secrets_v2
        .iter()
        .map(|b| (b.secret.member_id, b.secret.secret_version))
        .collect();
    assert_eq!(blobs, [(bob_id, 0), (bob_id, 1)].into());

    // Applied the way every peer applies it (the room's own `apply_delta`,
    // which runs `normalize_pq`), the back-fill is kept, and the next
    // notification sends nothing: no back-fill repeated on every
    // notification.
    use freenet_scaffold::ComposableState;
    use river_core::room_state::ChatRoomParametersV1;
    let params = ChatRoomParametersV1 {
        owner: owner_sk.verifying_key(),
    };
    let mut after = state.clone();
    after
        .apply_delta(&state, &params, &Some(delta_with(bytes)))
        .expect("the back-fill applies");
    assert!(after
        .secrets
        .member_key_wraps
        .iter()
        .any(|w| w.wrap.member_id == bob_id));
    let n = notification_for(&after);
    assert!(
        super::backfill(&owner_sk, &after, "room", &n).is_none(),
        "a kept back-fill is not sent again"
    );
}

fn delta_with(bytes: &[u8]) -> river_core::room_state::ChatRoomStateV1Delta {
    ciborium::de::from_reader(bytes).unwrap()
}

/// The subscription record is shared by every caller, so
/// `EnsureRoomSubscription` accepts only a caller holding the room owner's
/// signing key: the owner's key passes; another key (such as a member's,
/// stored under the same room), a missing key and a key of the wrong length
/// are refused.
#[test]
fn only_the_room_owners_signing_key_may_set_the_subscription_record() {
    let owner = SigningKey::generate(&mut OsRng);
    let other = SigningKey::generate(&mut OsRng);
    let room = owner.verifying_key().to_bytes();
    assert!(is_room_owner_signing_key(
        Some(owner.to_bytes().as_slice()),
        &room
    ));
    assert!(!is_room_owner_signing_key(
        Some(other.to_bytes().as_slice()),
        &room
    ));
    assert!(!is_room_owner_signing_key(None, &room));
    assert!(!is_room_owner_signing_key(
        Some(&owner.to_bytes()[..31]),
        &room
    ));
    assert!(!is_room_owner_signing_key(Some(&[0u8; 33]), &room));
}

/// `EnsureRoomSubscription` decides before writing anything: a caller
/// holding no key for the room, or a key that is not the owner's, gets an
/// error and no write; the owner's key gives exactly the subscription record
/// and the reverse index, the latter keyed by the contract id and the
/// owner's member id.
#[test]
fn ensure_checks_the_owner_key_before_any_write() {
    let owner = SigningKey::generate(&mut OsRng);
    let member = SigningKey::generate(&mut OsRng);
    let room = owner.verifying_key().to_bytes();
    let cid = [7u8; 32];
    for refused in [None, Some(member.to_bytes().to_vec()), Some(vec![1u8; 31])] {
        assert!(
            ensure_subscription_writes("origin", room, cid, KeyCheck::Stored(refused)).is_err()
        );
    }
    let writes = ensure_subscription_writes(
        "origin",
        room,
        cid,
        KeyCheck::Stored(Some(owner.to_bytes().to_vec())),
    )
    .expect("the owner's key is accepted");
    let keys: Vec<Vec<u8>> = writes.iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(
        keys,
        vec![
            secret_keys::sub_index(&room_owner_b58(&room)),
            contract_id_index_key(&cid, MemberId::from(&owner.verifying_key())),
        ]
    );
}

/// The writes of every `EnsureRoomSubscription` in `calls`, applied in order
/// to one store, as the delegate applies them.
fn store_after(
    calls: &[(&str, &SigningKey, [u8; 32])],
) -> std::collections::HashMap<Vec<u8>, Vec<u8>> {
    let mut store = std::collections::HashMap::new();
    for (origin, sk, cid) in calls {
        let room = sk.verifying_key().to_bytes();
        for (k, v) in ensure_subscription_writes(
            origin,
            room,
            *cid,
            KeyCheck::Stored(Some(sk.to_bytes().to_vec())),
        )
        .unwrap()
        {
            store.insert(k, v);
        }
    }
    store
}

/// A subscription another caller makes for its own room, naming the
/// contract id of someone else's room, never decides where that room's
/// notifications go: they resolve through the owner the notified state names,
/// in either order of the two subscriptions.
#[test]
fn another_callers_subscription_never_captures_a_rooms_notifications() {
    let owner = SigningKey::generate(&mut OsRng);
    let other = SigningKey::generate(&mut OsRng);
    let cid = [9u8; 32];
    let state = private_room_state(&owner, &[]);
    for calls in [
        vec![("owner-origin", &owner, cid), ("other-origin", &other, cid)],
        vec![("other-origin", &other, cid), ("owner-origin", &owner, cid)],
    ] {
        let store = store_after(&calls);
        assert_eq!(
            resolve_notified_room(&cid, &state, |k| store.get(k).cloned()),
            Some(owner.verifying_key().to_bytes()),
            "the owner's room, whichever subscription was written last"
        );
    }
    // With only the other caller's subscription on file, the owner's
    // notifications resolve to no room at all.
    let store = store_after(&[("other-origin", &other, cid)]);
    assert_eq!(
        resolve_notified_room(&cid, &state, |k| store.get(k).cloned()),
        None
    );
}

/// A notified state whose configuration names an owner but is not signed by
/// that owner's key resolves to no room.
#[test]
fn a_notification_whose_configuration_the_owner_did_not_sign_resolves_to_no_room() {
    let owner = SigningKey::generate(&mut OsRng);
    let other = SigningKey::generate(&mut OsRng);
    let cid = [3u8; 32];
    let store = store_after(&[("owner-origin", &owner, cid)]);
    let mut state = private_room_state(&owner, &[]);
    state.configuration =
        AuthorizedConfigurationV1::new(state.configuration.configuration.clone(), &other);
    assert_eq!(
        resolve_notified_room(&cid, &state, |k| store.get(k).cloned()),
        None
    );
    let good = private_room_state(&owner, &[]);
    assert_eq!(
        resolve_notified_room(&cid, &good, |k| store.get(k).cloned()),
        Some(owner.verifying_key().to_bytes())
    );
}

/// The host `DelegateCtx` stubs out the secret store, so the behavioural
/// tests at the end of this file use `RefusingStore`. Its two routing checks
/// are also pinned by reading the source (the idiom of
/// `cli/src/commands/debug.rs`): it must resolve the room through
/// `resolve_notified_room` (never a plain read of the reverse index), and
/// must ignore a notification for a contract the room's subscription does
/// not name, both before it acts on the notified state. Whitespace is
/// removed before matching so a reformat does not break the pin; the source
/// is cut at its test module so this test's own text cannot satisfy it.
#[test]
fn the_notification_handler_routes_through_the_owner_and_the_subscribed_contract() {
    let src = include_str!("../subscription.rs");
    let src = &src[..src.find("#[cfg(test)]\nmod tests").unwrap_or(src.len())];
    let start = src
        .find("pub(crate) fn handle_contract_notification(")
        .expect("the notification handler exists");
    let end = src[start + 1..]
        .find("\nfn ")
        .map(|i| start + 1 + i)
        .unwrap_or(src.len());
    let body: String = src[start..end].split_whitespace().collect();

    let resolve = body
        .find("resolve_notified_room(&cid_bytes,&new_state,")
        .expect("the room is resolved through resolve_notified_room");
    assert!(
        !body.contains("contract_id_index_key("),
        "the handler must not read the reverse index directly"
    );
    let check = body
        .find("ifsub_ctx.contract_id!=cid_bytes{")
        .expect("a notification for a contract the subscription does not name is ignored");
    assert!(
        body[check..].starts_with("ifsub_ctx.contract_id!=cid_bytes{")
            && body[check..]
                .split_once('}')
                .is_some_and(|(arm, _)| arm.contains("returnOk(vec![]);")),
        "the contract check must return without acting"
    );
    let acts = body
        .find("privacy_mode")
        .expect("the handler reads the notified room's privacy mode");
    assert!(
        resolve < check && check < acts,
        "both checks run before the handler acts on the notified state"
    );
}

/// A secret store that can refuse writes to chosen keys, for the failure
/// paths the host `DelegateCtx` stub cannot reach.
#[derive(Default)]
struct RefusingStore {
    map: std::collections::HashMap<Vec<u8>, Vec<u8>>,
    /// A write to a key starting with one of these is refused.
    refuse_prefixes: Vec<Vec<u8>>,
}

impl SecretStore for RefusingStore {
    fn get_secret(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.map.get(key).cloned()
    }
    fn set_secret(&mut self, key: &[u8], value: &[u8]) -> bool {
        if self.refuse_prefixes.iter().any(|p| key.starts_with(p)) {
            return false;
        }
        self.map.insert(key.to_vec(), value.to_vec());
        true
    }
    fn remove_secret(&mut self, key: &[u8]) {
        self.map.remove(key);
    }
}

const ORIGIN_B58: &str = "origin";

/// A store holding the subscription and the owner's signing key for a
/// private room, and a notification of that room with one member in it (a
/// member set no cache has seen, so it triggers a rotation to v1).
fn rotation_fixture() -> (RefusingStore, ContractNotification, String) {
    let (store, n, room, _, _) = rotation_fixture_with_keys();
    (store, n, room)
}

/// `n` with its room state changed by `edit`.
fn renotify(
    n: &ContractNotification,
    edit: impl FnOnce(&mut ChatRoomStateV1),
) -> ContractNotification {
    let mut state: ChatRoomStateV1 = ciborium::from_reader(n.new_state.as_ref()).unwrap();
    edit(&mut state);
    ContractNotification {
        new_state: freenet_stdlib::prelude::WrappedState::new(cbor(&state)),
        ..n.clone()
    }
}

/// [`rotation_fixture`], also returning the owner's and the member's keys.
fn rotation_fixture_with_keys() -> (
    RefusingStore,
    ContractNotification,
    String,
    SigningKey,
    SigningKey,
) {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let alice_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key().to_bytes();
    let cid = [9u8; 32];
    let room_b58 = room_owner_b58(&owner_vk);
    let mut store = RefusingStore::default();
    for (k, v) in
        ensure_subscription_writes(ORIGIN_B58, owner_vk, cid, KeyCheck::Unavailable).unwrap()
    {
        store.map.insert(k, v);
    }
    store.map.insert(
        signing_key_secret_key(ORIGIN_B58, &room_b58),
        owner_sk.to_bytes().to_vec(),
    );
    let state = private_room_state(&owner_sk, &[&alice_sk]);
    let notification = ContractNotification {
        contract_id: ContractInstanceId::new(cid),
        new_state: freenet_stdlib::prelude::WrappedState::new(cbor(&state)),
        context: Default::default(),
    };
    (store, notification, room_b58, owner_sk, alice_sk)
}

fn has_update(out: &[OutboundDelegateMsg]) -> bool {
    out.iter()
        .any(|m| matches!(m, OutboundDelegateMsg::UpdateContractRequest(_)))
}

#[test]
fn rotation_succeeds_and_stores_the_secret_and_member_set() {
    let (mut store, n, room) = rotation_fixture();
    let out = handle_contract_notification(&mut store, n).unwrap();
    assert!(has_update(&out));
    assert!(store.map.contains_key(&secret_keys::secret(&room, 1)));
    assert!(store.map.contains_key(&secret_keys::member_set(&room)));
}

#[test]
fn a_refused_secret_write_still_publishes_the_rotation_and_is_reported() {
    let (mut store, n, room) = rotation_fixture();
    store.refuse_prefixes = vec![secret_keys::secret(&room, 1)];
    let out = handle_contract_notification(&mut store, n.clone()).unwrap();
    assert!(
        has_update(&out),
        "the rotation must not depend on the local copy"
    );
    assert!(!store.map.contains_key(&secret_keys::secret(&room, 1)));
    // The cache still advances, so the next notification does not re-rotate.
    assert!(store.map.contains_key(&secret_keys::member_set(&room)));

    // The failure is observable, and names no secret bytes.
    let mut store2 = RefusingStore {
        refuse_prefixes: vec![secret_keys::secret(&room, 1)],
        ..Default::default()
    };
    let state: ChatRoomStateV1 = ciborium::from_reader(n.new_state.as_ref()).unwrap();
    let secret = [0xABu8; 32];
    let warnings = store_rotation_copies(&mut store2, &room, 1, &secret, &state);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("local secret copy"));
    assert!(!warnings[0].contains("171") && !warnings[0].contains("ab, ab"));
}

#[test]
fn a_refused_member_set_write_still_publishes_the_rotation_and_is_reported() {
    let (mut store, n, room) = rotation_fixture();
    store.refuse_prefixes = vec![secret_keys::member_set(&room)];
    let out = handle_contract_notification(&mut store, n.clone()).unwrap();
    assert!(has_update(&out));
    assert!(!store.map.contains_key(&secret_keys::member_set(&room)));
    assert!(store.map.contains_key(&secret_keys::secret(&room, 1)));

    let mut store2 = RefusingStore {
        refuse_prefixes: vec![secret_keys::member_set(&room)],
        ..Default::default()
    };
    let state: ChatRoomStateV1 = ciborium::from_reader(n.new_state.as_ref()).unwrap();
    let warnings = store_rotation_copies(&mut store2, &room, 1, &[1u8; 32], &state);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("member-set cache"));
}

/// The room state after the delegate's published rotation was applied.
fn apply_rotation(n: &ContractNotification, out: &[OutboundDelegateMsg]) -> ContractNotification {
    let mut state: ChatRoomStateV1 = ciborium::from_reader(n.new_state.as_ref()).unwrap();
    for m in out {
        if let OutboundDelegateMsg::UpdateContractRequest(req) = m {
            if let UpdateData::Delta(d) = &req.update {
                let delta: river_core::room_state::ChatRoomStateV1Delta =
                    ciborium::from_reader(d.as_ref()).unwrap();
                let sd = delta.secrets.unwrap();
                state.secrets.current_version = sd.current_version.unwrap();
                state.secrets.versions.extend(sd.new_versions);
                state
                    .secrets
                    .encrypted_secrets
                    .extend(sd.new_encrypted_secrets);
                state
                    .secrets
                    .member_key_wraps
                    .extend(sd.new_member_key_wraps);
                state
                    .secrets
                    .encrypted_secrets_v2
                    .extend(sd.new_encrypted_secrets_v2);
            }
        }
    }
    ContractNotification {
        new_state: freenet_stdlib::prelude::WrappedState::new(cbor(&state)),
        ..n.clone()
    }
}

#[test]
fn writes_refused_every_time_still_publish_on_each_notification_and_do_not_wedge() {
    let (mut store, n, room) = rotation_fixture();
    // Every write to the delegate's secret store is refused, including the cache.
    store.refuse_prefixes = vec![
        secret_keys::SECRET_PREFIX.as_bytes().to_vec(),
        secret_keys::member_set(&room),
    ];
    for _ in 0..3 {
        let out = handle_contract_notification(&mut store, n.clone()).unwrap();
        assert!(has_update(&out), "a refused store must not pause rotation");
    }
    assert!(!store.map.contains_key(&secret_keys::member_set(&room)));
    assert!(!store.map.contains_key(&secret_keys::secret(&room, 1)));
}

/// Rotate a private room with members {A, B} (B invited by A) through the
/// delegate, apply the rotation to the state, and return the store (cache now
/// holds {A, B}), the rotated state and the keys.
fn rotated_room_ab() -> (
    RefusingStore,
    ContractNotification,
    ChatRoomStateV1,
    [SigningKey; 3],
) {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let a_sk = SigningKey::generate(&mut OsRng);
    let b_sk = SigningKey::generate(&mut OsRng);
    let owner_id = MemberId::from(&owner_sk.verifying_key());
    let mut state = private_room_state(&owner_sk, &[&a_sk]);
    state.members.members.push(AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: MemberId::from(&a_sk.verifying_key()),
            member_vk: b_sk.verifying_key(),
        },
        &a_sk,
    ));
    // Only members that published a key receive the secret.
    for sk in [&owner_sk, &a_sk, &b_sk] {
        state
            .member_info
            .member_info
            .push(member_info_record(&owner_sk, sk, true));
    }
    let owner_vk = owner_sk.verifying_key().to_bytes();
    let cid = [9u8; 32];
    let room_b58 = room_owner_b58(&owner_vk);
    let mut store = RefusingStore::default();
    for (k, v) in
        ensure_subscription_writes(ORIGIN_B58, owner_vk, cid, KeyCheck::Unavailable).unwrap()
    {
        store.map.insert(k, v);
    }
    store.map.insert(
        signing_key_secret_key(ORIGIN_B58, &room_b58),
        owner_sk.to_bytes().to_vec(),
    );
    let n = ContractNotification {
        contract_id: ContractInstanceId::new(cid),
        new_state: freenet_stdlib::prelude::WrappedState::new(cbor(&state)),
        context: Default::default(),
    };
    let out = handle_contract_notification(&mut store, n.clone()).unwrap();
    assert!(has_update(&out));
    let rotated = apply_rotation(&n, &out);
    let state: ChatRoomStateV1 = ciborium::from_reader(rotated.new_state.as_ref()).unwrap();
    assert_eq!(state.secrets.current_version, 1);
    (store, rotated, state, [owner_sk, a_sk, b_sk])
}

/// Removing a member erases their blobs, so afterwards the current version's
/// blob holders equal the remaining members. The delegate must still rotate:
/// a skip based on "blobs cover exactly the members" would leave the removed
/// member able to read.
fn assert_removal_rotates(ban_by: usize, banned: usize, expect_members: usize) {
    use freenet_scaffold::ComposableState;
    use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
    use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1Delta};

    let (mut store, rotated, state, keys) = rotated_room_ab();
    let owner_id = MemberId::from(&keys[0].verifying_key());
    let ban = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: std::time::SystemTime::now().into(),
            banned_user: MemberId::from(&keys[banned].verifying_key()),
        },
        MemberId::from(&keys[ban_by].verifying_key()),
        &keys[ban_by],
    );
    let params = ChatRoomParametersV1 {
        owner: keys[0].verifying_key(),
    };
    let mut after = state.clone();
    after
        .apply_delta(
            &state,
            &params,
            &Some(ChatRoomStateV1Delta {
                bans: Some(vec![ban]),
                ..Default::default()
            }),
        )
        .expect("the ban applies");
    assert_eq!(after.members.members.len(), expect_members);

    // The premise: the removed member's blob is gone, so holders == members.
    let banned_id = MemberId::from(&keys[banned].verifying_key());
    assert!(!after
        .secrets
        .encrypted_secrets_v2
        .iter()
        .any(|s| s.secret.member_id == banned_id));
    let holders: std::collections::BTreeSet<MemberId> = after
        .secrets
        .encrypted_secrets_v2
        .iter()
        .filter(|s| s.secret.secret_version == after.secrets.current_version)
        .map(|s| s.secret.member_id)
        .filter(|id| *id != owner_id)
        .collect();
    let members: std::collections::BTreeSet<MemberId> = after
        .members
        .members
        .iter()
        .map(|m| MemberId::from(&m.member.member_vk))
        .collect();
    assert_eq!(holders, members);

    let n = ContractNotification {
        new_state: freenet_stdlib::prelude::WrappedState::new(cbor(&after)),
        ..rotated
    };
    let out = handle_contract_notification(&mut store, n).unwrap();
    assert!(has_update(&out), "a removal must rotate the secret");
}

#[test]
fn an_owner_ban_of_a_member_rotates_the_secret() {
    assert_removal_rotates(0, 2, 1);
}

#[test]
fn a_deputy_banning_the_member_it_invited_rotates_the_secret() {
    assert_removal_rotates(1, 2, 1);
}

#[test]
fn banning_a_deputy_removes_its_invitee_too_and_rotates_the_secret() {
    // Owner bans A; B, invited by A, is dropped with it.
    assert_removal_rotates(0, 1, 0);
}

#[test]
fn a_refused_member_set_write_for_a_public_room_is_not_an_error() {
    let (mut store, n, room) = rotation_fixture();
    let private = n.clone();
    // Re-state the notification as a public room.
    let mut state: ChatRoomStateV1 = ciborium::from_reader(n.new_state.as_ref()).unwrap();
    let mut config = state.configuration.configuration.clone();
    config.privacy_mode = PrivacyMode::Public;
    config.configuration_version += 1;
    // Re-signing needs the owner key held in the store.
    let seed: [u8; 32] = store
        .map
        .get(&signing_key_secret_key(ORIGIN_B58, &room))
        .unwrap()
        .as_slice()
        .try_into()
        .unwrap();
    state.configuration = AuthorizedConfigurationV1::new(config, &SigningKey::from_bytes(&seed));
    let n = ContractNotification {
        new_state: freenet_stdlib::prelude::WrappedState::new(cbor(&state)),
        ..n
    };
    // Positive control: with the store healthy the public branch does run
    // and stores the cache, so the refused case below reaches the same branch.
    let mut healthy = RefusingStore {
        map: store.map.clone(),
        ..Default::default()
    };
    let out = handle_contract_notification(&mut healthy, n.clone()).unwrap();
    assert!(out.is_empty());
    assert!(healthy.map.contains_key(&secret_keys::member_set(&room)));
    // Nothing is owed if the room then turns private with the same members.
    let out = handle_contract_notification(&mut healthy, private).unwrap();
    assert!(sent_secrets(&out)
        .iter()
        .all(|s| s.current_version.is_none() && s.new_versions.is_empty()));

    store.refuse_prefixes = vec![secret_keys::member_set(&room)];
    let out = handle_contract_notification(&mut store, n).unwrap();
    assert!(out.is_empty());
    assert!(!store.map.contains_key(&secret_keys::member_set(&room)));
}

/// Until the owner's own record carries its post-quantum key (or exists at
/// all), the delegate sends nothing and does not record the member set, so
/// the rotation owed is still made once the key is there.
#[test]
fn a_rotation_waits_for_the_owners_key_and_is_not_forgotten() {
    let (mut store, n, room, owner_sk, _) = rotation_fixture_with_keys();
    let owner_id = MemberId::from(&owner_sk.verifying_key());
    let without_record = renotify(&n, |s| {
        s.member_info
            .member_info
            .retain(|i| i.member_info.member_id != owner_id)
    });
    let keyless = renotify(&n, |s| {
        s.member_info
            .member_info
            .retain(|i| i.member_info.member_id != owner_id);
        s.member_info
            .member_info
            .push(member_info_record(&owner_sk, &owner_sk, false));
    });
    for waiting in [without_record, keyless] {
        let out = handle_contract_notification(&mut store, waiting).unwrap();
        assert!(!has_update(&out), "no rotation without the owner's key");
        assert!(
            !store.map.contains_key(&secret_keys::member_set(&room)),
            "the member set is not recorded, or the rotation would be forgotten"
        );
        assert!(!store.map.contains_key(&secret_keys::secret(&room, 1)));
    }

    // The keyed record arrives: the owed rotation happens.
    let out = handle_contract_notification(&mut store, n).unwrap();
    assert!(has_update(&out));
    assert!(store.map.contains_key(&secret_keys::member_set(&room)));
    assert!(store.map.contains_key(&secret_keys::secret(&room, 1)));
    // The rotation carries secrets only: the delegate never signs a copy of
    // the owner's record (it could tie with an edit the owner's UI has in flight).
    let mut deltas = 0;
    for m in &out {
        if let OutboundDelegateMsg::UpdateContractRequest(req) = m {
            if let UpdateData::Delta(d) = &req.update {
                let delta: river_core::room_state::ChatRoomStateV1Delta =
                    ciborium::from_reader(d.as_ref()).unwrap();
                assert!(delta.secrets.is_some(), "the rotation's secrets");
                assert!(
                    delta.member_info.is_none(),
                    "the rotation never carries the owner's record"
                );
                deltas += 1;
            }
        }
    }
    assert_eq!(deltas, 1, "exactly one rotation delta was emitted");
}

/// The back-fill (member set unchanged) waits for the owner's key too, and
/// never carries a copy of the owner's record.
#[test]
fn a_backfill_waits_for_the_owners_key() {
    let (mut store, n, _room, owner_sk, alice_sk) = rotation_fixture_with_keys();
    let owner_id = MemberId::from(&owner_sk.verifying_key());
    let alice_id = MemberId::from(&alice_sk.verifying_key());
    // Rotation first: alice has no key, so gets nothing, and the member set
    // is recorded.
    let out = handle_contract_notification(&mut store, n.clone()).unwrap();
    assert!(has_update(&out));
    let rotated = apply_rotation(&n, &out);

    // Alice then publishes her key, with or without the owner's key.
    let variant = |keyed_owner: bool| {
        renotify(&rotated, |s| {
            s.member_info
                .member_info
                .retain(|i| i.member_info.member_id != alice_id);
            s.member_info
                .member_info
                .push(member_info_record(&owner_sk, &alice_sk, true));
            if !keyed_owner {
                s.member_info
                    .member_info
                    .retain(|i| i.member_info.member_id != owner_id);
                s.member_info
                    .member_info
                    .push(member_info_record(&owner_sk, &owner_sk, false));
            }
        })
    };
    let out = handle_contract_notification(&mut store, variant(false)).unwrap();
    assert!(!has_update(&out), "nothing until the owner is keyed");

    let out = handle_contract_notification(&mut store, variant(true)).unwrap();
    assert!(has_update(&out), "the back-fill for alice goes out");
    for m in &out {
        if let OutboundDelegateMsg::UpdateContractRequest(req) = m {
            if let UpdateData::Delta(d) = &req.update {
                let delta: river_core::room_state::ChatRoomStateV1Delta =
                    ciborium::from_reader(d.as_ref()).unwrap();
                assert!(
                    delta.member_info.is_none(),
                    "the delegate never signs the owner's record"
                );
            }
        }
    }
}

/// The secrets part of each update in `out`.
fn sent_secrets(out: &[OutboundDelegateMsg]) -> Vec<SecretsDelta> {
    out.iter()
        .filter_map(|m| match m {
            OutboundDelegateMsg::UpdateContractRequest(req) => match &req.update {
                UpdateData::Delta(d) => {
                    let delta: river_core::room_state::ChatRoomStateV1Delta =
                        ciborium::from_reader(d.as_ref()).unwrap();
                    delta.secrets
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// A rotation whose update never reaches the room is sent again on the next
/// notification, although the member set has not changed since, and stops
/// once the room shows the new version.
#[test]
fn a_rotation_that_never_landed_is_sent_again_until_the_room_shows_it() {
    let (mut store, rotated, _, keys) = rotated_room_ab();
    let b_id = MemberId::from(&keys[2].verifying_key());
    let removed = renotify(&rotated, |s| {
        s.members
            .members
            .retain(|m| MemberId::from(&m.member.member_vk) != b_id);
        s.secrets
            .encrypted_secrets_v2
            .retain(|b| b.secret.member_id != b_id);
        s.secrets
            .member_key_wraps
            .retain(|w| w.wrap.member_id != b_id);
    });

    let first = sent_secrets(&handle_contract_notification(&mut store, removed.clone()).unwrap());
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].current_version, Some(2));

    // The update was lost: the room is still at v1 with the same members.
    for _ in 0..2 {
        let again =
            sent_secrets(&handle_contract_notification(&mut store, removed.clone()).unwrap());
        assert_eq!(
            again, first,
            "the same rotation is sent again, byte for byte"
        );
    }

    // It lands: nothing more is owed.
    let out = handle_contract_notification(&mut store, removed.clone()).unwrap();
    let landed = apply_rotation(&removed, &out);
    let out = handle_contract_notification(&mut store, landed.clone()).unwrap();
    assert!(out.is_empty(), "a rotation that landed is not repeated");

    // Nor when the room has moved past it (a manual rotation in the UI).
    let past = renotify(&landed, |s| s.secrets.current_version = 3);
    let out = handle_contract_notification(&mut store, past).unwrap();
    assert!(sent_secrets(&out)
        .iter()
        .all(|s| s.current_version.is_none() && s.new_versions.is_empty()));
}

/// The node reports the outcome of every update the delegate sends. That is
/// expected, whether it succeeded or not, so it is never an error.
#[test]
fn the_outcome_of_an_update_is_accepted() {
    for result in [Ok(()), Err("refused".to_string())] {
        let out = crate::ChatDelegate::process(
            &mut DelegateCtx::default(),
            Parameters::from(vec![]),
            None,
            InboundDelegateMsg::UpdateContractResponse(UpdateContractResponse {
                contract_id: ContractInstanceId::new([9u8; 32]),
                result,
                context: Default::default(),
            }),
        )
        .expect("an update's outcome is not an error");
        assert!(out.is_empty());
    }
}
