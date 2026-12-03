//! Hybrid post-quantum key encapsulation: X25519 + ML-KEM-1024.
//!
//! This module is the primitive only. It does not define where keys are
//! published or how ciphertexts are stored; the room-secret and DM formats
//! that use it are separate.
//!
//! # Construction (suite [`SUITE_X25519_MLKEM1024`])
//!
//! Key pair, derived deterministically from a 32-byte identity seed so that
//! nothing new has to be stored next to the seed:
//!
//! ```text
//! okm[0..96]  = BLAKE3-XOF(derive_key(KEYGEN_CONTEXT, seed))
//! x25519_sk   = okm[0..32]                       (clamped by x25519-dalek)
//! mlkem_seed  = okm[32..96]                      (FIPS 203 (d || z))
//! public key  = suite(1) || x25519_pk(32) || mlkem_ek(1568)   = 1601 bytes
//! ```
//!
//! Encapsulation takes 64 bytes of randomness (`coins`): 32 for the X25519
//! ephemeral secret and 32 for the ML-KEM message `m`. The randomised entry
//! point draws them from the OS; the deterministic one exists for callers with
//! no CSPRNG (the chat delegate), which must derive coins that are unique per
//! (sender secret, recipient key, payload) and never reused.
//!
//! ```text
//! ciphertext  = suite(1) || x25519_eph_pk(32) || mlkem_ct(1568) = 1601 bytes
//! shared key  = SHA3-256( COMBINER_LABEL
//!                      || ss_mlkem(32) || ss_x25519(32)
//!                      || x25519_eph_pk(32) || x25519_recipient_pk(32)
//!                      || SHA3-256(mlkem_ct) || SHA3-256(mlkem_ek)
//!                      || len(context) as u32 LE || context )
//! ```
//!
//! The combiner follows X-Wing (draft-connolly-cfrg-xwing-kem) and RFC 10024's
//! ordering (ML-KEM secret first), and additionally binds the ML-KEM
//! ciphertext and key and a caller-supplied context string. The extra binding
//! costs two hashes and removes any reliance on ML-KEM's ciphertext
//! robustness, which matters because X-Wing's proof covers ML-KEM-768 only.
//!
//! The shared key is secure if EITHER X25519 or ML-KEM-1024 holds. That is the
//! point of the hybrid: a quantum computer breaks X25519, and a flaw in a young
//! ML-KEM implementation (or a future structured-lattice attack) leaves
//! today's X25519 security intact.
//!
//! # Agility
//!
//! Both encodings start with a suite byte. A future suite (for example a
//! code-based KEM) gets a new byte; decoders reject suites they do not know
//! rather than guessing.

use ml_kem::array::Array;
use ml_kem::{Decapsulate, KeyExport, B32};
use sha3::{Digest, Sha3_256};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret};

/// X25519 + ML-KEM-1024, SHA3-256 combiner. The only suite defined today.
pub const SUITE_X25519_MLKEM1024: u8 = 0x01;

/// Length of an ML-KEM-1024 encapsulation key.
pub const MLKEM1024_EK_LEN: usize = 1568;
/// Length of an ML-KEM-1024 ciphertext.
pub const MLKEM1024_CT_LEN: usize = 1568;
/// Encoded public key: suite byte, X25519 key, ML-KEM key.
pub const PUBLIC_KEY_LEN: usize = 1 + 32 + MLKEM1024_EK_LEN;
/// Encoded ciphertext: suite byte, X25519 ephemeral key, ML-KEM ciphertext.
pub const CIPHERTEXT_LEN: usize = 1 + 32 + MLKEM1024_CT_LEN;
/// Randomness consumed by one encapsulation.
pub const ENCAPS_COINS_LEN: usize = 64;

