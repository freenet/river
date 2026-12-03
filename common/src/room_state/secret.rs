use crate::pq_wire::{self, KemKeyDigest};
use crate::room_state::member::MemberId;
use crate::room_state::member_info::{outranks, sig_digest, MemberInfoV1, SigDigest};
use crate::room_state::privacy::{RoomCipherSpec, SecretVersion};
use crate::room_state::ChatRoomParametersV1;
use crate::signed_time::SignedTime;
use crate::util::{sign_struct, verify_struct};
use crate::ChatRoomStateV1;
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use freenet_scaffold::ComposableState;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Room secrets state managing encrypted secret distribution
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct RoomSecretsV1 {
    pub current_version: SecretVersion,
    pub versions: Vec<AuthorizedSecretVersionRecord>,
    /// Version-1 blobs: X25519 ECIES per (member, version). No longer
    /// written (Ian, 2026-12-03: no X25519-only fallback); kept so history
    /// stays readable, and dropped once a v2 blob exists for the same
    /// (member, version).
    pub encrypted_secrets: Vec<AuthorizedEncryptedSecretForMember>,
    /// One owner-signed hybrid KEM wrap per member, to the key in the
    /// member's own `MemberInfo::kem_public_key` (freenet/river#43). Unsigned
    /// container: `default` + `skip_serializing_if` keep a state without any
    /// unchanged in bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub member_key_wraps: Vec<AuthorizedMemberKeyWrap>,
    /// Version-2 blobs: the room secret per (member, version), sealed under a
    /// key derived from that member's wrap.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub encrypted_secrets_v2: Vec<AuthorizedEncryptedSecretForMemberV2>,
}

impl ComposableState for RoomSecretsV1 {
    type ParentState = ChatRoomStateV1;
    type Summary = SecretsSummary;
    type Delta = SecretsDelta;
    type Parameters = ChatRoomParametersV1;

    fn verify(
        &self,
        _parent_state: &Self::ParentState,
        parameters: &Self::Parameters,
    ) -> Result<(), String> {
        // Verify all secret version records are signed by owner
        for version_record in &self.versions {
            version_record
                .verify_signature(&parameters.owner)
                .map_err(|e| format!("Invalid version record signature: {}", e))?;
        }

        // Verify all encrypted secrets are signed by owner
        for encrypted_secret in &self.encrypted_secrets {
            encrypted_secret
                .verify_signature(&parameters.owner)
                .map_err(|e| format!("Invalid encrypted secret signature: {}", e))?;
        }
        for wrap in &self.member_key_wraps {
            wrap.verify_signature(&parameters.owner)
                .map_err(|e| format!("Invalid member key wrap signature: {}", e))?;
        }
        for blob in &self.encrypted_secrets_v2 {
            blob.verify_signature(&parameters.owner)
                .map_err(|e| format!("Invalid v2 encrypted secret signature: {}", e))?;
        }

        // Verify current_version matches the maximum version in versions
        if let Some(max_version) = self.versions.iter().map(|v| v.record.version).max() {
            if self.current_version != max_version {
                return Err(format!(
                    "Current version {} does not match maximum version {}",
                    self.current_version, max_version
                ));
            }
        } else if self.current_version != 0 {
            return Err("Current version is non-zero but no version records exist".to_string());
        }

        Ok(())
    }

    fn summarize(
        &self,
        _parent_state: &Self::ParentState,
        _parameters: &Self::Parameters,
    ) -> Self::Summary {
        // One entry per version: the highest-ranked record's digest, the one
        // `apply_delta` keeps (a stored state holds one record per version,
        // but `verify` does not require it).
        let mut version_ids: BTreeMap<SecretVersion, SigDigest> = BTreeMap::new();
        for v in &self.versions {
            let digest = v.digest();
            version_ids
                .entry(v.record.version)
                .and_modify(|held| {
                    if outranks(digest, *held) {
                        *held = digest;
                    }
                })
                .or_insert(digest);
        }

        // One entry per (version, member): the highest-ranked blob's digest,
        // the one `apply_delta` keeps.
        let mut member_secrets: BTreeMap<(SecretVersion, MemberId), SigDigest> = BTreeMap::new();
        for b in &self.encrypted_secrets {
            let digest = b.digest();
            member_secrets
                .entry((b.secret.secret_version, b.secret.member_id))
                .and_modify(|held| {
                    if outranks(digest, *held) {
                        *held = digest;
                    }
                })
                .or_insert(digest);
        }

        // A held state is normalized (one wrap per member, one v2 blob per
        // pair) on every apply; the fold keeps the best anyway, as above,
        // for a state stored by a PUT that no apply has normalized.
        let mut member_wraps: BTreeMap<MemberId, SigDigest> = BTreeMap::new();
        for w in &self.member_key_wraps {
            let digest = w.digest();
            member_wraps
                .entry(w.wrap.member_id)
                .and_modify(|held| {
                    if outranks(digest, *held) {
                        *held = digest;
                    }
                })
                .or_insert(digest);
        }
        let mut member_secrets_v2: BTreeMap<(SecretVersion, MemberId), SigDigest> = BTreeMap::new();
        for b in &self.encrypted_secrets_v2 {
            let digest = b.digest();
            member_secrets_v2
                .entry((b.secret.secret_version, b.secret.member_id))
                .and_modify(|held| {
                    if outranks(digest, *held) {
                        *held = digest;
                    }
                })
                .or_insert(digest);
        }

        SecretsSummary {
            current_version: self.current_version,
            version_ids,
            member_secrets,
            member_wraps,
            member_secrets_v2,
        }
    }

    fn delta(
        &self,
        _parent_state: &Self::ParentState,
        _parameters: &Self::Parameters,
        old_state_summary: &Self::Summary,
    ) -> Option<Self::Delta> {
        let new_versions: Vec<AuthorizedSecretVersionRecord> = self
            .versions
            .iter()
            .filter(|v| {
                old_state_summary
                    .version_ids
                    .get(&v.record.version)
                    .is_none_or(|held| outranks(v.digest(), *held))
            })
            .cloned()
            .collect();

        let new_encrypted_secrets: Vec<AuthorizedEncryptedSecretForMember> = self
            .encrypted_secrets
            .iter()
            .filter(|s| {
                old_state_summary
                    .member_secrets
                    .get(&(s.secret.secret_version, s.secret.member_id))
                    .is_none_or(|held| outranks(s.digest(), *held))
            })
            .cloned()
            .collect();

        let new_member_key_wraps: Vec<AuthorizedMemberKeyWrap> = self
            .member_key_wraps
            .iter()
            .filter(|w| {
                old_state_summary
                    .member_wraps
                    .get(&w.wrap.member_id)
                    .is_none_or(|held| *held != w.digest())
            })
            .cloned()
            .collect();

        let new_encrypted_secrets_v2: Vec<AuthorizedEncryptedSecretForMemberV2> = self
            .encrypted_secrets_v2
            .iter()
            .filter(|s| {
                old_state_summary
                    .member_secrets_v2
                    .get(&(s.secret.secret_version, s.secret.member_id))
                    .is_none_or(|held| *held != s.digest())
            })
            .cloned()
            .collect();

        if new_versions.is_empty()
            && new_encrypted_secrets.is_empty()
            && new_member_key_wraps.is_empty()
            && new_encrypted_secrets_v2.is_empty()
            && self.current_version == old_state_summary.current_version
        {
            None
        } else {
            Some(SecretsDelta {
                current_version: if self.current_version > old_state_summary.current_version {
                    Some(self.current_version)
                } else {
                    None
                },
                new_versions,
                new_encrypted_secrets,
                new_member_key_wraps,
                new_encrypted_secrets_v2,
            })
        }
    }

