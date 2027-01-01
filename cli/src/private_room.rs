//! CLI-side helpers for private-room secret handling, mirroring the UI's
//! `ui/src/room_data.rs` (`seal_invitee_nickname`,
//! `current_secret_from_state`, the `repopulate`-style decrypt loop) and
//! `ui/src/components/members.rs` (`collect_invitation_secrets`) — see issue
//! freenet/river#302 for the long-term consolidation plan into a shared,
//! non-WASM-compiled crate. Until that lands, the two copies MUST emit
//! byte-identical results so a UI-issued invitation and a CLI-issued
//! invitation are wire-interchangeable.

use ed25519_dalek::{SigningKey, VerifyingKey};
use river_core::ecies::{encrypt_with_symmetric_key, seal_bytes};
use river_core::room_state::content::{
    ActionContentV1, ReplyContentV1, TextContentV1, CONTENT_TYPE_REPLY, REPLY_CONTENT_VERSION,
};
use river_core::room_state::member::MemberId;
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
use river_core::room_state::message::{MessageId, RoomMessageBody};
use river_core::room_state::privacy::{PrivacyMode, SealedBytes};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};
use std::collections::HashMap;

/// Collect every room secret this CLI holds for a private room, keyed by
/// `secret_version`. Returns an empty map for a public room.
///
/// Sources, in order of authority:
/// 1. **Owner-signed contract blobs.** Every blob in
///    `state.secrets.encrypted_secrets` addressed to this member is decrypted
///    with `self_sk` and inserted. The owner addresses an
///    `AuthorizedEncryptedSecretForMember` to *every* member, including
///    themselves, so this branch works uniformly for owners and non-owners —
///    we do NOT special-case `is_owner`. (An earlier draft of this function
///    derived owner secrets via [`river_core::key_derivation::derive_room_secret`],
///    but the UI's room-creation path seeds v0 from
///    `river_core::ecies::generate_room_secret()` — a random value — NOT from
///    derivation. Deriving here would produce the wrong v0 for any room that
///    was created via the UI, then later inherited by a CLI owner. The
///    deterministic derivation in `derive_room_secret` is used only by the
///    *rotation* paths, where its convergence property is needed; the initial
///    secret has no such requirement.)
/// 2. **Persisted `invitation_secrets`.** Secrets carried in via prior
///    `Invitation` artifacts (issue freenet/river#302) for versions the
///    contract has not yet provided an owner-signed blob for. Folded in
///    second so an owner-signed blob takes precedence on the same version —
///    mirrors `RoomData::repopulate_secrets_from_state` in the UI.
pub fn collect_secrets_for_room(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    self_sk: &SigningKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
) -> HashMap<u32, [u8; 32]> {
    if state.configuration.configuration.privacy_mode != PrivacyMode::Private {
        return HashMap::new();
    }

    let mut secrets: HashMap<u32, [u8; 32]> = HashMap::new();

    // Decrypt every contract blob addressed to this member — owner-signed,
    // so authoritative. Surfaces a decrypt failure as a `warn!` rather than
    // a silent swallow: a decrypt failure at this branch means the
    // sender_ephemeral / member_id pairing didn't match `self_sk`, which
    // would indicate a real key-mismatch bug or contract-state corruption.
    for (version, secret) in member_secrets(state, owner_vk, self_sk) {
        secrets.insert(version, secret);
    }

    for (&version, secret) in invitation_secrets {
        secrets.entry(version).or_insert(*secret);
    }

    secrets
}

/// Every room secret `self_sk` can read from `state`, through river-core's
/// `secrets_for_member` (v2 records first, then v1 blobs for older versions).
/// A record that does not open (damaged, or sealed to another key) is skipped,
/// never a panic: riverctl's release build is `panic = "abort"` (#874).
fn member_secrets(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    self_sk: &SigningKey,
) -> std::collections::BTreeMap<u32, [u8; 32]> {
    river_core::pq_secrets::secrets_for_member(self_sk, owner_vk, &state.secrets)
}

/// Seal a room display / identity field (room name, description, or member
/// nickname) according to the room's privacy mode, using a **secrets map**
/// already collected via [`collect_secrets_for_room`].
///
/// - **Public room** → `SealedBytes::public(plaintext)` (unchanged behaviour).
/// - **Private room** → AES-256-GCM sealed under the room's CURRENT-version
///   secret, mirroring the UI's `seal_bytes` metadata paths
///   (`ui/src/room_data.rs`, `ui/src/components/room_list/edit_room_modal.rs`).
///   **Errors** when that secret is unavailable rather than emitting a public
///   value: a plaintext name / nickname / description in a private room is both
///   a privacy leak (it deanonymises the member / room to every peer) AND, for
///   the name, rejected by the contract's config guard (`configuration.rs`:
///   "Private room must have encrypted display metadata"). riverctl never
///   silently leaks plaintext into a private room.
///
/// The write-side counterpart of [`crate::api::unseal_nickname_display`]: the
/// single sealing decision behind `member set-nickname` and `room config
/// --name/--description`. (`room create` seals its owner metadata inline under a
/// freshly-generated secret rather than through this state-derived helper.)
pub fn seal_field_for_room(
    state: &ChatRoomStateV1,
    secrets: &HashMap<u32, [u8; 32]>,
    plaintext: &[u8],
) -> Result<SealedBytes, String> {
    if state.configuration.configuration.privacy_mode != PrivacyMode::Private {
        return Ok(SealedBytes::public(plaintext.to_vec()));
    }
    let version = state.secrets.current_version;
    let secret = secrets.get(&version).ok_or_else(|| {
        format!(
            "Private room secret v{version} is not available yet, so this value \
             cannot be sealed. riverctl will not send plaintext into a private \
             room. Try again once the room has finished syncing."
        )
    })?;
    Ok(seal_bytes(plaintext, secret, version))
}

/// Collect a secrets map into the wire-format `Vec<(version, secret)>` carried
/// by `Invitation::room_secrets`, sorted ascending by version so the encoded
/// invitation is deterministic — the encoded string is fingerprinted for
/// processed-invite dedup, so it must be stable across decode/re-encode
/// cycles. Mirrors UI's `collect_invitation_secrets` in
/// `ui/src/components/members.rs` — keep the names in step.
pub fn collect_invitation_secrets(secrets: &HashMap<u32, [u8; 32]>) -> Vec<(u32, [u8; 32])> {
    let mut out: Vec<(u32, [u8; 32])> = secrets.iter().map(|(&v, &s)| (v, s)).collect();
    out.sort_unstable_by_key(|(v, _)| *v);
    out
}

/// Merge a freshly-accepted `Invitation`'s `room_secrets` into the CLI's
/// previously-persisted `invitation_secrets` map for the same room.
///
/// New invitation entries WIN on version collision — matches the UI's
/// `extend()` semantics at
/// `ui/src/components/app/freenet_api/response_handler/get_response.rs`,
/// where "`extend` covers both the freshly-inserted entry and a pre-existing
/// one (a re-accepted invite)". Pre-existing entries the new invitation
/// does NOT carry are preserved — a re-accept of an older invitation must
/// NOT drop newer versions the CLI already holds (skeptical-review-round-2
/// finding H1 on PR #303).
pub fn merge_invitation_secrets(
    mut existing: HashMap<u32, [u8; 32]>,
    incoming: &[(u32, [u8; 32])],
) -> HashMap<u32, [u8; 32]> {
    for (v, s) in incoming.iter().copied() {
        existing.insert(v, s);
    }
    existing
}

/// Compute the `SealedBytes` for an invitee's chosen nickname at join time.
///
/// For a public room → `Some(SealedBytes::public(...))`.
///
/// For a private room → prefer the secret from the freshly-fetched network
/// `state` (owner-signed, authoritative); fall back to a secret supplied by
/// the invitation artifact (issue freenet/river#302), so a brand-new invitee
/// can seal at join WITHOUT waiting for the chat-delegate back-fill. Returns
/// `None` for a private room when no secret is available at the room's
/// `current_secret_version` from either source — the caller then defers
/// `member_info` rather than leaking a plaintext nickname into a private
/// room. Mirrors the UI's `seal_invitee_nickname` in `ui/src/room_data.rs`.
pub fn seal_invitee_nickname(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    self_sk: &SigningKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
    preferred_nickname: &str,
) -> Option<SealedBytes> {
    if state.configuration.configuration.privacy_mode != PrivacyMode::Private {
        return Some(SealedBytes::public(preferred_nickname.as_bytes().to_vec()));
    }
    let current = current_secret_from_state(state, owner_vk, self_sk).or_else(|| {
        let version = state.secrets.current_version;
        invitation_secrets
            .get(&version)
            .map(|secret| (*secret, version))
    });
    if let Some((secret, version)) = current {
        return Some(seal_bytes(preferred_nickname.as_bytes(), &secret, version));
    }
    // No current-version secret: seal under the newest version this member holds
    // (from the room's records or the invitation). Deferring the record would
    // strand the invitee for good, because the record is what publishes their
    // post-quantum key, and the owner seals no secret to a member without one
    // (freenet/river#43). Members banned since that version still hold it, so it
    // seals only the placeholder; `build_member_info_heal` swaps the chosen name
    // in once the current secret arrives.
    let (version, secret) =
        river_core::pq_secrets::held_secrets(self_sk, owner_vk, &state.secrets, invitation_secrets)
            .into_iter()
            .max_by_key(|(version, _)| *version)?;
    Some(seal_bytes(
        PLACEHOLDER_NICKNAME.as_bytes(),
        &secret,
        version,
    ))
}

/// The nickname a member's record carries while only an older room secret is
/// held (see [`seal_invitee_nickname`]), and riverctl's generic fallback
/// elsewhere: one string shared by every River client.
pub(crate) use river_core::room_state::member_info::PLACEHOLDER_NICKNAME;

