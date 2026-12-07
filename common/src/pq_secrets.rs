//! Post-quantum room-secret distribution (freenet/river#43): building and
//! opening [`AuthorizedMemberKeyWrap`]s and v2 secret blobs.
//!
//! The owner encapsulates once per member to the hybrid X25519 + ML-KEM-1024
//! key in the member's `MemberInfo::kem_public_key`, and seals each secret
//! version for that member with AES-256-GCM under a key derived from the
//! wrap's shared key. Everything is deterministic in the owner's signing key,
//! so the owner's UI and the chat delegate (which has no RNG) emit
//! byte-identical records, as the v1 ECIES path does.
//!
//! A member with no published key, or with a key that fails validation, gets
//! nothing (Ian, 2026-12-03: no X25519-only fallback). [`build_distribution`]
//! reports them so the client can say why.
//!
//! Wire commitments, pinned by `golden_wrap_and_blob`: the four context
//! strings below, the byte layouts of the KEM context and AAD, the coin
//! derivation, and the AES-GCM key and nonce derivation. Changing any of them
//! makes every existing wrap or blob unreadable.

use crate::pq_kem::{
    decode_member_kem_public, encapsulate, member_kem_public, member_kem_secret,
    parse_member_kem_public, KemCiphertext, SharedKey, ENCAPS_COINS_LEN,
};
use crate::pq_wire::{self, KemKeyDigest};
use crate::room_state::member::MemberId;
use crate::room_state::privacy::SecretVersion;
use crate::room_state::secret::{
    AuthorizedEncryptedSecretForMemberV2, AuthorizedMemberKeyWrap, EncryptedSecretForMemberV2,
    MemberKeyWrapV1, RoomSecretsV1,
};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use ed25519_dalek::{SigningKey, VerifyingKey};
use std::collections::{BTreeMap, BTreeSet};
use zeroize::Zeroizing;

const WRAP_COINS_CONTEXT: &str = "river member key wrap coins v1 2026-12";
const WRAP_KEM_LABEL: &[u8] = b"river member key wrap v1";
const SECRET_V2_KEY_CONTEXT: &str = "river room secret v2 key 2026-12";
const SECRET_V2_NONCE_CONTEXT: &str = "river room secret v2 nonce 2026-12";

fn id_bytes(id: MemberId) -> [u8; 8] {
    id.0 .0.to_be_bytes()
}

/// The KEM context: binds the shared key to this room's owner, this member
/// and this exact recipient key. `label || owner_vk (32) || member_id (8 BE)
/// || key_digest (16)`.
fn wrap_context(owner_vk: &VerifyingKey, member_id: MemberId, digest: KemKeyDigest) -> Vec<u8> {
    let mut c = Vec::with_capacity(WRAP_KEM_LABEL.len() + 56);
    c.extend_from_slice(WRAP_KEM_LABEL);
    c.extend_from_slice(owner_vk.as_bytes());
    c.extend_from_slice(&id_bytes(member_id));
    c.extend_from_slice(&digest.0);
    c
}

/// Encapsulation coins: secret (they determine the shared key) and unique per
/// (owner, member, recipient key). A BLAKE3 keyed XOF under a key derived
/// from the owner's signing seed.
fn wrap_coins(
    owner_sk: &SigningKey,
    member_id: MemberId,
    digest: KemKeyDigest,
) -> Zeroizing<[u8; ENCAPS_COINS_LEN]> {
    let key = Zeroizing::new(blake3::derive_key(WRAP_COINS_CONTEXT, owner_sk.as_bytes()));
    let mut h = blake3::Hasher::new_keyed(&key);
    h.update(&id_bytes(member_id));
    h.update(&digest.0);
    let mut coins = Zeroizing::new([0u8; ENCAPS_COINS_LEN]);
    h.finalize_xof().fill(coins.as_mut());
    coins
}