    fn apply_delta(
        &mut self,
        parent_state: &Self::ParentState,
        parameters: &Self::Parameters,
        delta: &Option<Self::Delta>,
    ) -> Result<(), String> {
        // Transactional: validate and stage all changes against a working
        // copy of `self`. Only commit (`*self = working`) if every check
        // passes. Bug #3 PR A — previously, a failing sub-check after
        // `versions.push(...)` left `self` half-mutated: `versions` had
        // gained a record, but `current_version` / `encrypted_secrets` /
        // post-prune cleanup never ran, and `recent_messages` (later in the
        // composable `apply_delta`) was skipped entirely by the `?`
        // short-circuit. That partial state then survived as the new
        // baseline, silently corrupting the room and breaking CRDT
        // convergence. Building a working copy and only committing on
        // success makes apply_delta all-or-nothing.
        let mut working = self.clone();

        if let Some(delta) = delta {
            // Verify and stage new version records.
            //
            // At a version this peer already holds, the record with the
            // greater signature digest wins and the other is a no-op
            // (freenet/river#703). A re-delivery (the identical record, from a
            // delta computed against a stale summary) is therefore a no-op,
            // and two records at one version converge. That happens without
            // any fault: the UI's rotation stamps `created_at` with the wall
            // clock and the delegate's with `UNIX_EPOCH`, so the two paths
            // sign different records for the same version, and this used to
            // reject the whole delta ("Duplicate secret version"). The record
            // carries no secret material (the secret is derived from the owner
            // key and the version, and travels in the encrypted blobs), so
            // which record wins changes nothing a member can read.
            for version_record in &delta.new_versions {
                let version = version_record.record.version;
                let held = working
                    .versions
                    .iter()
                    .position(|v| v.record.version == version);
                if let Some(idx) = held {
                    if !outranks(version_record.digest(), working.versions[idx].digest()) {
                        continue;
                    }
                }

                version_record
                    .verify_signature(&parameters.owner)
                    .map_err(|e| format!("Invalid version record signature in delta: {}", e))?;

                match held {
                    Some(idx) => working.versions[idx] = version_record.clone(),
                    None => working.versions.push(version_record.clone()),
                }
            }

            // Verify and stage new encrypted secrets
            for encrypted_secret in &delta.new_encrypted_secrets {
                let key = (
                    encrypted_secret.secret.secret_version,
                    encrypted_secret.secret.member_id,
                );
                // At a (version, member) this peer already holds a blob for,
                // the blob with the greater signature digest wins and the
                // other is a no-op, as for version records: a re-delivery is
                // a no-op, and two different owner-signed blobs (only the
                // owner can sign one) converge instead of each peer keeping
                // its own, which the summary could not see before
                // freenet/river#703's review.
                let held = working
                    .encrypted_secrets
                    .iter()
                    .position(|s| (s.secret.secret_version, s.secret.member_id) == key);
                if let Some(idx) = held {
                    if !outranks(
                        encrypted_secret.digest(),
                        working.encrypted_secrets[idx].digest(),
                    ) {
                        continue;
                    }
                }

                encrypted_secret
                    .verify_signature(&parameters.owner)
                    .map_err(|e| format!("Invalid encrypted secret signature in delta: {}", e))?;

                // Blobs for non-members and at versions without a record are
                // not admitted; held ones are dropped below, on every apply.
                match held {
                    Some(idx) => working.encrypted_secrets[idx] = encrypted_secret.clone(),
                    None => working.encrypted_secrets.push(encrypted_secret.clone()),
                }
            }

            // Wraps and v2 blobs: staged under (member, key digest) and
            // (version, member, key digest), the greater signature digest
            // winning within each, and only then reduced by `normalize_pq`
            // to the one matching the member's current key. Keying by the
            // digest is what keeps a wrap for a stale key from replacing a
            // held wrap for the current one: arrival only adds, and which
            // record survives is decided once, from the final state.
            for wrap in &delta.new_member_key_wraps {
                let key = (wrap.wrap.member_id, wrap.wrap.recipient_key_digest);
                let held = working
                    .member_key_wraps
                    .iter()
                    .position(|w| (w.wrap.member_id, w.wrap.recipient_key_digest) == key);
                if let Some(idx) = held {
                    if !outranks(wrap.digest(), working.member_key_wraps[idx].digest()) {
                        continue;
                    }
                }
                wrap.verify_signature(&parameters.owner)
                    .map_err(|e| format!("Invalid member key wrap signature in delta: {}", e))?;
                match held {
                    Some(idx) => working.member_key_wraps[idx] = wrap.clone(),
                    None => working.member_key_wraps.push(wrap.clone()),
                }
            }
            for blob in &delta.new_encrypted_secrets_v2 {
                let key = (
                    blob.secret.secret_version,
                    blob.secret.member_id,
                    blob.secret.recipient_key_digest,
                );
                let held = working.encrypted_secrets_v2.iter().position(|s| {
                    (
                        s.secret.secret_version,
                        s.secret.member_id,
                        s.secret.recipient_key_digest,
                    ) == key
                });
                if let Some(idx) = held {
                    if !outranks(blob.digest(), working.encrypted_secrets_v2[idx].digest()) {
                        continue;
                    }
                }
                blob.verify_signature(&parameters.owner).map_err(|e| {
                    format!("Invalid v2 encrypted secret signature in delta: {}", e)
                })?;
                match held {
                    Some(idx) => working.encrypted_secrets_v2[idx] = blob.clone(),
                    None => working.encrypted_secrets_v2.push(blob.clone()),
                }
            }

            // Update current version if provided. One at or below the held
            // version is a no-op: `current_version` only moves up, and a delta
            // computed against a stale summary of this peer carries an older
            // one (freenet/river#703 defect 2).
            if let Some(new_version) = delta
                .current_version
                .filter(|v| *v > working.current_version)
            {
                // Verify the new version exists in versions
                if !working
                    .versions
                    .iter()
                    .any(|v| v.record.version == new_version)
                {
                    return Err(format!(
                        "Cannot set current version to non-existent version: {}",
                        new_version
                    ));
                }

                working.current_version = new_version;
            }
        }

        // Normalize what is held, on every apply and not only one carrying a
        // secrets delta, so a state `verify` accepts but no apply produces
        // converges with its normal form (freenet/river#703):
        // - one record per version, the greater signature digest;
        // - one blob per (version, member), the greater signature digest;
        // - blobs only for current members (and the owner), and only at a
        //   version the room holds a record for.
        working.versions = keep_best(std::mem::take(&mut working.versions), |v| {
            (v.record.version, v.digest())
        });
        working.encrypted_secrets =
            keep_best(std::mem::take(&mut working.encrypted_secrets), |b| {
                ((b.secret.secret_version, b.secret.member_id), b.digest())
            });
        let owner_id = parameters.owner_id();
        let members_by_id = parent_state.members.members_by_member_id();
        let versions: HashSet<SecretVersion> =
            working.versions.iter().map(|v| v.record.version).collect();
        working.encrypted_secrets.retain(|s| {
            versions.contains(&s.secret.secret_version)
                && (s.secret.member_id == owner_id
                    || members_by_id.contains_key(&s.secret.member_id))
        });
        // `member_info` precedes `secrets` in field order, so each member's
        // key is final here.
        working.normalize_pq(
            |id| *id == owner_id || members_by_id.contains_key(id),
            &parent_state.member_info,
        );

        // Sort for deterministic ordering (CRDT convergence requirement)
        working.versions.sort_by_key(|v| v.record.version);
        working
            .encrypted_secrets
            .sort_by_key(|s| (s.secret.secret_version, s.secret.member_id));

        // Commit: every check passed, so move the working copy into self.
        *self = working;
        Ok(())
    }
}

