//! River's use of the `freenet-crypto` hybrid KEM (X25519 + ML-KEM-1024).
//!
//! The primitive itself lives in `freenet-crypto` (algorithm id `0x0102`).
//! This module adds only River's choices:
//!
//! - **Which seed.** A member's KEM key pair is derived from their Ed25519
//!   signing-key seed through a River-specific BLAKE3 context, so nothing new
//!   is stored, exported or synced between devices. Shor's algorithm recovers
//!   the Ed25519 scalar from the public key, not the seed, so a key derived
//!   from the seed is out of reach of an attacker who has only broken the
//!   signing key. It is exposed only if the seed itself travelled under
//!   X25519 (a DM invite sent in the pre-post-quantum format), or to anyone
//!   who reads an invitation link, which carries the invitee's seed.
//! - **What it protects.** Recorded traffic only (harvest now, decrypt
//!   later). The published key is authenticated by an Ed25519 signature, so
//!   whoever can forge Ed25519 when a record is sealed can substitute it.
//! - **Coins.** Room-secret wraps ALWAYS use `pq_secrets::wrap_coins` (every builder must emit
//!   identical wraps; a random one would hide the secret). Only DM seals draw from `rand`.

pub use freenet_crypto::{
    encapsulate, AlgId, Error as CryptoError, KemCiphertext, KemPublicKey, KemSecretKey, SharedKey,
    ENCAPS_COINS_LEN,
};

use ed25519_dalek::SigningKey;

/// The KEM suite River uses for room secrets and DMs.
pub const RIVER_KEM_ALG: AlgId = AlgId::X25519_ML_KEM_1024;

/// BLAKE3 context turning a member's Ed25519 seed into their KEM seed.
/// Changing it changes every member's published KEM key.
const MEMBER_KEM_SEED_CONTEXT: &str = "river member kem seed v1 2026-12";

/// How many members' derived KEM keys [`member_kem_secret`] keeps. A client
/// usually holds one identity per room it is in; opening a DM thread or a
/// room's secrets reads the same key many times in a row.
const KEM_KEY_CACHE_LEN: usize = 8;

std::thread_local! {
    /// Derived keys by verifying key, newest last. ML-KEM key generation
    /// costs about as much as a decapsulation, so deriving the key afresh for
    /// every DM in a thread doubled the cost of opening it. Every key here is
    /// derived from a signing key the process held, and River keeps a room's
    /// signing key in memory while the room is loaded. A key cached here can
    /// outlast that (a room left during the session) until it is pushed out
    /// or the thread ends; it is then freed, and whether its bytes are wiped
    /// is up to `freenet-crypto`.
    static KEM_KEY_CACHE: std::cell::RefCell<Vec<([u8; 32], std::rc::Rc<KemSecretKey>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The member's KEM secret key, derived from their signing key.
pub fn member_kem_secret(signing_key: &SigningKey) -> std::rc::Rc<KemSecretKey> {
    let id = signing_key.verifying_key().to_bytes();
    if let Some(key) = KEM_KEY_CACHE.with(|c| {
        c.borrow()
            .iter()
            .find(|(k, _)| *k == id)
            .map(|(_, key)| key.clone())
    }) {
        return key;
    }
    let seed = zeroize::Zeroizing::new(blake3::derive_key(
        MEMBER_KEM_SEED_CONTEXT,
        signing_key.as_bytes(),
    ));
    let key = std::rc::Rc::new(
        KemSecretKey::from_seed(RIVER_KEM_ALG, &seed).expect("RIVER_KEM_ALG is a supported suite"),
    );
    KEM_KEY_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= KEM_KEY_CACHE_LEN {
            c.remove(0);
        }
        c.push((id, key.clone()));
    });
    key
}

/// The member's KEM public key, as published in their `MemberInfo`.
pub fn member_kem_public(signing_key: &SigningKey) -> KemPublicKey {
    member_kem_secret(signing_key).public_key().clone()
}

/// The value a client puts in its own `MemberInfo::kem_public_key`. Every
/// self-signed `MemberInfo` a client builds publishes it, so a member can be
/// sent room secrets and DMs (Ian, 2026-12-03: no X25519-only fallback).
pub fn published_kem_public_key(signing_key: &SigningKey) -> Option<Vec<u8>> {
    Some(member_kem_public(signing_key).to_bytes())
}

