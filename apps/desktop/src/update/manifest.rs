//! The signed update manifest: its format, its signature, and the rules that decide whether a
//! manifest that verifies is acceptable.
//!
//! # Format
//!
//! The manifest is one JSON object in a fixed, compact form: fields in the order of
//! [`Manifest`], artifact names sorted, no whitespace. `manifest.json.sigset` next to it holds
//! an Ed25519 and an ML-DSA-87 signature over the manifest's exact bytes ([`super::keys`], which
//! also says what the older `manifest.json.sig` is still for).
//!
//! The verifier checks both signatures over the received bytes first, parses second, and then
//! requires that serializing what it parsed gives back exactly the bytes it received. So a
//! manifest has one spelling: duplicate keys, extra fields, reordered keys, odd whitespace or
//! escapes are all refused, and nothing is trusted that the signature did not cover. The signer
//! (`examples/update_tool.rs`) writes the same form by serializing a [`Manifest`].
//!
//! # Rules a verified manifest must still pass
//!
//! A signature proves Ian's key signed those bytes at some time, not that they are current.
//! [`evaluate`] therefore also applies:
//!
//! - **Channel**: it must equal this build's channel.
//! - **Expiry**: a manifest past its `expires_at` is refused, so an attacker who can only
//!   replay old signed files cannot hold users on an old version forever, nor hide a newer
//!   one. A `released_at` far in the future is refused too (a bad clock cannot make an old
//!   manifest look young, but cannot be told apart from a forged date either).
//! - **Replay**: `sequence` must be at least the highest one this install has accepted. The
//!   signing tool sets it to the unix time of signing, so it rises with every signing. The
//!   same sequence is accepted again (re-fetching the current manifest). A sequence more than a
//!   day above the clock is refused, so a mis-signed huge value cannot wedge every client.
//! - **Build floors**: a build can carry a minimum version and sequence
//!   (`RIVER_UPDATE_MIN_VERSION`, `RIVER_UPDATE_MIN_SEQUENCE`) that start the two floors above
//!   zero, so a fresh install does not accept an old, unexpired manifest.
//! - **Rollback**: `version` must be at least the highest version this install has accepted.
//! - **Downgrade**: a manifest whose version is not above the running one offers nothing.
//! - **Platform**: it must carry an artifact for this platform.
//!
//! The highest accepted sequence and version live in the update state file
//! ([`super::state`]); they only ever rise.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::keys::{MANIFEST_DOMAIN, Rejected, TrustedKeys};
use crate::release::{Version, parse_version};

/// Largest manifest accepted. It is read before it is authenticated.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
/// Largest artifact a manifest may announce.
pub const MAX_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;
/// How far ahead of the clock `released_at` may be (clock skew).
pub const MAX_FUTURE_SKEW_SECS: u64 = 24 * 60 * 60;
/// The only format this build reads.
pub const FORMAT: u32 = 1;

/// One downloadable build for one platform.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub url: String,
    /// Lowercase hex SHA-256 of the artifact file.
    pub sha256: String,
    pub size: u64,
}

/// The signed manifest. Field order is the serialized order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub channel: String,
    /// `MAJOR.MINOR.PATCH` of the newest release.
    pub version: String,
    /// Rises with every signing (see the module comment).
    pub sequence: u64,
    /// Unix seconds.
    pub released_at: u64,
    /// Unix seconds; the manifest is refused after this.
    pub expires_at: u64,
    /// Builds older than this are told the update is required (they are never forced).
    pub min_supported: String,
    /// Plain-text release notes, shown to the user.
    pub notes: String,
    /// Platform key (`linux-x86_64`, ...) to build.
    pub artifacts: BTreeMap<String, Artifact>,
}

impl Manifest {
    /// The canonical bytes: what gets signed and served.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a Manifest always serializes")
    }
}