impl RoomSecretsV1 {
    /// The post-quantum half of normalization, run by `apply_delta` and by
    /// `post_apply_cleanup` (step 5c) with the same rule, so every state an
    /// apply produces is a fixpoint of `merge(S, S)` (merge-laws.md):
    ///
    /// - a wrap is kept only for the owner or a current member, only if its
    ///   ciphertext has River's KEM shape, and only if it was made for the key
    ///   in that member's canonical `member_info` record; then one per member,
    ///   the greater signature digest;
    /// - a v2 blob likewise (its ciphertext exactly
    ///   [`pq_wire::SECRET_V2_CIPHERTEXT_LEN`] bytes, at a version the room
    ///   holds a record for); then one per (version, member);
    /// - a v1 blob is dropped once a kept v2 blob exists for its
    ///   (version, member). This does not undo exposure of a v1 blob already
    ///   published; it stops carrying the bytes.
    ///
    /// A record failing these checks is never an error: only the owner can
    /// sign one, and a validly signed record never fails a merge. The v1 rule
    /// for members and versions is applied by the callers, as before.
    pub(crate) fn normalize_pq(
        &mut self,
        is_current: impl Fn(&MemberId) -> bool,
        member_info: &MemberInfoV1,
    ) {
        if self.member_key_wraps.is_empty() && self.encrypted_secrets_v2.is_empty() {
            return;
        }
        // Each key is hashed once, and only for members that hold a wrap or a
        // v2 blob.
        let mut digests: BTreeMap<MemberId, Option<KemKeyDigest>> = BTreeMap::new();
        let mut digest_of = |id: MemberId| -> Option<KemKeyDigest> {
            *digests.entry(id).or_insert_with(|| {
                member_info
                    .canonical(id)
                    .and_then(|i| i.member_info.kem_public_key.as_deref())
                    .map(pq_wire::kem_public_key_digest)
            })
        };

        let wraps = std::mem::take(&mut self.member_key_wraps);
        let wraps: Vec<_> = wraps
            .into_iter()
            .filter(|w| {
                is_current(&w.wrap.member_id)
                    && pq_wire::is_kem_ciphertext_shape(&w.wrap.kem_ciphertext)
                    && digest_of(w.wrap.member_id) == Some(w.wrap.recipient_key_digest)
            })
            .collect();
        self.member_key_wraps = keep_best(wraps, |w| (w.wrap.member_id, w.digest()));

        let versions: HashSet<SecretVersion> =
            self.versions.iter().map(|v| v.record.version).collect();
        let blobs = std::mem::take(&mut self.encrypted_secrets_v2);
        let blobs: Vec<_> = blobs
            .into_iter()
            .filter(|b| {
                is_current(&b.secret.member_id)
                    && versions.contains(&b.secret.secret_version)
                    && b.secret.ciphertext.len() == pq_wire::SECRET_V2_CIPHERTEXT_LEN
                    && digest_of(b.secret.member_id) == Some(b.secret.recipient_key_digest)
            })
            .collect();
        self.encrypted_secrets_v2 = keep_best(blobs, |b| {
            ((b.secret.secret_version, b.secret.member_id), b.digest())
        });

        let v2_pairs: HashSet<(SecretVersion, MemberId)> = self
            .encrypted_secrets_v2
            .iter()
            .map(|b| (b.secret.secret_version, b.secret.member_id))
            .collect();
        self.encrypted_secrets
            .retain(|s| !v2_pairs.contains(&(s.secret.secret_version, s.secret.member_id)));
    }

    /// The members holding a secret blob of either version at the current
    /// secret version: `post_apply_cleanup` does not prune them for
    /// inactivity (private-rooms.md, issue #110).
    pub fn current_version_recipients(&self) -> impl Iterator<Item = MemberId> + '_ {
        let v = self.current_version;
        self.encrypted_secrets
            .iter()
            .filter(move |s| s.secret.secret_version == v)
            .map(|s| s.secret.member_id)
            .chain(
                self.encrypted_secrets_v2
                    .iter()
                    .filter(move |s| s.secret.secret_version == v)
                    .map(|s| s.secret.member_id),
            )
    }
}

/// Of the items sharing a key, the one with the greatest rank, in a
/// deterministic order (sorted by key): the same set of items gives the same
/// result in any order.
fn keep_best<T, K: Ord, R: Ord + Copy>(items: Vec<T>, key_rank: impl Fn(&T) -> (K, R)) -> Vec<T> {
    let mut best: BTreeMap<K, (R, T)> = BTreeMap::new();
    for item in items {
        let (k, r) = key_rank(&item);
        match best.get(&k) {
            Some((held, _)) if !outranks(r, *held) => {}
            _ => {
                best.insert(k, (r, item));
            }
        }
    }
    best.into_values().map(|(_, item)| item).collect()
}

/// Summary of room secrets state for delta calculation
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SecretsSummary {
    pub current_version: SecretVersion,
    // BTreeSet (not HashSet) so the ciborium-serialized summary bytes are
    // deterministic: freenet-core byte-compares `summarize_state` output for
    // staleness, and a HashSet iterates in a per-process-random order, making
    // two identical secret sets summarize to different bytes → spurious
    // anti-entropy heals. See `.claude/rules/contract-summary-determinism.md`
    // and freenet/freenet-core#4857.
    ///
    /// Each held version with its record's signature digest, so two
    /// different records at one version are told apart and converge
    /// (freenet/river#703). Changing this type re-keys the contract.
    pub version_ids: BTreeMap<SecretVersion, SigDigest>,
    /// Each held (version, member) with its blob's signature digest, so two
    /// different blobs for one member and version are told apart and
    /// converge (freenet/river#703). Changing this type re-keys the
    /// contract.
    pub member_secrets: BTreeMap<(SecretVersion, MemberId), SigDigest>,
    /// Each member's held wrap, by signature digest. Left out when empty, so
    /// a room without post-quantum records summarizes as before.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub member_wraps: BTreeMap<MemberId, SigDigest>,
    /// Each held v2 (version, member) blob, by signature digest.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub member_secrets_v2: BTreeMap<(SecretVersion, MemberId), SigDigest>,
}

