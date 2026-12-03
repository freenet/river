//! Post-quantum direct-message envelope, version 2 (freenet/river#43).
//!
//! `MAGIC (8) || KEM ciphertext (1612) || nonce (12) || AES-256-GCM(body)`
//!
//! A fresh hybrid X25519 + ML-KEM-1024 encapsulation per message, to the
//! recipient's `MemberInfo::kem_public_key`. The KEM context and the AEAD's
//! associated data both bind the sender's and the recipient's Ed25519 keys,
//! so a member who re-posts another member's DM ciphertext under their own
//! name produces an envelope that does not open. (Member ids are not enough
//! for this: a `MemberId` is a non-cryptographic hash.)
//!
//! A v1 envelope (`eph (32) || nonce || AES-GCM`, X25519 only) begins with a
//! uniformly random curve point, so it starts with [`DM_V2_MAGIC`] with
//! probability 2^-64. [`crate::room_state::direct_messages::open_direct_message`]
//! tries v2 on a magic match and falls back to v1 when that fails.
//!
//! Wire commitments, pinned by `dm_v2_vector`: the magic, the context label,
//! the key derivation and the AAD layout.

use crate::pq_kem::{
    encapsulate, member_kem_secret, parse_member_kem_public, KemCiphertext, SharedKey,
    ENCAPS_COINS_LEN,
};
use crate::pq_wire;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use ed25519_dalek::{SigningKey, VerifyingKey};
use zeroize::Zeroizing;

/// First 8 bytes of every v2 envelope.
pub const DM_V2_MAGIC: [u8; 8] = *b"RvDMv2\x00\x01";
const DM_V2_LABEL: &[u8] = b"river dm v2";
const DM_V2_KEY_CONTEXT: &str = "river dm v2 key 2026-12";

/// Bytes a v2 envelope adds to the body: magic, KEM ciphertext, nonce and
/// the AES-GCM tag.
pub const DM_V2_OVERHEAD_BYTES: usize = 8 + pq_wire::KEM_CIPHERTEXT_LEN + 12 + 16;

/// `label || sender_vk (32) || recipient_vk (32)`: the KEM context and the
/// AEAD associated data.
fn binding(sender_vk: &VerifyingKey, recipient_vk: &VerifyingKey) -> Vec<u8> {
    let mut c = Vec::with_capacity(DM_V2_LABEL.len() + 64);
    c.extend_from_slice(DM_V2_LABEL);
    c.extend_from_slice(sender_vk.as_bytes());
    c.extend_from_slice(recipient_vk.as_bytes());
    c
}

fn aead_key(shared: &SharedKey) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(blake3::derive_key(DM_V2_KEY_CONTEXT, shared.as_ref()))
}

/// Whether `envelope` is framed as v2 (it may still fail to open).
pub fn is_dm_v2(envelope: &[u8]) -> bool {
    envelope.len() >= DM_V2_OVERHEAD_BYTES && envelope[..8] == DM_V2_MAGIC
}

/// Seals `body` with caller-supplied randomness. Clients use
/// [`seal_dm_v2`]; this form exists so a test can pin the bytes.
pub fn seal_dm_v2_with(
    sender_vk: &VerifyingKey,
    recipient_vk: &VerifyingKey,
    recipient_kem_public_key: &[u8],
    coins: &[u8; ENCAPS_COINS_LEN],
    nonce: [u8; 12],
    body: &[u8],
) -> Result<Vec<u8>, String> {
    let pk = parse_member_kem_public(recipient_kem_public_key)
        .map_err(|e| format!("the recipient's post-quantum key is invalid: {e}"))?;
    let ctx = binding(sender_vk, recipient_vk);
    let (ct, shared) =
        encapsulate(&pk, coins, &ctx).map_err(|e| format!("DM encapsulation failed: {e}"))?;
    let sealed = Aes256Gcm::new_from_slice(aead_key(&shared).as_ref())
        .expect("32-byte key")
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: body,
                aad: &ctx,
            },
        )
        .map_err(|_| "DM encryption failed".to_string())?;
    let ct = ct.to_bytes();
    let mut out = Vec::with_capacity(8 + ct.len() + 12 + sealed.len());
    out.extend_from_slice(&DM_V2_MAGIC);
    out.extend_from_slice(&ct);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Seals `body` for the recipient with fresh OS randomness.
