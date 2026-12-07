//! Post-quantum records (freenet/river#43) under the room contract's own
//! river-core feature set, which has no ML-KEM: the contract only checks the
//! records' signatures and shapes, so the keys and ciphertexts here are
//! shaped bytes, never real encapsulations.
//!
//! `Contract` in `src/lib.rs` is private and the `#[contract]` macro exports
//! only the WASM ABI, so an integration test cannot call `validate_state` or
//! `update_state`. [`validate_state`] and [`update_state`] below are the same
//! sequence of river-core calls those two entry points make (decode,
//! signature memo, merge or apply, `validate_whole_state` on the result). If
//! `lib.rs` changes that sequence, change these with it.

use ciborium::value::Value;
use ciborium::{de::from_reader, ser::into_writer};
use ed25519_dalek::SigningKey;
use freenet_scaffold::ComposableState;
use river_core::pq_wire::{self, kem_public_key_digest};
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersV1};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, MemberInfoV1};
use river_core::room_state::privacy::{PrivacyMode, RoomCipherSpec};
use river_core::room_state::secret::{
    AuthorizedEncryptedSecretForMemberV2, AuthorizedMemberKeyWrap, AuthorizedSecretVersionRecord,
    EncryptedSecretForMemberV2, MemberKeyWrapV1, RoomSecretsV1, SecretVersionRecordV1,
    SecretsDelta,
};
use river_core::room_state::sigcheck;
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use std::time::{Duration, SystemTime};

fn cbor<T: serde::Serialize>(v: &T) -> Vec<u8> {
    let mut out = Vec::new();
    into_writer(v, &mut out).unwrap();
    out
}

/// `Contract::validate_state`.
fn validate_state(p: &ChatRoomParametersV1, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let state: ChatRoomStateV1 = from_reader(bytes).map_err(|e| e.to_string())?;
    let p: ChatRoomParametersV1 = from_reader(&cbor(p)[..]).map_err(|e| e.to_string())?;
    sigcheck::scope(|| {
        state
            .validate_whole_state(&p, bytes)
            .map_err(|e| e.to_string())
    })
}

enum Update {
    State(Vec<u8>),
    Delta(Vec<u8>),
}

/// `Contract::update_state`.
fn update_state(
    p: &ChatRoomParametersV1,
    stored: &[u8],
    data: Vec<Update>,
) -> Result<Vec<u8>, String> {
    sigcheck::scope(|| {
        let mut state: ChatRoomStateV1 = from_reader(stored).map_err(|e| e.to_string())?;
        let _ = sigcheck::seed_from(|| state.verify(&state, p));
        for u in data {
            match u {
                Update::State(b) => {
                    let other: ChatRoomStateV1 = from_reader(&b[..]).map_err(|e| e.to_string())?;
                    state.merge_from(p, &other)?;
                }
                Update::Delta(b) => {
                    if b.is_empty() {
                        continue;
                    }
                    let d: ChatRoomStateV1Delta = from_reader(&b[..]).map_err(|e| e.to_string())?;
                    state.apply_delta(&state.clone(), p, &Some(d))?;
                }
            }
        }
        let out = cbor(&state);
        state
            .validate_whole_state(p, &out)
            .map_err(|e| e.to_string())?;
        Ok(out)
    })
}

/// The mirrors above are only as good as their match with `src/lib.rs`, so
/// pin the sequence of river-core calls each entry point makes, in order. A
/// change there fails here, and then the mirror is updated with it.
#[test]
fn the_mirrors_follow_the_contracts_entry_points() {
    let src = include_str!("../src/lib.rs");
    let body = |name: &str| {
        let start = src.find(&format!("fn {name}(")).expect(name);
        let end = src[start + 1..]
            .find("\n    fn ")
            .map_or(src.len(), |i| start + 1 + i);
        &src[start..end]
    };
    let in_order = |text: &str, steps: &[&str]| {
        let mut at = 0;
        for step in steps {
            let i = text[at..]
                .find(step)
                .unwrap_or_else(|| panic!("`{step}` missing or out of order"));
            at += i + step.len();
        }
    };
    in_order(
        body("validate_state"),
        &[
            "bytes.is_empty()",
            "from_reader::<ChatRoomStateV1",
            "sigcheck::scope(",
            ".validate_whole_state(&parameters, bytes)",
        ],
    );
    in_order(
        body("update_state"),
        &[
            "sigcheck::scope(",
            "from_reader::<ChatRoomStateV1",
            "sigcheck::seed_from(",
            "chat_state.verify(&chat_state, &parameters)",
            ".merge_from(&parameters, &new_state)",
            ".apply_delta(&chat_state.clone(), &parameters, &Some(delta))",
            ".validate_whole_state(",
        ],
    );
}