/// Delta for room secrets state
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SecretsDelta {
    pub current_version: Option<SecretVersion>,
    pub new_versions: Vec<AuthorizedSecretVersionRecord>,
    pub new_encrypted_secrets: Vec<AuthorizedEncryptedSecretForMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub new_member_key_wraps: Vec<AuthorizedMemberKeyWrap>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub new_encrypted_secrets_v2: Vec<AuthorizedEncryptedSecretForMemberV2>,
}

/// The owner's hybrid KEM encapsulation to one member's
/// `MemberInfo::kem_public_key` (freenet/river#43). The shared key it carries
/// seals that member's v2 blobs, one per secret version, so the 1.6 KB KEM
/// ciphertext is paid once per member rather than once per version. Built and
/// opened in `pq_secrets`; the contract checks only signature and shape.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct MemberKeyWrapV1 {
    pub member_id: MemberId,
    /// The [`KemKeyDigest`] of the public key this wrap was made for.
    pub recipient_key_digest: KemKeyDigest,
    /// A `freenet-crypto` tagged X25519 + ML-KEM-1024 ciphertext.
    #[serde(with = "crate::chat_delegate::cbor_bytes")]
    pub kem_ciphertext: Vec<u8>,
}

/// A [`MemberKeyWrapV1`] signed by the room owner.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct AuthorizedMemberKeyWrap {
    pub wrap: MemberKeyWrapV1,
    /// Encoded as a CBOR byte string, accepting the legacy array form on
    /// read; see [`crate::util::sig_serde`] (freenet/river#575).
    #[serde(with = "crate::util::sig_serde")]
    pub owner_signature: Signature,
}

impl AuthorizedMemberKeyWrap {
    pub fn digest(&self) -> SigDigest {
        sig_digest(&self.owner_signature)
    }

    pub fn new(wrap: MemberKeyWrapV1, owner_signing_key: &SigningKey) -> Self {
        let owner_signature = sign_struct(&wrap, owner_signing_key);
        Self {
            wrap,
            owner_signature,
        }
    }

    pub fn with_signature(wrap: MemberKeyWrapV1, owner_signature: Signature) -> Self {
        Self {
            wrap,
            owner_signature,
        }
    }

    pub fn verify_signature(&self, owner_verifying_key: &VerifyingKey) -> Result<(), String> {
        verify_struct(&self.wrap, &self.owner_signature, owner_verifying_key)
            .map_err(|e| format!("Invalid signature: {}", e))
    }
}

/// A room secret for one (member, version), AES-256-GCM under a key derived
/// from the member's wrap (see `pq_secrets`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct EncryptedSecretForMemberV2 {
    pub member_id: MemberId,
    pub secret_version: SecretVersion,
    /// The key the wrap it is sealed under was made for, so the blob is
    /// dropped with that wrap when the member's key changes.
    pub recipient_key_digest: KemKeyDigest,
    /// `nonce (12) || AES-256-GCM(secret) (48)`.
    #[serde(with = "crate::chat_delegate::cbor_bytes")]
    pub ciphertext: Vec<u8>,
}

/// An [`EncryptedSecretForMemberV2`] signed by the room owner.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct AuthorizedEncryptedSecretForMemberV2 {
    pub secret: EncryptedSecretForMemberV2,
    /// Encoded as a CBOR byte string, accepting the legacy array form on
    /// read; see [`crate::util::sig_serde`] (freenet/river#575).
    #[serde(with = "crate::util::sig_serde")]
    pub owner_signature: Signature,
}

impl AuthorizedEncryptedSecretForMemberV2 {
    pub fn digest(&self) -> SigDigest {
        sig_digest(&self.owner_signature)
    }

    pub fn new(secret: EncryptedSecretForMemberV2, owner_signing_key: &SigningKey) -> Self {
        let owner_signature = sign_struct(&secret, owner_signing_key);
        Self {
            secret,
            owner_signature,
        }
    }

    pub fn with_signature(secret: EncryptedSecretForMemberV2, owner_signature: Signature) -> Self {
        Self {
            secret,
            owner_signature,
        }
    }

    pub fn verify_signature(&self, owner_verifying_key: &VerifyingKey) -> Result<(), String> {
        verify_struct(&self.secret, &self.owner_signature, owner_verifying_key)
            .map_err(|e| format!("Invalid signature: {}", e))
    }
}

/// Metadata about a secret version
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct SecretVersionRecordV1 {
    pub version: SecretVersion,
    pub cipher_spec: RoomCipherSpec,
    pub created_at: SignedTime,
}

/// Authorized secret version record signed by room owner
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct AuthorizedSecretVersionRecord {
    pub record: SecretVersionRecordV1,
    /// Encoded as a CBOR byte string, accepting the legacy array form on
    /// read; see [`crate::util::sig_serde`] (freenet/river#575).
    #[serde(with = "crate::util::sig_serde")]
    pub owner_signature: Signature,
}

impl AuthorizedSecretVersionRecord {
    /// The signature digest that breaks a tie between two records at one
    /// version (greater wins).
    pub fn digest(&self) -> SigDigest {
        sig_digest(&self.owner_signature)
    }

    pub fn new(record: SecretVersionRecordV1, owner_signing_key: &SigningKey) -> Self {
        let signature = sign_struct(&record, owner_signing_key);
        Self {
            record,
            owner_signature: signature,
        }
    }

    /// Create an AuthorizedSecretVersionRecord with a pre-computed signature.
    /// Use this when signing is done externally (e.g., via delegate).
    pub fn with_signature(record: SecretVersionRecordV1, owner_signature: Signature) -> Self {
        Self {
            record,
            owner_signature,
        }
    }

    pub fn verify_signature(&self, owner_verifying_key: &VerifyingKey) -> Result<(), String> {
        verify_struct(&self.record, &self.owner_signature, owner_verifying_key)
            .map_err(|e| format!("Invalid signature: {}", e))
    }
}

/// Encrypted secret blob for a specific member
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct EncryptedSecretForMemberV1 {
    pub member_id: MemberId,
    pub secret_version: SecretVersion,
    pub ciphertext: Vec<u8>,
    pub nonce: [u8; 12],
    pub sender_ephemeral_public_key: [u8; 32],
    pub provider: MemberId,
}

/// Authorized encrypted secret signed by room owner
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct AuthorizedEncryptedSecretForMember {
    pub secret: EncryptedSecretForMemberV1,
    /// Encoded as a CBOR byte string, accepting the legacy array form on
    /// read; see [`crate::util::sig_serde`] (freenet/river#575).
    #[serde(with = "crate::util::sig_serde")]
    pub owner_signature: Signature,
}