/// The owner's wrap to `member_id`'s KEM public key, and the shared key it
/// carries. Fails if the key does not parse or validate (the caller then
/// distributes nothing to that member).
pub fn build_member_key_wrap(
    owner_sk: &SigningKey,
    member_id: MemberId,
    member_kem_public_key: &[u8],
) -> Result<(AuthorizedMemberKeyWrap, SharedKey), String> {
    // `encapsulate` runs the full key checks (FIPS 203 modulus and encoding,
    // non-low-order X25519), so only the decode and suite are checked here.
    let pk = decode_member_kem_public(member_kem_public_key)
        .map_err(|e| format!("member {member_id} has an invalid KEM key: {e}"))?;
    let digest = pq_wire::kem_public_key_digest(member_kem_public_key);
    let owner_vk = owner_sk.verifying_key();
    let coins = wrap_coins(owner_sk, member_id, digest);
    let (ct, shared) = encapsulate(&pk, &coins, &wrap_context(&owner_vk, member_id, digest))
        .map_err(|e| format!("member {member_id} has an invalid KEM key: {e}"))?;
    let wrap = MemberKeyWrapV1 {
        member_id,
        recipient_key_digest: digest,
        kem_ciphertext: ct.to_bytes(),
    };
    Ok((AuthorizedMemberKeyWrap::new(wrap, owner_sk), shared))
}

/// The shared key of `wrap`, opened by the member it was made for.
///
/// A wrap made for another context (another owner, another member id)
/// does NOT fail here: decapsulation rejects implicitly and returns an
/// unrelated key. The v2 blobs' AEAD tag is what detects it.
pub fn open_member_key_wrap(
    member_sk: &SigningKey,
    owner_vk: &VerifyingKey,
    wrap: &MemberKeyWrapV1,
) -> Result<SharedKey, String> {
    let own_digest = pq_wire::kem_public_key_digest(&member_kem_public(member_sk).to_bytes());
    if wrap.recipient_key_digest != own_digest {
        return Err("key wrap was made for a different KEM key".to_string());
    }
    let ct = KemCiphertext::from_bytes(&wrap.kem_ciphertext)
        .map_err(|e| format!("malformed key wrap: {e}"))?;
    member_kem_secret(member_sk)
        .decapsulate(&ct, &wrap_context(owner_vk, wrap.member_id, own_digest))
        .map_err(|e| format!("key wrap did not open: {e}"))
}

fn blob_aad(owner_vk: &VerifyingKey, blob: &EncryptedSecretForMemberV2) -> Vec<u8> {
    let mut aad = Vec::with_capacity(60);
    aad.extend_from_slice(owner_vk.as_bytes());
    aad.extend_from_slice(&id_bytes(blob.member_id));
    aad.extend_from_slice(&blob.secret_version.to_be_bytes());
    aad.extend_from_slice(&blob.recipient_key_digest.0);
    aad
}

fn blob_key(shared: &SharedKey, version: SecretVersion) -> Zeroizing<[u8; 32]> {
    let mut input = Zeroizing::new([0u8; 36]);
    input[..32].copy_from_slice(shared.as_ref());
    input[32..].copy_from_slice(&version.to_be_bytes());
    Zeroizing::new(blake3::derive_key(SECRET_V2_KEY_CONTEXT, input.as_ref()))
}

/// Seals `secret` for one (member, version) under `shared`, the key of that
/// member's wrap. The AES key is unique per (wrap, version); the nonce is a
/// keyed hash of the secret as well, so two different secrets at one version
/// (never produced by River, but not excluded by the contract) cannot share a
/// nonce under one key.
pub fn seal_secret_v2(
    owner_sk: &SigningKey,
    shared: &SharedKey,
    member_id: MemberId,
    recipient_key_digest: KemKeyDigest,
    secret_version: SecretVersion,
    secret: &[u8; 32],
) -> AuthorizedEncryptedSecretForMemberV2 {
    let key = blob_key(shared, secret_version);
    let nonce_key = Zeroizing::new(blake3::derive_key(SECRET_V2_NONCE_CONTEXT, key.as_ref()));
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&blake3::keyed_hash(&nonce_key, secret).as_bytes()[..12]);

    let mut blob = EncryptedSecretForMemberV2 {
        member_id,
        secret_version,
        recipient_key_digest,
        ciphertext: Vec::new(),
    };
    let aad = blob_aad(&owner_sk.verifying_key(), &blob);
    let sealed = Aes256Gcm::new_from_slice(key.as_ref())
        .expect("32-byte key")
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: secret,
                aad: &aad,
            },
        )
        .expect("AES-GCM encryption of 32 bytes cannot fail");
    blob.ciphertext.extend_from_slice(&nonce);
    blob.ciphertext.extend_from_slice(&sealed);
    debug_assert_eq!(blob.ciphertext.len(), pq_wire::SECRET_V2_CIPHERTEXT_LEN);
    AuthorizedEncryptedSecretForMemberV2::new(blob, owner_sk)
}