#[cfg(feature = "pq-kem-randomized")]
pub fn seal_dm_v2(
    sender_vk: &VerifyingKey,
    recipient_vk: &VerifyingKey,
    recipient_kem_public_key: &[u8],
    body: &[u8],
) -> Result<Vec<u8>, String> {
    let coins = crate::pq_kem::random_coins();
    let nonce: [u8; 12] = rand::random();
    seal_dm_v2_with(
        sender_vk,
        recipient_vk,
        recipient_kem_public_key,
        &coins,
        nonce,
        body,
    )
}

/// Opens a v2 envelope addressed to `recipient_sk` from `sender_vk`.
pub fn open_dm_v2(
    recipient_sk: &SigningKey,
    sender_vk: &VerifyingKey,
    envelope: &[u8],
) -> Result<Vec<u8>, String> {
    if !is_dm_v2(envelope) {
        return Err("not a v2 DM envelope".to_string());
    }
    let ct_end = 8 + pq_wire::KEM_CIPHERTEXT_LEN;
    let ct = KemCiphertext::from_bytes(&envelope[8..ct_end])
        .map_err(|e| format!("malformed v2 DM: {e}"))?;
    let ctx = binding(sender_vk, &recipient_sk.verifying_key());
    let shared = member_kem_secret(recipient_sk)
        .decapsulate(&ct, &ctx)
        .map_err(|e| format!("v2 DM did not open: {e}"))?;
    let nonce = &envelope[ct_end..ct_end + 12];
    Aes256Gcm::new_from_slice(aead_key(&shared).as_ref())
        .expect("32-byte key")
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: &envelope[ct_end + 12..],
                aad: &ctx,
            },
        )
        .map_err(|_| {
            "DM decryption failed (wrong recipient, wrong sender or tampered bytes)".to_string()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pq_kem::member_kem_public;

    fn sk(b: u8) -> SigningKey {
        SigningKey::from_bytes(&[b; 32])
    }

    fn seal(from: &SigningKey, to: &SigningKey, body: &[u8]) -> Vec<u8> {
        seal_dm_v2_with(
            &from.verifying_key(),
            &to.verifying_key(),
            &member_kem_public(to).to_bytes(),
            &[0x42; ENCAPS_COINS_LEN],
            [7; 12],
            body,
        )
        .unwrap()
    }

    #[test]
    fn round_trip_and_overhead() {
        let (a, b) = (sk(1), sk(2));
        let env = seal(&a, &b, b"hello");
        assert_eq!(env.len(), 5 + DM_V2_OVERHEAD_BYTES);
        assert!(is_dm_v2(&env));
        assert_eq!(open_dm_v2(&b, &a.verifying_key(), &env).unwrap(), b"hello");
    }

    #[test]
    fn wrong_sender_recipient_or_bytes_do_not_open() {
        let (a, b, c) = (sk(1), sk(2), sk(3));
        let env = seal(&a, &b, b"hello");
        // Re-posted under another sender's name.
        assert!(open_dm_v2(&b, &c.verifying_key(), &env).is_err());
        // Someone else's key.
        assert!(open_dm_v2(&c, &a.verifying_key(), &env).is_err());
        for i in [0, 9, 8 + pq_wire::KEM_CIPHERTEXT_LEN + 3, env.len() - 1] {
            let mut t = env.clone();
            t[i] ^= 1;
            assert!(open_dm_v2(&b, &a.verifying_key(), &t).is_err(), "byte {i}");
        }
    }

    #[test]
    fn an_invalid_recipient_key_is_refused() {
        let (a, b) = (sk(1), sk(2));
        let r = seal_dm_v2_with(
            &a.verifying_key(),
            &b.verifying_key(),
            &[1, 2, 3],
            &[0; ENCAPS_COINS_LEN],
            [0; 12],
            b"x",
        );
        assert!(r.is_err());
    }

    /// Pins the wire format for fixed randomness. Any change makes every
    /// published v2 DM unreadable.
    #[test]
    fn dm_v2_vector() {
        let env = seal(&sk(0x11), &sk(0x22), b"river");
        assert_eq!(blake3::hash(&env).to_hex().as_str(), DM_V2_VECTOR);
    }
    const DM_V2_VECTOR: &str = "47e40053b46eb6e0894bccc37e1a9113ca7f4a082e878d10ceb811f3decc4b17";
}