impl AuthorizedEncryptedSecretForMember {
    /// The signature digest that breaks a tie between two blobs for one
    /// (version, member) (greater wins).
    pub fn digest(&self) -> SigDigest {
        sig_digest(&self.owner_signature)
    }

    pub fn new(secret: EncryptedSecretForMemberV1, owner_signing_key: &SigningKey) -> Self {
        let signature = sign_struct(&secret, owner_signing_key);
        Self {
            secret,
            owner_signature: signature,
        }
    }

    /// Create an AuthorizedEncryptedSecretForMember with a pre-computed signature.
    /// Use this when signing is done externally (e.g., via delegate).
    pub fn with_signature(secret: EncryptedSecretForMemberV1, owner_signature: Signature) -> Self {
        Self {
            secret,
            owner_signature,
        }
    }

    pub fn verify_signature(&self, owner_verifying_key: &VerifyingKey) -> Result<(), String> {
        verify_struct(&self.secret, &self.owner_signature, owner_verifying_key)
            .map_err(|e| format!("Invalid signature: {}", e))
    }
}

/// Build the list of `AuthorizedEncryptedSecretForMember` records to emit
/// in a rotation update.
///
/// For each current member (owner + each in `current_members_with_vks`),
/// for each version `v` in `[0..=new_version]`:
/// * If `(member, v)` is already in `existing_encrypted_secrets`, skip —
///   the room state already has that pair, and a second blob for it would
///   replace the held one whenever its signature digest is greater
///   (`RoomSecretsV1::apply_delta` keeps one blob per pair).
/// * Otherwise, emit a fresh `AuthorizedEncryptedSecretForMember` that
///   encrypts the per-version secret for the member's VK.
///
/// Per-version secrets are sourced as follows:
/// * `new_version` → `new_secret` (the value the caller just derived).
/// * Any prior `v < new_version` → RECOVERED by ECIES-decrypting the
///   owner's existing `encrypted_secret`-at-v using the owner's signing
///   key. The owner has the signing key, so they can decrypt the blob
///   they originally produced for themselves and recover the actual
///   secret bytes the room is really using. We do NOT re-derive via
///   `derive_room_secret`: River's UI generates v0 randomly at room
///   creation (`ui/src/room_data.rs:create_new_room_with_name`), so a
///   derived v0 would not match what was sealed under the actual v0.
///
/// If a prior version's secret can't be recovered (no owner blob at
/// that version, or decrypt fails), entries at that version are
/// skipped. The newly-joined member won't decrypt content sealed at
/// that version, but nobody else can either — the data is irrecoverable.
///
/// Determining continuing-vs-newly-joined per `(member, version)`
/// directly from `existing_encrypted_secrets` (rather than from a
/// caller-local cache) is deliberate: the local cache can be missing
/// (fresh delegate, restart, webapp reinstall), and using it as the
/// dedup source would produce second blobs for `(member, version)` pairs
/// the room already holds, which could replace blobs members already have.
///
/// Pure function, no I/O — extracted so the UI's synchronous
/// `rotate_secret` fast-path and the chat-delegate's asynchronous
/// rotation pipeline produce byte-identical blob sets for the same
/// inputs. See issue #271 and Bug #3 PR B (Ivvor 2026-05-17).
#[cfg(feature = "ecies")]
#[allow(clippy::too_many_arguments)]
pub fn build_rotation_encrypted_secrets(
    signing_key: &SigningKey,
    owner_vk: &VerifyingKey,
    owner_id: MemberId,
    new_version: SecretVersion,
    new_secret: &[u8; 32],
    current_members_with_vks: &[(MemberId, VerifyingKey)],
    existing_encrypted_secrets: &[AuthorizedEncryptedSecretForMember],
) -> Result<Vec<AuthorizedEncryptedSecretForMember>, String> {
    use crate::ecies::{decrypt_secret_from_member_blob_raw, encrypt_secret_for_member};
    use std::collections::{BTreeMap, BTreeSet};

    // What's already on the wire — never re-emit any of these.
    let existing: BTreeSet<(MemberId, SecretVersion)> = existing_encrypted_secrets
        .iter()
        .map(|s| (s.secret.member_id, s.secret.secret_version))
        .collect();

    // Recover prior-version secrets by decrypting the owner's existing
    // blobs. If decrypt fails (malformed blob, unexpected sender) we just
    // skip — defensive, shouldn't happen on well-formed state.
    let mut prior_secrets: BTreeMap<SecretVersion, [u8; 32]> = BTreeMap::new();
    for blob in existing_encrypted_secrets {
        if blob.secret.member_id != owner_id {
            continue;
        }
        if blob.secret.secret_version >= new_version {
            continue;
        }
        if prior_secrets.contains_key(&blob.secret.secret_version) {
            // First-wins. Should not happen — contract dedups
            // (member, version) — but be defensive.
            //
            // Surface a warning when this actually fires in practice
            // so we can investigate. Using `eprintln!` because
            // river-core has no logging dependency (intentionally,
            // to keep the room-contract WASM small); this is a
            // defensive log so a no-op in WASM is acceptable, and
            // native tests / native delegate builds will still show
            // it. See IMPORTANT #7 on PR #272 review round 2.
            eprintln!(
                "warn(build_rotation_encrypted_secrets): duplicate owner blob \
                 at version {} (first-wins applied); contract should have \
                 dedup'd (member, version) — investigate",
                blob.secret.secret_version
            );
            continue;
        }
        if let Ok(s) = decrypt_secret_from_member_blob_raw(
            &blob.secret.ciphertext,
            &blob.secret.nonce,
            &blob.secret.sender_ephemeral_public_key,
            signing_key,
        ) {
            prior_secrets.insert(blob.secret.secret_version, s);
        }
    }
    // The new version's secret is whatever the caller just derived.
    prior_secrets.insert(new_version, *new_secret);

    let mut out: Vec<AuthorizedEncryptedSecretForMember> = Vec::new();

    // Owner + every current member.
    let all_members =
        std::iter::once((owner_id, *owner_vk)).chain(current_members_with_vks.iter().copied());

    // Iterate the versions we actually have secrets for (not the full
    // numeric range `0..=new_version`). Secret versions are NOT required
    // to be contiguous — `RoomSecretsV1::apply_delta` only enforces
    // monotonicity of `current_version`, so a valid owner-signed state
    // could legitimately jump from v0 to v1_000_000_000, and the next
    // rotation would otherwise loop a billion times per member checking
    // versions that have no recoverable secret. See Codex review of
    // PR #272 (third pass).
    for (member_id, member_vk) in all_members {
        for (&v, secret_for_version) in &prior_secrets {
            if existing.contains(&(member_id, v)) {
                continue;
            }
            let (ciphertext, nonce, ephemeral_key) =
                encrypt_secret_for_member(secret_for_version, &member_vk);
            let secret_struct = EncryptedSecretForMemberV1 {
                member_id,
                secret_version: v,
                ciphertext,
                nonce,
                sender_ephemeral_public_key: ephemeral_key.to_bytes(),
                provider: owner_id,
            };
            out.push(AuthorizedEncryptedSecretForMember::new(
                secret_struct,
                signing_key,
            ));
        }
    }

    Ok(out)
}