fn sk(b: u8) -> SigningKey {
    SigningKey::from_bytes(&[b; 32])
}
fn id(s: &SigningKey) -> MemberId {
    s.verifying_key().into()
}

fn tagged(fill: u8, total: usize, body: usize) -> Vec<u8> {
    let mut v = vec![fill; total];
    v[0..2].copy_from_slice(&pq_wire::KEM_ALG_X25519_MLKEM1024.to_be_bytes());
    v[2..6].copy_from_slice(&(body as u32).to_be_bytes());
    v
}
fn shaped_key(fill: u8) -> Vec<u8> {
    tagged(
        fill,
        pq_wire::KEM_PUBLIC_KEY_LEN,
        pq_wire::KEM_PUBLIC_KEY_BODY_LEN,
    )
}
fn shaped_ct(fill: u8) -> Vec<u8> {
    tagged(
        fill,
        pq_wire::KEM_CIPHERTEXT_LEN,
        pq_wire::KEM_CIPHERTEXT_BODY_LEN,
    )
}

fn version_record(o: &SigningKey, v: u32) -> AuthorizedSecretVersionRecord {
    AuthorizedSecretVersionRecord::new(
        SecretVersionRecordV1 {
            version: v,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: (SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + v as u64))
                .into(),
        },
        o,
    )
}

fn wrap(o: &SigningKey, m: &SigningKey, key: &[u8]) -> AuthorizedMemberKeyWrap {
    AuthorizedMemberKeyWrap::new(
        MemberKeyWrapV1 {
            member_id: id(m),
            recipient_key_digest: kem_public_key_digest(key),
            kem_ciphertext: shaped_ct(m.as_bytes()[0]),
        },
        o,
    )
}

fn blob(
    o: &SigningKey,
    m: &SigningKey,
    key: &[u8],
    v: u32,
) -> AuthorizedEncryptedSecretForMemberV2 {
    AuthorizedEncryptedSecretForMemberV2::new(
        EncryptedSecretForMemberV2 {
            member_id: id(m),
            secret_version: v,
            recipient_key_digest: kem_public_key_digest(key),
            ciphertext: vec![v as u8; pq_wire::SECRET_V2_CIPHERTEXT_LEN],
        },
        o,
    )
}

struct Room {
    o: SigningKey,
    x: SigningKey,
    ko: Vec<u8>,
    kx: Vec<u8>,
    p: ChatRoomParametersV1,
    /// Owner O and member X, both with keys, secret version 0, a wrap and a
    /// v2 blob at version 0 for each. Normalized.
    state: ChatRoomStateV1,
}

fn room() -> Room {
    let (o, x) = (sk(1), sk(2));
    let (ko, kx) = (shaped_key(0x11), shaped_key(0x22));
    let p = ChatRoomParametersV1 {
        owner: o.verifying_key(),
    };
    let info = |s: &SigningKey, k: &[u8]| {
        let mut i = MemberInfo::new_public(id(s), 1, "n".to_string());
        i.kem_public_key = Some(k.to_vec());
        AuthorizedMemberInfo::new_with_member_key(i, s)
    };
    let state = ChatRoomStateV1 {
        configuration: AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: id(&o),
                configuration_version: 1,
                privacy_mode: PrivacyMode::Private,
                ..Default::default()
            },
            &o,
        ),
        members: MembersV1 {
            members: vec![AuthorizedMember::new(
                Member {
                    owner_member_id: id(&o),
                    invited_by: id(&o),
                    member_vk: x.verifying_key(),
                },
                &o,
            )],
        },
        member_info: MemberInfoV1 {
            member_info: vec![info(&o, &ko), info(&x, &kx)],
        },
        secrets: RoomSecretsV1 {
            current_version: 0,
            versions: vec![version_record(&o, 0)],
            member_key_wraps: vec![wrap(&o, &o, &ko), wrap(&o, &x, &kx)],
            encrypted_secrets_v2: vec![blob(&o, &o, &ko, 0), blob(&o, &x, &kx, 0)],
            ..Default::default()
        },
        ..Default::default()
    }
    .normalized(&p)
    .unwrap();
    Room {
        o,
        x,
        ko,
        kx,
        p,
        state,
    }
}