/// Why a manifest was refused. `Display` is for logs and the settings screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    TooLarge,
    BadSignature,
    BadKey,
    /// The release keys are not trusted, for this reason, and the recovery keys did not sign it.
    NoReleaseKeys(String),
    Malformed(String),
    /// Verified, but not in canonical form.
    NotCanonical,
    WrongChannel {
        got: String,
    },
    Expired,
    FromTheFuture,
    /// The sequence is the unix time of signing, so one far above the clock is a mistake (or
    /// an attack) that would otherwise make every client refuse all real manifests.
    SequenceFromTheFuture,
    Replay {
        sequence: u64,
        highest: u64,
    },
    Rollback {
        version: Version,
        highest: Version,
    },
    NoArtifactForPlatform(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::TooLarge => write!(f, "the update manifest is too large"),
            Refusal::BadSignature => write!(f, "the update manifest's signature is not valid"),
            Refusal::BadKey => write!(f, "this build has no valid update key"),
            Refusal::NoReleaseKeys(why) => write!(f, "{why}"),
            Refusal::Malformed(why) => write!(f, "the update manifest is malformed: {why}"),
            Refusal::NotCanonical => write!(f, "the update manifest is not in canonical form"),
            Refusal::WrongChannel { got } => {
                write!(f, "the update manifest is for channel {got:?}")
            }
            Refusal::Expired => write!(
                f,
                "the update manifest has expired (River's publisher has not signed a new one \
                 recently)"
            ),
            Refusal::SequenceFromTheFuture => {
                write!(
                    f,
                    "the update manifest's sequence number is far ahead of the clock"
                )
            }
            Refusal::FromTheFuture => write!(f, "the update manifest is dated in the future"),
            Refusal::Replay { sequence, highest } => write!(
                f,
                "the update manifest (sequence {sequence}) is older than one already seen \
                 ({highest})"
            ),
            Refusal::Rollback { version, highest } => write!(
                f,
                "the update manifest names {version}, older than {highest}, which was already \
                 offered"
            ),
            Refusal::NoArtifactForPlatform(p) => {
                write!(f, "the update manifest has no build for {p}")
            }
        }
    }
}

/// Check the signatures in `sigset` over `manifest` under `keys`, then parse it and require
/// canonical form. Nothing is parsed before the signatures verify.
pub fn verify_and_parse(
    manifest: &[u8],
    sigset: &[u8],
    keys: &TrustedKeys,
) -> Result<Manifest, Refusal> {
    if manifest.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(Refusal::TooLarge);
    }
    keys.verify(MANIFEST_DOMAIN, manifest, sigset)
        .map_err(|r| match r {
            Rejected::CannotVerify => Refusal::BadKey,
            Rejected::BadSignature => Refusal::BadSignature,
            Rejected::NoReleaseKeys(why) => Refusal::NoReleaseKeys(why),
        })?;
    parse_canonical(manifest)
}

/// Parse a manifest whose signature has been checked, and require canonical form.
pub(super) fn parse_canonical(manifest: &[u8]) -> Result<Manifest, Refusal> {
    let parsed: Manifest =
        serde_json::from_slice(manifest).map_err(|e| Refusal::Malformed(e.to_string()))?;
    if parsed.canonical_bytes() != manifest {
        return Err(Refusal::NotCanonical);
    }
    validate(&parsed)?;
    Ok(parsed)
}

/// Field-level checks that hold for every manifest, whatever the running build.
fn validate(m: &Manifest) -> Result<(), Refusal> {
    let bad = |why: &str| Refusal::Malformed(why.to_string());
    if m.format != FORMAT {
        return Err(bad("unknown format"));
    }
    if m.channel.is_empty()
        || m.channel.len() > 32
        || !m.channel.bytes().all(|b| b.is_ascii_lowercase())
    {
        return Err(bad("bad channel"));
    }
    parse_version(&m.version).map_err(|e| bad(&e))?;
    parse_version(&m.min_supported).map_err(|e| bad(&e))?;
    if m.expires_at <= m.released_at {
        return Err(bad("expires_at is not after released_at"));
    }
    if m.notes.len() > 8 * 1024 {
        return Err(bad("notes are too long"));
    }
    if m.artifacts.is_empty() || m.artifacts.len() > 16 {
        return Err(bad("wrong number of artifacts"));
    }
    for (name, a) in &m.artifacts {
        if name.is_empty()
            || name.len() > 32
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(bad("bad artifact name"));
        }
        if a.url.len() > 2048 || !a.url.is_ascii() || a.url.bytes().any(|b| b <= b' ' || b == 0x7f)
        {
            return Err(bad("bad artifact url"));
        }
        if a.sha256.len() != 64
            || !a
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(bad("bad artifact sha256"));
        }
        if a.size == 0 || a.size > MAX_ARTIFACT_BYTES {
            return Err(bad("bad artifact size"));
        }
    }
    Ok(())
}

/// What this install has already accepted. Both only rise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trust {
    pub highest_sequence: u64,
    pub highest_version: Option<Version>,
}

impl Trust {
    /// The state after accepting `m`.
    pub fn accepting(self, m: &Manifest) -> Trust {
        let version = parse_version(&m.version).ok();
        Trust {
            highest_sequence: self.highest_sequence.max(m.sequence),
            highest_version: self.highest_version.max(version),
        }
    }
}