/// Opens a v2 blob with the shared key of the recipient's wrap.
pub fn open_secret_v2(
    shared: &SharedKey,
    owner_vk: &VerifyingKey,
    blob: &EncryptedSecretForMemberV2,
) -> Result<[u8; 32], String> {
    if blob.ciphertext.len() != pq_wire::SECRET_V2_CIPHERTEXT_LEN {
        return Err("v2 secret blob has the wrong length".to_string());
    }
    let (nonce, sealed) = blob.ciphertext.split_at(12);
    let key = blob_key(shared, blob.secret_version);
    let aad = blob_aad(owner_vk, blob);
    let plain = Zeroizing::new(
        Aes256Gcm::new_from_slice(key.as_ref())
            .expect("32-byte key")
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: sealed,
                    aad: &aad,
                },
            )
            .map_err(|_| "v2 secret blob did not decrypt".to_string())?,
    );
    plain
        .as_slice()
        .try_into()
        .map_err(|_| "v2 secret blob holds the wrong length".to_string())
}

/// Every room secret `member_sk` holds: what it reads from `secrets`
/// ([`secrets_for_member`]), plus the copies its invitation carried for
/// versions the records do not cover (the records win). The UI, riverctl and
/// the desktop app all use it, so they agree on which versions a member holds.
pub fn held_secrets<'a>(
    member_sk: &SigningKey,
    owner_vk: &VerifyingKey,
    secrets: &RoomSecretsV1,
    invitation: impl IntoIterator<Item = (&'a SecretVersion, &'a [u8; 32])>,
) -> std::collections::HashMap<SecretVersion, [u8; 32]> {
    let mut held: std::collections::HashMap<SecretVersion, [u8; 32]> =
        secrets_for_member(member_sk, owner_vk, secrets)
            .into_iter()
            .collect();
    for (version, secret) in invitation {
        held.entry(*version).or_insert(*secret);
    }
    held
}

/// Every room secret `member_sk` can read from `secrets`: through its own
/// wrap and v2 blobs, and from v1 blobs for versions that have no v2 blob for
/// it. Versions that do not open are left out; a caller that needs one can
/// tell it is missing.
pub fn secrets_for_member(
    member_sk: &SigningKey,
    owner_vk: &VerifyingKey,
    secrets: &RoomSecretsV1,
) -> BTreeMap<SecretVersion, [u8; 32]> {
    let member_id = MemberId::from(&member_sk.verifying_key());
    let mut out = BTreeMap::new();
    // Normalized state holds one wrap per member, but a state not yet
    // normalized can hold a stale one beside it. Opening a wrap does not tell
    // them apart (ML-KEM's implicit rejection yields a wrong key, not an
    // error), so every wrap is tried and each blob's AEAD decides.
    for w in secrets
        .member_key_wraps
        .iter()
        .filter(|w| w.wrap.member_id == member_id)
    {
        let Ok(shared) = open_member_key_wrap(member_sk, owner_vk, &w.wrap) else {
            continue;
        };
        for b in secrets
            .encrypted_secrets_v2
            .iter()
            .filter(|b| b.secret.member_id == member_id)
        {
            if out.contains_key(&b.secret.secret_version) {
                continue;
            }
            if let Ok(s) = open_secret_v2(&shared, owner_vk, &b.secret) {
                out.insert(b.secret.secret_version, s);
            }
        }
    }
    for b in secrets
        .encrypted_secrets
        .iter()
        .filter(|b| b.secret.member_id == member_id)
    {
        if out.contains_key(&b.secret.secret_version) {
            continue;
        }
        // The non-panicking decrypt: a damaged or foreign blob in room state
        // this member did not write is skipped, never fatal.
        if let Ok(s) = crate::ecies::try_decrypt_secret_from_member_blob_raw(
            &b.secret.ciphertext,
            &b.secret.nonce,
            &b.secret.sender_ephemeral_public_key,
            member_sk,
        ) {
            out.insert(b.secret.secret_version, s);
        }
    }
    out
}

