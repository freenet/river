//! Who may sign an update: the hybrid key sets this build trusts, and the signed record that
//! replaces them (freenet/river#1161, the same design as freenet-core's `release_keys.rs`).
//!
//! # Two algorithms, two key sets
//!
//! A manifest is accepted only when ONE key set verifies EVERY algorithm in [`REQUIRED`]:
//! Ed25519 and ML-DSA-87. Forging an update therefore takes breaking both. The two sets are:
//!
//! - the **release** key set: the Ed25519 key in `update-pubkey.hex` plus an ML-DSA-87 key.
//!   Every normal release and the daily re-sign use it.
//! - the **recovery** key set: both keys derived from one seed that is kept offline. It is for
//!   when the release keys are lost, leaked or withdrawn: a manifest it signs is accepted
//!   whatever has happened to the release set. It also signs the
//!   update-keys record below. It does not lift the version floors (`highest_version` and
//!   `highest_sequence` in [`super::state`]): whoever holds both release keys and the update
//!   address can raise them, and an install that saw that refuses lower versions, recovery-signed
//!   ones too, until its update-state.json is deleted.
//!
//! A signature set that mixes entries from the two is refused.
//!
//! # Files
//!
//! `manifest.json.sigset` holds a [`freenet_crypto::SignatureSet`] over the manifest's exact
//! bytes under [`MANIFEST_DOMAIN`]. `manifest.json.sig`, the bare Ed25519 signature, is still
//! published for installs older than this code; this build never reads it.
//!
//! `manifest.json.keys`, normally absent, is the update-keys record ([`KeysRecord`]): it names
//! a new release key set of any size and any algorithms, or withdraws the current one, and is
//! signed by the recovery key set. The older 100-byte pointer record
//! ([`super::keyrecord`]) can replace only the Ed25519 half, because it has room for 32 bytes
//! and is itself signed with Ed25519 alone: whoever could forge it would still lack the
//! ML-DSA half.
//!
//! # Permanent constraints
//!
//! Installed copies keep the decoder they shipped with, so every signature set and record ever
//! published must stay readable by freenet-crypto 0.1.0: at most 16 entries, ascending by
//! algorithm id, unknown algorithms at most 64 KiB each. Entries beyond [`REQUIRED`] are
//! ignored, so a later release may add an algorithm.
//!
//! `examples/update_tool.rs` compiles this file too, so the signer and the app cannot differ.

use freenet_crypto::{AlgId, SignatureSet, VerifyingKey, VerifyingKeySet};

/// Signing domain of the manifest's signature set. Changing it makes every installed copy
/// refuse every later release.
pub const MANIFEST_DOMAIN: &[u8] = b"river-desktop update manifest v1";
/// Signing domain of the update-keys record.
pub const RECORD_DOMAIN: &[u8] = b"river-desktop update keys record v2";

/// What a key set must verify, all of it. Changing this affects only builds that carry the
/// change; installed copies keep requiring these two.
pub const REQUIRED: [AlgId; 2] = [AlgId::ED25519, AlgId::ML_DSA_87];

/// Largest signature set read, before it is authenticated. Two signatures take under 5 KiB;
/// the rest is room for algorithms added later.
pub const MAX_SIGSET_BYTES: u64 = 256 * 1024;
/// Largest update-keys record read.
pub const MAX_RECORD_BYTES: u64 = 512 * 1024;

/// Says that the release key set was withdrawn.
pub const WITHDRAWN: &str = "River's update key was withdrawn, so River will not update itself. \
     Download a new build from https://freenet.org/river/#desktop";

/// `keys_version` in `update-authority.toml`: the record version that the key sets compiled into
/// this build stand for. (A test checks it is there.)
pub fn shipped_keys_version() -> u32 {
    include_str!("../../update-authority.toml")
        .parse::<toml::Table>()
        .ok()
        .and_then(|t| t.get("keys_version")?.as_integer())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0)
}

/// Whether an Ed25519 `key` may verify manifests: a canonical point that is not weak (a
/// small-order key verifies forged signatures) and not all zero (the pointer record's
/// tombstone).
pub fn usable_ed25519(key: &[u8; 32]) -> bool {
    *key != [0; 32]
        && ed25519_dalek::VerifyingKey::from_bytes(key).is_ok_and(|k| !k.is_weak())
        && freenet_migrate::is_canonical_field_element(key)
}

/// The set `bytes` encodes, if it can verify an update: it decodes, holds a key for every
/// [`REQUIRED`] algorithm, and its Ed25519 key is usable.
pub fn parse_key_set(bytes: &[u8]) -> Result<VerifyingKeySet, String> {
    let set = VerifyingKeySet::from_bytes(bytes).map_err(|e| format!("not a key set: {e:?}"))?;
    if let Some(alg) = REQUIRED.iter().find(|a| set.get(**a).is_none()) {
        return Err(format!("the key set has no {alg} key"));
    }
    match ed25519_of(&set) {
        Some(k) if usable_ed25519(&k) => Ok(set),
        _ => Err("the key set's Ed25519 key is not usable".into()),
    }
}