/// BLAKE3 derive_key context for the key pair. Changing it changes every
/// member's published key.
const KEYGEN_CONTEXT: &str = "river pq-kem v1 2026-12 x25519-mlkem1024 keypair";
/// Domain label hashed first in the combiner.
const COMBINER_LABEL: &[u8] = b"river pq-kem v1 x25519-mlkem1024 combiner";

/// Errors from decoding or decapsulating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PqKemError {
    /// The input was not the expected length.
    BadLength { expected: usize, got: usize },
    /// The suite byte is not one this build understands.
    UnknownSuite(u8),
    /// The ML-KEM encapsulation key failed FIPS 203 validation.
    InvalidMlKemKey,
    /// The X25519 exchange produced the all-zero output (low-order point).
    NonContributoryX25519,
}

impl core::fmt::Display for PqKemError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PqKemError::BadLength { expected, got } => {
                write!(f, "pq-kem: expected {expected} bytes, got {got}")
            }
            PqKemError::UnknownSuite(s) => write!(f, "pq-kem: unknown suite 0x{s:02x}"),
            PqKemError::InvalidMlKemKey => write!(f, "pq-kem: invalid ML-KEM encapsulation key"),
            PqKemError::NonContributoryX25519 => {
                write!(f, "pq-kem: X25519 exchange produced a low-order result")
            }
        }
    }
}

impl std::error::Error for PqKemError {}

/// A recipient's public key for suite [`SUITE_X25519_MLKEM1024`].
#[derive(Clone)]
pub struct HybridPublicKey {
    x25519: X25519PublicKey,
    mlkem: ml_kem::ml_kem_1024::EncapsulationKey,
    mlkem_bytes: [u8; MLKEM1024_EK_LEN],
}

impl core::fmt::Debug for HybridPublicKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HybridPublicKey")
            .field("x25519", &self.x25519.as_bytes())
            .field("mlkem_digest", &Sha3_256::digest(self.mlkem_bytes))
            .finish()
    }
}

impl PartialEq for HybridPublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.to_bytes() == other.to_bytes()
    }
}
impl Eq for HybridPublicKey {}

impl HybridPublicKey {
    /// Encode as `suite || x25519 || mlkem_ek` ([`PUBLIC_KEY_LEN`] bytes).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PUBLIC_KEY_LEN);
        out.push(SUITE_X25519_MLKEM1024);
        out.extend_from_slice(self.x25519.as_bytes());
        out.extend_from_slice(&self.mlkem_bytes);
        out
    }

    /// Decode and validate a public key. Rejects unknown suites, wrong
    /// lengths and ML-KEM keys that fail the FIPS 203 modulus check.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PqKemError> {
        let suite = *bytes.first().ok_or(PqKemError::BadLength {
            expected: PUBLIC_KEY_LEN,
            got: 0,
        })?;
        if suite != SUITE_X25519_MLKEM1024 {
            return Err(PqKemError::UnknownSuite(suite));
        }
        if bytes.len() != PUBLIC_KEY_LEN {
            return Err(PqKemError::BadLength {
                expected: PUBLIC_KEY_LEN,
                got: bytes.len(),
            });
        }
        let mut x = [0u8; 32];
        x.copy_from_slice(&bytes[1..33]);
        let mut mlkem_bytes = [0u8; MLKEM1024_EK_LEN];
        mlkem_bytes.copy_from_slice(&bytes[33..]);
        let ek_arr = Array::try_from(&mlkem_bytes[..]).map_err(|_| PqKemError::InvalidMlKemKey)?;
        let mlkem = ml_kem::ml_kem_1024::EncapsulationKey::new(&ek_arr)
            .map_err(|_| PqKemError::InvalidMlKemKey)?;
        // Round-trip check: FIPS 203 requires the encoding to be canonical.
        if mlkem.to_bytes().as_slice() != &mlkem_bytes[..] {
            return Err(PqKemError::InvalidMlKemKey);
        }
        Ok(Self {
            x25519: X25519PublicKey::from(x),
            mlkem,
            mlkem_bytes,
        })
    }

    /// The X25519 half, for callers that need to display or compare it.
    pub fn x25519_bytes(&self) -> [u8; 32] {
        *self.x25519.as_bytes()
    }
}