/// Self-heal for the "Unknown member" condition (issue freenet/river#304),
/// the CLI counterpart of the UI's `RoomData::build_member_info_heal` in
/// `ui/src/room_data.rs`.
///
/// When the network's canonical `state` shows this member in `members` but
/// with no matching `member_info` entry, they render as **"Unknown"** to
/// every other peer. This builds a self-signed `AuthorizedMemberInfo` to
/// re-publish so the entry is restored; the caller emits it as a standalone
/// `member_info`-only UPDATE delta.
///
/// Returns `None` when there is nothing to heal (or healing would do harm):
/// - the member is the room **owner** (their `member_info` is managed
///   separately, exactly as the UI skips the owner);
/// - the member is **not in `state.members`** (not stranded — nothing to
///   re-publish; `ApiClient::build_rejoin_delta` handles the pruned-member
///   case where they need re-adding to `members`);
/// - the member **already has a `member_info` entry** (not stranded);
/// - the member would **not survive `post_apply_cleanup`** (not anchored by a
///   recent message / active DM / current-version secret). Publishing a
///   `member_info`-only UPDATE for such a member makes the contract run its
///   cleanup and PRUNE them from `members` — removing rather than healing. The
///   check simulates the contract's own `post_apply_cleanup` so it can't drift.
///   Such a member becomes anchored once they author a message (a normal
///   `riverctl message send` re-adds + anchors them via `build_rejoin_delta`),
///   and a later GET then heals.
///
/// A non-owner's `member_info` is only valid on the contract when self-signed
/// by that member's own key, so this heal can ONLY be produced client-side by
/// the affected member — never owner-side. That is exactly what this returns,
/// signed with `self_sk`.
///
/// The nickname is the persisted `self_nickname` (the handle the member chose
/// at join time, kept for exactly this case) when present, else the generic
/// `"Member"` placeholder — the same fallback `ApiClient::build_rejoin_delta`
/// uses, so the CLI stays self-consistent. (`self_nickname` is `None` only for
/// a room joined before that field existed, or the room owner, who is skipped
/// above.) The CLI deliberately does NOT mirror the UI's deterministic
/// "hacker-handle" default: that 30x30 word table lives in `ui/src/nickname.rs`
/// and is not shared via `river-core`, and duplicating it here would be a
/// drift hazard for no functional benefit.
///
/// For a **public** room the nickname is published as public bytes. For a
/// **private** room it must be encrypted: it is sealed under the room's
/// current-version secret (resolved from the owner-signed contract blob or the
/// invitation-carried `invitation_secrets`, via [`seal_invitee_nickname`]). If
/// no secret is available at the current version this returns `None` (deferring
/// the heal) rather than leak a plaintext nickname — the member stays "Unknown"
/// until a later GET once the secret has arrived.
///
/// Privacy mode and the secret are read entirely from the supplied network
/// `state` / `invitation_secrets`; the nickname's plaintext is never published
/// in a private room without a secret to seal it.
pub fn build_member_info_heal(
    state: &ChatRoomStateV1,
    self_sk: &SigningKey,
    owner_vk: &VerifyingKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
    self_nickname: Option<&str>,
) -> Option<AuthorizedMemberInfo> {
    let self_vk = self_sk.verifying_key();
    if self_vk == *owner_vk {
        // A record without our post-quantum key (one signed before
        // freenet/river#43) is re-published with it, as the UI's
        // `RoomData::build_member_info_heal` does.
        if let Some(upgraded) = state.member_info.kem_key_upgrade(self_sk) {
            return Some(upgraded);
        }
        // The owner's record is otherwise managed by the owner's own edits.
        // One with no record at all gets one here (as the UI's heal does):
        // until its record carries its key the owner seals no secret version
        // (`pq_secrets::owner_holds_key`), and nobody else may sign it.
        let current = current_secret_from_state(state, owner_vk, self_sk).or_else(|| {
            let version = state.secrets.current_version;
            invitation_secrets.get(&version).map(|s| (*s, version))
        });
        return state.member_info.own_record_if_missing(
            self_sk,
            &state.configuration.configuration,
            self_nickname,
            current,
            state.secrets.current_version,
        );
    }

    // Only for someone in the room, as a member or an open (proof-of-work)
    // member. The room can keep the record of a pruned member as ban evidence:
    // repairing that one is an update that helps nobody, and a rejoin repairs
    // it anyway (`rejoin_member_info`).
    let in_room = |state: &ChatRoomStateV1| {
        let members = &state.members.members;
        let open = &state.provisional.entries;
        members.iter().any(|m| m.member.member_vk == self_vk)
            || open.iter().any(|e| e.provisional.member_vk == self_vk)
    };
    if !in_room(state) {
        return None;
    }
    let repaired =
        repaired_member_info(state, self_sk, owner_vk, invitation_secrets, self_nickname)?;

    // Defer if this member is NOT anchored against inactivity-prune.
    //
    // A `member_info`-only UPDATE carries no `MembersDelta`, but the contract
    // runs `ChatRoomStateV1::post_apply_cleanup` on every apply. That prunes any
    // member not anchored by a recent message / active DM / current-version
    // `encrypted_secrets` recipient (or an ancestor of one in the invite chain).
    // If we publish a heal for an UNanchored member, the cleanup the UPDATE
    // triggers would prune that very member from `members`, turning a repair
    // (of any kind: a first record, the key upgrade, the reseal) into a removal
    // (Codex review on PR #358). Healing is also futile in that case: the next
    // cleanup would prune them regardless. So: simulate the cleanup on a clone
    // and only heal if self survives it. Using the contract's own
    // `post_apply_cleanup` (rather than re-deriving the anchor set) keeps this
    // faithful and drift-proof. The member becomes anchored once they author a
    // message (a normal `riverctl message send` already re-adds + anchors via
    // `build_rejoin_delta`), and a later GET then heals. Checked last, so the
    // clone is made only when there is something to publish.
    let params = ChatRoomParametersV1 { owner: *owner_vk };
    let mut after_cleanup = state.clone();
    after_cleanup.post_apply_cleanup(&params).ok()?;
    in_room(&after_cleanup).then_some(repaired)
}

/// The record [`build_member_info_heal`] would publish for a non-owner who is
/// in the room: the key upgrade, the placeholder reseal, or a first record.
/// `None` when the held record needs no repair or the nickname cannot be sealed
/// yet.
fn repaired_member_info(
    state: &ChatRoomStateV1,
    self_sk: &SigningKey,
    owner_vk: &VerifyingKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
    self_nickname: Option<&str>,
) -> Option<AuthorizedMemberInfo> {
    // A record without our post-quantum key: see the owner's case above.
    if let Some(upgraded) = state.member_info.kem_key_upgrade(self_sk) {
        return Some(upgraded);
    }
    let self_vk = self_sk.verifying_key();
    let member_id = MemberId::from(&self_vk);
    let in_members = state
        .members
        .members
        .iter()
        .any(|m| m.member.member_vk == self_vk);
    if !in_members {
        return None; // an open member's join publishes its first record
    }
    // A placeholder sealed under an older secret at join becomes the chosen
    // name once the current secret is held (as the UI's heal does).
    if let Some(chosen) = self_nickname {
        let held = river_core::pq_secrets::held_secrets(
            self_sk,
            owner_vk,
            &state.secrets,
            invitation_secrets,
        );
        if let Some(resealed) = state.member_info.placeholder_nickname_reseal(
            self_sk,
            &held,
            state.secrets.current_version,
            state.configuration.configuration.max_nickname_size,
            chosen,
        ) {
            return Some(resealed);
        }
    }
    let has_member_info = state
        .member_info
        .member_info
        .iter()
        .any(|i| i.member_info.member_id == member_id);
    if has_member_info {
        return None; // already present — not stranded
    }

    // Stranded — re-publish our own member_info. The nickname the member
    // chose at join time (kept in `self_nickname`) if we still have it AND it
    // fits the room's current `max_nickname_size`, else the generic "Member"
    // placeholder.
    //
    // Both candidates must fit the room's `max_nickname_size`, a client rule
    // riverctl and the UI check before signing (the room itself holds
    // nicknames only to a fixed ceiling). `declared_len()` is the plaintext
    // byte length for both public and sealed values, so comparing `nick.len()`
    // here matches that check. If even the "Member" placeholder is over the
    // limit (a room configured with `max_nickname_size < 6`), DEFER the heal
    // entirely (`None`) rather than sign a nickname over the room's limit
    // (Codex review on PR #358).
    let max_nickname_size = state.configuration.configuration.max_nickname_size;
    let nickname = self_nickname
        .filter(|nick| nick.len() <= max_nickname_size)
        .unwrap_or(PLACEHOLDER_NICKNAME);
    if nickname.len() > max_nickname_size {
        return None; // not even the placeholder fits — defer
    }

    // Seal (public bytes for a public room; AES-256-GCM under the current
    // secret for a private room). `None` for a private room with no secret →
    // defer the heal rather than leak a plaintext nickname.
    let sealed = seal_invitee_nickname(state, owner_vk, self_sk, invitation_secrets, nickname)?;

    // version: 0 is safe — the heal only fires when no `member_info` entry
    // exists in `state` (the `has_member_info` check above), so this is never
    // version-compared against an existing entry.
    let info = MemberInfo {
        member_id,
        version: 0,
        preferred_nickname: sealed,
        deputies: Vec::new(),
        kem_public_key: river_core::pq_kem::published_kem_public_key(self_sk),
    };
    Some(AuthorizedMemberInfo::new_with_member_key(info, self_sk))
}

/// Decrypt the room's current-version secret out of a raw network
/// `ChatRoomStateV1`, for the member who holds `self_sk`. Returns `None` for
/// a public room, when the blob for the current version has not been issued
/// for this member yet, or when decryption fails. Mirrors the UI's
/// `current_secret_from_state` in `ui/src/room_data.rs`.
fn current_secret_from_state(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    self_sk: &SigningKey,
) -> Option<([u8; 32], u32)> {
    let version = state.secrets.current_version;
    let secret = member_secrets(state, owner_vk, self_sk).remove(&version)?;
    Some((secret, version))
}

/// Build the `RoomMessageBody` for an outgoing chat message.
///
/// For a **public** room this is the plaintext body (unchanged behaviour).
/// For a **private** room the plaintext is encrypted under the room's
/// current-version secret with AES-256-GCM, mirroring the UI's send path in
/// `ui/src/components/conversation.rs` (`TextContentV1::encode` →
/// `encrypt_with_symmetric_key` → `RoomMessageBody::private`). The secret is
/// resolved exactly like [`seal_invitee_nickname`]: from the member's own
/// owner-signed `encrypted_secrets` blob in contract state, falling back to
/// the secret carried in the `Invitation` this member joined with
/// (`invitation_secrets`). [`collect_secrets_for_room`] folds both sources.
///
/// Returns an error (rather than falling back to a public body, which a
/// private room does not admit, so the message would silently vanish) when
/// no secret is available for the current version — see [`resolve_current_secret`]. Also errors if the resulting
/// body exceeds the room's `max_message_size` — see [`guard_message_size`].
pub fn build_message_body(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    self_sk: &SigningKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
    text: String,
) -> Result<RoomMessageBody, String> {
    let content = if state.configuration.configuration.privacy_mode != PrivacyMode::Private {
        RoomMessageBody::public(text)
    } else {
        let (secret, version) =
            resolve_current_secret(state, owner_vk, self_sk, invitation_secrets)?;
        // Mirror the UI: CBOR-encode the text content, then AES-256-GCM seal
        // it under the current room secret with a fresh random nonce.
        let content_bytes = TextContentV1::new(text).encode();
        let (ciphertext, nonce) = encrypt_with_symmetric_key(&secret, &content_bytes);
        RoomMessageBody::private_text(ciphertext, nonce, version)
    };

    guard_message_size(state, content)
}

/// Build the `RoomMessageBody` for an outgoing **action** (edit / delete /
/// reaction / remove_reaction).
///
/// For a **public** room this is the plaintext action body (unchanged
/// behaviour, identical to `RoomMessageBody::{edit,delete,reaction,…}`). For a
/// **private** room the CBOR-encoded `ActionContentV1` is encrypted under the
/// room's current-version secret with AES-256-GCM and emitted as
/// `RoomMessageBody::private_action`, mirroring the UI's action paths in
/// `ui/src/components/conversation.rs`.
///
/// Secret resolution, the no-secret error (never a silent public fallback the
/// contract would reject in a private room), the stale-version guard, and the
/// over-`max_message_size` guard are all identical to [`build_message_body`] —
/// they share [`resolve_current_secret`] and [`guard_message_size`]. The
/// caller builds the `ActionContentV1` (e.g. `ActionContentV1::edit(target,
/// new_text)`); this helper owns the sealing and the public/private decision so
/// every action call site routes through the same privacy logic.
pub fn build_action_body(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    self_sk: &SigningKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
    action: ActionContentV1,
) -> Result<RoomMessageBody, String> {
    let content = if state.configuration.configuration.privacy_mode != PrivacyMode::Private {
        // Public action body — byte-identical to the dedicated constructors
        // (`RoomMessageBody::edit/delete/reaction/remove_reaction`), which all
        // wrap `ActionContentV1::encode()` in a `Public` body.
        use river_core::room_state::content::{ACTION_CONTENT_VERSION, CONTENT_TYPE_ACTION};
        RoomMessageBody::public_raw(CONTENT_TYPE_ACTION, ACTION_CONTENT_VERSION, action.encode())
    } else {
        let (secret, version) =
            resolve_current_secret(state, owner_vk, self_sk, invitation_secrets)?;
        let content_bytes = action.encode();
        let (ciphertext, nonce) = encrypt_with_symmetric_key(&secret, &content_bytes);
        RoomMessageBody::private_action(ciphertext, nonce, version)
    };

    guard_message_size(state, content)
}

/// Build the `RoomMessageBody` for an outgoing **reply**.
///
/// For a **public** room this is the plaintext reply body (unchanged
/// behaviour, identical to `RoomMessageBody::reply`). For a **private** room
/// the CBOR-encoded `ReplyContentV1` is encrypted under the room's
/// current-version secret with AES-256-GCM and emitted as a private body with
/// `content_type = CONTENT_TYPE_REPLY`, mirroring the UI's reply path in
/// `ui/src/components/conversation.rs` (which uses
/// `RoomMessageBody::private(CONTENT_TYPE_REPLY, REPLY_CONTENT_VERSION, …)` —
/// there is no `private_reply` convenience constructor).
///
/// Secret resolution, the no-secret error, the stale-version guard, and the
/// over-`max_message_size` guard are identical to [`build_message_body`].
#[allow(clippy::too_many_arguments)]
pub fn build_reply_body(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    self_sk: &SigningKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
    text: String,
    target_message_id: MessageId,
    target_author_name: String,
    target_content_preview: String,
) -> Result<RoomMessageBody, String> {
    let content = if state.configuration.configuration.privacy_mode != PrivacyMode::Private {
        RoomMessageBody::reply(
            text,
            target_message_id,
            target_author_name,
            target_content_preview,
        )
    } else {
        let (secret, version) =
            resolve_current_secret(state, owner_vk, self_sk, invitation_secrets)?;
        let reply = ReplyContentV1::new(
            text,
            target_message_id,
            target_author_name,
            target_content_preview,
        );
        let content_bytes = reply.encode();
        let (ciphertext, nonce) = encrypt_with_symmetric_key(&secret, &content_bytes);
        RoomMessageBody::private(
            CONTENT_TYPE_REPLY,
            REPLY_CONTENT_VERSION,
            ciphertext,
            nonce,
            version,
        )
    };

    guard_message_size(state, content)
}

