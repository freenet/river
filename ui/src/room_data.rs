#![allow(dead_code)]

#[cfg(test)]
use crate::util::ecies::encrypt_secret_for_member;
use crate::util::ecies::seal_bytes;
use crate::util::get_current_system_time;
use crate::{constants::ROOM_CONTRACT_WASM, util::to_cbor_vec};
use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_scaffold::ComposableState;
use freenet_stdlib::prelude::{ContractCode, ContractKey, Parameters};
use river_core::chat_delegate::RoomKey;
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::AuthorizedMember;
use river_core::room_state::member::MemberId;
use river_core::room_state::member_info::{
    AuthorizedMemberInfo, MemberInfo, MemberInfoV1, PLACEHOLDER_NICKNAME,
};
use river_core::room_state::message::MessageId;
use river_core::room_state::privacy::{
    PrivacyMode, RoomCipherSpec, RoomDisplayMetadata, SealedBytes,
};
#[cfg(test)]
use river_core::room_state::secret::{
    AuthorizedEncryptedSecretForMember, EncryptedSecretForMemberV1,
};
use river_core::room_state::secret::{AuthorizedSecretVersionRecord, SecretVersionRecordV1};
use river_core::room_state::ChatRoomParametersV1;
use river_core::ChatRoomStateV1;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, PartialEq)]
pub enum SendMessageError {
    UserNotMember,
    UserBanned,
    /// This device does not hold the local user's key for this room, so it
    /// cannot sign anything here. Distinct from `UserNotMember` on purpose:
    /// the user may well be a member, we just cannot prove it. Only reachable
    /// from a `RoomData` whose `self_sk` is absent (see the field docs).
    IdentityUnavailable,
}

/// Whether `state` holds `vk` as a member, or as an open (proof-of-work) one.
fn in_room(state: &ChatRoomStateV1, vk: &VerifyingKey) -> bool {
    let members = &state.members.members;
    let open = &state.provisional.entries;
    members.iter().any(|m| m.member.member_vk == *vk)
        || open.iter().any(|e| e.provisional.member_vk == *vk)
}

/// Rank of an identity the user chose DELIBERATELY (identity import,
/// invitation-accept) rather than one loaded from a delegate. Outranks every
/// delegate generation, so no load can overwrite an explicit choice
/// (freenet/river#414).
pub const SOURCE_RANK_AUTHORITATIVE: u32 = u32::MAX;

/// Which delegate generation supplied each room's identity, and each tombstone.
///
/// Runtime-only (never persisted): it describes where the in-memory view came
/// from THIS session. Both halves are needed because a legacy generation's
/// ABSENCES are older evidence exactly as its presences are (freenet/river#590).
#[derive(Default, Debug)]
pub struct MergeRanks {
    /// Rank of the source that supplied each present room's identity.
    pub identity: HashMap<RoomKey, u32>,
    /// Rank of the source that contributed each tombstone.
    pub tombstone: HashMap<RoomKey, u32>,
    /// Rooms this merge brought back OUT of `removed_rooms` because a strictly
    /// newer source held them.
    ///
    /// The ranked model stops at the session boundary: `MergeRanks` is never
    /// persisted and `RoomSlot::Tombstone` is a unit variant that cannot carry a
    /// rank. So the SAVE path is necessarily rank-blind, and its one
    /// tombstone-vs-present decision — `reconcile_room_present`'s
    /// `explicitly_rejoined` flag — would answer `AbortAdoptLeave` and write
    /// nothing, leaving the room alive in memory for exactly one session and
    /// tombstoned on the delegate for good.
    ///
    /// Drained by `hydrate_loaded_rooms` into `mark_room_rejoined`, which both
    /// sets that flag and clears the `ROOM_SLOT_STATE` cache entry so the
    /// content-hash skip cannot suppress the write.
    pub resurrected: std::collections::HashSet<RoomKey>,
    /// Identities a conflict did NOT settle on, by (room, verifying key): the
    /// only in-memory trace of a private key the user may still want, since the
    /// losing copy is dropped. Read by `archived_recovery`, which offers the
    /// ones worth offering.
    pub displaced: HashMap<(RoomKey, [u8; 32]), DisplacedIdentity>,
}

/// One identity a merge conflict did not settle on.
#[derive(Clone)]
pub struct DisplacedIdentity {
    /// Rank of the source that held it.
    pub rank: u32,
    /// Rank of the source whose identity was kept instead.
    pub kept_rank: u32,
    /// That source's copy of the room.
    pub room: Box<RoomData>,
}

/// The ranks only: `RoomData` holds private keys and must not reach a log.
impl std::fmt::Debug for DisplacedIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisplacedIdentity")
            .field("rank", &self.rank)
            .field("kept_rank", &self.kept_rank)
            .finish_non_exhaustive()
    }
}

impl MergeRanks {
    /// Will a `Present` observation at `incoming_rank` survive whatever tombstone
    /// is currently recorded for `vk`?
    ///
    /// This is the merge's own rule, exposed because `hydrate_loaded_rooms` has
    /// to decide which rooms a response contributed BEFORE the (deferred) merge
    /// runs. Re-deriving that predicate at the call site is how the read side
    /// drifts from the write side, so there is exactly one implementation.
    ///
    /// An unranked tombstone defaults to `SOURCE_RANK_AUTHORITATIVE`, i.e.
    /// maximally protected: the only way to be tombstoned without a rank is
    /// `leave_room` in THIS session, and nothing loaded may undo a leave the user
    /// just performed.
    pub fn presence_survives_tombstone(&self, vk: &RoomKey, incoming_rank: u32) -> bool {
        let tomb = self
            .tombstone
            .get(vk)
            .copied()
            .unwrap_or(SOURCE_RANK_AUTHORITATIVE);
        incoming_rank > tomb
    }

    /// Note the identity in `room`, held by a source of rank `rank`, which lost
    /// to one from a source of rank `kept_rank`. The newest copy of each stays.
    fn note_displaced(&mut self, room: &RoomData, rank: u32, kept_rank: u32) {
        let Some(identity) = room.self_sk.as_ref().map(|sk| sk.verifying_key()) else {
            return;
        };
        let key = (room.owner_vk.to_bytes(), identity.to_bytes());
        if self.displaced.get(&key).is_some_and(|d| d.rank > rank) {
            return;
        }
        self.displaced.insert(
            key,
            DisplacedIdentity {
                rank,
                kept_rank,
                room: Box::new(room.clone()),
            },
        );
    }
}

/// What a merge source is permitted to do to the live room set.
///
/// freenet/river#590: `merge_from_source` used to treat every source as a peer —
/// it unioned the incoming `removed_rooms` and then evicted the map against the
/// combined set. That is right for the current delegate and for an explicit
/// in-session action, and wrong for a LEGACY delegate generation, which is a
/// strictly OLDER snapshot: its tombstone for a room the user has since rejoined
/// would delete the live room, and the migration's re-save would then write that
/// tombstone over the current delegate's `Present` slot. A room's `self_sk`
/// cannot be re-derived from the network, so that loss is permanent.
///
/// The asymmetry is deliberate and one-directional: an older snapshot may ADD a
/// room the live set lacks, never remove or replace one it has. Worst case a
/// room the user left reappears, which they can leave again; the alternative is
/// unrecoverable.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MergeAuthority {
    /// The current delegate, or a deliberate in-session action. Fully
    /// authoritative: its tombstones remove rooms.
    Authoritative,
    /// A legacy delegate generation — a strictly older snapshot. Additive only.
    OlderSnapshot,
}

impl MergeAuthority {
    /// The rank an observation from this source carries.
    ///
    /// Note the two scales meet deliberately at the current delegate's number: an
    /// `Authoritative` source ranks `SOURCE_RANK_AUTHORITATIVE`, while
    /// `record_identity_source` stores the raw generation number, so a
    /// current-delegate room sits at `current_delegate_source_rank()` and a
    /// snapshot merged at that same rank TIES with it — and a tie does not evict.
    /// That is what makes the `rooms_data` blob safe to merge as an
    /// `OlderSnapshot` at the current delegate's rank. Do not "tidy" either scale
    /// without re-checking that tie.
    pub fn rank_for(self, source_rank: u32) -> u32 {
        match self {
            MergeAuthority::Authoritative => SOURCE_RANK_AUTHORITATIVE,
            MergeAuthority::OlderSnapshot => source_rank,
        }
    }
}

/// What to do with an incoming room copy whose `self_sk` differs from the copy
/// already in memory.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum IdentityChoice {
    /// Keep the identity already in memory.
    KeepLocal,
    /// The incoming copy comes from a strictly more authoritative source —
    /// adopt its identity (merging the local state into it, so no messages are
    /// lost).
    AdoptIncoming,
}

/// Decide an identity conflict by SOURCE AUTHORITY rather than arrival order
/// (freenet/river#527).
///
/// Ranks are delegate generations (see
/// `chat_delegate::source_rank_for_delegate_key`): higher is newer. A strictly
/// newer source wins; anything else keeps what is already in memory.
///
/// Equal ranks deliberately keep local. Two copies from the SAME source that
/// disagree can't be ordered, and that case is the freenet/river#414 race — a
/// delegate load issued before an identity overwrite still carrying the old
/// `self_sk` — where local is the newer one.
pub fn resolve_identity_conflict(local_rank: u32, incoming_rank: u32) -> IdentityChoice {
    if incoming_rank > local_rank {
        IdentityChoice::AdoptIncoming
    } else {
        IdentityChoice::KeepLocal
    }
}

/// Record which source supplied a room's in-memory identity, so a later copy
/// can be ranked against it.
///
/// Never DOWNGRADES: a room already in memory with no recorded rank was created
/// or imported in-session (authoritative, see [`SOURCE_RANK_AUTHORITATIVE`]),
/// and stamping it with a loading source's rank would make an explicit user
/// choice overwritable by the next delegate response.
pub fn record_identity_source(
    identity_ranks: &mut HashMap<RoomKey, u32>,
    vk: &VerifyingKey,
    source_rank: u32,
    was_vacant: bool,
) {
    let key = vk.to_bytes();
    match identity_ranks.get(&key).copied() {
        Some(existing) if source_rank > existing => {
            identity_ranks.insert(key, source_rank);
        }
        Some(_) => {}
        None if was_vacant => {
            identity_ranks.insert(key, source_rank);
        }
        None => {}
    }
}

/// Older room-contract keys a room still owes a re-key merge from
/// (freenet/river#769), persisted with the room.
///
/// When the bundled room-contract WASM changes, every room's key moves. The
/// device's snapshot is not the whole room: messages that reached the OLD key
/// after this device last saved exist only there. While `owed` is non-empty,
/// each page load reads those older keys and CRDT-merges them into the room.
///
/// Separate from `RoomData::previous_contract_key` on purpose: that field has
/// been set by every re-key since #292 and almost never cleared, so on existing
/// installs it names generations that may be long gone.
///
/// Old contract keys are NOT frozen after a re-key: members still on an older
/// client keep writing to them. Taking a key off `owed` stops THIS device
/// picking up later writes there; those messages are usually carried forward
/// by their authors when they upgrade (each runs this merge from its own
/// snapshot). Writers on an old riverctl, bots and members who left do not.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RekeyMerge {
    /// Keys a merge is still owed from. A key is added when the bundled WASM
    /// moves the room off it, and removed once it has answered with the room's
    /// state and that state has merged in. A list, not one key: a second
    /// re-key while a merge is owed adds the key synced under since, and each
    /// must answer for itself (what reached the newer key is not on the older).
    #[serde(default)]
    pub owed: Vec<ContractKey>,
    /// The `previous_contract_key` a merge was queued from, once (#771). A
    /// device that re-keyed on a build without this merge (6303d896,
    /// published without freenet/river#771) saved the room under the new key
    /// with nothing owed, so the move is never re-detected; it owes exactly
    /// one merge from the key it re-keyed off instead.
    #[serde(default)]
    pub previous_queued: Option<ContractKey>,
    /// When (ms since the Unix epoch) a key was last newly owed. Keys are given up only after both enough loads and
    /// enough time, so tabs, reloads and loads before the node has peers
    /// cannot give up a live key within minutes.
    #[serde(default)]
    pub first_owed_at: Option<u64>,
    /// Consecutive merge walks that ended with keys still owed. At
    /// `MAX_UNFINISHED_REKEY_LOADS`, and once `REKEY_GIVE_UP_AFTER` has passed
    /// since `first_owed_at`, the remaining keys are given up, so a key that
    /// is gone for good does not cost a GET on every load forever.
    #[serde(default)]
    pub unfinished_loads: u32,
}

impl RekeyMerge {
    /// Owe a merge from `key` (no-op if already owed). A newly owed key gets a
    /// fresh run of attempts and a fresh give-up clock, so it cannot inherit
    /// an older key's elapsed time and be given up within minutes.
    fn owe(&mut self, key: ContractKey, now_ms: u64) {
        if !self.owed.contains(&key) {
            self.owed.push(key);
            self.unfinished_loads = 0;
            self.first_owed_at = Some(now_ms);
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomData {
    pub owner_vk: VerifyingKey,
    pub room_state: ChatRoomStateV1,
    /// The local user's private signing key for this room.
    ///
    /// **Optional at the serde boundary on purpose — do NOT make this a
    /// required field again.** It is `Option` so that a blob written by a
    /// FUTURE River that no longer stores the private key here still decodes
    /// in THIS build. A required CBOR field fails the whole
    /// [`RoomSlot`] decode when absent, and a `RoomSlot` that fails to decode
    /// does not degrade — the room *vanishes* from the user's list. Shipping
    /// the tolerant reader well ahead of any writer change is what makes the
    /// eventual relocation of the key survivable (see the "reader tolerance"
    /// step in the key-storage staging plan).
    ///
    /// This build still ALWAYS writes `Some(..)`: the key has not moved, and
    /// it must not move until a mechanism exists for private keys to survive
    /// a delegate re-key. Secrets in the delegate's `signing_key:` namespace
    /// do NOT survive one today, and River re-keys roughly weekly, so
    /// relocating the key first would destroy every existing user's identity.
    ///
    /// Read it through [`RoomData::signing_key`] rather than matching on the
    /// field, and prefer [`RoomData::self_verifying_key`] wherever only the
    /// public half is needed.
    ///
    /// # Moving this field is a data-loss change (freenet/river#612)
    ///
    /// Nothing deliberately protects this key across a delegate WASM re-key. It
    /// survives only because it sits INSIDE this blob, which is stored under
    /// the generic, INDEXED delegate key `room:<b58 owner_vk>` — and the
    /// delegate's key index is exactly what the migration probe's `ListRequest`
    /// enumerates. Give the key its own bespoke secret the way
    /// `handle_store_signing_key` does (that writer never updates `key_index`,
    /// see `delegates/chat-delegate/src/handlers.rs`) and it drops out of the
    /// indexed set, stops being listed, and stops migrating.
    ///
    /// That refactor is a reasonable-looking hardening move — a raw private key
    /// does not belong in a multi-purpose blob — which is precisely why it is
    /// dangerous: it reads as pure improvement. The `signing_key:` secret gets
    /// away with the pattern only because it is REGENERABLE
    /// (`crate::signing::migrate_signing_key` re-derives it from this field
    /// after every migration). This key is not derivable from anything. It IS
    /// the room identity, and there is no equivalent fallback.
    ///
    /// River re-keys its delegate roughly weekly, so relocating this without a
    /// compensating migration mechanism in the SAME change destroys every
    /// user's identity in every room at the next routine release, silently —
    /// the migration reports success because the fields it knows about all
    /// migrated fine.
    ///
    /// Pinned by `self_sk_survives_a_legacy_delegate_migration` and its
    /// negative companion in
    /// `components::app::freenet_api::response_handler::tests`, which drive the
    /// real writer and the real migration reader. If you are relocating this
    /// field, read freenet/river#612 before "fixing" those tests.
    #[serde(default)]
    pub self_sk: Option<SigningKey>,
    /// The local user's verifying key (the public half of [`Self::self_sk`]).
    ///
    /// Persisted so that the many `MemberId` / owner-check / "is this me"
    /// sites can answer without reaching for the private key at all. Today it
    /// is pure redundancy — `self_sk` is present and authoritative, and
    /// [`RoomData::self_verifying_key`] derives from it in preference to this
    /// field, so a stale or mismatched value here can never override the real
    /// key. Once the private key moves out of this blob, this becomes the only
    /// way the UI knows who the local user is in this room.
    ///
    /// `None` for blobs written before this field existed.
    /// [`RoomData::backfill_self_vk`] populates it at the per-room SAVE
    /// chokepoint, so a blob gains the field the next time it is written.
    ///
    /// **It is not yet durable, and the relocation must not assume it is.**
    /// Two holes remain, deliberately, because closing them needs the writer
    /// change this PR is staged ahead of:
    ///
    /// * An OLDER River tab or build saving the same room re-serializes without
    ///   the field and silently strips it again.
    /// * The backfill runs only on the save path, never on decode, so a room
    ///   that is loaded and never re-saved keeps `None` in memory.
    ///
    /// So the future writer that drops `self_sk` MUST verify `self_vk` is
    /// already present in the STORED blob for a room before dropping the key
    /// for that room — per-room, checked, never assumed fleet-wide.
    #[serde(default)]
    pub self_vk: Option<VerifyingKey>,
    pub contract_key: ContractKey,
    /// The last message ID that was read by the user (for unread tracking).
    /// Messages after this ID from other users are considered unread when
    /// computing the title badge.
    ///
    /// Advanced when (a) the user opens this room, (b) a message arrives
    /// while the user is viewing this room with the tab visible, and
    /// (c) the tab transitions from visible to hidden — at which point every
    /// room is advanced to its latest message, so only messages arriving
    /// *after* the tab is hidden contribute to the badge.
    ///
    /// Persisted to delegate storage.
    #[serde(default)]
    pub last_read_message_id: Option<MessageId>,
    /// Messages dated ahead of this device's clock that the reader has had on
    /// screen. The marker above never rests on one (it would hide every
    /// arrival until that time came), so they are remembered one by one and
    /// left out of the unread count. Not persisted: after a reload such a
    /// message counts as unread again until the room is opened.
    #[serde(skip)]
    pub read_ahead: std::collections::BTreeSet<MessageId>,
    /// All decrypted room secrets by version (if room is private)
    /// Maps secret_version -> decrypted 32-byte secret
    #[serde(skip)]
    pub secrets: HashMap<u32, [u8; 32]>,
    /// The current (latest) secret version
    #[serde(skip)]
    pub current_secret_version: Option<u32>,
    /// When the secret was last rotated (for weekly rotation checks)
    #[serde(skip)]
    pub last_secret_rotation: Option<std::time::SystemTime>,
    /// Whether the signing key has been migrated to the delegate
    /// This is runtime state and not persisted - checked on each startup
    #[serde(skip)]
    pub key_migrated_to_delegate: bool,
    /// The user's own AuthorizedMember, stored so they can re-add themselves
    /// after being pruned for inactivity (no recent messages).
    #[serde(default)]
    pub self_authorized_member: Option<AuthorizedMember>,
    /// The invite chain members needed to validate self_authorized_member.
    /// Contains all members in the chain from self up to (but not including) the owner.
    #[serde(default)]
    pub invite_chain: Vec<AuthorizedMember>,
    /// The user's own AuthorizedMemberInfo, stored so their nickname survives
    /// being pruned for inactivity and re-added.
    #[serde(default)]
    pub self_member_info: Option<AuthorizedMemberInfo>,
    /// The plaintext nickname the local user has chosen for this room.
    ///
    /// Set when the invitation is accepted and kept in step with later
    /// nickname edits, so it always reflects the user's current choice.
    /// The member-info rebuild paths ([`RoomData::build_member_info_heal`]
    /// and [`RoomData::build_rejoin_delta`]) consult it to restore the
    /// user's *chosen* nickname rather than a generated default handle.
    ///
    /// It is needed because `self_member_info` cannot always be built at
    /// join time: a private room whose secret has not yet arrived can't
    /// seal the nickname, so the member_info is deferred to the self-heal
    /// — and by then the join-time `PendingRoomJoin` (the only other place
    /// the choice was recorded) has been discarded.
    ///
    /// Stored in plaintext even for a private room. That is not a new
    /// exposure: the persisted `RoomData` already carries `self_sk`, from
    /// which every room secret — and hence every sealed nickname — is
    /// derivable, so the room secret, not the nickname, is the thing that
    /// must be protected. The rebuild paths still seal it before it is
    /// published into a private room. `None` for the owner, for rooms
    /// joined before this field existed, and for imported rooms.
    #[serde(default)]
    pub self_nickname: Option<String>,
    /// The previous contract key before WASM update, used for migration fallback.
    /// When the bundled WASM changes, this stores the old contract key so
    /// any client can GET state from the old contract and PUT it to the new one.
    #[serde(default)]
    pub previous_contract_key: Option<ContractKey>,
    /// The room's re-key merge bookkeeping (freenet/river#769): which older
    /// room-contract keys it still owes a merge from. See [`RekeyMerge`].
    ///
    /// One known way this can be lost, narrow: a pre-#769 River tab saving the
    /// room silently drops the field (unknown fields are ignored). The next
    /// load re-detects a re-key only if that tab also wrote back an older
    /// `contract_key`; the one-time merge from `previous_contract_key` is
    /// queued again.
    #[serde(default)]
    pub rekey_merge: RekeyMerge,
    /// The DM purges this device signed, per recipient id, and the winning
    /// envelope version it last re-signed against: what
    /// [`Self::heal_own_purges`] re-publishes when a concurrent envelope
    /// from another device of the same member wins without them. Unioned
    /// wherever two copies of the room merge. A tab on a build without the
    /// field drops it on save (unknown fields are ignored), and the purges
    /// recorded before that save are no longer re-published.
    #[serde(default)]
    pub own_purges: river_core::own_purges::OwnPurges,
    /// Room secrets recovered from the invitation artifact, by version.
    ///
    /// Populated once, when an invitation to a private room is accepted,
    /// from the `room_secrets` the inviting member embedded in the
    /// `Invitation`. Persisted (rides inside the `rooms_data` delegate
    /// blob) so an invitee who has not yet received the owner delegate's
    /// `encrypted_secrets` back-fill can still rebuild the
    /// `#[serde(skip)]` `secrets` map after a page refresh.
    ///
    /// Plaintext, like `self_sk` and `self_nickname` already in this
    /// struct — not a new exposure class, since the persisted `RoomData`
    /// already carries `self_sk`. Folded into `secrets` by
    /// [`RoomData::repopulate_secrets_from_state`]. Empty for public
    /// rooms, for the room owner, and for rooms joined before this field
    /// existed.
    ///
    /// A `BTreeMap`, not a `HashMap`, so the persisted CBOR is CANONICAL.
    /// A `HashMap`'s iteration order follows its own random seed, so a
    /// hydrate-then-re-serialize would not reproduce the on-disk byte order
    /// and every same-content save would look like a change
    /// (freenet/river#629). Ordering is not load-bearing for correctness —
    /// `slot_after_write` does not rest on byte equality — but a canonical
    /// encoding is what lets the no-op detection actually fire.
    #[serde(default)]
    pub invitation_secrets: BTreeMap<u32, [u8; 32]>,
}

/// Compute the `SealedBytes` for an invitee's chosen nickname at join time.
///
/// For a private room, prefer the secret carried in the freshly-fetched
/// network `state` ([`current_secret_from_state`]); fall back to a secret
/// supplied out-of-band by the invitation artifact, so a brand-new invitee
/// can seal their nickname WITHOUT waiting for the owner delegate's
/// `encrypted_secrets` back-fill. Returns `None` for a private room when no
/// secret is available from either source — the caller then defers
/// `member_info` to the self-heal path rather than leaking a plaintext
/// nickname into a private room. A public room always returns `Some`
/// (plaintext seal).
pub(crate) fn seal_invitee_nickname(
    state: &ChatRoomStateV1,
    self_sk: &SigningKey,
    owner_vk: &VerifyingKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
    preferred_nickname: &str,
) -> Option<SealedBytes> {
    if state.configuration.configuration.privacy_mode != PrivacyMode::Private {
        return Some(SealedBytes::public(preferred_nickname.as_bytes().to_vec()));
    }
    // Fallback: the invitation-carried secret for the room's CURRENT
    // version.
    let current = current_secret_from_state(state, self_sk, owner_vk).or_else(|| {
        let version = state.secrets.current_version;
        invitation_secrets
            .get(&version)
            .map(|secret| (*secret, version))
    });
    if let Some((secret, version)) = current {
        return Some(seal_bytes(preferred_nickname.as_bytes(), &secret, version));
    }
    // Only an older secret is held. Seal the placeholder, never the chosen
    // name: members banned at the newer rotation still hold the older secret.
    // The member_info heal swaps the chosen name in once the current secret
    // arrives (`MemberInfoV1::placeholder_nickname_reseal`).
    let (secret, version) = newest_held_secret(state, self_sk, owner_vk, invitation_secrets)?;
    Some(seal_bytes(
        PLACEHOLDER_NICKNAME.as_bytes(),
        &secret,
        version,
    ))
}

/// The newest room secret `self_sk` can read, from the room's records or the
/// invitation's copies, with its version: what a member's own nickname is
/// sealed under when the CURRENT version has not reached it yet.
///
/// Deferring the record would strand the invitee for good: the record is
/// what publishes their post-quantum key, and the owner seals no secret to a
/// member without one (freenet/river#43). Members banned since that version
/// can read what it seals, so callers seal only a placeholder under it.
pub(crate) fn newest_held_secret(
    state: &ChatRoomStateV1,
    self_sk: &SigningKey,
    owner_vk: &VerifyingKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
) -> Option<([u8; 32], u32)> {
    river_core::pq_secrets::held_secrets(self_sk, owner_vk, &state.secrets, invitation_secrets)
        .into_iter()
        .max_by_key(|(version, _)| *version)
        .map(|(version, secret)| (secret, version))
}

/// Decrypt the room's current-version secret out of a raw network
/// `ChatRoomStateV1`, for the member who holds `self_sk`.
///
/// Mirrors the per-blob decrypt loop in
/// [`RoomData::repopulate_secrets_from_state`], but for the single
/// current version and reading straight from the supplied `state` —
/// callers (the invitation-accept PUT path, `build_member_info_heal`)
/// need the secret derived from the freshly-fetched NETWORK state, not
/// from a possibly-stale `RoomData`. Returns `None` for a public room
/// (no secret), when the blob for the current version has not been
/// issued for this member yet, or when decryption fails.
pub(crate) fn current_secret_from_state(
    state: &ChatRoomStateV1,
    self_sk: &SigningKey,
    owner_vk: &VerifyingKey,
) -> Option<([u8; 32], u32)> {
    let version = state.secrets.current_version;
    // The member's wrap and v2 blob, or (history) a v1 blob.
    let secret = *river_core::pq_secrets::secrets_for_member(self_sk, owner_vk, &state.secrets)
        .get(&version)?;
    Some((secret, version))
}

/// How the room's whole-state merge words its refusal of an incoming state
/// whose configuration does not outrank the receiver's and that holds more
/// than one delta may carry in the receiver's room (river-core's
/// `refuse_beyond_receiver_bounds`). Pinned by the convergence tests.
pub(crate) const LOWER_RANKED_REFUSAL: &str =
    "under a configuration that does not outrank this room's";

/// Merge `other` into `target` with the room's whole-state merge, and
/// converge when that merge refuses `other` (its configuration does not
/// outrank `target`'s and it holds more than one delta may carry in
/// `target`'s room): `other` first takes `target`'s side (a copy of `other`
/// merges `target`, adopting the outranking configuration and trimming),
/// then that is merged in, which is where the two peers of such an exchange
/// end. `target` is unchanged when the merge fails either way; the error is
/// the first merge's.
pub(crate) fn merge_converging(
    target: &mut ChatRoomStateV1,
    params: &ChatRoomParametersV1,
    other: &ChatRoomStateV1,
) -> Result<(), String> {
    let mut merged = target.clone();
    let first = match merged.merge_from(params, other) {
        Ok(()) => {
            *target = merged;
            return Ok(());
        }
        Err(e) => e,
    };
    // Only the lower-ranked refusal converges this way; any other failure
    // (a record no key verifies, ...) is the merge's answer.
    if !first.contains(LOWER_RANKED_REFUSAL) {
        return Err(first);
    }
    let mut other_side = other.clone();
    other_side
        .merge_from(params, target)
        .map_err(|_| first.clone())?;
    let mut merged = target.clone();
    merged.merge_from(params, &other_side).map_err(|_| first)?;
    *target = merged;
    Ok(())
}

/// What a room is called while it is shown. Pure, so it is unit-tested.
pub(crate) fn select_display_name(
    awaiting_state: bool,
    decrypted: Option<String>,
    raw: impl FnOnce() -> String,
) -> String {
    if awaiting_state {
        return "Loading room\u{2026}".to_string();
    }
    decrypted.unwrap_or_else(raw)
}

/// `info` (the user's own record) publishing `sk`'s post-quantum key: unchanged when it already
/// does, else the same record one version up with the key added and re-signed. Unchanged at
/// `u32::MAX`.
fn with_published_kem_key(info: &AuthorizedMemberInfo, sk: &SigningKey) -> AuthorizedMemberInfo {
    let wanted = river_core::pq_kem::published_kem_public_key(sk);
    if info.member_info.kem_public_key == wanted {
        return info.clone();
    }
    let Some(version) = info.member_info.version.checked_add(1) else {
        return info.clone();
    };
    AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            version,
            kem_public_key: wanted,
            ..info.member_info.clone()
        },
        sk,
    )
}

impl RoomData {
    /// Apply this member's purge `envelope` (signed on this device, purging
    /// `tokens`) to the room, and record the tokens as this device's own, so
    /// a concurrent envelope from another device of the member cannot drop
    /// them for good ([`Self::heal_own_purges`]).
    pub fn apply_own_purge(
        &mut self,
        envelope: river_core::room_state::direct_messages::AuthorizedRecipientPurges,
        tokens: Vec<river_core::room_state::direct_messages::PurgeToken>,
    ) -> Result<(), String> {
        let recipient = envelope.recipient_id;
        let delta = river_core::room_state::ChatRoomStateV1Delta {
            direct_messages: Some(
                river_core::room_state::direct_messages::DirectMessagesDelta {
                    new_messages: vec![],
                    advanced_purges: vec![envelope],
                },
            ),
            ..Default::default()
        };
        let parent = self.room_state.clone();
        self.room_state.apply_delta(
            &parent,
            &ChatRoomParametersV1 {
                owner: self.owner_vk,
            },
            &Some(delta),
        )?;
        // #310: preserve private edits/reactions across the optimistic
        // apply_delta. No-op on public rooms.
        self.rebuild_private_actions_state();
        self.own_purges.record(recipient, tokens);
        Ok(())
    }

    /// Re-sign a DM purge this device signed that the room's winning purge
    /// envelope for this member omits (a concurrent envelope from another
    /// device of the same member won), as `river_core::own_purges::OwnPurges::heal`
    /// decides, and apply it to the local state. True when the room needs a
    /// sync to publish it. Needs this room's signing key, as every
    /// self-signed record does; the envelope carries no room secret.
    pub fn heal_own_purges(&mut self) -> bool {
        let Some(signing_key) = self.signing_key().cloned() else {
            return false;
        };
        let owner = self.owner_vk;
        // A recipient that left the room has its record dropped first.
        self.own_purges.prune(&owner, &self.room_state);
        let envelope = match self.own_purges.heal(&signing_key, &owner, &self.room_state) {
            None => return false,
            Some(Err(e)) => {
                dioxus::logger::tracing::warn!("DM purge re-sign for {owner:?} not built: {e}");
                return false;
            }
            Some(Ok(envelope)) => envelope,
        };
        let delta = river_core::room_state::ChatRoomStateV1Delta {
            direct_messages: Some(
                river_core::room_state::direct_messages::DirectMessagesDelta {
                    new_messages: vec![],
                    advanced_purges: vec![envelope],
                },
            ),
            ..Default::default()
        };
        let parent = self.room_state.clone();
        if let Err(e) =
            self.room_state
                .apply_delta(&parent, &ChatRoomParametersV1 { owner }, &Some(delta))
        {
            dioxus::logger::tracing::warn!("DM purge re-sign for {owner:?} not applied: {e}");
            return false;
        }
        self.rebuild_private_actions_state();
        true
    }

    /// The local user's private signing key for this room, if this build still
    /// holds it locally.
    ///
    /// `None` means the blob was written by a River that keeps the key
    /// elsewhere. No shipped writer does that yet, so in practice this is
    /// always `Some` today — but every caller must still handle `None` without
    /// panicking, because the whole point of the tolerant reader is that a
    /// future writer CAN produce such a blob and this build must survive it.
    /// The graceful behaviour is "this identity cannot act": skip the signing
    /// or decryption, log, and leave the rest of the room readable.
    pub fn signing_key(&self) -> Option<&SigningKey> {
        self.self_sk.as_ref()
    }

    /// Whether this device holds the room owner's signing key.
    pub fn is_owned_here(&self) -> bool {
        self.signing_key()
            .is_some_and(|sk| sk.verifying_key() == self.owner_vk)
    }

    /// The local user's verifying key for this room, if known.
    ///
    /// Prefers deriving from the private key, which is authoritative whenever
    /// it is present, and falls back to the persisted [`Self::self_vk`]. That
    /// order matters: it makes a stale or tampered `self_vk` unable to change
    /// who the UI thinks it is while the real key is in hand.
    pub fn self_verifying_key(&self) -> Option<VerifyingKey> {
        match &self.self_sk {
            Some(sk) => Some(sk.verifying_key()),
            None => self.self_vk,
        }
    }

    /// The local user's [`MemberId`] in this room, if known.
    pub fn self_member_id(&self) -> Option<MemberId> {
        self.self_verifying_key().as_ref().map(MemberId::from)
    }

    /// True when the local user is this room's owner. `false` when the local
    /// identity is unknown — an unknown identity is not the owner, and every
    /// caller of this treats "not owner" as the safe, read-only answer.
    pub fn is_self_owner(&self) -> bool {
        self.self_verifying_key() == Some(self.owner_vk)
    }

    /// Derive [`Self::self_vk`] from the private key whenever the key is held.
    ///
    /// Called from the per-room SAVE chokepoint
    /// (`chat_delegate::reconcile_room_present`), so a blob written before the
    /// field existed gains it on its next save.
    ///
    /// **Repairs, rather than merely fills.** A `self_vk` that disagrees with a
    /// held `self_sk` is always wrong — the private key is the identity — so it
    /// is overwritten, not preserved. Leaving the disagreement in place would
    /// be harmless only for as long as `self_sk` is also stored, which is
    /// exactly the assumption this whole change exists to stop relying on: once
    /// the private key moves out of the blob, a stale `self_vk` silently BECOMES
    /// the user's identity in that room, and they would render as a non-member,
    /// see their own messages attributed to a stranger, and lose DM decryption.
    ///
    /// Reads are unaffected either way — [`Self::self_verifying_key`] prefers
    /// the private key — so this only ever changes what is PERSISTED.
    pub fn backfill_self_vk(&mut self) {
        if let Some(sk) = &self.self_sk {
            self.self_vk = Some(sk.verifying_key());
        }
    }

    /// Regenerate the contract_key from the owner_vk using the current WASM.
    /// This ensures the contract_key always matches the bundled WASM, which may
    /// have been updated since the room was first created/stored.
    /// Saves the old contract key to `previous_contract_key` if it changed,
    /// and records it as owing a re-key merge.
    pub fn regenerate_contract_key(&mut self) {
        let params = ChatRoomParametersV1 {
            owner: self.owner_vk,
        };
        let params_bytes = to_cbor_vec(&params);
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        let new_key =
            ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code);
        let now_ms = crate::util::get_current_system_time()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if new_key != self.contract_key {
            self.previous_contract_key = Some(self.contract_key);
            self.rekey_merge.owe(self.contract_key, now_ms);
        }
        // freenet/river#771: a room owes one merge from the key it last
        // re-keyed off, unless one was already queued. This catches devices
        // that re-keyed on a build without the merge, which saved the room
        // under the new key with nothing owed (and the key they re-keyed off
        // may be older than the newest legacy one, if they skipped releases).
        // Only a registry generation counts. A room that never lived under an
        // older key (`previous_contract_key` is `None`, e.g. one created after
        // the re-key) owes nothing.
        if let Some(previous) = self.previous_contract_key {
            if previous != new_key
                && self.rekey_merge.previous_queued != Some(previous)
                && crate::util::owner_vk_to_legacy_contract_keys(&self.owner_vk).contains(&previous)
            {
                self.rekey_merge.previous_queued = Some(previous);
                self.rekey_merge.owe(previous, now_ms);
            }
        }
        // Never owe a merge from the key the room now lives under (a rollback
        // to a WASM it was re-keyed away from).
        self.rekey_merge.owed.retain(|k| *k != new_key);
        self.contract_key = new_key;
    }

    /// Get the room key for delegate operations (owner's verifying key bytes)
    pub fn room_key(&self) -> RoomKey {
        self.owner_vk.to_bytes()
    }

    /// Check if the room state has been populated from the network.
    /// A room that was just imported (or created but not yet synced) will have
    /// a default configuration signed by a zero key, not the real owner.
    /// This is used to show a "Syncing..." indicator and disable message input
    /// until the real room state arrives from the network.
    ///
    /// Checks that the configuration signature verifies against the owner's key.
    /// The default AuthorizedConfigurationV1 is signed by SigningKey([0; 32]),
    /// which will fail verification against any real owner key. This works for
    /// both owner and non-owner imports.
    pub fn is_awaiting_initial_sync(&self) -> bool {
        self.room_state
            .configuration
            .verify_signature(&self.owner_vk)
            .is_err()
    }

    /// Check if the room is in private mode
    pub fn is_private(&self) -> bool {
        matches!(
            self.room_state.configuration.configuration.privacy_mode,
            river_core::room_state::privacy::PrivacyMode::Private
        )
    }

    /// The room name, or `None` while it can't be decrypted (or is empty).
    pub fn decrypted_name(&self) -> Option<String> {
        let name = &self.room_state.configuration.configuration.display.name;
        crate::util::ecies::unseal_bytes_with_secrets(name, &self.secrets)
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .filter(|name| !name.is_empty())
    }

    /// Whether this room still holds the stand-in state (a default
    /// configuration, whose owner id is not the owner's). A field comparison,
    /// not `is_awaiting_initial_sync`'s serialize-and-verify, because the name
    /// is read in render paths.
    pub fn has_placeholder_state(&self) -> bool {
        self.room_state.configuration.configuration.owner_member_id
            != river_core::room_state::member::MemberId::from(self.owner_vk)
    }

    /// The room name; "Loading room…" until the room's state has arrived (its
    /// stand-in state would otherwise show the `Default` name, "Default Room
    /// Name"); or the encrypted placeholder until its secret is available.
    pub fn display_name(&self) -> String {
        select_display_name(self.has_placeholder_state(), self.decrypted_name(), || {
            self.room_state
                .configuration
                .configuration
                .display
                .name
                .to_string_lossy()
        })
    }

    /// The room's name for text that leaves the screen or labels something
    /// other than the room itself (an invitation message, a direct-message
    /// title or card, the invite picker). Until the room's state has arrived
    /// `display_name` says "Loading room…", which belongs on a rail row but
    /// not in a message someone else will read: use the owner key's prefix.
    pub fn display_name_for_text(&self) -> String {
        if self.is_awaiting_initial_sync() {
            let prefix: String = bs58::encode(self.owner_vk.as_bytes())
                .into_string()
                .chars()
                .take(8)
                .collect();
            format!("Room {prefix}")
        } else {
            self.display_name()
        }
    }

    /// Get the current (latest) secret for encryption/decryption
    pub fn get_secret(&self) -> Option<(&[u8; 32], u32)> {
        self.current_secret_version
            .and_then(|v| self.secrets.get(&v).map(|s| (s, v)))
    }

    /// Get a secret for a specific version (for decrypting old content)
    pub fn get_secret_for_version(&self, version: u32) -> Option<&[u8; 32]> {
        self.secrets.get(&version)
    }

    /// Rebuild `recent_messages.actions_state` (edits, deletes, reactions)
    /// from this room's action messages, decrypting private action payloads
    /// with the in-memory secrets.
    ///
    /// `ComposableState::apply_delta` for `MessagesV1` ends every merge with
    /// the *non-decrypting* `rebuild_actions_state()`, which can only decode
    /// PUBLIC action messages. For a private room that call clears
    /// `actions_state` and re-derives it from public actions only — so every
    /// edit / delete / reaction carried by a PRIVATE action message is wiped
    /// until a later decrypt-aware rebuild restores it.
    ///
    /// The subscription paths (`apply_delta_inner`, `update_room_state_inner`)
    /// follow their `apply_delta`/`merge` with a decrypt-aware rebuild, and a
    /// whole state from a GET or a backward probe gets one in
    /// [`Self::adopt_network_state`]. The local
    /// optimistic send/edit/delete/react handlers in `conversation.rs` did
    /// not, which is why an edited private-room message briefly reverted to
    /// its original text whenever a new message (or any other local action)
    /// was sent — the optimistic `apply_delta` ran the public-only rebuild
    /// and dropped the edit until the network echo re-applied it
    /// (freenet/river#310).
    ///
    /// Call this after any local `apply_delta` that mutates a private room's
    /// `recent_messages`. No-op on public rooms (the public rebuild that
    /// `apply_delta` already ran is correct and complete).
    pub fn rebuild_private_actions_state(&mut self) {
        use crate::util::ecies::decrypt_with_symmetric_key;
        use river_core::room_state::message::RoomMessageBody;

        if !self.is_private() {
            return;
        }

        // Decrypt all private action messages using version-aware lookup.
        let decrypted_actions: HashMap<MessageId, Vec<u8>> = self
            .room_state
            .recent_messages
            .messages
            .iter()
            .filter(|msg| msg.message.content.is_action())
            .filter_map(|msg| {
                if let RoomMessageBody::Private {
                    ciphertext,
                    nonce,
                    secret_version,
                    ..
                } = &msg.message.content
                {
                    self.get_secret_for_version(*secret_version)
                        .and_then(|secret| {
                            decrypt_with_symmetric_key(secret, ciphertext, nonce)
                                .ok()
                                .map(|plaintext| (msg.id(), plaintext))
                        })
                } else {
                    None
                }
            })
            .collect();

        self.room_state
            .recent_messages
            .rebuild_actions_state_with_decrypted(&decrypted_actions);
    }

    /// Rebuild `recent_messages.actions_state` from this room's action
    /// messages, public room or private. `actions_state` is not serialized, so
    /// a state that came from the network or was normalized lacks the private
    /// actions, and a decoded one lacks every action, until this runs.
    pub fn rebuild_actions_state(&mut self) {
        if self.is_private() {
            self.rebuild_private_actions_state();
        } else {
            self.room_state.recent_messages.rebuild_actions_state();
        }
    }

    /// Replace `room_state` wholesale, keeping edits, deletions and reactions
    /// in effect ([`Self::rebuild_actions_state`]).
    pub fn replace_room_state(&mut self, state: ChatRoomStateV1) {
        self.room_state = state;
        self.rebuild_actions_state();
    }

    /// Take in a whole `state` fetched from the network (a GET, or what a
    /// backward probe recovered), and bring everything derived from the room
    /// state up to date with it. `Ok(true)` when a DM purge this device signed
    /// was re-signed and the room needs a sync to publish it. On `Err` the
    /// room is unchanged.
    ///
    /// An imported room that has not synced yet holds a placeholder whose
    /// configuration the owner did not sign. It has nothing worth keeping, so
    /// the state replaces it; any other room merges the state in.
    pub fn adopt_network_state(&mut self, state: ChatRoomStateV1) -> Result<bool, String> {
        let params = self.parameters();
        if self.is_awaiting_initial_sync() {
            self.room_state = state;
        } else {
            merge_converging(&mut self.room_state, &params, &state)?;
        }
        self.capture_self_membership_data(&params);
        // The state may be the first to carry a back-filled or rotated secret
        // for us (#251). `secrets` is a separate field that replacing the
        // state does not touch; entries it already holds are harmless.
        let _ = self.repopulate_secrets_from_state();
        // A DM purge this device signed that the network's winning envelope
        // omits.
        let purges_healed = self.heal_own_purges();
        // Last: it reads the secrets, and each step that applies a delta
        // leaves only the public actions in effect.
        self.rebuild_actions_state();
        Ok(purges_healed)
    }

    /// Get a reference to the current secret (convenience method)
    pub fn current_secret(&self) -> Option<&[u8; 32]> {
        self.current_secret_version
            .and_then(|v| self.secrets.get(&v))
    }

    /// Set/add a room secret for a specific version
    pub fn set_secret(&mut self, secret: [u8; 32], version: u32) {
        self.secrets.insert(version, secret);
        // Update current version if this is a newer version
        if self.current_secret_version.is_none_or(|v| version >= v) {
            self.current_secret_version = Some(version);
            self.last_secret_rotation = Some(get_current_system_time());
        }
    }

    /// Decrypt any `EncryptedSecretForMemberV1` blobs in the merged room
    /// state into the in-memory [`Self::secrets`] map for every version
    /// not already present, and align [`Self::current_secret_version`]
    /// with the contract's `current_version`.
    ///
    /// No-op on public rooms.
    ///
    /// Must be called on EVERY private-room state ingestion path —
    /// initial GET, full-state update, delta apply, delegate-load merge —
    /// because `secrets` is `#[serde(skip)]` (rebuilt from encrypted
    /// blobs each time) AND because the chat delegate's PR #245
    /// back-fill of `encrypted_secrets` for a newly-joined member is
    /// asynchronous from the initial subscribe. Before #251 only the
    /// initial-load paths ran this loop, so the post-subscribe update
    /// carrying the back-filled blob never repopulated the map and the
    /// new member rendered every message as
    /// `[Encrypted message - secret vN not available]` until they hard-
    /// refreshed.
    ///
    /// Also folds in [`Self::invitation_secrets`] — secrets carried in the
    /// invitation artifact — for any version the contract has not provided
    /// an owner-signed blob for. The owner-signed contract blob is
    /// authoritative and overwrites an invitation-carried value at the same
    /// version (and prunes it from `invitation_secrets`).
    ///
    /// Returns the number of new versions decrypted (for logging).
    pub fn repopulate_secrets_from_state(&mut self) -> usize {
        use dioxus::logger::tracing::warn;

        if !self.is_private() {
            return 0;
        }

        // (secret_version, ciphertext, nonce, sender_ephemeral_x25519_pk_bytes)
        let mut decrypted_count = 0usize;

        // ONLY the owner-signed `encrypted_secrets` blobs need the private key
        // — they are ECIES-sealed to this member. Everything after this block
        // (the `invitation_secrets` fold and the `current_secret_version`
        // alignment) works on plaintext already in hand and MUST still run
        // without a key.
        //
        // Scope this guard tightly. Bailing out of the whole function instead
        // would leave a private room joined by invitation showing
        // "[Encrypted message - secret vN not available]" for its messages,
        // name and description, even though the v0 secret is sitting
        // decrypted in `invitation_secrets`: `secrets` is `#[serde(skip)]` so
        // it is empty on every load, and without the alignment below
        // `current_secret_version` is never set, so `get_secret()` returns
        // `None`. That is the freenet/river#251 symptom, reintroduced.
        if let Some(self_sk) = self.signing_key().cloned() {
            // Collect the member's readable secrets first, releasing the
            // borrow on `room_state` before the `&mut self` calls below.
            //
            // We deliberately do NOT filter out versions already in `secrets`:
            // the owner-signed contract blob is authoritative and MUST be able
            // to overwrite an (unauthenticated) value a prior `invitation_secrets`
            // fold placed at the same version — otherwise a malicious or buggy
            // inviter who supplied a wrong secret would permanently shadow the
            // authentic blob for the rest of the session. Re-decrypting the
            // handful of own-member blobs on each ingestion is negligible.
            // Wraps and v2 blobs first, v1 blobs for versions without one
            // (history); a blob that does not open is skipped.
            let readable = river_core::pq_secrets::secrets_for_member(
                &self_sk,
                &self.owner_vk,
                &self.room_state.secrets,
            );
            for (version, secret) in readable {
                let is_new = !self.secrets.contains_key(&version);
                // `set_secret` inserts/overwrites — the owner-signed
                // contract secret is authoritative.
                self.set_secret(secret, version);
                // It supersedes any invitation-carried copy at this
                // version: drop it so a stale/garbage invitation secret
                // cannot resurface and is not re-persisted in
                // `rooms_data`.
                self.invitation_secrets.remove(&version);
                if is_new {
                    decrypted_count += 1;
                }
            }
        } else {
            warn!(
                "repopulate_secrets_from_state: no local signing key for this room; \
                 skipping the owner-signed blobs. Invitation-carried secrets are \
                 still folded in below."
            );
        }

        // Fold in any secrets recovered from the invitation artifact
        // (`Invitation::room_secrets`, copied into `invitation_secrets` at
        // accept time) for versions the contract has NOT yet provided an
        // owner-signed blob for. This lets an invitee read a private room
        // before the owner delegate's `encrypted_secrets` back-fill
        // arrives, and survive a refresh (`secrets` is `#[serde(skip)]`
        // while `invitation_secrets` is persisted). The contract loop above
        // runs first and removes from `invitation_secrets` every version it
        // covers, so the owner-signed value always wins. Cloned to release
        // the `&self` borrow before the `&mut self` `set_secret` calls.
        let invitation_secrets = self.invitation_secrets.clone();
        for (version, secret) in invitation_secrets {
            if !self.secrets.contains_key(&version) {
                self.set_secret(secret, version);
                decrypted_count += 1;
            }
        }

        // Align `current_secret_version` with the contract's notion of
        // current, preserving the existing get_response / load-rooms
        // behaviour. `set_secret` only ever advances the pointer; this
        // explicit assignment also covers the case where the blob for
        // `current_version` hasn't arrived yet (we'll fall back to
        // `None` in `get_secret()` until it does, which makes the send
        // path no-op rather than encrypt with a stale key).
        //
        // The assignment is unconditional and CAN move the pointer
        // backwards in the pathological case where local state holds a
        // newer decrypted version than the post-merge contract state.
        // This relies on the `RoomSecretsV1` invariant (its `apply_delta`)
        // that
        // `current_version == max(versions)` and is monotonically
        // non-decreasing under merge — so the merge that immediately
        // precedes this call cannot move `current_version` backwards.
        let current_version = self.room_state.secrets.current_version;
        self.current_secret_version = Some(current_version);

        decrypted_count
    }

    /// Check if the secret needs rotation (weekly rotation or never rotated)
    /// Only applies to private rooms owned by this user.
    ///
    /// As of #228 PR 2 v2 the weekly rotation trigger has been removed (it
    /// only fired while the UI was open, which defeated the point of a
    /// scheduled rotation). The remaining UI-side rotation triggers — owner
    /// banning a member, owner clicking Rotate manually — call
    /// [`RoomData::rotate_secret`] directly. The chat delegate also drives
    /// rotation asynchronously via ContractNotification when the UI isn't
    /// active. Both produce byte-identical secrets via
    /// [`river_core::key_derivation::derive_room_secret`], so concurrent
    /// rotations converge in the contract (`RoomSecretsV1::apply_delta` keeps
    /// one record per version and one blob per member and version, by
    /// signature digest).
    ///
    /// This helper is retained for any future caller that wants to ask
    /// "is this room overdue for rotation?", but no UI sync trigger calls
    /// it any more.
    pub fn needs_secret_rotation(&self) -> bool {
        // Only check for private rooms
        if !self.is_private() {
            return false;
        }

        // Only the owner can rotate. An unknown local identity is not the
        // owner, so it never needs to rotate.
        if !self.is_self_owner() {
            return false;
        }

        // Check if we have a last rotation time
        match self.last_secret_rotation {
            None => {
                // Never rotated, check if room has been around for a week
                // Get the creation time from the first secret version
                if let Some(first_version) = self.room_state.secrets.versions.first() {
                    let creation_time = first_version.record.created_at;
                    if let Ok(duration) =
                        get_current_system_time().duration_since(creation_time.into())
                    {
                        // Rotate if it's been more than 7 days since creation
                        return duration.as_secs() > 7 * 24 * 60 * 60;
                    }
                }
                false
            }
            Some(last_rotation) => {
                // Check if it's been more than 7 days since last rotation
                if let Ok(duration) = get_current_system_time().duration_since(last_rotation) {
                    duration.as_secs() > 7 * 24 * 60 * 60
                } else {
                    false
                }
            }
        }
    }

    /// The member ids currently ENFORCED as banned — the deputy-aware cascade
    /// the room contract actually applies
    /// ([`river_core::room_state::member::MembersV1::banned_member_ids`] /
    /// `ChatRoomStateV1::post_apply_cleanup`), NOT the raw `bans.0` list.
    ///
    /// A stored ban can be INERT: its banner may have no current authority — a
    /// revoked deputy, an unauthorized banner, or a garbage-signature
    /// ban — in which case it removes nobody. Consulting the raw ban list would
    /// keep such a target blocked in the UI and omit their secret on rotation,
    /// so the deputy design's retroactive un-ban would never take effect
    /// client-side (freenet/river#411 round 6). Every ban-status consumer
    /// (`can_send_message`, `can_participate`, `rotate_secret`) MUST use THIS
    /// set rather than iterating `bans.0` directly.
    fn enforced_banned_member_ids(&self) -> std::collections::HashSet<MemberId> {
        self.room_state.members.banned_member_ids(
            &self.room_state.ban_evidence,
            &self.room_state.bans,
            &self.room_state.member_info,
            &self.parameters(),
        )
    }

    /// Whether SELF is ENFORCED-banned. Unlike `enforced_banned_member_ids`
    /// (which reads the live members list and the ban evidence), this
    /// reconstructs self's invite
    /// ancestry from the stored `self_authorized_member` (and, when needed, the
    /// cached `invite_chain`) when self has ALREADY been removed from `members`
    /// (a prior ban+prune). Without it, a still-active deputy/ancestor ban of a
    /// removed self is misclassified INERT, so the UI reads self as un-banned
    /// and flaps a rejoin the contract immediately re-bans (freenet/river#411
    /// round 7 / Codex P2 #5).
    ///
    /// When a banned SUBTREE ROOT is an intermediate ancestor of self (not an
    /// immediate inviter), cleanup removes the root AND every descendant —
    /// including any intermediate ancestors between the root and self — so
    /// pushing only `self_authorized_member` leaves a gap the downstream walk
    /// (the contract's `reach_in`, which follows `invited_by` pointers within
    /// the augmented member list) cannot bridge: it can't discover self is
    /// downstream of the banned root without the intermediate ancestors' own
    /// `invited_by` edges also being present. Pushing the full `invite_chain`
    /// (every cached ancestor up to the owner) closes that gap (freenet/river
    /// #411 round 8).
    pub(crate) fn is_self_enforced_banned(&self) -> bool {
        // With no local identity there is nobody for a ban to name. Reporting
        // "not banned" matches what every caller wants from an unknown
        // identity: the ban check must not be the thing that decides the user
        // can't act — `can_send_message` / `can_participate` refuse below on
        // the identity itself, with an accurate reason.
        let Some(self_id) = self.self_member_id() else {
            return false;
        };
        let mut members = self.room_state.members.clone();
        if !members.members.iter().any(|m| m.member.id() == self_id) {
            if let Some(self_member) = &self.self_authorized_member {
                members.members.push(self_member.clone());
            }
            let mut present_ids: std::collections::HashSet<MemberId> =
                members.members.iter().map(|m| m.member.id()).collect();
            for chain_member in &self.invite_chain {
                if present_ids.insert(chain_member.member.id()) {
                    members.members.push(chain_member.clone());
                }
            }
        }
        members
            .banned_member_ids(
                &self.room_state.ban_evidence,
                &self.room_state.bans,
                &self.room_state.member_info,
                &self.parameters(),
            )
            .contains(&self_id)
    }

    /// Whether the room holds a provisional (proof-of-work) entry for this
    /// identity: it joined a public room without an invitation.
    pub fn is_self_provisional(&self) -> bool {
        self.self_verifying_key().is_some_and(|vk| {
            self.room_state
                .provisional
                .entries
                .iter()
                .any(|e| e.provisional.member_vk == vk)
        })
    }

    /// Whether this user is in the room only as a newcomer: admitted by proof of
    /// work and not yet sponsored (or pushed out since), so neither the owner,
    /// a listed member, nor holding an invitation. The room takes an invited
    /// member only through a chain of listed members back to the owner, so an
    /// invitation a newcomer signs would never be accepted.
    pub fn is_self_newcomer(&self) -> bool {
        let Some(vk) = self.self_verifying_key() else {
            return false;
        };
        let member = vk == self.owner_vk
            || self.self_authorized_member.is_some()
            || self
                .room_state
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == vk);
        !member && (self.is_self_provisional() || self.is_pruned_open_member())
    }

    /// An open-admission member (no invitation) the room no longer holds: it
    /// pruned the entry, so the next message needs re-admission (#975).
    pub fn is_pruned_open_member(&self) -> bool {
        let Some(vk) = self.self_verifying_key() else {
            return false;
        };
        let config = &self.room_state.configuration.configuration;
        vk != self.owner_vk
            && self.self_authorized_member.is_none()
            && self.self_member_info.is_some()
            && !self
                .room_state
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == vk)
            && !self.is_self_provisional()
            && config.privacy_mode == PrivacyMode::Public
            && river_core::room_state::admission::admits_by_pow(config)
    }

    /// Check if the user can send a message in the room.
    /// A user is considered a member if they are the owner, are in the active
    /// members list, or have a stored invitation (self_authorized_member).
    pub fn can_send_message(&self) -> Result<(), SendMessageError> {
        // Messages are signed by the chat delegate, with the private key here
        // only as the fallback (`signing::sign_message_with_fallback`), and the
        // send path itself needs only the verifying key. This gate still
        // requires the private key so that a copy with no key never offers a
        // composer while that fallback is how a missed delegate answer is
        // recovered. Phase B (no private key in the UI) relaxes it to
        // `self_verifying_key`. Reported as its own reason rather than
        // mislabelled "not a member": the user may well be a member.
        let Some(self_sk) = self.signing_key() else {
            return Err(SendMessageError::IdentityUnavailable);
        };
        let verifying_key = self_sk.verifying_key();

        // Check if banned first — using the ENFORCING banned set (deputy-aware),
        // not the raw bans list. An inert ban (revoked-deputy tombstone,
        // unauthorized banner) removes nobody, so a member it names must NOT be
        // blocked here (freenet/river#411 round 6). `is_self_enforced_banned`
        // reconstructs self's invite ancestry when self has already been
        // pruned from the live members list (freenet/river#411 round 7).
        if self.is_self_enforced_banned() {
            return Err(SendMessageError::UserBanned);
        }

        // Owner can always send
        if verifying_key == self.owner_vk {
            return Ok(());
        }

        // Currently in members list
        if self
            .room_state
            .members
            .members
            .iter()
            .any(|m| m.member.member_vk == verifying_key)
        {
            return Ok(());
        }

        // Has stored invite (can re-add with first message)
        if self.self_authorized_member.is_some() {
            return Ok(());
        }

        // An open-admission member the room holds an entry for (#975).
        if self.is_self_provisional() {
            return Ok(());
        }

        Err(SendMessageError::UserNotMember)
    }

    /// A private room whose current secret this device does not hold: a
    /// message it sends could not be encrypted, and the room does not admit
    /// a public body in a private room.
    pub fn missing_room_secret(&self) -> bool {
        self.is_private() && self.get_secret().is_none()
    }

    /// Check if the user can participate in the room (send messages, edit profile).
    /// Returns Ok if user is not banned AND (is owner OR has self_authorized_member OR is in members list).
    pub fn can_participate(&self) -> Result<(), SendMessageError> {
        // Participating means publishing a signed record, so the same rule as
        // `can_send_message` applies: the PRIVATE key is required, not just a
        // known identity.
        let Some(self_sk) = self.signing_key() else {
            return Err(SendMessageError::IdentityUnavailable);
        };
        let verifying_key = self_sk.verifying_key();

        // Check if banned first — using the ENFORCING banned set (deputy-aware),
        // not the raw bans list; an inert ban removes nobody (freenet/river#411
        // round 6). See `enforced_banned_member_ids`. `is_self_enforced_banned`
        // reconstructs self's invite ancestry when self has already been
        // pruned from the live members list (freenet/river#411 round 7).
        if self.is_self_enforced_banned() {
            return Err(SendMessageError::UserBanned);
        }

        // Owner can always participate
        if verifying_key == self.owner_vk {
            return Ok(());
        }

        // Currently in members list
        if self
            .room_state
            .members
            .members
            .iter()
            .any(|m| m.member.member_vk == verifying_key)
        {
            return Ok(());
        }

        // Has stored invite (was previously a member, can re-add)
        if self.self_authorized_member.is_some() {
            return Ok(());
        }

        if self.is_self_provisional() {
            return Ok(());
        }

        Err(SendMessageError::UserNotMember)
    }

    /// Capture the user's AuthorizedMember and MemberInfo from the current state.
    /// AuthorizedMember is only captured once (migration path for older rooms).
    /// MemberInfo is always updated to the latest version so nickname edits are preserved.
    pub fn capture_self_membership_data(&mut self, parameters: &ChatRoomParametersV1) {
        // Nothing to capture for an identity we cannot name.
        let Some(verifying_key) = self.self_verifying_key() else {
            return;
        };
        if verifying_key == self.owner_vk {
            return; // Owner doesn't need this
        }

        // Always update self_member_info to latest version. `self_nickname`
        // is deliberately NOT refreshed here: it is the lower-priority
        // fallback (the member-info rebuild paths prefer `self_member_info`),
        // and it is kept current at its own write sites — invitation accept
        // and nickname edit. A stale `self_nickname` can override a newer
        // `self_member_info` only where that record's nickname is public in a
        // room that is now private, and so has to be sealed again.
        // Route through `canonical` (highest member_info_rank: version, then
        // signature digest) rather than a version-only `max_by_key` — `verify`
        // accepts duplicate member_info records per member_id (migration
        // safety), and a version-only tiebreak can seed this cache from a
        // LOSING record on a same-version collision (freenet/river#411
        // round 8).
        let member_id = MemberId::from(&verifying_key);
        if let Some(info) = self.room_state.member_info.canonical(member_id) {
            self.self_member_info = Some(info.clone());
        }

        // Only capture authorized member once
        if self.self_authorized_member.is_some() {
            return;
        }
        if let Some(member) = self
            .room_state
            .members
            .members
            .iter()
            .find(|m| m.member.member_vk == verifying_key)
        {
            self.self_authorized_member = Some(member.clone());
            // Capture invite chain
            if let Ok(chain) = self.room_state.members.get_invite_chain(member, parameters) {
                self.invite_chain = chain;
            }
        }
    }

    /// Record the membership credentials from an accepted invitation.
    ///
    /// Sets, as a set, the three `self_*` fields the rejoin and member-info
    /// self-heal paths depend on: the user's `AuthorizedMember`, their
    /// `AuthorizedMemberInfo` (`None` when it could not be built at join
    /// time — a private room whose secret had not yet arrived to seal the
    /// nickname), and the plaintext nickname they chose. Kept as one method
    /// so a caller cannot set `self_member_info` for an accepted invite and
    /// forget `self_nickname` — the omission that silently dropped the
    /// user's nickname before. See [`RoomData::build_member_info_heal`] and
    /// [`RoomData::build_rejoin_delta`].
    pub fn record_invite_credentials(
        &mut self,
        authorized_member: AuthorizedMember,
        member_info: Option<AuthorizedMemberInfo>,
        nickname: String,
    ) {
        self.self_authorized_member = Some(authorized_member);
        self.self_member_info = member_info;
        self.self_nickname = Some(nickname);
    }

    /// Keep the cached `self_*` fields in step after the local user edits a
    /// nickname — but only when the edited member *is* the local user.
    ///
    /// Both `self_member_info` and `self_nickname` feed the member-info
    /// rebuild paths ([`RoomData::build_member_info_heal`] and
    /// [`RoomData::build_rejoin_delta`]), which prefer `self_member_info`.
    /// Updating both here means a strand or inactivity-rejoin that happens
    /// between the edit and the next sync round-trip republishes the
    /// *edited* nickname, not the pre-edit one. A no-op when `edited_member`
    /// is someone else (their member_info is not ours to cache).
    pub fn record_self_nickname_edit(
        &mut self,
        edited_member: MemberId,
        new_member_info: AuthorizedMemberInfo,
        nickname: String,
    ) {
        // Only cache the edit when we can confirm it is OUR member_info.
        // Without a local identity we cannot, so cache nothing.
        if self.self_member_id() != Some(edited_member) {
            return;
        }
        self.self_member_info = Some(new_member_info);
        self.self_nickname = Some(nickname);
    }

    /// Publish `record`, a new record of our own, in the room, re-adding us
    /// when we were pruned for inactivity. The caller then marks the room for
    /// sync. An error leaves the room as it was: the room would refuse the
    /// record, or would not keep it and us (someone banned, or a newcomer the
    /// room no longer holds).
    ///
    /// The room prunes a member nothing anchors on every update, this one
    /// included, which would hide the change and remove us again. When it
    /// would, the update carries a join event too, as accepting an invitation
    /// does. Twin of riverctl's `own_record_update`.
    pub fn publish_own_record(&mut self, record: AuthorizedMemberInfo) -> Result<(), String> {
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        use river_core::room_state::ChatRoomStateV1Delta;

        let self_sk = self
            .signing_key()
            .ok_or("no local signing key for this room")?;
        let self_vk = self_sk.verifying_key();
        let self_id = MemberId::from(&self_vk);
        if record.member_info.member_id != self_id {
            return Err("the record is not the local user's".to_string());
        }
        let params = self.parameters();
        let applied = |delta: &ChatRoomStateV1Delta| -> Result<Option<ChatRoomStateV1>, String> {
            let mut after = self.room_state.clone();
            after.apply_delta(&self.room_state, &params, &Some(delta.clone()))?;
            let shown = (self_vk == self.owner_vk || in_room(&after, &self_vk))
                && after.member_info.canonical(self_id) == Some(&record);
            Ok(shown.then_some(after))
        };

        let mut delta = ChatRoomStateV1Delta {
            member_info: Some(vec![record.clone()]),
            members: self.build_rejoin_delta().0,
            ..Default::default()
        };
        let after = match applied(&delta)? {
            Some(after) => after,
            None => {
                let now = get_current_system_time().into();
                let newest = crate::util::send_time::newest_message_time(&self.room_state, now);
                let join_event = MessageV1 {
                    room_owner: self.owner_id(),
                    author: self_id,
                    content: RoomMessageBody::join_event(),
                    time: crate::util::send_time::send_time(now, newest),
                };
                delta.recent_messages = Some(vec![AuthorizedMessageV1::new(join_event, self_sk)]);
                applied(&delta)?.ok_or("the room would not keep this change")?
            }
        };
        self.room_state = after;
        Ok(())
    }

    /// Add or remove `target` from the local user's own `deputies` grant list,
    /// republishing our signed `member_info` at `version + 1` and applying the
    /// resulting delta to `room_state` (re-adding ourselves if we were pruned
    /// for inactivity). `add == true` deputizes `target`; `add == false`
    /// revokes.
    ///
    /// Returns `true` when a change was applied (the caller should then mark
    /// the room for sync), `false` when there was nothing to publish (already a
    /// deputy on add / not a deputy on revoke, at the `MAX_DEPUTIES` cap, or no
    /// self `member_info` exists yet) or the delta failed to apply.
    ///
    /// On success it refreshes the cached [`Self::self_member_info`] with the
    /// just-signed record — mirroring the nickname-edit `self_*` refresh
    /// ([`Self::record_self_nickname_edit`]). Without this, after the appointer
    /// is pruned for inactivity, [`Self::build_rejoin_delta`] would republish a
    /// STALE cached record whose `deputies` still list a just-revoked deputy,
    /// silently reactivating revoked authority on rejoin (freenet/river#411
    /// round 6 B).
    pub fn apply_deputy_change(&mut self, target: MemberId, add: bool) -> bool {
        use dioxus::logger::tracing::{error, info};
        use river_core::room_state::member_info::MAX_DEPUTIES;
        use river_core::room_state::ChatRoomStateV1Delta;

        // Granting or revoking a deputy republishes our OWN signed
        // member_info, so it needs the private key. Refuse up front rather
        // than build a delta we cannot sign.
        let Some(self_sk) = self.signing_key().cloned() else {
            error!("apply_deputy_change: no local signing key for this room");
            return false;
        };
        let self_id = MemberId::from(&self_sk.verifying_key());

        // The viewer's CANONICAL signed member_info (highest member_info_rank:
        // version, then signature digest) — NOT a bare first-match. `verify`
        // accepts duplicate member_info records per member_id (migration
        // safety), and a client can hold such a duplicate-containing full
        // state before cleanup runs. A first-match `.find()` can seed this
        // edit from a LOSING (e.g. already-revoked) record and republish it
        // at a higher version, reactivating revoked authority (freenet/river
        // #411 round 8 security finding).
        let Some(current_self) = self.room_state.member_info.canonical(self_id).cloned() else {
            error!("Cannot manage deputies: no member_info for self yet");
            return false;
        };

        let mut deputies = current_self.member_info.deputies.clone();
        if add {
            if deputies.contains(&target) {
                return false; // already a deputy, nothing to publish
            }
            if deputies.len() >= MAX_DEPUTIES {
                error!("Cannot deputize: already at the maximum of {MAX_DEPUTIES}");
                return false;
            }
            deputies.push(target);
        } else if let Some(pos) = deputies.iter().position(|d| *d == target) {
            deputies.remove(pos);
        } else {
            return false; // not a deputy, nothing to publish
        }

        // Republish our own member_info at version+1, preserving the
        // (already-sealed) nickname; only `deputies` changes. The new
        // version is derived from the HIGHER of the canonical room_state
        // version and the cached `self_member_info` version — not from
        // room_state alone. On a stale/reset client the room_state max can
        // collide at the SAME version as a still-propagating grant/revoke
        // and lose the digest tiebreak, silently no-op'ing the change
        // (freenet/river#411 round 8).
        let cached_version = self
            .self_member_info
            .as_ref()
            .map(|cached| cached.member_info.version)
            .unwrap_or(0);
        let next_version = current_self.member_info.version.max(cached_version) + 1;
        let new_info = MemberInfo {
            member_id: self_id,
            version: next_version,
            preferred_nickname: current_self.member_info.preferred_nickname.clone(),
            deputies,
            kem_public_key: river_core::pq_kem::published_kem_public_key(&self_sk),
        };
        let authorized = AuthorizedMemberInfo::new_with_member_key(new_info, &self_sk);

        // Re-add ourselves if we were pruned for inactivity — a
        // member_info-only UPDATE for a non-member would be rejected.
        let members_delta = self.build_rejoin_delta().0;
        let parent = self.room_state.clone();
        let delta = ChatRoomStateV1Delta {
            member_info: Some(vec![authorized.clone()]),
            members: members_delta,
            ..Default::default()
        };
        if let Err(e) = self.room_state.apply_delta(
            &parent,
            &ChatRoomParametersV1 {
                owner: self.owner_vk,
            },
            &Some(delta),
        ) {
            error!("Failed to apply deputy delta: {e:?}");
            return false;
        }

        // Cache the just-signed record so a later inactivity-rejoin
        // republishes the UPDATED deputies, not a stale record that still
        // lists a revoked deputy (freenet/river#411 round 6 B).
        self.self_member_info = Some(authorized);

        // apply_delta re-runs the public-only rebuild_actions_state, wiping
        // private edits/reactions; re-derive with decryption. No-op on public.
        self.rebuild_private_actions_state();
        info!("Deputy change applied for {target:?} (deputize={add})");
        true
    }

    /// Build the members + member_info deltas needed to re-add ourselves to
    /// the room after being pruned for inactivity.
    ///
    /// Returns `(None, None)` if we're already a member or don't have stored
    /// credentials to re-add. The member_info element is `None` while the
    /// members element is still `Some` for a private room whose secret is
    /// not available to seal the nickname — we re-add the member but leave
    /// the member_info to the GET-path self-heal rather than leak a
    /// plaintext nickname.
    pub fn build_rejoin_delta(
        &self,
    ) -> (
        Option<river_core::room_state::member::MembersDelta>,
        Option<Vec<AuthorizedMemberInfo>>,
    ) {
        // The delta re-adds us AND re-signs our member_info, so both halves
        // need the private key. With no identity there is nothing to rejoin
        // as: return the same "nothing to do" pair the not-pruned case does.
        let Some(self_sk) = self.signing_key() else {
            return (None, None);
        };
        let self_vk = self_sk.verifying_key();

        // Owner is never pruned
        let is_in_members = self_vk == self.owner_vk
            || self
                .room_state
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == self_vk);

        if is_in_members {
            return (None, None);
        }

        let Some(ref authorized_member) = self.self_authorized_member else {
            return (None, None);
        };

        let current_member_ids: std::collections::HashSet<_> = self
            .room_state
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect();

        let mut members_to_add = vec![authorized_member.clone()];
        for chain_member in &self.invite_chain {
            if !current_member_ids.contains(&chain_member.member.id()) {
                members_to_add.push(chain_member.clone());
            }
        }

        let authorized_info = self.rejoin_member_info(self_sk);

        (
            Some(river_core::room_state::member::MembersDelta::new(
                members_to_add,
            )),
            authorized_info.map(|info| vec![info]),
        )
    }

    /// The `member_info` record a rejoin publishes ([`Self::build_rejoin_delta`]).
    ///
    /// It starts from our newest record: the cached `self_member_info`, or the
    /// one the room kept (it keeps a pruned member's while a stored ban needs
    /// it, because bans by their deputies count only through its `deputies`).
    /// That record goes back as it is, or one version up when it lacks our
    /// post-quantum key: without the key we would get no room secrets and no
    /// DMs until a later heal adds it.
    ///
    /// A public nickname must not be republished in a private room (the record
    /// may predate a public to private change), so such a record is re-signed
    /// with the nickname sealed, one version up and with its deputies. Never
    /// sign a different record at a version we already used: the greater
    /// signature digest would decide which of the two the room keeps.
    ///
    /// `None` in a private room without the secret to seal the nickname
    /// (never leak it in plaintext; if the room holds no record for us, the
    /// GET-path self-heal restores it later), or when no version is left to
    /// sign at.
    fn rejoin_member_info(&self, self_sk: &SigningKey) -> Option<AuthorizedMemberInfo> {
        let self_vk = self_sk.verifying_key();
        let member_id = MemberId::from(&self_vk);
        // `canonical` ranks the two as the room would (version, then digest).
        let own = MemberInfoV1 {
            member_info: self
                .self_member_info
                .iter()
                .chain(self.room_state.member_info.canonical(member_id))
                .cloned()
                .collect(),
        };
        let newest = own.canonical(member_id);
        if let Some(info) = newest {
            if !self.is_private() || info.member_info.preferred_nickname.is_private() {
                return Some(with_published_kem_key(info, self_sk));
            }
        }

        let (version, deputies) = match newest {
            Some(info) => (
                info.member_info.version.checked_add(1)?,
                info.member_info.deputies.clone(),
            ),
            None => (0, Vec::new()),
        };
        // The nickname the user chose, else the one their record shows, else a
        // generated default handle.
        let nickname = self
            .self_nickname
            .clone()
            .or_else(|| {
                newest.map(|i| {
                    crate::util::display_name::display_nickname(
                        &i.member_info.preferred_nickname,
                        &self.secrets,
                    )
                })
            })
            .unwrap_or_else(|| crate::nickname::generate_default_nickname(&self_vk));
        let sealed = if self.is_private() {
            let (secret, secret_version) = self.get_secret()?;
            seal_bytes(nickname.as_bytes(), secret, secret_version)
        } else {
            SealedBytes::public(nickname.into_bytes())
        };
        Some(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id,
                version,
                preferred_nickname: sealed,
                deputies,
                kem_public_key: river_core::pq_kem::published_kem_public_key(self_sk),
            },
            self_sk,
        ))
    }

    /// Self-heal for the PR #272 "Unknown member" regression.
    ///
    /// If the network's canonical `state` shows this user in `members`
    /// but with no matching `member_info` entry, they render as
    /// "Unknown" to every other peer. Returns a self-signed
    /// `AuthorizedMemberInfo` to re-publish so the entry is restored;
    /// returns `None` when there is nothing to heal — the user is not in
    /// the room in `state`, or has a `member_info` entry that needs no
    /// repair.
    ///
    /// Two more repairs go the same way: a record without our post-quantum
    /// key is re-signed with it, and a placeholder nickname sealed at join
    /// becomes the chosen one. An owner gets the key, or a first record.
    ///
    /// A non-owner who would not survive `post_apply_cleanup` gets none of
    /// them: the contract runs it on every update, so publishing the repair
    /// would remove the member instead. They are repaired once a message of
    /// theirs anchors them.
    ///
    /// The room contract only accepts a non-owner's `member_info` when
    /// it is self-signed by that member's own key, so a stranded member
    /// can only be healed by their own client. That is exactly what this
    /// produces — using `self_sk`. It cannot be done owner-side or for
    /// any other member.
    ///
    /// Privacy mode and the room secret are read from the supplied
    /// network `state`, never from `self` — for an imported room `self`'s
    /// `room_state`/`secrets` are a stale public placeholder at the time
    /// this runs, and trusting them would mis-seal a private nickname.
    ///
    /// The nickname is resolved in priority order: the stored
    /// `self_member_info` (a nickname the user has already published),
    /// then `self_nickname` (the nickname they chose at join time, kept
    /// for exactly this case — see that field's docs), then a generated
    /// default handle as a last resort. This is what stops the heal from
    /// silently replacing a user-chosen nickname with a generated one
    /// when `self_member_info` could not be built at join time.
    ///
    /// For a **public** room the chosen entry/nickname is used directly.
    ///
    /// For a **private** room the nickname must be encrypted: a stored
    /// `self_member_info` is reused only if already `Private`-sealed,
    /// otherwise the resolved nickname is freshly `Private`-sealed. If the
    /// room secret is not yet present in `state` this returns `None`
    /// (deferring the heal) rather than publish a plaintext nickname.
    pub fn build_member_info_heal(&self, state: &ChatRoomStateV1) -> Option<AuthorizedMemberInfo> {
        // A non-owner's member_info is only valid self-signed, so the heal is
        // impossible without the private key. Defer exactly as it already does
        // for a private room whose secret has not arrived.
        let self_sk = self.signing_key()?;
        let self_vk = self_sk.verifying_key();
        if self_vk == self.owner_vk {
            if let Some(upgraded) = state.member_info.kem_key_upgrade(self_sk) {
                return Some(upgraded);
            }
            // The owner's record is otherwise managed by the owner's own
            // edits. One with no record at all gets one here: until its
            // record carries its key the owner seals no secret version
            // (`pq_secrets::owner_holds_key`), and nobody else may sign it.
            return self.owner_record_if_missing(state, self_sk);
        }
        // The room can keep a pruned member's record as ban evidence:
        // repairing that one is an update that helps nobody, and a rejoin
        // repairs it anyway.
        if !in_room(state, &self_vk) {
            return None;
        }
        let repaired = self.repaired_member_info(state, self_sk)?;
        // The contract's own cleanup, run on a copy, says whether we survive
        // the update. Checked last, so the copy is made only when there is
        // something to publish.
        let mut after = state.clone();
        after.post_apply_cleanup(&self.parameters()).ok()?;
        in_room(&after, &self_vk).then_some(repaired)
    }

    /// The record [`Self::build_member_info_heal`] would publish for a
    /// non-owner who is in the room: the key upgrade, the placeholder reseal,
    /// or a first record. `None` when the held record needs no repair or the
    /// nickname cannot be sealed yet.
    fn repaired_member_info(
        &self,
        state: &ChatRoomStateV1,
        self_sk: &SigningKey,
    ) -> Option<AuthorizedMemberInfo> {
        // A record without our post-quantum key (one signed before
        // freenet/river#43) is re-published with it: without it nobody can
        // send us DMs or new room secrets.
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
        // A placeholder sealed under an older secret at join (see
        // `seal_invitee_nickname`) becomes the chosen name once the current
        // secret is held.
        if let Some(chosen) = &self.self_nickname {
            let held = river_core::pq_secrets::held_secrets(
                self_sk,
                &self.owner_vk,
                &state.secrets,
                &self.invitation_secrets,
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

        // Stranded — re-publish our own member_info.
        //
        // Privacy mode and the room secret are read from the freshly-
        // fetched network `state`, NOT from `self.room_state` /
        // `self.secrets` / `self.get_secret()`. For an imported room
        // those reflect a stale public placeholder and an empty secret
        // map at heal-build time (the merge runs later, in a deferred
        // closure), so trusting `self` would misclassify a private room
        // as public and seal the nickname in plaintext.
        let is_private = state.configuration.configuration.privacy_mode == PrivacyMode::Private;

        // A PRIVATE room's nickname must be encrypted. A stored entry is
        // reusable only if it is already Private-sealed; otherwise seal a
        // fresh one (the chosen name or default handle under the current
        // secret, the shared placeholder under an older one), and with no
        // secret at all defer the heal (return `None`) rather than leak a
        // plaintext nickname: the member stays "Unknown" until a later GET
        // once a secret has arrived.
        if is_private {
            if let Some(stored) = &self.self_member_info {
                if matches!(
                    stored.member_info.preferred_nickname,
                    SealedBytes::Private { .. }
                ) {
                    return Some(stored.clone());
                }
            }
            let invitation: HashMap<u32, [u8; 32]> = self
                .invitation_secrets
                .iter()
                .map(|(v, s)| (*v, *s))
                .collect();
            // The nickname the user picked at join time if we still have
            // it (the common case for a private-room join whose seal was
            // deferred — see `self_nickname`), else a generated default.
            // Under an older secret only the shared placeholder: see
            // `seal_invitee_nickname`.
            let (secret, version, nickname) =
                match current_secret_from_state(state, self_sk, &self.owner_vk) {
                    Some((s, v)) => (
                        s,
                        v,
                        self.self_nickname.clone().unwrap_or_else(|| {
                            crate::nickname::generate_default_nickname(&self_vk)
                        }),
                    ),
                    None => {
                        let (s, v) =
                            newest_held_secret(state, self_sk, &self.owner_vk, &invitation)?;
                        (s, v, PLACEHOLDER_NICKNAME.to_string())
                    }
                };
            // version: 0 is safe — the heal only fires when no member_info
            // entry exists in `state` (the `has_member_info` check
            // above), so this is never version-compared against an
            // existing entry.
            let info = MemberInfo {
                member_id,
                version: 0,
                preferred_nickname: seal_bytes(nickname.as_bytes(), &secret, version),
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(self_sk),
            };
            return Some(AuthorizedMemberInfo::new_with_member_key(info, self_sk));
        }

        // Public room — a public nickname is not sensitive. Prefer an
        // already-known entry so the user keeps their chosen nickname.
        if let Some(stored) = &self.self_member_info {
            return Some(stored.clone());
        }

        // No published member_info — use the nickname the user picked at
        // join time if we still have it, else a deterministic default.
        // version: 0 is safe for the reason noted in the private branch.
        let nickname = self
            .self_nickname
            .clone()
            .unwrap_or_else(|| crate::nickname::generate_default_nickname(&self_vk));
        let info = MemberInfo {
            member_id,
            version: 0,
            preferred_nickname: SealedBytes::public(nickname.into_bytes()),
            deputies: Vec::new(),
            kem_public_key: river_core::pq_kem::published_kem_public_key(self_sk),
        };
        Some(AuthorizedMemberInfo::new_with_member_key(info, self_sk))
    }

    /// The owner's first record, when the room holds none for the owner,
    /// built by river-core's `MemberInfoV1::own_record_if_missing` as every
    /// client builds it: the chosen nickname if it fits, else the shared
    /// placeholder, sealed under the current secret in a private room.
    /// `None` in a private room whose current secret the owner cannot read
    /// here.
    fn owner_record_if_missing(
        &self,
        state: &ChatRoomStateV1,
        owner_sk: &SigningKey,
    ) -> Option<AuthorizedMemberInfo> {
        let current = current_secret_from_state(state, owner_sk, &self.owner_vk).or_else(|| {
            let version = state.secrets.current_version;
            self.secrets.get(&version).map(|s| (*s, version))
        });
        state.member_info.own_record_if_missing(
            owner_sk,
            &state.configuration.configuration,
            self.self_nickname.as_deref(),
            current,
            state.secrets.current_version,
        )
    }

    pub fn owner_id(&self) -> MemberId {
        self.owner_vk.into()
    }

    /// Replace an existing member entry with a new authorized member
    /// Returns true if the member was found and updated
    pub fn restore_member_access(
        &mut self,
        old_member_vk: VerifyingKey,
        new_authorized_member: AuthorizedMember,
    ) -> bool {
        // Find and replace the member entry
        if let Some(member) = self
            .room_state
            .members
            .members
            .iter_mut()
            .find(|m| m.member.member_vk == old_member_vk)
        {
            *member = new_authorized_member;
            true
        } else {
            false
        }
    }

    pub fn parameters(&self) -> ChatRoomParametersV1 {
        ChatRoomParametersV1 {
            owner: self.owner_vk,
        }
    }

    /// Rotate the room secret, generating a new secret and encrypting it for
    /// all current members. Banned members are excluded. Returns a
    /// `SecretsDelta` with the new secret version and encrypted secrets.
    ///
    /// **Synchronous fast-path (UI-driven, #228 PR 2 v2):** this is the
    /// hot path the UI takes when the owner is actively driving a state
    /// change — banning a member, clicking Manual Rotate. Doing the
    /// rotation synchronously matters because both cases need the next
    /// owner-sent message to be encrypted under a key the just-banned
    /// member cannot decrypt; routing rotation through a delegate
    /// ContractNotification round-trip would leak that one message.
    ///
    /// The chat delegate also rotates via ContractNotification when the
    /// UI isn't actively driving (auto-prune from message lifecycle, peer
    /// state updates received in the background, etc.). Both paths
    /// produce **byte-identical** secrets because they both call
    /// [`river_core::key_derivation::derive_room_secret`] with the same
    /// `(signing_key_seed, owner_vk, new_version)` triple. Concurrent
    /// rotation by both paths therefore converges in
    /// `RoomSecretsV1::apply_delta`: the blobs are byte-identical, and of the
    /// two version records (the UI's and the delegate's `created_at` differ)
    /// every replica keeps the one with the greater signature digest.
    ///
    /// When the owner's own record lacks its post-quantum key, this first
    /// applies a re-signed owner record to `self.room_state` and returns only
    /// the secrets delta. Callers must therefore send the room's state after
    /// the call (both do, through `mark_needs_sync`), never this delta alone:
    /// without that record every owner wrap in it is dropped on arrival.
    pub fn rotate_secret(
        &mut self,
    ) -> Result<river_core::room_state::secret::SecretsDelta, String> {
        use river_core::room_state::secret::SecretsDelta;

        // Only allow rotation for private rooms
        if !self.is_private() {
            return Err("Cannot rotate secret for public room".to_string());
        }

        // Only the room owner can rotate secrets. Rotation also DERIVES the
        // new secret from the owner's seed and signs the record, so the
        // private key is required on top of the ownership check.
        let Some(self_sk) = self.signing_key().cloned() else {
            return Err("No local signing key for this room; cannot rotate the secret".to_string());
        };
        if self.owner_vk != self_sk.verifying_key() {
            return Err("Only room owner can rotate secrets".to_string());
        }

        // Get current version and increment. Bail on overflow so we don't
        // wrap to 0 and collide with the existing version-0 record.
        let current_version = self.room_state.secrets.current_version;
        if current_version == u32::MAX {
            return Err(format!(
                "Refusing to rotate: current secret version is u32::MAX ({}). \
                 This is effectively unreachable in practice but the overflow \
                 case must not silently wrap to 0.",
                current_version
            ));
        }
        let new_version = current_version + 1;

        // Derive the new secret deterministically from the signing-key seed,
        // owner VK, and target version. Two devices owned by the same person
        // therefore produce byte-identical secrets without coordination, and
        // the delegate's parallel rotation pipeline (also using
        // `derive_room_secret`) converges with this UI path via the
        // contract's CRDT dedup.
        let new_secret = river_core::key_derivation::derive_room_secret(
            &self_sk.to_bytes(),
            &self.owner_vk,
            new_version,
        );

        // Create the secret version record
        let secret_version = SecretVersionRecordV1 {
            version: new_version,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: get_current_system_time().into(),
        };

        let authorized_version = AuthorizedSecretVersionRecord::new(secret_version, &self_sk);

        // Get all current members, excluding banned members. We pair
        // each `MemberId` with their `VerifyingKey` so the shared
        // back-fill helper can encrypt for them directly.
        //
        // Exclude only ENFORCED bans (deputy-aware), not the raw `bans.0`
        // list. An inert ban — a revoked-deputy tombstone or an unauthorized
        // banner — removes nobody, so its target is still a member and MUST
        // receive the rotated secret; otherwise a UI-revoked member would
        // silently lose access to a private room the contract still keeps them
        // in (freenet/river#411 round 6). See `enforced_banned_member_ids`.
        let banned_members = self.enforced_banned_member_ids();

        let owner_id = MemberId::from(&self.owner_vk);
        let current_members_with_vks: Vec<(MemberId, ed25519_dalek::VerifyingKey)> = self
            .room_state
            .members
            .members
            .iter()
            .map(|m| (MemberId::from(&m.member.member_vk), m.member.member_vk))
            .filter(|(id, _)| !banned_members.contains(id) && *id != owner_id)
            .collect();

        if current_members_with_vks.is_empty() {
            return Err("No members to encrypt secret for".to_string());
        }

        // Every other check that can refuse the rotation runs above, so a
        // rotation refused for them leaves the room unchanged (a first owner
        // record sealed under a version never published would be unreadable).
        // An owner whose record lacks its post-quantum key gets no record for
        // the new version, and could never recover it later (prior secrets are
        // re-read from the owner's own records). Publish the key in the room
        // first: the full-state sync carries it, and the distribution below is
        // then sealed to it. Callers take the apply's parent state AFTER this
        // call, so `normalize_pq` sees the key. A first record's name is
        // sealed under the NEW secret: the member being banned holds the
        // current one.
        self.publish_owner_kem_key(&self_sk, (new_secret, new_version))?;
        if !river_core::pq_secrets::owner_holds_key(&self_sk, &self.room_state) {
            return Err(
                "The owner's encryption key could not be published in this room; \
                 cannot rotate the secret"
                    .to_string(),
            );
        }

        use dioxus::logger::tracing::info;
        info!(
            "Rotating secret to version {} for {} members",
            new_version,
            current_members_with_vks.len()
        );

        // Delegate to the shared back-fill helper so the UI synchronous
        // fast-path emits BYTE-IDENTICAL blob sets to the delegate's
        // asynchronous catch-up path. Critically, this also back-fills
        // prior versions for any current member who lacks a blob at
        // that version — without this, a newly-joined invitee who
        // arrives between rotations would never receive secrets for
        // anything but `new_version`, leaving them unable to decrypt
        // the room name / pre-join messages. See Bug #3 PR B
        // (Ivvor 2026-05-17).
        // Wraps and v2 blobs only: a member with no published post-quantum
        // key gets nothing until they publish one (Ian, 2026-12-03), and the
        // members being banned get nothing at all.
        let excluded: std::collections::BTreeSet<MemberId> =
            banned_members.iter().copied().collect();
        let distribution = river_core::pq_secrets::owner_distribution(
            &self_sk,
            &self.room_state,
            Some((new_version, &new_secret)),
            &excluded,
        );
        if !distribution.missing_key.is_empty() || !distribution.invalid_key.is_empty() {
            dioxus::logger::tracing::warn!(
                "Secret v{} withheld from {} member(s) with no post-quantum key and {} with an invalid one",
                new_version,
                distribution.missing_key.len(),
                distribution.invalid_key.len()
            );
        }

        self.secrets.insert(new_version, new_secret);
        self.current_secret_version = Some(new_version);
        self.last_secret_rotation = Some(get_current_system_time());

        Ok(SecretsDelta {
            current_version: Some(new_version),
            new_versions: vec![authorized_version],
            new_encrypted_secrets: Vec::new(),
            new_encrypted_secrets_v2: distribution.blobs,
            new_member_key_wraps: distribution.wraps,
        })
    }

    /// Apply the owner's own `member_info` carrying its post-quantum key: the
    /// room's record re-signed with it, or a first record when the room holds
    /// none for the owner, its name sealed under `next` (the secret and
    /// version the rotation is about to publish). A no-op once the key is
    /// there.
    fn publish_owner_kem_key(
        &mut self,
        owner_sk: &SigningKey,
        next: ([u8; 32], u32),
    ) -> Result<(), String> {
        let state = &self.room_state;
        let Some(info) = state.member_info.kem_key_upgrade(owner_sk).or_else(|| {
            state.member_info.own_record_if_missing(
                owner_sk,
                &state.configuration.configuration,
                self.self_nickname.as_deref(),
                Some(next),
                state.secrets.current_version,
            )
        }) else {
            return Ok(());
        };
        let parent = self.room_state.clone();
        self.room_state
            .member_info
            .apply_delta(
                &parent,
                &ChatRoomParametersV1 {
                    owner: self.owner_vk,
                },
                &Some(vec![info.clone()]),
            )
            .map_err(|e| format!("could not publish the owner's post-quantum key: {e}"))?;
        self.self_member_info = Some(info);
        Ok(())
    }

    /// Generate encrypted secrets for members who don't have them yet
    /// Returns a SecretsDelta if secrets were generated, None otherwise
    pub fn generate_missing_member_secrets(
        &self,
    ) -> Option<river_core::room_state::secret::SecretsDelta> {
        use river_core::room_state::secret::SecretsDelta;

        if !self.is_private() {
            return None;
        }
        // Every record below is owner-signed, so the private key is required.
        let self_sk = self.signing_key()?;
        // Wraps and v2 blobs for members with a published key that lack
        // them, at every existing version: the same builder the delegate's
        // back-fill uses. A member without a key gets nothing (Ian,
        // 2026-12-03).
        let d = river_core::pq_secrets::owner_distribution(
            self_sk,
            &self.room_state,
            None,
            &std::collections::BTreeSet::new(),
        );
        // Until the owner's record carries its key nothing is sealed
        // (`owner_key_pending`): the member_info heal publishes it.
        if d.is_empty() {
            return None;
        }
        Some(SecretsDelta {
            current_version: None,
            new_versions: vec![],
            new_encrypted_secrets: Vec::new(),
            new_encrypted_secrets_v2: d.blobs,
            new_member_key_wraps: d.wraps,
        })
    }
}

pub struct CurrentRoom {
    pub owner_key: Option<VerifyingKey>,
}

impl CurrentRoom {
    pub fn owner_id(&self) -> Option<MemberId> {
        self.owner_key.map(|vk| vk.into())
    }

    pub fn owner_key(&self) -> Option<&VerifyingKey> {
        self.owner_key.as_ref()
    }
}

impl PartialEq for CurrentRoom {
    fn eq(&self, other: &Self) -> bool {
        self.owner_key == other.owner_key
    }
}

/// Per-room notification preference (local user setting). Controls when a
/// browser notification fires for new messages in a room.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum NotificationMode {
    /// Notify for every message from another member. Only in effect when the
    /// user picked it: it is stored as an entry, since it is not the default.
    All,
    /// Notify only for messages that @mention the local user or reply to one
    /// of their messages. The default for a room with no stored entry.
    #[default]
    MentionsAndReplies,
    /// Never notify for this room.
    Muted,
}

/// The mode `room` notifies under: its entry in `modes`, or the default
/// ([`NotificationMode::MentionsAndReplies`]) when it has none. Every reader of
/// `notification_modes` goes through this or [`Rooms::notification_mode`], so
/// the fallback lives in one place.
pub fn notification_mode_in(
    modes: &HashMap<VerifyingKey, NotificationMode>,
    room: &VerifyingKey,
) -> NotificationMode {
    modes.get(room).copied().unwrap_or_default()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Rooms {
    pub map: HashMap<VerifyingKey, RoomData>,
    #[serde(default)]
    pub current_room_key: Option<VerifyingKey>,
    /// Rooms the user has explicitly left. Persisted alongside `map` so
    /// the leave action survives across reloads and across legacy-delegate
    /// migrations. Without this set, `Rooms::merge` re-adds the room from
    /// any legacy delegate whose stored `rooms_data` still contained it
    /// (see freenet/river#247 — Ivvor's report 2026-05-14).
    ///
    /// Invariants:
    /// * A room key in `removed_rooms` MUST NOT also appear in `map`.
    ///   `Rooms::merge` enforces this defensively via `retain`.
    /// * On explicit rejoin (accepting an invitation or importing an
    ///   export of the room), the tombstone is cleared. The set is
    ///   therefore NOT strictly grow-only — it's a leave-on / rejoin-off
    ///   marker. Rejoin clears are local to the device that does the
    ///   rejoin; a second device that doesn't see the rejoin keeps the
    ///   tombstone and won't auto-re-add the room. Treated as acceptable
    ///   for the multi-device case because the leave was an explicit
    ///   user action on the original device; if the second device wants
    ///   the room back, it can rejoin explicitly there too.
    ///
    /// Sites that insert into `map` MUST also clear the corresponding
    /// entry from `removed_rooms` if the insert represents an explicit
    /// rejoin (see `members.rs` import-identity flow, `get_response.rs`
    /// invitation-accept flow). Sites that get state passively from the
    /// network (e.g. `UpdateNotification` handlers calling `get_mut`)
    /// should NOT clear the tombstone — the user explicitly left.
    #[serde(default)]
    pub removed_rooms: std::collections::HashSet<VerifyingKey>,
    /// Per-room notification preference (a local user setting), keyed by room
    /// owner key. An absent entry means [`NotificationMode::default`]
    /// (`MentionsAndReplies`); read it through [`Rooms::notification_mode`] or
    /// [`notification_mode_in`]. Nothing writes an entry except the user's pick
    /// in the notification dialog, so an explicit `All` stays `All`. Persisted
    /// alongside `map` inside the `rooms_data` delegate blob — the same
    /// local-per-room-state pattern as `removed_rooms`, so it needs no new
    /// delegate storage key and survives delegate migration. A stale entry for
    /// a room no longer in `map` is harmless (never consulted) — but note a
    /// consequence: leaving a room does NOT clear its entry, so re-joining the
    /// same room later inherits the preference set before leaving (the merge
    /// below is local-wins and never overwrites a kept value).
    #[serde(default)]
    pub notification_modes: HashMap<VerifyingKey, NotificationMode>,
    /// User-chosen display order for the room rail, keyed by room owner key
    /// (a local user setting, same persistence model as `notification_modes`
    /// and `removed_rooms`: stored inside the `rooms_data` delegate blob with
    /// `#[serde(default)]`, so it survives reloads and delegate migration and
    /// needs no new delegate storage key).
    ///
    /// Invariants / semantics:
    /// * Only rooms the user has explicitly dragged appear here. Rooms not in
    ///   this list are appended after the ordered ones in a deterministic
    ///   (key-byte) order — see [`Rooms::ordered_room_keys`]. So an absent
    ///   entry just means "not yet manually positioned", never "hidden".
    /// * An entry may name a room not (yet) in `map`, and is then ignored by
    ///   [`Rooms::ordered_room_keys`]. It is kept on purpose: during a
    ///   migration, or a load where one room's slot failed to read, the order
    ///   arrives before (or without) some of its rooms, and pruning the entry
    ///   sent that room to the bottom when it did arrive, after which the next
    ///   save persisted the reshuffled order (freenet/river#802). Entries are
    ///   dropped only for rooms this device knows the user left (`leave_room`,
    ///   and any room in `removed_rooms` on `merge`/`apply_meta`). So an entry
    ///   for a room that never arrives and is never tombstoned here (a slot
    ///   that stays unreadable, a room lost to a refused predecessor) stays
    ///   for good: never rendered, a few dozen bytes, and one extra slot probe
    ///   when this delegate is later migrated from. That is the price of not
    ///   guessing that a room which has not arrived yet never will.
    /// * On `merge`, this device's order is authoritative; keys seen only in
    ///   the incoming order are inserted next to their incoming neighbours
    ///   ([`merge_room_order`]; same local-wins rule as
    ///   `notification_modes`). Cross-device consequence: reordering rooms on
    ///   one device does NOT reorder the rooms another device already has —
    ///   each device keeps its own arrangement and only adopts the *positions*
    ///   of rooms it had not yet placed. This is intended for a local view
    ///   preference; it is not a sync bug.
    #[serde(default)]
    pub room_order: Vec<VerifyingKey>,
    /// Rooms whose contract key changed due to WASM update.
    /// Each entry is (owner_vk, old_contract_key) for rooms where the owner
    /// should send an upgrade pointer to the old contract.
    #[serde(skip)]
    pub migrated_rooms: Vec<(VerifyingKey, ContractKey)>,
}

impl PartialEq for Rooms {
    fn eq(&self, other: &Self) -> bool {
        self.map == other.map
            && self.removed_rooms == other.removed_rooms
            && self.notification_modes == other.notification_modes
            && self.room_order == other.room_order
    }
}

/// Persisted per-room slot for the per-room chat-delegate key
/// `room:<base58(owner_vk)>` (freenet/river#345 / #65).
///
/// Each room is its OWN delegate key, CAS-versioned independently, so the
/// per-key generation is the version that resolves rejoin-vs-leave without a
/// shared blob: leaving a room writes `Tombstone` at gen+1; rejoining reads
/// the tombstone and writes `Present` at gen+1; a background content update
/// that conflicts with a `Tombstone` adopts the leave (the room was left
/// elsewhere) rather than resurrecting it. A `Tombstone` slot (not a deleted
/// key) is what keeps a stale tab from re-creating a left room — and avoids
/// the delete-resets-generation ABA.
#[derive(Clone, Serialize, Deserialize)]
pub enum RoomSlot {
    /// The user is in this room; carries the full per-room data.
    Present(Box<RoomData>),
    /// The user has explicitly left this room (the per-room tombstone).
    Tombstone,
}

/// List-level room state persisted under the single `rooms_meta` delegate key
/// (everything in [`Rooms`] that is NOT per-room membership/data). Membership
/// and tombstones live in the per-room [`RoomSlot`] keys; this holds only the
/// local view preferences. CAS-versioned like any other key.
#[derive(Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct RoomsMeta {
    #[serde(default)]
    pub current_room_key: Option<VerifyingKey>,
    #[serde(default)]
    pub notification_modes: HashMap<VerifyingKey, NotificationMode>,
    #[serde(default)]
    pub room_order: Vec<VerifyingKey>,
    /// For each room whose identity (`self_sk`) was supplied by a LEGACY
    /// delegate generation, that generation's delegate key (freenet/river#768
    /// review B3). Without it, a room migrated from an older generation while
    /// a newer one was silent reloads at the CURRENT delegate's rank, and the
    /// newer generation's identity loses the conflict when it answers on a later
    /// load: the user keeps an older signing key. Restored onto the in-memory
    /// ranks after a load ([`restore_identity_ranks`]). Keyed by delegate key,
    /// not registry index, so a registry change cannot shift it. Omitted when
    /// empty, so a meta without legacy identities serializes exactly as before;
    /// older builds ignore it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identity_sources: Vec<(VerifyingKey, [u8; 32])>,
}

/// The [`RoomsMeta::identity_sources`] to persist: every present room whose
/// in-memory identity rank is a LEGACY generation's (below `current_rank`),
/// as that generation's delegate key, in a deterministic order. Rooms whose
/// identity came from the current delegate or from an explicit user choice
/// (authoritative) are not listed.
pub fn persisted_identity_sources(
    rooms: &Rooms,
    identity_ranks: &HashMap<RoomKey, u32>,
    legacy: &[([u8; 32], [u8; 32])],
    current_rank: u32,
) -> Vec<(VerifyingKey, [u8; 32])> {
    let mut out: Vec<(VerifyingKey, [u8; 32])> = rooms
        .map
        .keys()
        .filter_map(|vk| {
            let rank = *identity_ranks.get(&vk.to_bytes())?;
            if rank >= current_rank {
                return None;
            }
            legacy.get(rank as usize).map(|(dk, _)| (*vk, *dk))
        })
        .collect();
    out.sort_by_key(|(vk, _)| vk.to_bytes());
    out
}

/// Restore persisted identity sources onto the in-memory ranks after the
/// current delegate's rooms loaded: a room loaded at `current_rank` whose
/// identity a legacy generation supplied gets that generation's rank back, so
/// a NEWER generation answering later still wins the identity conflict
/// (freenet/river#768 review B3). Only a rank the load just recorded is
/// lowered: an explicit choice (authoritative, or no rank) or a rank another
/// source set this session is left alone. A delegate key no longer in the
/// registry is ignored.
pub fn restore_identity_ranks(
    identity_ranks: &mut HashMap<RoomKey, u32>,
    sources: &[(VerifyingKey, [u8; 32])],
    legacy: &[([u8; 32], [u8; 32])],
    current_rank: u32,
) {
    lower_identity_ranks(
        identity_ranks,
        &identity_source_ranks(sources, legacy),
        current_rank,
    );
}

/// Persisted identity sources as `(room, generation rank)`, dropping a
/// delegate key no longer in the registry.
pub fn identity_source_ranks(
    sources: &[(VerifyingKey, [u8; 32])],
    legacy: &[([u8; 32], [u8; 32])],
) -> Vec<(VerifyingKey, u32)> {
    sources
        .iter()
        .filter_map(|(vk, dk)| {
            legacy
                .iter()
                .position(|(k, _)| k == dk)
                .map(|rank| (*vk, rank as u32))
        })
        .collect()
}

/// Lower each room's identity rank from `from_rank` (the source that just
/// supplied it) to the OLDER rank its provenance records, so a generation
/// newer than that provenance still wins later (#768 review B3, round 2 item
/// 4). Only a rank equal to `from_rank` is touched, and only lowered.
pub fn lower_identity_ranks(
    identity_ranks: &mut HashMap<RoomKey, u32>,
    provenance: &[(VerifyingKey, u32)],
    from_rank: u32,
) {
    for (vk, rank) in provenance {
        let key = vk.to_bytes();
        if *rank < from_rank && identity_ranks.get(&key) == Some(&from_rank) {
            identity_ranks.insert(key, *rank);
        }
    }
}

impl Rooms {
    /// The notification mode of `room` ([`notification_mode_in`]).
    pub fn notification_mode(&self, room: &VerifyingKey) -> NotificationMode {
        notification_mode_in(&self.notification_modes, room)
    }

    /// Project the list-level view preferences into a [`RoomsMeta`] for the
    /// `rooms_meta` delegate key. (`identity_sources` is filled by the save,
    /// which holds the rank registry.)
    pub fn to_meta(&self) -> RoomsMeta {
        RoomsMeta {
            current_room_key: self.current_room_key,
            notification_modes: self.notification_modes.clone(),
            room_order: self.room_order.clone(),
            identity_sources: Vec::new(),
        }
    }

    /// Apply a loaded [`RoomsMeta`] onto this in-memory `Rooms` (the per-room
    /// slots populate `map`/`removed_rooms` separately). `room_order` drops
    /// rooms the user left, but keeps rooms that are merely not loaded: a slot
    /// that failed to read this time must keep its place (freenet/river#802).
    pub fn apply_meta(&mut self, meta: RoomsMeta) {
        self.current_room_key = meta.current_room_key;
        self.notification_modes = meta.notification_modes;
        self.room_order = meta.room_order;
        self.room_order
            .retain(|vk| !self.removed_rooms.contains(vk));
    }
}

/// Merge the room order `other` into `base`, keeping `base`'s order for every
/// room it already places (freenet/river#802).
///
/// Each room `other` names that `base` lacks (and `skip` does not reject) is
/// inserted next to its neighbours in `other`: right after the nearest
/// preceding room of `other` that `base` already places, else right before the
/// nearest following one, else at the end. So a room keeps the position the
/// user gave it relative to the rooms around it, wherever it comes from (a
/// rooms_meta merged before its rooms, another tab's stored order, a reorder
/// made while some rooms had not arrived yet). Never introduces a duplicate.
pub(crate) fn merge_room_order(
    base: &mut Vec<VerifyingKey>,
    other: &[VerifyingKey],
    skip: impl Fn(&VerifyingKey) -> bool,
) {
    for (i, vk) in other.iter().enumerate() {
        if base.contains(vk) || skip(vk) {
            continue;
        }
        let after = other[..i]
            .iter()
            .rev()
            .find_map(|p| base.iter().position(|b| b == p).map(|at| at + 1));
        let at = after.unwrap_or_else(|| {
            other[i + 1..]
                .iter()
                .find_map(|n| base.iter().position(|b| b == n))
                .unwrap_or(base.len())
        });
        base.insert(at, *vk);
    }
}

/// Where a room's read marker stands in its messages: everything up to there
/// has been read. `None` when it says nothing about that: there is no marker,
/// its message has left the buffer, or its message is dated ahead of this
/// device's clock ([`is_ahead`](crate::util::send_time::is_ahead)), so that it
/// is last whatever was read (stored by an older build, or by a device whose
/// clock runs fast).
pub(crate) fn read_marker_position(
    messages: &[river_core::room_state::message::AuthorizedMessageV1],
    marker: Option<&MessageId>,
) -> Option<usize> {
    let marker = marker?;
    let now = crate::util::get_current_system_time().into();
    messages
        .iter()
        .position(|m| &m.id() == marker)
        .filter(|at| !crate::util::send_time::is_ahead(messages[*at].message.time, now))
}

/// Of two copies' read markers for one room, the one furthest along in
/// `messages` — the room's MERGED `recent_messages`, which is in chronological
/// order (freenet/river#801).
///
/// Read markers only ever move forward (`document_title::read_marker_update`),
/// so the further one is the newer observation, whichever copy or delegate
/// generation it came from. A marker not in the buffer (evicted, so it places
/// nothing and the badge counts the whole buffer) loses to one that is. So
/// does one on a message dated ahead of this device's clock
/// ([`is_ahead`](crate::util::send_time::is_ahead)): it is last in the buffer
/// whatever was read, so it places nothing either. If neither places anything,
/// `local` is kept, falling back to `incoming`.
///
/// Known limit: a marker can also leave the buffer by being NEWER than it
/// places, e.g. pointing at a message a ban later purged. Such a marker loses
/// to an older in-buffer one, which still counts no more unread than the
/// dangling marker would (that counts the whole buffer). Telling the two apart
/// would need the marker's timestamp persisted beside it.
pub(crate) fn furthest_read_marker(
    messages: &[river_core::room_state::message::AuthorizedMessageV1],
    local: Option<MessageId>,
    incoming: Option<MessageId>,
) -> Option<MessageId> {
    let position = |marker: &Option<MessageId>| read_marker_position(messages, marker.as_ref());
    match (position(&local), position(&incoming)) {
        (Some(l), Some(i)) if i > l => incoming,
        (Some(_), _) => local,
        (None, Some(_)) => incoming,
        (None, None) => local.or(incoming),
    }
}

/// Minimal `RoomData` for unit tests. Crate-visible (not confined to this
/// file's `mod tests`) so the per-room load tests in `response_handler` can
/// build `RoomSlot::Present` values too.
#[cfg(test)]
pub(crate) fn test_minimal_room_data(owner_vk: VerifyingKey) -> RoomData {
    let params = ChatRoomParametersV1 { owner: owner_vk };
    let params_bytes = to_cbor_vec(&params);
    let contract_key = ContractKey::from_params_and_code(
        Parameters::from(params_bytes),
        ContractCode::from(ROOM_CONTRACT_WASM),
    );
    RoomData {
        owner_vk,
        room_state: ChatRoomStateV1::default(),
        self_sk: Some(SigningKey::from_bytes(&[1u8; 32])),
        self_vk: None,
        contract_key,
        last_read_message_id: None,
        secrets: HashMap::new(),
        current_secret_version: None,
        last_secret_rotation: None,
        key_migrated_to_delegate: false,
        self_authorized_member: None,
        invite_chain: vec![],
        self_member_info: None,
        self_nickname: None,
        previous_contract_key: None,
        rekey_merge: Default::default(),
        own_purges: Default::default(),
        read_ahead: Default::default(),
        invitation_secrets: BTreeMap::new(),
    }
}

/// A copy of the room `owner_sk` owns, on configuration `version` with
/// ban cap `cap`, holding `texts` as the owner's messages and `bans`
/// owner-issued bans, normalized by a merge with itself.
#[cfg(test)]
pub(crate) fn test_generation_copy(
    owner_sk: &SigningKey,
    version: u32,
    cap: usize,
    texts: &[&str],
    bans: u64,
) -> ChatRoomStateV1 {
    use river_core::room_state::ban::{AuthorizedUserBan, BansV1, UserBan};
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    let owner_id = river_core::room_state::member::MemberId::from(owner_sk.verifying_key());
    let params = ChatRoomParametersV1 {
        owner: owner_sk.verifying_key(),
    };
    let mut s = ChatRoomStateV1 {
        configuration: river_core::room_state::configuration::AuthorizedConfigurationV1::new(
            river_core::room_state::configuration::Configuration {
                owner_member_id: owner_id,
                configuration_version: version,
                max_user_bans: cap,
                ..Default::default()
            },
            owner_sk,
        ),
        bans: BansV1(
            (0..bans)
                .map(|i| {
                    AuthorizedUserBan::new(
                        UserBan {
                            owner_member_id: owner_id,
                            banned_at: (std::time::UNIX_EPOCH + std::time::Duration::from_secs(i))
                                .into(),
                            banned_user: river_core::room_state::member::MemberId::from(
                                SigningKey::from_bytes(&{
                                    let mut b = [4u8; 32];
                                    b[..8].copy_from_slice(&i.to_le_bytes());
                                    b
                                })
                                .verifying_key(),
                            ),
                        },
                        owner_id,
                        owner_sk,
                    )
                })
                .collect(),
        ),
        ..Default::default()
    };
    s.recent_messages.messages = texts
        .iter()
        .enumerate()
        .map(|(i, t)| {
            AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: owner_id,
                    author: owner_id,
                    time: (std::time::UNIX_EPOCH
                        + std::time::Duration::from_secs(1_000 + i as u64))
                    .into(),
                    content: RoomMessageBody::public(t.to_string()),
                },
                owner_sk,
            )
        })
        .collect();
    s.recent_messages.rebuild_actions_state();
    let mut m = s.clone();
    m.merge_from(&params, &s).unwrap();
    m
}

/// A public room joined by `self_sk`, whose `recent_messages` holds the first
/// `count` of a fixed sequence of owner-authored messages, one second apart.
/// Returns the room and the ids of ALL `total` messages in that sequence, so
/// two copies built with different `count`s (an older and a newer snapshot of
/// one room) share a prefix and their read markers can be compared.
#[cfg(test)]
pub(crate) fn test_room_with_messages(
    owner_sk: &SigningKey,
    self_sk: &SigningKey,
    count: usize,
    total: usize,
) -> (RoomData, Vec<MessageId>) {
    use river_core::room_state::member::Member;
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    let owner_vk = owner_sk.verifying_key();
    let mut room = test_minimal_room_data(owner_vk);
    room.self_sk = Some(self_sk.clone());
    room.self_vk = Some(self_sk.verifying_key());
    room.room_state.configuration =
        AuthorizedConfigurationV1::new(Configuration::default(), owner_sk);
    let member = AuthorizedMember::new(
        Member {
            owner_member_id: owner_vk.into(),
            invited_by: owner_vk.into(),
            member_vk: self_sk.verifying_key(),
        },
        owner_sk,
    );
    room.room_state.members.members.push(member.clone());
    room.self_authorized_member = Some(member);
    // A fixed base, so two calls produce byte-identical messages.
    let base = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let all: Vec<AuthorizedMessageV1> = (0..total)
        .map(|i| {
            AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: owner_vk.into(),
                    author: owner_vk.into(),
                    time: (base + std::time::Duration::from_secs(i as u64)).into(),
                    content: RoomMessageBody::public(format!("message {i}")),
                },
                owner_sk,
            )
        })
        .collect();
    let ids = all.iter().map(|m| m.id()).collect();
    room.room_state.recent_messages.messages = all.into_iter().take(count).collect();
    (room, ids)
}

impl Rooms {
    pub fn create_new_room_with_name(
        &mut self,
        self_sk: SigningKey,
        name: String,
        nickname: String,
        is_private: bool,
    ) -> VerifyingKey {
        self.create_new_room_with_options(self_sk, name, nickname, is_private, false)
    }

    /// As [`Self::create_new_room_with_name`]; `anyone_can_join` puts the
    /// default open-admission policy in the room's first signed configuration
    /// (ignored for a private room, where the policy is inert).
    pub fn create_new_room_with_options(
        &mut self,
        self_sk: SigningKey,
        name: String,
        nickname: String,
        is_private: bool,
        anyone_can_join: bool,
    ) -> VerifyingKey {
        self.create_new_room_with_discover(
            self_sk,
            name,
            nickname,
            is_private,
            anyone_can_join,
            false,
        )
    }

    /// As [`Self::create_new_room_with_options`], and when `list_in_discover`
    /// is also set (requires `anyone_can_join && !is_private`), marks the new
    /// room's open-admission policy `listed = true` for Atlas Discover.
    pub fn create_new_room_with_discover(
        &mut self,
        self_sk: SigningKey,
        name: String,
        nickname: String,
        is_private: bool,
        anyone_can_join: bool,
        list_in_discover: bool,
    ) -> VerifyingKey {
        use dioxus::logger::tracing::info;
        info!(
            "🟢 create_new_room_with_name called: name='{}', nickname='{}', is_private={}",
            name, nickname, is_private
        );

        let owner_vk = self_sk.verifying_key();
        let mut room_state = ChatRoomStateV1::default();

        // Generate room secret if private
        info!("🟢 Creating privacy mode and secrets...");
        let (privacy_mode, room_secret, room_secret_version) = if is_private {
            info!("🟢 Generating private room secret...");
            // Generate a random 32-byte secret
            let secret = crate::util::ecies::generate_room_secret();

            // Create the secret version record
            let secret_version = SecretVersionRecordV1 {
                version: 0,
                cipher_spec: RoomCipherSpec::Aes256Gcm,
                created_at: get_current_system_time().into(),
            };

            let authorized_version = AuthorizedSecretVersionRecord::new(secret_version, &self_sk);

            // Add to room state
            // The owner's own wrap and v2 blob are added below, once the
            // owner's member_info (which publishes the key they are sealed
            // to) is in the state.
            room_state.secrets.versions.push(authorized_version);
            room_state.secrets.current_version = 0;

            info!("🟢 Private room secret generated and encrypted");
            (PrivacyMode::Private, Some(secret), Some(0u32))
        } else {
            info!("🟢 Public room, no secret needed");
            (PrivacyMode::Public, None, None)
        };

        // Set initial configuration with privacy mode
        info!("🟢 Creating configuration...");
        let config = Configuration {
            owner_member_id: owner_vk.into(),
            privacy_mode,
            display: RoomDisplayMetadata {
                name: if let Some(ref secret) = room_secret {
                    // Encrypt room name for private rooms
                    use crate::util::ecies::encrypt_with_symmetric_key;
                    let (ciphertext, nonce) = encrypt_with_symmetric_key(secret, name.as_bytes());
                    SealedBytes::Private {
                        ciphertext,
                        nonce,
                        secret_version: 0,
                        declared_len_bytes: name.len() as u32,
                    }
                } else {
                    SealedBytes::public(name.into_bytes())
                },
                description: None,
            },
            ..Configuration::default()
        };
        // Checks the build's switch itself, so no caller can open a room in a
        // release build (the create dialog also hides its checkbox).
        let mut config = if anyone_can_join
            && !is_private
            && crate::util::open_admission::OPEN_ACTIONS_ENABLED
        {
            crate::util::open_admission::with_admission(config, true)
        } else {
            config
        };
        if list_in_discover
            && anyone_can_join
            && !is_private
            && crate::util::open_admission::OPEN_ACTIONS_ENABLED
        {
            crate::util::open_admission::apply_listed(&mut config, true);
        }
        room_state.configuration = AuthorizedConfigurationV1::new(config, &self_sk);

        // Add owner to member_info
        let owner_info = MemberInfo {
            member_id: owner_vk.into(),
            version: 0,
            preferred_nickname: if let Some(ref secret) = room_secret {
                // Encrypt nickname for private rooms
                use crate::util::ecies::encrypt_with_symmetric_key;
                let (ciphertext, nonce) = encrypt_with_symmetric_key(secret, nickname.as_bytes());
                SealedBytes::Private {
                    ciphertext,
                    nonce,
                    secret_version: 0,
                    declared_len_bytes: nickname.len() as u32,
                }
            } else {
                SealedBytes::public(nickname.into_bytes())
            },
            deputies: Vec::new(),
            kem_public_key: river_core::pq_kem::published_kem_public_key(&self_sk),
        };
        let authorized_owner_info = AuthorizedMemberInfo::new(owner_info, &self_sk);
        room_state
            .member_info
            .member_info
            .push(authorized_owner_info);

        // The owner reads v0 like any member: through its own wrap and v2
        // blob (the shared builder the rotations use).
        if let Some(secret) = &room_secret {
            let d = river_core::pq_secrets::owner_distribution(
                &self_sk,
                &room_state,
                Some((0, secret)),
                &std::collections::BTreeSet::new(),
            );
            room_state.secrets.member_key_wraps.extend(d.wraps);
            room_state.secrets.encrypted_secrets_v2.extend(d.blobs);
        }

        // Generate contract key for the room
        info!("🟢 Generating contract key...");
        let parameters = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&parameters);
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        // Use the full ContractKey constructor that includes the code hash
        let contract_key =
            ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code);
        info!("🟢 Contract key generated: {:?}", contract_key);

        info!("🟢 Creating RoomData struct...");
        let secrets = if let Some(secret) = room_secret {
            let mut map = HashMap::new();
            map.insert(0, secret);
            map
        } else {
            HashMap::new()
        };
        let room_data = RoomData {
            owner_vk,
            room_state,
            self_sk: Some(self_sk),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets,
            current_secret_version: room_secret_version,
            last_secret_rotation: if room_secret_version.is_some() {
                Some(get_current_system_time())
            } else {
                None
            },
            key_migrated_to_delegate: false, // Will be checked/migrated on startup
            self_authorized_member: None,    // Owner doesn't need this
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        };

        info!("🟢 Inserting room into map...");
        self.map.insert(owner_vk, room_data);
        info!("🟢 create_new_room_with_name completed successfully, returning owner_vk");
        owner_vk
    }

    /// After a merge, bring what is not serialized up to date in every room:
    /// the secrets, then the edits, deletions and reactions they open.
    pub fn rebuild_unserialized(&mut self) {
        for room_data in self.map.values_mut() {
            room_data.repopulate_secrets_from_state();
            room_data.rebuild_actions_state();
        }
    }

    /// Merge the other Rooms into this Rooms (eg. when Rooms are loaded from storage)
    ///
    /// Tombstones are RANKED, not unioned (freenet/river#590): a room the user has
    /// explicitly left stays left, but only against evidence that is not NEWER.
    /// A legacy delegate's stale `rooms_data` still cannot re-add a room the user
    /// removed (freenet/river#247), while a strictly newer generation's `Present`
    /// can override an older generation's tombstone — which is what stops an
    /// ancient "you left this" from deleting a room you have since rejoined. This
    /// entry point is fully `Authoritative`; see [`MergeAuthority`].
    ///
    /// The per-room loop is failure-ISOLATED (freenet/river#591): a room whose
    /// `room_state.merge` fails is logged, skipped, and the loop continues, with
    /// the accumulated failures returned as one aggregate at the end. It used to
    /// `return Err` on the first failure, dropping every room later in
    /// `other.map`'s arbitrary `HashMap` order — and a room absent from the map is
    /// exactly where the freenet/river#527 rank check does not run, so the next
    /// legacy generation's copy was then adopted unranked.
    ///
    /// Because an `Err` now means "one or more rooms failed" rather than "nothing
    /// merged", `hydrate_loaded_rooms` runs `repopulate_secrets_from_state` and
    /// the actions_state rebuild REGARDLESS of the result; skipping them would
    /// leave the rooms that merged cleanly rendering
    /// "[Encrypted message - secret vN not available]" until a reload.
    ///
    /// Caveat worth knowing: `ChatRoomStateV1::merge` is `apply_delta`, which the
    /// `#[composable]` macro generates as sequential per-field `?`, so it is not
    /// atomic — the already-present branch merges through `get_mut`, and a
    /// failure can leave that one room half-merged. Unchanged by the isolation
    /// work, and confined to the failing room.
    pub fn merge(&mut self, other: Rooms) -> Result<(), String> {
        // Single-source merge: rank the incoming copy equal to whatever is
        // already in memory, so an identity conflict always keeps local — the
        // pre-freenet/river#527 behaviour. Multi-source loads (the legacy
        // delegate fan-out) must call `merge_from_source` so generations can be
        // ordered.
        //
        // The throwaway map is deliberate: this passes SOURCE_RANK_AUTHORITATIVE,
        // so handing it the SHARED registry instead would stamp every room
        // u32::MAX and permanently disable generation ranking for that session.
        // If you need a caller that records provenance, call `merge_from_source`
        // directly rather than widening this one.
        let mut ranks = MergeRanks::default();
        self.merge_from_source(
            other,
            SOURCE_RANK_AUTHORITATIVE,
            MergeAuthority::Authoritative,
            &mut ranks,
        )
    }

    /// Merge a copy of the user's rooms that came from a specific source,
    /// ranked by [`resolve_identity_conflict`] (freenet/river#527).
    ///
    /// `ranks` records which source supplied the identity each room in
    /// `self` currently carries, so a copy arriving later from a NEWER delegate
    /// generation can correct one that merely arrived FIRST. A room already in
    /// memory with no recorded rank is treated as authoritative (it was created
    /// or imported in-session, not loaded), so it is never downgraded.
    pub fn merge_from_source(
        &mut self,
        other: Rooms,
        source_rank: u32,
        authority: MergeAuthority,
        ranks: &mut MergeRanks,
    ) -> Result<(), String> {
        // Tombstones are RANKED OBSERVATIONS, not a union (freenet/river#590).
        //
        // The fan-out probes every delegate generation at once and each answers
        // independently, so for one room we may see `Present` from one generation
        // and `Tombstone` from another. The correct answer is simply whichever
        // observation came from the NEWEST generation — a legacy generation's
        // absences are older evidence exactly as its presences are.
        //
        // The old code unioned every incoming tombstone and then evicted the map
        // against the combined set, which lost that ordering entirely: an ancient
        // "you left this room" deleted a room you had since rejoined, and the
        // migration's re-save wrote the tombstone to the current delegate, taking
        // `self_sk` with it. Probes dispatched oldest-first (until
        // freenet/river#809), so the oldest generation usually answered while the
        // map was still empty, and any generation still can — which is why
        // guarding only "is it in the map right now" is not enough.
        //
        // An `Authoritative` source (the current delegate, or a deliberate
        // in-session action) outranks every generation and is recorded as such.
        let incoming_rank = authority.rank_for(source_rank);
        for vk in other.removed_rooms {
            // A room present in the map is held by whichever source supplied it;
            // an older tombstone must not evict it.
            if let Some(live_rank) = ranks.identity.get(&vk.to_bytes()).copied() {
                if self.map.contains_key(&vk) && incoming_rank <= live_rank {
                    use dioxus::logger::tracing::warn;
                    warn!(
                        "Ignoring a tombstone for room {:?} from source rank {} — the \
                         copy held came from rank {} (freenet/river#590)",
                        MemberId::from(&vk),
                        incoming_rank,
                        live_rank
                    );
                    continue;
                }
            } else if self.map.contains_key(&vk) && authority == MergeAuthority::OlderSnapshot {
                // Present with no recorded rank means it was created or imported
                // in-session, which nothing loaded may override.
                use dioxus::logger::tracing::warn;
                warn!(
                    "Ignoring a legacy tombstone (source rank {}) for room {:?}, which \
                     was created or imported in-session (freenet/river#590)",
                    incoming_rank,
                    MemberId::from(&vk)
                );
                continue;
            }
            // Record the tombstone at its own rank so a strictly NEWER generation
            // answering later can still bring the room back.
            //
            // An existing UNRANKED tombstone is an in-session `leave_room`, which
            // `presence_survives_tombstone` reads as `SOURCE_RANK_AUTHORITATIVE`.
            // Stamping `incoming_rank` over it would DOWNGRADE that leave to some
            // generation's number, after which a higher-ranked `Present` from the
            // fan-out resurrects the room and the re-save persists it. The
            // inversion is the point: it takes a source that AGREES with the
            // leave to unlock it. `clear_room_rejoined` stamps the rank
            // explicitly at the leave site; this keeps the invariant true even if
            // a future leave path forgets to.
            let implicit_authoritative =
                self.removed_rooms.contains(&vk) && !ranks.tombstone.contains_key(&vk.to_bytes());
            let recorded = if implicit_authoritative {
                SOURCE_RANK_AUTHORITATIVE
            } else {
                incoming_rank
            };
            let entry = ranks.tombstone.entry(vk.to_bytes()).or_insert(recorded);
            *entry = (*entry).max(recorded);
            self.removed_rooms.insert(vk);
        }
        // Defensive: if a room ended up in both `map` and `removed_rooms`
        // (shouldn't happen — leave path adds to removed and removes from
        // map atomically), the tombstone wins. After the ranking above this can
        // only evict on a tombstone that outranks the copy held.
        self.map.retain(|vk, _| !self.removed_rooms.contains(vk));

        // Notification preferences: keep this device's choice on conflict (a
        // local user setting), only adopting another source's value where this
        // device has none.
        for (vk, mode) in other.notification_modes {
            self.notification_modes.entry(vk).or_insert(mode);
        }

        // Per-room failures are accumulated rather than propagated, so one bad
        // room cannot drop the others (freenet/river#591). Still surfaced as an
        // aggregate at the end, so a failure is not silent.
        let mut errors: Vec<String> = Vec::new();
        for (vk, mut room_data) in other.map {
            // Honour tombstones — never re-add a room the user has left — UNLESS
            // this observation comes from a strictly NEWER source than the one
            // that tombstoned it (freenet/river#590). Generations answer in any
            // order, so without this a stale "you left" from an older
            // generation that answers first suppresses a newer generation's
            // `Present` and the re-save then tombstones the room on the
            // current delegate.
            if self.removed_rooms.contains(&vk) {
                if !ranks.presence_survives_tombstone(&vk.to_bytes(), incoming_rank) {
                    continue;
                }
                // Strictly newer: the room is back. Record it so the SAVE path
                // learns about the resurrection — it cannot work it out for
                // itself, having no ranks (see `MergeRanks::resurrected`).
                self.removed_rooms.remove(&vk);
                ranks.tombstone.remove(&vk.to_bytes());
                ranks.resurrected.insert(vk.to_bytes());
            }

            // Identity-conflict guard, BEFORE any contract-key bookkeeping: if
            // the room is already present with a DIFFERENT `self_sk`, the two
            // copies disagree about who the user is in this room. Resolve it by
            // SOURCE AUTHORITY (freenet/river#527), and affect only THIS room
            // either way — never aborting the whole merge, since one
            // conflicting copy would otherwise drop every other room and its
            // secret rehydration until reload.
            //
            // The freenet/river#414 case is the EQUAL-rank one: a delegate
            // `LoadRooms` response issued before an identity overwrite still
            // carries the OLD `self_sk` while `map` already holds the NEW one.
            // Equal ranks keep local, so that guarantee is unchanged.
            //
            // STILL NEEDED after the #414 in-place-swap redesign: the redesign
            // removed the empty-rebuild, but the stale-load race this guards is
            // independent of it — an overwrite still mutates `map[vk].self_sk`
            // in place, so a concurrent delegate load carrying the old `self_sk`
            // still collides here. Without the skip, that one stale room would
            // still abort the whole merge and drop unrelated rooms. This is a
            // genuine robustness guard, NOT scaffolding for the deleted empty
            // room.
            // Identity conflict: decide by SOURCE AUTHORITY, not arrival order
            // (freenet/river#527). A strictly newer delegate generation wins;
            // anything else keeps the local identity.
            //
            // Compared by IDENTITY (`self_verifying_key`), not by the raw
            // private-key field. Two copies conflict when they disagree about
            // WHO the user is, and a copy that simply does not carry the
            // private key is not a disagreement — it is a copy with less to
            // say. Comparing the raw `Option<SigningKey>` would report a
            // conflict the moment either side omitted the key, and the
            // `KeepLocal` arm `continue`s, i.e. drops that room's incoming
            // state for the pass.
            //
            // THE RULE, which `chat_delegate::identities_diverged` states
            // identically: for a CONFLICT test, an unknown identity on either
            // side means "no conflict" — silence is not disagreement, and the
            // branch it would trigger is lossy. This is deliberately the
            // opposite of `members::swap_room_identity_in_place`, which asks a
            // different question ("is this import a CHANGE?") and correctly
            // answers "yes" for an unknown identity, since an import always
            // supplies one. Conflict tests treat unknown as no-conflict;
            // change tests treat unknown as changed.
            //
            // KNOWN GAP, harmless until the relocation: a local copy naming no
            // identity takes the plain-merge branch, which keeps local's fields
            // and so can never ACQUIRE an identity from an incoming copy that
            // has one. Unreachable today (every stored copy carries `self_sk`);
            // the relocation must add that acquisition.
            let mut adopt_incoming_identity = false;
            if let Some(existing) = self.map.get(&vk) {
                let identities_conflict = match (
                    existing.self_verifying_key(),
                    room_data.self_verifying_key(),
                ) {
                    (Some(local), Some(incoming)) => local != incoming,
                    _ => false,
                };
                if identities_conflict {
                    use dioxus::logger::tracing::warn;
                    let local_rank = ranks
                        .identity
                        .get(&vk.to_bytes())
                        .copied()
                        .unwrap_or(SOURCE_RANK_AUTHORITATIVE);
                    match resolve_identity_conflict(local_rank, source_rank) {
                        IdentityChoice::KeepLocal => {
                            warn!(
                                "merge: keeping local identity for room with conflicting \
                                 self_sk — incoming source rank {} does not outrank {} \
                                 (freenet/river#414, #527)",
                                source_rank, local_rank
                            );
                            ranks.note_displaced(&room_data, source_rank, local_rank);
                            continue;
                        }
                        IdentityChoice::AdoptIncoming => {
                            warn!(
                                "merge: adopting identity from a newer source for room \
                                 with conflicting self_sk — incoming rank {} outranks {}. \
                                 The local copy came from an older delegate generation \
                                 that merely answered first (freenet/river#527)",
                                source_rank, local_rank
                            );
                            ranks.note_displaced(existing, local_rank, source_rank);
                            adopt_incoming_identity = true;
                        }
                    }
                }
            }

            // Capture the old contract key before regeneration
            let old_contract_key = room_data.contract_key;

            // Regenerate contract_key to ensure it matches the current bundled WASM
            // This handles the case where rooms were stored with an older WASM version
            room_data.regenerate_contract_key();

            // If the contract key changed (WASM was updated), track for upgrade pointer
            if old_contract_key != room_data.contract_key {
                self.migrated_rooms.push((vk, old_contract_key));
            }

            if adopt_incoming_identity {
                // Fold the local (older-identity) state INTO the incoming copy
                // before it replaces it, so adopting the newer identity never
                // costs messages the older copy had.
                //
                // The map is NOT touched until the fold succeeds.
                // `ChatRoomStateV1::merge` is genuinely fallible (unknown secret
                // version, unresolvable invite chain, ...), and removing first
                // would make the `?` below delete the room outright — dropping
                // it from the UI for the session and abandoning the rest of this
                // merge pass. The non-adopt branch below has the same property
                // for free because it merges through `get_mut`.
                let existing_state = self
                    .map
                    .get(&vk)
                    .map(|e| {
                        (
                            e.room_state.clone(),
                            e.invitation_secrets.clone(),
                            e.self_nickname.clone(),
                            e.last_read_message_id.clone(),
                            e.own_purges.clone(),
                            e.read_ahead.clone(),
                        )
                    })
                    .expect("AdoptIncoming implies the room is present");
                // freenet/river#591: isolate the failure to THIS room. A bare
                // `?` here returned from the whole function, so every room later
                // in `other.map`'s (arbitrary, unstable) iteration order was
                // silently never inserted — and a room absent from the map is
                // exactly where the freenet/river#527 rank check does not run, so
                // the next legacy generation's copy would be adopted unranked.
                // Same shape as `do_save_rooms_to_delegate`, which accumulates
                // per-key errors and keeps going for the same reason.
                if let Err(e) = merge_converging(
                    &mut room_data.room_state,
                    &ChatRoomParametersV1 { owner: vk },
                    &existing_state.0,
                ) {
                    errors.push(format!("merge adopted room {vk:?}: {e}"));
                    continue;
                }
                // Union the invitation-carried secrets, same rule as the save-side
                // reconcile (`chat_delegate::reconcile_room_present`): these are
                // DECRYPTED per-version room secrets, so they are identity-
                // INDEPENDENT recovery state, and the older copy may hold a
                // version the newer one lacks. Dropping them wholesale would
                // leave a private-room member unable to decrypt messages sealed
                // under that version. The adopted (newer) copy wins on collision.
                for (version, secret) in existing_state.1 {
                    room_data
                        .invitation_secrets
                        .entry(version)
                        .or_insert(secret);
                }
                // The chosen nickname is a user preference, not identity-bound
                // state: an imported-identity copy carries `None` (see the
                // field's own docs), and adopting it would silently drop the
                // name, leaving the member-info heal to fall back to a
                // generated handle. Keep the local one when the adopted copy
                // has nothing to say.
                if room_data.self_nickname.is_none() {
                    room_data.self_nickname = existing_state.2;
                }
                // Read state belongs to the device, not the identity: keep the
                // marker furthest along in the folded buffer, so an older copy
                // that had read further is not rolled back by the adopt
                // (freenet/river#801).
                room_data.last_read_message_id = furthest_read_marker(
                    &room_data.room_state.recent_messages.messages,
                    existing_state.3,
                    room_data.last_read_message_id.take(),
                );
                // The DM purges this device signed are the device's record,
                // not the identity's: unioned, so a purge either copy recorded
                // can still be re-published (each is keyed by its recipient).
                room_data.own_purges.union(&existing_state.4);
                // What this session's reader has seen, like the marker.
                room_data.read_ahead.extend(existing_state.5);
                // The re-key merge marker stays the adopted copy's, as in the
                // non-adopt branch below: it comes from the newer delegate
                // generation, which knows the contract key the device last
                // saved the room under (freenet/river#769). The older copy's
                // owed keys are stale, and unioning them in would walk dead
                // generations on every load.
                // Only now is the map mutated; `insert` replaces the old entry.
                self.map.insert(vk, room_data);
                record_identity_source(
                    &mut ranks.identity,
                    &vk,
                    source_rank,
                    /* was_vacant */ true,
                );
                continue;
            }

            // Record provenance BEFORE the fallible merge below. If the state
            // merge errors, the identity in the map is still the one THIS
            // source corroborated, so the rank must reflect that: leaving it
            // under-stated lets a later, OLDER generation out-rank it and adopt
            // its identity — the very rollback this ordering exists to stop.
            let already_present = self.map.contains_key(&vk);
            // Whether this copy comes from a newer delegate generation than the
            // one in the map, read before the rank below is raised.
            let incoming_outranks = ranks
                .identity
                .get(&vk.to_bytes())
                .is_some_and(|&local| source_rank > local);
            if already_present {
                record_identity_source(&mut ranks.identity, &vk, source_rank, false);
            }

            // If not already in the map, add the room
            let was_vacant =
                if let std::collections::hash_map::Entry::Vacant(e) = self.map.entry(vk) {
                    e.insert(room_data);
                    true
                } else {
                    // Already present with a matching `self_sk` (the conflict
                    // case was resolved above) — merge in the new state.
                    let self_room_data = self.map.get_mut(&vk).unwrap();
                    // freenet/river#591: per-room isolation, as above.
                    if let Err(e) = merge_converging(
                        &mut self_room_data.room_state,
                        &ChatRoomParametersV1 { owner: vk },
                        &room_data.room_state,
                    ) {
                        errors.push(format!("merge room {vk:?}: {e}"));
                        continue;
                    }
                    // freenet/river#590 (the read marker since #801, below):
                    // merging ONLY `room_state` made every other
                    // field first-writer-wins regardless of rank — and probes are
                    // dispatched oldest-generation-first, so the systematic winner
                    // was the OLDEST copy. This is the most-travelled of the three
                    // merge paths (identities usually agree), and it was the only
                    // one of the three not unioning the secrets: the adopt branch
                    // above does, and so does the save-side
                    // `reconcile_room_present`, both calling them
                    // identity-INDEPENDENT recovery state.
                    //
                    // `invitation_secrets` is the one that loses DATA. It is the
                    // fallback for exactly the case where the owner-signed
                    // `encrypted_secrets` blob is unavailable — a private-room
                    // invitee reading history before the owner delegate back-fills
                    // — so dropping a version leaves those messages undecryptable
                    // for good. `repopulate_secrets_from_state` cannot recover it:
                    // it reads the contract blob, which is what is missing.
                    // Local wins collisions, matching both sibling paths.
                    // The DM purges this device signed: unioned, as in the
                    // adopt branch.
                    self_room_data.own_purges.union(&room_data.own_purges);
                    for (version, secret) in room_data.invitation_secrets {
                        self_room_data
                            .invitation_secrets
                            .entry(version)
                            .or_insert(secret);
                    }
                    // Same rule as the adopt branch: a nickname the local copy
                    // lacks is worth taking, or the member-info heal falls back to
                    // a generated handle.
                    if self_room_data.self_nickname.is_none() {
                        self_room_data.self_nickname = room_data.self_nickname;
                    }
                    // Which keys a re-key merge is owed from depends on which
                    // contract key the device last saved the room under, and
                    // the newest delegate generation's copy is the one that
                    // knows (freenet/river#769). Probes are dispatched
                    // oldest-generation-first, so the copy that got here first
                    // is often an ancient one whose stale key would otherwise
                    // stick.
                    if incoming_outranks {
                        self_room_data.rekey_merge = room_data.rekey_merge;
                    }
                    // The read marker: furthest along in the merged buffer
                    // wins, independent of arrival order and generation rank
                    // (freenet/river#801). First-writer-wins made the OLDEST
                    // generation's frozen marker stick, the re-save made it
                    // permanent, and a marker that had left the buffer counted
                    // the whole room as unread.
                    self_room_data.last_read_message_id = furthest_read_marker(
                        &self_room_data.room_state.recent_messages.messages,
                        self_room_data.last_read_message_id.take(),
                        room_data.last_read_message_id,
                    );
                    // Deliberately NOT merged: `notification_modes` and
                    // `room_order` are handled outside this loop as local user
                    // preferences ("this device wins").
                    false
                };
            record_identity_source(&mut ranks.identity, &vk, source_rank, was_vacant);
        }

        // Room display order: this device's order is authoritative (a local
        // user setting, same rule as `notification_modes`). Adopt the keys the
        // incoming order has that we don't, at their incoming position. An
        // entry for a room not in `map` yet is KEPT: a migration can deliver
        // the order before (or without) some of its rooms, and pruning it sent
        // a late room to the bottom, after which the next save persisted that
        // (freenet/river#802). Only rooms the user left are dropped.
        let removed = &self.removed_rooms;
        merge_room_order(&mut self.room_order, &other.room_order, |vk| {
            removed.contains(vk)
        });
        self.room_order.retain(|vk| !removed.contains(vk));

        // Surface accumulated per-room failures as one aggregate: every OTHER
        // room has still been merged, but the caller must not be told this went
        // cleanly (freenet/river#591).
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Mark a room as explicitly left. Removes from `map`, drops any
    /// pending upgrade-pointer entry in `migrated_rooms`, and adds the
    /// owner VK to `removed_rooms` so future merges don't re-add it.
    ///
    /// Idempotent — safe to call multiple times with the same key.
    pub fn leave_room(&mut self, room_vk: VerifyingKey) {
        self.map.remove(&room_vk);
        self.migrated_rooms.retain(|(vk, _)| vk != &room_vk);
        self.removed_rooms.insert(room_vk);
        // Drop the room from the manual order so the list never carries a
        // stale entry for a room that's gone.
        self.room_order.retain(|vk| vk != &room_vk);
    }

    /// Room owner keys in display order: manually-positioned rooms first (in
    /// `room_order`, filtered to rooms still present in `map`), then any
    /// not-yet-positioned rooms appended in a deterministic key-byte order.
    ///
    /// The deterministic tail matters because `map` is a `HashMap`: iterating
    /// it directly would render rooms in an arbitrary, render-to-render
    /// unstable order. Sorting the remainder gives a stable baseline before
    /// the user has dragged anything.
    pub fn ordered_room_keys(&self) -> Vec<VerifyingKey> {
        let mut result: Vec<VerifyingKey> = self
            .room_order
            .iter()
            .filter(|k| self.map.contains_key(k))
            .copied()
            .collect();
        let mut remainder: Vec<VerifyingKey> = self
            .map
            .keys()
            .filter(|k| !self.room_order.contains(k))
            .copied()
            .collect();
        remainder.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        result.extend(remainder);
        result
    }

    /// Persist a reordered list of the CURRENT rooms as the display order,
    /// keeping the entries of ordered rooms not in `map` yet next to their old
    /// neighbours, so reordering during a migration does not send the rooms
    /// still to come to the bottom (freenet/river#802).
    fn set_visible_order(&mut self, order: Vec<VerifyingKey>) {
        let previous = std::mem::replace(&mut self.room_order, order);
        merge_room_order(&mut self.room_order, &previous, |_| false);
    }

    /// Move `dragged` so it sits immediately before `target` in the display
    /// order, persisting the resulting full order into `room_order`.
    ///
    /// Operates on the current effective order (`ordered_room_keys`), so the
    /// first drag of an as-yet-unordered list materialises the full order
    /// rather than just the two rooms involved. No-ops if `dragged` is not a
    /// current room or if the two keys are equal. If `target` is not a current
    /// room (unreachable from the UI, where the target is always a rendered
    /// row) the dragged room falls back to the end. After this call
    /// `room_order` holds every current `map` key, plus any entries for rooms
    /// not in `map` yet, kept beside their old neighbours.
    pub fn move_room(&mut self, dragged: VerifyingKey, target: VerifyingKey) {
        if dragged == target {
            return;
        }
        let mut order = self.ordered_room_keys();
        let Some(from) = order.iter().position(|k| k == &dragged) else {
            return;
        };
        let item = order.remove(from);
        // Recompute the target index AFTER removing `dragged` — if `dragged`
        // sat above `target`, removing it shifts `target` down by one.
        let insert_at = match order.iter().position(|k| k == &target) {
            Some(to) => to,
            None => order.len(),
        };
        order.insert(insert_at, item);
        self.set_visible_order(order);
    }

    /// Move `dragged` to the very end of the display order, persisting the
    /// resulting full order. Backs the rail's tail drop zone — every row drop
    /// inserts *before* its target, so without this the last slot would be
    /// unreachable. No-ops if `dragged` is not a current room.
    pub fn move_room_to_end(&mut self, dragged: VerifyingKey) {
        let mut order = self.ordered_room_keys();
        let Some(from) = order.iter().position(|k| k == &dragged) else {
            return;
        };
        let item = order.remove(from);
        order.push(item);
        self.set_visible_order(order);
    }

    /// Move `room` one position earlier in the display order, persisting the
    /// resulting full order. Backs the touch-friendly "move up" control in the
    /// rail's reorder mode (drag-and-drop is pointer-only — see
    /// freenet/river#348). Like [`Rooms::move_room`], it operates on the
    /// current effective order so the first reorder of an as-yet-unordered list
    /// materialises the full order. No-ops if `room` is not a current room or
    /// is already first.
    pub fn move_room_up(&mut self, room: VerifyingKey) {
        let mut order = self.ordered_room_keys();
        let Some(pos) = order.iter().position(|k| k == &room) else {
            return;
        };
        if pos == 0 {
            return;
        }
        order.swap(pos, pos - 1);
        self.set_visible_order(order);
    }

    /// Move `room` one position later in the display order, persisting the
    /// resulting full order. Backs the touch-friendly "move down" control in
    /// the rail's reorder mode (see freenet/river#348). No-ops if `room` is not
    /// a current room or is already last.
    pub fn move_room_down(&mut self, room: VerifyingKey) {
        let mut order = self.ordered_room_keys();
        let Some(pos) = order.iter().position(|k| k == &room) else {
            return;
        };
        if pos + 1 >= order.len() {
            return;
        }
        order.swap(pos, pos + 1);
        self.set_visible_order(order);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::{AuthorizedMember, Member};

    /// A new private room holds the owner's v0 only as a wrap and a v2 blob
    /// (no X25519-only blob), its owner record publishes the KEM key, the
    /// state is canonical, and the secret is readable back from the state
    /// alone, as it is on every load (`secrets` is not persisted).
    #[test]
    fn a_new_private_room_distributes_v0_through_the_pq_path_only() {
        let sk = SigningKey::from_bytes(&[41u8; 32]);
        let mut rooms = Rooms {
            map: std::collections::HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: std::collections::HashMap::new(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        let vk = rooms.create_new_room_with_name(sk.clone(), "Room".into(), "Nick".into(), true);
        let room = rooms.map.get_mut(&vk).unwrap();
        let owner_id = MemberId::from(&vk);
        let secrets = &room.room_state.secrets;
        assert!(secrets.encrypted_secrets.is_empty());
        assert_eq!(secrets.member_key_wraps.len(), 1);
        assert_eq!(secrets.encrypted_secrets_v2.len(), 1);
        assert_eq!(secrets.encrypted_secrets_v2[0].secret.member_id, owner_id);
        assert!(room
            .room_state
            .member_info
            .kem_public_key_of(owner_id)
            .is_some());
        let params = ChatRoomParametersV1 { owner: vk };
        assert_eq!(
            room.room_state.normalized(&params).expect("normalizes"),
            room.room_state,
            "a new room's state must already be canonical"
        );

        let (v0, _) = room.get_secret().map(|(s, v)| (*s, v)).unwrap();
        room.secrets.clear();
        room.invitation_secrets.clear();
        room.repopulate_secrets_from_state();
        assert_eq!(room.get_secret().map(|(s, v)| (*s, v)), Some((v0, 0)));
        assert_eq!(
            current_secret_from_state(&room.room_state, &sk, &vk),
            Some((v0, 0))
        );
    }

    /// Two devices of one member, each holding the room, purge different
    /// DMs at the same purge version. Each device's next ingestion of the
    /// other's state keeps the winning envelope; the device whose purge lost
    /// re-signs the union (`heal_own_purges`), and after one more exchange
    /// both hold both tombstones and neither re-signs again.
    #[test]
    fn a_device_whose_purge_lost_re_signs_the_union() {
        use river_core::room_state::direct_messages::{
            advance_recipient_purges, DirectMessagesDelta, PurgeToken,
        };
        use river_core::room_state::ChatRoomStateV1Delta;
        let owner_sk = SigningKey::from_bytes(&[31u8; 32]);
        let bob_sk = SigningKey::from_bytes(&[32u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(owner_vk);
        let bob_id = MemberId::from(bob_sk.verifying_key());
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let mut base = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: owner_id,
                    ..Default::default()
                },
                &owner_sk,
            ),
            ..Default::default()
        };
        base.members.members = vec![AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: bob_sk.verifying_key(),
            },
            &owner_sk,
        )];
        let device = |token: PurgeToken| {
            let mut rd = test_minimal_room_data(owner_vk);
            rd.self_sk = Some(bob_sk.clone());
            rd.room_state = base.clone();
            // As the thread's "Delete their messages" does.
            let env = advance_recipient_purges(&bob_sk, &owner_vk, None, [token]).unwrap();
            let parent = rd.room_state.clone();
            rd.room_state
                .apply_delta(
                    &parent,
                    &params,
                    &Some(ChatRoomStateV1Delta {
                        direct_messages: Some(DirectMessagesDelta {
                            new_messages: vec![],
                            advanced_purges: vec![env],
                        }),
                        ..Default::default()
                    }),
                )
                .unwrap();
            rd.own_purges.record(bob_id, [token]);
            rd
        };
        let ingest = |rd: &mut RoomData, incoming: &ChatRoomStateV1| {
            rd.room_state
                .merge_through_summary(&params, incoming)
                .unwrap();
            rd.heal_own_purges()
        };
        let tombstones = |rd: &RoomData| {
            rd.room_state
                .direct_messages
                .purges
                .iter()
                .find(|p| p.recipient_id == bob_id)
                .map(|p| p.state.purged.clone())
                .unwrap_or_default()
        };
        let (t1, t2) = (PurgeToken([1; 16]), PurgeToken([2; 16]));
        let (mut x, mut y) = (device(t1), device(t2));
        let (x_state, y_state) = (x.room_state.clone(), y.room_state.clone());
        let x_healed = ingest(&mut x, &y_state);
        let y_healed = ingest(&mut y, &x_state);
        assert!(x_healed != y_healed, "exactly the losing device re-signs");
        let (x_state, y_state) = (x.room_state.clone(), y.room_state.clone());
        assert!(!ingest(&mut x, &y_state));
        assert!(!ingest(&mut y, &x_state));
        assert_eq!(tombstones(&x), vec![t1, t2]);
        assert_eq!(tombstones(&y), vec![t1, t2]);
        assert_eq!(x.room_state.direct_messages, y.room_state.direct_messages);
    }

    /// Deleting a peer's DMs applies the envelope and records its tokens as
    /// this device's own, under the member's id.
    #[test]
    fn a_purge_is_applied_and_recorded_as_own() {
        use river_core::room_state::direct_messages::{advance_recipient_purges, PurgeToken};
        let owner_sk = SigningKey::from_bytes(&[35u8; 32]);
        let bob_sk = SigningKey::from_bytes(&[36u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(owner_vk);
        let mut rd = test_minimal_room_data(owner_vk);
        rd.self_sk = Some(bob_sk.clone());
        rd.room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: owner_id,
                    ..Default::default()
                },
                &owner_sk,
            ),
            ..Default::default()
        };
        rd.room_state.members.members = vec![AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: bob_sk.verifying_key(),
            },
            &owner_sk,
        )];
        let token = PurgeToken([3; 16]);
        let env = advance_recipient_purges(&bob_sk, &owner_vk, None, [token]).unwrap();
        rd.apply_own_purge(env, vec![token]).unwrap();
        assert_eq!(
            rd.room_state.direct_messages.purges[0].state.purged,
            vec![token]
        );
        assert_eq!(
            rd.own_purges.purged,
            vec![(MemberId::from(bob_sk.verifying_key()), token)]
        );
    }

    /// A re-sign first drops the record of a recipient that is no longer a
    /// member: nothing is re-signed for it.
    #[test]
    fn a_purge_record_of_a_member_who_left_is_dropped_before_re_signing() {
        use river_core::room_state::direct_messages::PurgeToken;
        let owner_sk = SigningKey::from_bytes(&[37u8; 32]);
        let bob_sk = SigningKey::from_bytes(&[38u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let mut rd = test_minimal_room_data(owner_vk);
        rd.self_sk = Some(bob_sk.clone());
        rd.room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: MemberId::from(owner_vk),
                    ..Default::default()
                },
                &owner_sk,
            ),
            ..Default::default()
        };
        rd.own_purges.record(
            MemberId::from(bob_sk.verifying_key()),
            [PurgeToken([1; 16])],
        );
        assert!(!rd.heal_own_purges());
        assert!(rd.own_purges.purged.is_empty());
    }

    /// No loop: a device whose re-signed envelope has not landed does not
    /// re-sign again against the same winning version.
    #[test]
    fn a_purge_re_sign_is_not_repeated_for_the_same_winning_version() {
        use river_core::room_state::direct_messages::{
            advance_recipient_purges, DirectMessagesDelta, PurgeToken,
        };
        use river_core::room_state::ChatRoomStateV1Delta;
        let owner_sk = SigningKey::from_bytes(&[33u8; 32]);
        let bob_sk = SigningKey::from_bytes(&[34u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(owner_vk);
        let bob_id = MemberId::from(bob_sk.verifying_key());
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let mut state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: owner_id,
                    ..Default::default()
                },
                &owner_sk,
            ),
            ..Default::default()
        };
        state.members.members = vec![AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: bob_sk.verifying_key(),
            },
            &owner_sk,
        )];
        let winner =
            advance_recipient_purges(&bob_sk, &owner_vk, None, [PurgeToken([2; 16])]).unwrap();
        let parent = state.clone();
        state
            .apply_delta(
                &parent,
                &params,
                &Some(ChatRoomStateV1Delta {
                    direct_messages: Some(DirectMessagesDelta {
                        new_messages: vec![],
                        advanced_purges: vec![winner],
                    }),
                    ..Default::default()
                }),
            )
            .unwrap();
        let mut rd = test_minimal_room_data(owner_vk);
        rd.self_sk = Some(bob_sk.clone());
        rd.own_purges.record(bob_id, [PurgeToken([1; 16])]);
        rd.room_state = state.clone();
        assert!(rd.heal_own_purges(), "the recorded purge is missing");
        // The re-signed envelope never lands: the network state comes back.
        rd.room_state = state;
        assert!(
            !rd.heal_own_purges(),
            "not again at the same winning version"
        );
    }

    #[test]
    fn notification_mode_defaults_to_mentions_and_replies() {
        assert_eq!(
            NotificationMode::default(),
            NotificationMode::MentionsAndReplies
        );
    }

    #[test]
    fn a_room_with_no_entry_is_mentions_and_replies_and_explicit_picks_stay() {
        let all = SigningKey::from_bytes(&[31u8; 32]).verifying_key();
        let muted = SigningKey::from_bytes(&[32u8; 32]).verifying_key();
        let none = SigningKey::from_bytes(&[33u8; 32]).verifying_key();
        let modes = HashMap::from([
            (all, NotificationMode::All),
            (muted, NotificationMode::Muted),
        ]);
        assert_eq!(notification_mode_in(&modes, &all), NotificationMode::All);
        assert_eq!(
            notification_mode_in(&modes, &muted),
            NotificationMode::Muted
        );
        assert_eq!(
            notification_mode_in(&modes, &none),
            NotificationMode::MentionsAndReplies
        );
    }

    #[test]
    fn merge_notification_modes_keeps_local_and_adopts_new() {
        let mut rng = rand::thread_rng();
        let shared = SigningKey::generate(&mut rng).verifying_key();
        let only_incoming = SigningKey::generate(&mut rng).verifying_key();

        let mut local = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: HashMap::new(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        local
            .notification_modes
            .insert(shared, NotificationMode::Muted);

        let mut incoming = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: HashMap::new(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        incoming
            .notification_modes
            .insert(shared, NotificationMode::All);
        incoming
            .notification_modes
            .insert(only_incoming, NotificationMode::MentionsAndReplies);

        local.merge(incoming).unwrap();

        // The local device's choice wins on conflict; a key present only in the
        // incoming set is adopted.
        assert_eq!(
            local.notification_modes.get(&shared),
            Some(&NotificationMode::Muted)
        );
        assert_eq!(
            local.notification_modes.get(&only_incoming),
            Some(&NotificationMode::MentionsAndReplies)
        );
    }

    /// Regression test for #85: accepting an invitation for a room that already
    /// exists in the ROOMS map must update self_sk so can_send_message() passes.
    #[test]
    fn test_can_send_message_after_self_sk_update() {
        let mut rng = rand::thread_rng();

        // Create owner
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        // Create room state with owner config
        let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
        let mut room_state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };

        // Create an invitee and add them as a member
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();
        let member = Member {
            owner_member_id: owner_vk.into(),
            invited_by: owner_vk.into(),
            member_vk: invitee_vk,
        };
        let authorized_member = AuthorizedMember::new(member, &owner_sk);
        room_state.members.members.push(authorized_member);

        // Create RoomData with a STALE self_sk (different from the invitee key)
        let stale_sk = SigningKey::generate(&mut rng);
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        let contract_key =
            ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code);

        let mut room_data = RoomData {
            owner_vk,
            room_state,
            self_sk: Some(stale_sk),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: None,
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        };

        // With stale key, user should NOT be recognized as a member
        assert_eq!(
            room_data.can_send_message(),
            Err(SendMessageError::UserNotMember)
        );

        // After updating self_sk to the invitee's key, user should be a member
        room_data.self_sk = Some(invitee_sk);
        assert_eq!(room_data.can_send_message(), Ok(()));
    }

    /// Test that capture_self_membership_data captures and updates member_info.
    #[test]
    fn test_capture_self_membership_data_preserves_nickname() {
        use river_core::room_state::privacy::SealedBytes;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();
        let member_id = MemberId::from(&invitee_vk);

        let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
        let mut room_state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };

        // Add invitee as member
        let member = Member {
            owner_member_id: owner_vk.into(),
            invited_by: owner_vk.into(),
            member_vk: invitee_vk,
        };
        room_state
            .members
            .members
            .push(AuthorizedMember::new(member, &owner_sk));

        // Add member_info with a custom nickname
        let info = MemberInfo {
            member_id,
            version: 0,
            preferred_nickname: SealedBytes::public("Alice".to_string().into_bytes()),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        let authorized_info = AuthorizedMemberInfo::new_with_member_key(info, &invitee_sk);
        room_state.member_info.member_info.push(authorized_info);

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        let contract_key =
            ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code);

        let mut room_data = RoomData {
            owner_vk,
            room_state,
            self_sk: Some(invitee_sk.clone()),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: None,
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        };

        // Before capture, self_member_info should be None
        assert!(room_data.self_member_info.is_none());

        // Capture should populate self_member_info
        room_data.capture_self_membership_data(&params);
        assert!(room_data.self_member_info.is_some());
        let stored = room_data.self_member_info.as_ref().unwrap();
        assert_eq!(stored.member_info.member_id, member_id);
        assert_eq!(stored.member_info.version, 0);

        // Simulate nickname edit: update member_info in room_state with higher version
        let updated_info = MemberInfo {
            member_id,
            version: 1,
            preferred_nickname: SealedBytes::public("Bob".to_string().into_bytes()),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        let updated_authorized =
            AuthorizedMemberInfo::new_with_member_key(updated_info, &invitee_sk);
        room_data.room_state.member_info.member_info[0] = updated_authorized;

        // Re-capture should update to latest version
        room_data.capture_self_membership_data(&params);
        let stored = room_data.self_member_info.as_ref().unwrap();
        assert_eq!(stored.member_info.version, 1);
    }

    #[test]
    fn test_is_awaiting_initial_sync() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let invitee_sk = SigningKey::generate(&mut rng);

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        let contract_key =
            ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code);

        // use_default_config=true simulates an imported room (config signed by zero key),
        // use_default_config=false simulates a created or synced room (config signed by owner).
        let make_room = |sk: SigningKey, use_default_config: bool| {
            let config = if use_default_config {
                AuthorizedConfigurationV1::default()
            } else {
                AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk)
            };
            let room_state = ChatRoomStateV1 {
                configuration: config,
                ..Default::default()
            };
            RoomData {
                owner_vk,
                room_state,
                self_sk: Some(sk),
                self_vk: None,
                contract_key,
                last_read_message_id: None,
                secrets: HashMap::new(),
                current_secret_version: None,
                last_secret_rotation: None,
                key_migrated_to_delegate: false,
                self_authorized_member: None,
                invite_chain: vec![],
                self_member_info: None,
                self_nickname: None,
                previous_contract_key: None,
                rekey_merge: Default::default(),
                own_purges: Default::default(),
                read_ahead: Default::default(),
                invitation_secrets: BTreeMap::new(),
            }
        };

        // Owner-created room (config signed by owner): NOT awaiting sync
        let owner_room = make_room(owner_sk.clone(), false);
        assert!(!owner_room.is_awaiting_initial_sync());

        // Owner import with default state (the bug case): IS awaiting sync
        // Previously this returned false due to owner bypass, causing signature failures
        let owner_imported = make_room(owner_sk.clone(), true);
        assert!(owner_imported.is_awaiting_initial_sync());

        // Non-owner import with default state: IS awaiting sync
        let imported_room = make_room(invitee_sk.clone(), true);
        assert!(imported_room.is_awaiting_initial_sync());

        // Non-owner synced room (config signed by owner): NOT awaiting sync
        let synced_room = make_room(invitee_sk.clone(), false);
        assert!(!synced_room.is_awaiting_initial_sync());
    }

    /// `member_sk`'s join event, which anchors them against the cleanup that
    /// follows every update.
    fn push_join_event(
        state: &mut ChatRoomStateV1,
        owner_vk: &VerifyingKey,
        member_sk: &SigningKey,
    ) {
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        let join = MessageV1 {
            room_owner: owner_vk.into(),
            author: MemberId::from(&member_sk.verifying_key()),
            content: RoomMessageBody::join_event(),
            time: get_current_system_time().into(),
        };
        state
            .recent_messages
            .messages
            .push(AuthorizedMessageV1::new(join, member_sk));
    }

    /// Helper to build a RoomData for rejoin tests.
    fn make_rejoin_test_room(
        owner_sk: &SigningKey,
        invitee_sk: &SigningKey,
        include_member: bool,
    ) -> RoomData {
        let owner_vk = owner_sk.verifying_key();
        let invitee_vk = invitee_sk.verifying_key();

        let config = AuthorizedConfigurationV1::new(Configuration::default(), owner_sk);
        let mut room_state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };

        let member = Member {
            owner_member_id: owner_vk.into(),
            invited_by: owner_vk.into(),
            member_vk: invitee_vk,
        };
        let authorized_member = AuthorizedMember::new(member, owner_sk);

        if include_member {
            room_state.members.members.push(authorized_member.clone());
            // As every join publishes: it keeps the member through cleanup.
            push_join_event(&mut room_state, &owner_vk, invitee_sk);
        }

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        let contract_key =
            ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code);

        RoomData {
            owner_vk,
            room_state,
            self_sk: Some(invitee_sk.clone()),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: Some(authorized_member),
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        }
    }

    /// freenet/river#345 headline: when one tab adds room A and another adds a
    /// DIFFERENT room B, merging the two snapshots must keep BOTH — the
    /// additive-union path of `Rooms::merge` (vacant-entry insert) that the
    /// chat-delegate CAS conflict-resolution relies on. Distinct from the
    /// tombstone tests, which cover the leave/remove direction.
    #[test]
    fn merge_preserves_distinct_rooms_from_both_sides() {
        let mut rng = rand::thread_rng();
        let owner_a = SigningKey::generate(&mut rng);
        let self_a = SigningKey::generate(&mut rng);
        let owner_b = SigningKey::generate(&mut rng);
        let self_b = SigningKey::generate(&mut rng);
        let vk_a = owner_a.verifying_key();
        let vk_b = owner_b.verifying_key();

        let mut local = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            room_order: Vec::new(),
            migrated_rooms: Vec::new(),
        };
        local
            .map
            .insert(vk_a, make_rejoin_test_room(&owner_a, &self_a, true));

        let mut remote = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            room_order: Vec::new(),
            migrated_rooms: Vec::new(),
        };
        remote
            .map
            .insert(vk_b, make_rejoin_test_room(&owner_b, &self_b, true));

        local
            .merge(remote)
            .expect("merge of distinct rooms should succeed");

        assert!(
            local.map.contains_key(&vk_a),
            "this tab's room A must survive"
        );
        assert!(
            local.map.contains_key(&vk_b),
            "the other tab's room B must be merged in, not clobbered"
        );
        assert_eq!(local.map.len(), 2);
    }

    /// freenet/river#414 (Codex round 4): a delegate `LoadRooms` response
    /// issued before an identity overwrite can carry the OLD `self_sk` for a
    /// room whose `map` copy already holds the NEW one. A `self_sk` conflict on
    /// ONE room must SKIP only that room (keeping the local identity), NOT abort
    /// the whole merge and drop every other room + its secret rehydration.
    #[test]
    fn merge_skips_conflicting_self_sk_room_but_keeps_the_rest() {
        let mut rng = rand::thread_rng();

        // Room C (conflict): local holds the NEW identity, incoming a stale OLD one.
        let owner_c = SigningKey::generate(&mut rng);
        let new_sk_c = SigningKey::generate(&mut rng);
        let old_sk_c = SigningKey::generate(&mut rng);
        let vk_c = owner_c.verifying_key();
        assert_ne!(new_sk_c.to_bytes(), old_sk_c.to_bytes());

        // Room B: only in the incoming snapshot; must still merge in.
        let owner_b = SigningKey::generate(&mut rng);
        let self_b = SigningKey::generate(&mut rng);
        let vk_b = owner_b.verifying_key();

        let mut local = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            room_order: Vec::new(),
            migrated_rooms: Vec::new(),
        };
        local
            .map
            .insert(vk_c, make_rejoin_test_room(&owner_c, &new_sk_c, true));

        let mut incoming = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            room_order: Vec::new(),
            migrated_rooms: Vec::new(),
        };
        // Stale identity for the SAME room C, plus a brand-new room B.
        incoming
            .map
            .insert(vk_c, make_rejoin_test_room(&owner_c, &old_sk_c, true));
        incoming
            .map
            .insert(vk_b, make_rejoin_test_room(&owner_b, &self_b, true));

        // Must NOT abort despite room C's conflicting self_sk.
        local
            .merge(incoming)
            .expect("a per-room self_sk conflict must not abort the whole merge");

        // The unrelated room B survived instead of being dropped by the conflict.
        assert!(
            local.map.contains_key(&vk_b),
            "the unrelated incoming room must still merge in"
        );
        // Room C kept the LOCAL (new) identity; the stale incoming one was skipped.
        assert_eq!(
            local
                .map
                .get(&vk_c)
                .unwrap()
                .self_sk
                .as_ref()
                .map(|k| k.to_bytes()),
            Some(new_sk_c.to_bytes()),
            "the conflicting room must keep the local (current) identity"
        );
    }

    // =====================================================================
    // freenet/river#527 — identity conflicts resolve by DELEGATE GENERATION,
    // not by which probe answered first.
    //
    // `fire_legacy_migration_request` probes every legacy generation and each
    // hydrates independently, so for a long-time user whose rooms exist under
    // many generations these merges arrive in a racy order. (Dispatched
    // oldest-first until freenet/river#809, newest-first in waves since; the
    // ranking must hold for either order.)
    // =====================================================================

    pub(super) fn empty_rooms_for_merge() -> Rooms {
        Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            room_order: Vec::new(),
            migrated_rooms: Vec::new(),
        }
    }

    fn rooms_holding(vk: VerifyingKey, room: RoomData) -> Rooms {
        let mut rooms = empty_rooms_for_merge();
        rooms.map.insert(vk, room);
        rooms
    }

    /// An identity conflict drops one copy: whichever answers first, the older
    /// identity is noted, with the ranks, so it can be offered to the user.
    #[test]
    fn the_identity_a_conflict_drops_is_noted_in_either_order() {
        let owner = SigningKey::from_bytes(&[92u8; 32]).verifying_key();
        let (old_sk, new_sk) = (
            SigningKey::from_bytes(&[93u8; 32]),
            SigningKey::from_bytes(&[94u8; 32]),
        );
        let holding = |sk: &SigningKey| {
            let mut room = test_minimal_room_data(owner);
            room.self_sk = Some(sk.clone());
            rooms_holding(owner, room)
        };
        for older_first in [true, false] {
            let mut order = vec![(&old_sk, 3u32), (&new_sk, 50u32)];
            if !older_first {
                order.reverse();
            }
            let mut local = empty_rooms_for_merge();
            let mut ranks = MergeRanks::default();
            for (sk, rank) in order {
                local
                    .merge_from_source(holding(sk), rank, MergeAuthority::OlderSnapshot, &mut ranks)
                    .expect("merges");
            }
            let kept = local.map[&owner].self_sk.as_ref().unwrap();
            assert_eq!(kept.to_bytes(), new_sk.to_bytes());
            assert_eq!(ranks.displaced.len(), 1, "older first: {older_first}");
            let noted = &ranks.displaced[&(owner.to_bytes(), old_sk.verifying_key().to_bytes())];
            assert_eq!((noted.rank, noted.kept_rank), (3, 50));
            let sk = noted.room.self_sk.as_ref().unwrap();
            assert_eq!(sk.to_bytes(), old_sk.to_bytes());
        }
    }

    /// Two copies of a room loaded from the delegate, one on the owner's
    /// newer configuration (ban cap 10), the other on an older one holding
    /// 150 bans and a message the first lacks: the merge converges rather
    /// than keeping one copy (the room's merge refuses the older copy once).
    #[test]
    fn copies_from_two_generations_converge_past_a_lower_ranked_refusal() {
        let owner_sk = SigningKey::from_bytes(&[91u8; 32]);
        let vk = owner_sk.verifying_key();
        let params = ChatRoomParametersV1 { owner: vk };
        let state = |version: u32, cap: usize, texts: &[&str], bans: u64| {
            test_generation_copy(&owner_sk, version, cap, texts, bans)
        };
        let refused = state(2, 10, &["m1"], 0)
            .merge_from(&params, &state(1, 300, &["m1", "m2"], 150))
            .unwrap_err();
        assert!(refused.contains(LOWER_RANKED_REFUSAL), "premise: {refused}");
        let mut lowered = test_minimal_room_data(vk);
        lowered.self_sk = Some(owner_sk.clone());
        lowered.room_state = state(2, 10, &["m1"], 0);
        let mut stale = lowered.clone();
        stale.room_state = state(1, 300, &["m1", "m2"], 150);
        let mut local = rooms_holding(vk, lowered);
        let mut ranks = MergeRanks::default();
        local
            .merge_from_source(
                rooms_holding(vk, stale),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("merges");
        let room = &local.map[&vk];
        assert_eq!(room.room_state.recent_messages.messages.len(), 2);
        assert_eq!(room.room_state.bans.0.len(), 10);
    }

    /// Any other merge error is returned as it is, without the converging
    /// steps: here the incoming copy holds 150 bans under its own cap of 100,
    /// and the converging steps would succeed (the copy takes the target's
    /// side and trims), yet the merge fails with the copy's own-limit error
    /// and the target is unchanged.
    #[test]
    fn a_merge_error_other_than_the_refusal_is_returned_at_once() {
        let owner_sk = SigningKey::from_bytes(&[95u8; 32]);
        let vk = owner_sk.verifying_key();
        let params = ChatRoomParametersV1 { owner: vk };
        let lowered = test_generation_copy(&owner_sk, 2, 10, &["m1"], 0);
        let mut over = test_generation_copy(&owner_sk, 1, 300, &["m1", "m2"], 150);
        let mut c = over.configuration.configuration.clone();
        c.max_user_bans = 100;
        over.configuration = AuthorizedConfigurationV1::new(c, &owner_sk);
        let mut other_side = over.clone();
        other_side.merge_from(&params, &lowered).unwrap();
        let mut converged = lowered.clone();
        converged
            .merge_from(&params, &other_side)
            .expect("premise: the converging steps succeed here");
        let mut target = lowered.clone();
        let err = merge_converging(&mut target, &params, &over).unwrap_err();
        assert!(err.contains("its own configuration's limit"), "{err}");
        assert!(!err.contains(LOWER_RANKED_REFUSAL), "{err}");
        assert_eq!(target, lowered);
    }

    /// When the converging merge fails past the lower-ranked refusal (the
    /// refused copy also holds a member record the owner did not sign, with
    /// a message by that member: the copy takes the target's side, and
    /// merging that in fails on the record), the target is left exactly as
    /// it was and the error is the refusal.
    #[test]
    fn a_failed_converging_merge_leaves_the_target_untouched() {
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        let owner_sk = SigningKey::from_bytes(&[92u8; 32]);
        let vk = owner_sk.verifying_key();
        let params = ChatRoomParametersV1 { owner: vk };
        let lowered = test_generation_copy(&owner_sk, 2, 10, &["m1"], 0);
        let mut stale = test_generation_copy(&owner_sk, 1, 300, &["m1", "m2"], 150);
        let member_sk = SigningKey::from_bytes(&[93u8; 32]);
        stale
            .members
            .members
            .push(river_core::room_state::member::AuthorizedMember {
                member: river_core::room_state::member::Member {
                    owner_member_id: vk.into(),
                    invited_by: vk.into(),
                    member_vk: member_sk.verifying_key(),
                },
                signature: ed25519_dalek::Signature::from_bytes(&[0; 64]),
            });
        stale
            .recent_messages
            .messages
            .push(AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: vk.into(),
                    author: MemberId::from(member_sk.verifying_key()),
                    time: (std::time::UNIX_EPOCH + std::time::Duration::from_secs(2_000)).into(),
                    content: RoomMessageBody::public("by the member".to_string()),
                },
                &member_sk,
            ));
        stale.recent_messages.rebuild_actions_state();
        let refused = lowered.clone().merge_from(&params, &stale).unwrap_err();
        assert!(refused.contains(LOWER_RANKED_REFUSAL), "premise: {refused}");
        let mut target = lowered.clone();
        let err = merge_converging(&mut target, &params, &stale).unwrap_err();
        assert!(err.contains(LOWER_RANKED_REFUSAL), "{err}");
        assert_eq!(target, lowered);
    }

    /// A private room is missing its secret until this device holds the
    /// secret at the current version; a public room never is (D2 of the
    /// freenet/river#703).
    #[test]
    fn missing_room_secret_is_private_and_without_the_current_secret() {
        use river_core::room_state::privacy::PrivacyMode;
        let owner_sk = SigningKey::from_bytes(&[1u8; 32]);
        let mut room = test_minimal_room_data(owner_sk.verifying_key());
        assert!(!room.missing_room_secret(), "a public room");
        let mut config = room.room_state.configuration.configuration.clone();
        config.privacy_mode = PrivacyMode::Private;
        room.room_state.configuration =
            river_core::room_state::configuration::AuthorizedConfigurationV1::new(
                config, &owner_sk,
            );
        room.secrets.clear();
        room.current_secret_version = None;
        assert!(room.missing_room_secret());
        room.secrets.insert(1, [7u8; 32]);
        room.current_secret_version = Some(1);
        assert!(!room.missing_room_secret());
    }

    // =====================================================================
    // freenet/river#801: a room's read marker across a legacy migration.
    //
    // The fan-out delivers one copy per delegate generation, in any order,
    // and an old generation's frozen snapshot carries a weeks-old marker. The
    // merged room must keep the marker furthest along in the MERGED buffer,
    // whichever copy arrived first and whichever generation it came from.
    // =====================================================================

    /// Merge two copies of one room, `first` then `second`, at the given
    /// ranks, and return the merged marker.
    fn merged_marker(
        vk: VerifyingKey,
        first: (RoomData, u32),
        second: (RoomData, u32),
    ) -> Option<MessageId> {
        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        for (room, rank) in [first, second] {
            local
                .merge_from_source(
                    rooms_holding(vk, room),
                    rank,
                    MergeAuthority::OlderSnapshot,
                    &mut ranks,
                )
                .expect("merge");
        }
        local.map[&vk].last_read_message_id.clone()
    }

    #[test]
    fn furthest_read_marker_wins_the_merge_in_either_arrival_order() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let me = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();

        // An old generation's frozen snapshot: two messages, read up to the first.
        let (mut stale, ids) = test_room_with_messages(&owner, &me, 2, 4);
        stale.last_read_message_id = Some(ids[0].clone());
        // The newer generation: four messages, read up to the third.
        let (mut fresh, _) = test_room_with_messages(&owner, &me, 4, 4);
        fresh.last_read_message_id = Some(ids[2].clone());

        assert_eq!(
            merged_marker(vk, (stale.clone(), 3), (fresh.clone(), 20)),
            Some(ids[2].clone()),
            "oldest generation first (one possible order): its stale \
             marker must not stick"
        );
        assert_eq!(
            merged_marker(vk, (fresh, 20), (stale, 3)),
            Some(ids[2].clone()),
            "newest generation first: a later stale copy must not pull the \
             marker back"
        );
    }

    fn some_id(n: i64) -> Option<MessageId> {
        Some(MessageId(freenet_scaffold::util::FastHash(n)))
    }

    /// The helper's whole decision table, directly.
    #[test]
    fn furthest_read_marker_decision_table() {
        let owner = SigningKey::from_bytes(&[7u8; 32]);
        let me = SigningKey::from_bytes(&[8u8; 32]);
        let (room, ids) = test_room_with_messages(&owner, &me, 3, 3);
        let buf = &room.room_state.recent_messages.messages;
        let at = |i: usize| Some(ids[i].clone());
        let gone_a = some_id(1);
        let gone_b = some_id(2);

        // Both in the buffer: the later one, either side; a tie keeps local.
        assert_eq!(furthest_read_marker(buf, at(0), at(2)), at(2));
        assert_eq!(furthest_read_marker(buf, at(2), at(0)), at(2));
        assert_eq!(furthest_read_marker(buf, at(1), at(1)), at(1));
        // One in the buffer: that one, whichever side and whatever the other.
        assert_eq!(furthest_read_marker(buf, gone_a.clone(), at(0)), at(0));
        assert_eq!(furthest_read_marker(buf, at(0), gone_a.clone()), at(0));
        assert_eq!(furthest_read_marker(buf, None, at(1)), at(1));
        assert_eq!(furthest_read_marker(buf, at(1), None), at(1));
        // Neither in the buffer: local, else incoming.
        assert_eq!(
            furthest_read_marker(buf, gone_a.clone(), gone_b.clone()),
            gone_a
        );
        assert_eq!(furthest_read_marker(buf, None, gone_b.clone()), gone_b);
        assert_eq!(furthest_read_marker(buf, None, None), None);

        // On a message dated ahead of the clock: last in the buffer, but it
        // places nothing, so an ordinary marker wins from either side.
        let mut fast = buf[2].message.clone();
        fast.time = river_core::SignedTime::new(river_core::SignedTime::now().secs() + 6 * 3600, 0)
            .unwrap();
        let fast = river_core::room_state::message::AuthorizedMessageV1::new(fast, &owner);
        let ahead = Some(fast.id());
        let mut buf = buf.clone();
        buf.push(fast);
        assert_eq!(furthest_read_marker(&buf, ahead.clone(), at(0)), at(0));
        assert_eq!(furthest_read_marker(&buf, at(0), ahead.clone()), at(0));
        assert_eq!(furthest_read_marker(&buf, None, ahead.clone()), ahead);
    }

    /// The real #801 sequence on a per-room load: the oldest generation's
    /// snapshot lands first, then the CURRENT delegate's authoritative copy.
    #[test]
    fn an_authoritative_copy_after_a_stale_snapshot_keeps_the_further_marker() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let me = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let (mut stale, ids) = test_room_with_messages(&owner, &me, 2, 4);
        stale.last_read_message_id = Some(ids[0].clone());
        let (mut current, _) = test_room_with_messages(&owner, &me, 4, 4);
        current.last_read_message_id = Some(ids[3].clone());

        for (first, second) in [
            (
                (stale.clone(), MergeAuthority::OlderSnapshot),
                (current.clone(), MergeAuthority::Authoritative),
            ),
            (
                (current, MergeAuthority::Authoritative),
                (stale, MergeAuthority::OlderSnapshot),
            ),
        ] {
            let mut local = empty_rooms_for_merge();
            let mut ranks = MergeRanks::default();
            for (room, authority) in [first, second] {
                let rank = if authority == MergeAuthority::OlderSnapshot {
                    3
                } else {
                    40
                };
                local
                    .merge_from_source(rooms_holding(vk, room), rank, authority, &mut ranks)
                    .expect("merge");
            }
            assert_eq!(local.map[&vk].last_read_message_id, Some(ids[3].clone()));
        }
    }

    /// The adopt branch in the other direction: the ADOPTED (newer) copy holds
    /// the further marker, so a regression to "always keep the local marker"
    /// fails here.
    #[test]
    fn adopting_a_newer_identity_takes_its_further_read_marker() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let (mut older, ids) =
            test_room_with_messages(&owner, &SigningKey::generate(&mut rng), 2, 4);
        older.last_read_message_id = Some(ids[0].clone());
        let new_identity = SigningKey::generate(&mut rng);
        let (mut newer, _) = test_room_with_messages(&owner, &new_identity, 4, 4);
        newer.last_read_message_id = Some(ids[3].clone());

        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        for (room, rank) in [(older, 3), (newer, 20)] {
            local
                .merge_from_source(
                    rooms_holding(vk, room),
                    rank,
                    MergeAuthority::OlderSnapshot,
                    &mut ranks,
                )
                .expect("merge");
        }
        let room = &local.map[&vk];
        assert_eq!(
            room.self_verifying_key(),
            Some(new_identity.verifying_key())
        );
        assert_eq!(room.last_read_message_id, Some(ids[3].clone()));
    }

    /// A marker that has left the merged buffer (evicted) places nothing, so it
    /// must not beat one that is still in it.
    #[test]
    fn a_read_marker_in_the_buffer_beats_one_that_is_not() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let me = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();

        let (mut stale, ids) = test_room_with_messages(&owner, &me, 2, 4);
        stale.last_read_message_id = Some(MessageId(freenet_scaffold::util::FastHash(42)));
        let (mut fresh, _) = test_room_with_messages(&owner, &me, 4, 4);
        fresh.last_read_message_id = Some(ids[1].clone());

        assert_eq!(
            merged_marker(vk, (stale.clone(), 3), (fresh.clone(), 20)),
            Some(ids[1].clone())
        );
        assert_eq!(
            merged_marker(vk, (fresh, 20), (stale, 3)),
            Some(ids[1].clone())
        );
    }

    /// The adopt branch (a newer generation carrying a different identity)
    /// replaces the room with the incoming copy. Read state is per device, not
    /// per identity, so the older copy's further marker must survive it.
    #[test]
    fn adopting_a_newer_identity_keeps_the_further_read_marker() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let old_identity = SigningKey::generate(&mut rng);
        let new_identity = SigningKey::generate(&mut rng);

        let (mut older, ids) = test_room_with_messages(&owner, &old_identity, 4, 4);
        older.last_read_message_id = Some(ids[3].clone());
        older.read_ahead.insert(ids[3].clone());
        let (mut newer, _) = test_room_with_messages(&owner, &new_identity, 2, 4);
        newer.last_read_message_id = Some(ids[0].clone());

        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        local
            .merge_from_source(
                rooms_holding(vk, older),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("older merge");
        local
            .merge_from_source(
                rooms_holding(vk, newer),
                20,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("newer merge");
        let room = &local.map[&vk];
        assert_eq!(
            room.self_verifying_key(),
            Some(new_identity.verifying_key()),
            "precondition: the adopt branch ran"
        );
        assert_eq!(room.last_read_message_id, Some(ids[3].clone()));
        assert!(room.read_ahead.contains(&ids[3]), "what was seen is kept");
    }

    /// freenet/river#591 — one room's merge failure must not drop the others.
    ///
    /// A bare `?` on the fallible per-room merge returned from the WHOLE
    /// function, so every room later in `other.map`'s arbitrary, unstable
    /// iteration order was silently never inserted. A room absent from the map is
    /// precisely where the freenet/river#527 rank check does not run, so the next
    /// legacy generation's copy would then be adopted unranked.
    ///
    /// This drives REAL merge failures rather than scanning the source: each
    /// failing room carries a configuration signed by somebody who is not its
    /// owner, so `ChatRoomStateV1::merge` rejects it.
    ///
    /// Two rooms fail deliberately, and the assertion is that BOTH are reported.
    /// That is what makes this deterministic: `other.map` is a `HashMap`, so any
    /// assertion of the form "a good room later in the order survived" is a coin
    /// flip on iteration order. An abort can only ever report the FIRST failure,
    /// whichever one that is, so counting them is order-independent.
    #[test]
    fn a_failing_room_does_not_prevent_the_others_from_merging() {
        fn forged(owner: VerifyingKey, version: u32) -> RoomData {
            let mut room = test_minimal_room_data(owner);
            // A member record attributed to the owner's invitation that the
            // owner did not sign: the merge fails on its signature. (A
            // configuration the owner did not sign is no longer offered at
            // all, freenet/river#703.)
            room.room_state.members.members.push(
                river_core::room_state::member::AuthorizedMember {
                    member: river_core::room_state::member::Member {
                        owner_member_id: owner.into(),
                        invited_by: owner.into(),
                        member_vk: SigningKey::from_bytes(&[version as u8; 32]).verifying_key(),
                    },
                    signature: ed25519_dalek::Signature::from_bytes(&[0; 64]),
                },
            );
            room
        }

        let bad_a = SigningKey::from_bytes(&[21u8; 32]).verifying_key();
        let bad_b = SigningKey::from_bytes(&[22u8; 32]).verifying_key();

        // Present already, so the merge takes the fallible already-present branch
        // rather than a vacant insert.
        let mut live = empty_rooms_for_merge();
        live.map.insert(bad_a, test_minimal_room_data(bad_a));
        live.map.insert(bad_b, test_minimal_room_data(bad_b));

        let mut incoming = empty_rooms_for_merge();
        incoming.map.insert(bad_a, forged(bad_a, 98));
        incoming.map.insert(bad_b, forged(bad_b, 99));

        let mut ranks = MergeRanks::default();
        let err = live
            .merge_from_source(incoming, 5, MergeAuthority::OlderSnapshot, &mut ranks)
            .expect_err("both rooms must fail to merge");

        assert_eq!(
            err.matches("merge room").count(),
            2,
            "the loop must continue past the first failure and report BOTH — an \
             abort reports only the first and silently drops every room later in \
             an arbitrary HashMap order (freenet/river#591). Got: {err}"
        );
        assert!(
            live.map.contains_key(&bad_a) && live.map.contains_key(&bad_b),
            "a room whose merge failed keeps its previous copy rather than vanishing"
        );
    }

    /// freenet/river#590 — a matching-identity merge must not discard the
    /// incoming copy's `invitation_secrets`.
    ///
    /// The non-adopt branch merged only `room_state`, so every other field was
    /// first-writer-wins regardless of rank — and probes dispatch
    /// oldest-generation-first, making the systematic winner the OLDEST copy.
    /// `invitation_secrets` is the field that loses DATA: it is the fallback for
    /// exactly the case where the owner-signed `encrypted_secrets` blob is
    /// unavailable, so a dropped version leaves those messages undecryptable for
    /// good, and `repopulate_secrets_from_state` cannot recover it (it reads the
    /// contract blob, which is what is missing).
    ///
    /// This was the only one of the three merge paths not unioning them — the
    /// adopt branch and the save-side `reconcile_room_present` both do, and both
    /// call them identity-INDEPENDENT recovery state.
    #[test]
    fn a_matching_identity_merge_unions_invitation_secrets() {
        let vk = SigningKey::from_bytes(&[41u8; 32]).verifying_key();

        // Oldest generation answers first, carrying no secrets.
        let mut live = rooms_holding(vk, test_minimal_room_data(vk));
        let mut ranks = MergeRanks::default();
        live.merge_from_source(
            rooms_holding(vk, test_minimal_room_data(vk)),
            5,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");
        assert!(live.map[&vk].invitation_secrets.is_empty());

        // A newer generation holds the invitation-carried secret for v3. Same
        // `self_sk`, so this takes the non-adopt branch.
        let mut newer = test_minimal_room_data(vk);
        newer.invitation_secrets.insert(3, [7u8; 32]);
        live.merge_from_source(
            rooms_holding(vk, newer),
            20,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");

        assert_eq!(
            live.map[&vk].invitation_secrets.get(&3),
            Some(&[7u8; 32]),
            "a secret version only the newer copy holds must survive — without it \
             a private-room member cannot decrypt messages sealed under it, and no \
             later path can recover it"
        );
    }

    /// The `self_nickname` half of the same fix, in both directions.
    ///
    /// The inversion here is not merely a lost improvement, it is destructive:
    /// `if room_data.self_nickname.is_none() { self_room_data.self_nickname =
    /// room_data.self_nickname; }` fires exactly when the incoming copy has NO
    /// nickname and assigns that `None` over the local one — so an older
    /// generation answering without a nickname would wipe the user's chosen name
    /// and drop them to a generated handle, which is the outcome the line exists
    /// to prevent. And it is the plausible edit: it is what copying the adopt
    /// branch's condition verbatim produces, nine lines up, reading almost
    /// identically.
    #[test]
    fn a_matching_identity_merge_takes_a_nickname_only_when_local_lacks_one() {
        let vk = SigningKey::from_bytes(&[43u8; 32]).verifying_key();

        // Local HAS a nickname, incoming has none → local must survive.
        let mut named = test_minimal_room_data(vk);
        named.self_nickname = Some("mine".to_string());
        let mut live = rooms_holding(vk, named);
        let mut ranks = MergeRanks::default();
        live.merge_from_source(
            rooms_holding(vk, test_minimal_room_data(vk)),
            5,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");
        assert_eq!(
            live.map[&vk].self_nickname.as_deref(),
            Some("mine"),
            "an incoming copy without a nickname must not wipe the local one"
        );

        // Local has NONE, incoming has one → take it.
        let mut live2 = rooms_holding(vk, test_minimal_room_data(vk));
        let mut theirs = test_minimal_room_data(vk);
        theirs.self_nickname = Some("theirs".to_string());
        let mut ranks2 = MergeRanks::default();
        live2
            .merge_from_source(
                rooms_holding(vk, theirs),
                5,
                MergeAuthority::OlderSnapshot,
                &mut ranks2,
            )
            .expect("merge must succeed");
        assert_eq!(
            live2.map[&vk].self_nickname.as_deref(),
            Some("theirs"),
            "a nickname the local copy lacks must be taken, or the member-info \
             heal falls back to a generated handle"
        );
    }

    /// The collision rule matches both sibling paths: the LOCAL copy wins, so an
    /// older generation answering later cannot overwrite a secret already held.
    #[test]
    fn a_matching_identity_merge_keeps_the_local_secret_on_collision() {
        let vk = SigningKey::from_bytes(&[42u8; 32]).verifying_key();
        let mut held = test_minimal_room_data(vk);
        held.invitation_secrets.insert(3, [1u8; 32]);
        let mut live = rooms_holding(vk, held);

        let mut other = test_minimal_room_data(vk);
        other.invitation_secrets.insert(3, [2u8; 32]);

        let mut ranks = MergeRanks::default();
        live.merge_from_source(
            rooms_holding(vk, other),
            5,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");

        assert_eq!(live.map[&vk].invitation_secrets.get(&3), Some(&[1u8; 32]));
    }

    /// freenet/river#590 — the merge must RECORD a resurrection, because the save
    /// path cannot infer one.
    ///
    /// `MergeRanks` is never persisted and `RoomSlot::Tombstone` carries no rank,
    /// so the ranked model stops at the session boundary. Without this record
    /// `reconcile_room_present` sees a delegate tombstone, answers
    /// `AbortAdoptLeave` and writes nothing — the room lives in memory for one
    /// session and stays tombstoned on the delegate for good, which is #590's
    /// symptom with an extra session in front of it.
    #[test]
    fn a_resurrection_is_recorded_for_the_save_path() {
        let vk = SigningKey::from_bytes(&[51u8; 32]).verifying_key();
        let mut live = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();

        // An older generation tombstones it while the map is empty.
        let mut older = empty_rooms_for_merge();
        older.removed_rooms.insert(vk);
        live.merge_from_source(older, 3, MergeAuthority::OlderSnapshot, &mut ranks)
            .expect("merge must succeed");
        assert!(
            ranks.resurrected.is_empty(),
            "a plain tombstone is not a resurrection"
        );

        // A newer generation still holds it.
        live.merge_from_source(
            rooms_holding(vk, test_minimal_room_data(vk)),
            20,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");

        assert!(live.map.contains_key(&vk));
        assert!(
            ranks.resurrected.contains(&vk.to_bytes()),
            "the merge must record the resurrection, or the save path aborts on \
             the delegate's tombstone and the room is lost after this session"
        );
    }

    /// A room that was never tombstoned is not a resurrection — the record must
    /// not fire for an ordinary insert, or every load would mark every room
    /// rejoined and defeat the round-9 remote-leave guard entirely.
    #[test]
    fn an_ordinary_insert_is_not_recorded_as_a_resurrection() {
        let vk = SigningKey::from_bytes(&[52u8; 32]).verifying_key();
        let mut live = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        live.merge_from_source(
            rooms_holding(vk, test_minimal_room_data(vk)),
            20,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");
        assert!(live.map.contains_key(&vk));
        assert!(ranks.resurrected.is_empty());
    }

    /// freenet/river#590 — the rank an authority carries.
    ///
    /// `Authoritative` must map to `SOURCE_RANK_AUTHORITATIVE`, NOT to the raw
    /// `source_rank`. `rank_for`'s own doc warns against "tidying" the two scales
    /// together; this is what makes that warning enforceable. Collapsing it is
    /// observable — an authoritative tombstone at a low `source_rank` stops
    /// evicting a live room whose identity rank is higher.
    #[test]
    fn an_authoritative_source_ranks_above_every_generation() {
        assert_eq!(
            MergeAuthority::Authoritative.rank_for(3),
            SOURCE_RANK_AUTHORITATIVE,
            "an authoritative source must not carry the raw generation number"
        );
        assert_eq!(
            MergeAuthority::Authoritative.rank_for(SOURCE_RANK_AUTHORITATIVE),
            SOURCE_RANK_AUTHORITATIVE
        );
        assert_eq!(
            MergeAuthority::OlderSnapshot.rank_for(3),
            3,
            "an older snapshot carries its own generation number"
        );
        assert_eq!(MergeAuthority::OlderSnapshot.rank_for(0), 0);
    }

    /// freenet/river#590 — an in-session leave must not be DOWNGRADED by a
    /// source that agrees with it.
    ///
    /// `leave_room` records a tombstone with no rank, which
    /// `presence_survives_tombstone` reads as `SOURCE_RANK_AUTHORITATIVE`. If a
    /// legacy generation then answers with a tombstone for the same room —
    /// AGREEING with the leave — a naive `or_insert(incoming_rank)` stamps that
    /// generation's number over the unranked entry, and a higher-ranked `Present`
    /// from a later generation resurrects the room, which the re-save persists.
    ///
    /// The inversion is the point: it takes a source that CONFIRMS the leave to
    /// unlock it.
    #[test]
    fn an_in_session_leave_is_not_downgraded_by_a_legacy_tombstone() {
        let vk = SigningKey::from_bytes(&[31u8; 32]).verifying_key();
        let mut live = rooms_holding(vk, test_minimal_room_data(vk));
        let mut ranks = MergeRanks::default();

        // The user leaves. No tombstone rank recorded — implicitly authoritative.
        live.leave_room(vk);
        assert!(live.removed_rooms.contains(&vk));
        assert!(!ranks.tombstone.contains_key(&vk.to_bytes()));

        // A legacy generation AGREES the room is gone.
        let mut agreeing = empty_rooms_for_merge();
        agreeing.removed_rooms.insert(vk);
        live.merge_from_source(agreeing, 3, MergeAuthority::OlderSnapshot, &mut ranks)
            .expect("merge must succeed");

        // A newer generation still holds it. It must NOT come back.
        live.merge_from_source(
            rooms_holding(vk, test_minimal_room_data(vk)),
            20,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");

        assert!(
            !live.map.contains_key(&vk),
            "a leave the user just performed must survive the whole fan-out, even \
             when an older generation confirms it first"
        );
        assert!(live.removed_rooms.contains(&vk));
    }

    /// freenet/river#590, PROBE-B — the interleaving that probe order makes the
    /// LIKELY one, and that a "is it in the map right now" guard cannot see.
    ///
    /// `fire_legacy_migration_request` dispatched `LEGACY_DELEGATES.iter()` in
    /// file order, oldest generation first, until freenet/river#809 (newest
    /// first since), so the OLDEST generation usually answered while the map
    /// was still empty. The interleaving stays possible on any order. Its stale tombstone lands
    /// unopposed; the newest generation's `Present` then arrives and is skipped
    /// by the tombstone check; and the re-save writes `room:R = Tombstone` to the
    /// current delegate, taking `self_sk` with it.
    ///
    /// Ranking the tombstone is what fixes it: a strictly newer generation's
    /// `Present` overrides an older generation's absence.
    #[test]
    fn a_newer_generations_presence_overrides_an_older_generations_tombstone() {
        let vk = SigningKey::from_bytes(&[11u8; 32]).verifying_key();
        let mut live = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();

        // Oldest generation answers first, map still empty.
        let mut oldest = empty_rooms_for_merge();
        oldest.removed_rooms.insert(vk);
        live.merge_from_source(oldest, 0, MergeAuthority::OlderSnapshot, &mut ranks)
            .expect("merge must succeed");
        assert!(
            live.removed_rooms.contains(&vk),
            "the stale leave is recorded"
        );

        // A strictly newer generation says the room is present.
        live.merge_from_source(
            rooms_holding(vk, test_minimal_room_data(vk)),
            20,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");

        assert!(
            live.map.contains_key(&vk),
            "a newer generation's Present must override an older one's tombstone"
        );
        assert!(
            !live.removed_rooms.contains(&vk),
            "and clear the tombstone, or the re-save writes it to the current delegate"
        );
    }

    /// freenet/river#590, PROBE-A — the mirror image. An OLDER generation's
    /// tombstone must not undo a room a NEWER generation already supplied.
    ///
    /// Both sources are legacy, so an authority check alone cannot separate
    /// them; the ranks must.
    #[test]
    fn an_older_generations_tombstone_cannot_evict_a_newer_generations_room() {
        let vk = SigningKey::from_bytes(&[12u8; 32]).verifying_key();
        let mut live = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();

        live.merge_from_source(
            rooms_holding(vk, test_minimal_room_data(vk)),
            20,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");

        let mut older = empty_rooms_for_merge();
        older.removed_rooms.insert(vk);
        live.merge_from_source(older, 5, MergeAuthority::OlderSnapshot, &mut ranks)
            .expect("merge must succeed");

        assert!(
            live.map.contains_key(&vk),
            "an older generation's tombstone must not evict a newer copy"
        );
        assert!(!live.removed_rooms.contains(&vk));
    }

    /// ...but a NEWER generation's tombstone still removes an older generation's
    /// room. The ranking is symmetric; only the direction of time decides.
    #[test]
    fn a_newer_generations_tombstone_still_removes_an_older_generations_room() {
        let vk = SigningKey::from_bytes(&[13u8; 32]).verifying_key();
        let mut live = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();

        live.merge_from_source(
            rooms_holding(vk, test_minimal_room_data(vk)),
            5,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        )
        .expect("merge must succeed");

        let mut newer = empty_rooms_for_merge();
        newer.removed_rooms.insert(vk);
        live.merge_from_source(newer, 20, MergeAuthority::OlderSnapshot, &mut ranks)
            .expect("merge must succeed");

        assert!(
            !live.map.contains_key(&vk),
            "a newer generation's leave must still take effect"
        );
        assert!(live.removed_rooms.contains(&vk));
    }

    /// The other half of #590: the guard is scoped to rooms the live set HOLDS.
    /// A legacy tombstone for a room nobody has an opinion about is still
    /// honoured, so "a room the user left stays left" survives.
    #[test]
    fn a_legacy_tombstone_still_applies_to_a_room_the_live_set_lacks() {
        let vk = SigningKey::from_bytes(&[8u8; 32]).verifying_key();
        let mut live = empty_rooms_for_merge();

        let mut stale = empty_rooms_for_merge();
        stale.removed_rooms.insert(vk);

        let mut ranks = MergeRanks::default();
        live.merge_from_source(stale, 3, MergeAuthority::OlderSnapshot, &mut ranks)
            .expect("merge must succeed");

        assert!(
            live.removed_rooms.contains(&vk),
            "with nothing live to protect, the leave is still recorded"
        );
    }

    /// An AUTHORITATIVE source — the current delegate, or an explicit in-session
    /// action — keeps its removal power. The fix is one-directional.
    #[test]
    fn an_authoritative_tombstone_still_removes_a_live_room() {
        let vk = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
        let mut live = rooms_holding(vk, test_minimal_room_data(vk));

        let mut current = empty_rooms_for_merge();
        current.removed_rooms.insert(vk);

        let mut ranks = MergeRanks::default();
        // Seed an identity rank ABOVE the source_rank we pass. Without this the
        // live room has no recorded rank, the comparison never happens, and the
        // test cannot prove what it claims: that the AUTHORITY, not the number,
        // grants removal power. With `ranks.identity[R] = 5` and `source_rank =
        // 3`, a `rank_for` that returned the raw number would give `3 <= 5` and
        // skip the tombstone.
        ranks.identity.insert(vk.to_bytes(), 5);
        live.merge_from_source(current, 3, MergeAuthority::Authoritative, &mut ranks)
            .expect("merge must succeed");

        assert!(
            !live.map.contains_key(&vk),
            "the current delegate's tombstone must still remove the room"
        );
    }

    #[test]
    fn resolve_identity_conflict_prefers_a_strictly_newer_source() {
        assert_eq!(
            resolve_identity_conflict(5, 20),
            IdentityChoice::AdoptIncoming,
            "a newer delegate generation must win"
        );
        assert_eq!(
            resolve_identity_conflict(20, 5),
            IdentityChoice::KeepLocal,
            "an older delegate generation must lose"
        );
        assert_eq!(
            resolve_identity_conflict(7, 7),
            IdentityChoice::KeepLocal,
            "same source can't be ordered — keep local (the #414 stale-load race)"
        );
        assert_eq!(
            resolve_identity_conflict(SOURCE_RANK_AUTHORITATIVE, 999),
            IdentityChoice::KeepLocal,
            "a deliberate identity choice outranks every delegate generation (#414)"
        );
    }

    /// THE #527 REGRESSION. Ivvor's case: an old delegate generation answers
    /// first and seeds the room with a years-old identity; the current
    /// generation's copy arrives second carrying the identity the user
    /// actually uses. Before the fix the second was dropped as "conflicting"
    /// and the user was rolled back.
    #[test]
    fn a_later_arriving_newer_generation_corrects_an_older_one_that_answered_first() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let old_identity = SigningKey::generate(&mut rng);
        let current_identity = SigningKey::generate(&mut rng);
        assert_ne!(old_identity.to_bytes(), current_identity.to_bytes());

        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();

        // The oldest generation (rank 3) answers first.
        local
            .merge_from_source(
                rooms_holding(vk, make_rejoin_test_room(&owner, &old_identity, true)),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("first merge");
        assert_eq!(
            local
                .map
                .get(&vk)
                .unwrap()
                .self_sk
                .as_ref()
                .map(|k| k.to_bytes()),
            Some(old_identity.to_bytes()),
            "precondition: the first responder seeds the room"
        );

        // The current delegate (rank 30) answers second.
        local
            .merge_from_source(
                rooms_holding(vk, make_rejoin_test_room(&owner, &current_identity, true)),
                30,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("second merge");

        assert_eq!(
            local
                .map
                .get(&vk)
                .unwrap()
                .self_sk
                .as_ref()
                .map(|k| k.to_bytes()),
            Some(current_identity.to_bytes()),
            "the newer delegate generation must correct the identity the older one \
             seeded — arrival order must not decide (freenet/river#527)"
        );
    }

    /// The same two copies in the opposite arrival order must reach the SAME
    /// result. Without this, the fix would merely move the race rather than
    /// remove it.
    ///
    /// SCOPE: this certifies IDENTITY convergence only. Room STATE is not
    /// order-independent — the adopt path folds the loser's state in, but the
    /// keep-local path still discards the incoming copy's state wholesale. That
    /// asymmetry pre-dates this fix (both orderings discarded it before), and
    /// closing it means merging state across an identity conflict in the other
    /// direction too, which is a behaviour change deserving its own review
    /// rather than a rider on this one. Do not read these tests as a state
    /// convergence guarantee.
    #[test]
    fn identity_resolution_is_independent_of_arrival_order() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let old_identity = SigningKey::generate(&mut rng);
        let current_identity = SigningKey::generate(&mut rng);

        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();

        // Newest first this time.
        local
            .merge_from_source(
                rooms_holding(vk, make_rejoin_test_room(&owner, &current_identity, true)),
                30,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("first merge");
        local
            .merge_from_source(
                rooms_holding(vk, make_rejoin_test_room(&owner, &old_identity, true)),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("second merge");

        assert_eq!(
            local
                .map
                .get(&vk)
                .unwrap()
                .self_sk
                .as_ref()
                .map(|k| k.to_bytes()),
            Some(current_identity.to_bytes()),
            "an older generation arriving later must not overwrite a newer one"
        );
    }

    /// A deliberate identity choice (import / invitation-accept) is recorded as
    /// authoritative and must survive a load from ANY delegate generation —
    /// this is the freenet/river#414 guarantee, which the #527 fix must not
    /// weaken now that merge is able to adopt an incoming identity.
    #[test]
    fn an_authoritative_identity_is_not_overwritten_by_any_generation() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let imported = SigningKey::generate(&mut rng);
        let from_delegate = SigningKey::generate(&mut rng);

        let mut local = rooms_holding(vk, make_rejoin_test_room(&owner, &imported, true));
        let mut ranks = MergeRanks::default();
        ranks
            .identity
            .insert(vk.to_bytes(), SOURCE_RANK_AUTHORITATIVE);

        local
            .merge_from_source(
                rooms_holding(vk, make_rejoin_test_room(&owner, &from_delegate, true)),
                u32::MAX - 1,
                MergeAuthority::Authoritative,
                &mut ranks,
            )
            .expect("merge");

        assert_eq!(
            local
                .map
                .get(&vk)
                .unwrap()
                .self_sk
                .as_ref()
                .map(|k| k.to_bytes()),
            Some(imported.to_bytes()),
            "an explicitly-chosen identity must outrank every delegate generation (#414)"
        );
    }

    /// A room already in memory with NO recorded provenance was created or
    /// imported in-session. It must be treated as authoritative, never
    /// downgraded to a loading source's rank — otherwise the next delegate
    /// response could overwrite a room the user just made.
    #[test]
    fn unknown_provenance_is_treated_as_authoritative_and_never_downgraded() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let in_session = SigningKey::generate(&mut rng);
        let from_delegate = SigningKey::generate(&mut rng);

        let mut local = rooms_holding(vk, make_rejoin_test_room(&owner, &in_session, true));
        // Deliberately EMPTY: nothing recorded this room's source.
        let mut ranks = MergeRanks::default();

        local
            .merge_from_source(
                rooms_holding(vk, make_rejoin_test_room(&owner, &from_delegate, true)),
                30,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("merge");

        assert_eq!(
            local
                .map
                .get(&vk)
                .unwrap()
                .self_sk
                .as_ref()
                .map(|k| k.to_bytes()),
            Some(in_session.to_bytes()),
            "a room with no recorded source must not be overwritten by a load"
        );
        assert!(
            !ranks.identity.contains_key(&vk.to_bytes()),
            "and it must not be stamped with the loading source's rank, which would \
             make it overwritable by the next response"
        );
    }

    /// Adopting a newer identity must not cost messages the older copy had:
    /// the local state is folded into the incoming copy before it replaces it.
    #[test]
    fn adopting_a_newer_identity_keeps_the_older_copys_messages() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let old_identity = SigningKey::generate(&mut rng);
        let current_identity = SigningKey::generate(&mut rng);

        // The old-generation copy carries a message the newer copy lacks.
        let mut old_room = make_rejoin_test_room(&owner, &old_identity, true);
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: vk.into(),
                author: old_identity.verifying_key().into(),
                time: get_current_system_time().into(),
                content: RoomMessageBody::public("only in the old copy".to_string()),
            },
            &old_identity,
        );
        old_room
            .room_state
            .recent_messages
            .messages
            .push(msg.clone());

        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        local
            .merge_from_source(
                rooms_holding(vk, old_room),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("old generation merge");
        local
            .merge_from_source(
                rooms_holding(vk, make_rejoin_test_room(&owner, &current_identity, true)),
                30,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("newer generation merge");

        let merged = local.map.get(&vk).unwrap();
        assert_eq!(
            merged.self_sk.as_ref().map(|k| k.to_bytes()),
            Some(current_identity.to_bytes()),
            "identity comes from the newer generation"
        );
        assert!(
            merged.room_state.recent_messages.messages.contains(&msg),
            "…but the older copy's messages are folded in, not discarded"
        );
    }

    /// Adopting a newer identity must not drop invitation-carried room secrets
    /// the older copy held: they are DECRYPTED per-version secrets, so they are
    /// identity-independent, and losing one leaves a private-room member unable
    /// to decrypt messages sealed under that version. Mirrors the save-side rule
    /// pinned by `chat_delegate::reconcile_room_present_unions_invitation_secrets`.
    #[test]
    fn adopting_a_newer_identity_unions_invitation_secrets() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let old_identity = SigningKey::generate(&mut rng);
        let current_identity = SigningKey::generate(&mut rng);

        // The OLD generation holds v0 and v1; the newer holds v1 (different
        // bytes) and v2.
        let mut old_room = make_rejoin_test_room(&owner, &old_identity, true);
        old_room.invitation_secrets.insert(0, [10u8; 32]);
        old_room.invitation_secrets.insert(1, [11u8; 32]);
        let mut new_room = make_rejoin_test_room(&owner, &current_identity, true);
        new_room.invitation_secrets.insert(1, [99u8; 32]);
        new_room.invitation_secrets.insert(2, [22u8; 32]);

        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        local
            .merge_from_source(
                rooms_holding(vk, old_room),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("old generation merge");
        local
            .merge_from_source(
                rooms_holding(vk, new_room),
                30,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("newer generation merge");

        let merged = local.map.get(&vk).unwrap();
        assert_eq!(
            merged.invitation_secrets.get(&0),
            Some(&[10u8; 32]),
            "a version only the older copy had must survive the adopt"
        );
        assert_eq!(
            merged.invitation_secrets.get(&1),
            Some(&[99u8; 32]),
            "on collision the adopted (newer) copy wins"
        );
        assert_eq!(
            merged.invitation_secrets.get(&2),
            Some(&[22u8; 32]),
            "the adopted copy's own versions are kept"
        );
    }

    /// The DM purges a device signed are the device's record, not the
    /// identity's: whichever copy's identity wins a room merge, the purges
    /// either copy recorded survive it (the adopt branch and the same-identity
    /// branch both union them).
    #[test]
    fn merging_rooms_unions_own_purges_in_both_branches() {
        use river_core::room_state::direct_messages::PurgeToken;
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let old_identity = SigningKey::generate(&mut rng);
        let new_identity = SigningKey::generate(&mut rng);
        let (me_old, me_new) = (
            MemberId::from(old_identity.verifying_key()),
            MemberId::from(new_identity.verifying_key()),
        );

        // Adopt branch: a newer identity replaces the older copy.
        let mut old_room = make_rejoin_test_room(&owner, &old_identity, true);
        old_room.own_purges.record(me_old, [PurgeToken([1; 16])]);
        let mut new_room = make_rejoin_test_room(&owner, &new_identity, true);
        new_room.own_purges.record(me_new, [PurgeToken([2; 16])]);
        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        local
            .merge_from_source(
                rooms_holding(vk, old_room),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("old generation merge");
        local
            .merge_from_source(
                rooms_holding(vk, new_room),
                30,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("newer generation merge");
        assert_eq!(
            local.map.get(&vk).unwrap().own_purges.purged,
            vec![(me_old, PurgeToken([1; 16])), (me_new, PurgeToken([2; 16]))]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>(),
            "the adopt branch unions the purges of both copies"
        );

        // Same-identity branch: a third copy under the winning identity.
        let mut third = make_rejoin_test_room(&owner, &new_identity, true);
        third.own_purges.record(me_new, [PurgeToken([3; 16])]);
        local
            .merge_from_source(
                rooms_holding(vk, third),
                30,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("same-identity merge");
        let tokens: std::collections::BTreeSet<_> = local
            .map
            .get(&vk)
            .unwrap()
            .own_purges
            .purged
            .iter()
            .map(|(_, t)| *t)
            .collect();
        assert_eq!(
            tokens,
            [
                PurgeToken([1; 16]),
                PurgeToken([2; 16]),
                PurgeToken([3; 16])
            ]
            .into_iter()
            .collect(),
            "the same-identity branch keeps what was recorded and adds the incoming copy's"
        );
    }

    /// Adopting a newer identity REPLACES the local `RoomData` wholesale, so
    /// every field not explicitly carried over is silently discarded. That is
    /// how the `invitation_secrets` loss got in — caught in review, not by a
    /// test, and only because someone happened to look.
    ///
    /// This destructures `RoomData` exhaustively, so ADDING A FIELD BREAKS THE
    /// BUILD here and forces a decision about what the adopt path should do
    /// with it. The disposition of each existing field is recorded below.
    ///
    /// If you are here because you added a field: decide which group it joins,
    /// add it to that group, and if it belongs in "must be carried over" then
    /// also update the adopt path in `merge_from_source`.
    #[test]
    fn adopt_path_accounts_for_every_room_data_field() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let self_sk = SigningKey::generate(&mut rng);
        let room = make_rejoin_test_room(&owner, &self_sk, true);

        let RoomData {
            // --- Identity and its derived state: correctly taken from the
            // ADOPTED copy. Using the local values would defeat the adopt.
            owner_vk: _,
            self_sk: _,
            self_vk: _,
            contract_key: _,
            self_authorized_member: _,
            invite_chain: _,
            self_member_info: _,

            // --- Must be carried over from the local copy (identity-independent
            // state the older generation may hold and the newer may not).
            // All are handled in the adopt path.
            room_state: _,         // CRDT-merged, so the older copy's messages survive
            invitation_secrets: _, // unioned; adopted copy wins on collision
            self_nickname: _,      // local kept when the adopted copy has none
            last_read_message_id: _, // NOT carried over: furthest of local and adopted wins (#801)
            own_purges: _,         // unioned
            read_ahead: _,         // unioned (`#[serde(skip)]`, but nothing rebuilds it)

            // --- `#[serde(skip)]`: not persisted, so the local values are
            // runtime-only and are rebuilt after the merge —
            // `repopulate_secrets_from_state` for the secret trio, and the
            // signing-key migration re-derives `key_migrated_to_delegate`.
            secrets: _,
            current_secret_version: _,
            last_secret_rotation: _,
            key_migrated_to_delegate: _,

            // --- Deliberately taken from the adopted copy; losing the local
            // value is self-correcting.
            previous_contract_key: _, // re-derived by regenerate_contract_key
            rekey_merge: _, // re-key merge marker; the adopted (newer) copy knows it (#769)
        } = room;
    }

    /// A FAILING fold must leave the room exactly as it was.
    ///
    /// `ChatRoomStateV1::merge` is genuinely fallible — a record whose
    /// signature does not verify, a work bound exceeded. An earlier version of the
    /// adopt path did `map.remove()` FIRST and merged second, so any such Err
    /// propagated out with the room already gone from the map: it vanished from
    /// the UI, every room later in the iteration was dropped from that pass,
    /// and if that pass was the one that re-saved to the current delegate, the
    /// room was never written there and legacy is never probed again — a
    /// permanently stranded room, on the exact path this fix exists to protect.
    ///
    /// Here the local copy carries a member record, attributed to the
    /// owner's invitation, whose signature does not verify, which is what
    /// makes the fold of the newer copy fail.
    #[test]
    fn a_failing_fold_leaves_the_existing_room_untouched() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let old_identity = SigningKey::generate(&mut rng);
        let current_identity = SigningKey::generate(&mut rng);

        // Local copy: an ordinary PUBLIC room with a public message.
        let mut old_room = make_rejoin_test_room(&owner, &old_identity, true);
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: vk.into(),
                author: vk.into(),
                time: get_current_system_time().into(),
                content: RoomMessageBody::public("public message".to_string()),
            },
            &owner,
        );
        old_room.room_state.recent_messages.messages.push(msg);
        // A member record attributed to the owner's invitation but not
        // signed by the owner.
        let forged_member = SigningKey::generate(&mut rng);
        old_room.room_state.members.members.push(
            river_core::room_state::member::AuthorizedMember {
                member: river_core::room_state::member::Member {
                    owner_member_id: vk.into(),
                    invited_by: vk.into(),
                    member_vk: forged_member.verifying_key(),
                },
                signature: ed25519_dalek::Signature::from_bytes(&[0; 64]),
            },
        );

        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        local
            .merge_from_source(
                rooms_holding(vk, old_room),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("seeding the local copy must succeed");
        assert!(local.map.contains_key(&vk), "precondition: room is present");

        // Folding the newer copy merges the local copy's forged member record
        // into it, and the record's signature check fails the fold. (Earlier
        // fixtures used a public message in a room flipped to private, then a
        // forged ban; since freenet/river#703 both are dropped rather than
        // failing the merge.) An earlier version of this test used an
        // ordinary public room, where the fold SUCCEEDS, and it therefore
        // passed even with the map mutated before the merge, i.e. it was
        // vacuous for the bug it exists to catch.
        let newer = make_rejoin_test_room(&owner, &current_identity, true);
        let result = local.merge_from_source(
            rooms_holding(vk, newer),
            30,
            MergeAuthority::OlderSnapshot,
            &mut ranks,
        );

        // PREMISE CHECK: if this ever stops erroring the assertions below go
        // vacuous, so fail loudly rather than silently guarding nothing.
        assert!(
            result.is_err(),
            "fixture must actually make the fold FAIL, or this test cannot \
             detect a map mutated before the merge"
        );

        // THE INVARIANT: a failed fold must leave the room exactly as it was.
        assert!(
            local.map.contains_key(&vk),
            "a failed adopt must NOT delete the room — it vanishes from the UI \
             and, if this pass is the one that re-saves, is stranded for good"
        );
        assert_eq!(
            local
                .map
                .get(&vk)
                .unwrap()
                .self_sk
                .as_ref()
                .map(|k| k.to_bytes()),
            Some(old_identity.to_bytes()),
            "and it must still hold the identity it had before the failed adopt"
        );
    }

    /// The pairwise decision must still hold with MORE than two generations
    /// answering, in any order — the real fan-out probes ~26 of them.
    #[test]
    fn the_newest_of_several_generations_wins_regardless_of_order() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let id_old = SigningKey::generate(&mut rng);
        let id_mid = SigningKey::generate(&mut rng);
        let id_new = SigningKey::generate(&mut rng);

        // Deliberately interleaved: newest in the middle, oldest last.
        let arrivals = [(12u32, &id_mid), (30u32, &id_new), (3u32, &id_old)];

        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        for (rank, sk) in arrivals {
            local
                .merge_from_source(
                    rooms_holding(vk, make_rejoin_test_room(&owner, sk, true)),
                    rank,
                    MergeAuthority::Authoritative,
                    &mut ranks,
                )
                .expect("merge");
        }

        assert_eq!(
            local
                .map
                .get(&vk)
                .unwrap()
                .self_sk
                .as_ref()
                .map(|k| k.to_bytes()),
            Some(id_new.to_bytes()),
            "the newest generation must win across three sources in any order"
        );
        assert_eq!(
            ranks.identity.get(&vk.to_bytes()),
            Some(&30),
            "and the recorded provenance must be the highest rank seen, so a \
             later older response still loses"
        );
    }

    /// The chosen nickname must survive an adopt when the newer copy has none,
    /// and must NOT override one the newer copy does carry.
    ///
    /// `self_nickname` is `None` for imported rooms and for rooms joined before
    /// the field existed — i.e. exactly the long-lived rooms a legacy fan-out
    /// turns up — so adopting such a copy would silently drop the user's chosen
    /// name and leave the member-info heal to invent a generated handle. Same
    /// class as the `invitation_secrets` loss, which got a fix AND a test; this
    /// one had only a fix, so the three lines could be deleted with CI green.
    #[test]
    fn adopting_a_newer_identity_keeps_a_nickname_the_newer_copy_lacks() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let old_identity = SigningKey::generate(&mut rng);
        let current_identity = SigningKey::generate(&mut rng);

        // Case 1: newer copy has no nickname — the local one must survive.
        let mut old_room = make_rejoin_test_room(&owner, &old_identity, true);
        old_room.self_nickname = Some("UserPicked".to_string());
        let mut newer = make_rejoin_test_room(&owner, &current_identity, true);
        newer.self_nickname = None;

        let mut local = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        local
            .merge_from_source(
                rooms_holding(vk, old_room),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("seed");
        local
            .merge_from_source(
                rooms_holding(vk, newer),
                30,
                MergeAuthority::OlderSnapshot,
                &mut ranks,
            )
            .expect("adopt");
        assert_eq!(
            local.map.get(&vk).unwrap().self_nickname.as_deref(),
            Some("UserPicked"),
            "a nickname the adopted copy lacks must be carried forward"
        );

        // Case 2: the newer copy's own choice wins.
        let mut old_room2 = make_rejoin_test_room(&owner, &old_identity, true);
        old_room2.self_nickname = Some("Stale".to_string());
        let mut newer2 = make_rejoin_test_room(&owner, &current_identity, true);
        newer2.self_nickname = Some("Current".to_string());

        let mut local2 = empty_rooms_for_merge();
        let mut ranks2 = MergeRanks::default();
        local2
            .merge_from_source(
                rooms_holding(vk, old_room2),
                3,
                MergeAuthority::OlderSnapshot,
                &mut ranks2,
            )
            .expect("seed");
        local2
            .merge_from_source(
                rooms_holding(vk, newer2),
                30,
                MergeAuthority::OlderSnapshot,
                &mut ranks2,
            )
            .expect("adopt");
        assert_eq!(
            local2.map.get(&vk).unwrap().self_nickname.as_deref(),
            Some("Current"),
            "the adopted copy's own nickname must not be overwritten by the older one"
        );
    }

    /// `merge` (the single-source wrapper) must keep its historical
    /// keep-local-on-conflict behaviour. It has no production callers left —
    /// every load goes through `merge_from_source` — but it is the documented
    /// single-source semantics and several tests pin behaviour through it.
    #[test]
    fn single_source_merge_still_keeps_local_on_conflict() {
        let mut rng = rand::thread_rng();
        let owner = SigningKey::generate(&mut rng);
        let vk = owner.verifying_key();
        let local_sk = SigningKey::generate(&mut rng);
        let incoming_sk = SigningKey::generate(&mut rng);

        let mut local = rooms_holding(vk, make_rejoin_test_room(&owner, &local_sk, true));
        local
            .merge(rooms_holding(
                vk,
                make_rejoin_test_room(&owner, &incoming_sk, true),
            ))
            .expect("merge");

        assert_eq!(
            local
                .map
                .get(&vk)
                .unwrap()
                .self_sk
                .as_ref()
                .map(|k| k.to_bytes()),
            Some(local_sk.to_bytes()),
            "plain merge must be unchanged: local identity wins"
        );
    }

    #[test]
    fn record_identity_source_takes_the_highest_rank_seen() {
        let vk = vk_from_seed(1);
        let mut ranks = MergeRanks::default();

        record_identity_source(&mut ranks.identity, &vk, 5, true);
        assert_eq!(ranks.identity.get(&vk.to_bytes()), Some(&5));

        // A newer source upgrades it.
        record_identity_source(&mut ranks.identity, &vk, 12, false);
        assert_eq!(ranks.identity.get(&vk.to_bytes()), Some(&12));

        // An older source must NOT downgrade it — otherwise a late old-generation
        // response would re-open the room to being overwritten.
        record_identity_source(&mut ranks.identity, &vk, 2, false);
        assert_eq!(
            ranks.identity.get(&vk.to_bytes()),
            Some(&12),
            "an older source must never lower a room's recorded provenance"
        );
    }

    #[test]
    fn test_build_rejoin_delta_returns_none_when_member_present() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        let (members, info) = room.build_rejoin_delta();
        assert!(members.is_none());
        assert!(info.is_none());
    }

    #[test]
    fn test_build_rejoin_delta_returns_none_for_owner() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);

        // Owner as self_sk, not in members list (owner is never explicitly listed)
        let mut room = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        room.self_authorized_member = None;
        let (members, info) = room.build_rejoin_delta();
        assert!(members.is_none());
        assert!(info.is_none());
    }

    #[test]
    fn test_build_rejoin_delta_returns_none_without_credentials() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, false);
        room.self_authorized_member = None;
        let (members, info) = room.build_rejoin_delta();
        assert!(members.is_none());
        assert!(info.is_none());
    }

    #[test]
    fn test_build_rejoin_delta_constructs_delta_when_pruned() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();

        // Member NOT in members list but has stored credentials
        let room = make_rejoin_test_room(&owner_sk, &invitee_sk, false);
        let (members, info) = room.build_rejoin_delta();

        let members = members.expect("should have members delta");
        assert_eq!(members.added().len(), 1);
        assert_eq!(members.added()[0].member.member_vk, invitee_vk);

        let info = info.expect("should have member_info delta");
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].member_info.member_id, MemberId::from(&invitee_vk));
    }

    #[test]
    fn build_rejoin_delta_uses_self_nickname_when_no_stored_member_info() {
        // A pruned member with no `self_member_info` but a recorded
        // `self_nickname` must re-add themselves under THAT nickname, not a
        // generic placeholder.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, false);
        room.self_member_info = None;
        room.self_nickname = Some("UserPicked".to_string());

        let (members, member_info) = room.build_rejoin_delta();
        assert!(members.is_some(), "pruned member must get a members delta");
        let member_info = member_info.expect("public room must produce member_info");
        let nickname =
            crate::util::ecies::unseal_bytes(&member_info[0].member_info.preferred_nickname, None)
                .expect("public-sealed nickname must unseal");
        assert_eq!(nickname, b"UserPicked");
    }

    #[test]
    fn build_rejoin_delta_private_room_seals_self_nickname() {
        // Private-room rejoin must Private-seal `self_nickname` with the
        // room secret — never publish it as plaintext.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_id: MemberId = owner_sk.verifying_key().into();

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        room.self_member_info = None;
        room.self_nickname = Some("UserPicked".to_string());
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        // Treat the member as pruned: drop them from the members list but
        // keep the credentials needed to re-add.
        room.room_state.members.members.clear();
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: member_sk.verifying_key(),
        };
        room.self_authorized_member = Some(AuthorizedMember::new(member, &owner_sk));

        let (members, member_info) = room.build_rejoin_delta();
        assert!(members.is_some(), "pruned member must get a members delta");
        let member_info = member_info.expect("secret available → member_info sealed");
        assert!(
            matches!(
                member_info[0].member_info.preferred_nickname,
                SealedBytes::Private { .. }
            ),
            "private-room rejoin nickname must be Private-sealed, never plaintext"
        );
        let nickname = crate::util::ecies::unseal_bytes(
            &member_info[0].member_info.preferred_nickname,
            Some(&v0_secret),
        )
        .expect("sealed nickname must decrypt");
        assert_eq!(nickname, b"UserPicked");
    }

    #[test]
    fn build_rejoin_delta_private_room_defers_member_info_without_secret() {
        // Private room, member pruned, but the room secret is not available
        // locally to seal the nickname. The members delta must still re-add
        // the member, but member_info is deferred (None) rather than leaking
        // a plaintext nickname — the GET-path self-heal restores it later.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_id: MemberId = owner_sk.verifying_key().into();

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        room.self_member_info = None;
        room.self_nickname = Some("UserPicked".to_string());
        // No secret available to seal with.
        room.secrets.clear();
        room.current_secret_version = None;
        room.room_state.members.members.clear();
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: member_sk.verifying_key(),
        };
        room.self_authorized_member = Some(AuthorizedMember::new(member, &owner_sk));

        let (members, member_info) = room.build_rejoin_delta();
        assert!(
            members.is_some(),
            "the member must still be re-added even when member_info is deferred"
        );
        assert!(
            member_info.is_none(),
            "no secret to seal → member_info deferred, never a plaintext leak"
        );
    }

    #[test]
    fn record_invite_credentials_stores_the_self_fields() {
        // `record_invite_credentials` must set all three `self_*` fields so
        // a caller cannot set `self_member_info` and forget `self_nickname`.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let owner_id: MemberId = owner_sk.verifying_key().into();

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, false);
        room.self_authorized_member = None;
        room.self_member_info = None;
        room.self_nickname = None;

        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: invitee_sk.verifying_key(),
        };
        let authorized = AuthorizedMember::new(member, &owner_sk);

        room.record_invite_credentials(authorized.clone(), None, "Chosen".to_string());
        assert_eq!(room.self_authorized_member, Some(authorized));
        assert_eq!(
            room.self_member_info, None,
            "member_info passed as None (deferred private-room seal) stays None"
        );
        assert_eq!(room.self_nickname, Some("Chosen".to_string()));
    }

    #[test]
    fn build_rejoin_delta_private_room_ignores_public_sealed_stored_entry() {
        // A Public-sealed `self_member_info` (e.g. one left behind by a
        // public->private reconfiguration) must NOT be reused by the rejoin
        // path in a private room — that would republish a plaintext
        // nickname. The entry is rebuilt and Private-sealed instead.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_id: MemberId = owner_sk.verifying_key().into();

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        room.self_nickname = Some("UserPicked".to_string());
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        let public_entry = MemberInfo {
            member_id: MemberId::from(&member_sk.verifying_key()),
            version: 2,
            preferred_nickname: SealedBytes::public(b"PlainLeak".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        room.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
            public_entry,
            &member_sk,
        ));
        room.room_state.members.members.clear();
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: member_sk.verifying_key(),
        };
        room.self_authorized_member = Some(AuthorizedMember::new(member, &owner_sk));

        let (_, member_info) = room.build_rejoin_delta();
        let member_info = member_info.expect("secret available → member_info rebuilt");
        assert!(
            matches!(
                member_info[0].member_info.preferred_nickname,
                SealedBytes::Private { .. }
            ),
            "a Public-sealed stored entry must not be reused in a private room"
        );
        let nickname = crate::util::ecies::unseal_bytes(
            &member_info[0].member_info.preferred_nickname,
            Some(&v0_secret),
        )
        .expect("rebuilt nickname must decrypt");
        assert_eq!(nickname, b"UserPicked");
    }

    #[test]
    fn build_rejoin_delta_private_room_reuses_private_sealed_stored_entry() {
        // A Private-sealed `self_member_info` IS reused verbatim by the
        // rejoin path — it already carries the correctly sealed nickname.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_id: MemberId = owner_sk.verifying_key().into();

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        let private_entry = MemberInfo {
            member_id: MemberId::from(&member_sk.verifying_key()),
            version: 6,
            preferred_nickname: seal_bytes(b"SealedName", &v0_secret, 0),
            deputies: Vec::new(),
            kem_public_key: river_core::pq_kem::published_kem_public_key(&member_sk),
        };
        room.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
            private_entry,
            &member_sk,
        ));
        room.room_state.members.members.clear();
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: member_sk.verifying_key(),
        };
        room.self_authorized_member = Some(AuthorizedMember::new(member, &owner_sk));

        let (_, member_info) = room.build_rejoin_delta();
        let member_info = member_info.expect("should reuse the stored member_info");
        assert_eq!(
            member_info[0].member_info.version, 6,
            "a Private-sealed stored entry is reused verbatim"
        );
    }

    /// `sk`'s record with its post-quantum key and one deputy.
    fn record_with_deputy(
        sk: &SigningKey,
        version: u32,
        nickname: SealedBytes,
        deputy: MemberId,
    ) -> AuthorizedMemberInfo {
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: MemberId::from(&sk.verifying_key()),
                version,
                preferred_nickname: nickname,
                deputies: vec![deputy],
                kem_public_key: river_core::pq_kem::published_kem_public_key(sk),
            },
            sk,
        )
    }

    /// Through the contract's own apply: a member whose deputy banned someone
    /// they invited is pruned, and the record the room kept for them is public
    /// in a room that is now private, so it cannot be republished. After the
    /// rejoin the deputy and the ban are still there, whichever record a peer
    /// sees first. Several keys, because signing at the kept version left the
    /// outcome to which signature digest was greater.
    #[test]
    fn rejoining_past_an_unusable_record_keeps_the_deputies_and_their_bans() {
        use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
        use river_core::room_state::member::MembersDelta;
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        use river_core::room_state::ChatRoomStateV1Delta;

        let key = |seed: u8| SigningKey::from_bytes(&[seed; 32]);
        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let (owner, deputy, target) = (key(1), key(2), key(3));
        let params = ChatRoomParametersV1 {
            owner: owner.verifying_key(),
        };
        let admit = |sk: &SigningKey, inviter: &SigningKey| {
            AuthorizedMember::new(
                Member {
                    owner_member_id: id(&owner),
                    invited_by: id(inviter),
                    member_vk: sk.verifying_key(),
                },
                inviter,
            )
        };

        for (seed, cached) in (10..18).flat_map(|seed| [(seed, false), (seed, true)]) {
            let case = format!("key {seed}, cached {cached}");
            let me = key(seed);
            let mut room = make_private_owner_room(&owner, &me);
            let secret = *room.secrets.get(&0).expect("v0 secret seeded");
            let message = |sk: &SigningKey, text: &[u8]| {
                let (ciphertext, nonce) =
                    river_core::ecies::encrypt_with_symmetric_key(&secret, text);
                AuthorizedMessageV1::new(
                    MessageV1 {
                        room_owner: id(&owner),
                        author: id(sk),
                        time: get_current_system_time().into(),
                        content: RoomMessageBody::private(1, 1, ciphertext, nonce, 0),
                    },
                    sk,
                )
            };
            let kept =
                record_with_deputy(&me, 3, SealedBytes::public(b"Alice".to_vec()), id(&deputy));
            let state = &mut room.room_state;
            state.members.members = vec![
                admit(&me, &owner),
                admit(&deputy, &owner),
                admit(&target, &me),
            ];
            state.member_info.member_info.push(kept.clone());
            state.bans.0 = vec![AuthorizedUserBan::new(
                UserBan {
                    owner_member_id: id(&owner),
                    banned_at: get_current_system_time().into(),
                    banned_user: id(&target),
                },
                id(&deputy),
                &deputy,
            )];
            state.recent_messages.messages = vec![message(&deputy, b"banned them")];
            state.post_apply_cleanup(&params).unwrap();

            // Preconditions: pruned, yet the record and the ban are kept.
            let listed = |state: &ChatRoomStateV1| {
                state
                    .members
                    .members
                    .iter()
                    .any(|m| m.member.id() == id(&me))
            };
            assert!(!listed(state), "{case}");
            assert_eq!(state.member_info.canonical(id(&me)), Some(&kept), "{case}");
            assert_eq!(state.bans.0.len(), 1, "{case}");
            let pruned = state.clone();

            room.self_sk = Some(me.clone());
            room.self_authorized_member = Some(admit(&me, &owner));
            room.self_nickname = Some("Alice".to_string());
            room.self_member_info = cached.then(|| kept.clone());
            let (members, info) = room.build_rejoin_delta();
            let info = info.expect("the secret is held").remove(0);
            assert_eq!(
                crate::util::ecies::unseal_bytes(
                    &info.member_info.preferred_nickname,
                    Some(&secret)
                )
                .unwrap(),
                b"Alice"
            );
            assert!(info.member_info.preferred_nickname.is_private(), "{case}");

            let members: Option<MembersDelta> = members;
            let mut rejoined = pruned.clone();
            rejoined
                .apply_delta(
                    &pruned,
                    &params,
                    &Some(ChatRoomStateV1Delta {
                        members,
                        member_info: Some(vec![info.clone()]),
                        recent_messages: Some(vec![message(&me, b"back")]),
                        ..Default::default()
                    }),
                )
                .unwrap();
            // A peer that meets the rejoin record first and the old one after.
            let mut reversed = rejoined.clone();
            reversed
                .member_info
                .member_info
                .retain(|i| i.member_info.member_id != id(&me));
            reversed.member_info.member_info.push(info.clone());
            reversed.merge(&reversed.clone(), &params, &pruned).unwrap();

            for (order, state) in [("rejoin last", &rejoined), ("rejoin first", &reversed)] {
                assert!(listed(state), "{order}, {case}");
                let held = state.member_info.canonical(id(&me)).unwrap();
                assert_eq!(held.member_info.deputies, [id(&deputy)], "{order}, {case}");
                assert_eq!(held, &info, "the sealed nickname wins ({order}, {case})");
                assert_eq!(state.bans.0.len(), 1, "{order}, {case}");
            }
        }
    }

    /// With nothing cached, a usable record the room kept is the member's last
    /// signed word: it goes back as it is.
    #[test]
    fn build_rejoin_delta_republishes_a_usable_record_the_room_kept() {
        let (owner, me) = (
            SigningKey::from_bytes(&[1; 32]),
            SigningKey::from_bytes(&[2; 32]),
        );
        let mut room = make_rejoin_test_room(&owner, &me, false);
        let kept = record_with_deputy(
            &me,
            3,
            SealedBytes::public(b"Renamed".to_vec()),
            MemberId::from(&SigningKey::from_bytes(&[3; 32]).verifying_key()),
        );
        room.room_state.member_info.member_info.push(kept.clone());
        room.self_nickname = Some("Older".to_string());
        assert_eq!(room.build_rejoin_delta().1, Some(vec![kept]));
    }

    /// A kept record without our post-quantum key goes back one version up with
    /// the key and its deputies. An older cached copy does not stand in for it:
    /// re-signing that one would reuse the kept record's version.
    #[test]
    fn build_rejoin_delta_adds_the_key_to_the_kept_record_not_an_older_cached_one() {
        let (owner, me) = (
            SigningKey::from_bytes(&[1; 32]),
            SigningKey::from_bytes(&[2; 32]),
        );
        let deputy = MemberId::from(&SigningKey::from_bytes(&[3; 32]).verifying_key());
        let mut kept =
            record_with_deputy(&me, 4, SealedBytes::public(b"Alice".to_vec()), deputy).member_info;
        kept.kem_public_key = None;
        let older = MemberInfo {
            version: 3,
            deputies: Vec::new(),
            ..kept.clone()
        };
        let sign = |info: &MemberInfo| AuthorizedMemberInfo::new_with_member_key(info.clone(), &me);
        for cached in [None, Some(sign(&older))] {
            let mut room = make_rejoin_test_room(&owner, &me, false);
            room.self_member_info = cached;
            room.room_state.member_info.member_info.push(sign(&kept));
            assert_eq!(
                room.build_rejoin_delta().1.unwrap()[0].member_info,
                MemberInfo {
                    version: 5,
                    kem_public_key: river_core::pq_kem::published_kem_public_key(&me),
                    ..kept.clone()
                }
            );
        }
    }

    /// The record to start from is the newer of the cached one and the one the
    /// room kept, so an older copy does not bring back a revoked deputy.
    #[test]
    fn build_rejoin_delta_starts_from_the_newer_of_the_cached_and_kept_records() {
        let (owner, me) = (
            SigningKey::from_bytes(&[1; 32]),
            SigningKey::from_bytes(&[2; 32]),
        );
        let deputy = MemberId::from(&SigningKey::from_bytes(&[3; 32]).verifying_key());
        let public = || SealedBytes::public(b"Alice".to_vec());
        let older = record_with_deputy(&me, 3, public(), deputy);
        let mut revoked = older.member_info.clone();
        revoked.version = 4;
        revoked.deputies.clear();
        let newer = AuthorizedMemberInfo::new_with_member_key(revoked, &me);
        for (cached, kept) in [(&older, &newer), (&newer, &older)] {
            let mut room = make_private_owner_room(&owner, &me);
            let member = room.room_state.members.members.remove(0);
            room.self_sk = Some(me.clone());
            room.self_authorized_member = Some(member);
            room.self_member_info = Some(cached.clone());
            room.room_state.member_info.member_info.push(kept.clone());
            let info = room.build_rejoin_delta().1.unwrap().remove(0).member_info;
            assert_eq!((info.version, info.deputies), (5, vec![]));
            // No chosen nickname stored: the record's own name is sealed, not a
            // generated one.
            let secret = room.secrets.get(&0).unwrap();
            assert_eq!(
                crate::util::ecies::unseal_bytes(&info.preferred_nickname, Some(secret)).unwrap(),
                b"Alice"
            );
        }
    }

    /// Nothing can outrank an unusable record at the last version, so the
    /// rejoin sends none and the member is still re-added.
    #[test]
    fn build_rejoin_delta_sends_no_record_when_no_version_is_left() {
        let (owner, me) = (
            SigningKey::from_bytes(&[1; 32]),
            SigningKey::from_bytes(&[2; 32]),
        );
        let mut room = make_private_owner_room(&owner, &me);
        let member = room.room_state.members.members.remove(0);
        room.self_sk = Some(me.clone());
        room.self_authorized_member = Some(member);
        let last = record_with_deputy(
            &me,
            u32::MAX,
            SealedBytes::public(b"Alice".to_vec()),
            MemberId::from(&SigningKey::from_bytes(&[3; 32]).verifying_key()),
        );
        room.room_state.member_info.member_info.push(last);
        let (members, info) = room.build_rejoin_delta();
        assert!(members.is_some());
        assert_eq!(info, None);
    }

    #[test]
    fn build_rejoin_delta_adds_the_post_quantum_key_to_a_keyless_stored_entry() {
        // A stored record cached before freenet/river#43 has no post-quantum
        // key. Republished as it is, the member would get no secrets and no
        // DMs, so the rejoin re-signs it one version up with the key,
        // nickname bytes unchanged.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_id: MemberId = owner_sk.verifying_key().into();

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        let private_entry = MemberInfo {
            member_id: MemberId::from(&member_sk.verifying_key()),
            version: 6,
            preferred_nickname: seal_bytes(b"SealedName", &v0_secret, 0),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        room.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
            private_entry,
            &member_sk,
        ));
        room.room_state.members.members.clear();
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: member_sk.verifying_key(),
        };
        room.self_authorized_member = Some(AuthorizedMember::new(member, &owner_sk));

        let (_, member_info) = room.build_rejoin_delta();
        let member_info = member_info.expect("should reuse the stored member_info");
        let info = &member_info[0];
        assert_eq!(info.member_info.version, 7, "one version up");
        assert_eq!(
            info.member_info.kem_public_key,
            river_core::pq_kem::published_kem_public_key(&member_sk)
        );
        assert_eq!(
            info.member_info.preferred_nickname,
            room.self_member_info
                .as_ref()
                .unwrap()
                .member_info
                .preferred_nickname,
            "the sealed nickname is kept as it is"
        );
        assert!(info
            .verify_signature_with_key(&member_sk.verifying_key())
            .is_ok());
    }

    #[test]
    fn record_self_nickname_edit_updates_self_fields_for_self() {
        // Editing the local user's own nickname updates BOTH cached fields
        // so the heal/rejoin paths republish the edit, not the prior value.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let self_member_id = MemberId::from(&invitee_sk.verifying_key());

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        room.self_member_info = None;
        room.self_nickname = None;

        let edited = MemberInfo {
            member_id: self_member_id,
            version: 2,
            preferred_nickname: SealedBytes::public(b"Edited".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        let edited = AuthorizedMemberInfo::new_with_member_key(edited, &invitee_sk);

        room.record_self_nickname_edit(self_member_id, edited.clone(), "Edited".to_string());
        assert_eq!(room.self_member_info, Some(edited));
        assert_eq!(room.self_nickname, Some("Edited".to_string()));
    }

    #[test]
    fn record_self_nickname_edit_ignores_edits_to_other_members() {
        // Editing someone else's nickname must NOT touch our cached fields.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let other_sk = SigningKey::generate(&mut rng);
        let other_member_id = MemberId::from(&other_sk.verifying_key());

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        room.self_member_info = None;
        room.self_nickname = Some("Mine".to_string());

        let other = MemberInfo {
            member_id: other_member_id,
            version: 1,
            preferred_nickname: SealedBytes::public(b"Other".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        let other = AuthorizedMemberInfo::new_with_member_key(other, &other_sk);

        room.record_self_nickname_edit(other_member_id, other, "Other".to_string());
        assert_eq!(
            room.self_member_info, None,
            "another member's edit must not touch ours"
        );
        assert_eq!(room.self_nickname, Some("Mine".to_string()));
    }

    #[test]
    fn test_build_rejoin_delta_uses_stored_member_info() {
        use river_core::room_state::privacy::SealedBytes;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();
        let member_id = MemberId::from(&invitee_vk);

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, false);

        // Store member_info with a custom nickname
        let info = MemberInfo {
            member_id,
            version: 5,
            preferred_nickname: SealedBytes::public("Alice".to_string().into_bytes()),
            deputies: Vec::new(),
            kem_public_key: river_core::pq_kem::published_kem_public_key(&invitee_sk),
        };
        room.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(info, &invitee_sk));

        let (_, member_info) = room.build_rejoin_delta();
        let member_info = member_info.expect("should have member_info delta");
        assert_eq!(member_info[0].member_info.version, 5);
    }

    #[test]
    fn test_build_rejoin_delta_includes_missing_invite_chain() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let chain_sk = SigningKey::generate(&mut rng);
        let chain_vk = chain_sk.verifying_key();

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, false);

        // Add a chain member that's also missing from the room
        let chain_member = Member {
            owner_member_id: owner_sk.verifying_key().into(),
            invited_by: owner_sk.verifying_key().into(),
            member_vk: chain_vk,
        };
        room.invite_chain
            .push(AuthorizedMember::new(chain_member, &owner_sk));

        let (members, _) = room.build_rejoin_delta();
        let members = members.expect("should have members delta");
        // Should include both self and the missing chain member
        assert_eq!(members.added().len(), 2);
    }

    // --- build_member_info_heal: PR #272 "Unknown member" remediation ---

    #[test]
    fn build_member_info_heal_returns_some_when_stranded() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();

        // Network state: invitee is in `members` but has no member_info.
        let room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        let network_state = room.room_state.clone();

        let heal = room
            .build_member_info_heal(&network_state)
            .expect("stranded member must produce a heal entry");
        assert_eq!(heal.member_info.member_id, MemberId::from(&invitee_vk));
        assert_eq!(heal.member_info.version, 0);
        // The healed entry must be a valid self-signed AuthorizedMemberInfo
        // — the room contract only accepts member_info self-signed by the
        // member's own key. A heal signed with the wrong key would be
        // silently rejected by the contract.
        heal.verify_signature_with_key(&invitee_vk)
            .expect("healed entry must be self-signed by the member");
    }

    #[test]
    fn build_member_info_heal_returns_none_when_member_info_present() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();

        let room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        let mut network_state = room.room_state.clone();
        // Network already carries the invitee's member_info — not stranded.
        let info = MemberInfo {
            member_id: MemberId::from(&invitee_vk),
            version: 0,
            preferred_nickname: SealedBytes::public(b"Present".to_vec()),
            deputies: Vec::new(),
            kem_public_key: river_core::pq_kem::published_kem_public_key(&invitee_sk),
        };
        network_state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(info, &invitee_sk));

        assert!(room.build_member_info_heal(&network_state).is_none());
    }

    /// A record signed before freenet/river#43 carries no post-quantum key:
    /// the heal re-publishes it at the next version with the key, nickname
    /// copied as it is, so the member can be sent secrets and DMs.
    #[test]
    fn build_member_info_heal_publishes_the_kem_key_on_a_keyless_record() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();

        let room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        let mut network_state = room.room_state.clone();
        let info = MemberInfo {
            member_id: MemberId::from(&invitee_vk),
            version: 3,
            preferred_nickname: SealedBytes::public(b"Present".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        network_state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(info, &invitee_sk));

        let healed = room
            .build_member_info_heal(&network_state)
            .expect("a keyless record is upgraded");
        assert_eq!(healed.member_info.version, 4);
        assert_eq!(
            healed.member_info.kem_public_key,
            river_core::pq_kem::published_kem_public_key(&invitee_sk)
        );
        assert_eq!(
            healed.member_info.preferred_nickname,
            SealedBytes::public(b"Present".to_vec())
        );
        healed
            .verify_signature_with_key(&invitee_vk)
            .expect("self-signed");
    }

    #[test]
    fn build_member_info_heal_returns_none_for_an_owner_whose_record_exists() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        // self_sk == owner_sk, and the room holds the owner's (keyed) record.
        let mut room = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        room.room_state
            .member_info
            .member_info
            .push(keyed_owner_record(&owner_sk));
        let network_state = room.room_state.clone();
        assert!(room.build_member_info_heal(&network_state).is_none());
    }

    /// A record of `sk`'s, public, with or without its post-quantum key.
    fn own_record(sk: &SigningKey, version: u32, name: &str, keyed: bool) -> AuthorizedMemberInfo {
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: MemberId::from(&sk.verifying_key()),
                version,
                preferred_nickname: SealedBytes::public(name.as_bytes().to_vec()),
                deputies: Vec::new(),
                kem_public_key: keyed
                    .then(|| river_core::pq_kem::published_kem_public_key(sk))
                    .flatten(),
            },
            sk,
        )
    }

    /// The room can keep a pruned member's record as ban evidence. Upgrading
    /// it is a room update that helps nobody: the member is not there. Twin of
    /// riverctl's `heal_does_not_upgrade_the_kept_record_of_a_pruned_member`.
    #[test]
    fn build_member_info_heal_does_not_upgrade_the_kept_record_of_a_pruned_member() {
        let owner_sk = SigningKey::from_bytes(&[51u8; 32]);
        let member_sk = SigningKey::from_bytes(&[52u8; 32]);
        let record = own_record(&member_sk, 3, "Alice", false);
        let heal = |include_member| {
            let mut room = make_rejoin_test_room(&owner_sk, &member_sk, include_member);
            room.room_state.member_info.member_info.push(record.clone());
            room.build_member_info_heal(&room.room_state)
        };
        assert!(heal(true).is_some(), "control: a member's is upgraded");
        assert!(heal(false).is_none(), "upgraded a non-member's record");
    }

    /// An open (proof-of-work) member is in the room too, so their record gets
    /// the key; once the room no longer holds them it does not.
    #[test]
    fn build_member_info_heal_upgrades_an_open_members_record() {
        use river_core::room_state::provisional::{
            AdmissionEvidence, AuthorizedProvisionalMember, PowPolicy, ProvisionalMember,
            PublicRoomPolicy,
        };
        let owner_sk = SigningKey::from_bytes(&[51u8; 32]);
        let member_sk = SigningKey::from_bytes(&[52u8; 32]);
        let mut room = make_rejoin_test_room(&owner_sk, &member_sk, true);
        room.self_authorized_member = None;
        let owner_vk = room.owner_vk;
        let state = &mut room.room_state;
        state.members.members.clear();
        state.configuration = AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: owner_vk.into(),
                public_admission: Some(PublicRoomPolicy {
                    listed: false,
                    max_provisional: 4,
                    max_provisional_messages: 8,
                    max_provisional_bans: 0,
                    pow: Some(PowPolicy {
                        difficulty_bits: 0,
                        epoch: 1,
                    }),
                }),
                ..Configuration::default()
            },
            &owner_sk,
        );
        let keyless = own_record(&member_sk, 3, "Alice", false);
        state.member_info.member_info.push(keyless);
        // The room keeps an open member for a message, not for a join event.
        let mut said = state.recent_messages.messages.remove(0).message;
        said.content =
            river_core::room_state::message::RoomMessageBody::public("hello".to_string());
        state.recent_messages.messages.push(
            river_core::room_state::message::AuthorizedMessageV1::new(said, &member_sk),
        );
        state
            .provisional
            .entries
            .push(AuthorizedProvisionalMember::new(
                &owner_vk,
                ProvisionalMember {
                    member_vk: member_sk.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                &member_sk,
            ));
        let mut state = room.room_state.clone();
        assert!(room.build_member_info_heal(&state).is_some());
        // Their nickname edit needs no join event.
        let record = own_record(&member_sk, 4, "New name", true);
        room.publish_own_record(record).expect("kept");
        assert_eq!(room.room_state.recent_messages.messages.len(), 1);

        state.provisional.entries.clear();
        assert!(room.build_member_info_heal(&state).is_none());
    }

    /// Every update prunes a member nothing anchors, a repair included: it
    /// would remove the member it was meant to repair. So none of the three
    /// repairs (first record, key upgrade, placeholder reseal) is published
    /// for one.
    #[test]
    fn build_member_info_heal_repairs_nothing_for_an_unanchored_member() {
        let owner_sk = SigningKey::from_bytes(&[51u8; 32]);
        let member_sk = SigningKey::from_bytes(&[52u8; 32]);

        let stranded = make_rejoin_test_room(&owner_sk, &member_sk, true);
        let mut keyless = make_rejoin_test_room(&owner_sk, &member_sk, true);
        keyless
            .room_state
            .member_info
            .member_info
            .push(own_record(&member_sk, 3, "Alice", false));
        let (v0_secret, mut placeholder) = make_private_invitee_room(&owner_sk, &member_sk);
        placeholder.room_state.secrets.current_version = 1;
        placeholder.invitation_secrets.insert(0, v0_secret);
        placeholder.invitation_secrets.insert(1, [0x77u8; 32]);
        placeholder.self_nickname = Some("Alice".to_string());
        let sealed = seal_invitee_nickname(
            &placeholder.room_state,
            &member_sk,
            &placeholder.owner_vk,
            &HashMap::from([(0, v0_secret)]),
            "Alice",
        )
        .expect("the placeholder is sealed under v0");
        let mut record = own_record(&member_sk, 0, "", true).member_info;
        record.preferred_nickname = sealed;
        placeholder.room_state.member_info.member_info.push(
            AuthorizedMemberInfo::new_with_member_key(record, &member_sk),
        );

        for (repair, room) in [
            ("first record", stranded),
            ("key upgrade", keyless),
            ("reseal", placeholder),
        ] {
            let mut state = room.room_state.clone();
            assert!(
                room.build_member_info_heal(&state).is_some(),
                "control: {repair} for an anchored member"
            );
            state.recent_messages.messages.clear();
            assert!(
                room.build_member_info_heal(&state).is_none(),
                "{repair} would remove the member"
            );
        }
    }

    /// A nickname edit shows at once, whoever makes it: the update carries a
    /// join event exactly when the room would otherwise prune the member in
    /// the same apply and drop the name.
    #[test]
    fn publish_own_record_keeps_the_member_and_the_new_name() {
        use river_core::room_state::message::RoomMessageBody;
        let owner_sk = SigningKey::from_bytes(&[51u8; 32]);
        let member_sk = SigningKey::from_bytes(&[52u8; 32]);
        let me = MemberId::from(&member_sk.verifying_key());
        let record = own_record(&member_sk, 4, "New name", true);

        let public = |member| make_rejoin_test_room(&owner_sk, &member_sk, member);
        let private = |member: bool| {
            let (_, mut room) = make_private_invitee_room(&owner_sk, &member_sk);
            room.self_authorized_member = room.room_state.members.members.first().cloned();
            if !member {
                room.room_state.members.members.clear();
                room.room_state.recent_messages.messages.clear();
            }
            room
        };
        let mut unanchored = public(true);
        unanchored.room_state.recent_messages.messages.clear();

        for (who, mut room, joins) in [
            ("pruned, public room", public(false), true),
            ("pruned, private room", private(false), true),
            ("about to be pruned", unanchored, true),
            ("active, public room", public(true), false),
            ("active, private room", private(true), false),
        ] {
            let before = room.room_state.recent_messages.messages.len();
            room.publish_own_record(record.clone())
                .unwrap_or_else(|e| panic!("{who}: {e}"));
            let state = &room.room_state;
            assert!(
                state.members.members.iter().any(|m| m.member.id() == me),
                "{who}: still a member"
            );
            assert_eq!(state.member_info.canonical(me), Some(&record), "{who}");
            let messages = &state.recent_messages.messages;
            assert_eq!(messages.len(), before + usize::from(joins), "{who}");
            assert!(messages
                .iter()
                .all(|m| m.message.content == RoomMessageBody::join_event()));
            // What is sent is the state's difference from the synced one, so
            // the contract must leave the result as it is.
            assert_eq!(&state.normalized(&room.parameters()).unwrap(), state);
            state.verify(state, &room.parameters()).expect("verifies");
        }
    }

    /// The owner is never in `members`, and never pruned: their edit holds as
    /// it is, with no join event.
    #[test]
    fn publish_own_record_takes_the_owners_edit_without_a_join_event() {
        let owner_sk = SigningKey::from_bytes(&[51u8; 32]);
        let mut room = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        room.room_state
            .member_info
            .member_info
            .push(keyed_owner_record(&owner_sk));
        let record = own_record(&owner_sk, 4, "New name", true);
        room.publish_own_record(record.clone()).expect("kept");
        let state = &room.room_state;
        assert_eq!(state.member_info.canonical(room.owner_id()), Some(&record));
        assert!(state.recent_messages.messages.is_empty());
    }

    /// Someone the room would not take back is told so, and nothing changes.
    #[test]
    fn publish_own_record_refuses_what_the_room_would_not_keep() {
        let owner_sk = SigningKey::from_bytes(&[51u8; 32]);
        let member_sk = SigningKey::from_bytes(&[52u8; 32]);
        let mut room = make_rejoin_test_room(&owner_sk, &member_sk, false);
        room.self_authorized_member = None;
        let before = room.room_state.clone();
        let record = own_record(&member_sk, 4, "New name", true);
        assert!(room.publish_own_record(record).is_err());
        assert_eq!(room.room_state, before);

        // Nor is another member's record published as ours.
        let mut room = make_rejoin_test_room(&owner_sk, &member_sk, true);
        let other = own_record(&owner_sk, 4, "Not me", true);
        assert!(room.publish_own_record(other).is_err());
    }

    /// An owner the room holds NO record for gets a first one carrying its
    /// published post-quantum key (the owner seals no secret version until its
    /// record has it, and nobody else may sign it); `None` once it exists.
    #[test]
    fn build_member_info_heal_gives_an_owner_with_no_record_a_first_keyed_record() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mut room = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        assert!(room.room_state.member_info.canonical(owner_id).is_none());
        assert!(room.is_owned_here());

        // No chosen name: the shared placeholder, as every client's owner
        // first record carries (`MemberInfoV1::own_record_if_missing`).
        let state = room.room_state.clone();
        let bare = room.build_member_info_heal(&state).expect("a first record");
        let bare_name = bare.member_info.preferred_nickname.clone();
        assert_eq!(bare_name.to_string_lossy(), PLACEHOLDER_NICKNAME);

        room.self_nickname = Some("Olive".to_string());
        let heal = room.build_member_info_heal(&state).expect("a first record");
        assert_eq!(heal.member_info.member_id, owner_id);
        assert_eq!(heal.member_info.version, 0);
        assert_eq!(
            heal.member_info.kem_public_key,
            river_core::pq_kem::published_kem_public_key(&owner_sk)
        );
        assert!(heal.member_info.kem_public_key.is_some());
        let heal_name = heal.member_info.preferred_nickname.clone();
        assert_eq!(heal_name.to_string_lossy(), "Olive");
        heal.verify_signature_with_key(&owner_sk.verifying_key())
            .expect("self-signed by the owner");

        let mut after = state.clone();
        after.member_info.member_info.push(heal);
        assert!(room.build_member_info_heal(&after).is_none());
        assert!(river_core::pq_secrets::owner_holds_key(&owner_sk, &after));
    }

    /// In a private room the owner's first record is sealed under the current
    /// secret, and nothing is published (never plaintext) when it is unreadable.
    #[test]
    fn build_member_info_heal_seals_an_owners_first_record_under_the_current_secret() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        room.room_state
            .member_info
            .member_info
            .retain(|i| i.member_info.member_id != owner_id);
        room.self_nickname = Some("Olive".to_string());
        let v0_secret = *room.secrets.get(&0).expect("v0 seeded");

        let state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&state)
            .expect("sealed first record");
        match &heal.member_info.preferred_nickname {
            SealedBytes::Private { secret_version, .. } => assert_eq!(*secret_version, 0),
            SealedBytes::Public { .. } => panic!("a private room's nickname must be sealed"),
        }
        let readers: HashMap<u32, [u8; 32]> = HashMap::from([(0, v0_secret)]);
        let sealed_name = heal.member_info.preferred_nickname.clone();
        assert_eq!(
            river_core::ecies::unseal_bytes_with_secrets(&sealed_name, &readers).unwrap(),
            b"Olive"
        );
        assert!(heal.member_info.kem_public_key.is_some());

        // The current secret is unreadable here: nothing, never plaintext.
        room.secrets.clear();
        assert!(room.build_member_info_heal(&state).is_none());
    }

    #[test]
    fn build_member_info_heal_returns_none_when_not_a_member() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        // include_member = false — invitee is absent from the network state.
        let room = make_rejoin_test_room(&owner_sk, &invitee_sk, false);
        let network_state = room.room_state.clone();
        assert!(room.build_member_info_heal(&network_state).is_none());
    }

    #[test]
    fn build_member_info_heal_prefers_stored_self_member_info() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let member_id = MemberId::from(&invitee_sk.verifying_key());

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        // The user already picked a nickname — the heal must preserve it
        // rather than minting a fresh default handle.
        let stored = MemberInfo {
            member_id,
            version: 7,
            preferred_nickname: SealedBytes::public(b"ChosenName".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        room.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
            stored,
            &invitee_sk,
        ));

        let network_state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&network_state)
            .expect("stranded member must produce a heal entry");
        assert_eq!(heal.member_info.version, 7);
    }

    #[test]
    fn build_member_info_heal_private_room_seals_when_secret_available() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);

        // Private room; `member_sk` is in `members` with no member_info
        // (stranded). self is the member.
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        // The heal reads the secret from the network `state` it is given,
        // so that state must carry an encrypted-secret blob for the
        // member (the heal does NOT trust `self.secrets`).
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &member_sk.verifying_key(),
            &v0_secret,
            0,
        );

        let network_state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&network_state)
            .expect("stranded private-room member with a secret must heal");
        // The nickname MUST be encrypted — never a plaintext Public seal.
        assert!(
            matches!(
                heal.member_info.preferred_nickname,
                SealedBytes::Private { .. }
            ),
            "private-room heal must produce a Private-sealed nickname"
        );
        heal.verify_signature_with_key(&member_sk.verifying_key())
            .expect("healed entry must be self-signed by the member");
    }

    #[test]
    fn build_member_info_heal_private_room_defers_without_secret() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);

        // Private room, member stranded — but the network state carries
        // NO encrypted-secret blob for the member (the owner's back-fill
        // has not arrived yet). make_private_owner_room seeds only
        // `secrets.versions`, not `encrypted_secrets`.
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());

        let network_state = room.room_state.clone();
        // No secret in `state` to seal the nickname → the heal must defer
        // (return None) rather than publish a plaintext nickname into a
        // private room. The member stays "Unknown" until a later GET.
        assert!(
            room.build_member_info_heal(&network_state).is_none(),
            "private-room heal must defer when the room secret is unavailable"
        );
    }

    #[test]
    fn build_member_info_heal_private_room_uses_network_privacy_not_local_placeholder() {
        // Regression for the round-2 review (Codex P1 / skeptical H1):
        // an imported room's LOCAL room_state is a public placeholder, so
        // the heal must read privacy mode from the network `state`, not
        // from `self`. With a public local placeholder but a PRIVATE
        // network state and no secret blob, the heal must DEFER — never
        // mint a plaintext Public-sealed nickname.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);

        // `self` carries a public placeholder room_state...
        let mut room = make_rejoin_test_room(&owner_sk, &member_sk, true);
        assert!(!room.is_private(), "local placeholder is public");
        room.self_member_info = None;

        // ...but the network state is a PRIVATE room with the member
        // stranded and no secret blob.
        let private_state = make_private_owner_room(&owner_sk, &member_sk).room_state;

        assert!(
            room.build_member_info_heal(&private_state).is_none(),
            "heal must read privacy from the network state and defer — \
             trusting the local public placeholder would leak a plaintext \
             nickname into a private room"
        );
    }

    #[test]
    fn build_member_info_heal_private_room_ignores_public_sealed_stored_entry() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &member_sk.verifying_key(),
            &v0_secret,
            0,
        );

        // A stored entry whose nickname is PUBLIC-sealed must NOT be
        // reused in a private room — reusing it would publish plaintext.
        let public_entry = MemberInfo {
            member_id: MemberId::from(&member_sk.verifying_key()),
            version: 3,
            preferred_nickname: SealedBytes::public(b"PlainName".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        room.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
            public_entry,
            &member_sk,
        ));
        // Having skipped the public-sealed entry, the heal must fall through
        // to `self_nickname` — not a generated default.
        room.self_nickname = Some("FellThrough".to_string());

        let network_state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&network_state)
            .expect("private-room member with a secret must heal");
        assert!(
            matches!(
                heal.member_info.preferred_nickname,
                SealedBytes::Private { .. }
            ),
            "a Public-sealed stored entry must not be reused in a private room"
        );
        let nickname = crate::util::ecies::unseal_bytes(
            &heal.member_info.preferred_nickname,
            Some(&v0_secret),
        )
        .expect("sealed nickname must decrypt");
        assert_eq!(
            nickname, b"FellThrough",
            "after skipping the public-sealed entry the heal must seal self_nickname"
        );
    }

    #[test]
    fn build_member_info_heal_reads_secret_from_state_not_self() {
        // Pins the secret-SOURCE half of the round-3 fix: the heal must
        // derive the room secret from the network `state`, NOT from
        // `self.get_secret()`. For an imported room `self.secrets` is
        // empty at heal-build time (it is repopulated later in a deferred
        // closure) while the secret blob lives in the fetched `state`.
        // Reverting the heal to `self.get_secret()` makes this test fail.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &member_sk.verifying_key(),
            &v0_secret,
            0,
        );
        let network_state = room.room_state.clone();
        // Imported-room reality: self.secrets is empty; the secret lives
        // only in the network `state`.
        room.secrets.clear();
        room.current_secret_version = None;
        assert!(room.get_secret().is_none());

        let heal = room
            .build_member_info_heal(&network_state)
            .expect("heal must seal using the secret from the network state");
        assert!(matches!(
            heal.member_info.preferred_nickname,
            SealedBytes::Private { .. }
        ));
    }

    #[test]
    fn build_member_info_heal_uses_self_nickname_when_member_info_deferred() {
        // Regression for the DM-invite "auto-nickname ignores user override"
        // bug. A join whose member_info build was deferred has no
        // `self_member_info`, but the nickname the user typed is retained in
        // `self_nickname`. The heal must publish THAT — not a generated
        // default handle — or the user's choice is silently overridden.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        room.self_member_info = None;
        room.self_nickname = Some("UserPicked".to_string());

        let network_state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&network_state)
            .expect("stranded member must produce a heal entry");
        let nickname = crate::util::ecies::unseal_bytes(&heal.member_info.preferred_nickname, None)
            .expect("public-sealed nickname must unseal");
        assert_eq!(
            nickname, b"UserPicked",
            "heal must publish the user's chosen nickname, not a generated default"
        );
    }

    #[test]
    fn build_member_info_heal_private_room_seals_self_nickname() {
        // Private-room half of the DM-invite override bug: when the room
        // secret was unavailable at join time the member_info is deferred,
        // so `self_member_info` is None. The heal must seal the user's
        // chosen `self_nickname` — not a generated default.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        room.self_member_info = None;
        room.self_nickname = Some("UserPicked".to_string());
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &member_sk.verifying_key(),
            &v0_secret,
            0,
        );

        let network_state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&network_state)
            .expect("stranded private-room member with a secret must heal");
        assert!(
            matches!(
                heal.member_info.preferred_nickname,
                SealedBytes::Private { .. }
            ),
            "private-room heal must Private-seal the nickname"
        );
        let nickname = crate::util::ecies::unseal_bytes(
            &heal.member_info.preferred_nickname,
            Some(&v0_secret),
        )
        .expect("sealed nickname must decrypt with the room secret");
        assert_eq!(
            nickname, b"UserPicked",
            "private-room heal must seal the user's chosen nickname, not a default"
        );
    }

    #[test]
    fn build_member_info_heal_falls_back_to_default_without_self_nickname() {
        // When neither `self_member_info` nor `self_nickname` is set (an
        // imported room, or a room joined before `self_nickname` existed),
        // the heal still mints a deterministic default handle.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        room.self_member_info = None;
        room.self_nickname = None;

        let network_state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&network_state)
            .expect("stranded member must produce a heal entry");
        let nickname = crate::util::ecies::unseal_bytes(&heal.member_info.preferred_nickname, None)
            .expect("public-sealed nickname must unseal");
        assert_eq!(
            nickname,
            crate::nickname::generate_default_nickname(&invitee_sk.verifying_key()).into_bytes(),
            "with no recorded nickname the heal must use the generated default"
        );
    }

    #[test]
    fn build_member_info_heal_self_member_info_outranks_self_nickname() {
        // Priority order: a published `self_member_info` must win over
        // `self_nickname`. Otherwise a stale join-time `self_nickname` could
        // override a nickname the user later changed and published.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let member_id = MemberId::from(&invitee_sk.verifying_key());

        let mut room = make_rejoin_test_room(&owner_sk, &invitee_sk, true);
        room.self_nickname = Some("JoinTimeName".to_string());
        let stored = MemberInfo {
            member_id,
            version: 9,
            preferred_nickname: SealedBytes::public(b"PublishedName".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        room.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
            stored,
            &invitee_sk,
        ));

        let network_state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&network_state)
            .expect("stranded member must produce a heal entry");
        let nickname = crate::util::ecies::unseal_bytes(&heal.member_info.preferred_nickname, None)
            .expect("public-sealed nickname must unseal");
        assert_eq!(
            nickname, b"PublishedName",
            "published self_member_info must outrank the join-time self_nickname"
        );
    }

    #[test]
    fn build_member_info_heal_private_room_self_member_info_outranks_self_nickname() {
        // Private-room priority: a Private-sealed `self_member_info` must be
        // reused even when `self_nickname` is also set.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.self_sk = Some(member_sk.clone());
        room.self_nickname = Some("JoinTimeName".to_string());
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &member_sk.verifying_key(),
            &v0_secret,
            0,
        );
        let stored_info = MemberInfo {
            member_id: MemberId::from(&member_sk.verifying_key()),
            version: 4,
            preferred_nickname: seal_bytes(b"PublishedName", &v0_secret, 0),
            deputies: Vec::new(),
            kem_public_key: None,
        };
        room.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
            stored_info,
            &member_sk,
        ));

        let network_state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&network_state)
            .expect("stranded private-room member must heal");
        assert_eq!(
            heal.member_info.version, 4,
            "the Private-sealed self_member_info must be reused verbatim"
        );
        let nickname = crate::util::ecies::unseal_bytes(
            &heal.member_info.preferred_nickname,
            Some(&v0_secret),
        )
        .expect("sealed nickname must decrypt");
        assert_eq!(nickname, b"PublishedName");
    }

    #[test]
    fn current_secret_from_state_none_without_blob() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        // A public room (default config) carries no encrypted_secrets, so
        // the helper returns None and the invitation-accept path
        // public-seals the nickname (correct for a public room).
        let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
        let state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };
        assert!(
            current_secret_from_state(&state, &member_sk, &owner_sk.verifying_key()).is_none(),
            "no encrypted_secrets blob for the member → None"
        );
    }

    #[test]
    fn current_secret_from_state_decrypts_blob() {
        // Success path: a private room state carrying an encrypted-secret
        // blob for the member yields the decrypted secret + version.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        let v0_secret = *room.secrets.get(&0).expect("v0 secret seeded");
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &member_sk.verifying_key(),
            &v0_secret,
            0,
        );

        let (secret, version) =
            current_secret_from_state(&room.room_state, &member_sk, &room.owner_vk)
                .expect("blob present for the member → decrypts");
        assert_eq!(version, 0);
        assert_eq!(secret, v0_secret);
    }

    /// The owner's own record as room creation writes it: a public nickname
    /// and the owner's post-quantum key.
    pub(super) fn keyed_owner_record(owner_sk: &SigningKey) -> AuthorizedMemberInfo {
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: owner_sk.verifying_key().into(),
                version: 0,
                preferred_nickname: SealedBytes::public(b"Owner".to_vec()),
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(owner_sk),
            },
            owner_sk,
        )
    }

    /// Builds a private owner-mode room with one invited member, populated
    /// with a v0 secret. Used as a fixture for rotation tests.
    pub(super) fn make_private_owner_room(
        owner_sk: &SigningKey,
        member_sk: &SigningKey,
    ) -> RoomData {
        let owner_vk = owner_sk.verifying_key();
        let member_vk = member_sk.verifying_key();
        let owner_id: MemberId = owner_vk.into();

        let mut config = Configuration {
            owner_member_id: owner_id,
            privacy_mode: PrivacyMode::Private,
            ..Configuration::default()
        };
        config.configuration_version = 1;

        let mut room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, owner_sk),
            ..Default::default()
        };
        // Every client writes the owner's record at creation; a rotation
        // needs it to carry the owner's post-quantum key.
        room_state
            .member_info
            .member_info
            .push(keyed_owner_record(owner_sk));

        // Add member.
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk,
        };
        room_state
            .members
            .members
            .push(AuthorizedMember::new(member, owner_sk));

        // Seed v0 secret as the deterministic value.
        let v0_secret =
            river_core::key_derivation::derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 0);
        let v0_record = SecretVersionRecordV1 {
            version: 0,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: get_current_system_time().into(),
        };
        room_state
            .secrets
            .versions
            .push(AuthorizedSecretVersionRecord::new(v0_record, owner_sk));
        room_state.secrets.current_version = 0;

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        let contract_key =
            ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code);

        let mut secrets = HashMap::new();
        secrets.insert(0u32, v0_secret);

        RoomData {
            owner_vk,
            room_state,
            self_sk: Some(owner_sk.clone()),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets,
            current_secret_version: Some(0),
            last_secret_rotation: Some(get_current_system_time()),
            key_migrated_to_delegate: false,
            self_authorized_member: None,
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        }
    }

    #[test]
    fn text_that_leaves_the_screen_never_says_loading_room() {
        let mut rng = rand::thread_rng();
        let vk = SigningKey::generate(&mut rng).verifying_key();
        let waiting = test_minimal_room_data(vk);
        assert_eq!(waiting.display_name(), "Loading room\u{2026}");
        let text = waiting.display_name_for_text();
        assert!(text.starts_with("Room "), "{text}");
        assert!(!text.contains("Loading"), "{text}");
        assert_eq!(text.chars().count(), "Room ".len() + 8);
    }

    /// The callers whose output leaves the screen or is not a rail row must
    /// use the text form, so a room still awaiting its state is never named
    /// "Loading room…" in an invitation or a direct-message label.
    #[test]
    fn invitation_and_dm_callers_use_the_text_name() {
        for (file, src) in [
            (
                "members/invite_member_modal.rs",
                include_str!("components/members/invite_member_modal.rs"),
            ),
            (
                "direct_messages/dm_thread_modal.rs",
                include_str!("components/direct_messages/dm_thread_modal.rs"),
            ),
            (
                "direct_messages/invite_via_dm_picker_modal.rs",
                include_str!("components/direct_messages/invite_via_dm_picker_modal.rs"),
            ),
            (
                "room_list/dm_rail_section.rs",
                include_str!("components/room_list/dm_rail_section.rs"),
            ),
        ] {
            let prod = src.split("#[cfg(test)]").next().unwrap();
            assert!(
                prod.contains("display_name_for_text()"),
                "{file} must use display_name_for_text"
            );
            assert!(
                !prod.contains(".display_name()"),
                "{file} still calls display_name() for text"
            );
        }
    }

    #[test]
    fn display_name_covers_public_private_and_missing_secret() {
        let mut rng = rand::thread_rng();
        let public_room = test_minimal_room_data(SigningKey::generate(&mut rng).verifying_key());
        // A stand-in state (no state from the network yet) is not named
        // "Default Room Name".
        assert_eq!(public_room.display_name(), "Loading room\u{2026}");
        assert_eq!(
            select_display_name(true, Some("Real".into()), || "raw".into()),
            "Loading room\u{2026}"
        );
        assert_eq!(
            select_display_name(false, Some("Real".into()), || "raw".into()),
            "Real"
        );
        assert_eq!(select_display_name(false, None, || "raw".into()), "raw");

        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        let (secret, version) = room
            .get_secret()
            .map(|(s, v)| (*s, v))
            .expect("fixture seeds a secret");
        let mut config = room.room_state.configuration.configuration.clone();
        config.display.name = seal_bytes(b"Secret Room", &secret, version);
        // Signed by the owner, as real state from the network is.
        room.room_state.configuration =
            river_core::room_state::configuration::AuthorizedConfigurationV1::new(
                config, &owner_sk,
            );
        assert_eq!(room.display_name(), "Secret Room");

        room.secrets.clear();
        let placeholder = room
            .room_state
            .configuration
            .configuration
            .display
            .name
            .to_string_lossy();
        assert!(placeholder.starts_with("[Encrypted:"));
        assert_eq!(room.display_name(), placeholder);
        assert_eq!(
            room.decrypted_name(),
            None,
            "PR 19's toast must never get the placeholder"
        );
    }

    /// Regression test for freenet/river#310: in a private room, an edited
    /// message must NOT briefly revert to its original text when a new
    /// message (or any other local action) is sent.
    ///
    /// Root cause: the local optimistic send/edit/delete/react handlers call
    /// `ChatRoomStateV1::apply_delta`, whose `MessagesV1` impl ends with the
    /// non-decrypting `rebuild_actions_state()`. For a private room that can
    /// only decode PUBLIC actions, so it wipes the edit (carried by a private
    /// action message) from `actions_state.edited_content` until the network
    /// echo runs the decrypt-aware rebuild. `RoomData::rebuild_private_actions_state`
    /// restores it synchronously after the optimistic apply.
    ///
    /// This test reproduces the bug (asserts `apply_delta` alone drops the
    /// edit) and verifies the fix (the edit survives once the helper runs).
    #[test]
    fn private_edit_survives_new_message_send() {
        use river_core::room_state::content::{
            ActionContentV1, TextContentV1, CONTENT_TYPE_TEXT, TEXT_CONTENT_VERSION,
        };
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        use river_core::room_state::ChatRoomStateV1Delta;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let owner_id: MemberId = owner_vk.into();

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let (secret, secret_version) = {
            let (s, v) = room.get_secret().expect("private room must have a secret");
            (*s, v)
        };

        // 1. Author an original message (owner-authored, encrypted).
        let original_text = "Original content";
        let (orig_ct, orig_nonce) = crate::util::ecies::encrypt_with_symmetric_key(
            &secret,
            &TextContentV1::new(original_text.to_string()).encode(),
        );
        let original_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: get_current_system_time().into(),
            content: RoomMessageBody::private(
                CONTENT_TYPE_TEXT,
                TEXT_CONTENT_VERSION,
                orig_ct,
                orig_nonce,
                secret_version,
            ),
        };
        let auth_original = AuthorizedMessageV1::new(original_msg, &owner_sk);
        let original_id = auth_original.id();

        // 2. Author an edit action (private, encrypted) for that message.
        let edited_text = "Edited content";
        let edit_action = ActionContentV1::edit(original_id.clone(), edited_text.to_string());
        let (edit_ct, edit_nonce) =
            crate::util::ecies::encrypt_with_symmetric_key(&secret, &edit_action.encode());
        let edit_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: (get_current_system_time() + std::time::Duration::from_secs(1)).into(),
            content: RoomMessageBody::private_action(edit_ct, edit_nonce, secret_version),
        };
        let auth_edit = AuthorizedMessageV1::new(edit_msg, &owner_sk);

        // Apply original + edit, then rebuild with decryption (mirrors the
        // network ingestion path). The edit must now be visible.
        room.room_state
            .apply_delta(
                &ChatRoomStateV1::default(),
                &params,
                &Some(ChatRoomStateV1Delta {
                    recent_messages: Some(vec![auth_original.clone(), auth_edit]),
                    ..Default::default()
                }),
            )
            .expect("applying original + edit must succeed");
        room.rebuild_private_actions_state();
        assert_eq!(
            room.room_state
                .recent_messages
                .effective_text(&auth_original),
            Some(edited_text.to_string()),
            "edit must be applied before the new message is sent"
        );

        // 3. Send a NEW message — the optimistic path runs apply_delta, whose
        //    private-room rebuild is public-only.
        let (new_ct, new_nonce) = crate::util::ecies::encrypt_with_symmetric_key(
            &secret,
            &TextContentV1::new("A brand new message".to_string()).encode(),
        );
        let new_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: (get_current_system_time() + std::time::Duration::from_secs(2)).into(),
            content: RoomMessageBody::private(
                CONTENT_TYPE_TEXT,
                TEXT_CONTENT_VERSION,
                new_ct,
                new_nonce,
                secret_version,
            ),
        };
        let auth_new = AuthorizedMessageV1::new(new_msg, &owner_sk);
        room.room_state
            .apply_delta(
                &ChatRoomStateV1::default(),
                &params,
                &Some(ChatRoomStateV1Delta {
                    recent_messages: Some(vec![auth_new]),
                    ..Default::default()
                }),
            )
            .expect("applying new message must succeed");

        // BUG REPRODUCTION: immediately after apply_delta (before the fix's
        // helper runs), the private edit has been wiped from actions_state.
        // The conversation render does
        //   `effective_text(msg).unwrap_or_else(|| decrypt original ciphertext)`
        // (see conversation.rs:210-214), so with the edit gone, `effective_text`
        // returns `None` and the UI falls back to decrypting the ORIGINAL
        // ciphertext — i.e. the message visibly reverts to its pre-edit text.
        // That is exactly the transient flicker #310 describes.
        assert!(
            !room.room_state.recent_messages.is_edited(&original_id),
            "sanity: apply_delta's public-only rebuild drops the private edit \
             (this is the bug being fixed)"
        );
        assert_eq!(
            room.room_state
                .recent_messages
                .effective_text(&auth_original),
            None,
            "with the edit wiped, effective_text falls through to decrypting \
             the original ciphertext — the UI shows the pre-edit text"
        );

        // FIX: re-derive the private actions_state synchronously, as the
        // optimistic handlers now do. The edit is restored — no flicker.
        room.rebuild_private_actions_state();
        assert_eq!(
            room.room_state
                .recent_messages
                .effective_text(&auth_original),
            Some(edited_text.to_string()),
            "rebuild_private_actions_state must restore the edit after the \
             optimistic new-message apply_delta (#310)"
        );

        // Broader class (#310): the wipe is NOT specific to message deltas.
        // `MessagesV1::apply_delta` ALWAYS ends with the public-only
        // rebuild_actions_state, even when the delta carries no
        // `recent_messages` at all — so sending a DM, editing a nickname,
        // or banning a member (member/member_info/direct_messages/secrets
        // deltas) wipes the private edit too. Verify an empty (non-message)
        // delta reproduces the wipe and that the helper restores it.
        room.room_state
            .apply_delta(
                &ChatRoomStateV1::default(),
                &params,
                &Some(ChatRoomStateV1Delta::default()),
            )
            .expect("applying an empty delta must succeed");
        assert!(
            !room.room_state.recent_messages.is_edited(&original_id),
            "an apply_delta with no recent_messages still wipes the private \
             edit — this is why DM/nickname/ban paths also revert (#310)"
        );
        room.rebuild_private_actions_state();
        assert_eq!(
            room.room_state
                .recent_messages
                .effective_text(&auth_original),
            Some(edited_text.to_string()),
            "rebuild_private_actions_state must restore the edit after ANY \
             optimistic apply_delta, not just message sends (#310)"
        );
    }

    /// Three messages by the owner, with an edit of the first, a deletion of
    /// the second and a reaction to the third. `seal` turns an action or a
    /// text into a message body. Returns the ids of the three.
    fn push_acted_on_messages(
        room: &mut RoomData,
        owner_sk: &SigningKey,
        text: impl Fn(&str) -> river_core::room_state::message::RoomMessageBody,
        action: impl Fn(
            river_core::room_state::content::ActionContentV1,
        ) -> river_core::room_state::message::RoomMessageBody,
    ) -> [MessageId; 3] {
        use river_core::room_state::content::ActionContentV1;
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1};
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        let start = get_current_system_time();
        let mut n = 0;
        let mut push = |content| {
            let msg = MessageV1 {
                room_owner: owner_id,
                author: owner_id,
                time: (start + std::time::Duration::from_secs(n)).into(),
                content,
            };
            n += 1;
            let msg = AuthorizedMessageV1::new(msg, owner_sk);
            let id = msg.id();
            room.room_state.recent_messages.messages.push(msg);
            id
        };
        let ids = [push(text("one")), push(text("two")), push(text("three"))];
        push(action(ActionContentV1::edit(ids[0].clone(), "ONE".into())));
        push(action(ActionContentV1::delete(ids[1].clone())));
        push(action(ActionContentV1::reaction(
            ids[2].clone(),
            "\u{1F44D}".into(),
        )));
        ids
    }

    /// A private room whose edit, deletion and reaction are sealed.
    fn private_room_with_actions() -> (RoomData, [MessageId; 3]) {
        use crate::util::ecies::encrypt_with_symmetric_key;
        use river_core::room_state::content::{
            TextContentV1, CONTENT_TYPE_TEXT, TEXT_CONTENT_VERSION,
        };
        use river_core::room_state::message::RoomMessageBody;
        let owner_sk = SigningKey::from_bytes(&[61u8; 32]);
        let mut room = make_private_owner_room(&owner_sk, &SigningKey::from_bytes(&[62u8; 32]));
        let (secret, version) = room.get_secret().map(|(s, v)| (*s, v)).unwrap();
        let ids = push_acted_on_messages(
            &mut room,
            &owner_sk,
            |text| {
                let (ct, nonce) = encrypt_with_symmetric_key(
                    &secret,
                    &TextContentV1::new(text.to_string()).encode(),
                );
                RoomMessageBody::private(
                    CONTENT_TYPE_TEXT,
                    TEXT_CONTENT_VERSION,
                    ct,
                    nonce,
                    version,
                )
            },
            |action| {
                let (ct, nonce) = encrypt_with_symmetric_key(&secret, &action.encode());
                RoomMessageBody::private_action(ct, nonce, version)
            },
        );
        room.rebuild_private_actions_state();
        assert_actions_in_effect(&room, &ids, "fixture");
        (room, ids)
    }

    fn assert_actions_in_effect(room: &RoomData, ids: &[MessageId; 3], when: &str) {
        let recent = &room.room_state.recent_messages;
        assert_eq!(
            recent.actions_state.edited_content.get(&ids[0]),
            Some(&"ONE".to_string()),
            "edit: {when}"
        );
        assert!(recent.is_deleted(&ids[1]), "deletion: {when}");
        assert!(
            recent
                .reactions(&ids[2])
                .is_some_and(|r| r.contains_key("\u{1F44D}")),
            "reaction: {when}"
        );
    }

    /// `state` as the network returns it: decoded, so with no actions cache.
    fn as_fetched(state: &ChatRoomStateV1) -> ChatRoomStateV1 {
        let fetched: ChatRoomStateV1 = crate::util::from_cbor_slice(&to_cbor_vec(state));
        assert!(fetched.recent_messages.actions_state == Default::default());
        fetched
    }

    /// A GET after a wake or a reconnect merges the network's state into the
    /// room. Private edits, deletions and reactions stay in effect.
    #[test]
    fn private_actions_survive_a_refresh_from_the_network() {
        let (mut room, ids) = private_room_with_actions();
        let fetched = as_fetched(&room.room_state);
        room.adopt_network_state(fetched).unwrap();
        assert_actions_in_effect(&room, &ids, "after a refresh");
    }

    /// An imported room's first state replaces a placeholder, and the secret
    /// that opens its actions can become usable in the same step.
    #[test]
    fn private_actions_apply_when_an_imported_room_gets_its_state() {
        let (mut room, ids) = private_room_with_actions();
        let fetched = as_fetched(&room.room_state);
        room.room_state = ChatRoomStateV1::default();
        assert!(room.is_awaiting_initial_sync());
        room.invitation_secrets = room.secrets.drain().collect();
        room.current_secret_version = None;
        room.adopt_network_state(fetched).unwrap();
        assert_actions_in_effect(&room, &ids, "after an import");
    }

    /// The same for a public room, whose decoded state has no actions either.
    #[test]
    fn public_actions_apply_when_an_imported_room_gets_its_state() {
        use river_core::room_state::message::RoomMessageBody;
        let owner_sk = SigningKey::from_bytes(&[63u8; 32]);
        let mut room = make_private_owner_room(&owner_sk, &SigningKey::from_bytes(&[64u8; 32]));
        room.room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: room.owner_id(),
                    ..Configuration::default()
                },
                &owner_sk,
            ),
            ..Default::default()
        };
        assert!(!room.is_private());
        let ids = push_acted_on_messages(
            &mut room,
            &owner_sk,
            |text| RoomMessageBody::public(text.to_string()),
            |action| {
                use river_core::room_state::content::{
                    ACTION_CONTENT_VERSION, CONTENT_TYPE_ACTION,
                };
                RoomMessageBody::public_raw(
                    CONTENT_TYPE_ACTION,
                    ACTION_CONTENT_VERSION,
                    action.encode(),
                )
            },
        );
        let fetched = as_fetched(&room.room_state);
        room.room_state = ChatRoomStateV1::default();
        room.adopt_network_state(fetched).unwrap();
        assert_actions_in_effect(&room, &ids, "after an import");
    }

    /// A sync pass writes the normalized state back to the room, and
    /// normalizing applies only public actions.
    #[test]
    fn private_actions_survive_the_normalized_write_back() {
        let (mut room, ids) = private_room_with_actions();
        let normalized = room.room_state.normalized(&room.parameters()).unwrap();
        assert!(!normalized.recent_messages.is_edited(&ids[0]));
        room.replace_room_state(normalized);
        assert_actions_in_effect(&room, &ids, "after the write-back");
    }

    /// An older delegate's copy merged into a room that is already on screen,
    /// and one of a room that is not loaded yet.
    #[test]
    fn private_actions_survive_an_import_from_an_older_delegate() {
        for already_loaded in [true, false] {
            let (live, ids) = private_room_with_actions();
            let owner = live.owner_vk;
            let mut stored = live.clone();
            stored.room_state = as_fetched(&live.room_state);
            stored.invitation_secrets = stored.secrets.drain().collect();
            stored.current_secret_version = None;
            let mut incoming = empty_rooms_for_merge();
            incoming.map.insert(owner, stored);
            let mut rooms = empty_rooms_for_merge();
            if already_loaded {
                rooms.map.insert(owner, live);
            }
            rooms.merge(incoming).unwrap();
            rooms.rebuild_unserialized();
            assert_actions_in_effect(&rooms.map[&owner], &ids, "after an import");
        }
    }

    /// A state the room refuses changes nothing, its actions included.
    #[test]
    fn a_refused_network_state_leaves_the_actions_in_effect() {
        let (mut room, ids) = private_room_with_actions();
        let before = room.room_state.clone();
        let mut bad = as_fetched(&before);
        // A member record the owner did not sign.
        bad.members.members.push(AuthorizedMember {
            member: Member {
                owner_member_id: room.owner_id(),
                invited_by: room.owner_id(),
                member_vk: SigningKey::from_bytes(&[65u8; 32]).verifying_key(),
            },
            signature: ed25519_dalek::Signature::from_bytes(&[0; 64]),
        });
        assert!(room.adopt_network_state(bad).is_err());
        assert!(room.room_state == before);
        assert_actions_in_effect(&room, &ids, "after a refusal");
    }

    /// The GET handler, the sync pass and the delegate merges are driven by
    /// signals and a socket no native test has, so this pins that they take
    /// whole states in through the methods tested above, and that the first two
    /// never assign `room_state` themselves.
    #[test]
    fn every_whole_state_path_rebuilds_the_actions() {
        let production = |full: &str| -> String {
            crate::util::strip_comments(full.split("mod tests {").next().unwrap())
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect()
        };
        let get = production(include_str!(
            "components/app/freenet_api/response_handler/get_response.rs"
        ));
        // The re-accept refresh, an existing room, and a backward probe.
        assert_eq!(get.matches("room_data.adopt_network_state(").count(), 3);
        // The join, which adds the member itself and then rebuilds.
        assert_eq!(get.matches("room_data.rebuild_actions_state()").count(), 1);
        let sync = production(include_str!(
            "components/app/freenet_api/room_synchronizer.rs"
        ));
        // Both write-backs of `process_rooms`.
        assert_eq!(sync.matches("rd.replace_room_state(").count(), 2);
        for src in [&get, &sync] {
            assert_eq!(src.matches(".room_state=").count(), 0);
        }
        // Rooms merged from a delegate: an import from an older one, and the
        // load on startup.
        let import = production(include_str!(
            "components/app/freenet_api/delegate_migration.rs"
        ));
        assert_eq!(import.matches("current.rebuild_unserialized()").count(), 1);
        let load = production(include_str!(
            "components/app/freenet_api/response_handler.rs"
        ));
        assert_eq!(load.matches("room_data.rebuild_actions_state()").count(), 1);
    }

    /// Fix 1 (#228 PR 2 v2): UI-side `rotate_secret` derives the new
    /// secret deterministically via `key_derivation::derive_room_secret`,
    /// so two replicas (UI + delegate, or two devices) produce the
    /// same byte value for the new secret.
    #[test]
    fn ui_rotation_uses_deterministic_derivation() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        let mut room = make_private_owner_room(&owner_sk, &member_sk);

        // Capture pre-rotation state.
        let pre_version = room.room_state.secrets.current_version;
        assert_eq!(pre_version, 0);

        // Rotate.
        let _delta = room
            .rotate_secret()
            .expect("rotation must succeed for private owner room");

        // The new secret must equal the deterministic derivation.
        let expected = river_core::key_derivation::derive_room_secret(
            &owner_sk.to_bytes(),
            &owner_vk,
            pre_version + 1,
        );
        let (actual, version) = room.get_secret().expect("post-rotation secret must exist");
        assert_eq!(version, pre_version + 1);
        assert_eq!(*actual, expected);
    }

    /// Both the UI rotate_secret and the delegate's rotation pipeline
    /// (which both call `derive_room_secret`) produce byte-identical
    /// secrets for the same `(owner_seed, owner_vk, version)`. Concurrent
    /// rotation by both paths therefore converges via the contract's
    /// duplicate-version dedup.
    #[test]
    fn ui_and_delegate_rotation_produce_identical_secrets() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.rotate_secret().expect("rotation must succeed");

        let (ui_secret, ui_version) = {
            let (s, v) = room.get_secret().unwrap();
            (*s, v)
        };
        assert_eq!(ui_version, 1);

        // The delegate's rotation pipeline calls
        // `derive_room_secret(&signing_key_seed, &owner_vk, new_version)`
        // for the same `new_version`. With identical inputs across both
        // paths, the secret must match byte-for-byte.
        let delegate_secret =
            river_core::key_derivation::derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 1);
        assert_eq!(ui_secret, delegate_secret);
    }

    /// Regression test for freenet/river#247: leaving a room must add it
    /// to `removed_rooms` so subsequent merges (e.g. legacy-delegate
    /// migration) don't silently re-add the room.
    ///
    /// Scenario:
    /// 1. User has room R in `map`.
    /// 2. User leaves R via `leave_room(R)` — should remove from `map`
    ///    AND add R's owner VK to `removed_rooms`.
    /// 3. On reload, the legacy migration produces a `Rooms` value that
    ///    still contains R (because legacy delegate's stored rooms_data
    ///    was never purged when superseded).
    /// 4. `current_rooms.merge(legacy_rooms)` must NOT re-add R.
    #[test]
    fn leave_room_tombstone_prevents_merge_re_adding() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        let room_data = {
            let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
            let mut state = ChatRoomStateV1 {
                configuration: config,
                ..Default::default()
            };
            let member = Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: member_sk.verifying_key(),
            };
            state
                .members
                .members
                .push(AuthorizedMember::new(member, &owner_sk));
            let params = ChatRoomParametersV1 { owner: owner_vk };
            let params_bytes = to_cbor_vec(&params);
            let contract_key = ContractKey::from_params_and_code(
                Parameters::from(params_bytes),
                ContractCode::from(ROOM_CONTRACT_WASM),
            );
            RoomData {
                owner_vk,
                room_state: state,
                self_sk: Some(member_sk.clone()),
                self_vk: None,
                contract_key,
                last_read_message_id: None,
                secrets: HashMap::new(),
                current_secret_version: None,
                last_secret_rotation: None,
                key_migrated_to_delegate: false,
                self_authorized_member: None,
                invite_chain: vec![],
                self_member_info: None,
                self_nickname: None,
                previous_contract_key: None,
                rekey_merge: Default::default(),
                own_purges: Default::default(),
                read_ahead: Default::default(),
                invitation_secrets: BTreeMap::new(),
            }
        };

        let mut current = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        current.map.insert(owner_vk, room_data.clone());

        // Step 2: leave the room.
        current.leave_room(owner_vk);
        assert!(!current.map.contains_key(&owner_vk));
        assert!(current.removed_rooms.contains(&owner_vk));

        // Step 3: legacy-delegate snapshot still has the room.
        let mut legacy = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        legacy.map.insert(owner_vk, room_data);

        // Step 4: merge must not re-add.
        current.merge(legacy).expect("merge");
        assert!(
            !current.map.contains_key(&owner_vk),
            "merge must respect the removed_rooms tombstone"
        );
        assert!(
            current.removed_rooms.contains(&owner_vk),
            "tombstone must survive the merge"
        );
    }

    // ---- Room display-order (drag-and-drop reorder) helpers ----

    fn vk_from_seed(seed: u8) -> VerifyingKey {
        SigningKey::from_bytes(&[seed; 32]).verifying_key()
    }

    fn minimal_room_data(owner_vk: VerifyingKey) -> RoomData {
        super::test_minimal_room_data(owner_vk)
    }

    fn rooms_with_keys(keys: &[VerifyingKey]) -> Rooms {
        let mut rooms = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        for vk in keys {
            rooms.map.insert(*vk, minimal_room_data(*vk));
        }
        rooms
    }

    /// With no manual order, rooms render in a deterministic (key-byte) order
    /// rather than arbitrary `HashMap` order — and a manually-positioned room
    /// leads, with the rest following in the deterministic tail.
    #[test]
    fn ordered_room_keys_is_deterministic_with_positioned_lead() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);

        // No manual order: pure deterministic key-byte sort.
        let mut expected_sorted = keys.clone();
        expected_sorted.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        assert_eq!(rooms.ordered_room_keys(), expected_sorted);

        // Position the third key first; the other two follow sorted.
        rooms.room_order = vec![keys[2]];
        let ordered = rooms.ordered_room_keys();
        assert_eq!(ordered[0], keys[2]);
        let mut rest = [keys[0], keys[1]];
        rest.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        assert_eq!(&ordered[1..], &rest[..]);
    }

    /// A stale `room_order` entry for a room no longer in `map` is ignored,
    /// not rendered as a phantom row.
    #[test]
    fn ordered_room_keys_ignores_stale_order_entries() {
        let keys: Vec<VerifyingKey> = (1..=2).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        let ghost = vk_from_seed(99);
        rooms.room_order = vec![ghost, keys[0]];
        let ordered = rooms.ordered_room_keys();
        assert!(!ordered.contains(&ghost));
        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0], keys[0]);
    }

    /// Dragging the last room onto the first lands it immediately before the
    /// first, materialising the full order, with the others' relative order
    /// preserved.
    #[test]
    fn move_room_drops_before_target() {
        let keys: Vec<VerifyingKey> = (1..=4).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        let base = rooms.ordered_room_keys();

        rooms.move_room(base[3], base[0]);
        let after = rooms.ordered_room_keys();
        assert_eq!(after, vec![base[3], base[0], base[1], base[2]]);
        // The full order is now persisted (every current room, no stale keys).
        assert_eq!(rooms.room_order, after);
    }

    /// Dragging a room downward (above→below its target) also lands it
    /// immediately before the target, accounting for the index shift caused
    /// by removing the dragged item first.
    #[test]
    fn move_room_downward_inserts_before_target() {
        let keys: Vec<VerifyingKey> = (1..=4).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        let base = rooms.ordered_room_keys();

        // Move base[0] so it sits just before base[2].
        rooms.move_room(base[0], base[2]);
        let after = rooms.ordered_room_keys();
        assert_eq!(after, vec![base[1], base[0], base[2], base[3]]);
    }

    /// `move_room` no-ops on a self-drop or an unknown key rather than
    /// corrupting the order.
    #[test]
    fn move_room_noops_on_self_or_unknown() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);

        rooms.move_room(keys[0], keys[0]);
        assert!(rooms.room_order.is_empty(), "self-drop must not reorder");

        let ghost = vk_from_seed(99);
        rooms.move_room(ghost, keys[0]);
        assert!(
            rooms.room_order.is_empty(),
            "unknown dragged key is a no-op"
        );

        rooms.move_room(keys[0], ghost);
        // Unknown target falls back to appending dragged at the end; the order
        // still contains exactly the live rooms.
        assert_eq!(rooms.room_order.len(), keys.len());
        for k in &keys {
            assert!(rooms.room_order.contains(k));
        }
    }

    /// `move_room_up` swaps a room with the one above it, materialising the
    /// full order from the deterministic baseline (the touch-friendly analog of
    /// dragging a row up one slot — freenet/river#348).
    #[test]
    fn move_room_up_swaps_with_previous() {
        let keys: Vec<VerifyingKey> = (1..=4).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        let base = rooms.ordered_room_keys();

        rooms.move_room_up(base[2]);
        let after = rooms.ordered_room_keys();
        assert_eq!(after, vec![base[0], base[2], base[1], base[3]]);
        // The full order is now persisted (every current room, no stale keys).
        assert_eq!(rooms.room_order, after);
    }

    /// `move_room_down` swaps a room with the one below it.
    #[test]
    fn move_room_down_swaps_with_next() {
        let keys: Vec<VerifyingKey> = (1..=4).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        let base = rooms.ordered_room_keys();

        rooms.move_room_down(base[1]);
        let after = rooms.ordered_room_keys();
        assert_eq!(after, vec![base[0], base[2], base[1], base[3]]);
        assert_eq!(rooms.room_order, after);
    }

    /// Moving up the first room (or down the last room) is a no-op — the
    /// boundary controls are disabled in the UI, but the helper must not
    /// corrupt the order even if called.
    #[test]
    fn move_room_up_down_noop_at_boundaries() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        let base = rooms.ordered_room_keys();

        rooms.move_room_up(base[0]);
        assert!(
            rooms.room_order.is_empty(),
            "moving the first room up must not reorder or materialise"
        );

        rooms.move_room_down(base[2]);
        assert!(
            rooms.room_order.is_empty(),
            "moving the last room down must not reorder or materialise"
        );

        // Unknown key is also a no-op.
        let ghost = vk_from_seed(99);
        rooms.move_room_up(ghost);
        rooms.move_room_down(ghost);
        assert!(rooms.room_order.is_empty(), "unknown key is a no-op");
    }

    /// Repeated up/down moves round-trip back to the starting order — the
    /// swap-adjacent helpers are exact inverses of each other.
    #[test]
    fn move_room_up_then_down_round_trips() {
        let keys: Vec<VerifyingKey> = (1..=4).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        let base = rooms.ordered_room_keys();

        rooms.move_room_down(base[1]);
        rooms.move_room_up(base[1]);
        assert_eq!(rooms.ordered_room_keys(), base);
    }

    /// Leaving a room drops it from the manual order.
    #[test]
    fn leave_room_prunes_room_order() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        rooms.room_order = vec![keys[0], keys[1], keys[2]];
        rooms.leave_room(keys[1]);
        assert_eq!(rooms.room_order, vec![keys[0], keys[2]]);
    }

    /// A source carrying only list-level prefs (a `rooms_meta`), no rooms.
    fn meta_only(order: Vec<VerifyingKey>) -> Rooms {
        let mut rooms = rooms_with_keys(&[]);
        rooms.room_order = order;
        rooms
    }

    /// freenet/river#802 cause 1: a room whose order entry arrives before the
    /// room itself (a migration delivering the order first, or a room from an
    /// older generation arriving after the newer one's `rooms_meta`) keeps the
    /// user's position. Before the fix `merge` pruned the entry, so the room
    /// was appended in key-byte order when it arrived and the next save
    /// persisted the reshuffled order.
    #[test]
    fn merge_keeps_position_of_a_room_that_arrives_after_its_order() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        // The user's order is deliberately not the key-byte order.
        let mut user_order = keys.clone();
        user_order.sort_by(|a, b| b.as_bytes().cmp(a.as_bytes()));

        let mut rooms = rooms_with_keys(&[]);
        rooms
            .merge(meta_only(user_order.clone()))
            .expect("merge meta");
        // Rooms then arrive one at a time, in key-byte order (the order a walk
        // fetches them in). At every step the rail shows the user's order.
        let mut arrival = keys.clone();
        arrival.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        for (i, vk) in arrival.iter().enumerate() {
            rooms.merge(rooms_with_keys(&[*vk])).expect("merge room");
            let expected: Vec<VerifyingKey> = user_order
                .iter()
                .filter(|k| arrival[..=i].contains(k))
                .copied()
                .collect();
            assert_eq!(rooms.ordered_room_keys(), expected, "after room {i}");
        }
        assert_eq!(rooms.room_order, user_order);
    }

    /// freenet/river#802 cause 1, the lasting form: the order arrives with
    /// only some of its rooms, and the rest arrive later.
    #[test]
    fn merge_keeps_position_of_a_late_room() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        let mut user_order = keys.clone();
        user_order.sort_by(|a, b| b.as_bytes().cmp(a.as_bytes()));
        // The newest generation has two of the rooms and the full order...
        let mut newer = rooms_with_keys(&[user_order[1], user_order[2]]);
        newer.room_order = user_order.clone();
        let mut rooms = rooms_with_keys(&[]);
        rooms.merge(newer).expect("merge newer");
        // ...and the first room only arrives later (an older generation).
        rooms
            .merge(rooms_with_keys(&[user_order[0]]))
            .expect("merge late room");
        assert_eq!(rooms.ordered_room_keys(), user_order);
    }

    /// The per-room load path: `apply_meta` over a map missing a room (its
    /// slot failed to load this time) keeps that room's entry, so it is in its
    /// place when it does load and a save in between does not drop it.
    #[test]
    fn apply_meta_keeps_entries_for_rooms_not_loaded() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&[keys[0], keys[1]]);
        rooms.apply_meta(RoomsMeta {
            room_order: vec![keys[2], keys[1], keys[0]],
            ..Default::default()
        });
        assert_eq!(rooms.room_order, vec![keys[2], keys[1], keys[0]]);
        assert_eq!(rooms.ordered_room_keys(), vec![keys[1], keys[0]]);
        rooms
            .merge(rooms_with_keys(&[keys[2]]))
            .expect("merge late room");
        assert_eq!(rooms.ordered_room_keys(), vec![keys[2], keys[1], keys[0]]);
    }

    /// A room the user left loses its order entry on every path, so the list
    /// cannot accumulate entries for rooms that are gone.
    #[test]
    fn tombstoned_rooms_lose_their_order_entry() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        // apply_meta over a load that read the room as a tombstone.
        let mut loaded = rooms_with_keys(&[keys[0], keys[2]]);
        loaded.removed_rooms.insert(keys[1]);
        loaded.apply_meta(RoomsMeta {
            room_order: vec![keys[2], keys[1], keys[0]],
            ..Default::default()
        });
        assert_eq!(loaded.room_order, vec![keys[2], keys[0]]);

        // merge: an incoming order naming a room this device left.
        let mut local = rooms_with_keys(&[keys[0]]);
        local.leave_room(keys[1]);
        local
            .merge(meta_only(vec![keys[1], keys[0]]))
            .expect("merge");
        assert_eq!(local.room_order, vec![keys[0]]);

        // merge: an incoming tombstone for a room this device had ordered.
        let mut local = rooms_with_keys(&keys);
        local.room_order = vec![keys[2], keys[1], keys[0]];
        let mut incoming = rooms_with_keys(&[]);
        incoming.removed_rooms.insert(keys[1]);
        local
            .merge_from_source(
                incoming,
                SOURCE_RANK_AUTHORITATIVE,
                MergeAuthority::Authoritative,
                &mut MergeRanks::default(),
            )
            .expect("merge tombstone");
        assert!(
            !local.map.contains_key(&keys[1]),
            "premise: the leave applied"
        );
        assert_eq!(local.room_order, vec![keys[2], keys[0]]);
    }

    /// Reordering while some ordered rooms have not arrived yet keeps those
    /// rooms' entries next to their old neighbours, so a drag during a
    /// migration does not send the rooms still to come to the bottom.
    #[test]
    fn reordering_keeps_entries_for_rooms_not_yet_arrived() {
        let keys: Vec<VerifyingKey> = (1..=4).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&[keys[0], keys[1], keys[3]]);
        // keys[2] is ordered between keys[1] and keys[3] but not here yet.
        rooms.room_order = vec![keys[0], keys[1], keys[2], keys[3]];
        rooms.move_room(keys[3], keys[0]);
        assert_eq!(rooms.ordered_room_keys(), vec![keys[3], keys[0], keys[1]]);
        rooms
            .merge(rooms_with_keys(&[keys[2]]))
            .expect("merge late room");
        assert_eq!(
            rooms.ordered_room_keys(),
            vec![keys[3], keys[0], keys[1], keys[2]]
        );
        // Every mover, on a room it really moves. keys[2] (absent) sits
        // between keys[0] and keys[1], and stays right after keys[0].
        type Mover = fn(&mut Rooms, VerifyingKey);
        for (name, mv, room, expected) in [
            (
                "to_end",
                Rooms::move_room_to_end as Mover,
                keys[0],
                vec![keys[1], keys[0], keys[2]],
            ),
            (
                "up",
                Rooms::move_room_up as Mover,
                keys[1],
                vec![keys[1], keys[0], keys[2]],
            ),
            (
                "down",
                Rooms::move_room_down as Mover,
                keys[0],
                vec![keys[1], keys[0], keys[2]],
            ),
        ] {
            let mut rooms = rooms_with_keys(&[keys[0], keys[1]]);
            rooms.room_order = vec![keys[0], keys[2], keys[1]];
            mv(&mut rooms, room);
            assert_eq!(rooms.ordered_room_keys(), vec![keys[1], keys[0]], "{name}");
            assert_eq!(rooms.room_order, expected, "{name}");
            rooms
                .merge(rooms_with_keys(&[keys[2]]))
                .expect("merge late room");
            assert_eq!(rooms.ordered_room_keys(), expected, "{name}");
        }
    }

    /// Merge keeps this device's order authoritative and adopts incoming-only
    /// keys. An entry for a room not in `map` is kept (it may still arrive,
    /// freenet/river#802) and is never rendered.
    #[test]
    fn merge_unions_room_order() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        // Local has all three rooms, ordered [k3, k1] (k2 unpositioned).
        let mut local = rooms_with_keys(&keys);
        local.room_order = vec![keys[2], keys[0]];

        // Incoming order references k2 (live) and a ghost (not in any map).
        let ghost = vk_from_seed(99);
        let mut incoming = rooms_with_keys(&keys);
        incoming.room_order = vec![keys[1], ghost];

        local.merge(incoming).expect("merge");
        // k3,k1 from local; k2 adopted from incoming; the ghost kept after it
        // (its incoming neighbour) but not rendered.
        assert_eq!(local.room_order, vec![keys[2], keys[0], keys[1], ghost]);
        assert_eq!(local.ordered_room_keys(), vec![keys[2], keys[0], keys[1]]);
    }

    /// `merge_room_order` keeps the base order and places each missing entry
    /// beside its neighbours in the other order.
    #[test]
    fn merge_room_order_places_missing_entries_by_their_neighbours() {
        let k: Vec<VerifyingKey> = (1..=6).map(vk_from_seed).collect();
        // Empty base adopts the other order verbatim.
        let mut base = Vec::new();
        merge_room_order(&mut base, &[k[2], k[0], k[1]], |_| false);
        assert_eq!(base, vec![k[2], k[0], k[1]]);
        // A missing entry with no placed predecessor goes before its placed
        // successor; one with a placed predecessor goes right after it.
        let mut base = vec![k[1], k[3]];
        merge_room_order(&mut base, &[k[0], k[1], k[2], k[3], k[4]], |_| false);
        assert_eq!(base, vec![k[0], k[1], k[2], k[3], k[4]]);
        // Base order wins for the rooms it places, even against `other`.
        let mut base = vec![k[3], k[1]];
        merge_room_order(&mut base, &[k[1], k[2], k[3]], |_| false);
        assert_eq!(base, vec![k[3], k[1], k[2]]);
        // No anchor at all: appended. Skipped entries are not inserted, and
        // duplicates in `other` are not duplicated.
        let mut base = vec![k[5]];
        merge_room_order(&mut base, &[k[0], k[4], k[0], k[1]], |vk| *vk == k[4]);
        assert_eq!(base, vec![k[5], k[0], k[1]]);
    }

    /// The tail drop zone path: `move_room_to_end` puts a room last regardless
    /// of where it started, materialising the full order.
    #[test]
    fn move_room_to_end_appends() {
        let keys: Vec<VerifyingKey> = (1..=4).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        let base = rooms.ordered_room_keys();

        rooms.move_room_to_end(base[0]);
        let after = rooms.ordered_room_keys();
        assert_eq!(after, vec![base[1], base[2], base[3], base[0]]);
        assert_eq!(rooms.room_order, after);

        // Already-last stays last; unknown key is a no-op.
        rooms.move_room_to_end(base[0]);
        assert_eq!(rooms.ordered_room_keys(), after);
        rooms.move_room_to_end(vk_from_seed(99));
        assert_eq!(rooms.ordered_room_keys(), after);
    }

    /// Persistence round-trip: a populated `room_order` must survive the same
    /// ciborium encode/decode the delegate save/load path uses. `room_order`
    /// is a `Vec<VerifyingKey>`, a serde shape this blob hadn't exercised
    /// before — pin it so a future `VerifyingKey` serde change can't silently
    /// drop the user's drag order.
    #[test]
    fn rooms_round_trip_preserves_room_order() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        let mut rooms = rooms_with_keys(&keys);
        // A non-trivial order (not the deterministic default).
        rooms.room_order = vec![keys[2], keys[0], keys[1]];

        let mut buf: Vec<u8> = Vec::new();
        ciborium::ser::into_writer(&rooms, &mut buf).unwrap();
        let decoded: Rooms = ciborium::de::from_reader(buf.as_slice()).unwrap();

        assert_eq!(decoded.room_order, vec![keys[2], keys[0], keys[1]]);
        assert_eq!(decoded.ordered_room_keys(), vec![keys[2], keys[0], keys[1]]);
    }

    /// Per-room persistence (freenet/river#345 / #65): a `RoomSlot::Present`
    /// must survive the same ciborium encode/decode the per-room save/load path
    /// uses, carrying the full `RoomData`. Pins the on-disk slot format so a
    /// future serde change to `RoomData` can't silently corrupt a stored room.
    #[test]
    fn room_slot_present_round_trips() {
        let vk = vk_from_seed(7);
        let slot = RoomSlot::Present(Box::new(minimal_room_data(vk)));
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&slot, &mut buf).unwrap();
        let decoded: RoomSlot = ciborium::de::from_reader(buf.as_slice()).unwrap();
        match decoded {
            RoomSlot::Present(room) => assert_eq!(room.owner_vk, vk),
            RoomSlot::Tombstone => panic!("expected Present, got Tombstone"),
        }
    }

    /// A `RoomSlot::Tombstone` round-trips (the per-room leave marker).
    #[test]
    fn room_slot_tombstone_round_trips() {
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&RoomSlot::Tombstone, &mut buf).unwrap();
        let decoded: RoomSlot = ciborium::de::from_reader(buf.as_slice()).unwrap();
        assert!(matches!(decoded, RoomSlot::Tombstone));
    }

    /// `to_meta` → ciborium → `apply_meta` round-trips the list-level view
    /// preferences. An order entry for a room the reconstructed `map` lacks is
    /// kept (its slot may have failed to load, freenet/river#802) and is not
    /// rendered.
    #[test]
    fn rooms_meta_round_trips_through_apply_meta() {
        let keys: Vec<VerifyingKey> = (1..=3).map(vk_from_seed).collect();
        let ghost = vk_from_seed(88);
        let mut source = rooms_with_keys(&keys);
        source.current_room_key = Some(keys[1]);
        source
            .notification_modes
            .insert(keys[0], NotificationMode::Muted);
        // Include a ghost the reconstructed map won't have.
        source.room_order = vec![keys[2], keys[0], ghost];

        let meta = source.to_meta();
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&meta, &mut buf).unwrap();
        let decoded: RoomsMeta = ciborium::de::from_reader(buf.as_slice()).unwrap();

        // Reconstruct only the real rooms (per-room slots), then apply meta.
        let mut reconstructed = rooms_with_keys(&keys);
        reconstructed.apply_meta(decoded);

        assert_eq!(reconstructed.current_room_key, Some(keys[1]));
        assert_eq!(
            reconstructed.notification_modes.get(&keys[0]),
            Some(&NotificationMode::Muted)
        );
        // Order preserved, ghost included but not rendered.
        assert_eq!(reconstructed.room_order, vec![keys[2], keys[0], ghost]);
        assert_eq!(&reconstructed.ordered_room_keys()[..2], &[keys[2], keys[0]]);
        assert!(!reconstructed.ordered_room_keys().contains(&ghost));
    }

    /// Backward-compat: a `rooms_data` blob serialised before this PR
    /// does not contain the `removed_rooms` field. `#[serde(default)]`
    /// must populate it as an empty set so existing users' delegate
    /// state deserialises cleanly on first load post-deploy.
    #[test]
    fn rooms_deserialises_pre_247_blob_with_default_removed_rooms() {
        // Pre-#247 shape: just `map` and `current_room_key`. Build a
        // ciborium-encoded representation by hand. Map type 0xa2 = 2
        // entries; text "map" → empty map; text "current_room_key" → null.
        // Equivalent to ciborium-encoding a small adhoc serde struct.
        #[derive(Serialize)]
        struct LegacyRooms {
            map: HashMap<VerifyingKey, RoomData>,
            current_room_key: Option<VerifyingKey>,
        }
        let legacy = LegacyRooms {
            map: HashMap::new(),
            current_room_key: None,
        };
        let mut buf: Vec<u8> = Vec::new();
        ciborium::ser::into_writer(&legacy, &mut buf).unwrap();
        let decoded: Rooms = ciborium::de::from_reader(buf.as_slice()).unwrap();
        assert!(decoded.removed_rooms.is_empty());
        assert!(decoded.map.is_empty());
        assert!(decoded.current_room_key.is_none());
        // The new drag-order field must also default cleanly for old blobs.
        assert!(decoded.room_order.is_empty());
    }

    /// Round-trip: serialise a `Rooms` containing a tombstone, deserialise,
    /// and verify the tombstone survives. This pins the wire-format for
    /// the new field so a future serde rename / shape change can't drop
    /// the tombstone silently.
    #[test]
    fn rooms_round_trip_preserves_removed_rooms_tombstone() {
        let mut rng = rand::thread_rng();
        let vk = SigningKey::generate(&mut rng).verifying_key();
        let mut original = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        original.removed_rooms.insert(vk);

        let mut buf: Vec<u8> = Vec::new();
        ciborium::ser::into_writer(&original, &mut buf).unwrap();
        let decoded: Rooms = ciborium::de::from_reader(buf.as_slice()).unwrap();
        assert!(decoded.removed_rooms.contains(&vk));
    }

    /// Tombstone-clear semantics: an empty `removed_rooms` is implicit
    /// for new rooms; a tombstoned key that's re-cleared (e.g. by
    /// invitation accept) must NOT block the next merge.
    #[test]
    fn cleared_tombstone_allows_merge_to_re_add() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        let room_data = {
            let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
            let state = ChatRoomStateV1 {
                configuration: config,
                ..Default::default()
            };
            let params = ChatRoomParametersV1 { owner: owner_vk };
            let params_bytes = to_cbor_vec(&params);
            let contract_key = ContractKey::from_params_and_code(
                Parameters::from(params_bytes),
                ContractCode::from(ROOM_CONTRACT_WASM),
            );
            RoomData {
                owner_vk,
                room_state: state,
                self_sk: Some(member_sk),
                self_vk: None,
                contract_key,
                last_read_message_id: None,
                secrets: HashMap::new(),
                current_secret_version: None,
                last_secret_rotation: None,
                key_migrated_to_delegate: false,
                self_authorized_member: None,
                invite_chain: vec![],
                self_member_info: None,
                self_nickname: None,
                previous_contract_key: None,
                rekey_merge: Default::default(),
                own_purges: Default::default(),
                read_ahead: Default::default(),
                invitation_secrets: BTreeMap::new(),
            }
        };

        let mut current = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        // Step 1: leave the room.
        current.leave_room(owner_vk);
        // Step 2: simulate explicit rejoin clearing the tombstone (what
        // the invitation-accept and import-identity paths do).
        current.removed_rooms.remove(&owner_vk);
        // Step 3: merge an incoming snapshot that has the room.
        let mut incoming = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        incoming.map.insert(owner_vk, room_data);
        current.merge(incoming).expect("merge");
        // Room must be back since the tombstone was cleared.
        assert!(current.map.contains_key(&owner_vk));
        assert!(!current.removed_rooms.contains(&owner_vk));
    }

    /// Merge unions tombstones from both sides — if EITHER side has the
    /// room in `removed_rooms`, it must stay out (and any matching
    /// `map` entry on the receiver side is dropped).
    #[test]
    fn merge_unions_removed_rooms_tombstones() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let member_sk = SigningKey::generate(&mut rng);

        let room_data = {
            let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
            let state = ChatRoomStateV1 {
                configuration: config,
                ..Default::default()
            };
            let params = ChatRoomParametersV1 { owner: owner_vk };
            let params_bytes = to_cbor_vec(&params);
            let contract_key = ContractKey::from_params_and_code(
                Parameters::from(params_bytes),
                ContractCode::from(ROOM_CONTRACT_WASM),
            );
            RoomData {
                owner_vk,
                room_state: state,
                self_sk: Some(member_sk),
                self_vk: None,
                contract_key,
                last_read_message_id: None,
                secrets: HashMap::new(),
                current_secret_version: None,
                last_secret_rotation: None,
                key_migrated_to_delegate: false,
                self_authorized_member: None,
                invite_chain: vec![],
                self_member_info: None,
                self_nickname: None,
                previous_contract_key: None,
                rekey_merge: Default::default(),
                own_purges: Default::default(),
                read_ahead: Default::default(),
                invitation_secrets: BTreeMap::new(),
            }
        };

        // Receiver has the room in `map`. Sender has it in `removed_rooms`.
        // After merge, neither side has it.
        let mut receiver = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        receiver.map.insert(owner_vk, room_data);
        let mut sender = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        sender.removed_rooms.insert(owner_vk);

        receiver.merge(sender).expect("merge");
        assert!(!receiver.map.contains_key(&owner_vk));
        assert!(receiver.removed_rooms.contains(&owner_vk));
    }

    /// Rotation refuses to wrap when the current version is `u32::MAX`,
    /// matching the same guard in the delegate pipeline (Fix 9).
    /// Regression test for Bug #3 PR B (Ivvor 2026-05-17): the UI
    /// synchronous fast-path used on ban / manual-rotate must back-fill
    /// prior-version blobs for any current member who lacks them in the
    /// room state. Before PR B the UI only emitted blobs at `new_version`,
    /// so a freshly-joined invitee who arrived between rotations could
    /// never recover v0 to decrypt the room name / pre-join messages.
    ///
    /// Setup: room at v0 with owner's blob only (the invitee was added
    /// after rotation kicked off, so they have no v0 blob yet). Rotate
    /// to v1 and assert the emitted set includes (member, 0) — back-fill
    /// — and (owner, 1) + (member, 1).
    #[test]
    fn ui_rotation_backfills_prior_versions_for_new_member() {
        use std::collections::BTreeSet;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let member_vk = member_sk.verifying_key();
        let member_id = MemberId::from(&member_vk);

        let mut room = make_private_owner_room(&owner_sk, &member_sk);

        // Seed state to look like a real post-create room: owner has a
        // v0 encrypted_secrets entry (because they sealed the room name
        // under it), but the just-added member does NOT — they joined
        // after v0 was created.
        let v0_secret = *room
            .secrets
            .get(&0)
            .expect("v0 secret seeded by make_private_owner_room");
        let (ct, n, ek) = encrypt_secret_for_member(&v0_secret, &owner_vk);
        let owner_v0_blob = AuthorizedEncryptedSecretForMember::new(
            EncryptedSecretForMemberV1 {
                member_id: owner_id,
                secret_version: 0,
                ciphertext: ct,
                nonce: n,
                sender_ephemeral_public_key: ek.to_bytes(),
                provider: owner_id,
            },
            &owner_sk,
        );
        room.room_state.secrets.encrypted_secrets = vec![owner_v0_blob];
        publish_kem_keys(&mut room, &[&owner_sk, &member_sk]);

        // Rotate via the UI fast-path.
        let delta = room
            .rotate_secret()
            .expect("rotation must succeed for private owner room");

        assert!(
            delta.new_encrypted_secrets.is_empty(),
            "a rotation emits no X25519-only blob"
        );
        let emitted: BTreeSet<(MemberId, u32)> = delta
            .new_encrypted_secrets_v2
            .iter()
            .map(|s| (s.secret.member_id, s.secret.secret_version))
            .collect();

        // The owner holds v0 only as a v1 blob, so its v2 blob at v0 is
        // emitted too (the v1 blob is dropped once v2 covers it).
        assert!(emitted.contains(&(owner_id, 0)));
        // The CRITICAL back-fill assertion: member gets v0 even though
        // we're rotating to v1.
        assert!(
            emitted.contains(&(member_id, 0)),
            "UI rotation must back-fill (member, 0); emitted: {:?}",
            emitted
        );
        // Both members get v1.
        assert!(
            emitted.contains(&(owner_id, 1)),
            "owner must get (owner, 1)"
        );
        assert!(
            emitted.contains(&(member_id, 1)),
            "member must get (member, 1)"
        );

        // The back-filled v0 blob must actually decrypt to the room's
        // real v0 secret (not a re-derived one). This is the
        // confidentiality-preservation half of the bug.
        let mut secrets = room.room_state.secrets.clone();
        secrets
            .member_key_wraps
            .extend(delta.new_member_key_wraps.clone());
        secrets
            .encrypted_secrets_v2
            .extend(delta.new_encrypted_secrets_v2.clone());
        let readable = river_core::pq_secrets::secrets_for_member(&member_sk, &owner_vk, &secrets);
        assert_eq!(
            readable.get(&0).copied(),
            Some(v0_secret),
            "back-filled v0 must equal the actual v0 the room was sealed under"
        );
    }

    #[test]
    fn ui_rotation_bails_at_max_version() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);

        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        room.room_state.secrets.current_version = u32::MAX;

        let res = room.rotate_secret();
        assert!(res.is_err());
        assert!(
            res.unwrap_err().contains("u32::MAX"),
            "rotation must refuse to wrap version"
        );
    }

    // ====================================================================
    // #251: repopulate_secrets_from_state must run on every network state
    // ingestion path, not just initial GET / load-rooms. Before #251 only
    // the initial-load paths repopulated `room_data.secrets`, so the
    // delegate's PR #245 back-fill of `encrypted_secrets` (which arrives
    // in a subsequent state update) never made it into the in-memory map
    // and the new member rendered everything as `[Encrypted message -
    // secret vN not available]` until they hard-refreshed.
    // ====================================================================

    /// Fixture: build a private room state from the INVITEE perspective —
    /// owner config, invitee is a member, version record exists for `v0`,
    /// but `encrypted_secrets` is empty (the bug's initial GET case).
    /// The local `secrets` HashMap is also empty.
    fn make_private_invitee_room(
        owner_sk: &SigningKey,
        invitee_sk: &SigningKey,
    ) -> ([u8; 32], RoomData) {
        let owner_vk = owner_sk.verifying_key();
        let invitee_vk = invitee_sk.verifying_key();
        let owner_id: MemberId = owner_vk.into();

        let mut config = Configuration {
            owner_member_id: owner_id,
            privacy_mode: PrivacyMode::Private,
            ..Configuration::default()
        };
        config.configuration_version = 1;

        let mut room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, owner_sk),
            ..Default::default()
        };
        // Every client writes the owner's record at creation; a rotation
        // needs it to carry the owner's post-quantum key.
        room_state
            .member_info
            .member_info
            .push(keyed_owner_record(owner_sk));

        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: invitee_vk,
        };
        room_state
            .members
            .members
            .push(AuthorizedMember::new(member, owner_sk));
        push_join_event(&mut room_state, &owner_vk, invitee_sk);

        let v0_secret =
            river_core::key_derivation::derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 0);
        let v0_record = SecretVersionRecordV1 {
            version: 0,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: get_current_system_time().into(),
        };
        room_state
            .secrets
            .versions
            .push(AuthorizedSecretVersionRecord::new(v0_record, owner_sk));
        room_state.secrets.current_version = 0;
        // Deliberately leave encrypted_secrets empty — this is the
        // post-subscribe / pre-back-fill state.

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_key = ContractKey::from_params_and_code(
            Parameters::from(params_bytes),
            ContractCode::from(ROOM_CONTRACT_WASM),
        );

        let room = RoomData {
            owner_vk,
            room_state,
            self_sk: Some(invitee_sk.clone()),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: None,
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        };

        (v0_secret, room)
    }

    /// Push an encrypted-secret blob for `recipient_vk` at `version` into
    /// the room state. Models what the chat delegate's PR #245 back-fill
    /// does when a new member joins.
    fn append_encrypted_secret_for(
        room_state: &mut ChatRoomStateV1,
        owner_sk: &SigningKey,
        recipient_vk: &VerifyingKey,
        secret: &[u8; 32],
        version: u32,
    ) {
        let (ciphertext, nonce, ephemeral_pk) = encrypt_secret_for_member(secret, recipient_vk);
        let blob = EncryptedSecretForMemberV1 {
            member_id: MemberId::from(recipient_vk),
            secret_version: version,
            ciphertext,
            nonce,
            sender_ephemeral_public_key: ephemeral_pk.to_bytes(),
            provider: MemberId::from(&owner_sk.verifying_key()),
        };
        room_state
            .secrets
            .encrypted_secrets
            .push(AuthorizedEncryptedSecretForMember::new(blob, owner_sk));
    }

    /// Regression for #251: the timeline that produces the user-visible
    /// symptom. Initial GET hands the invitee a state with NO encrypted
    /// blob for them. Owner's delegate later back-fills the blob in a
    /// subsequent update. After applying the update,
    /// `repopulate_secrets_from_state` must decrypt the new blob so the
    /// renderer can read the room without the user having to hard-refresh.
    #[test]
    fn repopulate_secrets_after_delegate_backfill_picks_up_new_blob() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);

        // 1. Initial GET state: no blob for invitee yet. Helper is a
        //    no-op for decryption; current_secret_version still aligns
        //    with the contract's view.
        let decrypted = room.repopulate_secrets_from_state();
        assert_eq!(
            decrypted, 0,
            "no encrypted_secrets entries for invitee yet, so nothing to decrypt"
        );
        assert!(room.secrets.is_empty());
        assert_eq!(room.current_secret_version, Some(0));

        // 2. Owner's delegate runs the PR #245 back-fill and ships an
        //    update that adds the encrypted blob for the invitee.
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &invitee_sk.verifying_key(),
            &v0_secret,
            0,
        );

        // 3. The fix: subsequent state ingestion (apply_delta /
        //    update_room_state) must re-run the helper so the new blob
        //    gets decrypted.
        let decrypted = room.repopulate_secrets_from_state();
        assert_eq!(decrypted, 1, "the new back-filled blob must be decrypted");
        assert_eq!(
            room.secrets.get(&0u32),
            Some(&v0_secret),
            "decrypted plaintext must match the original room secret"
        );
        assert_eq!(room.current_secret_version, Some(0));

        // 4. Idempotency: calling repopulate again with no new blobs is
        //    a no-op (filtered out by the `contains_key` guard).
        let decrypted = room.repopulate_secrets_from_state();
        assert_eq!(
            decrypted, 0,
            "already-decrypted versions must not be re-decrypted"
        );
    }

    /// Regression for #295: the member-info self-heal must fire when the
    /// room secret arrives via a subscription UPDATE, not only via a GET.
    ///
    /// This reproduces the exact trigger condition the synchronizer's
    /// UPDATE paths (`apply_delta_inner` / `update_room_state_inner`) now
    /// act on: a private-room invitee whose accept-PUT omitted member_info
    /// (no secret to seal the nickname) is stranded as "Unknown". The owner's
    /// back-fill blob arrives in a later UPDATE; once
    /// `repopulate_secrets_from_state` decrypts it (`new_secrets > 0`),
    /// `build_member_info_heal` against the post-merge state must now return
    /// a `Some(Private-sealed)` entry to publish. Before the fix, that heal
    /// was only ever built on the GET path, so the member stayed "Unknown"
    /// for the rest of the session.
    #[test]
    fn member_info_heal_fires_when_secret_arrives_via_update() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        // The invitee chose a nickname at join time; the seal was deferred
        // because no secret was available, so it lives in `self_nickname`.
        room.self_nickname = Some("Invitee".to_string());

        // 1. Pre-back-fill: no secret blob yet. The secret repopulate is a
        //    no-op (`new_secrets == 0`) AND the heal must DEFER — the room is
        //    private and there is no secret to seal the nickname, so
        //    publishing now would leak plaintext. This is the stranded
        //    "Unknown" state.
        let new_secrets = room.repopulate_secrets_from_state();
        assert_eq!(new_secrets, 0, "no blob yet, nothing to decrypt");
        let pre_state = room.room_state.clone();
        assert!(
            room.build_member_info_heal(&pre_state).is_none(),
            "with no secret the heal must defer — member stays 'Unknown'"
        );

        // 2. The owner's delegate back-fills the encrypted secret blob; it
        //    arrives in a subscription UPDATE (the path that, before this
        //    fix, never ran the heal).
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &invitee_sk.verifying_key(),
            &v0_secret,
            0,
        );

        // 3. The synchronizer's UPDATE path repopulates secrets...
        let new_secrets = room.repopulate_secrets_from_state();
        assert_eq!(
            new_secrets, 1,
            "the back-filled blob must decrypt (this gates the heal trigger)"
        );

        // 4. ...and now, with the secret available, the heal MUST produce a
        //    self-signed, Private-sealed member_info so the invitee stops
        //    rendering as "Unknown" to every other peer. This is the
        //    behaviour the UPDATE-path wiring publishes.
        let post_state = room.room_state.clone();
        let heal = room
            .build_member_info_heal(&post_state)
            .expect("once the secret arrives the heal must fire on the UPDATE path");
        assert!(
            matches!(
                heal.member_info.preferred_nickname,
                SealedBytes::Private { .. }
            ),
            "private-room heal must seal the nickname, never publish plaintext"
        );
        heal.verify_signature_with_key(&invitee_sk.verifying_key())
            .expect("healed entry must be self-signed by the invitee");
        let nickname = crate::util::ecies::unseal_bytes(
            &heal.member_info.preferred_nickname,
            Some(&v0_secret),
        )
        .expect("sealed nickname must decrypt with the arrived secret");
        assert_eq!(
            nickname, b"Invitee",
            "the heal must seal the nickname the invitee chose at join time"
        );
    }

    /// Helper must skip blobs intended for other members — we can't
    /// decrypt them with our own signing key and shouldn't try.
    #[test]
    fn repopulate_secrets_skips_blobs_for_other_members() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let stranger_sk = SigningKey::generate(&mut rng);

        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        // Back-fill a blob, but for a different member.
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &stranger_sk.verifying_key(),
            &v0_secret,
            0,
        );

        let decrypted = room.repopulate_secrets_from_state();
        assert_eq!(decrypted, 0);
        assert!(room.secrets.is_empty());
    }

    /// Source-grep pin test: every state-ingestion path in the
    /// synchronizer AND response-handler must call
    /// `repopulate_secrets_from_state`. The helper is the load-bearing
    /// fix for #251 — if a future refactor drops the call from any
    /// path, the regression returns silently (the unit tests above only
    /// verify the helper's contract, not that its call sites still
    /// exist). See the bug-prevention-patterns guidance on source-grep
    /// pins in `~/code/freenet/.claude/rules/bug-prevention-patterns.md`.
    ///
    /// The match is a literal substring (`"repopulate_secrets_from_state("`)
    /// rather than a regex, so a comment elsewhere in the file that
    /// merely mentions the function name will inflate the count and
    /// fail the assertion — that's a deliberate fail-closed posture.
    /// If you legitimately want to reference the function in prose,
    /// avoid the trailing `(` (e.g. write
    /// "see `repopulate_secrets_from_state`" without parens).
    ///
    /// If you add a NEW state-ingestion path, update this test's
    /// expected count.
    #[test]
    fn repopulate_secrets_call_sites_pinned() {
        // (path-for-error-messages, expected_call_count, file_contents)
        let sites: &[(&str, usize, &str)] = &[
            (
                "ui/src/components/app/freenet_api/room_synchronizer.rs",
                2, // apply_delta_inner + update_room_state_inner
                include_str!("components/app/freenet_api/room_synchronizer.rs"),
            ),
            (
                "ui/src/components/app/freenet_api/response_handler.rs",
                1, // handle_load_rooms_response
                include_str!("components/app/freenet_api/response_handler.rs"),
            ),
            (
                "ui/src/components/app/freenet_api/response_handler/get_response.rs",
                // The pending-invite branch. The other GET paths go through
                // `RoomData::adopt_network_state`, pinned by
                // `every_whole_state_path_rebuilds_the_actions`.
                1,
                include_str!("components/app/freenet_api/response_handler/get_response.rs"),
            ),
        ];

        for (path, expected, contents) in sites {
            let actual = contents.matches("repopulate_secrets_from_state(").count();
            assert_eq!(
                actual, *expected,
                "expected {} call(s) to `repopulate_secrets_from_state` in {}, found {}. \
                 Removing this call regresses #251 — see RoomData::repopulate_secrets_from_state \
                 doc-comment.",
                expected, path, actual
            );
        }
    }

    /// Source-grep pin (freenet/river#295): the member-info self-heal must
    /// be wired into BOTH synchronizer UPDATE paths — `apply_delta_inner`
    /// (delta path) and `update_room_state_inner` (full-state path). The
    /// secret a private-room invitee needs to seal their nickname usually
    /// arrives via a subscription UPDATE, not a GET; the heal must fire there
    /// or the member stays "Unknown" for the rest of their session.
    ///
    /// The behavioural condition is unit-tested by
    /// `member_info_heal_fires_when_secret_arrives_via_update`, but that test
    /// exercises `build_member_info_heal` directly — it cannot prove the
    /// synchronizer actually CALLS it (the synchronizer paths depend on Dioxus
    /// signals that don't run in native tests). This grep pins the call sites
    /// so a refactor that drops one fails CI, mirroring the
    /// `repopulate_secrets_call_sites_pinned` pattern above.
    #[test]
    fn member_info_heal_update_path_wiring_pinned() {
        let synchronizer = include_str!("components/app/freenet_api/room_synchronizer.rs");
        let heal_calls = synchronizer
            .matches("build_member_info_heal(&room_data.room_state)")
            .count();
        assert_eq!(
            heal_calls, 4,
            "expected 4 `build_member_info_heal` call(s) in room_synchronizer.rs \
             (member and owner branch of apply_delta_inner + update_room_state_inner), found {}. Removing one \
             regresses #295 — a private-room invitee whose secret arrives via UPDATE \
             stays 'Unknown' until the next GET.",
            heal_calls
        );
        // The device holding the owner's key re-sends a lost key record from
        // BOTH update paths too, in a public room as well as a private one:
        // the owner heal sits OUTSIDE each `if is_private {` block and is
        // guarded on `pending_member_info_heal.is_none()`.
        let guard = "if pending_member_info_heal.is_none() && room_data.is_owned_here() {";
        assert!(
            !synchronizer.contains("else if room_data.is_owned_here()"),
            "the owner heal must not hang off the private block as an `else if`"
        );
        let fn_starts = [
            synchronizer
                .find("fn apply_delta_inner(")
                .expect("apply_delta_inner"),
            synchronizer
                .find("fn update_room_state_inner(")
                .expect("update_room_state_inner"),
        ];
        let guards: Vec<usize> = synchronizer.match_indices(guard).map(|(i, _)| i).collect();
        assert_eq!(
            guards.len(),
            2,
            "expected the guarded owner heal once in each UPDATE path"
        );
        assert!(
            guards[0] > fn_starts[0] && guards[0] < fn_starts[1] && guards[1] > fn_starts[1],
            "one owner heal in apply_delta_inner and one in update_room_state_inner"
        );
        for (site, (&at, &fn_start)) in guards.iter().zip(fn_starts.iter()).enumerate() {
            // The private block this site follows: the last `if is_private {`
            // before the guard, within the same function.
            let before = &synchronizer[fn_start..at];
            let block_start = fn_start
                + before
                    .rfind("if is_private {")
                    .expect("each path has a private block before the owner heal");
            // Walk the block's braces; the owner heal must come after it closes.
            let mut depth = 0i32;
            let mut block_end = None;
            for (off, c) in synchronizer[block_start..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            block_end = Some(block_start + off);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let block_end = block_end.expect("the private block closes");
            assert!(
                at > block_end,
                "site {site}: the owner heal moved back inside `if is_private {{`; a public \
                 room's owner would never re-send a lost key record"
            );
            let window: String = synchronizer[at..].chars().take(300).collect();
            assert!(
                window.contains("room_data.build_member_info_heal(&room_data.room_state)"),
                "site {site}: the owner heal must build the heal: {window}"
            );
        }
        let send_calls = synchronizer
            .matches("send_member_info_heal_update(")
            .count();
        // 1 fn definition + 2 call sites.
        assert_eq!(
            send_calls, 3,
            "expected the heal-UPDATE sender to be defined once and called from both \
             UPDATE paths in room_synchronizer.rs, found {} occurrence(s) of \
             `send_member_info_heal_update(`.",
            send_calls
        );
    }

    /// Helper must be a no-op on public rooms — there are no secrets to
    /// decrypt and the `secrets` map should stay empty.
    #[test]
    fn repopulate_secrets_is_noop_on_public_room() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
        let room_state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_key = ContractKey::from_params_and_code(
            Parameters::from(params_bytes),
            ContractCode::from(ROOM_CONTRACT_WASM),
        );

        let mut room = RoomData {
            owner_vk,
            room_state,
            self_sk: Some(member_sk),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: None,
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        };

        let decrypted = room.repopulate_secrets_from_state();
        assert_eq!(decrypted, 0);
        assert!(room.secrets.is_empty());
        assert_eq!(room.current_secret_version, None);
    }

    /// An invitee whose `encrypted_secrets` blob has not been back-filled
    /// yet must still get the room secret folded into the in-memory
    /// `secrets` map from `invitation_secrets` (carried in the
    /// invitation artifact) — this is what lets them read a private room
    /// without waiting for the owner delegate.
    #[test]
    fn repopulate_secrets_folds_invitation_secrets() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        // No encrypted_secrets blob — the secret arrived only via the
        // invitation artifact.
        room.invitation_secrets.insert(0, v0_secret);

        let decrypted = room.repopulate_secrets_from_state();
        assert_eq!(decrypted, 1, "invitation secret v0 must be folded in");
        assert_eq!(room.secrets.get(&0u32), Some(&v0_secret));
        assert_eq!(room.current_secret_version, Some(0));
    }

    /// When both the contract `encrypted_secrets` blob and an invitation
    /// secret exist for the same version, the contract blob is
    /// authoritative — it is decrypted first and the `contains_key`
    /// guard skips the invitation copy.
    #[test]
    fn repopulate_secrets_contract_blob_wins_over_invitation_secret() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &invitee_sk.verifying_key(),
            &v0_secret,
            0,
        );
        // A deliberately wrong invitation secret for the same version.
        room.invitation_secrets.insert(0, [0xABu8; 32]);

        room.repopulate_secrets_from_state();
        assert_eq!(
            room.secrets.get(&0u32),
            Some(&v0_secret),
            "the contract encrypted_secrets blob must win over invitation_secrets"
        );
    }

    /// `seal_invitee_nickname` falls back to the invitation-provided
    /// secret when the contract state carries no blob for this member.
    #[test]
    fn seal_invitee_nickname_uses_invitation_secret_as_fallback() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let (v0_secret, room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        // No blob -> the contract-state lookup yields nothing.
        assert!(current_secret_from_state(&room.room_state, &invitee_sk, &room.owner_vk).is_none());

        let mut invitation_secrets = HashMap::new();
        invitation_secrets.insert(0u32, v0_secret);
        let sealed = seal_invitee_nickname(
            &room.room_state,
            &invitee_sk,
            &room.owner_vk,
            &invitation_secrets,
            "Alice",
        );
        assert!(
            sealed.is_some(),
            "invitation secret should let the nickname seal"
        );
    }

    /// `seal_invitee_nickname` returns `None` for a private room when no
    /// secret is available from either source — the caller defers
    /// member_info rather than leaking a plaintext nickname.
    #[test]
    fn seal_invitee_nickname_none_when_no_secret_available() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let (_v0_secret, room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        let sealed = seal_invitee_nickname(
            &room.room_state,
            &invitee_sk,
            &room.owner_vk,
            &HashMap::new(),
            "Alice",
        );
        assert!(sealed.is_none());
    }

    /// Regression for the cross-call ordering bug (PR #301 skeptical /
    /// Codex review): a stale or garbage invitation secret folded BEFORE
    /// the owner-signed `encrypted_secrets` blob arrives must NOT
    /// permanently shadow it. A later ingestion carrying the authentic
    /// blob has to overwrite the in-memory `secrets` value and prune the
    /// superseded entry from `invitation_secrets`.
    #[test]
    fn repopulate_secrets_contract_blob_overwrites_stale_invitation_secret() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);

        // Call 1: only a (garbage) invitation secret, no contract blob yet.
        room.invitation_secrets.insert(0, [0x11u8; 32]);
        room.repopulate_secrets_from_state();
        assert_eq!(
            room.secrets.get(&0u32),
            Some(&[0x11u8; 32]),
            "invitation secret is folded in while no contract blob exists"
        );

        // Call 2: the owner delegate back-fills the authentic blob.
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &invitee_sk.verifying_key(),
            &v0_secret,
            0,
        );
        room.repopulate_secrets_from_state();
        assert_eq!(
            room.secrets.get(&0u32),
            Some(&v0_secret),
            "the authentic contract blob must overwrite the stale invitation secret"
        );
        assert!(
            !room.invitation_secrets.contains_key(&0),
            "the superseded invitation secret must be pruned from invitation_secrets"
        );
    }

    /// Backward-compat: a `rooms_data` blob written before
    /// `invitation_secrets` (and the other `#[serde(default)]` fields)
    /// existed must still deserialize as a `RoomData`. Encodes a minimal
    /// struct carrying only the non-default fields.
    #[test]
    fn roomdata_decodes_from_minimal_legacy_blob() {
        #[derive(Serialize)]
        struct MinimalRoomData {
            owner_vk: VerifyingKey,
            room_state: ChatRoomStateV1,
            self_sk: SigningKey,
            contract_key: ContractKey,
        }
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (_v0, room) = make_private_invitee_room(&owner_sk, &invitee_sk);

        let minimal = MinimalRoomData {
            owner_vk: room.owner_vk,
            room_state: room.room_state.clone(),
            self_sk: invitee_sk.clone(),
            contract_key: room.contract_key,
        };
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&minimal, &mut buf).unwrap();
        let decoded: RoomData =
            ciborium::de::from_reader(buf.as_slice()).expect("legacy RoomData blob must decode");
        assert!(decoded.invitation_secrets.is_empty());
        assert!(decoded.previous_contract_key.is_none());
        // The legacy blob's REQUIRED `self_sk` must still land in the now-
        // optional field: this is the direction that protects every existing
        // user, whose stored blobs all carry the key.
        assert_eq!(
            decoded.self_sk.as_ref().map(|k| k.to_bytes()),
            Some(invitee_sk.to_bytes()),
            "a pre-Option blob's self_sk must decode into Some(..)"
        );
        assert!(
            decoded.self_vk.is_none(),
            "a pre-self_vk blob has no self_vk on the wire"
        );
        assert_eq!(
            decoded.self_verifying_key(),
            Some(invitee_sk.verifying_key()),
            "and the accessor still derives the public half from self_sk"
        );
    }

    /// `self_sk` and `self_vk` are a paired unit: any production site that
    /// ASSIGNS one must assign the other in the same breath, or the two drift.
    ///
    /// Drift is not load-bearing today — [`RoomData::self_verifying_key`]
    /// prefers the private key whenever it is present, so a stale `self_vk`
    /// cannot change who the UI thinks it is (pinned by
    /// `self_sk_outranks_a_disagreeing_self_vk`). It becomes load-bearing the
    /// moment the private key leaves the blob, because `self_vk` is then the
    /// only record of the identity. This is the repo's "paired `Option` fields
    /// that must co-occur" pattern; the type-system remedy (one sub-struct)
    /// is not available here because both names are wire-format field names.
    /// A scrape is the next best thing.
    #[test]
    fn self_sk_and_self_vk_are_assigned_together() {
        let sources = [
            ("room_data.rs", include_str!("room_data.rs")),
            (
                "get_response.rs",
                include_str!("components/app/freenet_api/response_handler/get_response.rs"),
            ),
            ("members.rs", include_str!("components/members.rs")),
        ];

        let mut checked = 0usize;
        for (name, full) in sources {
            // Split at the big `mod tests` block, NOT at the first
            // `#[cfg(test)]`: these files put cfg(test) HELPER functions above
            // production code (`room_data::test_minimal_room_data` sits above
            // `Rooms::create_new_room_with_name`), so splitting at the first
            // attribute would drop real production sites from the scan.
            let src = full.split("mod tests {").next().unwrap_or(full);
            let lines: Vec<&str> = src.lines().collect();

            // Which of those lines sit inside a `#[cfg(test)]` HELPER block.
            // They are still SCANNED — a fixture that pairs the fields wrongly
            // is worth catching — but they must not count toward the
            // positive control below, or a production site could be deleted
            // while a test fixture holds the floor up.
            let mut in_test_helper = vec![false; lines.len()];
            let mut depth: i32 = -1;
            let mut braces: i32 = 0;
            for (n, line) in lines.iter().enumerate() {
                if depth < 0 && line.trim_start().starts_with("#[cfg(test)]") {
                    depth = 0;
                    braces = 0;
                }
                if depth >= 0 {
                    in_test_helper[n] = true;
                    braces += line.matches('{').count() as i32;
                    braces -= line.matches('}').count() as i32;
                    if braces <= 0 && line.contains('}') {
                        depth = -1;
                    }
                }
            }
            for (i, line) in lines.iter().enumerate() {
                // An ASSIGNMENT, not a struct-literal field (`self_sk: ...`)
                // and not a comparison.
                // Two shapes: an assignment (`x.self_sk = ..`) and a struct
                // literal field (`self_sk: ..`). The exhaustive destructure pin
                // in members.rs forces a new field to be NAMED, not to be named
                // CORRECTLY, so the literal shape needs covering here too — a
                // future literal pairing a mismatched `Some`/`Some` would
                // otherwise sail through.
                let trimmed = line.trim_start();
                let is_assignment = line.contains(".self_sk =") && !line.contains("==");
                // Only a literal FIELD, whose value must be `Some(..)`/`None`
                // because the field is an `Option`. Anchoring on that excludes
                // function parameters (`self_sk: &SigningKey,`) and struct
                // definitions, which are not identity writes.
                let is_literal_field =
                    trimmed.starts_with("self_sk: Some(") || trimmed.starts_with("self_sk: None");
                if !is_assignment && !is_literal_field {
                    continue;
                }
                // Counted per-ARM below, not here: the literal arm has its own
                // increment, so counting up front made every literal count
                // TWICE. That inflated the tally past the floor and silently
                // undid the point of tracking test helpers at all — a
                // production site could be deleted and the floor would still
                // hold on the double-counted remainder.
                let window = lines[i.saturating_sub(3)..(i + 4).min(lines.len())].join("\n");

                // For a LITERAL, naming the field is not enough — that is
                // verbatim the weakness that makes the exhaustive destructure
                // pin in members.rs insufficient, so repeating it here would
                // buy nothing. Require the two values to AGREE: either both
                // absent, or `self_vk` derived from the same key `self_sk`
                // takes. `self_sk: Some(k)` beside `self_vk: None` is allowed
                // ONLY because the save chokepoint backfills it — recorded
                // explicitly so the exception is a decision, not an oversight.
                if is_literal_field {
                    let sk_is_some = trimmed.starts_with("self_sk: Some(");
                    let vk_line = lines[i + 1..(i + 4).min(lines.len())]
                        .iter()
                        .map(|l| l.trim_start())
                        .find(|l| l.starts_with("self_vk:"));
                    let vk = vk_line.unwrap_or_else(|| {
                        panic!(
                            "{}:{} constructs a RoomData without a self_vk field beside \
                             self_sk — they are a paired identity record",
                            name,
                            i + 1
                        )
                    });
                    let vk_is_none = vk.starts_with("self_vk: None");
                    let vk_is_some = vk.starts_with("self_vk: Some(");
                    assert!(
                        vk_is_none || vk_is_some,
                        "{}:{} writes an unrecognised self_vk value `{}`",
                        name,
                        i + 1,
                        vk
                    );
                    if !sk_is_some {
                        assert!(
                            vk_is_none,
                            "{}:{} has no self_sk but claims a self_vk — a literal \
                             must not invent an identity",
                            name,
                            i + 1
                        );
                    } else if vk_is_some {
                        // Both present: the values must be derived from the same
                        // key, textually `self_vk: Some(<x>.verifying_key())`
                        // against `self_sk: Some(<x>...)`.
                        assert!(
                            vk.contains("verifying_key()"),
                            "{}:{} sets self_vk to something not derived from the \
                             signing key beside it — that is exactly the drift this \
                             pin exists to stop",
                            name,
                            i + 1
                        );
                    }
                    if !in_test_helper[i] {
                        checked += 1;
                    }
                    continue;
                }

                if !in_test_helper[i] {
                    checked += 1;
                }
                assert!(
                    window.contains(".self_vk ="),
                    "{}:{} assigns self_sk without assigning self_vk beside it. \
                     The two are a paired identity record; leaving self_vk stale \
                     is harmless only while self_sk is still stored, which is \
                     exactly the assumption this change exists to stop relying on.",
                    name,
                    i + 1
                );
            }
        }

        // Not vacuous: if the scan finds nothing, the needle has drifted away
        // from how the code actually spells the assignment and the pin is dead.
        //
        // WHAT THIS FLOOR DOES AND DOES NOT CATCH — the two guards in this test
        // divide the work, and neither covers the other:
        //
        // * This floor catches a site that leaves the scan's SHAPE. Refactor
        //   `self_sk: Some(k)` into `let sk = Some(k); … self_sk: sk,` and the
        //   line stops matching, the tally drops, and this fires. That is the
        //   drift that would otherwise silently stop the pin checking a real
        //   site while CI stayed green.
        // * It does NOT catch a site that keeps the shape and changes the
        //   VALUE. `self_sk: None` still starts with `self_sk: ` and still
        //   counts, so the tally is unmoved. Catching that is the
        //   value-agreement arm's job, above.
        //
        // Do not assume one subsumes the other: a shape-preserving value change
        // is invisible to the tally, and a shape-breaking refactor is invisible
        // to the value check because it never reaches it.
        assert!(
            checked >= 5,
            "expected to find the production self_sk sites (the identity-import \
             and invitation-accept ASSIGNMENTS, plus the struct LITERALS that \
             construct a RoomData), EXCLUDING cfg(test) fixtures from the tally; \
             found {checked}. The scan needle is stale, so \
             this pin is no longer guarding anything."
        );
    }

    /// FORWARD compatibility — the half that makes the eventual relocation of
    /// the private key survivable.
    ///
    /// A `RoomSlot` blob written by a FUTURE River that no longer stores
    /// `self_sk` must still DECODE here. Before `self_sk` became optional it
    /// was a required CBOR field, so such a blob failed to deserialize, and a
    /// `RoomSlot` that fails to deserialize does not degrade — the room
    /// disappears from the user's list entirely. That is why the tolerant
    /// reader has to ship well ahead of any writer change.
    ///
    /// The blob is built from a struct that OMITS `self_sk` rather than
    /// writing it as `null`, because that is what a future writer that has
    /// dropped the field would actually emit.
    #[test]
    fn roomdata_decodes_from_a_blob_with_no_self_sk() {
        #[derive(Serialize)]
        struct RelocatedRoomData {
            owner_vk: VerifyingKey,
            room_state: ChatRoomStateV1,
            self_vk: VerifyingKey,
            contract_key: ContractKey,
        }
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (_v0, room) = make_private_invitee_room(&owner_sk, &invitee_sk);

        let relocated = RelocatedRoomData {
            owner_vk: room.owner_vk,
            room_state: room.room_state.clone(),
            self_vk: invitee_sk.verifying_key(),
            contract_key: room.contract_key,
        };
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&relocated, &mut buf).unwrap();

        // ORACLE, so this test cannot pass vacuously: decode the SAME bytes
        // into the pre-change shape, where `self_sk` was a REQUIRED field.
        // That must fail. Without this, a future refactor that made the field
        // required again — or a serde/ciborium change that started tolerating
        // missing required fields — would leave the assertions below passing
        // while proving nothing.
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct PreChangeRoomData {
            owner_vk: VerifyingKey,
            room_state: ChatRoomStateV1,
            self_sk: SigningKey,
            contract_key: ContractKey,
        }
        assert!(
            ciborium::de::from_reader::<PreChangeRoomData, _>(buf.as_slice()).is_err(),
            "the pre-change shape (required self_sk) must REJECT these bytes — \
             that rejection is exactly the room-vanishes failure this change \
             exists to prevent, and it is what makes the assertion below \
             meaningful"
        );

        let decoded: RoomData = ciborium::de::from_reader(buf.as_slice())
            .expect("a blob without self_sk must still decode — the room must not vanish");

        assert!(
            decoded.self_sk.is_none(),
            "the private key is genuinely absent"
        );
        assert!(
            decoded.signing_key().is_none(),
            "and the accessor reports it as absent rather than inventing one"
        );
        assert_eq!(
            decoded.self_verifying_key(),
            Some(invitee_sk.verifying_key()),
            "but the identity is still known, from the persisted self_vk"
        );
        assert_eq!(
            decoded.self_member_id(),
            Some(MemberId::from(&invitee_sk.verifying_key())),
            "so member-relative rendering still works with no private key"
        );
        assert_eq!(decoded.owner_vk, room.owner_vk);
    }

    /// The same forward-compat case one level up: the blob the delegate
    /// actually stores is a `RoomSlot`, and it is `RoomSlot` decoding that a
    /// missing required field would break. Decoding `RoomData` directly (the
    /// test above) would not catch a regression in the enum wrapper.
    #[test]
    fn roomslot_decodes_from_a_blob_with_no_self_sk() {
        #[derive(Serialize)]
        struct RelocatedRoomData {
            owner_vk: VerifyingKey,
            room_state: ChatRoomStateV1,
            self_vk: VerifyingKey,
            contract_key: ContractKey,
        }
        #[derive(Serialize)]
        enum RelocatedRoomSlot {
            Present(Box<RelocatedRoomData>),
            #[allow(dead_code)]
            Tombstone,
        }
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (_v0, room) = make_private_invitee_room(&owner_sk, &invitee_sk);

        let slot = RelocatedRoomSlot::Present(Box::new(RelocatedRoomData {
            owner_vk: room.owner_vk,
            room_state: room.room_state.clone(),
            self_vk: invitee_sk.verifying_key(),
            contract_key: room.contract_key,
        }));
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&slot, &mut buf).unwrap();

        match ciborium::de::from_reader::<RoomSlot, _>(buf.as_slice())
            .expect("a RoomSlot without self_sk must decode — the room must not vanish")
        {
            RoomSlot::Present(rd) => {
                assert!(rd.self_sk.is_none());
                assert_eq!(rd.self_verifying_key(), Some(invitee_sk.verifying_key()));
            }
            RoomSlot::Tombstone => panic!("expected Present"),
        }
    }

    /// BACKWARD compatibility at the `RoomSlot` level — the half that protects
    /// every user who has a room stored TODAY. Their blobs all carry a required
    /// `self_sk` and no `self_vk`; both must survive this build unchanged.
    #[test]
    fn roomslot_from_a_current_writer_still_round_trips() {
        #[derive(Serialize)]
        struct CurrentRoomData {
            owner_vk: VerifyingKey,
            room_state: ChatRoomStateV1,
            self_sk: SigningKey,
            contract_key: ContractKey,
            invitation_secrets: HashMap<u32, [u8; 32]>,
        }
        #[derive(Serialize)]
        enum CurrentRoomSlot {
            Present(Box<CurrentRoomData>),
            #[allow(dead_code)]
            Tombstone,
        }
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (v0_secret, room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        let mut invitation_secrets = HashMap::new();
        invitation_secrets.insert(0u32, v0_secret);

        let slot = CurrentRoomSlot::Present(Box::new(CurrentRoomData {
            owner_vk: room.owner_vk,
            room_state: room.room_state.clone(),
            self_sk: invitee_sk.clone(),
            contract_key: room.contract_key,
            invitation_secrets: invitation_secrets.clone(),
        }));
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&slot, &mut buf).unwrap();

        let decoded = match ciborium::de::from_reader::<RoomSlot, _>(buf.as_slice())
            .expect("an existing user's stored RoomSlot must still decode")
        {
            RoomSlot::Present(rd) => *rd,
            RoomSlot::Tombstone => panic!("expected Present"),
        };

        assert_eq!(
            decoded.self_sk.as_ref().map(|k| k.to_bytes()),
            Some(invitee_sk.to_bytes()),
            "the stored private key must survive verbatim — this is the \
             assertion that protects existing users"
        );
        assert_eq!(decoded.self_vk, None, "old blobs carry no self_vk");
        assert_eq!(
            decoded.self_verifying_key(),
            Some(invitee_sk.verifying_key())
        );
        // The emulated writer above deliberately still uses a `HashMap` (that
        // is what every blob stored today was written by), so convert for the
        // comparison — proving a HashMap-written blob decodes into the
        // `BTreeMap` field this build reads (freenet/river#629).
        assert_eq!(
            decoded.invitation_secrets,
            invitation_secrets
                .iter()
                .map(|(k, v)| (*k, *v))
                .collect::<BTreeMap<u32, [u8; 32]>>()
        );
        assert_eq!(decoded.owner_vk, room.owner_vk);
        assert_eq!(decoded.contract_key, room.contract_key);
    }

    /// A blob this build writes must be re-readable by this build, `self_vk`
    /// and all. Guards the round trip the two directional tests above do not:
    /// that adding `self_vk` did not disturb the existing encoding.
    #[test]
    fn roomslot_written_now_round_trips_with_self_vk() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (_v0, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        room.backfill_self_vk();
        assert_eq!(
            room.self_vk,
            Some(invitee_sk.verifying_key()),
            "backfill populates the field from the private key"
        );

        let mut buf = Vec::new();
        ciborium::ser::into_writer(&RoomSlot::Present(Box::new(room.clone())), &mut buf).unwrap();
        let decoded = match ciborium::de::from_reader::<RoomSlot, _>(buf.as_slice()).unwrap() {
            RoomSlot::Present(rd) => *rd,
            RoomSlot::Tombstone => panic!("expected Present"),
        };
        assert_eq!(decoded.self_vk, Some(invitee_sk.verifying_key()));
        assert_eq!(
            decoded.self_sk.as_ref().map(|k| k.to_bytes()),
            Some(invitee_sk.to_bytes())
        );
    }

    /// Documents a KNOWN GAP rather than a guarantee: `self_vk` is populated on
    /// the SAVE path only, never on decode, so a room that is loaded and never
    /// re-saved keeps whatever the blob carried — `None` for a pre-`self_vk`
    /// blob.
    ///
    /// This is why the field docs tell the future relocation writer to verify
    /// `self_vk` is present in the STORED blob per room before dropping
    /// `self_sk`, instead of assuming this build has backfilled it everywhere.
    /// If someone later adds a decode-time backfill, this test SHOULD fail —
    /// and the field docs should be relaxed in the same commit.
    #[test]
    fn decoding_alone_does_not_backfill_self_vk() {
        #[derive(Serialize)]
        struct PreSelfVkRoomData {
            owner_vk: VerifyingKey,
            room_state: ChatRoomStateV1,
            self_sk: SigningKey,
            contract_key: ContractKey,
        }
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (_v0, room) = make_private_invitee_room(&owner_sk, &invitee_sk);

        let mut buf = Vec::new();
        ciborium::ser::into_writer(
            &PreSelfVkRoomData {
                owner_vk: room.owner_vk,
                room_state: room.room_state.clone(),
                self_sk: invitee_sk.clone(),
                contract_key: room.contract_key,
            },
            &mut buf,
        )
        .unwrap();
        let decoded: RoomData = ciborium::de::from_reader(buf.as_slice()).unwrap();

        assert_eq!(
            decoded.self_vk, None,
            "decode does not backfill — only the save path does"
        );
        assert_eq!(
            decoded.self_verifying_key(),
            Some(invitee_sk.verifying_key()),
            "which is harmless for READS while self_sk is present"
        );
    }

    /// The private key stays authoritative for reads. A `self_vk` that
    /// disagrees with the held private key must NOT change who the UI thinks
    /// it is — otherwise a tampered or stale blob could redirect the local
    /// identity while the real key sits right there.
    #[test]
    fn self_sk_outranks_a_disagreeing_self_vk() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let impostor = SigningKey::generate(&mut rng);
        let (_v0, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);

        room.self_vk = Some(impostor.verifying_key());
        assert_eq!(
            room.self_verifying_key(),
            Some(invitee_sk.verifying_key()),
            "the held private key wins over a disagreeing self_vk"
        );

        // And the disagreement must be REPAIRED, not preserved. A self_vk that
        // contradicts a held self_sk is always wrong, and persisting it is
        // harmless only while self_sk is also stored — the moment the private
        // key moves out of the blob, that stale value silently becomes the
        // user's identity in this room.
        room.backfill_self_vk();
        assert_eq!(
            room.self_vk,
            Some(invitee_sk.verifying_key()),
            "backfill overwrites a self_vk that disagrees with the held key"
        );

        // With no private key there is nothing to derive from, so whatever the
        // blob carried is left untouched — it is the only identity record left.
        let mut relocated = room.clone();
        relocated.self_sk = None;
        relocated.self_vk = Some(impostor.verifying_key());
        relocated.backfill_self_vk();
        assert_eq!(
            relocated.self_vk,
            Some(impostor.verifying_key()),
            "with no private key, backfill has nothing to correct against"
        );
    }

    /// Every read path must survive an absent private key without panicking,
    /// and must give the specific answer chosen for it. This is the
    /// behavioural half of the forward-compat story: decoding is necessary but
    /// not sufficient — the room also has to remain usable-as-far-as-possible
    /// rather than crash on first render.
    #[test]
    fn read_paths_degrade_gracefully_with_no_private_key() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        room.invitation_secrets.insert(0, v0_secret);

        // Precondition: with the key present this member CAN act. Without this
        // the assertions below would pass on a room that was inert anyway.
        assert!(room.can_send_message().is_ok());
        assert!(room.can_participate().is_ok());

        // Relocate: identity known, private key gone.
        room.backfill_self_vk();
        room.self_sk = None;

        assert!(room.signing_key().is_none());
        assert_eq!(
            room.self_verifying_key(),
            Some(invitee_sk.verifying_key()),
            "identity survives via self_vk"
        );
        assert!(!room.is_self_owner());

        // Signing/decrypting paths refuse, each in its own idiom.
        assert_eq!(
            room.can_send_message(),
            Err(SendMessageError::IdentityUnavailable),
            "refused with the accurate reason, NOT mislabelled UserNotMember"
        );
        assert_eq!(
            room.can_participate(),
            Err(SendMessageError::IdentityUnavailable)
        );
        // The invitation-carried secret is PLAINTEXT and already in hand, so it
        // must still be folded in and the version pointer still aligned. Only
        // the owner-signed ECIES blobs need the key. Bailing out of the whole
        // function would leave this room rendering
        // "[Encrypted message - secret vN not available]" over content it can
        // decrypt — the freenet/river#251 symptom.
        assert_eq!(
            room.repopulate_secrets_from_state(),
            1,
            "the plaintext invitation secret is still recovered without a key"
        );
        assert_eq!(
            room.secrets.get(&0),
            Some(&v0_secret),
            "and it lands in the live secrets map"
        );
        assert!(
            room.get_secret().is_some(),
            "current_secret_version must still be aligned, or get_secret() \
             returns None and every message renders as undecryptable"
        );
        assert!(!room.needs_secret_rotation());
        assert!(room.rotate_secret().is_err());
        assert!(room
            .build_member_info_heal(&room.room_state.clone())
            .is_none());
        assert!(room.generate_missing_member_secrets().is_none());
        assert_eq!(room.build_rejoin_delta(), (None, None));
        assert!(!room.apply_deputy_change(MemberId::from(&owner_sk.verifying_key()), true));

        // Read-only bookkeeping is a no-op rather than a panic.
        room.capture_self_membership_data(&room.parameters());
        room.record_self_nickname_edit(
            MemberId::from(&invitee_sk.verifying_key()),
            AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: MemberId::from(&invitee_sk.verifying_key()),
                    version: 1,
                    preferred_nickname: SealedBytes::public(b"x".to_vec()),
                    deputies: Vec::new(),
                    kem_public_key: None,
                },
                &invitee_sk,
            ),
            "x".to_string(),
        );
        assert!(
            room.self_member_info.is_some(),
            "the nickname edit IS still cached: confirming the edited member is \
             us needs only the public half, which self_vk supplies. This is the \
             point of persisting self_vk — public-half bookkeeping keeps working \
             with no private key in hand."
        );
    }

    /// An owner who has lost the private key is still recognised as the owner
    /// (that is a property of the PUBLIC half), but still cannot rotate.
    /// Separated from the member case above because `is_self_owner` and
    /// `rotate_secret` disagree on purpose, and a future refactor that
    /// collapsed the ownership check into the key check would be wrong.
    #[test]
    fn an_owner_without_a_private_key_is_still_the_owner_but_cannot_rotate() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (_v0, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        room.self_sk = Some(owner_sk.clone());
        room.self_vk = Some(owner_sk.verifying_key());
        assert!(room.is_self_owner());
        assert!(room.rotate_secret().is_ok(), "precondition: rotation works");

        room.self_sk = None;
        assert!(
            room.is_self_owner(),
            "ownership is decided by the public half, which is still here"
        );
        assert!(
            room.rotate_secret().is_err(),
            "but rotation derives and signs, so it needs the private key"
        );
    }

    /// Refresh durability: `invitation_secrets` is persisted while
    /// `secrets` is `#[serde(skip)]`, so after a serde round-trip
    /// (simulating a page reload) the in-memory map is empty but
    /// `repopulate_secrets_from_state` recovers it from the persisted
    /// `invitation_secrets`.
    #[test]
    fn invitation_secrets_survive_roomdata_serde_round_trip() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        room.invitation_secrets.insert(0, v0_secret);
        room.set_secret(v0_secret, 0);

        let mut buf = Vec::new();
        ciborium::ser::into_writer(&room, &mut buf).unwrap();
        let mut decoded: RoomData = ciborium::de::from_reader(buf.as_slice()).unwrap();

        assert_eq!(
            decoded.invitation_secrets.get(&0u32),
            Some(&v0_secret),
            "invitation_secrets must persist across the round-trip"
        );
        assert!(
            decoded.secrets.is_empty(),
            "secrets is #[serde(skip)] — empty after deserialize"
        );

        let recovered = decoded.repopulate_secrets_from_state();
        assert_eq!(
            recovered, 1,
            "the secret is recovered from invitation_secrets"
        );
        assert_eq!(decoded.secrets.get(&0u32), Some(&v0_secret));
    }

    /// The room rotated after the invitation was created, so the invitation
    /// carries no secret at the current version: only the placeholder (the
    /// default handle) is sealed, under the newest version the invitee holds,
    /// never the chosen name. Deferring the record (the behaviour before
    /// freenet/river#43) would never publish the invitee's post-quantum key,
    /// and the owner seals no secret to a member without one. Members banned
    /// since that version still hold the older secret, so the heal swaps the
    /// chosen name in once the current secret arrives. Mirrors riverctl's
    /// `seal_invitee_nickname_seals_only_the_placeholder_when_invitation_lacks_current`.
    #[test]
    fn seal_invitee_nickname_seals_only_the_placeholder_when_invitation_lacks_current() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        // Room has rotated to v1; the invitation only carries v0.
        room.room_state.secrets.current_version = 1;
        let mut invitation_secrets = HashMap::new();
        invitation_secrets.insert(0u32, v0_secret);
        let sealed = seal_invitee_nickname(
            &room.room_state,
            &invitee_sk,
            &room.owner_vk,
            &invitation_secrets,
            "Alice",
        );
        let sealed = sealed.expect("seals the placeholder under the newest held version");
        match &sealed {
            SealedBytes::Private { secret_version, .. } => assert_eq!(*secret_version, 0),
            SealedBytes::Public { .. } => panic!("a private room's nickname must be sealed"),
        }
        let readers: HashMap<u32, [u8; 32]> = HashMap::from([(0, v0_secret)]);
        let opened = river_core::ecies::unseal_bytes_with_secrets(&sealed, &readers).unwrap();
        assert_eq!(
            opened,
            PLACEHOLDER_NICKNAME.as_bytes(),
            "the one placeholder every client seals"
        );
        assert_ne!(
            opened, b"Alice",
            "the chosen name is never sealed under an old secret"
        );
    }

    /// Twin of riverctl's `heal_private_room_seals_under_newest_held_version`:
    /// a stranded member holding only v0 of a room at v1 publishes the
    /// placeholder, not the chosen name, sealed under v0.
    #[test]
    fn build_member_info_heal_seals_the_placeholder_not_the_chosen_name_under_an_older_secret() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        room.room_state.secrets.current_version = 1;
        room.invitation_secrets.insert(0, v0_secret);
        room.self_nickname = Some("Alice".to_string());
        let state = room.room_state.clone();
        assert!(state
            .member_info
            .canonical(MemberId::from(&invitee_sk.verifying_key()))
            .is_none());

        let healed = room
            .build_member_info_heal(&state)
            .expect("publishes with the newest held version");
        assert_eq!(
            healed.member_info.kem_public_key,
            river_core::pq_kem::published_kem_public_key(&invitee_sk)
        );
        match &healed.member_info.preferred_nickname {
            SealedBytes::Private { secret_version, .. } => assert_eq!(*secret_version, 0),
            SealedBytes::Public { .. } => panic!("a private room's nickname must be sealed"),
        }
        let readers: HashMap<u32, [u8; 32]> = HashMap::from([(0, v0_secret)]);
        let sealed_name = healed.member_info.preferred_nickname.clone();
        let opened = river_core::ecies::unseal_bytes_with_secrets(&sealed_name, &readers).unwrap();
        assert_eq!(opened, PLACEHOLDER_NICKNAME.as_bytes());
        assert_ne!(opened, b"Alice");
    }

    /// A pruned member (absent from `members`) whose room still holds its
    /// version-0 placeholder record is not resealed, even with the current
    /// secret held and a chosen name: the reseal runs only after the
    /// membership check. Twin of riverctl's
    /// `heal_does_not_reseal_for_a_non_member`.
    #[test]
    fn build_member_info_heal_does_not_reseal_for_a_non_member() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();
        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        let v1_secret = [0x77u8; 32];
        room.room_state.secrets.current_version = 1;
        room.invitation_secrets.insert(0, v0_secret);
        room.invitation_secrets.insert(1, v1_secret);
        room.self_nickname = Some("Alice".to_string());

        let old: HashMap<u32, [u8; 32]> = HashMap::from([(0, v0_secret)]);
        let sealed =
            seal_invitee_nickname(&room.room_state, &invitee_sk, &room.owner_vk, &old, "Alice")
                .expect("the placeholder is sealed under v0");
        room.room_state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: MemberId::from(&invitee_vk),
                    version: 0,
                    preferred_nickname: sealed,
                    deputies: Vec::new(),
                    kem_public_key: river_core::pq_kem::published_kem_public_key(&invitee_sk),
                },
                &invitee_sk,
            ));

        // Control: a current member's placeholder is resealed.
        let state = room.room_state.clone();
        assert!(
            room.build_member_info_heal(&state).is_some(),
            "control: the member's placeholder is resealed"
        );

        // Pruned: not in `members`, nothing to publish.
        room.room_state
            .members
            .members
            .retain(|m| m.member.member_vk != invitee_vk);
        let state = room.room_state.clone();
        assert!(
            room.build_member_info_heal(&state).is_none(),
            "a pruned member's placeholder record is not resealed"
        );
    }

    /// An owner with no record and a stored nickname over the room's
    /// `max_nickname_size` gets a first record carrying the placeholder: not
    /// the long name (a client rule forbids signing it) and not a default
    /// handle.
    #[test]
    fn build_member_info_heal_gives_an_owner_with_an_over_limit_name_the_placeholder() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mut room = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        let max = room
            .room_state
            .configuration
            .configuration
            .max_nickname_size;
        let over = "a".repeat(max + 1);
        room.self_nickname = Some(over.clone());
        let state = room.room_state.clone();

        let heal = room.build_member_info_heal(&state).expect("a first record");
        let sealed_name = heal.member_info.preferred_nickname.clone();
        let name = sealed_name.to_string_lossy();
        assert_eq!(name, PLACEHOLDER_NICKNAME);
        assert_ne!(name, over);
        assert_ne!(
            name,
            crate::nickname::generate_default_nickname(&owner_sk.verifying_key())
        );
        assert!(heal.member_info.kem_public_key.is_some());

        // Control: a name at the limit is used as chosen.
        room.self_nickname = Some("a".repeat(max));
        let heal = room.build_member_info_heal(&state).expect("a first record");
        let at_limit = heal.member_info.preferred_nickname.clone();
        assert_eq!(at_limit.to_string_lossy(), "a".repeat(max));
    }

    /// The UI passes the room's `max_nickname_size` to the placeholder
    /// reseal: a chosen name over it is never signed, one at it is.
    #[test]
    fn build_member_info_heal_does_not_reseal_an_over_limit_chosen_name() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();
        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        let v1_secret = [0x77u8; 32];
        room.room_state.secrets.current_version = 1;
        room.invitation_secrets.insert(0, v0_secret);
        room.invitation_secrets.insert(1, v1_secret);

        let old: HashMap<u32, [u8; 32]> = HashMap::from([(0, v0_secret)]);
        let sealed =
            seal_invitee_nickname(&room.room_state, &invitee_sk, &room.owner_vk, &old, "x")
                .expect("the placeholder is sealed under v0");
        room.room_state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: MemberId::from(&invitee_vk),
                    version: 0,
                    preferred_nickname: sealed,
                    deputies: Vec::new(),
                    kem_public_key: river_core::pq_kem::published_kem_public_key(&invitee_sk),
                },
                &invitee_sk,
            ));
        let max = room
            .room_state
            .configuration
            .configuration
            .max_nickname_size;
        let state = room.room_state.clone();

        room.self_nickname = Some("a".repeat(max));
        assert!(
            room.build_member_info_heal(&state).is_some(),
            "control: a name at the limit replaces the placeholder"
        );
        room.self_nickname = Some("a".repeat(max + 1));
        assert!(
            room.build_member_info_heal(&state).is_none(),
            "a name over the limit is never signed"
        );
    }

    /// Holding versions {0, 1, 2} while the room is at 3: the placeholder is
    /// sealed under 2, the newest held, never an older one. Twin of the
    /// desktop app's join test.
    #[test]
    fn newest_held_secret_and_the_heal_use_the_newest_of_several_older_versions() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (_, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        let (s0, s1, s2) = ([0x10u8; 32], [0x11u8; 32], [0x12u8; 32]);
        room.room_state.secrets.current_version = 3;
        room.invitation_secrets.insert(0, s0);
        room.invitation_secrets.insert(1, s1);
        room.invitation_secrets.insert(2, s2);
        room.self_nickname = Some("Alice".to_string());
        let inv: HashMap<u32, [u8; 32]> = room.invitation_secrets.clone().into_iter().collect();

        let (secret, version) =
            newest_held_secret(&room.room_state, &invitee_sk, &room.owner_vk, &inv)
                .expect("an older version is held");
        assert_eq!((secret, version), (s2, 2));

        let state = room.room_state.clone();
        let healed = room
            .build_member_info_heal(&state)
            .expect("publishes the placeholder");
        match &healed.member_info.preferred_nickname {
            SealedBytes::Private { secret_version, .. } => assert_eq!(*secret_version, 2),
            SealedBytes::Public { .. } => panic!("a private room's nickname must be sealed"),
        }
        let readers: HashMap<u32, [u8; 32]> = HashMap::from([(2, s2)]);
        let sealed_name = healed.member_info.preferred_nickname.clone();
        assert_eq!(
            river_core::ecies::unseal_bytes_with_secrets(&sealed_name, &readers).unwrap(),
            PLACEHOLDER_NICKNAME.as_bytes()
        );
    }

    /// An owner's `generate_missing_member_secrets` seals nothing until the
    /// owner's own record carries its key; then it serves a keyed member that
    /// lacks a wrap.
    #[test]
    fn generate_missing_member_secrets_waits_for_the_owners_key() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let member_id = MemberId::from(&member_sk.verifying_key());
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        let v0_secret = *room.secrets.get(&0).expect("v0 seeded");
        // The owner can read v0 (the old blob), as a real room's owner does.
        append_encrypted_secret_for(&mut room.room_state, &owner_sk, &owner_vk, &v0_secret, 0);
        room.room_state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id,
                    version: 0,
                    preferred_nickname: SealedBytes::public(b"Mem".to_vec()),
                    deputies: Vec::new(),
                    kem_public_key: river_core::pq_kem::published_kem_public_key(&member_sk),
                },
                &member_sk,
            ));
        let owner_id = MemberId::from(&owner_vk);
        let with_owner_record = room.room_state.member_info.clone();

        // Keyed owner and keyed member lacking a wrap: something to send.
        let d = room
            .generate_missing_member_secrets()
            .expect("a keyed member lacks a wrap");
        assert!(d
            .new_member_key_wraps
            .iter()
            .any(|w| w.wrap.member_id == member_id));
        assert!(!d.new_encrypted_secrets_v2.is_empty());

        // No record for the owner: nothing.
        room.room_state
            .member_info
            .member_info
            .retain(|i| i.member_info.member_id != owner_id);
        assert!(room.generate_missing_member_secrets().is_none());

        // A record without the key: nothing.
        let mut keyless = with_owner_record.clone();
        for rec in keyless.member_info.iter_mut() {
            if rec.member_info.member_id == owner_id {
                let mut i = rec.member_info.clone();
                i.kem_public_key = None;
                *rec = AuthorizedMemberInfo::new_with_member_key(i, &owner_sk);
            }
        }
        room.room_state.member_info = keyless;
        assert!(room.generate_missing_member_secrets().is_none());

        // Keyed again: Some.
        room.room_state.member_info = with_owner_record;
        assert!(room.generate_missing_member_secrets().is_some());
    }

    /// End to end for an invitee whose invitation predates the room's latest
    /// rotation: the join seals the default handle under v0, nothing more
    /// happens while v1 has not arrived, then the heal re-signs the record one
    /// version up with the chosen name sealed under v1, and a second heal on
    /// the result does nothing (no loop).
    #[test]
    fn invitee_with_an_older_invitation_gets_its_chosen_name_sealed_under_the_current_secret() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();
        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        let v1_secret = [0x77u8; 32];
        room.room_state.secrets.current_version = 1;
        room.invitation_secrets.insert(0, v0_secret);
        room.self_nickname = Some("Alice".to_string());

        // Join: the invitation carries only v0.
        let invitation: HashMap<u32, [u8; 32]> = HashMap::from([(0, v0_secret)]);
        let sealed = seal_invitee_nickname(
            &room.room_state,
            &invitee_sk,
            &room.owner_vk,
            &invitation,
            "Alice",
        )
        .expect("the placeholder is sealed under v0");
        let record = |version: u32, nickname: SealedBytes| {
            AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: MemberId::from(&invitee_vk),
                    version,
                    preferred_nickname: nickname,
                    deputies: Vec::new(),
                    kem_public_key: river_core::pq_kem::published_kem_public_key(&invitee_sk),
                },
                &invitee_sk,
            )
        };
        room.room_state
            .member_info
            .member_info
            .push(record(0, sealed));

        // v1 has not reached the invitee: nothing to publish.
        let state = room.room_state.clone();
        assert!(room.build_member_info_heal(&state).is_none());

        // v1 arrives.
        append_encrypted_secret_for(&mut room.room_state, &owner_sk, &invitee_vk, &v1_secret, 1);
        let state = room.room_state.clone();
        let healed = room
            .build_member_info_heal(&state)
            .expect("the chosen name replaces the placeholder");
        assert_eq!(healed.member_info.version, 1);
        match &healed.member_info.preferred_nickname {
            SealedBytes::Private { secret_version, .. } => assert_eq!(*secret_version, 1),
            SealedBytes::Public { .. } => panic!("a private room's nickname must be sealed"),
        }
        let readers: HashMap<u32, [u8; 32]> = HashMap::from([(0, v0_secret), (1, v1_secret)]);
        let sealed_name = healed.member_info.preferred_nickname.clone();
        assert_eq!(
            river_core::ecies::unseal_bytes_with_secrets(&sealed_name, &readers).unwrap(),
            b"Alice"
        );

        // Applied: nothing left to heal.
        let mut after = room.room_state.clone();
        after.member_info.member_info.push(healed);
        assert!(room.build_member_info_heal(&after).is_none());
    }

    /// An owner with no record at all gets a first one from the rotation
    /// itself, carrying its post-quantum key, so the owner holds the new
    /// version (a rotation that refused here left such an owner stuck).
    #[test]
    fn rotate_secret_publishes_a_first_owner_record_and_the_owner_reads_the_new_version() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        room.room_state
            .member_info
            .member_info
            .retain(|i| i.member_info.member_id != owner_id);
        assert!(room.room_state.member_info.canonical(owner_id).is_none());

        let secrets_delta = room.rotate_secret().expect("a first record is published");
        let record = room
            .room_state
            .member_info
            .canonical(owner_id)
            .expect("the rotation published the owner's first record");
        assert_eq!(
            record.member_info.kem_public_key,
            river_core::pq_kem::published_kem_public_key(&owner_sk)
        );
        assert!(record.member_info.kem_public_key.is_some());
        assert!(river_core::pq_secrets::owner_holds_key(
            &owner_sk,
            &room.room_state
        ));
        // The name is sealed under the NEW version: the member being banned
        // holds version 0 and must not read it.
        match &record.member_info.preferred_nickname {
            SealedBytes::Private { secret_version, .. } => assert_eq!(
                *secret_version, 1,
                "the owner's name is sealed under the version the rotation publishes"
            ),
            other => panic!("expected a sealed nickname, got {other:?}"),
        }

        let params = ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        };
        let parent = room.room_state.clone();
        let mut applied = parent.clone();
        applied
            .apply_delta(
                &parent,
                &params,
                &Some(river_core::room_state::ChatRoomStateV1Delta {
                    secrets: Some(secrets_delta),
                    ..Default::default()
                }),
            )
            .expect("the rotation applies");
        let held = river_core::pq_secrets::secrets_for_member(
            &owner_sk,
            &owner_sk.verifying_key(),
            &applied.secrets,
        );
        assert!(
            held.contains_key(&1),
            "the owner reads the new version: {:?}",
            held.keys().collect::<Vec<_>>()
        );
        // And the name opens under it.
        let sealed_name = &record.member_info.preferred_nickname;
        let held_map: HashMap<u32, [u8; 32]> = held.iter().map(|(v, s)| (*v, *s)).collect();
        let opened = river_core::ecies::unseal_bytes_with_secrets(sealed_name, &held_map)
            .expect("the owner's name opens under the published version");
        assert_eq!(
            Some(String::from_utf8(opened).unwrap()),
            room.self_nickname
                .clone()
                .or(Some(PLACEHOLDER_NICKNAME.to_string()))
        );
    }

    /// A rotation refused (no member to seal for) leaves the room as it was:
    /// no first owner record sealed under a version that is never published.
    #[test]
    fn a_refused_rotation_publishes_no_owner_record() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        room.room_state
            .member_info
            .member_info
            .retain(|i| i.member_info.member_id != owner_id);
        room.room_state.members.members.clear();
        let before = room.room_state.clone();
        let before_info = room.self_member_info.clone();

        let err = room.rotate_secret().expect_err("nobody to seal for");
        assert!(err.contains("No members"), "{err}");
        assert!(room.room_state.member_info.canonical(owner_id).is_none());
        assert_eq!(room.room_state, before, "the room is unchanged");
        assert_eq!(room.self_member_info, before_info);
    }

    /// An owner record without the key is fixed by the rotation itself: the
    /// key lands in `room_state` and the owner can read the new version.
    #[test]
    fn rotate_secret_publishes_a_keyless_owner_records_key_and_the_owner_reads_the_new_version() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        for rec in room.room_state.member_info.member_info.iter_mut() {
            if rec.member_info.member_id == owner_id {
                let mut i = rec.member_info.clone();
                i.kem_public_key = None;
                *rec = AuthorizedMemberInfo::new_with_member_key(i, &owner_sk);
            }
        }
        assert!(!river_core::pq_secrets::owner_holds_key(
            &owner_sk,
            &room.room_state
        ));

        let secrets_delta = room.rotate_secret().expect("a keyless record is fixed");
        assert!(river_core::pq_secrets::owner_holds_key(
            &owner_sk,
            &room.room_state
        ));
        let params = ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        };
        let parent = room.room_state.clone();
        let mut applied = parent.clone();
        applied
            .apply_delta(
                &parent,
                &params,
                &Some(river_core::room_state::ChatRoomStateV1Delta {
                    secrets: Some(secrets_delta),
                    ..Default::default()
                }),
            )
            .expect("the rotation applies");
        let held = river_core::pq_secrets::secrets_for_member(
            &owner_sk,
            &owner_sk.verifying_key(),
            &applied.secrets,
        );
        assert!(
            held.contains_key(&1),
            "the owner reads the new version: {:?}",
            held.keys().collect::<Vec<_>>()
        );
    }

    /// `seal_invitee_nickname` prefers the owner-signed contract secret
    /// over an invitation-carried secret for the same version.
    #[test]
    fn seal_invitee_nickname_prefers_contract_secret() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let (v0_secret, mut room) = make_private_invitee_room(&owner_sk, &invitee_sk);
        append_encrypted_secret_for(
            &mut room.room_state,
            &owner_sk,
            &invitee_sk.verifying_key(),
            &v0_secret,
            0,
        );
        // A wrong invitation secret for the same version.
        let mut invitation_secrets = HashMap::new();
        invitation_secrets.insert(0u32, [0xCDu8; 32]);
        let sealed = seal_invitee_nickname(
            &room.room_state,
            &invitee_sk,
            &room.owner_vk,
            &invitation_secrets,
            "Bob",
        )
        .expect("the contract secret should let the nickname seal");
        // Sealed against the contract secret → unsealing with it succeeds.
        let mut good = HashMap::new();
        good.insert(0u32, v0_secret);
        assert!(
            crate::util::ecies::unseal_bytes_with_secrets(&sealed, &good).is_ok(),
            "nickname must be sealed with the authoritative contract secret"
        );
    }

    /// Source-grep pin: `seal_invitee_nickname` must remain wired into the
    /// invitation-accept path. If a refactor drops the call and reverts to
    /// an inline `SealedBytes::public` seal, a private room would leak a
    /// plaintext nickname — this fails CI before that can happen.
    #[test]
    fn seal_invitee_nickname_call_site_pinned() {
        let contents = include_str!("components/app/freenet_api/response_handler/get_response.rs");
        assert_eq!(
            contents.matches("seal_invitee_nickname(").count(),
            1,
            "seal_invitee_nickname must be called exactly once in get_response.rs"
        );
    }

    // ------------------------------------------------------------------
    // #411 round 6 A: ban-status consumers must use the ENFORCING banned
    // set (deputy-aware), not the raw `bans.0` list. An INERT ban — a
    // revoked-deputy tombstone or an otherwise-unauthorized banner — removes
    // nobody, so it must not block the target in the UI nor omit their secret
    // on rotation.
    // ------------------------------------------------------------------

    /// Build a room owned by `owner_sk` with two members `d` and `t`, both
    /// invited directly by the owner (so `d` is NOT an ancestor of `t` and
    /// holds no authority over `t` unless separately deputized). Each member
    /// gets a self-signed public `member_info` entry (version 0, no deputies).
    /// `private` seeds the deterministic owner-derived v0 secret so
    /// `rotate_secret` has a current version to rotate from. `self_sk` is the
    /// owner; callers override it for the send/participate checks.
    fn make_room_owner_d_t(
        owner_sk: &SigningKey,
        d_sk: &SigningKey,
        t_sk: &SigningKey,
        private: bool,
    ) -> RoomData {
        let owner_vk = owner_sk.verifying_key();
        let owner_id: MemberId = owner_vk.into();

        let mut config = Configuration {
            owner_member_id: owner_id,
            privacy_mode: if private {
                PrivacyMode::Private
            } else {
                PrivacyMode::Public
            },
            ..Configuration::default()
        };
        config.configuration_version = 1;
        let mut room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, owner_sk),
            ..Default::default()
        };

        for member_sk in [d_sk, t_sk] {
            let member_vk = member_sk.verifying_key();
            let member = Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk,
            };
            room_state
                .members
                .members
                .push(AuthorizedMember::new(member, owner_sk));
            let info = MemberInfo {
                member_id: member_vk.into(),
                version: 0,
                preferred_nickname: SealedBytes::public(b"m".to_vec()),
                deputies: Vec::new(),
                kem_public_key: None,
            };
            room_state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new_with_member_key(info, member_sk));
        }

        let mut secrets = HashMap::new();
        if private {
            let v0_secret =
                river_core::key_derivation::derive_room_secret(&owner_sk.to_bytes(), &owner_vk, 0);
            let v0_record = SecretVersionRecordV1 {
                version: 0,
                cipher_spec: RoomCipherSpec::Aes256Gcm,
                created_at: get_current_system_time().into(),
            };
            room_state
                .secrets
                .versions
                .push(AuthorizedSecretVersionRecord::new(v0_record, owner_sk));
            room_state.secrets.current_version = 0;
            secrets.insert(0u32, v0_secret);

            // Owner-issued encrypted_secrets at the CURRENT version for both
            // members. This is the #110 exemption: a current-version secret
            // recipient is not inactivity-pruned by `post_apply_cleanup`, so D
            // and T survive an `apply_delta` (needed by the deputize/revoke
            // test, which applies a member_info delta through cleanup).
            for member_sk in [d_sk, t_sk] {
                let member_vk = member_sk.verifying_key();
                let (ciphertext, nonce, ephemeral_key) =
                    encrypt_secret_for_member(&v0_secret, &member_vk);
                let enc = EncryptedSecretForMemberV1 {
                    member_id: member_vk.into(),
                    secret_version: 0,
                    ciphertext,
                    nonce,
                    sender_ephemeral_public_key: ephemeral_key.to_bytes(),
                    provider: owner_id,
                };
                room_state
                    .secrets
                    .encrypted_secrets
                    .push(AuthorizedEncryptedSecretForMember::new(enc, owner_sk));
            }
        }

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_key = ContractKey::from_params_and_code(
            Parameters::from(params_bytes),
            ContractCode::from(ROOM_CONTRACT_WASM),
        );

        RoomData {
            owner_vk,
            room_state,
            self_sk: Some(owner_sk.clone()),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets,
            current_secret_version: if private { Some(0) } else { None },
            last_secret_rotation: if private {
                Some(get_current_system_time())
            } else {
                None
            },
            key_migrated_to_delegate: false,
            self_authorized_member: None,
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        }
    }

    /// Push a ban of `target` signed by `banner_sk` (attributed to `banner_id`).
    fn push_ban(
        room: &mut RoomData,
        target: MemberId,
        banner_id: MemberId,
        banner_sk: &SigningKey,
    ) {
        use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
        let ban = UserBan {
            owner_member_id: room.owner_vk.into(),
            banned_at: get_current_system_time().into(),
            banned_user: target,
        };
        room.room_state
            .bans
            .0
            .push(AuthorizedUserBan::new(ban, banner_id, banner_sk));
    }

    #[test]
    fn inert_ban_does_not_block_send_or_participate() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let d_sk = SigningKey::generate(&mut rng);
        let t_sk = SigningKey::generate(&mut rng);
        let d_id = MemberId::from(&d_sk.verifying_key());
        let t_id = MemberId::from(&t_sk.verifying_key());

        let mut room = make_room_owner_d_t(&owner_sk, &d_sk, &t_sk, false);
        // D — a plain member, NOT a deputy and NOT an ancestor of T — bans T.
        // The signature verifies (D is a member) but D has no authority over T,
        // so the ban is INERT and must remove nobody.
        push_ban(&mut room, t_id, d_id, &d_sk);

        assert!(
            !room.enforced_banned_member_ids().contains(&t_id),
            "an unauthorized banner's ban must be inert"
        );

        // As T, sending / participating must be allowed despite the stored ban.
        room.self_sk = Some(t_sk);
        assert_eq!(room.can_send_message(), Ok(()));
        assert_eq!(room.can_participate(), Ok(()));
    }

    #[test]
    fn authorized_ban_blocks_send_and_participate() {
        // Tautology guard for `inert_ban_...`: an ENFORCED (owner-signed) ban
        // must still block the target — proving `enforced_banned_member_ids`
        // isn't just always-empty.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let d_sk = SigningKey::generate(&mut rng);
        let t_sk = SigningKey::generate(&mut rng);
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        let t_id = MemberId::from(&t_sk.verifying_key());

        let mut room = make_room_owner_d_t(&owner_sk, &d_sk, &t_sk, false);
        push_ban(&mut room, t_id, owner_id, &owner_sk);

        assert!(
            room.enforced_banned_member_ids().contains(&t_id),
            "an owner ban must enforce"
        );

        room.self_sk = Some(t_sk);
        assert_eq!(room.can_send_message(), Err(SendMessageError::UserBanned));
        assert_eq!(room.can_participate(), Err(SendMessageError::UserBanned));
    }

    /// Give each key's member a member_info record that publishes its
    /// post-quantum key: only such members receive wraps and v2 blobs.
    fn publish_kem_keys(room: &mut RoomData, sks: &[&SigningKey]) {
        for sk in sks {
            let id = MemberId::from(&sk.verifying_key());
            let infos = &mut room.room_state.member_info.member_info;
            let version = infos
                .iter()
                .filter(|i| i.member_info.member_id == id)
                .map(|i| i.member_info.version + 1)
                .max()
                .unwrap_or(0);
            infos.retain(|i| i.member_info.member_id != id);
            infos.push(AuthorizedMemberInfo::new(
                MemberInfo {
                    member_id: id,
                    version,
                    preferred_nickname: SealedBytes::public(b"m".to_vec()),
                    deputies: Vec::new(),
                    kem_public_key: river_core::pq_kem::published_kem_public_key(sk),
                },
                sk,
            ));
        }
    }

    #[test]
    fn rotate_secret_keeps_inert_ban_target_but_drops_enforced_one() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let d_sk = SigningKey::generate(&mut rng);
        let t_sk = SigningKey::generate(&mut rng);
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        let d_id = MemberId::from(&d_sk.verifying_key());
        let t_id = MemberId::from(&t_sk.verifying_key());

        // Inert-ban case: D's unauthorized ban of T must NOT exclude T from the
        // rotated secret set.
        let mut room = make_room_owner_d_t(&owner_sk, &d_sk, &t_sk, true);
        publish_kem_keys(&mut room, &[&owner_sk, &d_sk, &t_sk]);
        push_ban(&mut room, t_id, d_id, &d_sk);
        let delta = room.rotate_secret().expect("owner rotate should succeed");
        let new_version = delta
            .current_version
            .expect("rotation sets current_version");
        let recipients: std::collections::HashSet<MemberId> = delta
            .new_encrypted_secrets_v2
            .iter()
            .filter(|s| s.secret.secret_version == new_version)
            .map(|s| s.secret.member_id)
            .collect();
        assert!(
            recipients.contains(&t_id),
            "inert-ban target must still receive the rotated secret"
        );
        assert!(recipients.contains(&d_id));

        // Contrast: an owner (authorized) ban of T DOES exclude T.
        let mut room2 = make_room_owner_d_t(&owner_sk, &d_sk, &t_sk, true);
        publish_kem_keys(&mut room2, &[&owner_sk, &d_sk, &t_sk]);
        push_ban(&mut room2, t_id, owner_id, &owner_sk);
        let delta2 = room2.rotate_secret().expect("owner rotate should succeed");
        let new_version2 = delta2
            .current_version
            .expect("rotation sets current_version");
        let recipients2: std::collections::HashSet<MemberId> = delta2
            .new_encrypted_secrets_v2
            .iter()
            .filter(|s| s.secret.secret_version == new_version2)
            .map(|s| s.secret.member_id)
            .collect();
        assert!(
            !recipients2.contains(&t_id),
            "enforced-ban target must be excluded from the rotated secret"
        );
        assert!(
            delta2
                .new_member_key_wraps
                .iter()
                .all(|w| w.wrap.member_id != t_id),
            "enforced-ban target must get no key wrap"
        );
        assert!(recipients2.contains(&d_id));
    }

    // ------------------------------------------------------------------
    // #411 round 7 / Codex P2 #5: a deputy/ancestor ban of an ALREADY-REMOVED
    // self must still be classified ENFORCED. `enforced_banned_member_ids`
    // walks the invite chain via the LIVE members list only, so once self has
    // been pruned from `members` (a prior ban+prune), `is_ban_authorized`
    // cannot reconstruct self's ancestry (the walk starts at
    // `members_by_id.get(&self)`, which returns `None`) and a non-owner
    // (deputy/ancestor) ban of self misreads as inert — `can_send_message`
    // then wrongly allows a rejoin that the contract immediately re-bans (a
    // flap). `is_self_enforced_banned` must reconstruct self's ancestry from
    // `self_authorized_member` to catch this.
    // ------------------------------------------------------------------

    #[test]
    fn ancestor_ban_of_already_removed_self_is_enforced() {
        use river_core::room_state::ban::{AuthorizedUserBan, UserBan};

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let d_sk = SigningKey::generate(&mut rng);
        let d_vk = d_sk.verifying_key();
        let d_id = MemberId::from(&d_vk);
        let s_sk = SigningKey::generate(&mut rng);
        let s_vk = s_sk.verifying_key();
        let s_id = MemberId::from(&s_vk);

        let mut config = Configuration {
            owner_member_id: owner_id,
            ..Configuration::default()
        };
        config.configuration_version = 1;
        let mut room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, &owner_sk),
            ..Default::default()
        };

        // D is invited by the owner and stays a LIVE member.
        let d_member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: d_vk,
        };
        room_state
            .members
            .members
            .push(AuthorizedMember::new(d_member, &owner_sk));

        // S is invited by D (D is S's strict ancestor / inviter), but S has
        // ALREADY been removed from the live members list (simulating a
        // prior ban+prune) — only `self_authorized_member` remembers the
        // invite chain now.
        let s_member = Member {
            owner_member_id: owner_id,
            invited_by: d_id,
            member_vk: s_vk,
        };
        let s_authorized_member = AuthorizedMember::new(s_member, &d_sk);

        // D bans S. D is S's strict ancestor, so this ban is authorized
        // (enforcing) regardless of deputies.
        let ban = UserBan {
            owner_member_id: owner_id,
            banned_at: get_current_system_time().into(),
            banned_user: s_id,
        };
        room_state
            .bans
            .0
            .push(AuthorizedUserBan::new(ban, d_id, &d_sk));

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_key = ContractKey::from_params_and_code(
            Parameters::from(params_bytes),
            ContractCode::from(ROOM_CONTRACT_WASM),
        );

        let room = RoomData {
            owner_vk,
            room_state,
            self_sk: Some(s_sk),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: Some(s_authorized_member),
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        };

        // Sanity check pinning the bug: the raw live-members-only view
        // (`enforced_banned_member_ids`) can't see S's ancestry once S is
        // absent from `room_state.members`, so it misclassifies this
        // genuinely-authorized ban as inert. `can_send_message` /
        // `can_participate` must NOT rely on this alone.
        assert!(
            !room.enforced_banned_member_ids().contains(&s_id),
            "sanity: the raw live-members view can't see S's ancestry"
        );

        assert_eq!(room.can_send_message(), Err(SendMessageError::UserBanned));
        assert_eq!(room.can_participate(), Err(SendMessageError::UserBanned));
    }

    // ------------------------------------------------------------------
    // #411 round 6 B: deputize/revoke must refresh the cached
    // `self_member_info` so a later inactivity-rejoin republishes the UPDATED
    // deputies, not a stale record that would reactivate a revoked grant.
    // ------------------------------------------------------------------

    #[test]
    fn apply_deputy_change_caches_self_member_info() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let d_sk = SigningKey::generate(&mut rng);
        let t_sk = SigningKey::generate(&mut rng);
        let d_id = MemberId::from(&d_sk.verifying_key());
        let t_id = MemberId::from(&t_sk.verifying_key());

        // Local user is D (a non-owner member with a member_info entry). Use a
        // private room so the owner-issued current-version secret keeps D and T
        // through `apply_delta`'s inactivity-prune (see `make_room_owner_d_t`).
        let mut room = make_room_owner_d_t(&owner_sk, &d_sk, &t_sk, true);
        room.self_sk = Some(d_sk);
        assert!(room.self_member_info.is_none());

        // Deputize T: the cached record must carry the new grant.
        assert!(room.apply_deputy_change(t_id, true));
        let cached = room.self_member_info.clone().expect("self record cached");
        assert_eq!(cached.member_info.member_id, d_id);
        assert_eq!(cached.member_info.deputies, vec![t_id]);
        // The cache mirrors the just-applied on-state record exactly.
        let in_state = room
            .room_state
            .member_info
            .member_info
            .iter()
            .filter(|i| i.member_info.member_id == d_id)
            .max_by_key(|i| i.member_info.version)
            .expect("D has member_info in state");
        assert_eq!(cached.member_info.version, in_state.member_info.version);
        assert_eq!(cached.member_info.deputies, in_state.member_info.deputies);

        // Revoke: the cached record must drop the grant, so a rejoin cannot
        // reactivate revoked authority (#411 round 6 B).
        assert!(room.apply_deputy_change(t_id, false));
        let cached2 = room.self_member_info.clone().expect("self record cached");
        assert!(
            cached2.member_info.deputies.is_empty(),
            "revoke must clear the cached deputy grant"
        );
        assert!(cached2.member_info.version > cached.member_info.version);
    }

    // ------------------------------------------------------------------
    // #411 round 8 (Fix E): `apply_deputy_change` must route through the
    // CANONICAL member_info record (highest member_info_rank: version, then
    // signature digest), not a first-match `.find()`, and must derive the
    // republished version from the higher of the canonical room_state
    // version and the cached `self_member_info` version. `verify` accepts
    // duplicate member_info records per member_id (migration safety), so a
    // client can hold a grant+revoke duplicate for self before cleanup runs;
    // seeding a deputy edit from the losing (already-revoked) record would
    // resurrect a revoked deputy grant at a higher rank.
    // ------------------------------------------------------------------

    #[test]
    fn apply_deputy_change_uses_canonical_base_and_version() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let t_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let t_id = MemberId::from(&t_sk.verifying_key());

        // Two SAME-VERSION (both version 1) signed records for D: one
        // "clean" (no deputies) and one "stale_grant" that already lists T
        // as a deputy. `verify` accepts duplicate member_info records at the
        // same version (a genuine concurrent-edit collision). Which one is
        // CANONICAL is decided by `member_info_rank`'s signature-DIGEST
        // tiebreak (freenet/river#571; before that it compared raw signature
        // bytes), not Vec position — retry with fresh D keys until "clean"
        // outranks "stale_grant" by that digest, so the test's expectations
        // don't depend on how ed25519 happens to sign one particular key's
        // bytes.
        //
        // The digest is recomputed here from blake3 rather than calling into
        // river-core (`member_info_rank`/`sig_digest` are private anyway):
        // a fixture that picked its key via the implementation under test
        // would make the `canonical` sanity assertion below tautological.
        // Computed independently, a change to the digest function or to which
        // bytes it keeps makes this pick the wrong key and that assertion fails.
        let sig_digest = |sig: &ed25519_dalek::Signature| -> [u8; 16] {
            let hash = blake3::hash(&sig.to_bytes());
            hash.as_bytes()[..16].try_into().unwrap()
        };
        let (d_sk, clean_authorized, stale_grant_authorized) = 'retry: {
            for _ in 0..500 {
                let d_sk = SigningKey::generate(&mut rng);
                let d_id = MemberId::from(&d_sk.verifying_key());
                let clean = MemberInfo {
                    member_id: d_id,
                    version: 1,
                    preferred_nickname: SealedBytes::public(b"D".to_vec()),
                    deputies: vec![],
                    kem_public_key: None,
                };
                let clean_authorized = AuthorizedMemberInfo::new_with_member_key(clean, &d_sk);
                let stale_grant = MemberInfo {
                    member_id: d_id,
                    version: 1,
                    preferred_nickname: SealedBytes::public(b"D".to_vec()),
                    deputies: vec![t_id],
                    kem_public_key: None,
                };
                let stale_grant_authorized =
                    AuthorizedMemberInfo::new_with_member_key(stale_grant, &d_sk);
                if sig_digest(&clean_authorized.signature)
                    > sig_digest(&stale_grant_authorized.signature)
                {
                    break 'retry (d_sk, clean_authorized, stale_grant_authorized);
                }
            }
            panic!(
                "failed to find a D key where 'clean' outranks 'stale_grant' by signature digest"
            );
        };
        let d_id = MemberId::from(&d_sk.verifying_key());

        let mut config = Configuration {
            owner_member_id: owner_id,
            ..Configuration::default()
        };
        config.configuration_version = 1;
        let mut room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, &owner_sk),
            ..Default::default()
        };

        // D and T are both live members.
        for member_sk in [&d_sk, &t_sk] {
            let member = Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: member_sk.verifying_key(),
            };
            room_state
                .members
                .members
                .push(AuthorizedMember::new(member, &owner_sk));
        }

        // Push the LOSER (stale_grant) FIRST and the canonical winner (clean)
        // LAST, so vector position and rank disagree. Both records tie on
        // version=1, so any selector that ignores the signature digest returns
        // stale_grant — the wrong one — whether it is a first-match `.find()` or
        // a version-only comparison that keeps the first on a tie. Only a
        // selector ranking by `(version, signature-digest)` returns clean, which
        // the retry loop above guaranteed outranks stale_grant.
        //
        // The order matters and was flipped deliberately: it used to be
        // clean-first, which caught a version-only `max_by_key` (whose documented
        // tie-break returns the LAST element). `canonical` now keeps the FIRST
        // maximum, to agree with `dedup_to_canonical` and `apply_delta`, so
        // clean-first would let a version-only selector return the right answer
        // by accident and the test would prove nothing.
        room_state
            .member_info
            .member_info
            .push(stale_grant_authorized.clone());
        room_state
            .member_info
            .member_info
            .push(clean_authorized.clone());
        assert_eq!(
            room_state
                .member_info
                .canonical(d_id)
                .map(|i| &i.member_info.deputies),
            Some(&vec![]),
            "sanity: canonical must select the clean record"
        );

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_key = ContractKey::from_params_and_code(
            Parameters::from(params_bytes),
            ContractCode::from(ROOM_CONTRACT_WASM),
        );

        let mut room = RoomData {
            owner_vk,
            room_state,
            self_sk: Some(d_sk),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: None,
            invite_chain: vec![],
            // No cache: version must derive from the canonical room_state
            // record alone in this scenario (max(1, 0)+1 = 2).
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        };

        // Deputize T. Since the CANONICAL base (clean) does not yet list T,
        // this is a genuine change that must publish. A selector that ignores
        // the signature digest — a first-match `.find()`, or a version-only
        // comparison — instead selects `stale_grant` (first in the Vec, tied on
        // version), which ALREADY lists T, so the buggy code short-circuits on
        // "already a deputy, nothing to publish" and returns `false` without
        // publishing anything.
        assert!(
            room.apply_deputy_change(t_id, true),
            "must publish a change: canonical base (clean) does not yet list T"
        );

        let cached = room.self_member_info.clone().expect("self record cached");
        assert_eq!(
            cached.member_info.version, 2,
            "version must be max(canonical=1, cache=0)+1 = 2"
        );
        assert_eq!(
            cached.member_info.deputies,
            vec![t_id],
            "base must be the canonical (clean) record with T newly added, \
             not the losing stale_grant record"
        );
    }

    #[test]
    fn apply_deputy_change_version_derived_from_cache_when_higher() {
        // On a stale/reset client, `self_member_info` (the cache) can carry a
        // HIGHER version than the room_state's canonical record — e.g. after
        // a prior edit was cached locally but the client's own room_state
        // view has not caught up. Deriving the next version from room_state
        // alone would collide with a still-propagating record at the SAME
        // version, risking losing the digest tiebreak and silently
        // no-op'ing the change. The next version must be derived from the
        // HIGHER of the two sources.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let d_sk = SigningKey::generate(&mut rng);
        let t_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let d_id = MemberId::from(&d_sk.verifying_key());
        let t_id = MemberId::from(&t_sk.verifying_key());

        let mut config = Configuration {
            owner_member_id: owner_id,
            ..Configuration::default()
        };
        config.configuration_version = 1;
        let mut room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, &owner_sk),
            ..Default::default()
        };

        for member_sk in [&d_sk, &t_sk] {
            let member = Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: member_sk.verifying_key(),
            };
            room_state
                .members
                .members
                .push(AuthorizedMember::new(member, &owner_sk));
        }

        // room_state's canonical record for D is at version 2.
        let info_v2 = MemberInfo {
            member_id: d_id,
            version: 2,
            preferred_nickname: SealedBytes::public(b"D".to_vec()),
            deputies: vec![],
            kem_public_key: None,
        };
        let authorized_v2 = AuthorizedMemberInfo::new_with_member_key(info_v2, &d_sk);
        room_state
            .member_info
            .member_info
            .push(authorized_v2.clone());

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_key = ContractKey::from_params_and_code(
            Parameters::from(params_bytes),
            ContractCode::from(ROOM_CONTRACT_WASM),
        );

        // The cache (`self_member_info`) is AHEAD of room_state, at version 5
        // (simulating a locally-applied edit not yet reflected in room_state).
        let info_v5 = MemberInfo {
            member_id: d_id,
            version: 5,
            preferred_nickname: SealedBytes::public(b"D".to_vec()),
            deputies: vec![],
            kem_public_key: None,
        };
        let authorized_v5 = AuthorizedMemberInfo::new_with_member_key(info_v5, &d_sk);

        let mut room = RoomData {
            owner_vk,
            room_state,
            self_sk: Some(d_sk),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: None,
            invite_chain: vec![],
            self_member_info: Some(authorized_v5),
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        };

        assert!(room.apply_deputy_change(t_id, true));
        let cached = room.self_member_info.clone().expect("self record cached");
        assert_eq!(
            cached.member_info.version, 6,
            "version must be max(canonical=2, cache=5)+1 = 6, not room_state-only 3"
        );
    }

    // ------------------------------------------------------------------
    // #411 round 8 (Fix F): a banned SUBTREE ROOT that is an INTERMEDIATE
    // ancestor of self (not self's immediate inviter) must still be
    // classified ENFORCED, even when cleanup has already removed the root
    // AND every intermediate ancestor between the root and self — not just
    // self — from the live members list. `is_self_enforced_banned` must
    // reconstruct the FULL cached `invite_chain`, not just
    // `self_authorized_member`: otherwise the downstream walk
    // (the contract's `reach_in`, which follows `invited_by` pointers within
    // the augmented member list) cannot bridge the missing intermediate
    // hop(s), misclassifying the ban INERT and flapping a rejoin the
    // contract immediately re-bans.
    // ------------------------------------------------------------------

    #[test]
    fn ancestor_ban_of_intermediate_root_with_removed_chain_is_enforced() {
        use river_core::room_state::ban::{AuthorizedUserBan, UserBan};

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);

        // R: owner's direct invitee — the banned subtree ROOT.
        let r_sk = SigningKey::generate(&mut rng);
        let r_vk = r_sk.verifying_key();
        let r_id = MemberId::from(&r_vk);
        let r_member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: r_vk,
        };
        let r_authorized = AuthorizedMember::new(r_member, &owner_sk);

        // I: an INTERMEDIATE ancestor, invited by R.
        let i_sk = SigningKey::generate(&mut rng);
        let i_vk = i_sk.verifying_key();
        let i_id = MemberId::from(&i_vk);
        let i_member = Member {
            owner_member_id: owner_id,
            invited_by: r_id,
            member_vk: i_vk,
        };
        let i_authorized = AuthorizedMember::new(i_member, &r_sk);

        // S (self): invited by I.
        let s_sk = SigningKey::generate(&mut rng);
        let s_vk = s_sk.verifying_key();
        let s_id = MemberId::from(&s_vk);
        let s_member = Member {
            owner_member_id: owner_id,
            invited_by: i_id,
            member_vk: s_vk,
        };
        let s_authorized = AuthorizedMember::new(s_member, &i_sk);

        let mut config = Configuration {
            owner_member_id: owner_id,
            ..Configuration::default()
        };
        config.configuration_version = 1;
        let mut room_state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, &owner_sk),
            ..Default::default()
        };

        // Simulate cleanup having ALREADY removed R, I, and S from the live
        // members list (a prior ban+prune of the whole subtree) —
        // `room_state.members` stays empty.

        // Owner bans R (the subtree root).
        let ban = UserBan {
            owner_member_id: owner_id,
            banned_at: get_current_system_time().into(),
            banned_user: r_id,
        };
        room_state
            .bans
            .0
            .push(AuthorizedUserBan::new(ban, owner_id, &owner_sk));

        let params = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = to_cbor_vec(&params);
        let contract_key = ContractKey::from_params_and_code(
            Parameters::from(params_bytes),
            ContractCode::from(ROOM_CONTRACT_WASM),
        );

        let room = RoomData {
            owner_vk,
            room_state,
            self_sk: Some(s_sk),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: Some(s_authorized),
            // Cached chain, nearest ancestor first — matches
            // `MembersV1::get_invite_chain`'s ordering (I, then R).
            invite_chain: vec![i_authorized, r_authorized],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: BTreeMap::new(),
        };

        // Sanity: the raw live-members view can't see S's ancestry at all —
        // `members` is empty.
        assert!(
            !room.enforced_banned_member_ids().contains(&s_id),
            "sanity: the raw live-members view can't see S's ancestry"
        );

        assert_eq!(room.can_send_message(), Err(SendMessageError::UserBanned));
        assert_eq!(room.can_participate(), Err(SendMessageError::UserBanned));
    }

    /// freenet/river#769: a room whose stored contract key came from an older
    /// room-contract WASM is reported as re-keyed, with that old key recorded
    /// as owing a merge; a room stored under the current key is not, and
    /// neither is a stale `previous_contract_key` left by builds before this
    /// one. That split is the whole of "no extra operations on an unchanged
    /// hash": nothing else starts a re-key merge.
    #[test]
    fn rekey_is_detected_only_when_the_stored_contract_key_moved() {
        use crate::components::app::freenet_api::room_synchronizer::{
            fresh_rekey_merge, owed_rekey_merge,
        };
        let owner_sk = SigningKey::from_bytes(&[71u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let older_key = |tag: &[u8]| {
            ContractKey::from_params_and_code(
                Parameters::from(to_cbor_vec(&ChatRoomParametersV1 { owner: owner_vk })),
                ContractCode::from(tag.to_vec()),
            )
        };
        let load = |room: RoomData| {
            let mut live = empty_rooms_for_merge();
            let mut incoming = empty_rooms_for_merge();
            incoming.map.insert(owner_vk, room);
            live.merge(incoming).unwrap();
            live
        };

        // Unchanged hash, including a stale `previous_contract_key` from an
        // earlier build (every re-keyed room on an existing install has one).
        let mut current = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        let current_key = current.contract_key;
        current.previous_contract_key = Some(older_key(b"long ago"));
        let live = load(current.clone());
        assert!(live.migrated_rooms.is_empty(), "no re-key, no migration");
        assert!(live.map[&owner_vk].rekey_merge.owed.is_empty());
        assert_eq!(owed_rekey_merge(&live.map[&owner_vk]), None, "nothing owed");

        // Re-keyed: stored under an older generation's key.
        let k1 = older_key(b"an older room-contract build");
        let mut stale = current.clone();
        stale.contract_key = k1;
        let live = load(stale);
        assert_eq!(live.migrated_rooms, vec![(owner_vk, k1)]);
        let room = &live.map[&owner_vk];
        assert_eq!(room.contract_key, current_key, "moved to the current key");
        assert_eq!(room.rekey_merge.owed, vec![k1], "marker recorded");
        assert_eq!(owed_rekey_merge(room), Some(vec![*k1.id()]));
        assert_eq!(fresh_rekey_merge(room, &k1), Some(vec![*k1.id()]));
        assert_eq!(
            fresh_rekey_merge(room, &older_key(b"some other copy's key")),
            None,
            "a stale copy reporting a different old key does not block the room"
        );

        // A second re-key while that merge is still owed adds the key synced
        // under since; both are owed.
        let mut again = room.clone();
        let k2 = older_key(b"a later build");
        again.contract_key = k2;
        let live = load(again);
        assert_eq!(live.map[&owner_vk].rekey_merge.owed, vec![k1, k2]);

        // Never owe a merge from the key the room lives under now.
        let mut rolled_back = room.clone();
        rolled_back.rekey_merge.owed.push(current_key);
        rolled_back.regenerate_contract_key();
        assert_eq!(rolled_back.rekey_merge.owed, vec![k1]);

        // The marker survives a save and load.
        let mut buf = Vec::new();
        ciborium::ser::into_writer(room, &mut buf).unwrap();
        let decoded: RoomData = ciborium::de::from_reader(buf.as_slice()).unwrap();
        assert_eq!(decoded.rekey_merge.owed, vec![k1]);

        // A placeholder (an imported room, never synced) has nothing to seed.
        let mut placeholder = room.clone();
        placeholder.room_state = ChatRoomStateV1::default();
        assert!(placeholder.is_awaiting_initial_sync());
        assert_eq!(owed_rekey_merge(&placeholder), None);
    }

    /// The legacy fan-out after a delegate re-key answers in any order. The
    /// marker a room keeps must come from the NEWEST delegate
    /// generation's copy (it knows the key the device last saved under), not
    /// from whichever copy got there first (freenet/river#769).
    #[test]
    fn the_newest_delegate_generation_decides_the_owed_merge() {
        let owner_sk = SigningKey::from_bytes(&[75u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let ancient = ContractKey::from_params_and_code(
            Parameters::from(to_cbor_vec(&ChatRoomParametersV1 { owner: owner_vk })),
            ContractCode::from(b"ancient".to_vec()),
        );
        let current = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        let mut old_copy = current.clone();
        old_copy.contract_key = ancient;

        let mut live = empty_rooms_for_merge();
        let mut ranks = MergeRanks::default();
        let mut from = |room: RoomData, rank: u32| {
            let mut other = empty_rooms_for_merge();
            other.map.insert(owner_vk, room);
            live.merge_from_source(other, rank, MergeAuthority::OlderSnapshot, &mut ranks)
                .unwrap();
        };
        from(old_copy.clone(), 1); // the oldest delegate answers first
        from(current.clone(), 9); // the newest one already had the current key
        assert!(live.map[&owner_vk].rekey_merge.owed.is_empty());

        // And an older copy arriving after a newer one does not override it.
        let mut live2 = empty_rooms_for_merge();
        let mut ranks2 = MergeRanks::default();
        for (room, rank) in [(current, 9), (old_copy, 1)] {
            let mut other = empty_rooms_for_merge();
            other.map.insert(owner_vk, room);
            live2
                .merge_from_source(other, rank, MergeAuthority::OlderSnapshot, &mut ranks2)
                .unwrap();
        }
        assert!(live2.map[&owner_vk].rekey_merge.owed.is_empty());
    }

    /// An identity adopted from a newer delegate generation brings that copy's
    /// re-key merge marker, replacing the local one, as the non-adopt branch
    /// does: the newer copy knows which key the device last saved the room
    /// under, and an older copy's owed keys are stale (#771 review).
    #[test]
    fn identity_adopt_takes_the_adopted_copys_rekey_merge() {
        let owner_sk = SigningKey::from_bytes(&[72u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let key = |tag: &[u8]| {
            ContractKey::from_params_and_code(
                Parameters::from(to_cbor_vec(&ChatRoomParametersV1 { owner: owner_vk })),
                ContractCode::from(tag.to_vec()),
            )
        };
        let (stale, owed) = (key(b"stale"), key(b"owed"));
        let mut local =
            make_rejoin_test_room(&owner_sk, &SigningKey::from_bytes(&[73u8; 32]), true);
        local.rekey_merge.owed = vec![stale];
        let mut incoming =
            make_rejoin_test_room(&owner_sk, &SigningKey::from_bytes(&[74u8; 32]), true);
        incoming.rekey_merge.owed = vec![owed];

        let mut live = empty_rooms_for_merge();
        live.map.insert(owner_vk, local);
        let mut ranks = MergeRanks::default();
        ranks.identity.insert(owner_vk.to_bytes(), 1);
        let mut other = empty_rooms_for_merge();
        other.map.insert(owner_vk, incoming);
        live.merge_from_source(other, 5, MergeAuthority::OlderSnapshot, &mut ranks)
            .unwrap();
        assert_eq!(
            live.map[&owner_vk].self_verifying_key(),
            Some(SigningKey::from_bytes(&[74u8; 32]).verifying_key()),
            "fixture: the newer identity was adopted"
        );
        assert_eq!(live.map[&owner_vk].rekey_merge.owed, vec![owed]);
    }

    /// A newly owed key restarts the give-up clock rather than inheriting the
    /// elapsed time of a key owed days earlier; a key already owed does not.
    #[test]
    fn a_newly_owed_key_restarts_the_give_up_clock() {
        let owner_vk = SigningKey::from_bytes(&[77u8; 32]).verifying_key();
        let key = |tag: &[u8]| {
            ContractKey::from_params_and_code(
                Parameters::from(to_cbor_vec(&ChatRoomParametersV1 { owner: owner_vk })),
                ContractCode::from(tag.to_vec()),
            )
        };
        let (k1, k2) = (key(b"k1"), key(b"k2"));
        let mut marker = RekeyMerge::default();
        marker.owe(k1, 1_000);
        assert_eq!(marker.first_owed_at, Some(1_000));
        marker.owe(k2, 5_000);
        assert_eq!(
            marker.first_owed_at,
            Some(5_000),
            "the new key starts its own clock"
        );
        marker.owe(k2, 9_000);
        assert_eq!(
            marker.first_owed_at,
            Some(5_000),
            "an already-owed key does not"
        );
    }

    /// freenet/river#771 review, must-fix A: a device that re-keyed on a build
    /// without the re-key merge saved the room under the new key with nothing
    /// owed, so the move is never re-detected. Its `previous_contract_key` (the
    /// immediate predecessor, or an older registry generation if it skipped
    /// releases) alone makes it owe one background merge from that key,
    /// exactly once. A room that never lived under an older registry key owes
    /// nothing.
    #[test]
    fn a_room_rekeyed_without_the_merge_owes_one_from_its_previous_key() {
        use crate::components::app::freenet_api::room_synchronizer::owed_rekey_merge;
        let owner_sk = SigningKey::from_bytes(&[76u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let legacy = crate::util::owner_vk_to_legacy_contract_keys(&owner_vk);
        let predecessor = legacy[0];
        let load = |room: RoomData| {
            let mut live = empty_rooms_for_merge();
            let mut incoming = empty_rooms_for_merge();
            incoming.map.insert(owner_vk, room);
            live.merge(incoming).unwrap();
            live
        };

        // What the build published without #771 saved: the current key, the
        // predecessor as `previous_contract_key`, no marker.
        let mut seeded = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        seeded.previous_contract_key = Some(predecessor);
        let live = load(seeded.clone());
        assert!(
            live.migrated_rooms.is_empty(),
            "not a fresh re-key: nothing blocks the room's seed"
        );
        let room = live.map[&owner_vk].clone();
        assert_eq!(room.rekey_merge.owed, vec![predecessor]);
        assert_eq!(room.rekey_merge.previous_queued, Some(predecessor));
        assert!(
            room.rekey_merge.first_owed_at.is_some(),
            "the give-up clock starts"
        );
        assert_eq!(owed_rekey_merge(&room), Some(vec![*predecessor.id()]));

        // It survives a save, and the merge is queued only once: once it has
        // finished, later loads owe nothing.
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&room, &mut buf).unwrap();
        let mut decoded: RoomData = ciborium::de::from_reader(buf.as_slice()).unwrap();
        assert_eq!(decoded.rekey_merge, room.rekey_merge);
        assert_eq!(
            load(decoded.clone()).map[&owner_vk].rekey_merge.owed,
            vec![predecessor]
        );
        decoded.rekey_merge.owed.clear();
        assert!(load(decoded).map[&owner_vk].rekey_merge.owed.is_empty());

        // A fresh re-key off the predecessor owes it once, not twice.
        let mut fresh = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        fresh.contract_key = predecessor;
        let live = load(fresh);
        assert_eq!(live.migrated_rooms, vec![(owner_vk, predecessor)]);
        assert_eq!(live.map[&owner_vk].rekey_merge.owed, vec![predecessor]);

        // A device that skipped releases re-keyed off an older generation on
        // that build: it owes a merge from that one.
        let mut older = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        older.previous_contract_key = Some(legacy[3]);
        let room = load(older).map[&owner_vk].clone();
        assert_eq!(room.rekey_merge.owed, vec![legacy[3]]);
        assert_eq!(room.rekey_merge.previous_queued, Some(legacy[3]));

        // Never under an older key (created after the re-key), or a previous
        // key that is not a registry generation (a development build): nothing.
        let created_since = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        assert!(load(created_since).map[&owner_vk]
            .rekey_merge
            .owed
            .is_empty());
        let mut unregistered = make_rejoin_test_room(&owner_sk, &owner_sk, false);
        unregistered.previous_contract_key = Some(ContractKey::from_params_and_code(
            Parameters::from(to_cbor_vec(&ChatRoomParametersV1 { owner: owner_vk })),
            ContractCode::from(b"a development build".to_vec()),
        ));
        assert!(load(unregistered).map[&owner_vk]
            .rekey_merge
            .owed
            .is_empty());
    }

    /// freenet/river#768 review B3: a `rooms_meta` without legacy identity
    /// sources serializes byte-identically to the pre-B3 form (so nothing is
    /// rewritten for it), and the pre-B3 form decodes with none.
    #[test]
    fn rooms_meta_identity_sources_are_backward_compatible() {
        #[derive(Serialize)]
        struct OldMeta {
            current_room_key: Option<VerifyingKey>,
            notification_modes: HashMap<VerifyingKey, NotificationMode>,
            room_order: Vec<VerifyingKey>,
        }
        let vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let old = OldMeta {
            current_room_key: Some(vk),
            notification_modes: HashMap::new(),
            room_order: vec![vk],
        };
        let new = RoomsMeta {
            current_room_key: Some(vk),
            notification_modes: HashMap::new(),
            room_order: vec![vk],
            identity_sources: Vec::new(),
        };
        let (mut a, mut b) = (Vec::new(), Vec::new());
        ciborium::ser::into_writer(&old, &mut a).unwrap();
        ciborium::ser::into_writer(&new, &mut b).unwrap();
        assert_eq!(a, b);
        let decoded: RoomsMeta = ciborium::from_reader(a.as_slice()).unwrap();
        assert!(decoded.identity_sources.is_empty());
    }

    #[test]
    fn identity_sources_persist_only_legacy_ranks_and_restore_only_load_ranks() {
        let legacy = [([10u8; 32], [0u8; 32]), ([11u8; 32], [0u8; 32])];
        let current = 2;
        let (a, b, c) = (
            SigningKey::from_bytes(&[1u8; 32]).verifying_key(),
            SigningKey::from_bytes(&[2u8; 32]).verifying_key(),
            SigningKey::from_bytes(&[4u8; 32]).verifying_key(),
        );
        let mut rooms = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: HashMap::new(),
            room_order: Vec::new(),
            migrated_rooms: Vec::new(),
        };
        for vk in [a, b, c] {
            rooms.map.insert(vk, test_minimal_room_data(vk));
        }
        let mut ranks = HashMap::new();
        ranks.insert(a.to_bytes(), 0); // from legacy gen 0
        ranks.insert(b.to_bytes(), current); // from the current delegate
        ranks.insert(c.to_bytes(), SOURCE_RANK_AUTHORITATIVE); // an explicit choice
        let sources = persisted_identity_sources(&rooms, &ranks, &legacy, current);
        assert_eq!(sources, vec![(a, [10u8; 32])]);

        // Reload: everything loaded at the current rank, except c (explicit).
        let mut reloaded = HashMap::new();
        reloaded.insert(a.to_bytes(), current);
        reloaded.insert(b.to_bytes(), current);
        reloaded.insert(c.to_bytes(), SOURCE_RANK_AUTHORITATIVE);
        restore_identity_ranks(&mut reloaded, &sources, &legacy, current);
        assert_eq!(reloaded[&a.to_bytes()], 0, "a's legacy source comes back");
        assert_eq!(reloaded[&b.to_bytes()], current);
        assert_eq!(reloaded[&c.to_bytes()], SOURCE_RANK_AUTHORITATIVE);

        // A source no longer in the registry is ignored.
        let mut r2 = HashMap::new();
        r2.insert(a.to_bytes(), current);
        restore_identity_ranks(&mut r2, &[(a, [99u8; 32])], &legacy, current);
        assert_eq!(r2[&a.to_bytes()], current);
    }
}

/// The native app reads the rooms this file's types write, through its own
/// read-side copies in `river_core::stored_rooms`. These tests encode REAL
/// `RoomSlot` / `RoomData` / `RoomsMeta` values with the writer's serde and
/// decode them with the reader's, so renaming, removing or changing the type of
/// a field the reader needs fails here rather than making every room vanish
/// from the native app.
#[cfg(test)]
mod stored_rooms_drift {
    use super::*;
    use river_core::room_state::member::Member;
    use river_core::stored_rooms::{
        decode_room_slot, decode_rooms_meta, parse_room_storage_key, StoredRoomSlot,
    };

    fn cbor<T: Serialize>(value: &T) -> Vec<u8> {
        let mut buf = Vec::new();
        ciborium::ser::into_writer(value, &mut buf).unwrap();
        buf
    }

    /// A room with every field the reader reads set to a non-default value.
    fn full_room() -> RoomData {
        let owner_sk = SigningKey::from_bytes(&[11u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let mut room = test_minimal_room_data(owner_vk);
        room.room_state = test_generation_copy(&owner_sk, 2, 10, &["hello", "world"], 0);
        room.self_sk = Some(SigningKey::from_bytes(&[12u8; 32]));
        room.self_vk = Some(SigningKey::from_bytes(&[12u8; 32]).verifying_key());
        room.last_read_message_id = room
            .room_state
            .recent_messages
            .messages
            .first()
            .map(|m| m.id());
        room.self_nickname = Some("Ada".into());
        room.invitation_secrets = BTreeMap::from([(0, [5u8; 32]), (3, [6u8; 32])]);
        // Fields the reader skips are set too, so an unknown field is
        // exercised.
        room.previous_contract_key = Some(room.contract_key);
        // What a pruned member rejoins with (`build_rejoin_delta`).
        let owner_id = MemberId::from(&owner_vk);
        let me = SigningKey::from_bytes(&[12u8; 32]);
        let admitted = AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: me.verifying_key(),
            },
            &owner_sk,
        );
        room.self_authorized_member = Some(admitted.clone());
        room.invite_chain = vec![admitted];
        room.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: MemberId::from(&me.verifying_key()),
                version: 3,
                preferred_nickname: SealedBytes::public(b"Ada".to_vec()),
                deputies: Vec::new(),
                kem_public_key: None,
            },
            &me,
        ));
        room
    }

    #[test]
    fn a_present_slot_decodes_with_every_field_the_reader_needs() {
        let room = full_room();
        let bytes = cbor(&RoomSlot::Present(Box::new(room.clone())));
        let StoredRoomSlot::Present(read) = decode_room_slot(&bytes).expect("decodes") else {
            panic!("expected Present");
        };
        assert_eq!(read.owner_vk, room.owner_vk);
        assert_eq!(read.room_state, room.room_state);
        assert_eq!(
            read.self_sk.as_ref().map(|k| k.to_bytes()),
            room.self_sk.as_ref().map(|k| k.to_bytes())
        );
        assert_eq!(read.self_vk, room.self_vk);
        assert_eq!(read.self_verifying_key(), room.self_verifying_key());
        assert_eq!(read.contract_key, room.contract_key);
        assert_eq!(read.last_read_message_id, room.last_read_message_id);
        assert!(read.last_read_message_id.is_some());
        assert_eq!(read.self_nickname, room.self_nickname);
        assert_eq!(read.invitation_secrets, room.invitation_secrets);
        assert!(read.self_authorized_member.is_some());
        assert_eq!(read.self_authorized_member, room.self_authorized_member);
        assert_eq!(read.invite_chain, room.invite_chain);
        assert!(read.self_member_info.is_some());
        assert_eq!(read.self_member_info, room.self_member_info);
    }

    /// A slot the web UI wrote with only the required fields (as a room joined
    /// long ago looks) still decodes.
    #[test]
    fn a_minimal_slot_decodes() {
        let mut room = test_minimal_room_data(SigningKey::from_bytes(&[13u8; 32]).verifying_key());
        room.self_sk = None;
        let bytes = cbor(&RoomSlot::Present(Box::new(room.clone())));
        let StoredRoomSlot::Present(read) = decode_room_slot(&bytes).expect("decodes") else {
            panic!("expected Present");
        };
        assert!(read.self_sk.is_none());
        assert_eq!(read.contract_key, room.contract_key);
    }

    #[test]
    fn a_tombstone_decodes() {
        let bytes = cbor(&RoomSlot::Tombstone);
        assert!(matches!(
            decode_room_slot(&bytes),
            Ok(StoredRoomSlot::Tombstone)
        ));
    }

    #[test]
    fn rooms_meta_decodes() {
        let a = SigningKey::from_bytes(&[21u8; 32]).verifying_key();
        let b = SigningKey::from_bytes(&[22u8; 32]).verifying_key();
        let meta = RoomsMeta {
            current_room_key: Some(b),
            notification_modes: HashMap::from([(a, NotificationMode::Muted)]),
            room_order: vec![b, a],
            identity_sources: vec![(a, [9u8; 32])],
        };
        let read = decode_rooms_meta(&cbor(&meta)).expect("decodes");
        assert_eq!(read.current_room_key, Some(b));
        assert_eq!(read.room_order, vec![b, a]);
    }

    /// The native app reads and edits `notification_modes` in the stored meta
    /// (`apps/river-app/src/rooms/modes.rs`, which carries its own copy of
    /// [`NotificationMode`] and pins the same bytes). Both sides pin the field's
    /// name, the room key as the map key, and each mode as a text string of its
    /// variant name, so renaming either here fails this test instead of silently
    /// sharing nothing.
    #[test]
    fn notification_modes_are_stored_as_the_native_app_reads_them() {
        use ciborium::Value;
        let a = SigningKey::from_bytes(&[21u8; 32]).verifying_key();
        let meta = RoomsMeta {
            notification_modes: HashMap::from([(a, NotificationMode::MentionsAndReplies)]),
            ..RoomsMeta::default()
        };
        let value: Value = ciborium::de::from_reader(cbor(&meta).as_slice()).unwrap();
        let Value::Map(entries) = value else {
            panic!("a map");
        };
        let (_, modes) = entries
            .iter()
            .find(|(k, _)| k.as_text() == Some("notification_modes"))
            .expect("the field keeps its name");
        let Value::Map(modes) = modes else {
            panic!("the field is a map");
        };
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].0.deserialized::<VerifyingKey>().unwrap(), a);
        assert_eq!(modes[0].1.as_text(), Some("MentionsAndReplies"));
        for (mode, text) in [
            (NotificationMode::All, "All"),
            (NotificationMode::MentionsAndReplies, "MentionsAndReplies"),
            (NotificationMode::Muted, "Muted"),
        ] {
            assert_eq!(Value::serialized(&mode).unwrap().as_text(), Some(text));
        }
    }

    /// What the native app's leave writes (`apps/river-app/src/rooms/leave.rs`): a tombstone
    /// that is the CBOR text `"Tombstone"`, and a `rooms_meta` it edits in place by these field
    /// names, leaving `identity_sources` out when empty. Changing any of them here fails this
    /// test instead of leaving the two clients disagreeing about a left room.
    #[test]
    fn leave_is_stored_as_the_native_app_writes_it() {
        use ciborium::Value;
        assert_eq!(
            cbor(&RoomSlot::Tombstone),
            [&[0x69][..], b"Tombstone"].concat()
        );
        let a = SigningKey::from_bytes(&[41u8; 32]).verifying_key();
        let meta = RoomsMeta {
            current_room_key: Some(a),
            room_order: vec![a],
            identity_sources: vec![(a, [3u8; 32])],
            ..RoomsMeta::default()
        };
        let Value::Map(entries) = ciborium::de::from_reader(cbor(&meta).as_slice()).unwrap() else {
            panic!("a map");
        };
        let field = |name: &str| entries.iter().find(|(k, _)| k.as_text() == Some(name));
        assert_eq!(
            field("current_room_key").unwrap().1,
            Value::serialized(&a).unwrap()
        );
        assert_eq!(
            field("room_order").unwrap().1,
            Value::serialized(&vec![a]).unwrap()
        );
        // Each identity source is a `(room, delegate key)` pair.
        let Value::Array(sources) = &field("identity_sources").unwrap().1 else {
            panic!("a list");
        };
        let Value::Array(pair) = &sources[0] else {
            panic!("a pair");
        };
        assert_eq!(pair[0], Value::serialized(&a).unwrap());
        // Empty: the field is left out.
        let bare = RoomsMeta::default();
        let Value::Map(entries) = ciborium::de::from_reader(cbor(&bare).as_slice()).unwrap() else {
            panic!("a map");
        };
        assert!(entries
            .iter()
            .all(|(k, _)| k.as_text() != Some("identity_sources")));
    }

    /// The reader's storage keys are the writer's.
    #[test]
    fn storage_keys_match_the_writer() {
        use crate::components::app::chat_delegate::{
            room_storage_key, ROOMS_META_KEY, ROOM_KEY_PREFIX,
        };
        let vk = SigningKey::from_bytes(&[31u8; 32]).verifying_key();
        assert_eq!(
            river_core::stored_rooms::room_storage_key(&vk),
            room_storage_key(&vk)
        );
        assert_eq!(parse_room_storage_key(&room_storage_key(&vk)), Some(vk));
        assert_eq!(river_core::stored_rooms::ROOMS_META_KEY, ROOMS_META_KEY);
        assert_eq!(river_core::stored_rooms::ROOM_KEY_PREFIX, ROOM_KEY_PREFIX);
    }

    /// A blob an OLD web UI wrote, before the `#[serde(default)]` fields existed: only the
    /// required fields. Both readers must decode it, and agree.
    #[test]
    fn a_blob_without_the_defaulted_fields_decodes_in_both_readers() {
        #[derive(Serialize)]
        struct OldRoomData {
            owner_vk: VerifyingKey,
            room_state: ChatRoomStateV1,
            self_sk: SigningKey,
            contract_key: ContractKey,
        }
        #[derive(Serialize)]
        enum OldRoomSlot {
            Present(Box<OldRoomData>),
        }
        let owner_sk = SigningKey::from_bytes(&[41u8; 32]);
        let base = test_minimal_room_data(owner_sk.verifying_key());
        let old = OldRoomSlot::Present(Box::new(OldRoomData {
            owner_vk: base.owner_vk,
            room_state: test_generation_copy(&owner_sk, 1, 10, &["old"], 0),
            self_sk: SigningKey::from_bytes(&[42u8; 32]),
            contract_key: base.contract_key,
        }));
        let bytes = cbor(&old);
        let RoomSlot::Present(written) = ciborium::de::from_reader::<RoomSlot, _>(&bytes[..])
            .expect("the web UI reads its old blob")
        else {
            panic!("expected Present");
        };
        let StoredRoomSlot::Present(read) = decode_room_slot(&bytes).expect("decodes") else {
            panic!("expected Present");
        };
        assert_eq!(read.room_state, written.room_state);
        assert_eq!(read.contract_key, written.contract_key);
        assert_eq!(read.self_verifying_key(), written.self_verifying_key());
        assert_eq!(read.self_vk, None);
        assert_eq!(read.last_read_message_id, None);
        assert_eq!(read.self_nickname, None);
        assert!(read.invitation_secrets.is_empty());
    }

    /// A blob from a future web UI that no longer stores the private key: the identity comes
    /// from `self_vk`, in both readers.
    #[test]
    fn a_blob_with_only_the_public_identity_decodes_in_both_readers() {
        let mut room = full_room();
        room.self_sk = None;
        let me = SigningKey::from_bytes(&[43u8; 32]).verifying_key();
        room.self_vk = Some(me);
        let bytes = cbor(&RoomSlot::Present(Box::new(room.clone())));
        let StoredRoomSlot::Present(read) = decode_room_slot(&bytes).expect("decodes") else {
            panic!("expected Present");
        };
        assert!(read.self_sk.is_none());
        assert_eq!(read.self_verifying_key(), Some(me));
        assert_eq!(read.self_verifying_key(), room.self_verifying_key());
    }

    // The native app's writes ------------------------------------------------------------------
    //
    // The native app adds rooms to the store with `river_core::stored_rooms::NewRoom` and
    // points `rooms_meta` at them with `meta_with_current_room`. A slot this web UI could not
    // decode would make the room vanish, and a meta edit that dropped a field would lose
    // another tab's settings, so these encode with the native writer and decode with this one.

    use river_core::stored_rooms::{
        encode_new_room, meta_with_current_room, reconcile_new_room, NewRoom, NewRoomWrite,
    };

    /// `room` as the native writer stores it: every field `NewRoom` names. `room` must hold
    /// the defaults in the fields it leaves out.
    fn as_new_room(room: &RoomData) -> NewRoom {
        NewRoom {
            owner_vk: room.owner_vk,
            room_state: room.room_state.clone(),
            self_sk: room.self_sk.clone(),
            self_vk: room.self_vk,
            contract_key: room.contract_key,
            last_read_message_id: room.last_read_message_id.clone(),
            self_authorized_member: room.self_authorized_member.clone(),
            invite_chain: room.invite_chain.clone(),
            self_member_info: room.self_member_info.clone(),
            self_nickname: room.self_nickname.clone(),
            invitation_secrets: room.invitation_secrets.clone(),
        }
    }

    /// A slot the native writer stores decodes here into exactly the room it describes, and
    /// encodes again as the same bytes this web UI writes for that room: what the web UI
    /// saves back after loading it is what it would have written itself.
    #[test]
    fn a_room_the_native_app_adds_decodes_here_unchanged() {
        let mut room = full_room();
        room.previous_contract_key = None;
        let native = encode_new_room(&as_new_room(&room)).unwrap();
        let RoomSlot::Present(read) =
            ciborium::de::from_reader::<RoomSlot, _>(&native[..]).expect("the web UI reads it")
        else {
            panic!("expected Present");
        };
        assert!(
            *read == room,
            "the web UI reads the room the native app wrote"
        );
        let mut ours = Vec::new();
        ciborium::ser::into_writer(&RoomSlot::Present(read), &mut ours).unwrap();
        let mut expected = Vec::new();
        ciborium::ser::into_writer(&RoomSlot::Present(Box::new(room.clone())), &mut expected)
            .unwrap();
        assert_eq!(ours, expected);

        // A tab holding the same room saves over it with its usual merge, keeping it.
        let merged = crate::components::app::chat_delegate::reconcile_room_present(
            Some(&native),
            &room.owner_vk,
            &room,
            false,
        )
        .expect("the web UI's save merges it")
        .expect("and stores");
        let RoomSlot::Present(after) =
            ciborium::de::from_reader::<RoomSlot, _>(&merged[..]).unwrap()
        else {
            panic!("expected Present");
        };
        assert_eq!(after.self_verifying_key(), room.self_verifying_key());
        assert_eq!(after.room_state, room.room_state);
    }

    /// What the native writer does with each slot this web UI writes: stores over a tombstone
    /// only for a rejoin, and never replaces a present room.
    #[test]
    fn the_native_writer_only_adds_to_what_the_web_ui_stored() {
        let room = full_room();
        let new = as_new_room(&room);
        let tomb = cbor(&RoomSlot::Tombstone);
        assert!(matches!(
            reconcile_new_room(Some(&tomb), &new, true),
            NewRoomWrite::Store(_)
        ));
        assert!(matches!(
            reconcile_new_room(Some(&tomb), &new, false),
            NewRoomWrite::Refuse(_)
        ));
        // The web UI's own copy of this room, under this identity: left alone.
        let present = cbor(&RoomSlot::Present(Box::new(room.clone())));
        assert_eq!(
            reconcile_new_room(Some(&present), &new, true),
            NewRoomWrite::AlreadyStored
        );
        // Under another identity: refused.
        let mut other = room.clone();
        other.self_sk = Some(SigningKey::from_bytes(&[77u8; 32]));
        other.self_vk = None;
        let other = cbor(&RoomSlot::Present(Box::new(other)));
        assert!(matches!(
            reconcile_new_room(Some(&other), &new, true),
            NewRoomWrite::Refuse(_)
        ));
    }

    /// Setting the open room keeps every other field of this web UI's `RoomsMeta`.
    #[test]
    fn the_native_meta_edit_keeps_every_other_field() {
        let a = SigningKey::from_bytes(&[51u8; 32]).verifying_key();
        let b = SigningKey::from_bytes(&[52u8; 32]).verifying_key();
        let c = SigningKey::from_bytes(&[53u8; 32]).verifying_key();
        let meta = RoomsMeta {
            current_room_key: Some(a),
            notification_modes: HashMap::from([(a, NotificationMode::Muted)]),
            room_order: vec![b, a],
            identity_sources: vec![(a, [9u8; 32])],
        };
        let out = meta_with_current_room(Some(&cbor(&meta)), &c)
            .unwrap()
            .expect("a change");
        let read: RoomsMeta = ciborium::de::from_reader(&out[..]).expect("the web UI reads it");
        let mut expected = meta.clone();
        expected.current_room_key = Some(c);
        assert!(read == expected);
        // Into an empty store: a meta this web UI reads with only the open room set.
        let fresh: RoomsMeta =
            ciborium::de::from_reader(&meta_with_current_room(None, &c).unwrap().unwrap()[..])
                .unwrap();
        assert!(
            fresh
                == RoomsMeta {
                    current_room_key: Some(c),
                    ..Default::default()
                }
        );
    }

    /// A room as the native app's `create::new_room` makes one: the owner's own key as the
    /// identity, its public half beside it, and nothing an invitee would hold.
    #[test]
    fn a_room_the_native_app_creates_decodes_here_unchanged() {
        let owner_sk = SigningKey::from_bytes(&[71u8; 32]);
        let mut room = test_minimal_room_data(owner_sk.verifying_key());
        room.room_state = test_generation_copy(&owner_sk, 1, 10, &[], 0);
        room.self_sk = Some(owner_sk.clone());
        room.self_vk = Some(owner_sk.verifying_key());
        let native = encode_new_room(&as_new_room(&room)).unwrap();
        let RoomSlot::Present(read) =
            ciborium::de::from_reader::<RoomSlot, _>(&native[..]).expect("the web UI reads it")
        else {
            panic!("expected Present");
        };
        assert!(*read == room);
        assert!(read.self_authorized_member.is_none() && read.self_nickname.is_none());
        let mut ours = Vec::new();
        ciborium::ser::into_writer(&RoomSlot::Present(read), &mut ours).unwrap();
        let mut expected = Vec::new();
        ciborium::ser::into_writer(&RoomSlot::Present(Box::new(room)), &mut expected).unwrap();
        assert_eq!(ours, expected);
    }

    /// What the native app takes as the code in pasted text is what this web UI's join dialog
    /// takes (`invitation_text_from_scan`).
    #[test]
    fn a_pasted_invitation_is_read_as_this_web_ui_reads_it() {
        for pasted in [
            "abc",
            "  abc \n",
            "http://127.0.0.1:7509/v1/contract/web/x/?invitation=abc",
            "https://freenet.org/open#raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv/?invitation=abc",
            "https://freenet.org/open?via=browser#raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv/?invitation=a%42c#frag",
            "http://h/?a=1&invitation=a%42c#frag",
            "http://h/?invitation=",
            "http://h/?x=1",
            "http://h/#?invitation=abc",
            "?invitation=%zz",
            "http://h/?invitation=abc%",
            "http://h/?invitation=abc%4",
            "http://h/?invitation=%C3%A9t%C3%A9",
            "http://h/?invitation=%E2%82",
            "",
        ] {
            assert_eq!(
                river_core::invitation::invitation_text_from_paste(pasted),
                crate::invite_qr::invitation_text_from_scan(pasted),
                "{pasted:?}"
            );
        }
    }

    /// The native app's invite codes are this web UI's, both ways, byte for byte.
    #[test]
    fn invitations_are_the_same_bytes_both_ways() {
        use crate::components::members::Invitation;
        let owner = SigningKey::from_bytes(&[61u8; 32]);
        let invitee = SigningKey::from_bytes(&[62u8; 32]);
        let invitee_member = AuthorizedMember::new(
            Member {
                owner_member_id: owner.verifying_key().into(),
                invited_by: owner.verifying_key().into(),
                member_vk: invitee.verifying_key(),
            },
            &owner,
        );
        let ours = Invitation {
            room: owner.verifying_key(),
            invitee_signing_key: invitee.clone(),
            invitee: invitee_member.clone(),
            room_secrets: vec![(0, [1u8; 32]), (2, [3u8; 32])],
        };
        let native = river_core::invitation::Invitation {
            room: owner.verifying_key(),
            invitee_signing_key: invitee,
            invitee: invitee_member,
            room_secrets: vec![(0, [1u8; 32]), (2, [3u8; 32])],
        };
        let code = ours.to_encoded_string();
        assert_eq!(native.to_encoded_string().unwrap(), code);
        // A public room's invitation, with no secrets, too.
        let (mut ours_public, mut native_public) = (ours.clone(), native.clone());
        ours_public.room_secrets.clear();
        native_public.room_secrets.clear();
        assert_eq!(
            native_public.to_encoded_string().unwrap(),
            ours_public.to_encoded_string()
        );
        assert!(river_core::invitation::Invitation::from_encoded_string(&code).unwrap() == native);
        assert!(
            Invitation::from_encoded_string(&native.to_encoded_string().unwrap()).unwrap() == ours
        );
    }
}

#[cfg(test)]
mod undecryptable_secret_blob_tests {
    use super::tests::{empty_rooms_for_merge, make_private_owner_room};
    use super::*;

    /// A secret blob that does not decrypt is skipped: no secret is taken from it,
    /// and loading the room does not panic.
    #[test]
    fn a_secret_blob_that_does_not_decrypt_is_skipped() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let member_sk = SigningKey::generate(&mut rng);
        let mut room = make_private_owner_room(&owner_sk, &member_sk);
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        // An owner-signed blob for this member whose ciphertext does not decrypt.
        room.room_state.secrets.encrypted_secrets.push(
            river_core::room_state::secret::AuthorizedEncryptedSecretForMember::new(
                river_core::room_state::secret::EncryptedSecretForMemberV1 {
                    member_id: owner_id,
                    secret_version: 0,
                    ciphertext: vec![7u8; 48],
                    nonce: [1u8; 12],
                    sender_ephemeral_public_key: [2u8; 32],
                    provider: owner_id,
                },
                &owner_sk,
            ),
        );
        assert_eq!(
            current_secret_from_state(&room.room_state, &owner_sk, &room.owner_vk),
            None
        );
        room.secrets.clear();
        room.repopulate_secrets_from_state();
        assert!(room.secrets.is_empty());
    }

    #[test]
    fn create_new_room_with_discover_gates_listed_to_open_public_rooms() {
        let mut rng = rand::thread_rng();

        let mut rooms = empty_rooms_for_merge();
        let vk_listed = rooms.create_new_room_with_discover(
            SigningKey::generate(&mut rng),
            "Public Listed".into(),
            "Owner".into(),
            false,
            true,
            true,
        );
        let cfg_listed = &rooms
            .map
            .get(&vk_listed)
            .unwrap()
            .room_state
            .configuration
            .configuration;
        if crate::util::open_admission::OPEN_ACTIONS_ENABLED {
            assert_eq!(
                cfg_listed.public_admission.as_ref().map(|p| p.listed),
                Some(true)
            );
        } else {
            assert!(cfg_listed.public_admission.is_none());
        }

        let vk_closed = rooms.create_new_room_with_discover(
            SigningKey::generate(&mut rng),
            "Public Closed".into(),
            "Owner".into(),
            false,
            false,
            true,
        );
        assert!(rooms
            .map
            .get(&vk_closed)
            .unwrap()
            .room_state
            .configuration
            .configuration
            .public_admission
            .is_none());

        let vk_private = rooms.create_new_room_with_discover(
            SigningKey::generate(&mut rng),
            "Private".into(),
            "Owner".into(),
            true,
            true,
            true,
        );
        assert!(rooms
            .map
            .get(&vk_private)
            .unwrap()
            .room_state
            .configuration
            .configuration
            .public_admission
            .is_none());
    }
}
