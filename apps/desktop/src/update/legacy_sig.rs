//! `manifest.json.sig`: the bare Ed25519 signature that River before freenet/river#1161 checks.
//!
//! The app no longer reads it. It stays published, and correct, so that those installs can
//! still update to a build that requires both signatures ([`super::keys`]). Only the signing
//! tool (`examples/update_tool.rs`) and tests compile this file.
//!
//! The Ed25519 release key therefore signs two messages per manifest: this one, and the framed
//! message of its entry in the signature set. They cannot be confused: this one starts with
//! [`SIGN_DOMAIN`], the framed one with a four-byte length.

use ed25519_dalek::{Signature, VerifyingKey};

use super::keys::usable_ed25519;
use super::manifest::{MAX_MANIFEST_BYTES, Manifest, Refusal, parse_canonical};

/// Prefixed to the manifest bytes before signing, so a signature made for this purpose cannot
/// be a valid signature on anything else River's key might sign (and vice versa).
pub const SIGN_DOMAIN: &[u8] = b"river-update-manifest-v1\n";

/// The bytes the signature covers.
pub fn signed_bytes(manifest: &[u8]) -> Vec<u8> {
    [SIGN_DOMAIN, manifest].concat()
}

/// Check a manifest the way installs older than freenet/river#1161 do.
pub fn verify_and_parse_legacy(
    manifest: &[u8],
    signature: &[u8],
    pubkey: &[u8; 32],
) -> Result<Manifest, Refusal> {
    if !usable_ed25519(pubkey) {
        return Err(Refusal::BadKey);
    }
    if manifest.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(Refusal::TooLarge);
    }
    let signature: [u8; 64] = signature.try_into().map_err(|_| Refusal::BadSignature)?;
    let key = VerifyingKey::from_bytes(pubkey).map_err(|_| Refusal::BadKey)?;
    key.verify_strict(&signed_bytes(manifest), &Signature::from_bytes(&signature))
        .map_err(|_| Refusal::BadSignature)?;
    parse_canonical(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::keys::tests::ed;
    use crate::update::manifest::tests::manifest;
    use ed25519_dalek::Signer;

    fn sign(seed: u8, bytes: &[u8]) -> Vec<u8> {
        ed(seed).sign(&signed_bytes(bytes)).to_bytes().to_vec()
    }

    fn pubkey(seed: u8) -> [u8; 32] {
        ed(seed).verifying_key().to_bytes()
    }

    #[test]
    fn a_good_signature_verifies_and_a_hostile_one_does_not() {
        let m = manifest("0.2.0", 5);
        let bytes = m.canonical_bytes();
        let sig = sign(1, &bytes);
        assert_eq!(verify_and_parse_legacy(&bytes, &sig, &pubkey(1)), Ok(m));
        let mut flipped = sig.clone();
        flipped[0] ^= 1;
        let bare = ed(1).sign(&bytes).to_bytes().to_vec();
        for (name, sig, key) in [
            ("empty", vec![], 1),
            ("short", sig[..63].to_vec(), 1),
            ("long", [sig.clone(), vec![0]].concat(), 1),
            ("flipped", flipped, 1),
            ("other key", sig.clone(), 2),
            ("no domain separation", bare, 1),
        ] {
            assert_eq!(
                verify_and_parse_legacy(&bytes, &sig, &pubkey(key)),
                Err(Refusal::BadSignature),
                "{name}"
            );
        }
    }

    /// Small-order public keys (the all-zero placeholder, the identity point, others) with the
    /// signatures that would verify under a lax check: R the identity, S zero. They are refused
    /// as keys, whatever the manifest.
    #[test]
    fn small_order_keys_are_refused() {
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let mut minus_one = [0xffu8; 32];
        minus_one[0] = 0xec;
        minus_one[31] = 0x7f;
        let mut forged = identity.to_vec();
        forged.extend_from_slice(&[0u8; 32]);
        let bytes = manifest("0.2.0", 5).canonical_bytes();
        for key in [[0u8; 32], identity, minus_one] {
            for sig in [forged.clone(), vec![0u8; 64]] {
                assert_eq!(
                    verify_and_parse_legacy(&bytes, &sig, &key),
                    Err(Refusal::BadKey)
                );
            }
        }
    }
}