/// A recipient's secret key. Holds only derived material; recreate it from
/// the identity seed rather than storing it.
pub struct HybridSecretKey {
    x25519: StaticSecret,
    mlkem: ml_kem::ml_kem_1024::DecapsulationKey,
    public: HybridPublicKey,
}

impl HybridSecretKey {
    /// Derive the key pair from a 32-byte identity seed (for River, the
    /// member's Ed25519 signing-key seed). Deterministic: the same seed always
    /// gives the same key pair, so no new secret needs storing or exporting.
    pub fn derive_from_seed(seed: &[u8; 32]) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key(KEYGEN_CONTEXT);
        hasher.update(seed);
        let mut okm = [0u8; 96];
        hasher.finalize_xof().fill(&mut okm);

        let mut x_sk = [0u8; 32];
        x_sk.copy_from_slice(&okm[..32]);
        let x25519 = StaticSecret::from(x_sk);

        let mut mlkem_seed = ml_kem::Seed::default();
        mlkem_seed.copy_from_slice(&okm[32..96]);
        let mlkem = ml_kem::ml_kem_1024::DecapsulationKey::from_seed(mlkem_seed);

        okm.fill(0);
        x_sk.fill(0);

        let ek = mlkem.encapsulation_key();
        let mut mlkem_bytes = [0u8; MLKEM1024_EK_LEN];
        mlkem_bytes.copy_from_slice(ek.to_bytes().as_slice());
        let public = HybridPublicKey {
            x25519: X25519PublicKey::from(&x25519),
            mlkem: ek.clone(),
            mlkem_bytes,
        };
        Self {
            x25519,
            mlkem,
            public,
        }
    }

    /// The matching public key.
    pub fn public_key(&self) -> &HybridPublicKey {
        &self.public
    }

    /// Recover the shared key from a ciphertext. `context` must equal the
    /// value the sender passed to [`encapsulate_deterministic`].
    ///
    /// ML-KEM decapsulation never fails (implicit rejection returns a
    /// pseudorandom key), so a tampered ciphertext shows up as an AEAD failure
    /// in the caller, not here.
    pub fn decapsulate(&self, ciphertext: &[u8], context: &[u8]) -> Result<[u8; 32], PqKemError> {
        let (eph, mlkem_ct) = split_ciphertext(ciphertext)?;
        let ss_x = self.x25519.diffie_hellman(&eph);
        if !ss_x.was_contributory() {
            return Err(PqKemError::NonContributoryX25519);
        }
        let ct_arr: ml_kem::ml_kem_1024::Ciphertext =
            Array::try_from(mlkem_ct).map_err(|_| PqKemError::BadLength {
                expected: MLKEM1024_CT_LEN,
                got: mlkem_ct.len(),
            })?;
        let ss_m = self.mlkem.decapsulate(&ct_arr);
        Ok(combine(
            ss_m.as_slice(),
            ss_x.as_bytes(),
            eph.as_bytes(),
            self.public.x25519.as_bytes(),
            mlkem_ct,
            &self.public.mlkem_bytes,
            context,
        ))
    }
}