#[test]
fn a_state_with_pq_records_validates_and_a_delta_carrying_them_merges() {
    let r = room();
    assert_eq!(
        (
            r.state.secrets.member_key_wraps.len(),
            r.state.secrets.encrypted_secrets_v2.len()
        ),
        (2, 2),
        "premise: normalization kept every record"
    );
    assert!(
        r.state
            .members
            .members
            .iter()
            .any(|m| m.member.id() == id(&r.x)),
        "premise: X is a member"
    );
    let stored = cbor(&r.state);
    validate_state(&r.p, &stored).expect("the contract accepts the PQ records");

    // A rotation to version 1: the record and a v2 blob per member.
    let delta = ChatRoomStateV1Delta {
        secrets: Some(SecretsDelta {
            current_version: Some(1),
            new_versions: vec![version_record(&r.o, 1)],
            new_encrypted_secrets: vec![],
            new_member_key_wraps: vec![],
            new_encrypted_secrets_v2: vec![blob(&r.o, &r.o, &r.ko, 1), blob(&r.o, &r.x, &r.kx, 1)],
        }),
        ..Default::default()
    };
    let out =
        update_state(&r.p, &stored, vec![Update::Delta(cbor(&delta))]).expect("the update merges");
    validate_state(&r.p, &out).unwrap();
    let merged: ChatRoomStateV1 = from_reader(&out[..]).unwrap();
    assert_eq!(merged.secrets.current_version, 1);
    assert_eq!(merged.secrets.encrypted_secrets_v2.len(), 4);
    assert_eq!(merged.secrets.member_key_wraps.len(), 2);

    // An UPDATE delta that brings a wrap to a member who had none.
    let mut no_x_wrap = r.state.clone();
    no_x_wrap
        .secrets
        .member_key_wraps
        .retain(|w| w.wrap.member_id != id(&r.x));
    let no_x_wrap = cbor(&no_x_wrap);
    validate_state(&r.p, &no_x_wrap).unwrap();
    let delta = ChatRoomStateV1Delta {
        secrets: Some(SecretsDelta {
            current_version: None,
            new_versions: vec![],
            new_encrypted_secrets: vec![],
            new_member_key_wraps: vec![wrap(&r.o, &r.x, &r.kx)],
            new_encrypted_secrets_v2: vec![],
        }),
        ..Default::default()
    };
    let out = update_state(&r.p, &no_x_wrap, vec![Update::Delta(cbor(&delta))]).unwrap();
    assert_eq!(out, stored, "the delta restores the full state");

    // A wrap signed by someone other than the owner is refused.
    let forged = AuthorizedMemberKeyWrap::new(wrap(&r.o, &r.x, &r.kx).wrap, &r.x);
    let delta = ChatRoomStateV1Delta {
        secrets: Some(SecretsDelta {
            current_version: None,
            new_versions: vec![],
            new_encrypted_secrets: vec![],
            new_member_key_wraps: vec![forged],
            new_encrypted_secrets_v2: vec![],
        }),
        ..Default::default()
    };
    assert!(update_state(&r.p, &no_x_wrap, vec![Update::Delta(cbor(&delta))]).is_err());
}

/// Rewrites every signature field (a map entry whose text key ends in
/// `signature`) from a CBOR byte string to the pre-#575 array of integers.
fn to_legacy(v: &mut Value) -> usize {
    let mut n = 0;
    match v {
        Value::Map(entries) => {
            for (k, val) in entries.iter_mut() {
                let is_sig = matches!(k, Value::Text(t) if t.ends_with("signature"));
                match val {
                    Value::Bytes(b) if is_sig && b.len() == 64 => {
                        *val =
                            Value::Array(b.iter().map(|x| Value::Integer((*x).into())).collect());
                        n += 1;
                    }
                    _ => n += to_legacy(val),
                }
            }
        }
        Value::Array(items) => {
            for i in items {
                n += to_legacy(i);
            }
        }
        _ => {}
    }
    n
}

#[test]
fn a_whole_state_in_the_legacy_signature_encoding_is_refused_until_normalized() {
    let r = room();
    let canonical = cbor(&r.state);
    let mut value: Value = from_reader(&canonical[..]).unwrap();
    let rewritten = to_legacy(&mut value);
    let legacy = cbor(&value);
    // Configuration, member, 2 member_info, version record, 2 wraps, 2 blobs.
    assert_eq!(rewritten, 9, "every signature was rewritten");
    assert_ne!(legacy, canonical);

    let decoded: ChatRoomStateV1 = from_reader(&legacy[..]).expect("the legacy form decodes");
    assert_eq!(decoded, r.state, "to the same state");
    assert!(
        validate_state(&r.p, &legacy).is_err(),
        "raw legacy bytes are not canonical"
    );
    let normalized = cbor(&decoded.normalized(&r.p).unwrap());
    assert_eq!(normalized, canonical);
    validate_state(&r.p, &normalized).expect("its normalized form is accepted");

    // As a whole-state UPDATE the legacy bytes are decoded before they are
    // merged, so the stored result is canonical and passes validation.
    let mut stored = r.state.clone();
    stored.secrets.encrypted_secrets_v2.clear();
    let stored = cbor(&stored.normalized(&r.p).unwrap());
    let out = update_state(&r.p, &stored, vec![Update::State(legacy)]).unwrap();
    validate_state(&r.p, &out).unwrap();
    assert_eq!(out, canonical);
}