/// What [`build_distribution`] produced, and who it left out.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PqDistribution {
    pub wraps: Vec<AuthorizedMemberKeyWrap>,
    pub blobs: Vec<AuthorizedEncryptedSecretForMemberV2>,
    /// Members that published no KEM key: they receive nothing until they do.
    pub missing_key: Vec<MemberId>,
    /// Members whose published key failed validation.
    pub invalid_key: Vec<MemberId>,
    /// The owner's record does not carry the owner's post-quantum key yet
    /// ([`owner_holds_key`]), so nothing was sealed: a version the owner
    /// cannot read could never be recovered, since a back-fill re-reads
    /// prior secrets only from the owner's own records.
    pub owner_key_pending: bool,
}

/// The wraps and v2 blobs the owner must add so every recipient with a valid
/// KEM key holds every version in `secrets_by_version`, given what `existing`
/// already holds. Used by both the UI's rotation and the chat delegate's, so
/// both emit byte-identical records (private-rooms.md, issue #110).
///
/// `recipients` are the owner and every current member, each with the key
/// from their canonical `member_info` record (or `None`). A held wrap is
/// reused when it was made for the same key: the wrap is a deterministic
/// function of (owner key, member, recipient key), so the owner recovers its
/// shared key by building it again. Only versions the caller supplies are
/// sealed, never a numeric range, so a sparse high version costs nothing.
pub fn build_distribution(
    owner_sk: &SigningKey,
    secrets_by_version: &BTreeMap<SecretVersion, [u8; 32]>,
    recipients: &[(MemberId, Option<&[u8]>)],
    existing: &RoomSecretsV1,
) -> PqDistribution {
    let held_wraps: BTreeSet<(MemberId, KemKeyDigest)> = existing
        .member_key_wraps
        .iter()
        .map(|w| (w.wrap.member_id, w.wrap.recipient_key_digest))
        .collect();
    let held_blobs: BTreeSet<(SecretVersion, MemberId, KemKeyDigest)> = existing
        .encrypted_secrets_v2
        .iter()
        .map(|b| {
            (
                b.secret.secret_version,
                b.secret.member_id,
                b.secret.recipient_key_digest,
            )
        })
        .collect();

    let mut out = PqDistribution::default();
    let mut seen = BTreeSet::new();
    for &(member_id, key) in recipients {
        if !seen.insert(member_id) {
            continue;
        }
        let Some(key) = key else {
            out.missing_key.push(member_id);
            continue;
        };
        // Encapsulating is the expensive step, and the delegate runs this on
        // every room notification: skip a member who already holds a wrap and
        // every blob for this key.
        let digest = pq_wire::kem_public_key_digest(key);
        if held_wraps.contains(&(member_id, digest))
            && secrets_by_version
                .keys()
                .all(|v| held_blobs.contains(&(*v, member_id, digest)))
        {
            continue;
        }
        let (wrap, shared) = match build_member_key_wrap(owner_sk, member_id, key) {
            Ok(w) => w,
            Err(_) => {
                out.invalid_key.push(member_id);
                continue;
            }
        };
        let digest = wrap.wrap.recipient_key_digest;
        if !held_wraps.contains(&(member_id, digest)) {
            out.wraps.push(wrap);
        }
        for (&version, secret) in secrets_by_version {
            if held_blobs.contains(&(version, member_id, digest)) {
                continue;
            }
            out.blobs.push(seal_secret_v2(
                owner_sk, &shared, member_id, digest, version, secret,
            ));
        }
    }
    out
}

impl PqDistribution {
    /// Whether there is nothing to send.
    pub fn is_empty(&self) -> bool {
        self.wraps.is_empty() && self.blobs.is_empty()
    }
}

/// The owner and every current member of `state`, each with the KEM key its
/// canonical `member_info` record publishes: the `recipients` of
/// [`build_distribution`].
pub fn room_recipients<'a>(
    state: &'a crate::ChatRoomStateV1,
    owner_vk: &VerifyingKey,
) -> Vec<(MemberId, Option<&'a [u8]>)> {
    std::iter::once(MemberId::from(owner_vk))
        .chain(state.members.members.iter().map(|m| m.member.id()))
        .map(|id| (id, state.member_info.kem_public_key_of(id)))
        .collect()
}

/// Whether the owner's canonical record in `state` carries the post-quantum
/// key `owner_sk` publishes. Until it does, [`owner_distribution`] seals
/// nothing. Only the owner's own clients publish that record (their
/// member_info heal and the UI's rotation): a writer that cannot see the
/// owner's pending record edits (the chat delegate, the desktop app's
/// moderation) would sign a copy at the version above the room's, which
/// could tie with such an edit (a deputy removed) and undo it.
pub fn owner_holds_key(owner_sk: &SigningKey, state: &crate::ChatRoomStateV1) -> bool {
    state
        .member_info
        .kem_public_key_of(MemberId::from(&owner_sk.verifying_key()))
        == crate::pq_kem::published_kem_public_key(owner_sk).as_deref()
}