impl RoomSecretsV1 {
    /// Check if all current members have encrypted blobs for the current version
    pub fn has_complete_distribution(
        &self,
        members: &HashMap<MemberId, &crate::room_state::member::AuthorizedMember>,
    ) -> bool {
        if self.current_version == 0 {
            return true; // No secrets yet
        }

        let member_ids_with_current: HashSet<MemberId> = self
            .encrypted_secrets
            .iter()
            .filter(|s| s.secret.secret_version == self.current_version)
            .map(|s| s.secret.member_id)
            .collect();

        members
            .keys()
            .all(|id| member_ids_with_current.contains(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room_state::member::{AuthorizedMember, Member};
    use ed25519_dalek::SigningKey;
    use rand::rngs::OsRng;
    use std::time::SystemTime;

    fn create_test_state_and_params() -> (ChatRoomStateV1, ChatRoomParametersV1, SigningKey) {
        let owner_signing_key = SigningKey::generate(&mut OsRng);
        let owner_verifying_key = owner_signing_key.verifying_key();

        let state = ChatRoomStateV1::default();
        let params = ChatRoomParametersV1 {
            owner: owner_verifying_key,
        };

        (state, params, owner_signing_key)
    }

    fn create_version_record(
        version: SecretVersion,
        owner_sk: &SigningKey,
    ) -> AuthorizedSecretVersionRecord {
        let record = SecretVersionRecordV1 {
            version,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: SystemTime::now().into(),
        };
        AuthorizedSecretVersionRecord::new(record, owner_sk)
    }

    fn create_encrypted_secret(
        member_id: MemberId,
        version: SecretVersion,
        owner_sk: &SigningKey,
    ) -> AuthorizedEncryptedSecretForMember {
        let secret = EncryptedSecretForMemberV1 {
            member_id,
            secret_version: version,
            ciphertext: vec![1, 2, 3, 4],
            nonce: [0u8; 12],
            sender_ephemeral_public_key: [0u8; 32],
            provider: member_id,
        };
        AuthorizedEncryptedSecretForMember::new(secret, owner_sk)
    }

    #[test]
    fn test_room_secrets_v1_default() {
        let secrets = RoomSecretsV1::default();
        assert_eq!(secrets.current_version, 0);
        assert!(secrets.versions.is_empty());
        assert!(secrets.encrypted_secrets.is_empty());
    }

    #[test]
    fn test_authorized_secret_version_record() {
        let owner_signing_key = SigningKey::generate(&mut OsRng);
        let owner_verifying_key = owner_signing_key.verifying_key();

        let record = SecretVersionRecordV1 {
            version: 1,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: SystemTime::now().into(),
        };

        let authorized_record =
            AuthorizedSecretVersionRecord::new(record.clone(), &owner_signing_key);

        assert_eq!(authorized_record.record, record);
        assert!(authorized_record
            .verify_signature(&owner_verifying_key)
            .is_ok());

        // Test with wrong key
        let wrong_key = SigningKey::generate(&mut OsRng).verifying_key();
        assert!(authorized_record.verify_signature(&wrong_key).is_err());
    }

    #[test]
    fn test_authorized_encrypted_secret_for_member() {
        let owner_signing_key = SigningKey::generate(&mut OsRng);
        let owner_verifying_key = owner_signing_key.verifying_key();
        let member_id = MemberId::from(&owner_verifying_key);

        let secret = EncryptedSecretForMemberV1 {
            member_id,
            secret_version: 1,
            ciphertext: vec![1, 2, 3, 4],
            nonce: [0u8; 12],
            sender_ephemeral_public_key: [0u8; 32],
            provider: member_id,
        };

        let authorized_secret =
            AuthorizedEncryptedSecretForMember::new(secret.clone(), &owner_signing_key);

        assert_eq!(authorized_secret.secret, secret);
        assert!(authorized_secret
            .verify_signature(&owner_verifying_key)
            .is_ok());

        // Test with wrong key
        let wrong_key = SigningKey::generate(&mut OsRng).verifying_key();
        assert!(authorized_secret.verify_signature(&wrong_key).is_err());
    }

    // ============================================================================
    // COMPREHENSIVE COMPOSABLESTATE TESTS
    // ============================================================================

    #[test]
    fn test_verify_empty_state() {
        let (state, params, _) = create_test_state_and_params();
        let secrets = RoomSecretsV1::default();

        assert!(secrets.verify(&state, &params).is_ok());
    }

    #[test]
    fn test_verify_valid_state_with_version() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &owner_sk));

        assert!(secrets.verify(&state, &params).is_ok());
    }