/// Encapsulate to `recipient` with caller-supplied randomness.
///
/// `coins` MUST be uniformly random or derived by a PRF from secret input that
/// is unique per call. Reusing coins for two different recipients or payloads
/// is not a decryption break of either on its own, but it is never safe to
/// rely on: derive them as `BLAKE3(secret || recipient_pk || payload_id)` at
/// minimum. Returns `(ciphertext, shared_key)`.
pub fn encapsulate_deterministic(
    recipient: &HybridPublicKey,
    coins: &[u8; ENCAPS_COINS_LEN],
    context: &[u8],
) -> Result<(Vec<u8>, [u8; 32]), PqKemError> {
    let mut x_eph_bytes = [0u8; 32];
    x_eph_bytes.copy_from_slice(&coins[..32]);
    let x_eph = StaticSecret::from(x_eph_bytes);
    x_eph_bytes.fill(0);
    let x_eph_pub = X25519PublicKey::from(&x_eph);
    let ss_x = x_eph.diffie_hellman(&recipient.x25519);
    if !ss_x.was_contributory() {
        return Err(PqKemError::NonContributoryX25519);
    }

    let m: B32 = Array::try_from(&coins[32..64]).expect("32 bytes");
    let (mlkem_ct, ss_m) = recipient.mlkem.encapsulate_deterministic(&m);

    let mut ct = Vec::with_capacity(CIPHERTEXT_LEN);
    ct.push(SUITE_X25519_MLKEM1024);
    ct.extend_from_slice(x_eph_pub.as_bytes());
    ct.extend_from_slice(mlkem_ct.as_slice());

    let key = combine(
        ss_m.as_slice(),
        ss_x.as_bytes(),
        x_eph_pub.as_bytes(),
        recipient.x25519.as_bytes(),
        mlkem_ct.as_slice(),
        &recipient.mlkem_bytes,
        context,
    );
    Ok((ct, key))
}

/// Encapsulate with fresh OS randomness. Client builds only.
#[cfg(feature = "pq-kem-randomized")]
pub fn encapsulate(
    recipient: &HybridPublicKey,
    context: &[u8],
) -> Result<(Vec<u8>, [u8; 32]), PqKemError> {
    let mut coins = [0u8; ENCAPS_COINS_LEN];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut coins);
    let out = encapsulate_deterministic(recipient, &coins, context);
    coins.fill(0);
    out
}

fn split_ciphertext(ct: &[u8]) -> Result<(X25519PublicKey, &[u8]), PqKemError> {
    let suite = *ct.first().ok_or(PqKemError::BadLength {
        expected: CIPHERTEXT_LEN,
        got: 0,
    })?;
    if suite != SUITE_X25519_MLKEM1024 {
        return Err(PqKemError::UnknownSuite(suite));
    }
    if ct.len() != CIPHERTEXT_LEN {
        return Err(PqKemError::BadLength {
            expected: CIPHERTEXT_LEN,
            got: ct.len(),
        });
    }
    let mut eph = [0u8; 32];
    eph.copy_from_slice(&ct[1..33]);
    Ok((X25519PublicKey::from(eph), &ct[33..]))
}