/// Everything the room owner adds so the owner and every member with a
/// published key hold every secret version the owner can read, plus
/// `new_version` when rotating. The one entry point for room creation, the
/// UI's rotation, the chat delegate's catch-up and the native app's, so all
/// of them emit byte-identical records.
///
/// Prior secrets come from what the owner itself can open in `state`
/// ([`secrets_for_member`]: its v2 blobs, then its v1 blobs), never from
/// `derive_room_secret`, which cannot reproduce the random v0. With
/// `new_version`, versions at or above it are ignored and the given secret
/// is used for it. Members without a published key are listed in
/// `missing_key` and get nothing: no X25519-only blob is ever produced
/// (Ian, 2026-12-03).
///
/// `excluded` members get nothing: a rotation passes the members it is
/// banning, whose ban may not be applied to `state` yet, so they never
/// receive the secret the rotation is meant to keep from them.
pub fn owner_distribution(
    owner_sk: &SigningKey,
    state: &crate::ChatRoomStateV1,
    new_version: Option<(SecretVersion, &[u8; 32])>,
    excluded: &BTreeSet<MemberId>,
) -> PqDistribution {
    let owner_vk = owner_sk.verifying_key();
    if !owner_holds_key(owner_sk, state) {
        return PqDistribution {
            owner_key_pending: true,
            ..PqDistribution::default()
        };
    }
    let mut recipients = room_recipients(state, &owner_vk);
    recipients.retain(|(id, _)| !excluded.contains(id));

    // The chat delegate calls this on every room notification. When every
    // recipient with a key already holds a wrap and a blob for every
    // version the room records, there is nothing to do: skip opening the
    // owner's secrets (a decapsulation) altogether.
    if new_version.is_none() && everyone_holds_every_version(state, &recipients) {
        return PqDistribution {
            missing_key: recipients
                .iter()
                .filter(|(_, k)| k.is_none())
                .map(|(id, _)| *id)
                .collect(),
            ..PqDistribution::default()
        };
    }

    let mut secrets = secrets_for_member(owner_sk, &owner_vk, &state.secrets);
    if let Some((version, secret)) = new_version {
        secrets.retain(|v, _| *v < version);
        secrets.insert(version, *secret);
    }
    build_distribution(owner_sk, &secrets, &recipients, &state.secrets)
}