/// An update the manifest offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub version: Version,
    pub notes: String,
    pub artifact: Artifact,
    /// The running build is older than `min_supported`.
    pub required: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The manifest is current and names nothing newer than what runs.
    UpToDate,
    Available(Offer),
}

/// What a verified manifest means for the running build. Pure: the clock and the trust state
/// come in as arguments.
pub fn evaluate(
    m: &Manifest,
    running: Version,
    channel: &str,
    platform: &str,
    now: u64,
    trust: Trust,
) -> Result<Verdict, Refusal> {
    if m.channel != channel {
        return Err(Refusal::WrongChannel {
            got: m.channel.clone(),
        });
    }
    if now > m.expires_at {
        return Err(Refusal::Expired);
    }
    if m.released_at > now.saturating_add(MAX_FUTURE_SKEW_SECS) {
        return Err(Refusal::FromTheFuture);
    }
    if m.sequence > now.saturating_add(MAX_FUTURE_SKEW_SECS) {
        return Err(Refusal::SequenceFromTheFuture);
    }
    if m.sequence < trust.highest_sequence {
        return Err(Refusal::Replay {
            sequence: m.sequence,
            highest: trust.highest_sequence,
        });
    }
    let version = parse_version(&m.version).map_err(Refusal::Malformed)?;
    if let Some(highest) = trust.highest_version
        && version < highest
    {
        return Err(Refusal::Rollback { version, highest });
    }
    if version <= running {
        return Ok(Verdict::UpToDate);
    }
    let artifact = m
        .artifacts
        .get(platform)
        .ok_or_else(|| Refusal::NoArtifactForPlatform(platform.to_string()))?
        .clone();
    let min = parse_version(&m.min_supported).map_err(Refusal::Malformed)?;
    Ok(Verdict::Available(Offer {
        version,
        notes: m.notes.clone(),
        artifact,
        required: running < min,
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::update::keys::tests::{sigset, trusted};

    pub const NOW: u64 = 1_800_000_000;

    /// Trusts the release keys of Ed25519 seed `seed` and ML-DSA seed 1.
    pub fn keys(seed: u8) -> TrustedKeys {
        trusted(seed, 1)
    }

    pub fn manifest(version: &str, sequence: u64) -> Manifest {
        let mut artifacts = BTreeMap::new();
        artifacts.insert(
            "linux-x86_64".to_string(),
            Artifact {
                url: "https://example.org/river.tar.gz".into(),
                sha256: "ab".repeat(32),
                size: 1000,
            },
        );
        Manifest {
            format: FORMAT,
            channel: "stable".into(),
            version: version.into(),
            sequence,
            released_at: NOW - 100,
            expires_at: NOW + 100_000,
            min_supported: "0.1.0".into(),
            notes: "notes".into(),
            artifacts,
        }
    }

    pub fn sign(seed: u8, bytes: &[u8]) -> Vec<u8> {
        sigset(seed, 1, MANIFEST_DOMAIN, bytes)
    }

    pub fn signed(m: &Manifest) -> (Vec<u8>, Vec<u8>) {
        let bytes = m.canonical_bytes();
        let sig = sign(1, &bytes);
        (bytes, sig)
    }

    fn v(s: &str) -> Version {
        parse_version(s).unwrap()
    }

    #[test]
    fn a_good_manifest_verifies_and_round_trips() {
        let m = manifest("0.2.0", 5);
        let (bytes, sig) = signed(&m);
        assert_eq!(verify_and_parse(&bytes, &sig, &keys(1)).unwrap(), m);
    }

    #[test]
    fn hostile_signatures_are_refused() {
        let m = manifest("0.2.0", 5);
        let (bytes, sig) = signed(&m);
        let mut tampered = bytes.clone();
        let at = tampered.iter().position(|&b| b == b'5').unwrap();
        tampered[at] = b'6';
        // What installs older than the signature set check: not enough here.
        let legacy = {
            use ed25519_dalek::Signer;
            let signed = crate::update::legacy_sig::signed_bytes(&bytes);
            crate::update::keys::tests::ed(1).sign(&signed).to_bytes()
        };
        // The rest of the ways to get a signature set wrong are tested in `keys`.
        for (name, bytes, sig, by) in [
            ("empty signature", &bytes, vec![], 1),
            ("tampered manifest", &tampered, sig.clone(), 1),
            ("other key", &bytes, sig.clone(), 2),
            ("legacy signature", &bytes, legacy.to_vec(), 1),
        ] {
            assert_eq!(
                verify_and_parse(bytes, &sig, &keys(by)),
                Err(Refusal::BadSignature),
                "{name}"
            );
        }
    }

    /// The signature is checked before anything is parsed: bytes that are not JSON with a bad
    /// signature are a bad signature, not a malformed manifest.
    #[test]
    fn the_signature_is_checked_before_parsing() {
        for garbage in [&b"not json at all"[..], b"{", b"\xff\xfe\x00", b""] {
            assert_eq!(
                verify_and_parse(garbage, &[7u8; 64], &keys(1)),
                Err(Refusal::BadSignature)
            );
        }
    }

    #[test]
    fn a_sequence_far_ahead_of_the_clock_is_refused() {
        let fresh = Trust::default();
        let ok = manifest("0.2.0", NOW + MAX_FUTURE_SKEW_SECS);
        assert!(eval(&ok, "0.1.0", NOW, fresh).is_ok());
        for sequence in [NOW + MAX_FUTURE_SKEW_SECS + 1, u64::MAX] {
            let bad = manifest("0.2.0", sequence);
            assert_eq!(
                eval(&bad, "0.1.0", NOW, fresh),
                Err(Refusal::SequenceFromTheFuture)
            );
        }
    }

    #[test]
    fn build_floors_refuse_older_manifests_on_a_fresh_install() {
        let floor = Trust {
            highest_sequence: 1000,
            highest_version: Some(v("0.3.0")),
        };
        let m = manifest("0.2.0", 900);
        assert!(matches!(
            eval(&m, "0.1.0", NOW, floor),
            Err(Refusal::Replay { .. })
        ));
        let m = manifest("0.2.0", 1000);
        assert!(matches!(
            eval(&m, "0.1.0", NOW, floor),
            Err(Refusal::Rollback { .. })
        ));
    }

    #[test]
    fn an_oversized_manifest_is_refused_before_anything_else() {
        let big = vec![b' '; MAX_MANIFEST_BYTES as usize + 1];
        assert_eq!(
            verify_and_parse(&big, &sign(1, &big), &keys(1)),
            Err(Refusal::TooLarge)
        );
    }

    /// Correctly signed, but not what the signer should have produced.
    #[test]
    fn signed_but_non_canonical_manifests_are_refused() {
        let m = manifest("0.2.0", 5);
        let canonical = String::from_utf8(m.canonical_bytes()).unwrap();
        let cases: Vec<(&str, String)> = vec![
            ("whitespace", format!(" {canonical}")),
            ("pretty", serde_json::to_string_pretty(&m).unwrap()),
            ("extra field", canonical.replacen('{', "{\"extra\":1,", 1)),
            (
                "duplicate key",
                canonical.replacen("\"format\":1", "\"format\":1,\"format\":1", 1),
            ),
            (
                "reordered",
                format!(
                    "{{\"channel\":\"stable\",{}",
                    canonical
                        .replacen("\"channel\":\"stable\",", "", 1)
                        .trim_start_matches('{')
                ),
            ),
            ("escaped", canonical.replacen("notes", "n\\u006ftes", 1)),
            ("not json", "river".to_string()),
            ("not an object", "[]".to_string()),
            ("empty", String::new()),
        ];
        for (name, text) in cases {
            let bytes = text.into_bytes();
            let r = verify_and_parse(&bytes, &sign(1, &bytes), &keys(1));
            assert!(
                matches!(r, Err(Refusal::NotCanonical | Refusal::Malformed(_))),
                "{name}: {r:?}"
            );
        }
    }

    #[test]
    fn field_validation_refuses_hostile_values() {
        type Edit = (&'static str, fn(&mut Manifest));
        let edits: Vec<Edit> = vec![
            ("format 2", |m| m.format = 2),
            ("empty channel", |m| m.channel.clear()),
            ("upper channel", |m| m.channel = "Stable".into()),
            ("version 1.2", |m| m.version = "1.2".into()),
            ("version leading zero", |m| m.version = "0.02.0".into()),
            ("version suffix", |m| m.version = "0.2.0-rc1".into()),
            ("min version bad", |m| m.min_supported = "x".into()),
            ("expiry before release", |m| m.expires_at = m.released_at),
            ("huge notes", |m| m.notes = "x".repeat(9000)),
            ("no artifacts", |m| m.artifacts.clear()),
            ("space in url", |m| {
                m.artifacts.get_mut("linux-x86_64").unwrap().url = "https://a/b c".into()
            }),
            ("newline in url", |m| {
                m.artifacts.get_mut("linux-x86_64").unwrap().url = "https://a/b\nc".into()
            }),
            ("non-ascii url", |m| {
                m.artifacts.get_mut("linux-x86_64").unwrap().url = "https://a/é".into()
            }),
            ("upper sha", |m| {
                m.artifacts.get_mut("linux-x86_64").unwrap().sha256 = "AB".repeat(32)
            }),
            ("short sha", |m| {
                m.artifacts.get_mut("linux-x86_64").unwrap().sha256 = "ab".repeat(31)
            }),
            ("zero size", |m| {
                m.artifacts.get_mut("linux-x86_64").unwrap().size = 0
            }),
            ("huge size", |m| {
                m.artifacts.get_mut("linux-x86_64").unwrap().size = MAX_ARTIFACT_BYTES + 1
            }),
            ("bad artifact name", |m| {
                let a = m.artifacts.remove("linux-x86_64").unwrap();
                m.artifacts.insert("../etc".into(), a);
            }),
        ];
        for (name, edit) in edits {
            let mut m = manifest("0.2.0", 5);
            edit(&mut m);
            let (bytes, sig) = signed(&m);
            assert!(
                matches!(
                    verify_and_parse(&bytes, &sig, &keys(1)),
                    Err(Refusal::Malformed(_))
                ),
                "{name}"
            );
        }
    }

    fn eval(m: &Manifest, running: &str, now: u64, trust: Trust) -> Result<Verdict, Refusal> {
        evaluate(m, v(running), "stable", "linux-x86_64", now, trust)
    }

    #[test]
    fn rules_table() {
        let fresh = Trust::default();
        let seen = |seq, ver| Trust {
            highest_sequence: seq,
            highest_version: Some(v(ver)),
        };
        let m = manifest("0.2.0", 10);
        // Newer than running: offered.
        let Ok(Verdict::Available(o)) = eval(&m, "0.1.0", NOW, fresh) else {
            panic!("expected an offer")
        };
        assert_eq!(o.version, v("0.2.0"));
        assert!(!o.required);
        // Equal and older: nothing.
        assert_eq!(eval(&m, "0.2.0", NOW, fresh), Ok(Verdict::UpToDate));
        assert_eq!(eval(&m, "0.3.0", NOW, fresh), Ok(Verdict::UpToDate));
        // The same manifest again is fine.
        assert!(matches!(
            eval(&m, "0.1.0", NOW, seen(10, "0.2.0")),
            Ok(Verdict::Available(_))
        ));
        // Replay of an older sequence, even for a higher version than running.
        assert_eq!(
            eval(&m, "0.1.0", NOW, seen(11, "0.1.0")),
            Err(Refusal::Replay {
                sequence: 10,
                highest: 11
            })
        );
        // Rollback: a higher sequence cannot carry a lower version than was seen.
        let older = manifest("0.1.5", 20);
        assert_eq!(
            eval(&older, "0.1.0", NOW, seen(10, "0.2.0")),
            Err(Refusal::Rollback {
                version: v("0.1.5"),
                highest: v("0.2.0")
            })
        );
        // Expiry, and the boundary.
        assert_eq!(
            eval(&m, "0.1.0", m.expires_at + 1, fresh),
            Err(Refusal::Expired)
        );
        assert!(eval(&m, "0.1.0", m.expires_at, fresh).is_ok());
        // Released far in the future.
        assert_eq!(
            eval(&m, "0.1.0", m.released_at - MAX_FUTURE_SKEW_SECS - 1, fresh),
            Err(Refusal::FromTheFuture)
        );
        assert!(eval(&m, "0.1.0", m.released_at - MAX_FUTURE_SKEW_SECS, fresh).is_ok());
        // Channel.
        assert_eq!(
            evaluate(&m, v("0.1.0"), "beta", "linux-x86_64", NOW, fresh),
            Err(Refusal::WrongChannel {
                got: "stable".into()
            })
        );
        // Platform.
        assert_eq!(
            evaluate(&m, v("0.1.0"), "stable", "windows-x86_64", NOW, fresh),
            Err(Refusal::NoArtifactForPlatform("windows-x86_64".into()))
        );
        // min_supported marks the update required.
        let mut req = manifest("0.3.0", 10);
        req.min_supported = "0.2.0".into();
        let Ok(Verdict::Available(o)) = eval(&req, "0.1.0", NOW, fresh) else {
            panic!()
        };
        assert!(o.required);
    }

    #[test]
    fn trust_only_rises() {
        let t = Trust::default().accepting(&manifest("0.2.0", 10));
        assert_eq!(
            (t.highest_sequence, t.highest_version),
            (10, Some(v("0.2.0")))
        );
        let t = t.accepting(&manifest("0.2.0", 10));
        assert_eq!(t.highest_sequence, 10);
        let t = t.accepting(&manifest("0.3.0", 12));
        assert_eq!(
            (t.highest_sequence, t.highest_version),
            (12, Some(v("0.3.0")))
        );
    }
}