fn combine(
    ss_m: &[u8],
    ss_x: &[u8; 32],
    x_eph_pk: &[u8; 32],
    x_recipient_pk: &[u8; 32],
    mlkem_ct: &[u8],
    mlkem_ek: &[u8],
    context: &[u8],
) -> [u8; 32] {
    let mut h = Sha3_256::new();
    h.update(COMBINER_LABEL);
    h.update(ss_m);
    h.update(ss_x);
    h.update(x_eph_pk);
    h.update(x_recipient_pk);
    h.update(Sha3_256::digest(mlkem_ct));
    h.update(Sha3_256::digest(mlkem_ek));
    h.update((context.len() as u32).to_le_bytes());
    h.update(context);
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coins(tag: u8) -> [u8; ENCAPS_COINS_LEN] {
        let mut c = [0u8; ENCAPS_COINS_LEN];
        blake3::Hasher::new()
            .update(b"test coins")
            .update(&[tag])
            .finalize_xof()
            .fill(&mut c);
        c
    }

    #[test]
    fn round_trip() {
        let sk = HybridSecretKey::derive_from_seed(&[7u8; 32]);
        let (ct, k1) = encapsulate_deterministic(sk.public_key(), &coins(1), b"ctx").unwrap();
        assert_eq!(ct.len(), CIPHERTEXT_LEN);
        let k2 = sk.decapsulate(&ct, b"ctx").unwrap();
        assert_eq!(k1, k2);
    }

    #[test]
    fn sizes_match_constants() {
        let sk = HybridSecretKey::derive_from_seed(&[1u8; 32]);
        assert_eq!(sk.public_key().to_bytes().len(), PUBLIC_KEY_LEN);
        assert_eq!(PUBLIC_KEY_LEN, 1601);
        assert_eq!(CIPHERTEXT_LEN, 1601);
    }

    #[test]
    fn keygen_is_deterministic_and_seed_separated() {
        let a1 = HybridSecretKey::derive_from_seed(&[9u8; 32]);
        let a2 = HybridSecretKey::derive_from_seed(&[9u8; 32]);
        let b = HybridSecretKey::derive_from_seed(&[10u8; 32]);
        assert_eq!(a1.public_key(), a2.public_key());
        assert_ne!(a1.public_key(), b.public_key());
    }

    #[test]
    fn public_key_round_trips_through_bytes() {
        let sk = HybridSecretKey::derive_from_seed(&[3u8; 32]);
        let bytes = sk.public_key().to_bytes();
        let pk = HybridPublicKey::from_bytes(&bytes).unwrap();
        assert_eq!(&pk, sk.public_key());
        // Encapsulating to the decoded key reaches the same secret key.
        let (ct, k) = encapsulate_deterministic(&pk, &coins(2), b"").unwrap();
        assert_eq!(sk.decapsulate(&ct, b"").unwrap(), k);
    }

    #[test]
    fn context_is_bound() {
        let sk = HybridSecretKey::derive_from_seed(&[4u8; 32]);
        let (ct, k) = encapsulate_deterministic(sk.public_key(), &coins(3), b"dm").unwrap();
        assert_ne!(sk.decapsulate(&ct, b"room-secret").unwrap(), k);
        // Length prefix: "ab"+"c" and "a"+"bc" style ambiguity is not possible
        // because context is the only variable-length field and is prefixed.
        assert_ne!(sk.decapsulate(&ct, b"dm\0").unwrap(), k);
    }

    #[test]
    fn wrong_recipient_gets_a_different_key() {
        let alice = HybridSecretKey::derive_from_seed(&[5u8; 32]);
        let bob = HybridSecretKey::derive_from_seed(&[6u8; 32]);
        let (ct, k) = encapsulate_deterministic(alice.public_key(), &coins(4), b"x").unwrap();
        assert_ne!(bob.decapsulate(&ct, b"x").unwrap(), k);
    }

    /// Each half of the hybrid must contribute: flipping a bit in either the
    /// X25519 ephemeral key or the ML-KEM ciphertext changes the derived key.
    /// If the combiner dropped either input, one of these would stay equal.
    #[test]
    fn both_halves_contribute() {
        let sk = HybridSecretKey::derive_from_seed(&[8u8; 32]);
        let (ct, k) = encapsulate_deterministic(sk.public_key(), &coins(5), b"c").unwrap();

        let mut x_flip = ct.clone();
        x_flip[5] ^= 0x01;
        match sk.decapsulate(&x_flip, b"c") {
            Ok(k2) => assert_ne!(k2, k),
            Err(PqKemError::NonContributoryX25519) => {}
            Err(e) => panic!("unexpected {e}"),
        }

        let mut m_flip = ct.clone();
        m_flip[100] ^= 0x01;
        assert_ne!(sk.decapsulate(&m_flip, b"c").unwrap(), k);
    }

    /// The X25519 half alone must not determine the key: two encapsulations
    /// with the same X25519 coins but different ML-KEM coins give different
    /// keys.
    #[test]
    fn mlkem_coins_change_the_key() {
        let sk = HybridSecretKey::derive_from_seed(&[11u8; 32]);
        let mut c1 = coins(6);
        let mut c2 = c1;
        c2[40] ^= 0xff;
        let (_, k1) = encapsulate_deterministic(sk.public_key(), &c1, b"").unwrap();
        let (_, k2) = encapsulate_deterministic(sk.public_key(), &c2, b"").unwrap();
        assert_ne!(k1, k2);
        c1[0] ^= 0xff;
        let (_, k3) = encapsulate_deterministic(sk.public_key(), &c1, b"").unwrap();
        assert_ne!(k3, k2);
    }

    #[test]
    fn rejects_unknown_suite_and_bad_lengths() {
        let sk = HybridSecretKey::derive_from_seed(&[12u8; 32]);
        let mut pk = sk.public_key().to_bytes();
        pk[0] = 0x02;
        assert_eq!(
            HybridPublicKey::from_bytes(&pk).unwrap_err(),
            PqKemError::UnknownSuite(0x02)
        );
        let pk = sk.public_key().to_bytes();
        assert!(matches!(
            HybridPublicKey::from_bytes(&pk[..pk.len() - 1]),
            Err(PqKemError::BadLength { .. })
        ));
        let (ct, _) = encapsulate_deterministic(sk.public_key(), &coins(7), b"").unwrap();
        assert!(matches!(
            sk.decapsulate(&ct[..ct.len() - 1], b""),
            Err(PqKemError::BadLength { .. })
        ));
        let mut ct2 = ct.clone();
        ct2[0] = 0xff;
        assert_eq!(
            sk.decapsulate(&ct2, b"").unwrap_err(),
            PqKemError::UnknownSuite(0xff)
        );
        assert!(HybridPublicKey::from_bytes(&[]).is_err());
    }

    /// FIPS 203 modulus check: an ML-KEM key with a coefficient >= q must be
    /// rejected. 0xFF 0xFF encodes coefficients 4095, above q = 3329.
    #[test]
    fn rejects_non_canonical_mlkem_key() {
        let sk = HybridSecretKey::derive_from_seed(&[13u8; 32]);
        let mut pk = sk.public_key().to_bytes();
        pk[33] = 0xff;
        pk[34] = 0xff;
        assert_eq!(
            HybridPublicKey::from_bytes(&pk).unwrap_err(),
            PqKemError::InvalidMlKemKey
        );
    }

    #[test]
    fn rejects_low_order_x25519_point() {
        let sk = HybridSecretKey::derive_from_seed(&[14u8; 32]);
        let (mut ct, _) = encapsulate_deterministic(sk.public_key(), &coins(8), b"").unwrap();
        ct[1..33].fill(0); // the identity point
        assert_eq!(
            sk.decapsulate(&ct, b"").unwrap_err(),
            PqKemError::NonContributoryX25519
        );
    }

    /// Known-answer pin for the whole construction (keygen KDF, ciphertext
    /// layout, combiner). It pins our own output, so it catches accidental
    /// changes, not spec errors: a change here is a wire-format change that
    /// orphans every published key and ciphertext.
    #[test]
    fn known_answer() {
        let sk = HybridSecretKey::derive_from_seed(&[0x42u8; 32]);
        let pk = sk.public_key().to_bytes();
        let (ct, k) = encapsulate_deterministic(sk.public_key(), &[0x24u8; 64], b"kat").unwrap();
        let digest = |b: &[u8]| blake3::hash(b).to_hex().to_string();
        assert_eq!(digest(&pk), KAT_PK_DIGEST, "public key changed");
        assert_eq!(digest(&ct), KAT_CT_DIGEST, "ciphertext changed");
        assert_eq!(hex(&k), KAT_KEY, "shared key changed");
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    const KAT_PK_DIGEST: &str = "cd40e5034b49d98bd72e9440f771379e14da065bd8bff678a757494544aabd99";
    const KAT_CT_DIGEST: &str = "0f9da2b21822d698913877cada6235437df93492129c97f38c17cc3bbc633f10";
    const KAT_KEY: &str = "46a01d003e2435049a37b298c89fa8c22692c338825a6f13a0be02bfda615251";
}