/// Whether each recipient with a published key holds a wrap for that key and
/// a v2 blob for every version in the room's version records.
fn everyone_holds_every_version(
    state: &crate::ChatRoomStateV1,
    recipients: &[(MemberId, Option<&[u8]>)],
) -> bool {
    let wraps: BTreeSet<(MemberId, KemKeyDigest)> = state
        .secrets
        .member_key_wraps
        .iter()
        .map(|w| (w.wrap.member_id, w.wrap.recipient_key_digest))
        .collect();
    let blobs: BTreeSet<(SecretVersion, MemberId, KemKeyDigest)> = state
        .secrets
        .encrypted_secrets_v2
        .iter()
        .map(|b| {
            (
                b.secret.secret_version,
                b.secret.member_id,
                b.secret.recipient_key_digest,
            )
        })
        .collect();
    recipients.iter().all(|&(id, key)| {
        let Some(key) = key else { return true };
        let digest = pq_wire::kem_public_key_digest(key);
        let holds = wraps.contains(&(id, digest))
            && state
                .secrets
                .versions
                .iter()
                .all(|v| blobs.contains(&(v.record.version, id, digest)));
        // An invalid key never receives a wrap; counting it as unsatisfied
        // would make every notification pay a decapsulation for nothing. The
        // key is parsed only when something is missing: the delegate runs this
        // on every notification, and parsing every key cost ~160 ms of WASM
        // time at 200 members.
        holds || parse_member_kem_public(key).is_err()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pq_kem::member_kem_public;

    fn sk(b: u8) -> SigningKey {
        SigningKey::from_bytes(&[b; 32])
    }
    fn id(s: &SigningKey) -> MemberId {
        MemberId::from(&s.verifying_key())
    }
    fn pk(s: &SigningKey) -> Vec<u8> {
        member_kem_public(s).to_bytes()
    }

    #[test]
    fn a_member_reads_every_version_through_one_wrap() {
        let (owner, m) = (sk(1), sk(2));
        let secrets_by_version: BTreeMap<_, _> = [(0, [7u8; 32]), (3, [9u8; 32])].into();
        let key = pk(&m);
        let d = build_distribution(
            &owner,
            &secrets_by_version,
            &[(id(&m), Some(&key))],
            &RoomSecretsV1::default(),
        );
        assert_eq!(d.wraps.len(), 1);
        assert_eq!(d.blobs.len(), 2);
        assert!(pq_wire::is_kem_ciphertext_shape(
            &d.wraps[0].wrap.kem_ciphertext
        ));
        let state = RoomSecretsV1 {
            member_key_wraps: d.wraps,
            encrypted_secrets_v2: d.blobs,
            ..Default::default()
        };
        assert_eq!(
            secrets_for_member(&m, &owner.verifying_key(), &state),
            secrets_by_version
        );
        // Another member's key opens nothing.
        assert!(secrets_for_member(&sk(3), &owner.verifying_key(), &state).is_empty());
    }

    /// A state not yet normalized can hold a second wrap for the member with
    /// the same key digest ahead of the good one. Opening it "succeeds" with
    /// a wrong key (ML-KEM implicit rejection), so the reader must not stop
    /// at the first wrap that opens.
    #[test]
    fn a_damaged_wrap_ahead_of_the_good_one_does_not_hide_the_secrets() {
        let (owner, m) = (sk(1), sk(2));
        let secrets_by_version: BTreeMap<_, _> = [(0, [7u8; 32]), (3, [9u8; 32])].into();
        let key = pk(&m);
        let d = build_distribution(
            &owner,
            &secrets_by_version,
            &[(id(&m), Some(&key))],
            &RoomSecretsV1::default(),
        );
        let mut damaged = d.wraps[0].clone();
        damaged.wrap.kem_ciphertext[40] ^= 0xff;
        assert!(
            open_member_key_wrap(&m, &owner.verifying_key(), &damaged.wrap).is_ok(),
            "the premise: a damaged wrap still opens, to a wrong key"
        );
        let state = RoomSecretsV1 {
            member_key_wraps: vec![damaged, d.wraps[0].clone()],
            encrypted_secrets_v2: d.blobs,
            ..Default::default()
        };
        assert_eq!(
            secrets_for_member(&m, &owner.verifying_key(), &state),
            secrets_by_version
        );
    }

    #[test]
    fn distribution_is_deterministic_and_skips_what_is_held() {
        let (owner, m) = (sk(1), sk(2));
        let key = pk(&m);
        let v: BTreeMap<_, _> = [(0, [7u8; 32])].into();
        let r = [(id(&m), Some(key.as_slice()))];
        let a = build_distribution(&owner, &v, &r, &RoomSecretsV1::default());
        let b = build_distribution(&owner, &v, &r, &RoomSecretsV1::default());
        assert_eq!(a, b, "the UI and the delegate must emit identical bytes");

        let held = RoomSecretsV1 {
            member_key_wraps: a.wraps.clone(),
            encrypted_secrets_v2: a.blobs.clone(),
            ..Default::default()
        };
        let v2: BTreeMap<_, _> = [(0, [7u8; 32]), (1, [8u8; 32])].into();
        let next = build_distribution(&owner, &v2, &r, &held);
        assert!(next.wraps.is_empty(), "the held wrap is reused");
        assert_eq!(next.blobs.len(), 1);
        assert_eq!(next.blobs[0].secret.secret_version, 1);
        // The reused wrap's key opens the new blob.
        let mut all = held.clone();
        all.encrypted_secrets_v2.extend(next.blobs);
        assert_eq!(secrets_for_member(&m, &owner.verifying_key(), &all), v2);
    }

    #[test]
    fn members_without_a_valid_key_get_nothing() {
        use crate::pq_kem::{AlgId, KemSecretKey};
        let owner = sk(1);
        let (a, b, c) = (sk(2), sk(3), sk(4));
        // A well-formed key of another suite. freenet-crypto encapsulates to
        // it, so River's own suite check is the only thing refusing it.
        let k768 = KemSecretKey::from_seed(AlgId::X25519_ML_KEM_768, &[9; 32])
            .unwrap()
            .public_key()
            .to_bytes();
        assert!(build_member_key_wrap(&owner, id(&c), &k768).is_err());
        let v: BTreeMap<_, _> = [(0, [7u8; 32])].into();
        let d = build_distribution(
            &owner,
            &v,
            &[
                (id(&a), None),
                (id(&b), Some(&[1, 2, 3])),
                (id(&c), Some(&k768)),
            ],
            &RoomSecretsV1::default(),
        );
        assert!(d.wraps.is_empty() && d.blobs.is_empty());
        assert_eq!(d.missing_key, vec![id(&a)]);
        assert_eq!(
            d.invalid_key.iter().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([id(&b), id(&c)])
        );
    }

    #[test]
    fn a_tampered_blob_or_wrong_owner_does_not_open() {
        let (owner, m) = (sk(1), sk(2));
        let key = pk(&m);
        let v: BTreeMap<_, _> = [(5, [7u8; 32])].into();
        let d = build_distribution(&owner, &v, &[(id(&m), Some(&key))], &Default::default());
        let shared = open_member_key_wrap(&m, &owner.verifying_key(), &d.wraps[0].wrap).unwrap();
        let mut blob = d.blobs[0].secret.clone();
        assert_eq!(
            open_secret_v2(&shared, &owner.verifying_key(), &blob).unwrap(),
            [7u8; 32]
        );
        // The version is bound by the AAD and the key.
        blob.secret_version = 6;
        assert!(open_secret_v2(&shared, &owner.verifying_key(), &blob).is_err());
        // The wrap is bound to the owner by the KEM context. Decapsulation
        // rejects implicitly (a different key, not an error), so the binding
        // shows as the blob failing to open.
        let blob = d.blobs[0].secret.clone();
        let other = open_member_key_wrap(&m, &sk(9).verifying_key(), &d.wraps[0].wrap).unwrap();
        assert_ne!(other.as_ref(), shared.as_ref());
        assert!(open_secret_v2(&other, &sk(9).verifying_key(), &blob).is_err());
        assert!(open_secret_v2(&other, &owner.verifying_key(), &blob).is_err());
    }

    /// Pins the wire format: coins, KEM context, AES key, nonce and AAD. Any
    /// change to them makes every published wrap and blob unreadable.
    #[test]
    fn golden_wrap_and_blob() {
        let (owner, m) = (sk(0x11), sk(0x22));
        let key = pk(&m);
        let v: BTreeMap<_, _> = [(4, [0x5au8; 32])].into();
        let d = build_distribution(&owner, &v, &[(id(&m), Some(&key))], &Default::default());
        let h = |b: &[u8]| blake3::hash(b).to_hex().to_string();
        assert_eq!(h(&d.wraps[0].wrap.kem_ciphertext), GOLDEN_WRAP_CT);
        assert_eq!(h(&d.blobs[0].secret.ciphertext), GOLDEN_BLOB_CT);
    }
    /// The blob layer under a fixed shared key. The expected bytes were
    /// computed by a separate Python implementation (cryptography's AESGCM
    /// and Ed25519, the b3sum CLI for BLAKE3), not by this code.
    #[test]
    fn blob_layer_matches_an_independent_implementation() {
        use freenet_scaffold::util::FastHash;
        let owner = sk(0x11);
        let shared: SharedKey = Zeroizing::new([0x33; 32]);
        let b = seal_secret_v2(
            &owner,
            &shared,
            MemberId(FastHash(0x0102030405060708)),
            KemKeyDigest([0x44; 16]),
            4,
            &[0x5a; 32],
        );
        let hex: String = b
            .secret
            .ciphertext
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect();
        assert_eq!(hex, BLOB_VECTOR);
    }
    const BLOB_VECTOR: &str = "fc1a5bdf973bf5fd144eb31df41c3379ec9fda2309cfd2403725a0d21446c6d73a407195c7d52a2517610af89276a7617616b48cbee51c4ee5afc5c1";

    const GOLDEN_WRAP_CT: &str = "ebc5f283b0f1ae1442390d9bea69ddf1294169d5ae5252cb7f27ad30c58118f9";
    const GOLDEN_BLOB_CT: &str = "1671a7e23aaa57ccb12fc2ad84d9744745ea3cfe6d03e4fa567e078b3d2a76aa";
}