    #[test]
    fn test_verify_fails_with_invalid_version_signature() {
        let (state, params, _owner_sk) = create_test_state_and_params();
        let wrong_sk = SigningKey::generate(&mut OsRng);

        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &wrong_sk)); // Wrong signature!

        let result = secrets.verify(&state, &params);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("Invalid version record signature"));
    }

    #[test]
    fn test_verify_fails_with_invalid_secret_signature() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();
        let wrong_sk = SigningKey::generate(&mut OsRng);

        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &wrong_sk)); // Wrong signature!

        let result = secrets.verify(&state, &params);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("Invalid encrypted secret signature"));
    }

    #[test]
    fn test_verify_fails_with_mismatched_current_version() {
        let (state, params, owner_sk) = create_test_state_and_params();

        let mut secrets = RoomSecretsV1 {
            current_version: 2,
            ..Default::default()
        }; // Mismatch!
        secrets.versions.push(create_version_record(1, &owner_sk));

        let result = secrets.verify(&state, &params);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("does not match maximum version"));
    }

    #[test]
    fn test_verify_fails_with_nonzero_current_but_no_versions() {
        let (state, params, _) = create_test_state_and_params();

        let secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        // No versions!

        let result = secrets.verify(&state, &params);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("no version records exist"));
    }

    #[test]
    fn test_summarize_empty_state() {
        let (state, params, _) = create_test_state_and_params();
        let secrets = RoomSecretsV1::default();

        let summary = secrets.summarize(&state, &params);
        assert_eq!(summary.current_version, 0);
        assert!(summary.version_ids.is_empty());
        assert!(summary.member_secrets.is_empty());
    }

    #[test]
    fn test_summarize_with_data() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        let mut secrets = RoomSecretsV1 {
            current_version: 2,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets.versions.push(create_version_record(2, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 2, &owner_sk));

        let summary = secrets.summarize(&state, &params);
        assert_eq!(summary.current_version, 2);
        assert_eq!(summary.version_ids.len(), 2);
        assert!(summary.version_ids.contains_key(&1));
        assert!(summary.version_ids.contains_key(&2));
        assert_eq!(summary.member_secrets.len(), 2);
        assert!(summary.member_secrets.contains_key(&(1, owner_id)));
        assert!(summary.member_secrets.contains_key(&(2, owner_id)));
    }

    #[test]
    fn test_delta_no_changes() {
        let (state, params, _) = create_test_state_and_params();
        let secrets = RoomSecretsV1::default();
        let summary = secrets.summarize(&state, &params);

        let delta = secrets.delta(&state, &params, &summary);
        assert!(delta.is_none());
    }

    #[test]
    fn test_delta_new_version() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &owner_sk));

        let old_summary = SecretsSummary {
            current_version: 0,
            version_ids: BTreeMap::new(),
            member_secrets: BTreeMap::new(),
            member_secrets_v2: Default::default(),
            member_wraps: Default::default(),
        };

        let delta = secrets.delta(&state, &params, &old_summary).unwrap();
        assert_eq!(delta.current_version, Some(1));
        assert_eq!(delta.new_versions.len(), 1);
        assert_eq!(delta.new_encrypted_secrets.len(), 1);
    }

    #[test]
    fn test_delta_partial_update() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        let mut secrets = RoomSecretsV1 {
            current_version: 2,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets.versions.push(create_version_record(2, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 2, &owner_sk));

        let mut old_summary = SecretsSummary {
            current_version: 1,
            version_ids: BTreeMap::new(),
            member_secrets: BTreeMap::new(),
            member_secrets_v2: Default::default(),
            member_wraps: Default::default(),
        };
        old_summary
            .version_ids
            .insert(1, secrets.versions[0].digest());
        old_summary
            .member_secrets
            .insert((1, owner_id), secrets.encrypted_secrets[0].digest());

        let delta = secrets.delta(&state, &params, &old_summary).unwrap();
        assert_eq!(delta.current_version, Some(2));
        assert_eq!(delta.new_versions.len(), 1);
        assert_eq!(delta.new_versions[0].record.version, 2);
        assert_eq!(delta.new_encrypted_secrets.len(), 1);
        assert_eq!(delta.new_encrypted_secrets[0].secret.secret_version, 2);
    }

    #[test]
    fn test_apply_delta_add_first_version() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        let mut secrets = RoomSecretsV1::default();

        let delta = SecretsDelta {
            current_version: Some(1),
            new_versions: vec![create_version_record(1, &owner_sk)],
            new_encrypted_secrets: vec![create_encrypted_secret(owner_id, 1, &owner_sk)],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };

        let result = secrets.apply_delta(&state, &params, &Some(delta));
        assert!(result.is_ok(), "Failed: {:?}", result.err());
        assert_eq!(secrets.current_version, 1);
        assert_eq!(secrets.versions.len(), 1);
        assert_eq!(secrets.encrypted_secrets.len(), 1);
    }

    /// A second record at a held version never duplicates the version: one
    /// record per version is kept (the higher-ranked one), and the delta is
    /// not rejected over it (freenet/river#703).
    #[test]
    fn test_apply_delta_keeps_one_record_per_version() {
        let (state, params, owner_sk) = create_test_state_and_params();

        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        let held = create_version_record(1, &owner_sk);
        secrets.versions.push(held.clone());

        let mut other = held.record.clone();
        other.created_at += std::time::Duration::from_secs(1);
        let other = AuthorizedSecretVersionRecord::new(other, &owner_sk);
        let delta = SecretsDelta {
            current_version: None,
            new_versions: vec![other.clone()],
            new_encrypted_secrets: vec![],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };

        secrets
            .apply_delta(&state, &params, &Some(delta))
            .expect("a record at a held version must not fail the delta");
        let want = if other.digest() > held.digest() {
            other
        } else {
            held
        };
        assert_eq!(secrets.versions, vec![want]);
    }

    #[test]
    fn test_apply_delta_skips_secret_for_nonexistent_member() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let fake_member_id = MemberId::from(&SigningKey::generate(&mut OsRng).verifying_key());

        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));

        let delta = SecretsDelta {
            current_version: None,
            new_versions: vec![],
            new_encrypted_secrets: vec![create_encrypted_secret(fake_member_id, 1, &owner_sk)],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };

        // Should succeed — secret for removed member is silently skipped
        let result = secrets.apply_delta(&state, &params, &Some(delta));
        assert!(
            result.is_ok(),
            "Should skip non-existent member, got: {:?}",
            result.err()
        );
        // The secret should not have been added
        assert!(
            !secrets
                .encrypted_secrets
                .iter()
                .any(|s| s.secret.member_id == fake_member_id),
            "Secret for non-existent member should not be added"
        );
    }

    /// A blob at a version with no record is not admitted, and does not
    /// fail the delta (freenet/river#703).
    #[test]
    fn test_apply_delta_skips_secret_for_nonexistent_version() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        let mut secrets = RoomSecretsV1::default();

        let delta = SecretsDelta {
            current_version: None,
            new_versions: vec![],
            new_encrypted_secrets: vec![create_encrypted_secret(owner_id, 99, &owner_sk)], // Version 99 doesn't exist!
            new_member_key_wraps: Default::default(),
            new_encrypted_secrets_v2: Default::default(),
        };

        secrets
            .apply_delta(&state, &params, &Some(delta))
            .expect("a blob at an unknown version is skipped");
        assert!(secrets.encrypted_secrets.is_empty());
    }

    #[test]
    fn test_apply_delta_resolves_a_second_blob_by_rank() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &owner_sk));

        // The identical blob again is a re-delivery: a no-op, not an error
        // (freenet/river#703).
        let before = secrets.clone();
        let delta = SecretsDelta {
            current_version: None,
            new_versions: vec![],
            new_encrypted_secrets: vec![create_encrypted_secret(owner_id, 1, &owner_sk)],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };
        secrets
            .apply_delta(&state, &params, &Some(delta))
            .expect("re-delivering a held blob must not fail");
        assert_eq!(secrets, before);

        // A DIFFERENT owner-signed blob for the same (version, member) is
        // resolved by signature digest, not rejected: the summary carries the
        // blob's digest, so peers holding different ones converge
        // (freenet/river#703).
        let mut other = create_encrypted_secret(owner_id, 1, &owner_sk).secret;
        other.ciphertext = vec![9, 9, 9];
        let other = AuthorizedEncryptedSecretForMember::new(other, &owner_sk);
        let held = secrets.encrypted_secrets[0].clone();
        let delta = SecretsDelta {
            current_version: None,
            new_versions: vec![],
            new_encrypted_secrets: vec![other.clone()],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };
        secrets
            .apply_delta(&state, &params, &Some(delta))
            .expect("a second blob is resolved, not rejected");
        let want = if other.digest() > held.digest() {
            other
        } else {
            held
        };
        assert_eq!(secrets.encrypted_secrets, vec![want]);
    }

    /// A held version record re-delivered is a no-op; of two different
    /// records at one version the greater signature digest wins, from either
    /// side (freenet/river#703).
    #[test]
    fn test_apply_delta_redelivered_version_record_is_a_no_op() {
        let (state, params, owner_sk) = create_test_state_and_params();
        let record = create_version_record(1, &owner_sk);
        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            versions: vec![record.clone()],
            ..Default::default()
        };
        let before = secrets.clone();
        let delta = SecretsDelta {
            current_version: Some(1),
            new_versions: vec![record.clone()],
            new_encrypted_secrets: vec![],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };
        secrets
            .apply_delta(&state, &params, &Some(delta))
            .expect("re-delivering a held record must not fail");
        assert_eq!(secrets, before);

        let mut different = record.record.clone();
        different.created_at += std::time::Duration::from_secs(1);
        let different = AuthorizedSecretVersionRecord::new(different, &owner_sk);
        let (hi, lo) = if different.digest() > record.digest() {
            (different, record)
        } else {
            (record, different)
        };
        for (held, incoming) in [(lo.clone(), hi.clone()), (hi.clone(), lo.clone())] {
            let mut secrets = RoomSecretsV1 {
                current_version: 1,
                versions: vec![held.clone()],
                ..Default::default()
            };
            let summary = secrets.summarize(&state, &params);
            let sender = RoomSecretsV1 {
                current_version: 1,
                versions: vec![incoming.clone()],
                ..Default::default()
            };
            let delta = sender.delta(&state, &params, &summary);
            assert_eq!(
                delta.is_some(),
                incoming == hi,
                "only the winner is offered"
            );
            secrets
                .apply_delta(
                    &state,
                    &params,
                    &Some(SecretsDelta {
                        current_version: None,
                        new_versions: vec![incoming],
                        new_encrypted_secrets: vec![],
                        new_encrypted_secrets_v2: Default::default(),
                        new_member_key_wraps: Default::default(),
                    }),
                )
                .expect("an equal-version record must not fail the delta");
            assert_eq!(secrets.versions, vec![hi.clone()]);
        }
    }

    #[test]
    fn test_apply_delta_rejects_invalid_version_transition() {
        let (state, params, owner_sk) = create_test_state_and_params();

        let mut secrets = RoomSecretsV1 {
            current_version: 2,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets.versions.push(create_version_record(2, &owner_sk));

        // A lower current version never moves it backward. It is a no-op
        // rather than an error: a delta computed against a stale summary
        // carries one (freenet/river#703).
        let delta = SecretsDelta {
            current_version: Some(1),
            new_versions: vec![],
            new_encrypted_secrets: vec![],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };

        secrets
            .apply_delta(&state, &params, &Some(delta))
            .expect("an older current version is a no-op");
        assert_eq!(secrets.current_version, 2);
    }

    #[test]
    fn test_apply_delta_rejects_nonexistent_current_version() {
        let (state, params, _owner_sk) = create_test_state_and_params();

        let mut secrets = RoomSecretsV1::default();

        let delta = SecretsDelta {
            current_version: Some(99), // Version 99 doesn't exist!
            new_versions: vec![],
            new_encrypted_secrets: vec![],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };

        let result = secrets.apply_delta(&state, &params, &Some(delta));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("non-existent version"));
    }

    #[test]
    fn test_apply_delta_prunes_removed_member_secrets() {
        let (mut state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        // Add a member
        let member_sk = SigningKey::generate(&mut OsRng);
        let member_vk = member_sk.verifying_key();
        let member_id = MemberId::from(&member_vk);

        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk,
        };
        let auth_member = AuthorizedMember::new(member, &owner_sk);
        state.members.members.push(auth_member);

        // Set up secrets with both owner and member
        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(member_id, 1, &owner_sk));

        assert_eq!(secrets.encrypted_secrets.len(), 2);

        // Remove the member
        state.members.members.clear();

        // Apply empty delta (triggers pruning)
        let delta = SecretsDelta {
            current_version: None,
            new_versions: vec![],
            new_encrypted_secrets: vec![],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };

        let result = secrets.apply_delta(&state, &params, &Some(delta));
        assert!(result.is_ok());

        // Member's secret should be pruned, owner's should remain
        assert_eq!(secrets.encrypted_secrets.len(), 1);
        assert_eq!(secrets.encrypted_secrets[0].secret.member_id, owner_id);
    }

    #[test]
    fn test_has_complete_distribution_empty() {
        let secrets = RoomSecretsV1::default();
        let members = HashMap::new();

        assert!(secrets.has_complete_distribution(&members));
    }

    #[test]
    fn test_has_complete_distribution_complete() {
        let (_state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &owner_sk));

        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: params.owner,
        };
        let auth_member = AuthorizedMember::new(member, &owner_sk);

        let mut members = HashMap::new();
        members.insert(owner_id, &auth_member);

        assert!(secrets.has_complete_distribution(&members));
    }

    #[test]
    fn test_has_complete_distribution_incomplete() {
        let (_state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        let member_sk = SigningKey::generate(&mut OsRng);
        let member_vk = member_sk.verifying_key();
        let member_id = MemberId::from(&member_vk);

        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &owner_sk));
        // Missing secret for member_id!

        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk,
        };
        let auth_member = AuthorizedMember::new(member, &owner_sk);

        let mut members = HashMap::new();
        members.insert(member_id, &auth_member);

        assert!(!secrets.has_complete_distribution(&members));
    }

    /// Regression test: apply_delta should succeed when the delta contains
    /// encrypted secrets for a member that was simultaneously removed from
    /// parent_state.members (e.g. ban or max_members eviction).
    #[test]
    fn test_apply_delta_with_removed_member_secret() {
        let (mut state, params, owner_sk) = create_test_state_and_params();
        let owner_id = params.owner_id();

        // Add a member
        let member_sk = SigningKey::generate(&mut OsRng);
        let member_vk = member_sk.verifying_key();
        let member_id = MemberId::from(&member_vk);

        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk,
        };
        let auth_member = AuthorizedMember::new(member, &owner_sk);
        state.members.members.push(auth_member);

        // Set up initial secrets with version 1
        let mut secrets = RoomSecretsV1 {
            current_version: 1,
            ..Default::default()
        };
        secrets.versions.push(create_version_record(1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(owner_id, 1, &owner_sk));
        secrets
            .encrypted_secrets
            .push(create_encrypted_secret(member_id, 1, &owner_sk));

        // Now remove the member (simulates ban)
        state.members.members.clear();

        // Delta includes a new secret version with encrypted secret for removed member
        let delta = SecretsDelta {
            current_version: Some(2),
            new_versions: vec![create_version_record(2, &owner_sk)],
            new_encrypted_secrets: vec![
                create_encrypted_secret(owner_id, 2, &owner_sk),
                create_encrypted_secret(member_id, 2, &owner_sk), // member was removed
            ],
            new_encrypted_secrets_v2: Default::default(),
            new_member_key_wraps: Default::default(),
        };

        // Previously this would error; now it should succeed
        let result = secrets.apply_delta(&state, &params, &Some(delta));
        assert!(
            result.is_ok(),
            "apply_delta should skip removed member's secret, got: {:?}",
            result.err()
        );

        // Removed member's secrets should be pruned
        assert!(
            !secrets
                .encrypted_secrets
                .iter()
                .any(|s| s.secret.member_id == member_id),
            "Removed member's secrets should be pruned"
        );

        // Owner's secrets should remain
        assert!(
            secrets
                .encrypted_secrets
                .iter()
                .any(|s| s.secret.member_id == owner_id && s.secret.secret_version == 2),
            "Owner's new secret should be present"
        );
    }
}