/// Decode a published KEM public key and run the full checks (River's suite,
/// FIPS 203 modulus and canonical encoding, non-low-order X25519). Clients
/// call this before encapsulating; the contract only checks the shape.
pub fn parse_member_kem_public(bytes: &[u8]) -> Result<KemPublicKey, CryptoError> {
    let pk = KemPublicKey::from_bytes(bytes)?;
    if pk.alg() != RIVER_KEM_ALG {
        return Err(CryptoError::UnsupportedAlg(pk.alg()));
    }
    pk.validate()?;
    Ok(pk)
}

/// Decode a published KEM public key and check its suite, without the full
/// key checks. For a caller that passes the key straight to `encapsulate`,
/// which runs those checks itself: running them twice was a third of the
/// per-member cost of a delegate rotation.
pub fn decode_member_kem_public(bytes: &[u8]) -> Result<KemPublicKey, CryptoError> {
    let pk = KemPublicKey::from_bytes(bytes)?;
    if pk.alg() != RIVER_KEM_ALG {
        return Err(CryptoError::UnsupportedAlg(pk.alg()));
    }
    Ok(pk)
}

/// Fresh encapsulation coins from the OS RNG. Client builds only.
#[cfg(feature = "pq-kem-randomized")]
pub fn random_coins() -> zeroize::Zeroizing<[u8; ENCAPS_COINS_LEN]> {
    let mut c = zeroize::Zeroizing::new([0u8; ENCAPS_COINS_LEN]);
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut c[..]);
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pq_wire;

    fn sk(b: u8) -> SigningKey {
        SigningKey::from_bytes(&[b; 32])
    }

    #[test]
    fn wire_constants_match_the_crate() {
        let pk = member_kem_public(&sk(1)).to_bytes();
        assert!(pq_wire::is_kem_public_key_shape(&pk));
        assert_eq!(RIVER_KEM_ALG.0, pq_wire::KEM_ALG_X25519_MLKEM1024);
        let (ct, _) = encapsulate(&member_kem_public(&sk(1)), &[7u8; 64], b"x").unwrap();
        assert!(pq_wire::is_kem_ciphertext_shape(&ct.to_bytes()));
    }

    #[test]
    fn the_cache_returns_the_same_key_and_is_bounded() {
        let a = SigningKey::from_bytes(&[1; 32]);
        let first = member_kem_secret(&a);
        assert!(std::rc::Rc::ptr_eq(&first, &member_kem_secret(&a)));
        for i in 2..(2 + KEM_KEY_CACHE_LEN as u8) {
            let other = member_kem_secret(&SigningKey::from_bytes(&[i; 32]));
            assert_ne!(other.public_key().to_bytes(), first.public_key().to_bytes());
        }
        KEM_KEY_CACHE.with(|c| assert_eq!(c.borrow().len(), KEM_KEY_CACHE_LEN));
        // Evicted, then derived again: the same key.
        let again = member_kem_secret(&a);
        assert!(!std::rc::Rc::ptr_eq(&first, &again));
        assert_eq!(again.public_key().to_bytes(), first.public_key().to_bytes());
    }

    #[test]
    fn derived_key_round_trips() {
        let alice = sk(2);
        let pk = parse_member_kem_public(&member_kem_public(&alice).to_bytes()).unwrap();
        let (ct, k) = encapsulate(&pk, &[9u8; 64], b"ctx").unwrap();
        let k2 = member_kem_secret(&alice).decapsulate(&ct, b"ctx").unwrap();
        assert_eq!(*k, *k2);
        let k3 = member_kem_secret(&sk(3)).decapsulate(&ct, b"ctx").unwrap();
        assert_ne!(*k, *k3);
    }

    /// River's seed derivation is a separate domain from the crate's own and
    /// from the signing key: a KEM key made from the raw seed differs.
    #[test]
    fn seed_is_domain_separated() {
        let s = sk(4);
        let raw = KemSecretKey::from_seed(RIVER_KEM_ALG, s.as_bytes()).unwrap();
        assert_ne!(raw.public_key(), &member_kem_public(&s));
    }

    #[test]
    fn rejects_other_suites() {
        let k768 = KemSecretKey::from_seed(AlgId::X25519_ML_KEM_768, &[5u8; 32]).unwrap();
        assert!(parse_member_kem_public(&k768.public_key().to_bytes()).is_err());
    }

    /// Pins River's derivation. A change here changes every member's
    /// published key, orphaning every wrap made to it.
    #[test]
    fn known_answer() {
        let pk = member_kem_public(&sk(0x42)).to_bytes();
        assert_eq!(blake3::hash(&pk).to_hex().as_str(), KAT_MEMBER_PK_DIGEST);
    }
    const KAT_MEMBER_PK_DIGEST: &str =
        "fcb2aa0ab33ffaefbc2c12d732c20d97c4c4f3720e9de6665f902cd179134f8a";
}