/// Resolve the room's **current-version** secret for the member holding
/// `self_sk`, for sealing an outgoing private-room body.
///
/// Returns `(secret, current_version)` or an error (rather than falling back
/// to a public body, which a private room does not admit, so the message
/// would silently vanish) when no secret is available for the current
/// version — the room owner must re-provision this
/// member's secret, or the member must rejoin via a fresh invitation that
/// carries the current version. Sealing only ever under `current_version`
/// (never a stale version other members can't read) mirrors the
/// nickname-sealing guard in [`seal_invitee_nickname`].
///
/// Shared by [`build_message_body`], [`build_action_body`], and
/// [`build_reply_body`] so all four message kinds (text / action / reply) make
/// the identical secret-resolution decision — a divergence here would leak one
/// kind of private content as an unsealed public body.
fn resolve_current_secret(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    self_sk: &SigningKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
) -> Result<([u8; 32], u32), String> {
    let version = state.secrets.current_version;
    let secrets = collect_secrets_for_room(state, owner_vk, self_sk, invitation_secrets);
    let secret = secrets.get(&version).copied().ok_or_else(|| {
        format!(
            "private room: no secret available for the current version (v{version}). \
             Sealing the message would be impossible. The room owner must share the \
             current room secret with this member (re-key / re-provision), or this \
             member must rejoin via a fresh invitation carrying v{version}."
        )
    })?;
    Ok((secret, version))
}