/// The Ed25519 key in `set`.
pub fn ed25519_of(set: &VerifyingKeySet) -> Option<[u8; 32]> {
    set.get(AlgId::ED25519)?.body().try_into().ok()
}

/// `set` with its Ed25519 key replaced by `key`, every other key kept.
pub fn with_ed25519(set: &VerifyingKeySet, key: &[u8; 32]) -> Result<VerifyingKeySet, String> {
    let new = VerifyingKey::new(AlgId::ED25519, key.to_vec()).map_err(|e| format!("{e:?}"))?;
    let mut keys: Vec<VerifyingKey> = set
        .keys()
        .iter()
        .filter(|k| k.alg() != AlgId::ED25519)
        .cloned()
        .collect();
    keys.push(new);
    VerifyingKeySet::new(keys).map_err(|e| format!("{e:?}"))
}

/// The key sets manifests are judged by right now.
#[derive(Clone, Debug)]
pub struct TrustedKeys {
    /// The release key set, or why there is none.
    pub release: Result<VerifyingKeySet, String>,
    pub recovery: Option<VerifyingKeySet>,
}

/// Why a signature set was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rejected {
    /// This build was compiled without a required algorithm, or trusts no key set at all.
    CannotVerify,
    /// Malformed, or not signed by a trusted key set.
    BadSignature,
    /// The recovery set did not sign it, and there is no release set, for this reason.
    NoReleaseKeys(String),
}

impl TrustedKeys {
    /// Check that one trusted key set made every required signature in `sigset` over `payload`.
    pub fn verify(&self, domain: &[u8], payload: &[u8], sigset: &[u8]) -> Result<(), Rejected> {
        if REQUIRED.iter().any(|a| !a.is_supported()) {
            return Err(Rejected::CannotVerify);
        }
        let sigs = (sigset.len() as u64 <= MAX_SIGSET_BYTES)
            .then(|| SignatureSet::from_bytes(sigset).ok())
            .flatten();
        let signed_by = |set: &VerifyingKeySet| {
            sigs.as_ref()
                .is_some_and(|s| set.verify(&REQUIRED, domain, payload, s).is_ok())
        };
        if self.recovery.as_ref().is_some_and(signed_by) {
            return Ok(());
        }
        match &self.release {
            Ok(set) if signed_by(set) => Ok(()),
            Ok(_) => Err(Rejected::BadSignature),
            Err(why) => Err(Rejected::NoReleaseKeys(why.clone())),
        }
    }
}

/// Starts every update-keys record, so it cannot be taken for anything else.
const RECORD_MAGIC: &[u8] = b"river-update-keys-v2\n";

/// The update-keys record: which release key set to trust from now on.
///
/// ```text
/// "river-update-keys-v2\n" || version u32 BE || length u32 BE || key set || signature set
/// ```
///
/// The key set is a tagged [`VerifyingKeySet`], or empty to withdraw the release keys. The
/// signature set is the recovery key set's, under [`RECORD_DOMAIN`], over everything before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeysRecord {
    /// Only rises, on one line with the pointer record's versions.
    pub version: u32,
    /// `None`: no release key set is trusted.
    pub keys: Option<VerifyingKeySet>,
}

impl KeysRecord {
    /// The bytes the recovery key set signs.
    pub fn signed_bytes(&self) -> Vec<u8> {
        let keys = self.keys.as_ref().map_or_else(Vec::new, |k| k.to_bytes());
        let mut out = RECORD_MAGIC.to_vec();
        out.extend_from_slice(&self.version.to_be_bytes());
        out.extend_from_slice(&(keys.len() as u32).to_be_bytes());
        out.extend_from_slice(&keys);
        out
    }

    /// The record in `bytes`, if `recovery` signed it and it names a usable key set or
    /// withdraws. Nothing after the magic is interpreted before the signature verifies, except
    /// the length that says where the signature starts.
    pub fn open(bytes: &[u8], recovery: &VerifyingKeySet) -> Result<KeysRecord, String> {
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err("the update-keys record is too large".into());
        }
        let short = || "not an update-keys record".to_string();
        let head = bytes.strip_prefix(RECORD_MAGIC).ok_or_else(short)?;
        let (version, head) = head.split_first_chunk::<4>().ok_or_else(short)?;
        let (len, head) = head.split_first_chunk::<4>().ok_or_else(short)?;
        let len = u32::from_be_bytes(*len) as usize;
        let (keys, sigset) = head.split_at_checked(len).ok_or_else(short)?;
        let signed = &bytes[..bytes.len() - sigset.len()];
        TrustedKeys {
            release: Err(String::new()),
            recovery: Some(recovery.clone()),
        }
        .verify(RECORD_DOMAIN, signed, sigset)
        .map_err(|_| "the update-keys record is not signed by the recovery keys".to_string())?;
        let record = KeysRecord {
            version: u32::from_be_bytes(*version),
            keys: if keys.is_empty() {
                None
            } else {
                Some(parse_key_set(keys)?)
            },
        };
        // One spelling per record, as for the manifest.
        (record.signed_bytes() == signed)
            .then_some(record)
            .ok_or_else(short)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use freenet_crypto::{Signature, SigningKeySet, signed_message};

