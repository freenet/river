//! Wire-level facts about River's post-quantum fields that the room contract
//! needs without linking any post-quantum code.
//!
//! The contract never runs ML-KEM. It only checks that a published KEM public
//! key or KEM ciphertext carries the expected `freenet-crypto` algorithm tag
//! and length, so state cannot be bloated with arbitrary bytes. Full key
//! validation (the FIPS 203 modulus check, the X25519 low-order check) runs in
//! clients before they encapsulate to a key, in `pq_kem`.
//!
//! The tagged encoding is `alg (u16 BE) || len (u32 BE) || body`, defined by
//! `freenet-crypto`. The values below are pinned against that crate by a test
//! in `pq_kem`.

/// `freenet-crypto` algorithm id for X25519 + ML-KEM-1024.
pub const KEM_ALG_X25519_MLKEM1024: u16 = 0x0102;
/// Body length of an X25519 + ML-KEM-1024 public key: X25519 (32) + ML-KEM
/// encapsulation key (1568).
pub const KEM_PUBLIC_KEY_BODY_LEN: usize = 32 + 1568;
/// Body length of an X25519 + ML-KEM-1024 ciphertext: X25519 ephemeral key
/// (32) + ML-KEM ciphertext (1568).
pub const KEM_CIPHERTEXT_BODY_LEN: usize = 32 + 1568;
/// Tagged header length.
pub const TAG_HEADER_LEN: usize = 6;
/// Encoded public key length.
pub const KEM_PUBLIC_KEY_LEN: usize = TAG_HEADER_LEN + KEM_PUBLIC_KEY_BODY_LEN;
/// Encoded ciphertext length.
pub const KEM_CIPHERTEXT_LEN: usize = TAG_HEADER_LEN + KEM_CIPHERTEXT_BODY_LEN;

fn has_header(bytes: &[u8], total: usize, body: usize) -> bool {
    bytes.len() == total
        && u16::from_be_bytes([bytes[0], bytes[1]]) == KEM_ALG_X25519_MLKEM1024
        && u32::from_be_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]) as usize == body
}

/// Whether `bytes` is shaped like a River KEM public key: the one algorithm
/// River accepts and its exact length. Says nothing about whether the key is
/// valid.
pub fn is_kem_public_key_shape(bytes: &[u8]) -> bool {
    has_header(bytes, KEM_PUBLIC_KEY_LEN, KEM_PUBLIC_KEY_BODY_LEN)
}

/// Whether `bytes` is shaped like a River KEM ciphertext.
pub fn is_kem_ciphertext_shape(bytes: &[u8]) -> bool {
    has_header(bytes, KEM_CIPHERTEXT_LEN, KEM_CIPHERTEXT_BODY_LEN)
}

/// Length of a v2 secret blob's ciphertext field: AES-256-GCM nonce (12),
/// the encrypted 32-byte room secret and its 16-byte tag.
pub const SECRET_V2_CIPHERTEXT_LEN: usize = 12 + 32 + 16;

/// A 16-byte digest identifying a KEM public key, used to tie a key wrap and
/// a v2 secret blob to the exact key they were made for, so the contract can
/// drop them once the member's key changes. Written as a CBOR byte string.
/// 128 bits: the member chooses the key, the owner only wraps to the key the
/// member's own signed record carries, so a collision buys nothing a member
/// could not get by publishing that key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KemKeyDigest(pub [u8; 16]);

impl serde::Serialize for KemKeyDigest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for KemKeyDigest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = <Vec<u8>>::deserialize(deserializer)?;
        let arr: [u8; 16] = bytes.as_slice().try_into().map_err(|_| {
            serde::de::Error::custom(format!(
                "expected 16-byte KemKeyDigest, got {} bytes",
                bytes.len()
            ))
        })?;
        Ok(KemKeyDigest(arr))
    }
}

/// The [`KemKeyDigest`] of an encoded KEM public key. BLAKE3 derive-key with a
/// River context, first 16 bytes. Wire format: pinned by
/// `kem_key_digest_golden_vector`.
pub fn kem_public_key_digest(bytes: &[u8]) -> KemKeyDigest {
    let h = blake3::Hasher::new_derive_key("river kem-public-key digest v1 2026-12")
        .update(bytes)
        .finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.as_bytes()[..16]);
    KemKeyDigest(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shaped(total: usize, body: usize) -> Vec<u8> {
        let mut v = vec![0u8; total];
        v[0..2].copy_from_slice(&KEM_ALG_X25519_MLKEM1024.to_be_bytes());
        v[2..6].copy_from_slice(&(body as u32).to_be_bytes());
        v
    }

    #[test]
    fn accepts_exact_shape() {
        assert!(is_kem_public_key_shape(&shaped(
            KEM_PUBLIC_KEY_LEN,
            KEM_PUBLIC_KEY_BODY_LEN
        )));
        assert!(is_kem_ciphertext_shape(&shaped(
            KEM_CIPHERTEXT_LEN,
            KEM_CIPHERTEXT_BODY_LEN
        )));
    }

    #[test]
    fn rejects_wrong_alg_length_or_header() {
        let mut v = shaped(KEM_PUBLIC_KEY_LEN, KEM_PUBLIC_KEY_BODY_LEN);
        v[1] = 0x01; // 0x0101 = ML-KEM-768 suite, not accepted by River
        assert!(!is_kem_public_key_shape(&v));
        let v = shaped(KEM_PUBLIC_KEY_LEN + 1, KEM_PUBLIC_KEY_BODY_LEN);
        assert!(!is_kem_public_key_shape(&v));
        let v = shaped(KEM_PUBLIC_KEY_LEN, KEM_PUBLIC_KEY_BODY_LEN - 1);
        assert!(!is_kem_public_key_shape(&v));
        assert!(!is_kem_public_key_shape(&[]));
        assert!(!is_kem_ciphertext_shape(&[0u8; 5]));
    }

    /// One fixed input, the digest it must give, and its exact encoding
    /// (contract-summary-determinism.md: hash, width, bytes kept, encoding).
    #[test]
    fn kem_key_digest_golden_vector() {
        let d = kem_public_key_digest(b"river");
        assert_eq!(hex(&d.0), KEM_KEY_DIGEST_GOLDEN);
        let mut enc = Vec::new();
        ciborium::ser::into_writer(&d, &mut enc).unwrap();
        assert_eq!(enc[0], 0x50, "a 16-byte CBOR byte string");
        assert_eq!(&enc[1..], &d.0);
        let back: KemKeyDigest = ciborium::de::from_reader(&enc[..]).unwrap();
        assert_eq!(back, d);
    }
    const KEM_KEY_DIGEST_GOLDEN: &str = "0c849b8de88ef99bc521258951c92dc1";

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// The lib-test half of `common/tests/pq_feature_sentinel_test.rs`: CI sets
    /// `RIVER_EXPECT_PQ_TESTS=1` on the lib step meant to run the `pq_kem` and
    /// `pq_secrets` unit tests, which a lost `--features` compiles out silently.
    #[test]
    fn the_post_quantum_unit_tests_are_compiled_in_where_ci_expects_them() {
        if std::env::var("RIVER_EXPECT_PQ_TESTS").as_deref() == Ok("1") {
            assert!(
                cfg!(feature = "pq-kem"),
                "RIVER_EXPECT_PQ_TESTS=1 but river-core was built without pq-kem"
            );
        }
    }
}