/// Fail loudly on an over-`max_message_size` body instead of letting the
/// contract drop it silently.
///
/// The contract enforces `max_message_size` by *silently dropping* the message
/// in `MessagesV1::apply_delta` (a `retain`, not an `Err`), so without this
/// guard a too-long message would report success while never being delivered.
/// The limit is measured against the body's `content_len()` — for a private
/// room that is the AES-256-GCM **ciphertext** length (raw content + a 16-byte
/// authentication tag + CBOR framing), so content that fits as public can
/// exceed the limit once sealed. Mirrors the UI's pre-send guard in
/// `ui/src/components/conversation.rs`. Shared by every `build_*` helper so the
/// guard can never drift between message kinds.
pub(crate) fn guard_message_size(
    state: &ChatRoomStateV1,
    content: RoomMessageBody,
) -> Result<RoomMessageBody, String> {
    let max = state.configuration.configuration.max_message_size;
    let len = content.content_len();
    if len > max {
        return Err(format!(
            "message too large: {len} encoded bytes exceeds the room's \
             max_message_size of {max} bytes.{}",
            if content.is_private() {
                " Private-room messages are AES-256-GCM sealed, which adds a \
                 16-byte authentication tag plus CBOR framing over the raw content."
            } else {
                ""
            }
        ));
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::ecies::{
        decrypt_with_symmetric_key, encrypt_secret_for_member, generate_room_secret,
    };
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::content::{ActionContentV1, ReplyContentV1, CONTENT_TYPE_REPLY};
    use river_core::room_state::message::MessageId;
    use river_core::room_state::privacy::PrivacyMode;
    use river_core::room_state::secret::{
        AuthorizedEncryptedSecretForMember, EncryptedSecretForMemberV1,
    };

    fn fresh_signing_key() -> SigningKey {
        SigningKey::from_bytes(&rand::Rng::gen::<[u8; 32]>(&mut rand::thread_rng()))
    }

    fn state_with_privacy(owner: &SigningKey, privacy: PrivacyMode) -> ChatRoomStateV1 {
        let mut state = ChatRoomStateV1::default();
        let config = Configuration {
            owner_member_id: owner.verifying_key().into(),
            privacy_mode: privacy,
            ..Configuration::default()
        };
        state.configuration = AuthorizedConfigurationV1::new(config, owner);
        state
    }

    /// Build an owner-signed `AuthorizedEncryptedSecretForMember` blob
    /// addressed to `recipient_vk`, carrying `secret` at `version`. Mirrors
    /// the UI's room-creation path (which uses `generate_room_secret` →
    /// `encrypt_secret_for_member` → `AuthorizedEncryptedSecretForMember`),
    /// so tests built on top exercise the actual contract-blob shape rather
    /// than a synthetic one.
    fn owner_blob(
        owner_sk: &SigningKey,
        recipient_vk: &ed25519_dalek::VerifyingKey,
        version: u32,
        secret: [u8; 32],
    ) -> AuthorizedEncryptedSecretForMember {
        let (ciphertext, nonce, ephemeral) = encrypt_secret_for_member(&secret, recipient_vk);
        let inner = EncryptedSecretForMemberV1 {
            member_id: (*recipient_vk).into(),
            secret_version: version,
            ciphertext,
            nonce,
            sender_ephemeral_public_key: ephemeral.to_bytes(),
            provider: owner_sk.verifying_key().into(),
        };
        AuthorizedEncryptedSecretForMember::new(inner, owner_sk)
    }

    #[test]
    fn collect_secrets_public_room_is_empty() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Public);
        let secrets =
            collect_secrets_for_room(&state, &owner.verifying_key(), &owner, &HashMap::new());
        assert!(secrets.is_empty(), "public room should yield no secrets");
    }

    /// A public room seals metadata as-is (plaintext bytes), unchanged from the
    /// pre-fix behaviour.
    #[test]
    fn seal_field_public_room_stays_public() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Public);
        let sealed = seal_field_for_room(&state, &HashMap::new(), b"Public Room").unwrap();
        assert!(sealed.is_public());
        assert_eq!(sealed.as_public_bytes(), Some(b"Public Room".as_ref()));
    }

    /// A private room seals metadata under the current-version secret, and the
    /// result round-trips back to the plaintext via `unseal_bytes_with_secrets`.
    /// This is the fix for the `member set-nickname` / `room config` plaintext
    /// leak — the sealed value is NOT the plaintext.
    #[test]
    fn seal_field_private_room_seals_and_roundtrips() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 0;
        let secret = generate_room_secret();
        let secrets = HashMap::from([(0u32, secret)]);

        let sealed = seal_field_for_room(&state, &secrets, b"Alice").expect("seals");
        assert!(sealed.is_private(), "private-room metadata must be sealed");
        assert_ne!(
            sealed.as_public_bytes(),
            Some(b"Alice".as_ref()),
            "sealed value must not expose the plaintext"
        );
        let plaintext = river_core::ecies::unseal_bytes_with_secrets(&sealed, &secrets).unwrap();
        assert_eq!(plaintext, b"Alice");
    }

    /// A private room with NO available secret errors rather than leaking a
    /// public value into private state — the core of the privacy fix.
    #[test]
    fn seal_field_private_room_without_secret_errors() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 3;
        let err = seal_field_for_room(&state, &HashMap::new(), b"Alice").unwrap_err();
        assert!(
            err.contains("v3") && err.contains("not available"),
            "error should name the missing version, got: {err}"
        );
    }

    /// Owner decrypts the OWNER-ADDRESSED contract blob even though the
    /// initial secret is RANDOM (`generate_room_secret()` in the UI), not
    /// derived from the owner seed. This pins the fix for the P1 codex
    /// finding on PR #303: earlier drafts called `derive_room_secret` for
    /// owners, which would have produced the wrong v0 for any UI-created
    /// private room a CLI owner later acted on.
    #[test]
    fn owner_recovers_random_v0_from_contract_blob_not_via_derivation() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        let actual_v0 = generate_room_secret();
        state.secrets.encrypted_secrets.push(owner_blob(
            &owner,
            &owner.verifying_key(),
            0,
            actual_v0,
        ));
        state.secrets.current_version = 0;

        let secrets =
            collect_secrets_for_room(&state, &owner.verifying_key(), &owner, &HashMap::new());
        assert_eq!(
            secrets.get(&0),
            Some(&actual_v0),
            "owner must recover the actual random v0 from its own contract blob"
        );
    }

    /// Non-owner branch (the load-bearing path when a non-owner CLI member
    /// invites someone else): the member's own blob in
    /// `encrypted_secrets` decrypts under their `self_sk`. Testing-reviewer
    /// finding #3 (`collect_secrets_for_room` non-owner branch untested).
    #[test]
    fn non_owner_decrypts_own_blob_from_state() {
        let owner = fresh_signing_key();
        let non_owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        let secret_v0 = generate_room_secret();
        state.secrets.encrypted_secrets.push(owner_blob(
            &owner,
            &non_owner.verifying_key(),
            0,
            secret_v0,
        ));
        // Also include the owner's own blob — the non-owner MUST ignore it
        // and only decrypt the one addressed to themselves.
        let owner_secret_v0 = generate_room_secret();
        state.secrets.encrypted_secrets.push(owner_blob(
            &owner,
            &owner.verifying_key(),
            0,
            owner_secret_v0,
        ));
        state.secrets.current_version = 0;

        let secrets =
            collect_secrets_for_room(&state, &owner.verifying_key(), &non_owner, &HashMap::new());
        assert_eq!(
            secrets.get(&0),
            Some(&secret_v0),
            "non-owner must recover only their own addressed blob's secret"
        );
        // Sanity: the non-owner did NOT recover the owner's blob.
        assert_ne!(
            secrets.get(&0),
            Some(&owner_secret_v0),
            "non-owner must NOT recover the secret from a blob addressed to the owner"
        );
    }

    /// Owner-signed contract blob takes precedence over a wrong
    /// invitation-carried secret at the same version. Testing-reviewer
    /// finding #2; matches UI's `repopulate_secrets_contract_blob_overwrites_stale_invitation_secret`.
    #[test]
    fn contract_blob_wins_over_stale_invitation_secret_at_same_version() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        let authoritative_v0 = generate_room_secret();
        state.secrets.encrypted_secrets.push(owner_blob(
            &owner,
            &owner.verifying_key(),
            0,
            authoritative_v0,
        ));
        state.secrets.current_version = 0;

        // Fold in a WRONG invitation secret at the same version — must be
        // shadowed by the owner-signed blob.
        let mut inv = HashMap::new();
        inv.insert(0u32, [0xDEu8; 32]);
        let secrets = collect_secrets_for_room(&state, &owner.verifying_key(), &owner, &inv);
        assert_eq!(
            secrets.get(&0),
            Some(&authoritative_v0),
            "owner-signed blob must win over a stale/wrong invitation secret \
             at the same version (otherwise a malicious or out-of-date inviter \
             can permanently shadow the authentic secret)"
        );
    }

    #[test]
    fn invitation_secrets_folded_in_for_unknown_versions() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Private);
        let mut inv_secrets = HashMap::new();
        inv_secrets.insert(7, [0xABu8; 32]);
        let secrets =
            collect_secrets_for_room(&state, &owner.verifying_key(), &owner, &inv_secrets);
        assert_eq!(secrets.get(&7), Some(&[0xABu8; 32]));
    }

    #[test]
    fn seal_invitee_nickname_public_room_returns_public_bytes() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Public);
        let sealed = seal_invitee_nickname(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            "alice",
        )
        .expect("public room always seals");
        assert!(sealed.is_public());
        assert_eq!(sealed.as_public_bytes(), Some(b"alice".as_ref()));
    }

    #[test]
    fn seal_invitee_nickname_private_room_uses_invitation_secret() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Private);
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]);
        let sealed = seal_invitee_nickname(&state, &owner.verifying_key(), &owner, &inv, "alice")
            .expect("invitation-carried secret seals the nickname");
        assert!(sealed.is_private());
        assert_eq!(sealed.secret_version(), Some(0));
        assert_eq!(sealed.declared_len(), b"alice".len());
    }

    #[test]
    fn seal_invitee_nickname_private_room_returns_none_when_no_secret() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Private);
        // Empty invitation_secrets AND no contract blob for self → defer.
        let sealed = seal_invitee_nickname(
            &state,
            &owner.verifying_key(),
            &fresh_signing_key(),
            &HashMap::new(),
            "alice",
        );
        assert!(
            sealed.is_none(),
            "private room with no secret must defer rather than leak plaintext"
        );
    }

    /// Invitation older than the room's current version: only the placeholder
    /// is sealed, under the newest version the invitee holds, never the chosen
    /// name. Deferring the record (the behaviour before freenet/river#43)
    /// would never publish the invitee's post-quantum key, and the owner seals
    /// no secret to a member without one. Members banned since that version
    /// still hold the older secret, so the chosen name must not be sealed
    /// under it; `build_member_info_heal` swaps it in once the current secret
    /// arrives.
    #[test]
    fn seal_invitee_nickname_seals_only_the_placeholder_when_invitation_lacks_current() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 1; // Room rotated to v1
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]); // Invitation carries v0 only
        let sealed = seal_invitee_nickname(
            &state,
            &owner.verifying_key(),
            &fresh_signing_key(),
            &inv,
            "alice",
        )
        .expect("seals the placeholder under the newest held version");
        match &sealed {
            SealedBytes::Private { secret_version, .. } => assert_eq!(*secret_version, 0),
            SealedBytes::Public { .. } => panic!("a private room's nickname must be sealed"),
        }
        let readers: HashMap<u32, [u8; 32]> = HashMap::from([(0, [0x42u8; 32])]);
        let opened = river_core::ecies::unseal_bytes_with_secrets(&sealed, &readers).unwrap();
        assert_eq!(opened, PLACEHOLDER_NICKNAME.as_bytes());
        assert_ne!(
            opened, b"alice",
            "the chosen name is never sealed under an old secret"
        );
        // Holding nothing at all still defers: no plaintext in a private room.
        assert!(seal_invitee_nickname(
            &state,
            &owner.verifying_key(),
            &fresh_signing_key(),
            &HashMap::new(),
            "alice",
        )
        .is_none());
    }

    // ------------------------------------------------------------------
    // build_member_info_heal — issue freenet/river#304
    // ------------------------------------------------------------------

    use river_core::room_state::member::{AuthorizedMember, Member};
    use river_core::room_state::member_info::AuthorizedMemberInfo as AuthInfo;
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};

    /// Push `member_sk` into `state.members` (invited directly by the owner) AND
    /// anchor them with a join-event message, so they survive
    /// `post_apply_cleanup` — mirroring the real accept flow, which always
    /// publishes a join event alongside the membership. This is the realistic
    /// "stranded member who has a join event but no member_info" the heal
    /// targets. Use [`add_member_no_anchor`] for the unanchored case.
    fn add_member(state: &mut ChatRoomStateV1, owner_sk: &SigningKey, member_sk: &SigningKey) {
        add_member_no_anchor(state, owner_sk, member_sk);
        let join = MessageV1 {
            room_owner: owner_sk.verifying_key().into(),
            author: MemberId::from(&member_sk.verifying_key()),
            content: RoomMessageBody::join_event(),
            time: std::time::SystemTime::now().into(),
        };
        state
            .recent_messages
            .messages
            .push(AuthorizedMessageV1::new(join, member_sk));
    }

    /// Push `member_sk` into `state.members` WITHOUT anchoring them — no
    /// message, no DM, no current-version secret blob. Such a member is pruned
    /// by `post_apply_cleanup`, so the heal must defer for them.
    fn add_member_no_anchor(
        state: &mut ChatRoomStateV1,
        owner_sk: &SigningKey,
        member_sk: &SigningKey,
    ) {
        let member = Member {
            owner_member_id: owner_sk.verifying_key().into(),
            invited_by: owner_sk.verifying_key().into(),
            member_vk: member_sk.verifying_key(),
        };
        state
            .members
            .members
            .push(AuthorizedMember::new(member, owner_sk));
    }

    /// Push a self-signed `member_info` entry for `member_sk`.
    fn add_member_info(state: &mut ChatRoomStateV1, member_sk: &SigningKey, sealed: SealedBytes) {
        let info = MemberInfo {
            member_id: MemberId::from(&member_sk.verifying_key()),
            version: 0,
            preferred_nickname: sealed,
            deputies: Vec::new(),
            kem_public_key: river_core::pq_kem::published_kem_public_key(member_sk),
        };
        state
            .member_info
            .member_info
            .push(AuthInfo::new_with_member_key(info, member_sk));
    }

    /// Public room, self in `members` but absent from `member_info` → heal
    /// produces a self-signed public `member_info` carrying the stored
    /// nickname. (The core "missing → healed" case from the issue.)
    #[test]
    fn heal_public_room_missing_member_info_is_healed() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        add_member(&mut state, &owner, &member);

        let healed = build_member_info_heal(
            &state,
            &member,
            &owner.verifying_key(),
            &HashMap::new(),
            Some("Alice"),
        )
        .expect("public room with self in members but no member_info must heal");

        assert_eq!(
            healed.member_info.member_id,
            MemberId::from(&member.verifying_key())
        );
        assert!(
            healed.member_info.preferred_nickname.is_public(),
            "public-room heal publishes a public nickname"
        );
        assert_eq!(
            healed.member_info.preferred_nickname.to_string_lossy(),
            "Alice"
        );
        // The entry is self-signed by the member's own key, so the contract
        // accepts a non-owner member_info — verified end-to-end against the
        // contract's own `apply_delta` in
        // `heal_output_is_accepted_by_contract_apply_delta`.
    }

    /// Private room with a secret available → heal seals the nickname under the
    /// current version, never leaking plaintext.
    #[test]
    fn heal_private_room_with_secret_seals_nickname() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private); // current_version = 0
        add_member(&mut state, &owner, &member);
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]);

        let healed =
            build_member_info_heal(&state, &member, &owner.verifying_key(), &inv, Some("Alice"))
                .expect("private room with a current-version secret must heal");
        assert!(
            healed.member_info.preferred_nickname.is_private(),
            "private-room heal must seal the nickname, never publish plaintext"
        );
        assert_eq!(
            healed.member_info.preferred_nickname.secret_version(),
            Some(0)
        );
        assert_eq!(
            healed.member_info.preferred_nickname.declared_len(),
            "Alice".len()
        );
    }

    /// A record signed before freenet/river#43 (no post-quantum key) is
    /// re-published at the next version with the key, the sealed nickname
    /// copied as it is. The owner's too.
    #[test]
    fn heal_publishes_the_kem_key_on_a_record_without_one() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        add_member(&mut state, &owner, &member);
        for sk in [&member, &owner] {
            add_member_info(&mut state, sk, SealedBytes::public(b"Alice".to_vec()));
            let held = state.member_info.member_info.last_mut().unwrap();
            held.member_info.kem_public_key = None;
            *held = AuthInfo::new_with_member_key(held.member_info.clone(), sk);
        }
        for sk in [&member, &owner] {
            let healed = build_member_info_heal(
                &state,
                sk,
                &owner.verifying_key(),
                &HashMap::new(),
                Some("Alice"),
            )
            .expect("a keyless record is upgraded");
            assert_eq!(healed.member_info.version, 1);
            assert_eq!(
                healed.member_info.kem_public_key,
                river_core::pq_kem::published_kem_public_key(sk)
            );
            assert_eq!(
                healed.member_info.preferred_nickname,
                SealedBytes::public(b"Alice".to_vec())
            );
            healed
                .verify_signature_with_key(&sk.verifying_key())
                .expect("self-signed");
        }
    }

    /// Self already has a `member_info` entry → nothing to heal (returns
    /// `None`, leaving the existing entry untouched). (The "present → unchanged"
    /// case from the issue.)
    #[test]
    fn heal_returns_none_when_member_info_already_present() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        add_member(&mut state, &owner, &member);
        add_member_info(&mut state, &member, SealedBytes::public(b"Alice".to_vec()));

        assert!(
            build_member_info_heal(
                &state,
                &member,
                &owner.verifying_key(),
                &HashMap::new(),
                Some("Alice"),
            )
            .is_none(),
            "a member who already has a member_info entry is not stranded — no heal"
        );
    }

    /// Self not in `members` → nothing to heal here (the pruned-member case is
    /// handled by `ApiClient::build_rejoin_delta`, which re-adds to `members`).
    #[test]
    fn heal_returns_none_when_self_not_in_members() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Public); // member not added

        assert!(
            build_member_info_heal(
                &state,
                &member,
                &owner.verifying_key(),
                &HashMap::new(),
                Some("Alice"),
            )
            .is_none(),
            "a member not in the network members list has nothing to heal"
        );
    }

    /// The owner's first record never signs a stored name over the room's
    /// `max_nickname_size`: the shared placeholder goes out instead.
    #[test]
    fn heal_owner_first_record_never_signs_an_over_limit_name() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        state.configuration.configuration.max_nickname_size = 8;
        let healed = build_member_info_heal(
            &state,
            &owner,
            &owner.verifying_key(),
            &HashMap::new(),
            Some("a name far over eight bytes"),
        )
        .expect("the owner's first record");
        assert_eq!(
            healed.member_info.preferred_nickname.to_string_lossy(),
            PLACEHOLDER_NICKNAME
        );
    }

    /// An owner whose room holds NO record for it gets a first record
    /// carrying its published post-quantum key, because the owner seals no
    /// secret version until its record carries it. Once the room holds a
    /// record for the owner, nothing is done (its record is managed by its
    /// own edits).
    #[test]
    fn heal_gives_an_owner_with_no_record_a_first_keyed_record() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Public);
        assert!(
            state
                .member_info
                .canonical(MemberId::from(&owner.verifying_key()))
                .is_none(),
            "premise: the room holds no record for the owner"
        );
        let healed = build_member_info_heal(
            &state,
            &owner,
            &owner.verifying_key(),
            &HashMap::new(),
            Some("Owner"),
        )
        .expect("the owner's first record");
        assert_eq!(healed.member_info.version, 0);
        assert!(healed.member_info.kem_public_key.is_some());
        assert_eq!(
            healed.member_info.kem_public_key,
            river_core::pq_kem::published_kem_public_key(&owner)
        );
        assert_eq!(
            healed.member_info.preferred_nickname.to_string_lossy(),
            "Owner"
        );
        healed
            .verify_signature_with_key(&owner.verifying_key())
            .expect("self-signed");
        // No stored nickname: the shared placeholder.
        let bare = build_member_info_heal(
            &state,
            &owner,
            &owner.verifying_key(),
            &HashMap::new(),
            None,
        )
        .unwrap();
        assert_eq!(
            bare.member_info.preferred_nickname.to_string_lossy(),
            PLACEHOLDER_NICKNAME
        );

        // Once the room holds a keyed record for the owner: nothing to do.
        let mut after = state.clone();
        after.member_info.member_info.push(healed);
        assert!(build_member_info_heal(
            &after,
            &owner,
            &owner.verifying_key(),
            &HashMap::new(),
            Some("Owner"),
        )
        .is_none());
    }

    /// A private room whose owner holds only an OLDER secret publishes
    /// nothing (the owner's name is never sealed under a version members
    /// banned since can read); with the current secret held, the record is
    /// sealed under it.
    #[test]
    fn heal_owner_with_no_record_in_a_private_room_seals_only_under_the_current_version() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 1;
        let s0 = [0x42u8; 32];
        let s1 = [0x43u8; 32];
        let only_v0: HashMap<u32, [u8; 32]> = HashMap::from([(0, s0)]);
        assert!(
            build_member_info_heal(
                &state,
                &owner,
                &owner.verifying_key(),
                &only_v0,
                Some("Owner")
            )
            .is_none(),
            "an older secret is never used for the owner's name"
        );
        let with_current: HashMap<u32, [u8; 32]> = HashMap::from([(0, s0), (1, s1)]);
        let healed = build_member_info_heal(
            &state,
            &owner,
            &owner.verifying_key(),
            &with_current,
            Some("Owner"),
        )
        .expect("sealed under the current secret");
        assert_eq!(
            healed.member_info.preferred_nickname.secret_version(),
            Some(1)
        );
        assert_eq!(
            river_core::ecies::unseal_bytes_with_secrets(
                &healed.member_info.preferred_nickname,
                &with_current
            )
            .unwrap(),
            b"Owner"
        );
        assert!(healed.member_info.kem_public_key.is_some());
    }

    /// riverctl never signs a stored name over the room's `max_nickname_size`
    /// when replacing the placeholder.
    #[test]
    fn heal_does_not_reseal_an_over_limit_stored_nickname() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 1;
        add_member(&mut state, &owner, &member);
        let (s0, s1) = ([0x42u8; 32], [0x43u8; 32]);
        let old_inv: HashMap<u32, [u8; 32]> = HashMap::from([(0, s0)]);
        let sealed =
            seal_invitee_nickname(&state, &owner.verifying_key(), &member, &old_inv, "x").unwrap();
        add_member_info(&mut state, &member, sealed);
        let held: HashMap<u32, [u8; 32]> = HashMap::from([(0, s0), (1, s1)]);
        let limit = state.configuration.configuration.max_nickname_size;
        let fits = "a".repeat(limit);
        let over = "a".repeat(limit + 1);
        assert!(
            build_member_info_heal(&state, &member, &owner.verifying_key(), &held, Some(&fits))
                .is_some(),
            "control: a name at the limit replaces the placeholder"
        );
        assert!(
            build_member_info_heal(&state, &member, &owner.verifying_key(), &held, Some(&over))
                .is_none(),
            "an over-limit name is never signed"
        );
    }

    /// A non-member (pruned: not in `members`) whose room still holds its
    /// version-0 placeholder record gets nothing, even with the current
    /// secret held and a chosen name: the reseal must not run before the
    /// membership check, or it would publish a record for a pruned member.
    #[test]
    fn heal_does_not_reseal_for_a_non_member() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 1;
        let (s0, s1) = ([0x42u8; 32], [0x43u8; 32]);
        let old_inv: HashMap<u32, [u8; 32]> = HashMap::from([(0, s0)]);
        let sealed =
            seal_invitee_nickname(&state, &owner.verifying_key(), &member, &old_inv, "x").unwrap();
        add_member_info(&mut state, &member, sealed);
        assert!(
            !state
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == member.verifying_key()),
            "fixture: the member is not in `members`"
        );
        let held: HashMap<u32, [u8; 32]> = HashMap::from([(0, s0), (1, s1)]);
        assert!(
            build_member_info_heal(
                &state,
                &member,
                &owner.verifying_key(),
                &held,
                Some("Alice")
            )
            .is_none(),
            "a pruned member's placeholder record is not resealed"
        );
        // Control: the same record for a member in `members` IS resealed.
        add_member(&mut state, &owner, &member);
        assert!(
            build_member_info_heal(
                &state,
                &member,
                &owner.verifying_key(),
                &held,
                Some("Alice")
            )
            .is_some(),
            "control: a current member's placeholder is resealed"
        );
    }

    /// Private room with NO secret at the current version → defer (return
    /// `None`) rather than leak a plaintext nickname. The member stays "Unknown"
    /// until a later GET once the secret arrives.
    #[test]
    fn heal_private_room_without_secret_defers() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        add_member(&mut state, &owner, &member);

        assert!(
            build_member_info_heal(
                &state,
                &member,
                &owner.verifying_key(),
                &HashMap::new(), // no invitation secret, no contract blob
                Some("Alice"),
            )
            .is_none(),
            "private room with no secret must defer the heal, never leak plaintext"
        );
    }

    /// Private room rotated past the held version: the heal still publishes,
    /// sealed under the newest held version, so the record carrying the
    /// member's post-quantum key goes out (see
    /// `seal_invitee_nickname_seals_only_the_placeholder_when_invitation_lacks_current`).
    #[test]
    fn heal_private_room_seals_under_newest_held_version() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 1; // room rotated to v1
        add_member(&mut state, &owner, &member);
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]); // member only holds v0

        let healed =
            build_member_info_heal(&state, &member, &owner.verifying_key(), &inv, Some("Alice"))
                .expect("publishes with the newest held version");
        assert_eq!(
            healed.member_info.kem_public_key,
            river_core::pq_kem::published_kem_public_key(&member)
        );
        match &healed.member_info.preferred_nickname {
            SealedBytes::Private { secret_version, .. } => assert_eq!(*secret_version, 0),
            SealedBytes::Public { .. } => panic!("a private room's nickname must be sealed"),
        }
        // Members banned since v0 can read it: only the placeholder is sealed.
        let readers: HashMap<u32, [u8; 32]> = HashMap::from([(0, [0x42u8; 32])]);
        assert_eq!(
            river_core::ecies::unseal_bytes_with_secrets(
                &healed.member_info.preferred_nickname,
                &readers
            )
            .unwrap(),
            PLACEHOLDER_NICKNAME.as_bytes()
        );
    }

    /// A member who joined holding only v0 (so the record carries the
    /// placeholder) gets its chosen name sealed under v1 once v1 is held, and
    /// the heal then leaves the result alone. A record carrying a name other
    /// than the placeholder, sealed at an old version, is never touched.
    #[test]
    fn heal_replaces_the_placeholder_once_the_current_secret_is_held() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 1;
        add_member(&mut state, &owner, &member);
        let (s0, s1) = ([0x42u8; 32], [0x43u8; 32]);
        let old_inv: HashMap<u32, [u8; 32]> = HashMap::from([(0, s0)]);

        // Join with v0 only: the placeholder is sealed at v0.
        let sealed =
            seal_invitee_nickname(&state, &owner.verifying_key(), &member, &old_inv, "alice")
                .unwrap();
        let record = |nick: SealedBytes, version: u32| {
            AuthInfo::new_with_member_key(
                MemberInfo {
                    member_id: MemberId::from(&member.verifying_key()),
                    version,
                    preferred_nickname: nick,
                    deputies: Vec::new(),
                    kem_public_key: river_core::pq_kem::published_kem_public_key(&member),
                },
                &member,
            )
        };
        state.member_info.member_info.push(record(sealed, 0));

        // v1 not held yet: nothing to do.
        assert!(build_member_info_heal(
            &state,
            &member,
            &owner.verifying_key(),
            &old_inv,
            Some("alice")
        )
        .is_none());

        // v1 held (here via the invitation's copies).
        let new_inv: HashMap<u32, [u8; 32]> = HashMap::from([(0, s0), (1, s1)]);
        let healed = build_member_info_heal(
            &state,
            &member,
            &owner.verifying_key(),
            &new_inv,
            Some("alice"),
        )
        .expect("the chosen name replaces the placeholder");
        assert_eq!(healed.member_info.version, 1);
        assert_eq!(
            healed.member_info.preferred_nickname.secret_version(),
            Some(1)
        );
        assert_eq!(
            river_core::ecies::unseal_bytes_with_secrets(
                &healed.member_info.preferred_nickname,
                &new_inv
            )
            .unwrap(),
            b"alice"
        );

        // Applied: no loop.
        let mut after = state.clone();
        after.member_info.member_info.push(healed);
        assert!(build_member_info_heal(
            &after,
            &member,
            &owner.verifying_key(),
            &new_inv,
            Some("alice")
        )
        .is_none());

        // A non-placeholder name sealed at v0 is left alone.
        let mut other = state.clone();
        other.member_info.member_info.clear();
        other
            .member_info
            .member_info
            .push(record(seal_bytes(b"Bobby", &s0, 0), 0));
        assert!(build_member_info_heal(
            &other,
            &member,
            &owner.verifying_key(),
            &new_inv,
            Some("alice")
        )
        .is_none());
    }

    /// No persisted nickname → fall back to the generic public "Member"
    /// placeholder (public room), the same fallback build_rejoin_delta uses.
    #[test]
    fn heal_falls_back_to_member_placeholder_when_no_nickname() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        add_member(&mut state, &owner, &member);

        let healed = build_member_info_heal(
            &state,
            &member,
            &owner.verifying_key(),
            &HashMap::new(),
            None,
        )
        .expect("public room heals even with no stored nickname");
        assert_eq!(
            healed.member_info.preferred_nickname.to_string_lossy(),
            "Member"
        );
    }

    /// A stored nickname longer than the room's current `max_nickname_size`
    /// is replaced by "Member": riverctl does not sign a nickname over the
    /// room's limit (same clamp as `rejoin_preferred_nickname`).
    #[test]
    fn heal_clamps_over_long_nickname_to_member_placeholder() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        // max 8: "Member" (6) fits, the stored nickname (20) does not.
        let mut config = state.configuration.configuration.clone();
        config.max_nickname_size = 8;
        state.configuration =
            river_core::room_state::configuration::AuthorizedConfigurationV1::new(config, &owner);
        add_member(&mut state, &owner, &member);

        let healed = build_member_info_heal(
            &state,
            &member,
            &owner.verifying_key(),
            &HashMap::new(),
            Some("this_is_way_too_long"),
        )
        .expect("heals with the placeholder when the stored nickname is over-long");
        assert_eq!(
            healed.member_info.preferred_nickname.to_string_lossy(),
            "Member",
            "an over-long stored nickname must not block the heal — clamp to placeholder"
        );
    }

    /// A room whose `max_nickname_size` is below the 6-byte "Member"
    /// placeholder length → defer the heal entirely rather than mint a
    /// member_info the contract's `MemberInfoV1::apply_delta` would reject for
    /// exceeding the limit (which `heal_member_info` would otherwise persist
    /// locally before the rejected network UPDATE). Codex review on PR #358.
    #[test]
    fn heal_defers_when_placeholder_exceeds_max_nickname_size() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        // max 5: smaller than "Member" (6 bytes); a valid nonzero limit.
        let mut config = state.configuration.configuration.clone();
        config.max_nickname_size = 5;
        state.configuration =
            river_core::room_state::configuration::AuthorizedConfigurationV1::new(config, &owner);
        add_member(&mut state, &owner, &member);

        // No stored nickname → would fall back to "Member" (6 > 5) → defer.
        assert!(
            build_member_info_heal(
                &state,
                &member,
                &owner.verifying_key(),
                &HashMap::new(),
                None
            )
            .is_none(),
            "must defer when even the \"Member\" placeholder exceeds max_nickname_size"
        );
        // An over-long stored nickname → also falls back to "Member" → defer.
        assert!(
            build_member_info_heal(
                &state,
                &member,
                &owner.verifying_key(),
                &HashMap::new(),
                Some("way too long"),
            )
            .is_none(),
            "an over-long stored nickname with an over-limit placeholder also defers"
        );
        // A stored nickname that DOES fit the tiny limit still heals.
        let healed = build_member_info_heal(
            &state,
            &member,
            &owner.verifying_key(),
            &HashMap::new(),
            Some("Ann"),
        )
        .expect("a fitting stored nickname heals even under a tiny limit");
        assert_eq!(
            healed.member_info.preferred_nickname.to_string_lossy(),
            "Ann"
        );
    }

    /// End-to-end: the healed member_info must be accepted by the room
    /// contract's own `MemberInfoV1::apply_delta` — the sub-state that
    /// validates a member_info entry (signature + nickname-length + membership
    /// retention). A non-owner's member_info is only valid when self-signed by
    /// that member's own key (the contract calls `verify_signature_with_key`
    /// against `member.member_vk`), which is exactly what the heal produces.
    ///
    /// We exercise `MemberInfoV1::apply_delta` directly rather than the full
    /// `ChatRoomStateV1::apply_delta` because the latter runs
    /// `post_apply_cleanup`, which inactivity-prunes a member who has authored
    /// no message — and the heal deliberately sends ONLY member_info (no
    /// message). In the real flow the member is kept alive by their join event;
    /// here we validate the precise contract logic the heal output must
    /// satisfy. Requires no node.
    #[test]
    fn heal_output_is_accepted_by_member_info_apply_delta() {
        use freenet_scaffold::ComposableState;
        use river_core::room_state::ChatRoomParametersV1;

        let owner = fresh_signing_key();
        let owner_vk = owner.verifying_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        add_member(&mut state, &owner, &member);

        let healed =
            build_member_info_heal(&state, &member, &owner_vk, &HashMap::new(), Some("Alice"))
                .expect("self in members, no member_info → heal");

        let params = ChatRoomParametersV1 { owner: owner_vk };
        // Apply the heal's member_info delta against `state` (the parent that
        // carries `members` and `configuration`) onto a fresh MemberInfoV1.
        let mut member_info = state.member_info.clone();
        member_info
            .apply_delta(&state, &params, &Some(vec![healed]))
            .expect("the contract accepts the self-signed member_info heal");

        let member_id = MemberId::from(&member.verifying_key());
        let entry = member_info
            .member_info
            .iter()
            .find(|i| i.member_info.member_id == member_id)
            .expect("the healed member_info entry must be retained, not dropped");
        assert_eq!(
            entry.member_info.preferred_nickname.to_string_lossy(),
            "Alice"
        );
    }

    /// Regression for Codex review on PR #358 (rounds 3 & 5): an UNanchored
    /// stranded member must NOT be healed.
    ///
    /// A member in `members` with no `member_info`, who has authored no
    /// message and holds no current-version secret blob, is not anchored
    /// against `post_apply_cleanup`. Publishing a `member_info`-only UPDATE for
    /// them makes the contract run `post_apply_cleanup`, which PRUNES that very
    /// member from `members` and drops the new `member_info` — turning "in
    /// members but Unknown" into "removed" instead of healing. Healing is also
    /// futile (the next cleanup prunes them regardless). So the heal must defer
    /// for an unanchored member.
    #[test]
    fn heal_defers_for_unanchored_member() {
        use river_core::room_state::ChatRoomParametersV1;

        let owner = fresh_signing_key();
        let owner_vk = owner.verifying_key();
        let member = fresh_signing_key();

        // Public room, member in `members`, no member_info, NO anchoring
        // message/DM/secret → unanchored against post_apply_cleanup.
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        add_member_no_anchor(&mut state, &owner, &member);

        // Sanity: the member really is unanchored — post_apply_cleanup prunes
        // them. (This is the "trap" the deferral avoids triggering on-network.)
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let mut after_cleanup = state.clone();
        after_cleanup.post_apply_cleanup(&params).unwrap();
        assert!(
            !after_cleanup
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == member.verifying_key()),
            "test premise: an unanchored member is pruned by post_apply_cleanup"
        );

        // The heal MUST defer for this member rather than publish an UPDATE that
        // would prune them.
        assert!(
            build_member_info_heal(&state, &member, &owner_vk, &HashMap::new(), Some("Alice"))
                .is_none(),
            "heal must defer for an unanchored member — a heal UPDATE would prune, \
             not repair"
        );

        // And once the member is anchored (e.g. a join event, as the real accept
        // flow always sends), the heal fires.
        let mut anchored = state_with_privacy(&owner, PrivacyMode::Public);
        add_member(&mut anchored, &owner, &member); // adds the join-event anchor
        assert!(
            build_member_info_heal(
                &anchored,
                &member,
                &owner_vk,
                &HashMap::new(),
                Some("Alice")
            )
            .is_some(),
            "an anchored stranded member is healed"
        );
    }

    /// `member_sk`'s record as signed before freenet/river#43, without a
    /// post-quantum key: what the key upgrade applies to.
    fn add_keyless_member_info(state: &mut ChatRoomStateV1, member_sk: &SigningKey) {
        add_member_info(state, member_sk, SealedBytes::public(b"Alice".to_vec()));
        let held = state.member_info.member_info.last_mut().unwrap();
        held.member_info.kem_public_key = None;
        *held = AuthInfo::new_with_member_key(held.member_info.clone(), member_sk);
    }

    /// The room can keep a pruned member's record as ban evidence. Upgrading
    /// it would be a room update that helps nobody: the member is not there.
    #[test]
    fn heal_does_not_upgrade_the_kept_record_of_a_pruned_member() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Public);
        add_keyless_member_info(&mut state, &member);
        let heal = |state: &ChatRoomStateV1| {
            build_member_info_heal(
                state,
                &member,
                &owner.verifying_key(),
                &HashMap::new(),
                Some("Alice"),
            )
        };
        assert!(heal(&state).is_none(), "upgraded a non-member's record");
        // Control: back in the room, the same record is upgraded.
        add_member(&mut state, &owner, &member);
        assert!(heal(&state).is_some());
    }

    /// An update of any kind prunes a member nothing anchors, so neither the
    /// key upgrade nor the placeholder reseal may be published for one.
    #[test]
    fn heal_neither_upgrades_nor_reseals_for_an_unanchored_member() {
        let owner = fresh_signing_key();
        let member = fresh_signing_key();
        let owner_vk = owner.verifying_key();
        let (s0, s1) = ([0x42u8; 32], [0x43u8; 32]);
        let held: HashMap<u32, [u8; 32]> = HashMap::from([(0, s0), (1, s1)]);

        let mut keyless = state_with_privacy(&owner, PrivacyMode::Public);
        add_keyless_member_info(&mut keyless, &member);

        let mut placeholder = state_with_privacy(&owner, PrivacyMode::Private);
        placeholder.secrets.current_version = 1;
        let sealed = seal_invitee_nickname(
            &placeholder,
            &owner_vk,
            &member,
            &HashMap::from([(0, s0)]),
            "Alice",
        )
        .unwrap();
        add_member_info(&mut placeholder, &member, sealed);

        for (what, state) in [("key upgrade", keyless), ("reseal", placeholder)] {
            let heal = |state: &ChatRoomStateV1| {
                build_member_info_heal(state, &member, &owner_vk, &held, Some("Alice"))
            };
            let mut unanchored = state.clone();
            add_member_no_anchor(&mut unanchored, &owner, &member);
            assert!(heal(&unanchored).is_none(), "{what} would prune the member");
            // Control: with a message in the room the same record is repaired.
            let mut anchored = state;
            add_member(&mut anchored, &owner, &member);
            assert!(heal(&anchored).is_some(), "{what} for an anchored member");
        }
    }

    #[test]
    fn build_message_body_public_room_is_plaintext() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Public);
        let body = build_message_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            "hello".to_string(),
        )
        .expect("public room always builds a body");
        match body {
            RoomMessageBody::Public { data, .. } => {
                let decoded = TextContentV1::decode(&data).expect("valid text content");
                assert_eq!(decoded.text, "hello");
            }
            RoomMessageBody::Private { .. } => panic!("public room must not seal the body"),
        }
    }

    #[test]
    fn build_message_body_private_room_seals_and_roundtrips_via_invitation_secret() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Private); // current_version = 0
        let secret = [0x42u8; 32];
        let mut inv = HashMap::new();
        inv.insert(0u32, secret);

        let body = build_message_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &inv,
            "secret hi".to_string(),
        )
        .expect("invitation-carried secret seals the body");

        match body {
            RoomMessageBody::Private {
                ciphertext,
                nonce,
                secret_version,
                ..
            } => {
                assert_eq!(secret_version, 0, "must seal under the current version");
                let plaintext = decrypt_with_symmetric_key(&secret, &ciphertext, &nonce)
                    .expect("the sealed body decrypts under the room secret");
                let decoded = TextContentV1::decode(&plaintext).expect("valid text content");
                assert_eq!(decoded.text, "secret hi");
            }
            RoomMessageBody::Public { .. } => panic!("private room must seal the body"),
        }
    }

    #[test]
    fn build_message_body_private_room_seals_via_contract_blob() {
        // The member's secret lives only in an owner-signed contract blob
        // (the steady-state path, once the owner has provisioned the member).
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        let secret = [0x7eu8; 32];
        state
            .secrets
            .encrypted_secrets
            .push(owner_blob(&owner, &owner.verifying_key(), 0, secret));

        let body = build_message_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            "from blob".to_string(),
        )
        .expect("contract-blob secret seals the body");

        match body {
            RoomMessageBody::Private {
                ciphertext,
                nonce,
                secret_version,
                ..
            } => {
                assert_eq!(secret_version, 0);
                let plaintext = decrypt_with_symmetric_key(&secret, &ciphertext, &nonce)
                    .expect("decrypts under the blob-carried secret");
                assert_eq!(TextContentV1::decode(&plaintext).unwrap().text, "from blob");
            }
            RoomMessageBody::Public { .. } => panic!("private room must seal the body"),
        }
    }

    #[test]
    fn build_message_body_private_room_errors_without_secret() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Private);
        // A member with neither a contract blob nor an invitation secret for
        // the current version must error — never send a public body, which
        // the private room would not admit.
        let err = build_message_body(
            &state,
            &owner.verifying_key(),
            &fresh_signing_key(),
            &HashMap::new(),
            "nope".to_string(),
        )
        .expect_err("must refuse to send when no secret is available");
        assert!(
            err.contains("no secret available"),
            "error should explain the missing secret, got: {err}"
        );
    }

    #[test]
    fn build_message_body_private_room_errors_when_secret_lacks_current_version() {
        // Room rotated to v1 but the member only holds v0 — sealing under v0
        // would be unreadable by members at v1, so refuse (mirrors the
        // nickname-sealing guard).
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 1;
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]);
        let err = build_message_body(
            &state,
            &owner.verifying_key(),
            &fresh_signing_key(),
            &inv,
            "stale".to_string(),
        )
        .expect_err("must refuse to seal under a non-current version");
        assert!(
            err.contains("v1"),
            "error should name the current version: {err}"
        );
    }

    #[test]
    fn build_message_body_errors_when_body_exceeds_max_message_size() {
        // The contract silently DROPS an over-size message (a `retain` in
        // `MessagesV1::apply_delta`), so the helper must refuse loudly rather
        // than let a send report success while delivering nothing.
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        // Tiny limit so a normal-length message overflows once sealed.
        let mut config = state.configuration.configuration.clone();
        config.max_message_size = 4;
        state.configuration = AuthorizedConfigurationV1::new(config, &owner);
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]);

        let err = build_message_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &inv,
            "this is definitely longer than four bytes".to_string(),
        )
        .expect_err("over-size body must be rejected, not silently dropped");
        assert!(
            err.contains("too large") && err.contains("max_message_size"),
            "error should explain the size limit, got: {err}"
        );
    }

    /// End-to-end contract acceptance: a body produced by `build_message_body`
    /// must be accepted by the room contract's own `apply_delta` — the same
    /// validation `send_message` runs locally before transmitting. This closes
    /// the gap the unit tests above leave open (they only check the sealing
    /// math against a state whose `secrets.versions` is empty, which the
    /// contract would reject). Requires no node.
    #[test]
    fn build_message_body_output_is_accepted_by_contract_apply_delta() {
        use freenet_scaffold::ComposableState;
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1};
        use river_core::room_state::privacy::RoomCipherSpec;
        use river_core::room_state::secret::{
            AuthorizedSecretVersionRecord, RoomSecretsV1, SecretVersionRecordV1,
        };
        use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1Delta};

        let owner = fresh_signing_key();
        let owner_vk = owner.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);

        // Provision a genuine v0 secret: an owner-signed version record (so the
        // contract's `secret_version ∈ versions` check passes) plus the
        // owner's own owner-signed `encrypted_secrets` blob.
        let secret = [0x33u8; 32];
        state.secrets = RoomSecretsV1 {
            current_version: 0,
            versions: vec![AuthorizedSecretVersionRecord::new(
                SecretVersionRecordV1 {
                    version: 0,
                    cipher_spec: RoomCipherSpec::Aes256Gcm,
                    created_at: std::time::SystemTime::now().into(),
                },
                &owner,
            )],
            encrypted_secrets: vec![owner_blob(&owner, &owner_vk, 0, secret)],
            encrypted_secrets_v2: Default::default(),
            member_key_wraps: Default::default(),
        };

        let content = build_message_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            "ci ping".to_string(),
        )
        .expect("seals under v0");

        // The owner is always an accepted author, so no member entry is needed.
        let message = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            content,
            time: std::time::SystemTime::now().into(),
        };
        let auth = AuthorizedMessageV1::new(message, &owner);
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth]),
            ..Default::default()
        };
        let params = ChatRoomParametersV1 { owner: owner_vk };

        let mut applied = state.clone();
        applied
            .apply_delta(&state, &params, &Some(delta))
            .expect("the contract accepts the sealed private message");
        assert_eq!(
            applied.recent_messages.messages.len(),
            1,
            "the sealed message must be retained, not silently dropped"
        );
        assert!(
            applied.recent_messages.messages[0]
                .message
                .content
                .is_private(),
            "the accepted body must be the sealed (private) form"
        );
    }

    // ------------------------------------------------------------------
    // build_action_body — edit / delete / reaction / remove_reaction (#351)
    // ------------------------------------------------------------------

    /// A fresh MessageId to target with an action/reply in tests.
    fn target_id() -> MessageId {
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1};
        let owner = fresh_signing_key();
        let msg = MessageV1 {
            room_owner: MemberId::from(&owner.verifying_key()),
            author: MemberId::from(&owner.verifying_key()),
            content: RoomMessageBody::public("target".to_string()),
            time: std::time::SystemTime::now().into(),
        };
        AuthorizedMessageV1::new(msg, &owner).id()
    }

    /// Public room → the action body is the plaintext form, byte-identical to
    /// the dedicated `RoomMessageBody::edit` constructor. Pins that routing
    /// `edit` through `build_action_body` does not change the public wire
    /// bytes (so existing public-room behaviour is unaffected).
    #[test]
    fn build_action_body_public_room_matches_dedicated_constructor() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Public);
        let tgt = target_id();

        let via_helper = build_action_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            ActionContentV1::edit(tgt.clone(), "new text".to_string()),
        )
        .expect("public room always builds a body");
        let direct = RoomMessageBody::edit(tgt, "new text".to_string());
        assert_eq!(
            via_helper, direct,
            "public action body must be byte-identical to the dedicated constructor"
        );
        assert!(via_helper.is_public(), "public room must not seal the body");
    }

    /// Private room → each of the four action kinds seals under the current
    /// version and round-trips back to the original `ActionContentV1`. This is
    /// the core #351 guarantee: action content is never emitted in the clear
    /// in a private room.
    #[test]
    fn build_action_body_private_room_seals_and_roundtrips_all_action_kinds() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Private); // current_version = 0
        let secret = [0x42u8; 32];
        let mut inv = HashMap::new();
        inv.insert(0u32, secret);
        let tgt = target_id();

        let cases = vec![
            ActionContentV1::edit(tgt.clone(), "edited".to_string()),
            ActionContentV1::delete(tgt.clone()),
            ActionContentV1::reaction(tgt.clone(), "👍".to_string()),
            ActionContentV1::remove_reaction(tgt.clone(), "👍".to_string()),
        ];

        for action in cases {
            let expected = action.clone();
            let body = build_action_body(&state, &owner.verifying_key(), &owner, &inv, action)
                .expect("invitation-carried secret seals the action body");
            match body {
                RoomMessageBody::Private {
                    content_type,
                    ciphertext,
                    nonce,
                    secret_version,
                    ..
                } => {
                    use river_core::room_state::content::CONTENT_TYPE_ACTION;
                    assert_eq!(
                        content_type, CONTENT_TYPE_ACTION,
                        "sealed action keeps its content_type"
                    );
                    assert_eq!(secret_version, 0, "must seal under the current version");
                    let plaintext = decrypt_with_symmetric_key(&secret, &ciphertext, &nonce)
                        .expect("the sealed action decrypts under the room secret");
                    let decoded =
                        ActionContentV1::decode(&plaintext).expect("valid action content");
                    assert_eq!(
                        decoded, expected,
                        "decrypted action must equal the original (kind {})",
                        expected.action_type
                    );
                }
                RoomMessageBody::Public { .. } => {
                    panic!("private room must seal the action body")
                }
            }
        }
    }

    /// Private room, secret only in the owner-signed contract blob → still
    /// seals (the steady-state path once the owner has provisioned the member).
    #[test]
    fn build_action_body_private_room_seals_via_contract_blob() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        let secret = [0x7eu8; 32];
        state
            .secrets
            .encrypted_secrets
            .push(owner_blob(&owner, &owner.verifying_key(), 0, secret));
        let tgt = target_id();

        let body = build_action_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            ActionContentV1::reaction(tgt, "🎉".to_string()),
        )
        .expect("contract-blob secret seals the action body");

        match body {
            RoomMessageBody::Private {
                ciphertext,
                nonce,
                secret_version,
                ..
            } => {
                assert_eq!(secret_version, 0);
                let plaintext = decrypt_with_symmetric_key(&secret, &ciphertext, &nonce)
                    .expect("decrypts under the blob-carried secret");
                let decoded = ActionContentV1::decode(&plaintext).unwrap();
                assert_eq!(decoded.reaction_payload().unwrap().emoji, "🎉");
            }
            RoomMessageBody::Public { .. } => panic!("private room must seal the body"),
        }
    }

    /// Private room, no secret anywhere → error, never a public body (which
    /// the private room would not admit).
    #[test]
    fn build_action_body_private_room_errors_without_secret() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Private);
        let tgt = target_id();
        let err = build_action_body(
            &state,
            &owner.verifying_key(),
            &fresh_signing_key(),
            &HashMap::new(),
            ActionContentV1::delete(tgt),
        )
        .expect_err("must refuse to send an action when no secret is available");
        assert!(
            err.contains("no secret available"),
            "error should explain the missing secret, got: {err}"
        );
    }

    /// Private room rotated past the held version → error (won't seal under a
    /// non-current version other members can't read).
    #[test]
    fn build_action_body_private_room_errors_when_secret_lacks_current_version() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 1;
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]);
        let tgt = target_id();
        let err = build_action_body(
            &state,
            &owner.verifying_key(),
            &fresh_signing_key(),
            &inv,
            ActionContentV1::edit(tgt, "stale".to_string()),
        )
        .expect_err("must refuse to seal under a non-current version");
        assert!(
            err.contains("v1"),
            "error should name the current version: {err}"
        );
    }

    /// Over-`max_message_size` sealed action body → error, not silent drop.
    #[test]
    fn build_action_body_errors_when_body_exceeds_max_message_size() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        let mut config = state.configuration.configuration.clone();
        config.max_message_size = 4;
        state.configuration = AuthorizedConfigurationV1::new(config, &owner);
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]);
        let tgt = target_id();

        let err = build_action_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &inv,
            ActionContentV1::edit(tgt, "this is definitely longer than four bytes".to_string()),
        )
        .expect_err("over-size action body must be rejected, not silently dropped");
        assert!(
            err.contains("too large") && err.contains("max_message_size"),
            "error should explain the size limit, got: {err}"
        );
    }

    // ------------------------------------------------------------------
    // build_reply_body (#351)
    // ------------------------------------------------------------------

    /// Public room → the reply body is byte-identical to the dedicated
    /// `RoomMessageBody::reply` constructor.
    #[test]
    fn build_reply_body_public_room_matches_dedicated_constructor() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Public);
        let tgt = target_id();

        let via_helper = build_reply_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            "my reply".to_string(),
            tgt.clone(),
            "Alice".to_string(),
            "original".to_string(),
        )
        .expect("public room always builds a body");
        let direct = RoomMessageBody::reply(
            "my reply".to_string(),
            tgt,
            "Alice".to_string(),
            "original".to_string(),
        );
        assert_eq!(
            via_helper, direct,
            "public reply body must be byte-identical to the dedicated constructor"
        );
    }

    /// Private room → the reply seals under the current version (content_type
    /// = CONTENT_TYPE_REPLY) and round-trips back, INCLUDING the target author
    /// name and content preview, which must not leak in the clear.
    #[test]
    fn build_reply_body_private_room_seals_and_roundtrips() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Private);
        let secret = [0x42u8; 32];
        let mut inv = HashMap::new();
        inv.insert(0u32, secret);
        let tgt = target_id();

        let body = build_reply_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &inv,
            "secret reply".to_string(),
            tgt.clone(),
            "Sensitive Name".to_string(),
            "sensitive preview".to_string(),
        )
        .expect("invitation-carried secret seals the reply body");

        match body {
            RoomMessageBody::Private {
                content_type,
                ciphertext,
                nonce,
                secret_version,
                ..
            } => {
                assert_eq!(
                    content_type, CONTENT_TYPE_REPLY,
                    "sealed reply must carry CONTENT_TYPE_REPLY"
                );
                assert_eq!(secret_version, 0, "must seal under the current version");
                let plaintext = decrypt_with_symmetric_key(&secret, &ciphertext, &nonce)
                    .expect("the sealed reply decrypts under the room secret");
                let decoded = ReplyContentV1::decode(&plaintext).expect("valid reply content");
                assert_eq!(decoded.text, "secret reply");
                assert_eq!(decoded.target_message_id, tgt);
                assert_eq!(
                    decoded.target_author_name, "Sensitive Name",
                    "the target author name must be sealed, not leaked"
                );
                assert_eq!(
                    decoded.target_content_preview, "sensitive preview",
                    "the target content preview must be sealed, not leaked"
                );
            }
            RoomMessageBody::Public { .. } => panic!("private room must seal the reply body"),
        }
    }

    /// Private room, no secret → error (never a public reply body).
    #[test]
    fn build_reply_body_private_room_errors_without_secret() {
        let owner = fresh_signing_key();
        let state = state_with_privacy(&owner, PrivacyMode::Private);
        let tgt = target_id();
        let err = build_reply_body(
            &state,
            &owner.verifying_key(),
            &fresh_signing_key(),
            &HashMap::new(),
            "nope".to_string(),
            tgt,
            "Alice".to_string(),
            "original".to_string(),
        )
        .expect_err("must refuse to send a reply when no secret is available");
        assert!(
            err.contains("no secret available"),
            "error should explain the missing secret, got: {err}"
        );
    }

    /// Private room rotated past the held version → reply errors.
    #[test]
    fn build_reply_body_private_room_errors_when_secret_lacks_current_version() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        state.secrets.current_version = 1;
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]);
        let tgt = target_id();
        let err = build_reply_body(
            &state,
            &owner.verifying_key(),
            &fresh_signing_key(),
            &inv,
            "stale".to_string(),
            tgt,
            "Alice".to_string(),
            "original".to_string(),
        )
        .expect_err("must refuse to seal a reply under a non-current version");
        assert!(
            err.contains("v1"),
            "error should name the current version: {err}"
        );
    }

    /// Over-`max_message_size` sealed reply body → error, not silent drop.
    #[test]
    fn build_reply_body_errors_when_body_exceeds_max_message_size() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        let mut config = state.configuration.configuration.clone();
        config.max_message_size = 4;
        state.configuration = AuthorizedConfigurationV1::new(config, &owner);
        let mut inv = HashMap::new();
        inv.insert(0u32, [0x42u8; 32]);
        let tgt = target_id();

        let err = build_reply_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &inv,
            "this is definitely longer than four bytes".to_string(),
            tgt,
            "Alice".to_string(),
            "original".to_string(),
        )
        .expect_err("over-size reply body must be rejected, not silently dropped");
        assert!(
            err.contains("too large") && err.contains("max_message_size"),
            "error should explain the size limit, got: {err}"
        );
    }

    /// End-to-end contract acceptance: action and reply bodies produced by the
    /// new helpers must be accepted by the room contract's own `apply_delta`
    /// (the same validation the action/reply send paths run locally before
    /// transmitting). Closes the gap the sealing-math unit tests leave open —
    /// they seal against a state with an empty `secrets.versions`, which the
    /// contract would reject. Requires no node. Mirrors
    /// `build_message_body_output_is_accepted_by_contract_apply_delta`.
    #[test]
    fn build_action_and_reply_bodies_accepted_by_contract_apply_delta() {
        use freenet_scaffold::ComposableState;
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1};
        use river_core::room_state::privacy::RoomCipherSpec;
        use river_core::room_state::secret::{
            AuthorizedSecretVersionRecord, RoomSecretsV1, SecretVersionRecordV1,
        };
        use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1Delta};

        let owner = fresh_signing_key();
        let owner_vk = owner.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);

        // Provision a genuine v0 secret (owner-signed version record + owner's
        // own owner-signed encrypted_secrets blob).
        let secret = [0x33u8; 32];
        state.secrets = RoomSecretsV1 {
            current_version: 0,
            versions: vec![AuthorizedSecretVersionRecord::new(
                SecretVersionRecordV1 {
                    version: 0,
                    cipher_spec: RoomCipherSpec::Aes256Gcm,
                    created_at: std::time::SystemTime::now().into(),
                },
                &owner,
            )],
            encrypted_secrets: vec![owner_blob(&owner, &owner_vk, 0, secret)],
            encrypted_secrets_v2: Default::default(),
            member_key_wraps: Default::default(),
        };

        // First seal & apply a plain text message so it exists as a reply/edit
        // target inside the recent window.
        let text_body = build_message_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            "original".to_string(),
        )
        .expect("seals the text body under v0");
        let text_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            content: text_body,
            time: std::time::SystemTime::now().into(),
        };
        let text_auth = AuthorizedMessageV1::new(text_msg, &owner);
        let target_msg_id = text_auth.id();
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let mut applied = state.clone();
        applied
            .apply_delta(
                &state,
                &params,
                &Some(ChatRoomStateV1Delta {
                    recent_messages: Some(vec![text_auth]),
                    ..Default::default()
                }),
            )
            .expect("contract accepts the sealed text message");

        // Now seal an action (reaction) and a reply targeting that message and
        // confirm both are accepted and retained as private bodies.
        let action_body = build_action_body(
            &applied,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            ActionContentV1::reaction(target_msg_id.clone(), "👍".to_string()),
        )
        .expect("seals the action body under v0");
        let reply_body = build_reply_body(
            &applied,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            "a sealed reply".to_string(),
            target_msg_id,
            "owner".to_string(),
            "original".to_string(),
        )
        .expect("seals the reply body under v0");

        let action_auth = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: owner_id,
                content: action_body,
                time: std::time::SystemTime::now().into(),
            },
            &owner,
        );
        let reply_auth = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: owner_id,
                content: reply_body,
                time: std::time::SystemTime::now().into(),
            },
            &owner,
        );

        let before = applied.clone();
        applied
            .apply_delta(
                &before,
                &params,
                &Some(ChatRoomStateV1Delta {
                    recent_messages: Some(vec![action_auth, reply_auth]),
                    ..Default::default()
                }),
            )
            .expect("the contract accepts the sealed action and reply");

        // Both the action message and the reply message are retained in
        // recent_messages (the contract keeps action messages alongside
        // computing `actions_state` on top of them), each as a sealed private
        // body — never silently dropped, never downgraded to public.
        use river_core::room_state::content::CONTENT_TYPE_ACTION;
        let reply = applied
            .recent_messages
            .messages
            .iter()
            .find(|m| m.message.content.content_type() == CONTENT_TYPE_REPLY)
            .expect("the sealed reply must be retained, not silently dropped");
        assert!(
            reply.message.content.is_private(),
            "the accepted reply body must be the sealed (private) form"
        );
        let action = applied
            .recent_messages
            .messages
            .iter()
            .find(|m| m.message.content.content_type() == CONTENT_TYPE_ACTION)
            .expect("the sealed action must be retained, not silently dropped");
        assert!(
            action.message.content.is_private(),
            "the accepted action body must be the sealed (private) form"
        );
    }

    #[test]
    fn collect_invitation_secrets_is_sorted_by_version() {
        let mut secrets = HashMap::new();
        secrets.insert(5, [0x05u8; 32]);
        secrets.insert(0, [0x00u8; 32]);
        secrets.insert(2, [0x02u8; 32]);
        let vec = collect_invitation_secrets(&secrets);
        let versions: Vec<u32> = vec.iter().map(|(v, _)| *v).collect();
        assert_eq!(versions, vec![0, 2, 5]);
    }

    #[test]
    fn collect_invitation_secrets_empty_input_is_empty() {
        assert!(collect_invitation_secrets(&HashMap::new()).is_empty());
    }

    /// `merge_invitation_secrets` preserves pre-existing entries the new
    /// invitation doesn't carry — a re-accept of an older invitation must
    /// NOT silently drop newer versions the CLI already holds. Round-2
    /// skeptical-review finding H1 on PR #303.
    #[test]
    fn merge_invitation_secrets_preserves_existing_entries_new_does_not_carry() {
        let mut existing = HashMap::new();
        existing.insert(0, [0xAAu8; 32]);
        existing.insert(1, [0xBBu8; 32]); // v1 is in storage but NOT in the new invitation
        let incoming = vec![(0, [0xAAu8; 32])]; // re-accept of an older invite carrying only v0
        let merged = merge_invitation_secrets(existing, &incoming);
        assert_eq!(merged.get(&0), Some(&[0xAAu8; 32]));
        assert_eq!(
            merged.get(&1),
            Some(&[0xBBu8; 32]),
            "pre-existing v1 must NOT be dropped on re-accept of an older invitation"
        );
        assert_eq!(merged.len(), 2);
    }

    /// `merge_invitation_secrets` new-invitation entry WINS on collision —
    /// matches UI's `extend()` semantics where the right-hand-side entry
    /// overwrites. This is the right shape so a freshly-received owner-
    /// rotated invitation (carrying a newer secret) can replace any local
    /// stale entry at the same version.
    #[test]
    fn merge_invitation_secrets_new_wins_on_collision() {
        let mut existing = HashMap::new();
        existing.insert(0, [0x00u8; 32]); // stale local v0
        let incoming = vec![(0, [0xFFu8; 32])]; // newer invitation v0
        let merged = merge_invitation_secrets(existing, &incoming);
        assert_eq!(
            merged.get(&0),
            Some(&[0xFFu8; 32]),
            "new invitation entry must overwrite a stale local entry at the same version"
        );
    }

    /// Empty merge cases — both directions degenerate cleanly.
    #[test]
    fn merge_invitation_secrets_empty_cases() {
        let from_empty = merge_invitation_secrets(HashMap::new(), &[(0, [0x42u8; 32])]);
        assert_eq!(from_empty.get(&0), Some(&[0x42u8; 32]));

        let mut prior = HashMap::new();
        prior.insert(7, [0x07u8; 32]);
        let no_incoming = merge_invitation_secrets(prior.clone(), &[]);
        assert_eq!(no_incoming, prior);
    }

    /// Source-grep pin: `accept_invitation` MUST call
    /// `seal_invitee_nickname` so the deferred-member_info branch stays
    /// wired up. Without this, a refactor that drops the call and
    /// reverts to `SealedBytes::public(...)` would silently leak the
    /// nickname into a private room. Mirrors the UI's
    /// `seal_invitee_nickname_call_site_pinned` (UI side, in
    /// `ui/src/components/app/freenet_api/response_handler/get_response.rs`).
    /// Testing-reviewer finding #4.
    #[test]
    fn accept_invitation_calls_seal_invitee_nickname() {
        let api_src = include_str!("api.rs");
        assert!(
            api_src.contains("crate::private_room::seal_invitee_nickname("),
            "cli/src/api.rs must call `crate::private_room::seal_invitee_nickname` — \
             if you renamed the helper or refactored the accept path, update this pin \
             AND verify the deferred-member_info logic is still in place to avoid \
             leaking a plaintext nickname into a private room."
        );
        // Also pin the deferred-member_info shape: `member_info_delta` is a
        // local that `accept_invitation` builds from the `seal_invitee_nickname`
        // result. If a refactor turns it into an unconditional `Some(...)`
        // the pin should fail.
        assert!(
            api_src.contains("let member_info_delta = sealed_nickname.map("),
            "cli/src/api.rs must derive `member_info_delta` from the Option<SealedBytes> \
             returned by `seal_invitee_nickname`; do NOT make it unconditional."
        );
    }

    /// An owner-signed blob addressed to this member whose ciphertext does not
    /// decrypt (damaged or foreign) is skipped, not fatal (#874). Before the
    /// fix both callers went through `decrypt_secret_from_member_blob_raw`,
    /// which panics in `river_core::ecies::decrypt`, and riverctl's release
    /// build is `panic = "abort"`, so one bad blob in room state crashed every
    /// command that read the room's secrets.
    #[test]
    fn undecryptable_blob_is_skipped_not_fatal() {
        let owner = fresh_signing_key();
        let mut state = state_with_privacy(&owner, PrivacyMode::Private);
        let good_v0 = generate_room_secret();
        state.secrets.encrypted_secrets.push(owner_blob(
            &owner,
            &owner.verifying_key(),
            0,
            good_v0,
        ));
        // v1 is addressed to the owner but its ciphertext is damaged, so
        // AES-GCM authentication fails under the owner's key.
        let mut bad = owner_blob(&owner, &owner.verifying_key(), 1, generate_room_secret());
        bad.secret.ciphertext[0] ^= 0xff;
        state.secrets.encrypted_secrets.push(bad);
        state.secrets.current_version = 1;

        let secrets =
            collect_secrets_for_room(&state, &owner.verifying_key(), &owner, &HashMap::new());
        assert_eq!(
            secrets.get(&0),
            Some(&good_v0),
            "the good v0 blob still decrypts"
        );
        assert!(!secrets.contains_key(&1), "the damaged v1 blob is skipped");

        assert_eq!(
            current_secret_from_state(&state, &owner.verifying_key(), &owner),
            None,
            "a current-version blob that does not decrypt yields None"
        );
    }

    /// river-core's non-panicking decrypt (riverctl's reader since #880)
    /// decrypts exactly what its panicking
    /// `decrypt_secret_from_member_blob_raw` decrypts, for blobs made by the
    /// same `encrypt_secret_for_member` the UI and the delegate use.
    #[test]
    fn try_decrypt_matches_river_core_decrypt() {
        for _ in 0..16 {
            let member = fresh_signing_key();
            let secret = generate_room_secret();
            let (ciphertext, nonce, ephemeral) =
                encrypt_secret_for_member(&secret, &member.verifying_key());
            let ephemeral = ephemeral.to_bytes();
            let ours = river_core::ecies::try_decrypt_secret_from_member_blob_raw(
                &ciphertext,
                &nonce,
                &ephemeral,
                &member,
            );
            let core = river_core::ecies::decrypt_secret_from_member_blob_raw(
                &ciphertext,
                &nonce,
                &ephemeral,
                &member,
            );
            assert_eq!(ours, core);
            assert_eq!(ours, Ok(secret));
        }
        // A blob for another member is an error, not a panic.
        let member = fresh_signing_key();
        let (ciphertext, nonce, ephemeral) =
            encrypt_secret_for_member(&generate_room_secret(), &member.verifying_key());
        assert!(river_core::ecies::try_decrypt_secret_from_member_blob_raw(
            &ciphertext,
            &nonce,
            &ephemeral.to_bytes(),
            &fresh_signing_key()
        )
        .is_err());
    }

    /// State whose only current-version (v0) blob is addressed to `owner` but
    /// does not decrypt, so the caller has to fall back or refuse.
    fn state_with_damaged_current_blob(owner: &SigningKey) -> ChatRoomStateV1 {
        let mut state = state_with_privacy(owner, PrivacyMode::Private);
        let mut bad = owner_blob(owner, &owner.verifying_key(), 0, generate_room_secret());
        bad.secret.ciphertext[0] ^= 0xff;
        state.secrets.encrypted_secrets.push(bad);
        state.secrets.current_version = 0;
        state
    }

    /// `seal_invitee_nickname` falls back to the invitation secret when the
    /// current-version blob does not decrypt (#874: before, the decrypt
    /// panicked and the invitation secret was never reached).
    #[test]
    fn seal_invitee_nickname_falls_back_to_invitation_when_blob_is_damaged() {
        let owner = fresh_signing_key();
        let state = state_with_damaged_current_blob(&owner);
        let invitation_secret = generate_room_secret();
        let inv = HashMap::from([(0u32, invitation_secret)]);
        let sealed = seal_invitee_nickname(&state, &owner.verifying_key(), &owner, &inv, "alice")
            .expect("the invitation secret seals the nickname");
        let secrets = HashMap::from([(0u32, invitation_secret)]);
        assert_eq!(
            river_core::ecies::unseal_bytes_with_secrets(&sealed, &secrets).unwrap(),
            b"alice"
        );
        assert_eq!(
            seal_invitee_nickname(
                &state,
                &owner.verifying_key(),
                &owner,
                &HashMap::new(),
                "alice"
            ),
            None,
            "without an invitation secret there is nothing to seal under"
        );
    }

    /// Sending into a private room whose current-version blob does not
    /// decrypt returns the "no secret" error instead of aborting, and seals
    /// under the invitation secret when there is one (#874).
    #[test]
    fn build_message_body_with_damaged_blob_errors_or_uses_invitation() {
        let owner = fresh_signing_key();
        let state = state_with_damaged_current_blob(&owner);

        let err = build_message_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
            "hi".to_string(),
        )
        .expect_err("no usable secret, so the send is refused");
        assert!(err.contains("no secret available"), "got: {err}");

        let invitation_secret = generate_room_secret();
        let inv = HashMap::from([(0u32, invitation_secret)]);
        match build_message_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &inv,
            "hi".to_string(),
        )
        .expect("the invitation secret seals the body")
        {
            RoomMessageBody::Private {
                ciphertext, nonce, ..
            } => {
                let plaintext = decrypt_with_symmetric_key(&invitation_secret, &ciphertext, &nonce)
                    .expect("sealed under the invitation secret");
                assert_eq!(TextContentV1::decode(&plaintext).unwrap().text, "hi");
            }
            RoomMessageBody::Public { .. } => panic!("private room must seal the body"),
        }
    }

    /// A blob that decrypts but is not 32 bytes is an error, not a panic.
    /// `encrypt_secret_for_member` only makes 32-byte blobs, so this builds
    /// one by hand with the same construction.
    #[test]
    fn try_decrypt_rejects_wrong_length_plaintext() {
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Nonce};
        use sha2::{Digest, Sha256, Sha512};

        let member = fresh_signing_key();
        let h = Sha512::digest(member.to_bytes());
        let mut scalar = [0u8; 32];
        scalar.copy_from_slice(&h[..32]);
        let member_x = x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(scalar));
        let ephemeral_sk =
            x25519_dalek::StaticSecret::from(rand::Rng::gen::<[u8; 32]>(&mut rand::thread_rng()));
        let ephemeral_pk = x25519_dalek::PublicKey::from(&ephemeral_sk);
        let key = Sha256::digest(ephemeral_sk.diffie_hellman(&member_x).as_bytes());
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce = [7u8; 12];
        for len in [31usize, 33] {
            let ciphertext = cipher
                .encrypt(&Nonce::from(nonce), vec![0x5au8; len].as_slice())
                .unwrap();
            let err = river_core::ecies::try_decrypt_secret_from_member_blob_raw(
                &ciphertext,
                &nonce,
                &ephemeral_pk.to_bytes(),
                &member,
            )
            .expect_err("a non-32-byte secret is rejected");
            assert!(err.contains("invalid length"), "got: {err}");
        }
    }
}