    /// The recovery seed tests use.
    pub const RECOVERY: u8 = 240;

    pub fn ed(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn pq(seed: u8) -> SigningKeySet {
        SigningKeySet::from_seed(&[seed; 32], &[AlgId::ML_DSA_87]).unwrap()
    }

    /// The key set of Ed25519 key `e` and ML-DSA key `p`.
    pub fn key_set(e: u8, p: u8) -> VerifyingKeySet {
        let mut keys = pq(p).verifying_keys().keys().to_vec();
        let ed = ed(e).verifying_key().to_bytes().to_vec();
        keys.push(VerifyingKey::new(AlgId::ED25519, ed).unwrap());
        VerifyingKeySet::new(keys).unwrap()
    }

    fn entries(e: u8, p: u8, domain: &[u8], payload: &[u8]) -> Vec<Signature> {
        let msg = signed_message(domain, AlgId::ED25519, payload).unwrap();
        let mut sigs = pq(p).sign(domain, payload).unwrap().signatures().to_vec();
        sigs.push(Signature::new(AlgId::ED25519, ed(e).sign(&msg).to_bytes().to_vec()).unwrap());
        sigs
    }

    /// The signature set those two keys make.
    pub fn sigset(e: u8, p: u8, domain: &[u8], payload: &[u8]) -> Vec<u8> {
        SignatureSet::new(entries(e, p, domain, payload))
            .unwrap()
            .to_bytes()
    }

    /// Trusts release keys (`e`, `p`) and the recovery set.
    pub fn trusted(e: u8, p: u8) -> TrustedKeys {
        TrustedKeys {
            release: Ok(key_set(e, p)),
            recovery: Some(key_set(RECOVERY, RECOVERY)),
        }
    }

    /// A record signed by `signer` (its Ed25519 and ML-DSA seed).
    pub fn keys_record(signer: u8, version: u32, keys: Option<VerifyingKeySet>) -> Vec<u8> {
        let mut bytes = KeysRecord { version, keys }.signed_bytes();
        let sigs = sigset(signer, signer, RECORD_DOMAIN, &bytes);
        bytes.extend_from_slice(&sigs);
        bytes
    }

    const D: &[u8] = MANIFEST_DOMAIN;

    #[test]
    fn this_build_supports_every_required_algorithm() {
        assert!(REQUIRED.iter().all(|a| a.is_supported()));
        assert!(freenet_crypto::contains_post_quantum(&REQUIRED));
        assert!(REQUIRED.contains(&AlgId::ED25519));
    }

    #[test]
    fn either_key_set_verifies_alone_and_a_mix_does_not() {
        let keys = trusted(1, 2);
        assert_eq!(keys.verify(D, b"m", &sigset(1, 2, D, b"m")), Ok(()));
        assert_eq!(
            keys.verify(D, b"m", &sigset(RECOVERY, RECOVERY, D, b"m")),
            Ok(())
        );
        for (e, p) in [(1, RECOVERY), (RECOVERY, 2), (1, 3), (3, 2), (3, 3)] {
            assert_eq!(
                keys.verify(D, b"m", &sigset(e, p, D, b"m")),
                Err(Rejected::BadSignature),
                "Ed25519 {e} with ML-DSA {p}"
            );
        }
    }

    #[test]
    fn every_required_signature_must_be_there_and_be_right() {
        let keys = trusted(1, 2);
        let all = entries(1, 2, D, b"m");
        for missing in 0..all.len() {
            let mut some = all.clone();
            some.remove(missing);
            let bytes = SignatureSet::new(some).unwrap().to_bytes();
            assert_eq!(
                keys.verify(D, b"m", &bytes),
                Err(Rejected::BadSignature),
                "without entry {missing}"
            );
        }
        for broken in 0..all.len() {
            let mut some = all.clone();
            let mut body = some[broken].body().to_vec();
            body[0] ^= 1;
            some[broken] = Signature::new(some[broken].alg(), body).unwrap();
            let bytes = SignatureSet::new(some).unwrap().to_bytes();
            assert_eq!(
                keys.verify(D, b"m", &bytes),
                Err(Rejected::BadSignature),
                "with entry {broken} altered"
            );
        }
        let good = sigset(1, 2, D, b"m");
        let other_domain = sigset(1, 2, RECORD_DOMAIN, b"m");
        for (name, bytes) in [
            ("empty", vec![]),
            ("truncated", good[..good.len() - 1].to_vec()),
            ("trailing byte", [good.clone(), vec![0]].concat()),
            ("too large", vec![0; MAX_SIGSET_BYTES as usize + 1]),
            ("another domain", other_domain),
        ] {
            assert_eq!(
                keys.verify(D, b"m", &bytes),
                Err(Rejected::BadSignature),
                "{name}"
            );
        }
        assert_eq!(keys.verify(D, b"other", &good), Err(Rejected::BadSignature));
    }

    /// A later release may add an algorithm: this build ignores the entry.
    #[test]
    fn a_future_algorithm_is_ignored() {
        let mut sigs = entries(1, 2, D, b"m");
        sigs.push(Signature::new(AlgId(0x0042), vec![7; 60_000]).unwrap());
        let bytes = SignatureSet::new(sigs).unwrap().to_bytes();
        assert_eq!(trusted(1, 2).verify(D, b"m", &bytes), Ok(()));
    }

    #[test]
    fn without_release_keys_only_the_recovery_set_is_accepted_and_the_reason_is_given() {
        let keys = TrustedKeys {
            release: Err("why".into()),
            ..trusted(1, 2)
        };
        assert_eq!(
            keys.verify(D, b"m", &sigset(1, 2, D, b"m")),
            Err(Rejected::NoReleaseKeys("why".into()))
        );
        assert_eq!(
            keys.verify(D, b"m", &sigset(RECOVERY, RECOVERY, D, b"m")),
            Ok(())
        );
    }

    #[test]
    fn a_key_set_that_could_not_verify_an_update_is_refused() {
        assert!(parse_key_set(&key_set(1, 2).to_bytes()).is_ok());
        assert!(parse_key_set(b"").is_err());
        assert!(parse_key_set(b"junk").is_err());
        let only_pq = pq(2).verifying_keys().to_bytes();
        assert!(parse_key_set(&only_pq).unwrap_err().contains("no "));
        let mut identity = [0u8; 32];
        identity[0] = 1;
        for weak in [[0u8; 32], identity] {
            let set = with_ed25519(&key_set(1, 2), &weak).unwrap();
            assert!(parse_key_set(&set.to_bytes()).is_err());
        }
    }

    #[test]
    fn replacing_the_ed25519_key_keeps_the_others() {
        let key = ed(9).verifying_key().to_bytes();
        assert_eq!(with_ed25519(&key_set(1, 2), &key).unwrap(), key_set(9, 2));
        assert_eq!(ed25519_of(&key_set(9, 2)), Some(key));
    }

    #[test]
    fn a_record_round_trips_and_only_the_recovery_set_can_sign_it() {
        let recovery = key_set(RECOVERY, RECOVERY);
        for keys in [Some(key_set(3, 4)), None] {
            let record = KeysRecord { version: 7, keys };
            let bytes = keys_record(RECOVERY, 7, record.keys.clone());
            assert_eq!(KeysRecord::open(&bytes, &recovery), Ok(record));
        }
        // The release keys, a stranger, and one forged half each.
        for signer in [1, 9] {
            let bytes = keys_record(signer, 7, None);
            assert!(KeysRecord::open(&bytes, &recovery).is_err());
        }
        for (e, p) in [(RECOVERY, 9), (9, RECOVERY)] {
            let mut bytes = KeysRecord {
                version: 7,
                keys: None,
            }
            .signed_bytes();
            let sigs = sigset(e, p, RECORD_DOMAIN, &bytes);
            bytes.extend_from_slice(&sigs);
            assert!(KeysRecord::open(&bytes, &recovery).is_err());
        }
    }

    #[test]
    fn an_altered_or_truncated_record_is_refused() {
        let recovery = key_set(RECOVERY, RECOVERY);
        let good = keys_record(RECOVERY, 7, Some(key_set(3, 4)));
        // Every header byte, one inside the key set, one inside the signatures.
        for at in (0..RECORD_MAGIC.len() + 8).chain([100, good.len() - 1]) {
            let mut bad = good.clone();
            bad[at] ^= 1;
            assert!(KeysRecord::open(&bad, &recovery).is_err(), "byte {at}");
        }
        for len in [0, 5, 25, 29, 100, good.len() - 1] {
            assert!(KeysRecord::open(&good[..len], &recovery).is_err());
        }
        assert!(KeysRecord::open(&[good, vec![0]].concat(), &recovery).is_err());
        // Signed, but naming a key set that could verify nothing.
        let useless = pq(4).verifying_keys();
        assert!(KeysRecord::open(&keys_record(RECOVERY, 7, Some(useless)), &recovery).is_err());
    }
}
