//! Tests of the update keys committed for releases, and of signatures the real keys made.
//!
//! `tests/fixtures/update-keys/` holds a manifest no River would act on (channel `fixture`,
//! version 0.0.0, expired in 1970), signed once by each real key set. It shows that the private
//! keys behind the committed sets exist and match, and fails if a later freenet-crypto stops
//! reading what installed copies read.

use freenet_crypto::VerifyingKeySet;

use super::keys::{self, TrustedKeys, ed25519_of, parse_key_set};
use super::manifest::{Refusal, verify_and_parse};
use super::{keyrecord, manifest};

const PUBKEY: &str = include_str!("../../update-pubkey.hex");
const RELEASE: &str = include_str!("../../update-keyset.hex");
const RECOVERY: &str = include_str!("../../update-recovery-keyset.hex");

/// The one line of lowercase hex a key file holds.
fn line(text: &str) -> &str {
    let line = text.trim_end_matches(['\r', '\n']);
    assert!(
        line.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "a key file is one line of lowercase hex"
    );
    line
}

fn set(text: &str) -> VerifyingKeySet {
    parse_key_set(&hex::decode(line(text)).unwrap()).unwrap()
}

#[test]
fn the_committed_key_sets_are_usable_and_share_no_key() {
    let (release, recovery) = (set(RELEASE), set(RECOVERY));
    for key in release.keys() {
        assert!(!recovery.keys().contains(key), "{} is in both", key.alg());
    }
}

/// Installs older than the key sets verify `.sig` with the key in `update-pubkey.hex`, which the
/// pinned pointer record also names.
#[test]
fn the_release_set_holds_the_ed25519_key_older_installs_trust() {
    let key = ed25519_of(&set(RELEASE)).unwrap();
    assert_eq!(hex::encode(key), line(PUBKEY));
    let authority = keyrecord::Authority::shipped().unwrap();
    assert_eq!(
        keyrecord::effective(Some(&authority), None),
        keyrecord::Effective::Key(key)
    );
}

#[test]
fn the_keys_version_is_not_behind_the_pinned_record() {
    let authority = keyrecord::Authority::shipped().unwrap();
    let pinned = keyrecord::version(Some(&authority), None).unwrap();
    assert!(keys::shipped_keys_version() >= pinned);
}

/// `keys_version` and the SHA-256 of the release key set it stands for.
const VERSIONED: (u32, &str) = (
    1,
    "d8c52e10d23b5074eaab6c122a3b04173cdd32b198e6210dd9d413865acee5f5",
);

/// An install that kept an older update-keys record would let it override new compiled-in keys
/// that came without a higher version. If this fails, you changed the release key set: raise
/// `keys_version` in update-authority.toml as it says there, then update both values above.
#[test]
fn a_new_release_key_set_comes_with_a_new_keys_version() {
    use sha2::{Digest, Sha256};
    let hash = hex::encode(Sha256::digest(set(RELEASE).to_bytes()));
    assert_eq!((keys::shipped_keys_version(), hash.as_str()), VERSIONED);
}

/// Seeds anyone can guess. Placeholders made from them must never be merged.
#[test]
fn the_committed_keys_are_not_placeholders() {
    use freenet_crypto::{AlgId, SigningKeySet};
    for byte in 0..=255u8 {
        let guess = SigningKeySet::from_seed(&[byte; 32], &[AlgId::ML_DSA_87])
            .unwrap()
            .verifying_keys();
        for (name, text) in [("release", RELEASE), ("recovery", RECOVERY)] {
            assert_ne!(
                set(text).get(AlgId::ML_DSA_87),
                guess.get(AlgId::ML_DSA_87),
                "the {name} key set comes from the public seed {byte:#04x} repeated"
            );
        }
    }
}

#[test]
fn each_committed_key_set_verifies_the_fixture_it_signed_and_not_the_other() {
    let only = |text| TrustedKeys {
        release: Ok(set(text)),
        recovery: None,
    };
    let manifest: &[u8] = include_bytes!("../../tests/fixtures/update-keys/manifest.json");
    let by_release: &[u8] = include_bytes!("../../tests/fixtures/update-keys/release.sigset");
    let by_recovery: &[u8] = include_bytes!("../../tests/fixtures/update-keys/recovery.sigset");
    let m = verify_and_parse(manifest, by_release, &only(RELEASE)).unwrap();
    assert_eq!(
        verify_and_parse(manifest, by_recovery, &only(RECOVERY)),
        Ok(m.clone())
    );
    for (sigs, keys) in [(by_release, RECOVERY), (by_recovery, RELEASE)] {
        assert_eq!(
            verify_and_parse(manifest, sigs, &only(keys)),
            Err(Refusal::BadSignature)
        );
    }
    // Nothing River could be made to install.
    assert_eq!(m.channel, "fixture");
    assert_eq!(m.version, "0.0.0");
    assert!(m.expires_at < 1_000_000);
    assert!(matches!(
        manifest::evaluate(
            &m,
            crate::release::Version(0, 0, 0),
            super::CHANNEL,
            "linux-x86_64",
            0,
            manifest::Trust::default(),
        ),
        Err(Refusal::WrongChannel { .. })
    ));
}

/// A build made with the keys in its environment has these ones.
#[test]
fn a_configured_build_has_the_committed_keys() {
    if let Some(built) = option_env!("RIVER_UPDATE_KEYSET_HEX") {
        assert_eq!(built, line(RELEASE));
    }
    if let Some(built) = option_env!("RIVER_UPDATE_RECOVERY_KEYSET_HEX") {
        assert_eq!(built, line(RECOVERY));
    }
}
