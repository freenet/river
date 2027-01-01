use crate::config::Config;
use crate::output::OutputFormat;
use crate::pointer::{
    anchor_from_report, floor_key, probe_plan, river_author_vk, KeyIntent, ProbePlan,
    ResolveReport, RoomAnchor, StoredFloor, ROOM_CONTRACT_APP_ID,
};
use crate::storage::Storage;
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Local, Utc};
use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_migrate::pointer::{resolve_app_pointer, PointerFetch, PointerFloor, PointerIo};
use freenet_migrate::{NewestFirst, Outcome, ProbeDriver, ProbeStateOps, SelectionPolicy, Step};
use freenet_scaffold::ComposableState;
use freenet_stdlib::client_api::{
    ClientError, ClientRequest, ContractRequest, ContractResponse, HostResponse, WebApi,
};
use freenet_stdlib::prelude::{
    ContractCode, ContractContainer, ContractInstanceId, ContractKey, ContractWasmAPIVersion,
    Parameters, UpdateData, WrappedContract, WrappedState,
};
use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersDelta};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, PLACEHOLDER_NICKNAME};
use river_core::room_state::privacy::{PrivacyMode, RoomDisplayMetadata, SealedBytes};
use river_core::room_state::upgrade::OptionalUpgradeV1;
use river_core::room_state::ChatRoomStateV1Delta;
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_tungstenite::connect_async;
use tracing::{debug, info, warn};

// Load the room contract WASM copied by build.rs
const ROOM_CONTRACT_WASM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/room_contract.wasm"));

/// Timeout for the GET against the current room contract.
const CURRENT_GET_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-probe timeout when searching older contract generations (freenet/river#292).
/// Kept short because a backward search may probe many generations; an existing
/// contract responds quickly, only an absent one runs the timeout down.
const LEGACY_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// Timeout for a single hop while following an `OptionalUpgradeV1` pointer chain.
const UPGRADE_HOP_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum upgrade-pointer hops to follow before giving up — guards against a
/// cyclic or runaway chain.
const MAX_UPGRADE_HOPS: usize = 32;
/// Timeout for the single GET that resolves River's room-contract pointer.
///
/// Short on purpose. Every command that opens a node connection pays it once,
/// and a node that cannot reach the pointer must not turn every riverctl
/// invocation into a 30-second wait. The record is ~100 bytes and the GET does
/// not request contract code, so a reachable pointer answers well inside this.
const POINTER_GET_TIMEOUT: Duration = Duration::from_secs(10);
/// Responses to step over while waiting for the pointer's `GetResponse`.
///
/// The node multiplexes every response onto one connection, so an
/// `UpdateNotification` for an already-subscribed room can overtake the answer
/// we asked for (freenet-core#4970 is the same race on the SUBSCRIBE
/// acknowledgement). Bounded so a chatty subscription cannot starve the wait.
const MAX_UNRELATED_RESPONSES_DURING_POINTER_GET: usize = 16;
/// How long to wait for the node to answer an update we sent.
const UPDATE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait for the node to answer a PUT we sent.
const PUT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait for the room-state GET behind `accept invitation`.
const ACCEPT_INVITATION_GET_TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait for a room-state GET addressed by contract id.
const GET_STATE_TIMEOUT: Duration = Duration::from_secs(30);

/// The BLAKE3 code hash of the room-contract WASM this binary bundles.
///
/// This is the anchor riverctl used to have as its ONLY anchor, and the thing
/// the pointer record is compared against.
pub fn bundled_room_code_hash() -> [u8; 32] {
    *blake3::hash(ROOM_CONTRACT_WASM).as_bytes()
}

/// Why `issuer` may not sign a ban in `room_state`, if it may not: the
/// contract drops a ban whose issuer is deeper in the invite tree than the
/// ban evidence depth cap (`min(max_members, 4)` invites below the owner).
fn ban_depth_refusal(
    room_state: &ChatRoomStateV1,
    issuer: MemberId,
    owner_id: MemberId,
) -> Option<String> {
    let max_members = room_state.configuration.configuration.max_members;
    if river_core::room_state::ban::BansV1::issuer_within_depth_cap(
        issuer,
        &room_state.members,
        owner_id,
        max_members,
    ) {
        return None;
    }
    let cap = river_core::room_state::ban_evidence::evidence_depth_cap(max_members);
    Some(format!(
        "Bans only take effect from members at most {cap} invites below the room owner \
         in this room, and you joined further down, so a ban from you would have no \
         effect. Ask a moderator closer to the owner."
    ))
}

/// [`PointerIo`] over riverctl's existing node connection.
///
/// Deliberately not built on the crate's `ConservativeProbeIo` adapter: that
/// routes through `ProbeIo::get`, which requests the contract code, and would
/// pull the pointer contract's own ~130 KB WASM on every run to read a
/// 100-byte record.
struct NodePointerIo<'a> {
    web_api: &'a Arc<Mutex<WebApi>>,
}

impl PointerIo for NodePointerIo<'_> {
    /// Never returned: every transport condition is reported as
    /// [`PointerFetch::Unreachable`] instead, so a resolution is never aborted
    /// by one bad round trip. `Err` here would surface as
    /// `ResolveError::Transport`, which says the same thing with less nuance.
    type Error = std::convert::Infallible;

    async fn get_pointer(&mut self, id: ContractInstanceId) -> Result<PointerFetch, Self::Error> {
        let request = ContractRequest::Get {
            key: id,
            // The record IS the answer, and the pointer contract's own WASM is
            // ~130 KB. Asking for the code would pay that on every riverctl run.
            return_contract_code: false,
            subscribe: false,
            blocking_subscribe: false,
        };
        let mut web_api = self.web_api.lock().await;
        if let Err(e) = web_api.send(ClientRequest::ContractOp(request)).await {
            warn!("Could not send the pointer GET: {e}");
            return Ok(PointerFetch::Unreachable);
        }
        let deadline = tokio::time::Instant::now() + POINTER_GET_TIMEOUT;
        for _ in 0..MAX_UNRELATED_RESPONSES_DURING_POINTER_GET {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, web_api.recv()).await {
                Ok(Ok(HostResponse::ContractResponse(ContractResponse::GetResponse {
                    key,
                    state,
                    ..
                }))) if *key.id() == id => return Ok(PointerFetch::State(state.to_vec())),
                // Something else on the shared connection. Keep waiting.
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => {
                    debug!("Pointer GET failed: {e}");
                    break;
                }
                Err(_) => {
                    debug!("Pointer GET timed out after {POINTER_GET_TIMEOUT:?}");
                    break;
                }
            }
        }
        // NEVER `PointerFetch::Absent`. `Absent` is the only answer that can
        // unlock a baked-in build-time key, and this transport cannot produce a
        // trustworthy one: the node reports a missing contract as a
        // `ContractError::Get` whose cause is a free-text string, and on the
        // live network a `NotFound` is overwhelmingly a routing dead-end for a
        // contract that exists rather than a real absence. Reporting absence
        // from that would be a downgrade primitive. The cost is that
        // `PointerOutcome::NeverPublished` is unreachable through this adapter,
        // which costs nothing: its arm falls back to the bundled hash, and so
        // does `Unavailable`.
        Ok(PointerFetch::Unreachable)
    }
}

/// Optional fail-closed checks for non-interactive moderation callers. All
/// predicates are evaluated against the fresh state fetched by the ban path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BanSafety {
    pub require_exact_member_id: bool,
    pub require_no_descendants: bool,
    pub require_not_deputy: bool,
}

/// Which list a `member ban` landed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BanKind {
    /// A permanent `UserBan` on a present member.
    User,
    /// An entry on the room's provisional ban list, for an open-admission member.
    Provisional,
}

impl BanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BanKind::User => "user",
            BanKind::Provisional => "provisional",
        }
    }
}

/// Decide the next contract to follow from `state`'s upgrade pointer.
///
/// Returns `Some(next)` when `state` carries an `OptionalUpgradeV1` pointer to
/// a contract that is a *genuine forward upgrade* and not yet in `visited` —
/// and records it in `visited`. Returns `None` when:
///   * there is no pointer;
///   * the target is a **known** generation for this owner — the current
///     bundled key or any known legacy/backward key (see `known_keys`). A
///     pointer to a generation we already recognize is current-or-older, NOT a
///     real forward upgrade, so following it can only regress to stale state
///     (freenet/river#427); or
///   * the target is an already-visited contract (a self-pointer or a cycle).
///
/// Pure; the network GET is the caller's job. Extracted from
/// `follow_upgrade_chain` so the guards are unit-testable without a node
/// (freenet/river#292, #427).
fn next_upgrade_hop(
    state: &ChatRoomStateV1,
    visited: &mut HashSet<ContractInstanceId>,
    known_keys: &HashSet<ContractInstanceId>,
) -> Option<ContractInstanceId> {
    let authorized_upgrade = state.upgrade.0.as_ref()?;
    let next = ContractInstanceId::new(*authorized_upgrade.upgrade.new_chatroom_address.as_bytes());
    // A pointer to the current bundled key or to any known legacy/backward
    // generation is not a genuine forward upgrade — refuse to follow it
    // (freenet/river#427). Only a pointer to a generation we do NOT recognize
    // (a WASM newer than this build bundles) is a real forward hop.
    if known_keys.contains(&next) {
        return None;
    }
    // `HashSet::insert` returns false if `next` was already present — a cycle.
    visited.insert(next).then_some(next)
}

/// Fold a genuinely-forward upgrade generation's state into the authoritative
/// base state, keeping the base authoritative (freenet/river#427).
///
/// The read path used to REPLACE the base (current-generation) state with the
/// state a pointer led to (`state = next_state`). On a room whose current
/// generation carried a *backward* pointer that poisoning had planted, that
/// dropped every message the current key held. This instead CRDT-merges
/// `next_state` INTO a clone of `base`, mirroring the UI (which merges a
/// followed pointer's state into the authoritative current-key `RoomData`
/// rather than replacing it), so a followed subset can never drop content
/// already present on the base. The merge is [`merge_converging`], as for
/// the other local merges, so a followed generation the room's merge refuses
/// once (its configuration does not outrank the base's) is still folded in.
/// On a merge failure the base is returned unchanged rather than losing it.
fn fold_forward_upgrade_state(
    base: &ChatRoomStateV1,
    next_state: &ChatRoomStateV1,
    params: &ChatRoomParametersV1,
) -> ChatRoomStateV1 {
    let mut merged = base.clone();
    match merge_converging(&mut merged, params, next_state) {
        Ok(()) => {
            merged.recent_messages.rebuild_actions_state();
            merged
        }
        Err(e) => {
            warn!(
                "Failed to merge forward upgrade-pointer state ({e}); keeping the \
                 authoritative base state (freenet/river#427)"
            );
            base.clone()
        }
    }
}

/// Walk an `OptionalUpgradeV1` pointer chain forward from `id`, folding each
/// genuinely-forward generation into the authoritative base. `fetch` supplies a
/// generation's state (a network GET in production, a map lookup in tests), so
/// the walk logic is unit-testable without a node.
///
/// The walk cursor — the state whose upgrade pointer selects the NEXT hop —
/// advances to each **fetched** generation, NOT the merged accumulator. That is
/// the crux of freenet/river#427 P2-1: the accumulator keeps the base's own
/// pointer (a followed generation's onward pointer only merges when its version
/// is strictly higher, and River stamps every pointer version 1), so reading the
/// next hop from the accumulator would re-target the just-visited generation,
/// the visited-set would then stop the walk, and a room 2+ generations stale
/// would miss the newest generation. Reading the next hop from the fetched
/// generation walks base -> gen+1 -> gen+2 -> ... -> newest correctly while the
/// accumulator stays base-authoritative.
///
/// Bounded by [`MAX_UPGRADE_HOPS`] and a visited-set (cycle guard), and gated by
/// `known_keys` so a backward/self pointer is never followed. The returned `id`
/// is always the input `id` (the base generation): following is discovery-only,
/// so we never return or subscribe to a non-base generation.
async fn walk_upgrade_chain<'f>(
    mut state: ChatRoomStateV1,
    id: ContractInstanceId,
    known_keys: &HashSet<ContractInstanceId>,
    params: &ChatRoomParametersV1,
    mut fetch: impl FnMut(
        ContractInstanceId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<ChatRoomStateV1>> + 'f>,
    >,
) -> (ChatRoomStateV1, ContractInstanceId) {
    let mut visited: HashSet<ContractInstanceId> = HashSet::new();
    visited.insert(id);
    // The state whose pointer selects the NEXT hop. Starts as the base and
    // advances to each fetched generation (freenet/river#427 P2-1).
    let mut walk_cursor = state.clone();
    for _ in 0..MAX_UPGRADE_HOPS {
        // `next_upgrade_hop` carries the no-pointer / known-generation /
        // self-pointer / cycle decision (pure, unit-tested).
        let Some(next) = next_upgrade_hop(&walk_cursor, &mut visited, known_keys) else {
            break;
        };
        match fetch(next).await {
            Some(next_state) => {
                info!(
                    "Followed genuine forward upgrade pointer to newer contract \
                     generation {next}; merging (not replacing) into the base state"
                );
                // Merge the newer generation INTO the base (base stays
                // authoritative; resolved id stays `id`), then advance the walk
                // cursor to the FETCHED generation so the next hop reads ITS
                // pointer, not the base's (freenet/river#427 P2-1).
                state = fold_forward_upgrade_state(&state, &next_state, params);
                walk_cursor = next_state;
            }
            None => break, // Pointer dangles; keep the best state we have.
        }
    }
    (state, id)
}

/// Strip any `OptionalUpgradeV1` forward pointer from `state`, returning the
/// cleaned clone (freenet/river#427).
///
/// The forward pointer is only meaningful on the OLD contract — it tells
/// stragglers still on that generation where the new one lives. Carrying it
/// FORWARD onto the new contract during migration poisons the new generation
/// with a pointer to an older one; a client that later reads the new key then
/// follows that pointer backward and (pre-#427) replaced fresh state with stale
/// state. Stripping the pointer at every forward-migration PUT stops new
/// poisoning at the source. This never removes a legitimate pointer already on
/// the new contract: the room contract's `OptionalUpgradeV1` delta only applies
/// a strictly-higher version, and a PUT carrying `None` emits no upgrade delta
/// at all.
fn strip_upgrade_pointer_for_forward_put(state: &ChatRoomStateV1) -> ChatRoomStateV1 {
    let mut cleaned = state.clone();
    cleaned.upgrade = OptionalUpgradeV1(None);
    cleaned
}

/// App-supplied state semantics for `freenet_migrate`'s backward-probe decision
/// driver (freenet/river#398 phase 2b): the CLI's rules for classifying a
/// legacy-generation response. Everything else (candidate order, single-shot
/// correlation, exhaustion) is owned by the driver; the per-candidate GET plus
/// its forward upgrade-chain walk stays in the I/O adapter (`probe_legacy_bytes`).
struct RiverCliProbeOps {
    /// The owner whose stranded room we're recovering.
    owner_vk: VerifyingKey,
}

impl ProbeStateOps for RiverCliProbeOps {
    type State = ChatRoomStateV1;

    fn decode(&self, bytes: &[u8]) -> Option<ChatRoomStateV1> {
        // The same deserialization as `try_get_state`: ciborium decode, then
        // rebuild the derived actions cache. `None` marks a miss so the driver
        // advances to the next generation rather than adopting garbage.
        let mut state: ChatRoomStateV1 = ciborium::de::from_reader(bytes).ok()?;
        state.recent_messages.rebuild_actions_state();
        Some(state)
    }

    fn is_real(&self, state: &ChatRoomStateV1) -> bool {
        // "Real" == the configuration signature verifies against the owner —
        // the same predicate `try_get_state` and the UI (`is_awaiting_initial_sync`)
        // use. A default / never-initialised contract fails it.
        //
        // Note: in THIS integration `probe_legacy_bytes` calls `try_get_state`,
        // which ALREADY drops non-real states (returns `None`), so bytes ever
        // reaching this `is_real` have already verified. This check is therefore
        // defensively redundant here — kept so the driver stays the sole
        // classifier of record if `try_get_state` ever stops verifying.
        state.configuration.verify_signature(&self.owner_vk).is_ok()
    }

    fn merge_with_local(
        &self,
        recovered: ChatRoomStateV1,
        _local: &ChatRoomStateV1,
    ) -> ChatRoomStateV1 {
        // riverctl recovery does NOT merge device-local state (unlike the UI):
        // it adopts the recovered network state verbatim. Preserved exactly from
        // the pre-driver loop, which returned the fetched state as-is. `_local`
        // is always the empty default handed to the driver.
        recovered
    }

    // `prepare_forward` stays the driver default (identity): `put_room_state`
    // already strips the upgrade pointer on the forward PUT (freenet/river#427),
    // so stripping here too would be redundant and would change what is returned
    // to the caller. Do NOT add a prepare_forward override.
}

/// App-supplied state semantics for the ACTIVE-migration probe
/// (freenet/river#442) — the search that finds the freshest state to migrate
/// forward when a room is stranded on an older contract generation. The
/// decode/classify rules are identical to the read/recovery path, so they
/// delegate to an inner [`RiverCliProbeOps`] (one classifier of record for
/// both paths). The ONE difference is `merge_with_local`: the active path
/// CRDT-merges the recovered network state with the device-local cache (so the
/// migrating PUT carries the freshest of both), whereas the read path adopts
/// network state verbatim.
struct RiverCliMigrationProbeOps {
    /// Supplies decode + is_real (delegated) and the owner for the merge params.
    inner: RiverCliProbeOps,
}

impl ProbeStateOps for RiverCliMigrationProbeOps {
    type State = ChatRoomStateV1;

    fn decode(&self, bytes: &[u8]) -> Option<ChatRoomStateV1> {
        self.inner.decode(bytes)
    }

    fn is_real(&self, state: &ChatRoomStateV1) -> bool {
        self.inner.is_real(state)
    }

    fn merge_with_local(
        &self,
        recovered: ChatRoomStateV1,
        local: &ChatRoomStateV1,
    ) -> ChatRoomStateV1 {
        // The active-migration merge (unlike the read path's pass-through):
        // CRDT-merge the recovered network state with the local cache so
        // neither a fresher network state nor unsynced local edits are lost.
        // The merge is `merge_converging`, as for the other local merges, so
        // a local copy the room's merge refuses once (its configuration does
        // not outrank the recovered state's) is still merged in. On any other
        // failure the recovered network state is used alone, as before.
        let params = ChatRoomParametersV1 {
            owner: self.inner.owner_vk,
        };
        let mut merged = recovered.clone();
        match merge_converging(&mut merged, &params, local) {
            Ok(()) => merged,
            Err(e) => {
                info!("Merge with local state failed ({e}); using network state alone");
                recovered
            }
        }
    }

    // `prepare_forward` stays the driver default (identity): the caller
    // (`migrate_room_to_new_contract`) strips the upgrade pointer at PUT time
    // (freenet/river#427), so the state returned to adopt keeps its pointer —
    // exactly the pre-driver behavior. Do NOT add a prepare_forward override.
}

/// Serialize a chain-walk-resolved state into the raw bytes the decision driver
/// consumes. The single production re-encode used by `probe_legacy_bytes`;
/// the round-trip tests encode through this SAME function so they exercise the
/// real production encoding, not a parallel copy. `None` on serialize failure
/// (a miss — the driver advances), matching the old `.ok()?`.
fn encode_probe_state(state: &ChatRoomStateV1) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(state, &mut bytes).ok()?;
    Some(bytes)
}

/// Map a completed backward-probe [`Outcome`] to the recovery result. Pure and
/// I/O-free so both arms are unit-testable without a live node — the async
/// forward migration stays in `fetch_room_state_with_recovery`.
///
/// * `Ok((state, current_id, migrate_forward))` — a generation was recovered;
///   `migrate_forward` reports whether the caller should PUT it onto the current
///   contract.
/// * `Err(..)` — nothing recovered (`SeedLocal` / `NoLegacy` / an already-taken
///   outcome). riverctl NEVER seeds device-local state, so every non-`Recovered`
///   outcome is the not-found error. The error TEXT is a stable contract callers
///   and scripts may match on — keep it verbatim (pinned by
///   `recovery_outcome_seed_local_and_no_legacy_map_to_not_found_err`).
fn resolve_legacy_recovery_outcome(
    outcome: Option<Outcome<ChatRoomStateV1>>,
    current_id: ContractInstanceId,
    legacy_count: usize,
) -> Result<(ChatRoomStateV1, ContractInstanceId, bool)> {
    match outcome {
        Some(Outcome::Recovered { merged, source, .. }) => {
            // `source` is a legacy id, never the current key (the legacy
            // registry excludes the current WASM — pinned by
            // `current_wasm_is_not_in_legacy_registry`), so this guard is
            // unreachable-true today. Kept as defence: if a future change ever
            // probed the current key, it prevents a pointless self-PUT.
            Ok((merged, current_id, source != current_id))
        }
        _ => Err(anyhow!(
            "Room not found on the current contract or any of the {legacy_count} known \
             previous contract generations. The room may never have existed, or its \
             state may have been garbage-collected from the network."
        )),
    }
}

/// The active-migration probe candidates, newest-first: the stored
/// `previous_contract_key` (the immediately-previous generation) FIRST, then
/// every known legacy generation newest-first
/// (`legacy_contract_keys_for_owner` reverses the oldest-first registry). This
/// preserves the pre-driver fast-path-then-deep-path order; under
/// `NewestFirstWins` the stored key short-circuits the deep scan on a hit.
/// Pure (no I/O) so the ordering is unit-testable.
///
/// The stored key is de-duplicated against the registry: it is listed once, at
/// the front. Protection against a transient miss does NOT come from probing a
/// key twice. A miss is not only an absent state: it also covers a send failure
/// or an 8s `LEGACY_PROBE_TIMEOUT`, and a node may answer a repeated GET for a
/// key it just found missing from a cache (freenet-core#6807), so a second GET
/// inside one run proves nothing. Instead `previous_contract_key` is forgotten
/// only when its own state was read and merged forward (see
/// `PreviousKeyDisposition`), and a later run retries it. If the probe walks
/// past a miss and recovers an OLDER generation, that state is still migrated
/// (the CRDT merge is additive) but the stored key is kept.
///
/// Intentional consequence of probing the stored key FIRST: if it carries state
/// it is adopted under `NewestFirstWins` even over a NEWER registry generation
/// that also has state. In the normal case this is moot — the stored
/// `previous_contract_key` IS the immediately-previous (newest legacy)
/// generation — but if it were ever an older generation with state, the fast
/// path wins. That is deliberate: it preserves the pre-driver semantics, whose
/// fast path returned the stored-key GET before the deep sweep ran.
fn migration_candidate_ids(
    previous_contract_key_str: &Option<String>,
    room_owner_key: &VerifyingKey,
) -> Vec<ContractInstanceId> {
    let mut ids = Vec::new();
    // Fast path: the immediately-previous contract key recorded in storage.
    if let Some(prev_key_str) = previous_contract_key_str {
        match prev_key_str.parse::<ContractInstanceId>() {
            Ok(prev_id) => ids.push(prev_id),
            Err(e) => warn!("Stored previous_contract_key is not a valid contract id: {e}"),
        }
    }
    // Deep path: every known previous contract generation, newest-first,
    // skipping the stored key when it is already listed above.
    for legacy_key in river_core::migration::legacy_contract_keys_for_owner(room_owner_key) {
        if !ids.contains(legacy_key.id()) {
            ids.push(*legacy_key.id());
        }
    }
    ids
}

/// Map a completed active-migration probe [`Outcome`] to the state to migrate
/// forward. Pure and I/O-free so it is unit-testable without a live node.
///
/// Unlike the read path's [`resolve_legacy_recovery_outcome`] (which errors on
/// exhaustion — the CLI never seeds a read), the active path FALLS BACK to the
/// local cache when nothing is reachable on-network, exactly as the pre-driver
/// `get_migration_state` did (`Ok(local_state.clone())`):
///
/// * `Recovered { merged }` — a generation had real state; `merged` is that
///   network state CRDT-merged with the local cache (see
///   [`RiverCliMigrationProbeOps::merge_with_local`]).
/// * `SeedLocal { local }` / `NoLegacy { local }` — every candidate missed (or
///   there were none): migrate the local cache forward.
/// * `Indeterminate { local }`: at least one candidate never answered, so
///   whether there is anything to recover is still unknown. freenet-migrate
///   0.6 split this out of `SeedLocal`, and riverctl's I/O adapter cannot tell
///   a real absence from a timeout (see `probe_legacy_bytes`), so in this
///   integration every miss arrives here. Mapping it to the local cache is
///   therefore exactly the pre-0.6 behaviour, deliberately preserved: the
///   active-migration path has always fallen back to the local cache when
///   nothing was reachable, and the migrating PUT is idempotent and retried on
///   the next run.
/// * `None` — defensive (an already-taken outcome): the local cache.
fn resolve_migration_state_outcome(
    outcome: Option<Outcome<ChatRoomStateV1>>,
    local_state: &ChatRoomStateV1,
) -> ChatRoomStateV1 {
    match outcome {
        Some(Outcome::Recovered { merged, .. }) => merged,
        Some(Outcome::SeedLocal { local })
        | Some(Outcome::NoLegacy { local })
        | Some(Outcome::Indeterminate { local, .. }) => local,
        // `Outcome` is `#[non_exhaustive]`. A future arm has not been reasoned
        // about here, so it must not silently adopt network state: the local
        // cache is the conservative answer, exactly as for a taken outcome.
        Some(_) | None => local_state.clone(),
    }
}

/// Local retry-spacing clock; nothing here is signed. `None` if unreadable.
#[allow(clippy::disallowed_methods)]
fn unix_now_secs() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// What to do with the stored `previous_contract_key` once a migration attempt
/// has finished. The key is forgotten ONLY when that exact key's state was read
/// and merged into what was PUT forward; otherwise it is kept so a later run
/// retries it (bounded by `PreviousKeyMisses`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviousKeyDisposition {
    /// The key's state was read and merged forward: forget it.
    Clear,
    /// The key's state was read but not merged forward (the PUT failed): keep
    /// it for the next run; this is not a miss.
    KeepRead,
    /// The key's state was not read (miss, timeout, or only an older generation
    /// answered): keep it and count one miss.
    KeepMissed,
    /// The probe was skipped (a miss was counted moments ago): the key was
    /// never fetched this run, so nothing is learned and nothing is counted,
    /// even if the run outlives the spacing window.
    KeepSuppressed,
}

/// Whether the stored previous key was already counted as missed within the
/// last `PREVIOUS_KEY_MISS_SPACING_SECS`. While it was, a migration attempt
/// skips probing the stored key (and the whole generation probe) and migrates
/// the local or new-contract state as the path allows, keeping the key. A miss
/// inside that window would not be counted anyway, so probing would only cost
/// up to ~31 x 8 s plus a PUT on every command of a looping script. A clock
/// that went backwards (`now < last`) or an unreadable clock (`None`) never
/// suppresses. Pure and I/O-free.
fn previous_key_probe_suppressed(
    misses: &crate::storage::PreviousKeyMisses,
    now_unix: Option<u64>,
) -> bool {
    let Some(now) = now_unix else { return false };
    misses.count > 0
        && now >= misses.last_miss_unix
        && now - misses.last_miss_unix < crate::storage::PREVIOUS_KEY_MISS_SPACING_SECS
}

/// Apply a disposition to one room's stored record, but only if the stored
/// `previous_contract_key` is still the `probed_key` snapshot the migration
/// attempt used. A concurrent riverctl may have re-keyed the room between the
/// load and the settle; the disposition says nothing about the NEW previous key,
/// so it is then ignored. A miss is counted at most once per
/// `PREVIOUS_KEY_MISS_SPACING_SECS`; the key is given up on after
/// `PREVIOUS_KEY_MAX_MISSES` counted misses.
///
/// `KeepRead` (the key's state was read but the merge PUT failed) keeps the key
/// and resets the miss count, deliberately: the key is readable, so it is not a
/// garbage-collected contract, and a persistently failing PUT is retried on
/// every run like any other failing PUT.
fn apply_previous_key_disposition(
    room_info: &mut crate::storage::StoredRoomInfo,
    probed_key: &Option<String>,
    disposition: PreviousKeyDisposition,
    now_unix: u64,
) {
    if room_info.previous_contract_key != *probed_key {
        return;
    }
    match disposition {
        PreviousKeyDisposition::Clear => {
            room_info.previous_contract_key = None;
            room_info.previous_key_misses.reset();
        }
        PreviousKeyDisposition::KeepRead => room_info.previous_key_misses.reset(),
        PreviousKeyDisposition::KeepSuppressed => {}
        PreviousKeyDisposition::KeepMissed => {
            if room_info.previous_key_misses.record_miss(now_unix) {
                info!(
                    "Giving up on previous room contract {} after {} unreadable migration \
                     attempts; it was probably garbage-collected",
                    room_info.previous_contract_key.as_deref().unwrap_or("?"),
                    room_info.previous_key_misses.count
                );
                room_info.previous_contract_key = None;
                room_info.previous_key_misses.reset();
            }
        }
    }
}

/// Disposition after the active probe. `Clear` only for a `Recovered` outcome
/// whose `source` is the stored key; an older generation, `SeedLocal`,
/// `NoLegacy`, `Indeterminate` and anything else keep it. Pure and I/O-free.
fn probe_previous_key_disposition<S>(
    outcome: &Option<Outcome<S>>,
    stored_key: &Option<String>,
) -> PreviousKeyDisposition {
    let stored_id = stored_key
        .as_deref()
        .and_then(|k| k.parse::<ContractInstanceId>().ok());
    match (outcome, stored_id) {
        (Some(Outcome::Recovered { source, .. }), Some(stored)) if *source == stored => {
            PreviousKeyDisposition::Clear
        }
        _ => PreviousKeyDisposition::KeepMissed,
    }
}

/// The disposition to settle when the migrating PUT FAILED after a probe. A
/// probe that read the stored key's state (`Clear`) becomes `KeepRead`: the key
/// is readable, so it is kept and its miss budget reset, and the next run
/// retries the merge. Every other disposition is unchanged (the key was not
/// read, so a real miss still counts and a suppressed run still does not).
fn disposition_after_failed_put(d: PreviousKeyDisposition) -> PreviousKeyDisposition {
    match d {
        PreviousKeyDisposition::Clear => PreviousKeyDisposition::KeepRead,
        other => other,
    }
}

/// Disposition when the NEW contract already exists and the old contract is
/// fetched and PUT into it directly. Pure and I/O-free.
fn existing_contract_previous_key_disposition(
    fetched_old_state: bool,
    put_ok: bool,
) -> PreviousKeyDisposition {
    match (fetched_old_state, put_ok) {
        (true, true) => PreviousKeyDisposition::Clear,
        (true, false) => PreviousKeyDisposition::KeepRead,
        (false, _) => PreviousKeyDisposition::KeepMissed,
    }
}

/// Build the backward-probe decision driver riverctl uses, in ONE place.
///
/// Both production paths (the read-path recovery search and the active
/// migration search) and every test go through this. That is deliberate: the
/// configuration below is not incidental, and a test that rebuilt a driver by
/// hand would stop describing what riverctl actually does the moment the
/// configuration changed, which is exactly what happened when freenet-migrate
/// 0.6 changed the `NewestFirstWins` default for an unanswered candidate.
///
/// * `NewestFirstWins`: stop at the first generation with real state, so an
///   older generation can never shadow a newer one.
/// * `continue_past_unknown`: keep walking past a candidate that did not
///   answer. See the long note at the call: riverctl cannot tell absence from
///   silence, and almost every candidate is genuinely absent, so stopping at the
///   first unknown would end the search at the first generation probed.
/// * `with_max_hops` sized to the candidate list, because the pre-driver loop was
///   unbounded, and the crate's default cap (64) would silently strand the
///   oldest generations if the registry outgrew it.
fn new_probe_driver<O: ProbeStateOps>(
    ops: O,
    local: O::State,
    candidates_newest_first: Vec<ContractInstanceId>,
) -> ProbeDriver<O> {
    let count = candidates_newest_first.len();
    ProbeDriver::new(
        ops,
        local,
        // Candidates are newest-first BY CONSTRUCTION at every call site, so
        // `assume_ordered` is sound.
        NewestFirst::assume_ordered(candidates_newest_first),
        SelectionPolicy::NewestFirstWins,
    )
    // Keep walking past an unanswered candidate. 0.6 made `NewestFirstWins`
    // STOP at the first unknown, which is the right default for a driver that
    // can tell absence from silence, since walking past a newer generation that
    // merely failed to answer risks adopting an older one over it.
    //
    // riverctl cannot tell them apart. `try_get_state` collapses "the contract
    // does not exist", "the GET timed out" and "the bytes did not decode" into
    // one `None`, and the node offers no trustworthy absence signal to build on.
    // Almost every candidate here is genuinely absent (a room lives on ONE
    // generation out of the 31 in the registry), so stopping at the first
    // unknown would end the search at the first generation probed and disable
    // dormant-room recovery outright. That is not a safer probe, it is a probe
    // that never runs.
    //
    // The rollback the token warns about is separately mitigated: the active
    // path keeps `previous_contract_key` unless the probe actually read THAT
    // key's state (see `PreviousKeyDisposition`), so walking past a miss to an
    // older generation never makes the newer key forgotten, and
    // `NewestFirstWins` still stops at the first generation with real state.
    .continue_past_unknown(
        freenet_migrate::RollbackRiskAck::i_understand_continuing_past_silence_can_roll_back(),
    )
    .with_max_hops(count.max(freenet_migrate::DEFAULT_MAX_PROBE_HOPS))
}

/// Compute the contract key for a room from its owner verifying key, using the
/// room-contract WASM **this binary bundles**.
///
/// This is a build-time answer, and it is only current for as long as River has
/// not re-keyed since this binary was built. It remains correct for the offline
/// local-cache path (a command that never opens a node connection has nothing
/// better available) and as the comparison point for a resolved pointer record.
///
/// **Do not use it to address a contract on the network.** Use
/// [`ApiClient::contract_key_for`], which derives from the generation River's
/// pointer record names. See [`crate::pointer`] for why the difference matters:
/// riverctl is installed from crates.io and kept, so "the WASM I was built
/// with" and "the WASM River is running" drift apart, and a key derived from
/// the former addresses a contract nobody is using. Pinned by
/// `room_keys_for_the_network_are_derived_only_through_the_anchor`.
// bundled-wasm-ok: this function IS the bundled derivation, kept for the offline
// local-cache path and as the comparison point for a resolved pointer record.
pub fn compute_contract_key(owner_vk: &VerifyingKey) -> ContractKey {
    let params = ChatRoomParametersV1 { owner: *owner_vk };
    let params_bytes = {
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&params, &mut buf).expect("Failed to serialize parameters");
        buf
    };
    // bundled-wasm-ok: see above.
    let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
    ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code)
}

/// The room contract this binary bundles, parameterised for `owner_vk`, as a
/// PUT carries it.
///
/// Only for a path that PUTs the contract's real bytes, which riverctl has only
/// for the generation it bundles; such a path must first check
/// `KeyIntent::PublishCode`.
// bundled-wasm-ok: the helper itself; every caller needs its own marker.
fn bundled_room_contract_container(owner_vk: &VerifyingKey) -> Result<ContractContainer> {
    let params_bytes = {
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&ChatRoomParametersV1 { owner: *owner_vk }, &mut buf)
            .map_err(|e| anyhow!("Failed to serialize parameters: {}", e))?;
        buf
    };
    // bundled-wasm-ok: the caller PUTs these bytes, gated on `PublishCode`.
    let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
    Ok(ContractContainer::from(ContractWasmAPIVersion::V1(
        WrappedContract::new(Arc::new(contract_code), Parameters::from(params_bytes)),
    )))
}

/// Resolve a message's human-readable body for display.
///
/// `effective_text` only yields text for `Text`/`Reply` bodies (and any edited
/// content). Other *public* content — notably join events (`content_type = 4`,
/// `EventContentV1`) — is not encrypted but carries no "text" field, so
/// `effective_text` returns `None`. Such content is decoded to its own display
/// string ("joined the room" for a join event) instead of being mislabeled as
/// `<encrypted>`. Only genuinely private (encrypted) bodies fall back to
/// `<encrypted>`.
///
/// Before this helper, riverctl rendered join events as
/// `[nickname]: <encrypted>` because the display path conflated "no text
/// content" with "encrypted".
/// Public-only convenience wrapper (no decryption). Production display paths
/// always thread the room `secrets` via [`message_display_text_with_secrets`];
/// this 2-arg form is retained for the tests that exercise public content and
/// the genuine `<encrypted>` fallback (empty secrets).
/// What a response received while awaiting a SUBSCRIBE acknowledgement means.
///
/// Split out so the interleaving case is directly testable: the node multiplexes
/// its responses onto one connection, so an `UpdateNotification` can overtake the
/// acknowledgement. Treating the first message as the answer made that race fatal
/// (freenet-core#4970).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SubscribeAck {
    /// The node acknowledged and we are subscribed.
    Subscribed,
    /// The node answered, and refused.
    Refused,
    /// Not the acknowledgement — keep waiting, and do not discard this.
    NotYet,
}

/// Cap on responses buffered while awaiting the SUBSCRIBE acknowledgement.
///
/// Small on purpose: each queued notification only triggers a full-state
/// re-fetch, so keeping more than a handful buys nothing, while an unbounded
/// queue fed by the node would be a memory amplification vector.
pub(crate) const MAX_PENDING_DURING_HANDSHAKE: usize = 16;

pub(crate) fn classify_subscribe_response(response: &HostResponse) -> SubscribeAck {
    match response {
        HostResponse::ContractResponse(ContractResponse::SubscribeResponse {
            subscribed, ..
        }) => {
            if *subscribed {
                SubscribeAck::Subscribed
            } else {
                SubscribeAck::Refused
            }
        }
        _ => SubscribeAck::NotYet,
    }
}

/// What a response received while awaiting our own `UpdateResponse` means.
///
/// Split out so the interleaving case is directly testable, exactly as
/// [`SubscribeAck`] is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UpdateAck {
    /// The node answered the update we sent.
    Answered,
    /// Something else arrived first. Step over it and keep waiting.
    NotYet,
}

/// Whether `response` is the node's answer to the update we sent for `sent_key`.
///
/// An `UpdateResponse` for a DIFFERENT key belongs to some other request on
/// this shared connection, so it does not answer ours -- the same key test the
/// pointer GET makes at `NodePointerIo::get_pointer`.
///
/// It does NOT close the SAME-key case, and that case is reachable rather than
/// theoretical. Nothing on the wire carries a request id, so two answers for
/// one key are indistinguishable. Holding the connection lock across
/// send-and-await stops two sends OVERLAPPING, but the lock is also released
/// when a wait FAILS, and a failed wait leaves its answer outstanding: if
/// `heal_member_info`'s `send_delta` times out (its error is swallowed with
/// `warn!`), its `UpdateResponse` can arrive later and be taken as the answer
/// to the caller's own send for the SAME contract. That is pre-existing, not
/// introduced here, and closing it needs the connection drained on a failed
/// wait or a request id on the wire. Tracked as freenet/river#691.
pub(crate) fn classify_update_response(
    sent_key: &ContractKey,
    response: &HostResponse,
) -> UpdateAck {
    match response {
        HostResponse::ContractResponse(ContractResponse::UpdateResponse { key, .. })
            if key.id() == sent_key.id() =>
        {
            UpdateAck::Answered
        }
        _ => UpdateAck::NotYet,
    }
}

/// How the node answered the PUT we sent.
///
/// A named classifier rather than a closure inside `republish_room`, for the
/// same reason as [`UpdateAck`]: a classifier buried in a call site is one
/// nothing can test, and a PUT has three success shapes that are easy to get
/// wrong.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PutAck {
    /// The node stored the contract.
    Stored,
    /// The node already HELD the contract and merged our state into it,
    /// answering with an `UpdateResponse` rather than a `PutResponse`.
    ///
    /// This is the LOCAL executor's answer, and only its answer. Measured in
    /// freenet 0.2.133: `contract/executor/runtime/contract_ops.rs`
    /// (`perform_contract_put`) returns `UpdateResponse` from both exits of its
    /// already-exists branch, carrying the comment "Re-PUT into an existing
    /// contract returns an UpdateResponse", while every NETWORK exit answers
    /// `PutResponse` (`operations/put/op_ctx_task.rs`). An earlier version of
    /// this comment called it "the COMMON answer" without that split, which is
    /// wrong for a node in network mode, and cited a stale 0.1.188 path.
    ///
    /// Accepting it is still necessary: `freenet local` is the routine mode for
    /// River development (`AGENTS.md`), and republishing is by definition a PUT
    /// onto a contract that already exists. Missing it made the old code report
    /// "Unexpected response type" there.
    Merged,
    /// Some node versions answer a bare `Ok`. It carries no key, so unlike the
    /// two above it cannot be attributed to a request; it is accepted because
    /// this connection has only one PUT in flight.
    ///
    /// Note the acceptance WINDOW widened with the step-over loop. Before it,
    /// a bare `Ok` was only ever taken as the answer if it was the FIRST
    /// message off the connection; now it is taken whenever it arrives inside
    /// the deadline, after any number of stepped-over responses. Nothing
    /// observed sends a spurious `Ok`, and an unattributable success is exactly
    /// the shape #691 is about.
    Acknowledged,
    /// Something else arrived first. Step over it and keep waiting.
    NotYet,
}

/// Whether `response` answers the PUT we sent for `sent_key`.
pub(crate) fn classify_put_response(sent_key: &ContractKey, response: &HostResponse) -> PutAck {
    match response {
        HostResponse::ContractResponse(ContractResponse::PutResponse { key })
            if key.id() == sent_key.id() =>
        {
            PutAck::Stored
        }
        HostResponse::ContractResponse(ContractResponse::UpdateResponse { key, .. })
            if key.id() == sent_key.id() =>
        {
            PutAck::Merged
        }
        HostResponse::Ok => PutAck::Acknowledged,
        _ => PutAck::NotYet,
    }
}

/// The half of the shared connection [`await_response`] needs: hand me the next
/// response.
///
/// It exists as a seam so the WAIT can be driven against a scripted sequence.
/// Without it the loop is only reachable through a real `WebSocketStream`, and
/// a loop nothing can drive is a loop nothing tests: the classifiers had unit
/// tests and the call sites had a source pin, while the loop joining them, which
/// is where the v0.2.135 defect actually lived, had neither.
///
/// Implemented for the GUARD rather than for `WebApi`, because every caller
/// holds `self.web_api.lock().await` across send-and-await and passes the guard.
pub(crate) trait ResponseSource {
    fn next_response(
        &mut self,
    ) -> impl std::future::Future<Output = std::result::Result<HostResponse, ClientError>>;
}

impl ResponseSource for tokio::sync::MutexGuard<'_, WebApi> {
    fn next_response(
        &mut self,
    ) -> impl std::future::Future<Output = std::result::Result<HostResponse, ClientError>> {
        (**self).recv()
    }
}

/// A short name for a response, for diagnostics that must not dump state bytes.
fn response_kind(response: &HostResponse) -> &'static str {
    match response {
        HostResponse::ContractResponse(ContractResponse::GetResponse { .. }) => "GetResponse",
        HostResponse::ContractResponse(ContractResponse::PutResponse { .. }) => "PutResponse",
        HostResponse::ContractResponse(ContractResponse::UpdateResponse { .. }) => "UpdateResponse",
        HostResponse::ContractResponse(ContractResponse::UpdateNotification { .. }) => {
            "UpdateNotification"
        }
        HostResponse::ContractResponse(ContractResponse::SubscribeResponse { .. }) => {
            "SubscribeResponse"
        }
        HostResponse::ContractResponse(ContractResponse::NotFound { .. }) => "NotFound",
        HostResponse::DelegateResponse { .. } => "DelegateResponse",
        HostResponse::QueryResponse(_) => "QueryResponse",
        HostResponse::Ok => "Ok",
        _ => "unrecognised response",
    }
}

/// Why [`await_response`] gave up, typed so a caller can tell a deadline from a node refusal
/// without matching on message text. The `Display` text is what the untyped errors said.
#[derive(Debug)]
pub(crate) enum WaitError {
    /// The deadline passed.
    Timeout(String),
    /// The connection returned an error instead of a response.
    Recv(ClientError),
}

impl std::fmt::Display for WaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WaitError::Timeout(msg) => f.write_str(msg),
            WaitError::Recv(e) => write!(f, "Failed to receive response: {e}"),
        }
    }
}

impl std::error::Error for WaitError {}

/// Wait for the node's answer to the request we just sent, stepping over
/// responses that are not it.
///
/// The node multiplexes every response for every subscription onto ONE
/// connection, so an `UpdateNotification` for a room we are already subscribed
/// to can arrive between our request and its answer. Taking the first message
/// off the connection as the answer therefore turns an ordinary interleaving
/// into a hard failure. That is freenet-core#4970, and it is what made the
/// freenet v0.2.135 release announcement report failure. The node had restarted
/// moments earlier and a notification landed inside the send window, so
/// `announce-to-river.sh` exited 1 with "Unexpected response type".
///
/// The message ITSELF landed. It is in the room, once, and a member replied to
/// it half an hour later; the journal shows the send starting at 17:49:41Z, the
/// message timestamped 17:49:43Z, and `FAILED with rc=1` at 17:49:54Z. So this
/// is a FALSE NEGATIVE: the update was transmitted, applied and converged, and
/// the client reported it as a failure.
///
/// Which direction it fails in is the whole severity argument, so it is worth
/// being exact. This is the inverse of freenet-core#4318, where riverctl
/// printed "Message sent successfully" while the contract silently dropped the
/// delta and three announcements were lost. Everything in `announce-to-river.sh`
/// guards that direction. Nothing guards this one, and this one has its own
/// hazard: a reported failure invites a RETRY, and a retry posts a duplicate
/// release announcement to a public room. That retry was one command away
/// (freenet-core#5640).
///
/// This exists because that bug kept coming back. It was found and fixed four
/// times, at one call site each time, and each fix left the other sites doing
/// the old thing. Routing every wait through one function is what makes the
/// next site inherit the fix instead of re-earning it, and
/// `response_multiplexing_violations` pins that the sites keep using it.
///
/// `classify` reports one of THREE things, which is why it returns
/// `Option<Result<T>>` and not a bool:
///   * `Some(Ok(value))` -- this is our answer.
///   * `Some(Err(e))`    -- the node answered, and the answer is a refusal.
///     Definitive: stop rather than wait out the clock.
///   * `None`            -- not our answer. Step over it and keep waiting.
///
/// `timeout` is the only bound, deliberately, and the reason is about the COST
/// OF GIVING UP rather than about memory. Stepping over costs no memory here
/// (what is stepped over is dropped, unlike [`MAX_PENDING_DURING_HANDSHAKE`]'s
/// queue, which COLLECTS), but that alone would not justify dropping a cap:
/// [`MAX_UNRELATED_RESPONSES_DURING_POINTER_GET`] also drops and is capped
/// anyway. The difference is what happens when the cap is hit. The pointer GET
/// can afford to bail early because giving up is nearly free for it: it answers
/// `PointerFetch::Unreachable` and falls back to the bundled hash. These
/// callers have no fallback, so a cap would only add a second way to fail a
/// send that the deadline was going to bound regardless, and it would fire
/// exactly when the room is busiest.
async fn await_response<T, S: ResponseSource>(
    web_api: &mut S,
    timeout: Duration,
    awaiting: &str,
    mut classify: impl FnMut(&HostResponse) -> Option<Result<T>>,
) -> Result<T> {
    // ONE deadline for the whole wait, computed before the first read: a chatty
    // subscription must not be able to extend the budget one message at a time.
    let deadline = tokio::time::Instant::now() + timeout;
    let mut stepped_over = 0usize;
    let mut last_stepped: Option<&'static str> = None;
    // What the caller is told when the clock runs out. It names how many
    // responses arrived that were not the answer, because otherwise stepping
    // over them ERASES the diagnostic the old code gave: this reports at
    // `debug!`, riverctl's filter is `from_default_env()`, so without `RUST_LOG`
    // a failed wait would say only "timeout" where it used to name what the
    // node actually sent.
    let timed_out = |n: usize, last: Option<&'static str>| match last {
        Some(kind) => anyhow::Error::new(WaitError::Timeout(format!(
            "Timeout waiting for {awaiting} after {timeout:?}; stepped over {n} response(s) \
             that were not it, most recently a {kind}"
        ))),
        None => anyhow::Error::new(WaitError::Timeout(format!(
            "Timeout waiting for {awaiting} after {timeout:?}; the node sent nothing"
        ))),
    };
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        // Not defensive, for two reasons that both bite.
        //
        // `tokio::time::timeout` polls the inner future BEFORE checking its own
        // deadline, so `timeout(ZERO, ..)` returns an immediately-available
        // response rather than timing out: without this the loop would go on
        // consuming and classifying messages after it had given up, for as long
        // as they kept arriving with no delay.
        //
        // And `WebApi::recv` is documented as NOT cancellation-safe: dropping
        // its future mid-reassembly loses a streamed response. Every timeout
        // here drops one. At most ONE per wait, because a step-over can only
        // follow an `Ok(..)`, which means the future completed, and the first
        // `Err(Elapsed)` returns; no caller wraps a waiter in an outer
        // `select!` or `timeout` that could add another.
        //
        // An earlier version of this comment said the exposure was UNCHANGED
        // from the code this replaced. Review falsified that, twice over, and
        // the second one is the interesting half:
        //
        //   * on an unrelated response the old code cancelled NOTHING. Its
        //     `recv` completed, it read the response, and it returned
        //     "Unexpected response type" at once. Stepping over instead means
        //     a wait that ends in a timeout has cancelled one. That is exactly
        //     the traffic this change exists to handle, so it is the common
        //     case rather than a corner.
        //   * the old code always gave its single `recv` the WHOLE window. This
        //     gives the last one `deadline - now`, and the guard below excludes
        //     only exactly zero, so a `recv` can be started with a millisecond
        //     of budget and cancelled part-way through reassembling a streamed
        //     `GetResponse`. The old shape could not produce that.
        //
        // Neither is a REGRESSION, and that conclusion matters more than the
        // shape, because without it this note reads like a bug someone should
        // go and fix. The precondition for a short final budget is at least one
        // step-over, and a step-over means a non-answer arrived first, which on
        // every one of these call sites is precisely what made the old code
        // return `Err` at t=0. The two conditions cannot both be exercised:
        // there is no input on a converted path where the old code succeeds and
        // this one fails. A GET with no interleaving is identical either way,
        // since the first iteration gets the whole window.
        //
        // What changes is DIAGNOSIS, not outcome: the failure moves from "fails
        // at once, naming the response" to "fails at the deadline", and nothing
        // in the error says a reassembly was cut. The count and last-kind in
        // the timeout message above are the partial answer to that.
        //
        // A minimum-budget floor was considered and rejected: it would make the
        // common case worse to improve a rare one, refusing an already-available
        // response when the remaining budget is small, and it would only move
        // the threshold rather than remove the hazard. The loss is bounded to
        // one response and is not a desync.
        //
        // What IS avoidable is constructing one more `recv` that is guaranteed
        // to be cancelled, so avoid that:
        if remaining.is_zero() {
            return Err(timed_out(stepped_over, last_stepped));
        }
        match tokio::time::timeout(remaining, web_api.next_response()).await {
            Ok(Ok(response)) => match classify(&response) {
                Some(outcome) => return outcome,
                None => {
                    let kind = response_kind(&response);
                    stepped_over += 1;
                    last_stepped = Some(kind);
                    // Deliberately `debug!`: a notification arriving mid-wait is
                    // ORDINARY, so warning on it would be noise. The count above
                    // is what carries the signal when the wait actually fails.
                    debug!("Stepping over a {kind} while waiting for the {awaiting}");
                }
            },
            Ok(Err(e)) => return Err(anyhow::Error::new(WaitError::Recv(e))),
            Err(_) => return Err(timed_out(stepped_over, last_stepped)),
        }
    }
}

/// Wait for the node's `UpdateResponse` for `sent_key`.
///
/// The shared tail of every riverctl path that sends a `ContractRequest::Update`.
async fn await_update_response<S: ResponseSource>(
    web_api: &mut S,
    sent_key: &ContractKey,
) -> Result<()> {
    await_response(
        web_api,
        UPDATE_RESPONSE_TIMEOUT,
        "update response",
        |response| match classify_update_response(sent_key, response) {
            UpdateAck::Answered => Some(Ok(())),
            UpdateAck::NotYet => None,
        },
    )
    .await
}

/// Wait for the node's answer to the migration PUT we sent for `new_key`, then
/// record `new_key` as the room's contract key.
///
/// Split out of `migrate_room_to_new_contract` so the step that persists can be
/// driven against a scripted connection and a real [`Storage`]: the defect it
/// guards (freenet/river#689) was a wrong value written to disk, and only a
/// test that reads the disk back observes that.
///
/// Until #689 this accepted an `UpdateNotification` of ANY key as "merged" and
/// persisted the notification's key, so another subscribed room's notification
/// arriving inside the wait wrote that room's key against this one. Every
/// answer is now matched on `new_key` by [`classify_put_response`], and the key
/// stored is `new_key`, never one read off a response.
///
/// A notification for `new_key` itself is stepped over too, rather than taken
/// as a merge, because it is never the PUT's answer. It comes from a
/// subscription to `new_key`: one the connection already held, or, in network
/// mode, the listener this PUT's `subscribe: true` registers before the node
/// stores the state, so the PUT's own commit can notify it ahead of the answer.
/// The PUT is answered separately either way: freenet-core's local
/// `perform_contract_put` answers `UpdateResponse` or `PutResponse` on success
/// and an error otherwise, and the network PUT driver answers `PutResponse` or
/// an error. Taking the notification would end the wait early and leave that
/// answer on the shared connection for the next waiter to misread.
async fn await_migration_and_record<S: ResponseSource>(
    storage: &Storage,
    web_api: &mut S,
    room_owner_key: &VerifyingKey,
    new_key: &ContractKey,
) -> Result<()> {
    let ack = await_response(
        web_api,
        PUT_RESPONSE_TIMEOUT,
        "migration PUT response",
        |response| match classify_put_response(new_key, response) {
            PutAck::NotYet => None,
            answered => Some(Ok(answered)),
        },
    )
    .await?;
    match ack {
        PutAck::Stored => info!("Room migrated successfully to: {}", new_key.id()),
        PutAck::Merged => info!("Room migrated successfully (merged into the existing contract)"),
        PutAck::Acknowledged => info!("Room migrated successfully (Ok response)"),
        // Not reachable: the closure above maps `NotYet` to "keep waiting". See
        // the same arm in `republish_room`.
        PutAck::NotYet => {
            return Err(anyhow!(
                "internal error: the migration PUT waiter answered `NotYet`, so its \
                 classifier and this match disagree about what counts as an answer"
            ))
        }
    }
    storage.update_contract_key(room_owner_key, new_key)
}

/// Wait for the node's `GetResponse` for `id`.
async fn await_get_response<S: ResponseSource>(
    web_api: &mut S,
    id: ContractInstanceId,
    timeout: Duration,
) -> Result<WrappedState> {
    await_response(web_api, timeout, "GET response", move |response| {
        match response {
            HostResponse::ContractResponse(ContractResponse::GetResponse {
                key, state, ..
            }) if *key.id() == id => Some(Ok(state.clone())),
            // The node answered, and the answer is that it could not find the
            // contract. Definitive, and the reason the classifier reports three
            // outcomes rather than two: stepped over, this would surface as a
            // timeout instead of as what the node actually said.
            //
            // NOT read as proof the contract does not exist. On the live
            // network a NotFound is usually a routing dead-end for a contract
            // that does exist, which is why `NodePointerIo::get_pointer`
            // refuses to derive absence from one.
            HostResponse::ContractResponse(ContractResponse::NotFound { instance_id })
                if *instance_id == id =>
            {
                Some(Err(anyhow!(
                    "The node could not find contract {instance_id}"
                )))
            }
            _ => None,
        }
    })
    .await
}

#[cfg(test)]
pub(crate) fn message_display_text(
    room_state: &ChatRoomStateV1,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
) -> String {
    message_display_text_with_secrets(room_state, msg, &HashMap::new())
}

/// Like [`message_display_text`], but able to decrypt a **private** (encrypted)
/// message body when the caller supplies the room's `secrets` map
/// (version → 32-byte AES-256-GCM key), as collected by
/// [`crate::private_room::collect_secrets_for_room`].
///
/// riverctl previously rendered every private-room message body as
/// `<encrypted>` because the display path only decoded *public* content — the
/// CLI could send into a private room but not read it back (a river↔XMPP bridge
/// saw `"content":"<encrypted>"` for every message). This mirrors the UI's
/// `decrypt_message_content`: public bodies decode directly; a private
/// Text/Reply body is decrypted with the secret matching its `secret_version`
/// and its plaintext returned. A body whose secret is unavailable (not a
/// member, or an older rotated-past version) still falls back to `<encrypted>`.
///
/// `secrets` is empty for a public room or a room not in local storage, in
/// which case behaviour is identical to the public-only path.
pub(crate) fn message_display_text_with_secrets(
    room_state: &ChatRoomStateV1,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
    secrets: &HashMap<u32, [u8; 32]>,
) -> String {
    render_mentions_raw(room_state, &raw_message_body_text(room_state, msg, secrets))
}

/// Like [`message_display_text_with_secrets`], but escapes every substituted
/// `@mention` nickname for terminal output (freenet/river#474). ONLY for a
/// human/terminal println — never for JSON or persistence, since a mentioned
/// member's nickname is attacker-controlled and escaping it would corrupt the
/// byte-for-byte contract those paths depend on.
pub(crate) fn message_display_text_for_terminal(
    room_state: &ChatRoomStateV1,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
    secrets: &HashMap<u32, [u8; 32]>,
) -> String {
    render_mentions_for_terminal_escaped(
        room_state,
        &raw_message_body_text(room_state, msg, secrets),
    )
}

/// Decrypt/decode a message's display body, WITHOUT yet resolving `@mention`
/// tokens — shared by [`message_display_text_with_secrets`] and
/// [`message_display_text_for_terminal`] so the two differ only in whether the
/// substituted mention name gets escaped, never in body resolution.
fn raw_message_body_text(
    room_state: &ChatRoomStateV1,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
    secrets: &HashMap<u32, [u8; 32]>,
) -> String {
    room_state
        .recent_messages
        .effective_text(msg)
        .or_else(|| decrypt_private_body_text(&msg.message.content, secrets))
        .unwrap_or_else(|| {
            msg.message
                .content
                .decode_content()
                .map(|decoded| decoded.to_display_string())
                .unwrap_or_else(|| "<encrypted>".to_string())
        })
}

/// Decrypt a **private** message body to its display text, mirroring the UI's
/// `decrypt_message_content` private branch. Returns `None` for a public body
/// (the caller decodes those directly), for a body whose `secret_version` has
/// no key in `secrets`, or on any decrypt/decode failure — so the caller falls
/// back to the public decode path / `<encrypted>`.
fn decrypt_private_body_text(
    content: &river_core::room_state::message::RoomMessageBody,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<String> {
    use river_core::room_state::content::{
        ReplyContentV1, TextContentV1, CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT,
    };
    use river_core::room_state::message::RoomMessageBody;

    let RoomMessageBody::Private {
        content_type,
        ciphertext,
        nonce,
        secret_version,
        ..
    } = content
    else {
        return None;
    };
    let secret = secrets.get(secret_version)?;
    let plaintext =
        river_core::ecies::decrypt_with_symmetric_key(secret, ciphertext, nonce).ok()?;
    if *content_type == CONTENT_TYPE_TEXT {
        if let Ok(text) = TextContentV1::decode(&plaintext) {
            return Some(text.text);
        }
    }
    if *content_type == CONTENT_TYPE_REPLY {
        if let Ok(reply) = ReplyContentV1::decode(&plaintext) {
            return Some(reply.text);
        }
    }
    // Decrypted but not a known text-bearing content type: show the raw
    // plaintext rather than falling back to "<encrypted>" (matches the UI).
    Some(String::from_utf8_lossy(&plaintext).to_string())
}

/// Resolve a mention token's member_id to its *current* public nickname, for
/// [`render_mentions_raw`] / [`render_mentions_for_terminal_escaped`].
/// Shared so the two renderers cannot drift on WHICH name is substituted —
/// only on whether it gets escaped afterward.
fn resolve_mention_nickname(
    room_state: &ChatRoomStateV1,
    r: &river_core::mention::MemberRef,
) -> Option<String> {
    // Resolve the mention token to a member_id first (identity lookup,
    // not a content read — safe to leave as a bare `.find()`), then fetch
    // that member's CANONICAL record for the nickname. A bare `.find()`
    // straight to the nickname could return a losing (e.g. stale) duplicate
    // record if the state holds more than one (#411 round 8 item A).
    room_state
        .member_info
        .member_info
        .iter()
        .find(|info| r.matches(info.member_info.member_id))
        .map(|info| info.member_info.member_id)
        .and_then(|id| room_state.member_info.canonical(id))
        .and_then(|info| info.member_info.preferred_nickname.as_public_bytes())
        .map(|bytes| String::from_utf8_lossy(bytes).to_string())
}

/// One mention as rendered: where it sits in the rendered string and what it
/// resolved to.
pub(crate) struct RenderedMention {
    /// Byte offsets into the rendered string, covering the `@` and the name.
    pub start: usize,
    pub end: usize,
    /// The member's id label, in the same format as a message's `author` and
    /// `member list`'s `member_id`.
    pub member_id: String,
    /// The mention token's member reference.
    pub member_ref: river_core::mention::MemberRef,
    /// The member the token names, when found among the nickname records (a
    /// short label that matches no record stays `None`; a legacy full id is
    /// always `Some`). [`mentions_json`] also looks among the room's members and
    /// its owner for the verifying key.
    pub resolved: Option<MemberId>,
    /// Whether the rendered name is the member's current public nickname
    /// (`true`) or the snapshot name the message's author wrote into the token.
    pub from_nickname: bool,
}

/// Renders `text` like [`render_mentions_raw`] and reports each mention, from
/// ONE pass, so the string and the spans cannot disagree.
pub(crate) fn render_mentions_with_spans(
    room_state: &ChatRoomStateV1,
    text: &str,
) -> (String, Vec<RenderedMention>) {
    use river_core::mention::{MemberRef, MentionSegment};
    let mut out = String::with_capacity(text.len());
    let mut mentions = Vec::new();
    for segment in river_core::mention::parse_segments(text) {
        match segment {
            MentionSegment::Text(plain) => out.push_str(&plain),
            MentionSegment::Mention(mention) => {
                let nickname = resolve_mention_nickname(room_state, &mention.member_ref);
                let from_nickname = nickname.is_some();
                let name = nickname.unwrap_or(mention.display_name);
                let start = out.len();
                out.push('@');
                out.push_str(&name);
                let resolved = room_state
                    .member_info
                    .member_info
                    .iter()
                    .find(|info| mention.member_ref.matches(info.member_info.member_id))
                    .map(|info| info.member_info.member_id)
                    .or(match &mention.member_ref {
                        MemberRef::Legacy(id) => Some(*id),
                        MemberRef::Short(_) => None,
                    });
                let member_id = match &mention.member_ref {
                    MemberRef::Short(label) => label.clone(),
                    MemberRef::Legacy(id) => id.to_string(),
                };
                mentions.push(RenderedMention {
                    start,
                    end: out.len(),
                    member_id,
                    member_ref: mention.member_ref.clone(),
                    resolved,
                    from_nickname,
                });
            }
        }
    }
    (out, mentions)
}

/// The JSON `mentions` entries for [`render_mentions_with_spans`] output.
///
/// `name_source` is `"nickname"` when the rendered name is the member's current
/// public nickname and `"snapshot"` when it is the name written into the
/// mention token by the message's author (an unresolved member, or a private
/// room whose nicknames riverctl does not decrypt). Snapshot text is the
/// message author's own and is not length-limited or sanitised.
pub(crate) fn mentions_json(
    room_state: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    mentions: &[RenderedMention],
) -> Vec<serde_json::Value> {
    mentions
        .iter()
        .map(|m| {
            // A member with no nickname record is still a member (or the owner):
            // look there too, so short and legacy references of one member give
            // the same key.
            let resolved = m.resolved.or_else(|| {
                let owner = MemberId::from(room_owner_key);
                let candidates = room_state
                    .members
                    .members
                    .iter()
                    .map(|member| member.member.id())
                    .chain(std::iter::once(owner));
                m.member_ref.resolve(candidates)
            });
            json!({
                "start": m.start,
                "end": m.end,
                "member_id": m.member_id,
                "verifying_key": resolved
                    .and_then(|id| author_verifying_key_b58(room_state, room_owner_key, id)),
                "name_source": if m.from_nickname { "nickname" } else { "snapshot" },
            })
        })
        .collect()
}

/// A message's display text and its mentions' spans in that text, from one
/// decryption and one render. The text equals
/// [`message_display_text_with_secrets`].
pub(crate) fn message_display_with_mentions(
    room_state: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
    secrets: &HashMap<u32, [u8; 32]>,
) -> (String, Vec<serde_json::Value>) {
    let (content, rendered) =
        render_mentions_with_spans(room_state, &raw_message_body_text(room_state, msg, secrets));
    let mentions = mentions_json(room_state, room_owner_key, &rendered);
    (content, mentions)
}

/// Replace `@[name](rv:id)` mention tokens with `@<name>`. Prefers each
/// member's *current* public nickname (so the rendered name follows
/// renames); falls back to the token's snapshot name when the member is
/// unknown or their nickname is encrypted (riverctl does not decrypt
/// private-room nicknames). Plain text without tokens is returned unchanged.
///
/// RAW — the substituted name, resolved OR snapshot fallback, is NOT escaped
/// here. This feeds the JSON/persistence path (see
/// [`message_display_text_with_secrets`]), so escaping it would corrupt that
/// byte-for-byte contract. Despite the name resembling "for terminal
/// display", this is NOT safe to print directly: for a human/terminal-only
/// println, use [`render_mentions_for_terminal_escaped`] instead.
pub(crate) fn render_mentions_raw(room_state: &ChatRoomStateV1, text: &str) -> String {
    render_mentions_with_spans(room_state, text).0
}

/// Like [`render_mentions_raw`], but escapes the substituted name —
/// resolved live nickname OR the token's snapshot fallback, both attacker-
/// controlled — via [`crate::deputies::escape_nickname_inline`] before
/// splicing it in (freenet/river#474). The NON-quoting sibling of
/// `display_nickname` is deliberate here: this name lands in the MIDDLE of
/// other text (a message body, a reply preview), not a standalone column, so
/// the quoting that defends a column/label site would only cost legibility
/// on every ordinary mention. ONLY for a human/terminal println; never for
/// output that also feeds JSON or persistence, since escaping would corrupt
/// that byte-for-byte contract.
pub(crate) fn render_mentions_for_terminal_escaped(
    room_state: &ChatRoomStateV1,
    text: &str,
) -> String {
    river_core::mention::render_plaintext_transformed(
        text,
        |r| resolve_mention_nickname(room_state, r),
        |name| crate::deputies::escape_nickname_inline(&name),
    )
}

/// Resolve a member's `preferred_nickname` [`SealedBytes`] to its display
/// string, decrypting a **private**-room sealed nickname with `secrets`.
///
/// Mirrors the UI (`unseal_bytes_with_secrets` at
/// `ui/src/components/members.rs`): a public nickname yields its plaintext; a
/// private one is decrypted with the version-matched room secret; when the
/// secret is unavailable it falls back to the sealed placeholder
/// (`[Encrypted: N bytes, vN]`) rather than showing raw ciphertext. `secrets`
/// is empty for a public room / a room not in local storage, so public
/// nicknames are unaffected.
///
/// Without this, riverctl rendered every private-room member as
/// `[Encrypted: N bytes, vN]` — and, worse, `send_reply` sealed that
/// placeholder into `ReplyContentV1.target_author_name`, persisting it to
/// contract state for every reader (including the UI).
/// The `author` an outgoing message from `signing_key` carries.
///
/// SINGLE SOURCE OF TRUTH, shared with `riverctl identity whoami`
/// (freenet/river#438) via `storage::self_identity_from`. whoami's entire
/// promise is that the ID it reports equals the `author` on this identity's
/// own messages, so a bridge can filter its own echo. Previously every send
/// site hand-inlined `MemberId::from(&signing_key.verifying_key())` (in three
/// different spellings), and whoami inlined a fourth copy — nothing but a
/// source-scrape kept them in step, and the scrape silently missed the two
/// paths that send actual chat messages.
///
/// Call this from EVERY site that sets `MessageV1::author`. Do not re-inline
/// the derivation: a new send path that derives `author` its own way breaks
/// whoami for that path only, which is invisible until a bridge starts
/// double-posting.
pub(crate) fn author_member_id(signing_key: &SigningKey) -> MemberId {
    MemberId::from(&signing_key.verifying_key())
}

/// The message `signing_key` sends in `room_state`: stamped by [`crate::signed_time::send_time`],
/// never earlier than the newest message this client holds within `SEND_FUTURE_CAP`, so a reply
/// sorts after what it answers when the author's clock runs slightly ahead while ignoring
/// far-future outliers (freenet/river#1253). Every send, reply, edit, delete and reaction is
/// built here.
pub(crate) fn new_message(
    room_state: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    signing_key: &SigningKey,
    content: river_core::room_state::message::RoomMessageBody,
) -> river_core::room_state::message::MessageV1 {
    let now = crate::signed_time::now();
    river_core::room_state::message::MessageV1 {
        room_owner: MemberId::from(*room_owner_key),
        author: author_member_id(signing_key),
        content,
        time: crate::signed_time::send_time(
            now,
            crate::signed_time::newest_message_time(room_state, now),
        )
        .into(),
    }
}

/// Whether `candidate` is currently in the room: the room owner, **or** listed
/// in `members.members`.
///
/// The owner clause is not a convenience — it is required for correctness. The
/// contract REFUSES a members list containing the owner (`MembersV1::verify`:
/// "Owner should not be included in the members list"), so owner membership
/// rides on `ChatRoomParametersV1::owner` instead, and a bare scan of
/// `members.members` reports the room's own owner as a non-member. That is
/// freenet/river#441. Pinned by `contract_rejects_an_owner_entry_in_members`.
///
/// The owner comparison is on the full 32-byte `VerifyingKey`, deliberately NOT
/// on `MemberId` (a non-cryptographic `fast_hash` of the key), and the room's
/// owner key is the one the contract key commits to — see
/// [`ApiClient::owner_vk_to_contract_key`]. So this grants nothing to a caller
/// who cannot sign with the owner's private key.
pub(crate) fn room_has_member_key(
    room_state: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    candidate: &VerifyingKey,
) -> bool {
    candidate == room_owner_key
        || room_state
            .members
            .members
            .iter()
            .any(|m| m.member.member_vk == *candidate)
}

/// Whether `target` holds a deputy grant from the owner or a present member.
/// The `member_info` of a member held as ban evidence is kept
/// (freenet/river#702), but their grants cover only their own removed invite
/// subtree, so they do not count here.
pub(crate) fn is_deputy_of_a_present_appointer(
    room_state: &ChatRoomStateV1,
    owner_id: MemberId,
    target: MemberId,
) -> bool {
    let present = room_state.members.members_by_member_id();
    room_state.member_info.member_info.iter().any(|record| {
        let appointer = record.member_info.member_id;
        (appointer == owner_id || present.contains_key(&appointer))
            && room_state
                .member_info
                .deputies_of(appointer)
                .contains(&target)
    })
}

/// Refuse a send from a member the room's bans remove: the room contract drops
/// their messages, so say why instead of reporting a send that never lands
/// (freenet/river#702 rehearsal). A removed member's record is kept as ban
/// evidence while a ban needs it, so this holds after removal too. Every
/// message-sending path calls it.
pub(crate) fn refuse_banned_sender(
    room_state: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    sender_vk: &VerifyingKey,
) -> Result<()> {
    let params = ChatRoomParametersV1 {
        owner: *room_owner_key,
    };
    let banned = room_state.members.banned_member_ids(
        &room_state.ban_evidence,
        &room_state.bans,
        &room_state.member_info,
        &params,
    );
    if banned.contains(&MemberId::from(sender_vk)) {
        return Err(anyhow!(
            "You are banned from this room, so the room would drop this message."
        ));
    }
    Ok(())
}

/// After applying a send locally (the same apply the contract runs), refuse to
/// report it as sent if the apply dropped the message.
pub(crate) fn refuse_if_dropped(
    room_state: &ChatRoomStateV1,
    message_id: &river_core::room_state::message::MessageId,
) -> Result<()> {
    if room_state
        .recent_messages
        .messages
        .iter()
        .any(|m| m.id() == *message_id)
    {
        Ok(())
    } else {
        Err(anyhow!(
            "The room would drop this message (applying it locally removed it), \
             so it was not sent."
        ))
    }
}

/// Send-authorization pre-flight for a signer on the explicit-signing-key path
/// (`riverctl message send --signing-key` / `RIVER_SIGNING_KEY`).
///
/// Allows the send when the signer is already in the room, or when
/// `build_rejoin_delta` produced credentials that re-add them atomically with
/// the message (the inactivity-prune rejoin path).
///
/// This is a client-side pre-flight for a clear error message, not a security
/// boundary — but be precise about what backs it, because an earlier version of
/// this comment overstated it.
///
/// On the UPDATE path the contract runs `apply_delta`, never `verify`
/// (`contracts/room-contract/src/lib.rs::update_state`). What actually screens
/// a message there is `MessagesV1::apply_delta`'s author retain
/// (`common/src/room_state/message.rs`), which keeps a message only when its
/// author is a listed member or the owner — a `MemberId` comparison with NO
/// signature check. Signature verification lives in `MessagesV1::verify`, which
/// runs from `validate_state`, i.e. when a peer validates state, not as the
/// gate on an update.
///
/// None of that weakens the owner branch here, which is self-enforcing: it
/// requires the caller to hold the owner's private key (see
/// [`room_has_member_key`]), so it grants nothing the caller could not already
/// do.
pub(crate) fn authorize_send(
    room_state: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    sender_vk: &VerifyingKey,
    rejoin_members_delta: Option<&MembersDelta>,
) -> Result<()> {
    refuse_banned_sender(room_state, room_owner_key, sender_vk)?;
    if room_has_member_key(room_state, room_owner_key, sender_vk) {
        return Ok(());
    }
    if rejoin_members_delta.is_some() {
        return Ok(());
    }
    // An open member of a public room (freenet/river#974): the room holds, or
    // the send attaches, the sender's proof-of-work entry. Not a `members`
    // record, and never read as one.
    if room_state
        .provisional
        .entries
        .iter()
        .any(|e| e.provisional.member_vk == *sender_vk)
    {
        return Ok(());
    }
    Err(anyhow!(
        "Signing key is not a current member of this room and no stored membership \
         credentials were found for automatic rejoin. If you were pruned for inactivity, \
         ensure you first accepted an invitation via `riverctl invite accept`."
    ))
}

pub(crate) fn unseal_nickname_display(
    nickname: &river_core::room_state::privacy::SealedBytes,
    secrets: &HashMap<u32, [u8; 32]>,
) -> String {
    river_core::ecies::unseal_bytes_with_secrets(nickname, secrets)
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
        .unwrap_or_else(|_| nickname.to_string_lossy())
}

/// Convert bare `@nickname` mentions in an outgoing message into full mention
/// tokens, resolving each against the room's current members. Only **public**
/// nicknames are matched (riverctl does not decrypt private-room nicknames) and
/// only an **unambiguous** exact (case-insensitive) match is linked — a name
/// shared by two members, an unknown `@word`, or a private-room nickname is
/// left as plain text. Already-encoded tokens pass through untouched. This is
/// the CLI counterpart to the UI's `@` autocomplete picker.
pub(crate) fn resolve_outgoing_mentions(room_state: &ChatRoomStateV1, text: &str) -> String {
    use std::collections::HashMap;
    // Lowercased nickname -> Some((id, canonical name)) if unique, None if shared.
    let mut by_name: HashMap<String, Option<(MemberId, String)>> = HashMap::new();
    for info in &member_infos_of_present_members(room_state) {
        if let Some(bytes) = info.member_info.preferred_nickname.as_public_bytes() {
            let name = String::from_utf8_lossy(bytes).to_string();
            let id = info.member_info.member_id;
            by_name
                .entry(name.to_lowercase())
                .and_modify(|e| {
                    if let Some((eid, _)) = e {
                        if *eid != id {
                            *e = None; // two members share this nickname → ambiguous
                        }
                    }
                })
                .or_insert(Some((id, name)));
        }
    }
    river_core::mention::resolve_typed_mentions(text, |name| {
        by_name.get(&name.to_lowercase()).cloned().flatten()
    })
}

/// Truncate a reply preview to at most [`REPLY_PREVIEW_MAX_CHARS`] characters
/// for display, appending `"..."` **only when characters were actually
/// dropped**. A preview that fits is shown verbatim; a clipped one carries a
/// visible marker so a reader (a terminal user or a JSON-consuming bridge) can
/// tell the quoted text was cut rather than ending there. Operates on `char`s,
/// not bytes, so a multi-byte / emoji preview never panics or splits a
/// codepoint.
///
/// Single source of truth for the truncation marker, so the human and JSON
/// renderings of reply context can't drift on whether/how a preview is clipped.
fn truncate_reply_preview(s: &str) -> String {
    const REPLY_PREVIEW_MAX_CHARS: usize = 50;
    let mut chars = s.chars();
    let mut preview: String = chars.by_ref().take(REPLY_PREVIEW_MAX_CHARS).collect();
    // `chars` is positioned just past the 50th char; a remaining char means we
    // dropped content, so flag the truncation. No remaining char → exact fit,
    // shown verbatim with no misleading ellipsis.
    if chars.next().is_some() {
        preview.push_str("...");
    }
    preview
}

/// Test-only sibling of [`reply_context_display`] that returns the RAW reply
/// preview (no `@[name](rv:id)` mention rendering). Production code never wants
/// this — it would leak raw mention syntax into a preview — so it exists solely
/// to unit-test the truncation boundary behaviour of [`truncate_reply_preview`]
/// on un-rendered input. Returns `None` for non-reply content (or content that
/// fails to decode).
#[cfg(test)]
fn reply_context(
    msg: &river_core::room_state::message::AuthorizedMessageV1,
) -> Option<(String, String)> {
    use river_core::room_state::content::{DecodedContent, CONTENT_TYPE_REPLY};
    if msg.message.content.content_type() != CONTENT_TYPE_REPLY {
        return None;
    }
    match msg.message.content.decode_content() {
        Some(DecodedContent::Reply(reply)) => {
            let preview = truncate_reply_preview(&reply.target_content_preview);
            Some((reply.target_author_name, preview))
        }
        _ => None,
    }
}

/// Like [`reply_context`], but with `@[name](rv:id)` mention tokens in the
/// quoted preview resolved to `@name` for terminal display (mirroring
/// `message_display_text`, so the reply preview and the message body render
/// mentions the same way). Markdown is left as-is, consistent with how the CLI
/// renders message bodies.
///
/// Mentions are resolved on the FULL stored preview *before* the display-length
/// truncation, so a mention token sitting near the cutoff isn't sliced into
/// raw `@[name](rv:..` syntax.
/// Public-only convenience wrapper (no decryption); test counterpart of
/// [`reply_context_display_with_secrets`]. Production paths thread the room
/// `secrets` so a private reply's sealed context decrypts.
#[cfg(test)]
pub(crate) fn reply_context_display(
    room_state: &ChatRoomStateV1,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
) -> ReplyContextDisplay {
    reply_context_display_with_secrets(room_state, msg, &HashMap::new())
}

/// What a message's reply context should render as, resolved against LIVE room
/// state. Mirrors the UI's `ReplyStrip` (`ui/src/components/conversation.rs`).
///
/// The RESOLUTION (which targets are quotable, and when a quote is refused)
/// must stay in step between the two clients — they read the same contract
/// data, and a divergence means one client shows text the other suppressed.
/// The RENDERING deliberately differs: riverctl truncates to 50 chars with a
/// "..." marker and leaves markdown intact; the UI truncates to 100 and strips
/// markdown.
#[derive(Debug, PartialEq)]
pub(crate) enum ReplyContextDisplay {
    /// Not a reply.
    NotAReply,
    /// A reply whose quoted message could not be read back from room state.
    Unavailable,
    /// A quote verified against the message it quotes. Every field is re-read
    /// from that message; none comes from the replier's snapshot.
    Quote {
        author: String,
        author_id: String,
        message_id: String,
        /// Faithful, unescaped preview — for JSON/bridge consumers and
        /// anything persisted. A quoted message can itself `@mention` someone,
        /// and that mentioned member's nickname is attacker-controlled, so
        /// this must stay byte-identical to what a bridge already sees.
        preview: String,
        /// The SAME preview, but with every substituted `@mention` nickname
        /// escaped for terminal output (freenet/river#474). Human/terminal
        /// output only — see [`reply_prefix_display`].
        preview_for_terminal: String,
    },
}

/// Like [`reply_context_display`], but able to decrypt the reply context of a
/// **private** reply when the caller supplies the room's `secrets` map. A
/// private reply seals its `ReplyContentV1` (target author name + quoted
/// preview) alongside the reply text, so without the secret the whole reply
/// context is opaque.
///
/// The quoted author name and preview stored in `ReplyContentV1` are a SNAPSHOT
/// written and signed by the REPLIER, validated by nothing, so they are only
/// trustworthy while the quoted message can be re-read from room state. This
/// resolves against `recent_messages` and returns [`ReplyContextDisplay::Quote`]
/// ONLY for a target that is actually there, taking both the text and the
/// attribution from it.
///
/// The case that matters: an ENFORCED ban removes the member, which makes
/// `post_apply_cleanup` purge their messages, so the snapshot embedded in every
/// reply that quoted them becomes the last surviving copy of their text.
/// Rendering it would keep a banned member's abusive message in circulation —
/// and `riverctl`'s JSON output feeds bridges, which would republish it. See
/// `resolve_reply_strip` in `ui/src/components/conversation.rs` for why this
/// cannot instead be keyed on the room's ban list, and for the deliberate
/// trade-off that a merely aged-out target is treated the same way.
pub(crate) fn reply_context_display_with_secrets(
    room_state: &ChatRoomStateV1,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
    secrets: &HashMap<u32, [u8; 32]>,
) -> ReplyContextDisplay {
    use river_core::room_state::content::{DecodedContent, ReplyContentV1, CONTENT_TYPE_REPLY};
    use river_core::room_state::message::RoomMessageBody;
    if msg.message.content.content_type() != CONTENT_TYPE_REPLY {
        return ReplyContextDisplay::NotAReply;
    }
    let decoded = match msg.message.content.decode_content() {
        // Public reply — decoded directly.
        Some(DecodedContent::Reply(reply)) => Some(reply),
        // Private reply — decrypt then decode the sealed ReplyContentV1. A
        // PUBLIC body with an undecodable payload also lands here and stays
        // `None`, which is correct: it is a reply we cannot read.
        _ => match &msg.message.content {
            RoomMessageBody::Private {
                ciphertext,
                nonce,
                secret_version,
                ..
            } => secrets
                .get(secret_version)
                .and_then(|secret| {
                    river_core::ecies::decrypt_with_symmetric_key(secret, ciphertext, nonce).ok()
                })
                .and_then(|plaintext| ReplyContentV1::decode(&plaintext).ok()),
            _ => None,
        },
    };
    let reply = match decoded {
        Some(reply) => reply,
        // We cannot even tell what this reply quotes, so we certainly cannot
        // verify it — unless we simply hold no room secrets yet, which is not
        // the same thing (see `pending_decryption`). Mirrors the UI.
        None if pending_decryption(&msg.message.content, secrets) => {
            return ReplyContextDisplay::NotAReply
        }
        None => return ReplyContextDisplay::Unavailable,
    };

    let messages = &room_state.recent_messages;
    let resolved = messages
        .messages
        .iter()
        .find(|m| m.id() == reply.target_message_id)
        // Soft-deleted messages stay in `messages`, and action / event records
        // are never rendered as message rows. None of them is quotable.
        //
        // The event filter is load-bearing: an EVENT is editable by its author,
        // and `effective_text` consults `edited_content` before any
        // content-type decode, so without it a member could post a join event,
        // edit it to arbitrary text, and quote that. Do NOT drop it. Mirrors
        // the UI's `resolve_reply_strip`.
        .filter(|target| {
            !messages.is_deleted(&reply.target_message_id)
                && !target.message.content.is_action()
                && !target.message.content.is_event()
        });
    let Some(target) = resolved else {
        return ReplyContextDisplay::Unavailable;
    };

    // Never fall back to a `<encrypted>` / decode-failure placeholder here: an
    // undecryptable target has NOT been re-read, so it must be reported
    // unavailable rather than quoted. Deliberately NOT
    // `decrypt_private_body_text`, whose catch-all returns the raw decrypted
    // bytes as lossy UTF-8 for an unrecognised content type — fine for
    // rendering a BODY, but in a quote it would present raw bytes as the quoted
    // author's words (and ship them to bridges in `reply_to.preview`). Mirrors
    // the UI's `target_plaintext`.
    let Some(text) = messages
        .effective_text(target)
        .or_else(|| decrypt_private_quote_text(&target.message.content, secrets))
    else {
        // A PUBLIC reply can quote a PRIVATE target — the UI deliberately falls
        // back to sending a reply publicly when the room secret is missing — so
        // this arm is reachable with no secrets held even though the reply
        // itself decoded. Mirrors the UI's second `pending_decryption` check.
        return if pending_decryption(&target.message.content, secrets) {
            ReplyContextDisplay::NotAReply
        } else {
            ReplyContextDisplay::Unavailable
        };
    };

    let author = room_state
        .member_info
        .canonical(target.message.author)
        .map(|info| unseal_nickname_display(&info.member_info.preferred_nickname, secrets))
        .unwrap_or_else(|| "Unknown".to_string());

    ReplyContextDisplay::Quote {
        author,
        author_id: target.message.author.to_string(),
        message_id: target.id().0 .0.to_string(),
        preview: truncate_reply_preview(&render_mentions_raw(room_state, &text)),
        preview_for_terminal: truncate_reply_preview(&render_mentions_for_terminal_escaped(
            room_state, &text,
        )),
    }
}

/// Whether an unreadable private body is unreadable because we hold NO room
/// secrets at all, rather than because this particular version is gone.
///
/// Mirrors the UI's `pending_decryption` (`ui/src/components/conversation.rs`),
/// where the state really is transient. In riverctl it is not: a one-shot
/// invocation either resolves secrets at startup (`room_display_secrets`) or
/// never will. The behaviour is mirrored anyway, deliberately — the two clients
/// must agree on which quotes they refuse, and the alternative is riverctl
/// asserting "unavailable" about every reply in a room it simply cannot read,
/// where the bodies already render `<encrypted>`.
///
/// The discriminator is "no secrets AT ALL", not "this version is missing",
/// because a rotated-past version IS genuinely unavailable. Note this is a
/// property of what WE hold, not of the message: in a public room a member can
/// post a `Private` body (nothing rejects it) and flip this to true for
/// everyone. The failure mode is benign — both branches render zero
/// attacker-controlled text, so the only effect is suppressing the
/// "unavailable" marker.
fn pending_decryption(
    content: &river_core::room_state::message::RoomMessageBody,
    secrets: &HashMap<u32, [u8; 32]>,
) -> bool {
    matches!(
        content,
        river_core::room_state::message::RoomMessageBody::Private { .. }
    ) && secrets.is_empty()
}

/// A private QUOTE target's plaintext, or `None` when it cannot be read.
///
/// Strict sibling of [`decrypt_private_body_text`], which returns the raw
/// decrypted bytes as lossy UTF-8 in TWO cases this one refuses: an
/// unrecognised content type, and a recognised one whose payload fails to
/// decode. See the call site for why a quote must not fall back to raw bytes.
/// Mirrors `target_plaintext` in
/// `ui/src/components/conversation.rs`; adding a content type means touching
/// both.
fn decrypt_private_quote_text(
    content: &river_core::room_state::message::RoomMessageBody,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<String> {
    use river_core::room_state::content::{
        ReplyContentV1, TextContentV1, CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT,
    };
    use river_core::room_state::message::RoomMessageBody;

    let RoomMessageBody::Private {
        content_type,
        ciphertext,
        nonce,
        secret_version,
        ..
    } = content
    else {
        return None;
    };
    let secret = secrets.get(secret_version)?;
    let plaintext =
        river_core::ecies::decrypt_with_symmetric_key(secret, ciphertext, nonce).ok()?;
    match *content_type {
        CONTENT_TYPE_TEXT => TextContentV1::decode(&plaintext).ok().map(|c| c.text),
        CONTENT_TYPE_REPLY => ReplyContentV1::decode(&plaintext).ok().map(|r| r.text),
        _ => None,
    }
}

/// The `[reply to …] ` prefix for the human-readable stream.
///
/// SINGLE SOURCE OF TRUTH for both emit sites (the `message list` backfill and
/// the `monitor` stream) so the two renderings cannot drift — they are
/// explicitly required to match.
pub(crate) fn reply_prefix_display(ctx: &ReplyContextDisplay) -> String {
    match ctx {
        ReplyContextDisplay::Quote {
            author,
            preview_for_terminal,
            ..
        } => {
            // `author` is attacker-controlled (any member sets their own
            // nickname) and is the FAITHFUL decoded value shared with
            // `reply_to_json` — escape only here, at the terminal print site,
            // never at the shared source. See `display_nickname`.
            //
            // `preview_for_terminal` (rather than `preview`) because a quoted
            // message can itself `@mention` someone, and that mentioned
            // member's nickname is just as attacker-controlled as `author` —
            // see `render_mentions_for_terminal_escaped` (freenet/river#474).
            format!(
                "[reply to {}: {}] ",
                crate::deputies::display_nickname(author),
                preview_for_terminal
            )
        }
        // The quoted message could not be read back — its author was banned and
        // their messages purged, it was deleted, it aged out, or (for a private
        // reply we cannot decrypt) we cannot tell what it quotes at all.
        ReplyContextDisplay::Unavailable => "[reply to an unavailable message] ".to_string(),
        ReplyContextDisplay::NotAReply => String::new(),
    }
}

/// The `reply_to` value for the JSON / JSONL streams.
///
/// An UNVERIFIABLE quote is emitted as `null`, exactly like a non-reply, rather
/// than as a new shape: a bridge reading `reply_to.author` must never receive
/// the replier-authored snapshot of a banned member's message, and `null` is
/// the one value every existing consumer already handles. The cost is that a
/// bridge cannot tell "not a reply" from "reply we could not verify"; the
/// human-readable stream does distinguish them.
pub(crate) fn reply_to_json(ctx: &ReplyContextDisplay) -> Option<serde_json::Value> {
    match ctx {
        ReplyContextDisplay::Quote {
            author,
            author_id,
            message_id,
            preview,
            ..
        } => Some(json!({
            "author": author,
            "author_id": author_id,
            "message_id": message_id,
            "preview": preview,
        })),
        ReplyContextDisplay::Unavailable | ReplyContextDisplay::NotAReply => None,
    }
}

/// Resolve a message author's full base58 verifying key — the identity a bot
/// makes a trust decision on, as opposed to the 8-character `author` short id
/// (40 bits of a 64-bit NON-cryptographic hash, so two members CAN print the
/// same one) or the member-controlled `nickname`.
///
/// `None` when the author is neither the owner nor a current member (e.g. the
/// since-departed author of an older message), since their key is no longer in
/// room state — never a *wrong* key.
///
/// `None` does NOT mean "not banned". Ban enforcement runs in
/// `post_apply_cleanup`, not in `verify`, so a state riverctl holds can still
/// list a member against whom an authorizing ban exists, and this reports their
/// key. It answers "whose key signed this", not "should you trust them" — a
/// moderation consumer needs the ban list as well.
///
/// The single definition of this field for BOTH `message list` and `message
/// stream`, resolution (`deputies::verifying_key_of`) and base58 encoding
/// together, so the backfill and the live feed cannot drift (freenet/river#679).
/// Resolution is a scan of `members.members` rather than an index build, so
/// calling it once per emitted event — including in a `--initial-messages`
/// backfill burst — costs no more than the lookup itself.
pub(crate) fn author_verifying_key_b58(
    room_state: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    author: MemberId,
) -> Option<String> {
    crate::deputies::verifying_key_of(room_state, room_owner_key, author)
        .map(|k| bs58::encode(k.as_bytes()).into_string())
}

/// The JSON payload of a stream `message` / `edit` event.
///
/// Split out of `ApiClient::output_message`'s `OutputFormat::Json` arm (which
/// only serializes and prints it) so a test can assert on the object actually
/// emitted, rather than scraping the source that builds it. The `nickname` is
/// deliberately RAW here — it is attacker-controlled, and JSON's own string
/// escaping already makes it safe; only the terminal line escapes it (#474).
pub(crate) fn message_event_json(
    room_state: &ChatRoomStateV1,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
    room_owner_key: &VerifyingKey,
    is_edit: bool,
    secrets: &HashMap<u32, [u8; 32]>,
) -> serde_json::Value {
    let msg_id = msg.id();
    let author_str = msg.message.author.to_string();

    let nickname = room_state
        .member_info
        .canonical(msg.message.author)
        .map(|info| unseal_nickname_display(&info.member_info.preferred_nickname, secrets));

    let datetime: DateTime<Utc> = crate::signed_time::utc_datetime(msg.message.time);

    // Get display content (handles edits and non-text public content like join
    // events; `secrets` decrypts private-room bodies — only a body whose secret
    // is unavailable renders as "<encrypted>"). Computed here, not shared with
    // the human path: that path uses its own `content_for_terminal`, so hoisting
    // this would decrypt and mention-render the body a second time for nothing.
    let (content, mentions) =
        message_display_with_mentions(room_state, room_owner_key, msg, secrets);

    let reactions_map: std::collections::HashMap<String, usize> = room_state
        .recent_messages
        .reactions(&msg_id)
        .map(|r| r.iter().map(|(k, v)| (k.clone(), v.len())).collect())
        .unwrap_or_default();

    // Reply context (null for non-replies) so a relay can thread the message.
    let reply_to = reply_to_json(&reply_context_display_with_secrets(
        room_state, msg, secrets,
    ));

    // Output as JSONL (one JSON object per line). `type` is "edit" for a
    // re-emitted message whose content changed, else "message".
    json!({
        "type": if is_edit { "edit" } else { "message" },
        "message_id": msg_id.0 .0.to_string(),
        "room": bs58::encode(room_owner_key.as_bytes()).into_string(),
        "author": author_str,
        "author_verifying_key": author_verifying_key_b58(
            room_state,
            room_owner_key,
            msg.message.author,
        ),
        "nickname": nickname,
        "content": content,
        "mentions": mentions,
        "timestamp": datetime.to_rfc3339(),
        "edited": room_state.recent_messages.is_edited(&msg_id),
        "reply_to": reply_to,
        "reactions": reactions_map,
    })
}

/// The JSON payload of a stream `reaction` event, carrying the message's
/// *current* reactions so a relay can reconcile without tracking per-reactor
/// deltas. Split out of `ApiClient::output_reaction_change` for the same reason
/// as [`message_event_json`].
///
/// CAUTION: `author` / `author_verifying_key` identify the author of the message
/// that was REACTED TO, not the person who reacted — anything attributing the
/// reaction itself must read `reactors`, or it will name an innocent party.
pub(crate) fn reaction_event_json(
    room_state: &ChatRoomStateV1,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
    room_owner_key: &VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
) -> serde_json::Value {
    let msg_id = msg.id();
    let reactions = room_state.recent_messages.reactions(&msg_id);
    let author_str = msg.message.author.to_string();
    let nickname = room_state
        .member_info
        .canonical(msg.message.author)
        .map(|info| unseal_nickname_display(&info.member_info.preferred_nickname, secrets));
    let datetime: DateTime<Utc> = crate::signed_time::utc_datetime(msg.message.time);

    let reactions_map: std::collections::HashMap<String, usize> = reactions
        .map(|r| r.iter().map(|(k, v)| (k.clone(), v.len())).collect())
        .unwrap_or_default();
    // WHO reacted, not just how many. `reactions` reports counts and is kept
    // unchanged for existing consumers, but a count cannot attribute a reaction
    // to anyone, which made reactions unmoderatable: nothing downstream could
    // tell who to act on. The room state has always held this (`reactions()`
    // returns `HashMap<String, Vec<MemberId>>`); only this boundary dropped it.
    let reactors_map: std::collections::HashMap<String, Vec<String>> = reactions
        .map(|r| {
            r.iter()
                .map(|(emoji, reactors)| {
                    (
                        emoji.clone(),
                        reactors.iter().map(|id| id.to_string()).collect(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    json!({
        "type": "reaction",
        "reactors": reactors_map,
        "message_id": msg_id.0 .0.to_string(),
        "room": bs58::encode(room_owner_key.as_bytes()).into_string(),
        "author": author_str,
        "author_verifying_key": author_verifying_key_b58(
            room_state,
            room_owner_key,
            msg.message.author,
        ),
        "nickname": nickname,
        "timestamp": datetime.to_rfc3339(),
        "reactions": reactions_map,
    })
}

/// The JSON payload of a stream `delete` event. The message's content is gone,
/// so only its identity / author / time are reported. Split out of
/// `ApiClient::output_deletion` for the same reason as [`message_event_json`].
pub(crate) fn deletion_event_json(
    room_state: &ChatRoomStateV1,
    msg: &river_core::room_state::message::AuthorizedMessageV1,
    room_owner_key: &VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
) -> serde_json::Value {
    let author_str = msg.message.author.to_string();
    let nickname = room_state
        .member_info
        .canonical(msg.message.author)
        .map(|info| unseal_nickname_display(&info.member_info.preferred_nickname, secrets));
    let datetime: DateTime<Utc> = crate::signed_time::utc_datetime(msg.message.time);

    json!({
        "type": "delete",
        "message_id": msg.id().0 .0.to_string(),
        "room": bs58::encode(room_owner_key.as_bytes()).into_string(),
        "author": author_str,
        "author_verifying_key": author_verifying_key_b58(
            room_state,
            room_owner_key,
            msg.message.author,
        ),
        "nickname": nickname,
        "timestamp": datetime.to_rfc3339(),
    })
}

/// Rebuild a room's message `actions_state` (edits / deletes / reactions) using
/// decrypted content for **private** action messages.
///
/// `ChatRoomStateV1`'s `apply_delta`/`merge` end with the *non-decrypting*
/// `rebuild_actions_state()`, which can only decode PUBLIC action messages —
/// every edit / delete / reaction carried by a PRIVATE action message is
/// dropped. So without this, a private-room edit shows the message's ORIGINAL
/// text and a private-room deletion never hides the message. This is the CLI
/// counterpart of the UI's `RoomData::rebuild_private_actions_state`
/// (`ui/src/room_data.rs`): it decrypts each private action body with the
/// version-matched room secret and re-derives `actions_state` from the
/// decrypted actions. No-op for a public room (its public rebuild is already
/// correct) or when `secrets` is empty.
fn rebuild_private_actions_state(
    room_state: &mut ChatRoomStateV1,
    secrets: &HashMap<u32, [u8; 32]>,
) {
    use river_core::room_state::message::{MessageId, RoomMessageBody};

    if secrets.is_empty() {
        return;
    }
    let decrypted: HashMap<MessageId, Vec<u8>> = room_state
        .recent_messages
        .messages
        .iter()
        .filter(|m| m.message.content.is_action())
        .filter_map(|m| match &m.message.content {
            RoomMessageBody::Private {
                ciphertext,
                nonce,
                secret_version,
                ..
            } => secrets
                .get(secret_version)
                .and_then(|s| {
                    river_core::ecies::decrypt_with_symmetric_key(s, ciphertext, nonce).ok()
                })
                .map(|plaintext| (m.id(), plaintext)),
            _ => None,
        })
        .collect();
    room_state
        .recent_messages
        .rebuild_actions_state_with_decrypted(&decrypted);
}

/// Whether a message seen by a monitor stream is brand new, an edit of one
/// already emitted, or unchanged since last emitted.
#[derive(Debug, PartialEq, Eq)]
enum EmitKind {
    New,
    Edited,
    Unchanged,
}

/// Decide how to surface a message in a monitor stream. `seen` maps a message's
/// dedup key to the effective content last emitted for it; a changed content
/// for an already-seen key means the message was edited. This is the core of
/// the monitor's edit detection (it previously keyed on identity only and so
/// never re-emitted an edited message). freenet/river — Rogue Worm report.
fn classify_seen(seen: &HashMap<String, String>, key: &str, content: &str) -> EmitKind {
    match seen.get(key) {
        None => EmitKind::New,
        Some(prev) if prev == content => EmitKind::Unchanged,
        Some(_) => EmitKind::Edited,
    }
}

/// Stable dedup key for a message in a monitor stream: its signature-derived
/// `MessageId`, NOT `author:time`. The id is unique per message and stable
/// across edits (an edit is a separate action message; the original message's
/// signature never changes), so two distinct messages from the same author with
/// an identical timestamp cannot collide. Keying on `author:time` instead would
/// let such a collision flip-flop forever as a spurious "edit" now that we
/// compare effective content. freenet/river — PR #322 review.
fn monitor_seen_key(msg: &river_core::room_state::message::AuthorizedMessageV1) -> String {
    msg.id().0 .0.to_string()
}

/// Whether a monitor stream should emit a deletion event for a now-deleted
/// message. True only if the message was previously surfaced to the stream
/// (`seen`) and a deletion hasn't already been emitted for it
/// (`deleted_emitted`). The caller has already confirmed the message is
/// deleted. Keeping this pure makes the one-shot / only-if-shown semantics
/// unit-testable. freenet/river#323.
fn should_emit_deletion(
    seen: &HashMap<String, String>,
    deleted_emitted: &HashSet<String>,
    key: &str,
) -> bool {
    seen.contains_key(key) && !deleted_emitted.contains(key)
}

/// Keys of pre-existing messages whose deletion must NOT be surfaced as a live
/// event, because the stream did not actually show them at startup. A deletion
/// is surfaced only for a message the stream displayed (or emitted live later);
/// every pre-existing non-action message NOT in `shown_keys` is recorded so its
/// later deletion is suppressed.
///
/// This is necessary because the subscribe path seeds `seen` with ALL
/// pre-existing non-action messages (so old messages aren't re-shown as new —
/// #173) while only DISPLAYING the last `initial_messages`. Without this, a
/// later deletion of a seen-but-never-shown message (e.g. `--subscribe` with the
/// default `initial_messages = 0`, which shows nothing) would emit a spurious
/// `delete` event for a message the user never saw. freenet/river#324 review
/// (external-model pass).
fn deletions_to_suppress_at_start(
    messages: &[river_core::room_state::message::AuthorizedMessageV1],
    shown_keys: &HashSet<String>,
) -> HashSet<String> {
    messages
        .iter()
        .filter(|m| !m.message.content.is_action())
        .map(monitor_seen_key)
        .filter(|key| !shown_keys.contains(key))
        .collect()
}

/// Stable fingerprint of a message's reactions, used by the monitor stream to
/// detect a reaction added or removed *after* the message was already streamed.
///
/// `classify_seen` keys only on a message's effective text, so a live reaction
/// change does not alter that fingerprint and never re-emits — a bridge would
/// silently miss it (freenet/river#325). Reactions live in
/// `actions_state.reactions` (`emoji -> [MemberId]`), separate from the message
/// body, so they need their own fingerprint.
///
/// The fingerprint is order-independent: both the emoji keys and each emoji's
/// reactor list are sorted before serialising, so a `HashMap`/`Vec` reordering
/// (which carries no semantic meaning) never registers as a change. It captures
/// both the set of emojis AND who reacted with each, so an actor swap that keeps
/// the count constant (A removes 👍, B adds 👍) still fingerprints as changed.
/// `None` (no reactions) and an empty map both yield the empty string, so they
/// compare equal.
///
/// Reaction labels are arbitrary attacker-controlled `String`s (`riverctl
/// message react` passes the CLI argument through unvalidated), so the encoding
/// MUST be unambiguous for ANY label — including ones containing delimiter-like
/// characters. We serialise the sorted `Vec<(label, sorted_ids)>` as JSON, whose
/// string-escaping makes `{"a":[1],"b":[2]}` and `{"a=1|b":[2]}` distinct (a
/// hand-rolled `|`/`=`/`,` separator scheme would collide them and silently drop
/// the change). The JSON is used only for equality comparison, never parsed.
fn reactions_fingerprint(reactions: Option<&HashMap<String, Vec<MemberId>>>) -> String {
    let Some(reactions) = reactions else {
        return String::new();
    };
    if reactions.is_empty() {
        return String::new();
    }
    let mut entries: Vec<(&str, Vec<i64>)> = reactions
        .iter()
        .map(|(emoji, reactors)| {
            let mut ids: Vec<i64> = reactors.iter().map(|m| m.0 .0).collect();
            ids.sort_unstable();
            (emoji.as_str(), ids)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    // serde_json on a Vec of tuples with string + integer-array elements is
    // infallible; fall back to a Debug rendering only to avoid an unwrap (still
    // unambiguous, just less compact).
    serde_json::to_string(&entries).unwrap_or_else(|_| format!("{:?}", entries))
}

/// What the monitor stream should do with a message's current reactions
/// fingerprint, given what it last recorded for that message.
#[derive(Debug, PartialEq, Eq)]
enum ReactionEmit {
    /// The message has NOT been surfaced to the stream (never shown at start and
    /// never emitted live), so it isn't in `seen_reactions`. Do nothing — a
    /// reaction to a message the user never saw must not surface, matching the
    /// deletion path's "only for messages the stream displayed" rule (#324).
    NotSurfaced,
    /// Reactions changed since last recorded for a surfaced message — emit a
    /// `reaction` event and update the fingerprint.
    Changed,
    /// No change — nothing to do.
    Unchanged,
}

/// Pure decision for the monitor's reaction-change detection. `seen_reactions`
/// contains an entry ONLY for messages the stream has surfaced (shown at start,
/// or emitted live by `emit_new_and_edited`, which seeds the fingerprint as it
/// emits). A key absent from the map is therefore an unsurfaced message →
/// `NotSurfaced`; a present-but-equal fingerprint is `Unchanged`; a present
/// changed fingerprint is `Changed`. Mirrors `classify_seen` (edits) /
/// `should_emit_deletion` (deletions). freenet/river#325.
fn classify_reaction(
    seen_reactions: &HashMap<String, String>,
    key: &str,
    fingerprint: &str,
) -> ReactionEmit {
    match seen_reactions.get(key) {
        None => ReactionEmit::NotSurfaced,
        Some(prev) if prev == fingerprint => ReactionEmit::Unchanged,
        Some(_) => ReactionEmit::Changed,
    }
}

/// Choose the `member_info` nickname to publish when re-adding a member who
/// was pruned for inactivity (see [`ApiClient::build_rejoin_delta`]).
///
/// Restores the member's persisted nickname — sealed for a private room via
/// [`crate::private_room::seal_invitee_nickname`] — falling back to the generic
/// public `"Member"` placeholder when any of these hold:
/// - no nickname was persisted (rooms joined before the `self_nickname` field,
///   or an older `rooms.json`);
/// - a private room has no secret available, so sealing returns `None` (we must
///   never publish a plaintext nickname into a private room);
/// - the stored nickname's byte length exceeds the room's current
///   `max_nickname_size`. That limit is a client rule (riverctl and the UI do
///   not sign a nickname over it; the room holds nicknames only to a fixed
///   ceiling), checked by `nickname_refusal` on the plaintext byte length,
///   which is what `declared_len()` reports for public and sealed values
///   alike. The 6-byte `"Member"` placeholder is published instead, so the
///   rejoin still carries a nickname (regression guard, PR #321).
fn rejoin_preferred_nickname(
    room_state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    signing_key: &SigningKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
    self_nickname: Option<&str>,
) -> SealedBytes {
    let max_nickname_size = room_state.configuration.configuration.max_nickname_size;
    self_nickname
        .filter(|nick| nick.len() <= max_nickname_size)
        .and_then(|nick| {
            crate::private_room::seal_invitee_nickname(
                room_state,
                owner_vk,
                signing_key,
                invitation_secrets,
                nick,
            )
        })
        .unwrap_or_else(|| SealedBytes::public("Member".to_string().into_bytes()))
}

/// The `member_info` record to publish when re-adding a member who was pruned
/// for inactivity (see [`ApiClient::build_rejoin_delta`]).
///
/// Usually the prune dropped their record too, and this signs a first one with
/// the stored nickname. But the room keeps the record of a pruned member while
/// a stored ban not signed by the owner was issued by, or targets, them or
/// someone below them in the invite tree, and bans by that member's deputies
/// count only through its `deputies`. That record is the member's last signed
/// word, perhaps from another device, so it goes back as it is. It is
/// re-signed, one version up with its deputies, only to add our post-quantum
/// key or to replace a nickname that is the public placeholder, is over the
/// room's limit, or is not sealed as the room's privacy mode asks (a sealed
/// placeholder is left to `placeholder_nickname_reseal`). Never sign a
/// different record at the kept version: the greater signature digest would
/// decide which of the two the room keeps.
fn rejoin_member_info(
    room_state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    signing_key: &SigningKey,
    invitation_secrets: &HashMap<u32, [u8; 32]>,
    self_nickname: Option<&str>,
) -> AuthorizedMemberInfo {
    let member_id = MemberId::from(&signing_key.verifying_key());
    let stored_nickname = || {
        rejoin_preferred_nickname(
            room_state,
            owner_vk,
            signing_key,
            invitation_secrets,
            self_nickname,
        )
    };
    let kem_public_key = river_core::pq_kem::published_kem_public_key(signing_key);

    // `canonical`, not a bare `.find()` (#411 round 8 item A): re-signing a
    // losing duplicate would bring back deputies the member has revoked.
    let Some(kept) = room_state.member_info.canonical(member_id) else {
        let first = MemberInfo {
            member_id,
            version: 0,
            preferred_nickname: stored_nickname(),
            deputies: Vec::new(),
            kem_public_key,
        };
        return AuthorizedMemberInfo::new_with_member_key(first, signing_key);
    };

    let config = &room_state.configuration.configuration;
    let nickname = &kept.member_info.preferred_nickname;
    let usable = nickname.is_private() == (config.privacy_mode == PrivacyMode::Private)
        && nickname.declared_len() <= config.max_nickname_size
        && *nickname != SealedBytes::public(PLACEHOLDER_NICKNAME.as_bytes().to_vec());
    let mut info = kept.member_info.clone();
    if !usable {
        info.preferred_nickname = stored_nickname();
    }
    info.kem_public_key = kem_public_key;
    if info == kept.member_info {
        return kept.clone();
    }
    match info.version.checked_add(1) {
        Some(version) => info.version = version,
        None => return kept.clone(), // nothing can outrank it
    }
    AuthorizedMemberInfo::new_with_member_key(info, signing_key)
}

/// How the room's whole-state merge words its refusal of an incoming state
/// whose configuration does not outrank the receiver's and that holds more
/// than one delta may carry in the receiver's room (river-core's
/// `refuse_beyond_receiver_bounds`). Pinned by the convergence tests.
const LOWER_RANKED_REFUSAL: &str = "under a configuration that does not outrank this room's";

/// Merge `other` into `target` with the room's whole-state merge, and
/// converge when that merge refuses `other` (its configuration does not
/// outrank `target`'s and it holds more than one delta may carry in
/// `target`'s room): `other` first takes `target`'s side, then that is
/// merged in. The UI's `room_data::merge_converging` does the same. `target`
/// is unchanged when the merge fails either way; the error is the first
/// merge's.
fn merge_converging(
    target: &mut ChatRoomStateV1,
    params: &ChatRoomParametersV1,
    other: &ChatRoomStateV1,
) -> std::result::Result<(), String> {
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

/// `state` with a DM purge this client signed, and the room's winning purge
/// envelope omits, re-signed in (see `river_core::own_purges`), and the
/// envelope to publish; `None` when nothing is re-signed. `own` records the
/// winning version re-signed against, so the caller persists it either way.
fn fold_own_purge_heal(
    own: &mut river_core::own_purges::OwnPurges,
    signing_key: &SigningKey,
    room_owner_key: &VerifyingKey,
    state: &ChatRoomStateV1,
) -> Option<
    Result<(
        ChatRoomStateV1,
        river_core::room_state::direct_messages::AuthorizedRecipientPurges,
    )>,
> {
    let envelope = match own.heal(signing_key, room_owner_key, state)? {
        Ok(envelope) => envelope,
        Err(e) => return Some(Err(anyhow!("DM purge re-sign not built: {e}"))),
    };
    let delta = ChatRoomStateV1Delta {
        direct_messages: Some(
            river_core::room_state::direct_messages::DirectMessagesDelta {
                new_messages: vec![],
                advanced_purges: vec![envelope.clone()],
            },
        ),
        ..Default::default()
    };
    let mut healed = state.clone();
    Some(
        healed
            .apply_delta(
                state,
                &ChatRoomParametersV1 {
                    owner: *room_owner_key,
                },
                &Some(delta),
            )
            .map(|()| (healed, envelope))
            .map_err(|e| anyhow!("DM purge re-sign not applied: {e}")),
    )
}

/// Re-publish a DM purge this client signed that `state`'s winning purge
/// envelope for this member omits (`fold_own_purge_heal`), with `publish`
/// sending the delta. Skipped under a signing-key override that is not the
/// room's stored identity, whose purges these are not. The re-signed state
/// is stored, and the record of the version re-signed against kept, only
/// once `publish` succeeds, so an envelope that did not go out is signed and
/// published again on the next read. Returns the state to operate on: the
/// re-signed one when the envelope was published, else `state` unchanged.
async fn heal_own_purges_in<F, Fut>(
    storage: &crate::storage::Storage,
    room_owner_key: &VerifyingKey,
    state: ChatRoomStateV1,
    publish: F,
) -> ChatRoomStateV1
where
    F: FnOnce(ChatRoomStateV1Delta) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let Ok(rooms) = storage.load_rooms() else {
        return state;
    };
    let key_str = bs58::encode(room_owner_key.as_bytes()).into_string();
    let Some(info) = rooms.rooms.get(&key_str) else {
        return state;
    };
    let signing_key = storage.resolve_signing_key(&info.signing_key_bytes);
    if signing_key.to_bytes() != info.signing_key_bytes {
        return state;
    }
    let mut own = info.own_purges.clone();
    // A recipient that left the room has its record dropped first.
    if own.prune(room_owner_key, &state) {
        if let Err(e) = storage.update_own_purges(room_owner_key, |held| {
            held.prune(room_owner_key, &state);
        }) {
            warn!("DM purge record: not pruned: {e}");
        }
    }
    let Some(result) = fold_own_purge_heal(&mut own, &signing_key, room_owner_key, &state) else {
        return state;
    };
    let (healed, envelope) = match result {
        Ok(v) => v,
        Err(e) => {
            warn!("{e}");
            return state;
        }
    };
    info!(
        "Re-signing DM purges for room {key_str} at version {}: the room's winning \
         envelope omits a purge this client signed",
        envelope.state.version
    );
    let delta = ChatRoomStateV1Delta {
        direct_messages: Some(
            river_core::room_state::direct_messages::DirectMessagesDelta {
                new_messages: vec![],
                advanced_purges: vec![envelope],
            },
        ),
        ..Default::default()
    };
    if let Err(e) = publish(delta).await {
        warn!("DM purge re-sign: not published, signed again on the next read: {e}");
        return state;
    }
    if let Err(e) = storage.update_own_purges(room_owner_key, |held| held.union(&own)) {
        warn!("DM purge re-sign: record not saved: {e}");
    }
    if let Err(e) = storage.update_room_state(room_owner_key, healed.clone()) {
        warn!("DM purge re-sign: local state not saved: {e}");
    }
    healed
}

/// The check riverctl runs before signing a nickname for `state`'s room
/// (setting it, or joining with it): the room's `max_nickname_size` is a
/// client rule, and the room holds nicknames to a fixed ceiling regardless.
pub(crate) fn nickname_edit_refusal(state: &ChatRoomStateV1, nickname: &str) -> Result<()> {
    match river_core::room_state::member_info::nickname_refusal(
        nickname.len(),
        &state.configuration.configuration,
    ) {
        Some(reason) => Err(anyhow!(reason)),
        None => Ok(()),
    }
}

/// The update that publishes `record`, a new record of our own, and the room
/// as that update leaves it. `rejoin` re-adds us when we were pruned.
///
/// The room prunes a member nothing anchors on every update, this one
/// included, which would hide the change and remove us again. When it would,
/// the update carries a join event too, as accepting an invitation does.
pub(crate) fn own_record_update(
    room_state: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    signing_key: &SigningKey,
    record: AuthorizedMemberInfo,
    rejoin: Option<MembersDelta>,
) -> Result<(ChatRoomStateV1Delta, ChatRoomStateV1)> {
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    let params = ChatRoomParametersV1 {
        owner: *room_owner_key,
    };
    let self_vk = signing_key.verifying_key();
    let self_id = MemberId::from(&self_vk);
    let applied = |delta: &ChatRoomStateV1Delta| -> Result<Option<ChatRoomStateV1>> {
        let mut after = room_state.clone();
        after
            .apply_delta(room_state, &params, &Some(delta.clone()))
            .map_err(|e| anyhow!("The room would refuse this change: {e}"))?;
        let in_room = room_has_member_key(&after, room_owner_key, &self_vk)
            || after
                .provisional
                .entries
                .iter()
                .any(|e| e.provisional.member_vk == self_vk);
        let shown = in_room && after.member_info.canonical(self_id) == Some(&record);
        Ok(shown.then_some(after))
    };

    let mut delta = ChatRoomStateV1Delta {
        member_info: Some(vec![record.clone()]),
        members: rejoin,
        ..Default::default()
    };
    if let Some(after) = applied(&delta)? {
        return Ok((delta, after));
    }
    let join_event = MessageV1 {
        room_owner: params.owner_id(),
        author: self_id,
        content: RoomMessageBody::join_event(),
        time: crate::signed_time::now().into(),
    };
    delta.recent_messages = Some(vec![AuthorizedMessageV1::new(join_event, signing_key)]);
    match applied(&delta)? {
        Some(after) => Ok((delta, after)),
        None => Err(anyhow!(
            "The room would not keep this change, so it was not sent."
        )),
    }
}

/// `held` with `modify` applied as the owner's next configuration, ready to
/// sign, or the reason it must not be signed: the same normalization and
/// check the UI runs (`Configuration::normalize_for_signing`,
/// `Configuration::signing_refusal`).
fn prepare_config_edit(
    held: &Configuration,
    owner: &VerifyingKey,
    modify: impl FnOnce(&mut Configuration),
) -> Result<Configuration> {
    let mut new_config = held.clone();
    new_config.configuration_version += 1;
    modify(&mut new_config);
    let params = ChatRoomParametersV1 { owner: *owner };
    new_config.normalize_for_signing(held, &params);
    if let Some(reason) = new_config.signing_refusal(&params) {
        return Err(anyhow!("Invalid configuration: {reason}"));
    }
    Ok(new_config)
}

/// Build the initial `ChatRoomStateV1` for a brand-new room: the owner-signed
/// configuration and the owner's `member_info`, plus — for a **private** room —
/// the v0 room secret, its version record, and the owner-addressed ECIES secret
/// blob written into contract state so the owner can decrypt later. Returns the
/// state and `Some(secret)` for a private room (`None` for public).
///
/// Pure (no network / no `self`) so the private-room creation crypto is
/// unit-testable. Mirrors the UI's `create_new_room_with_name`
/// (`ui/src/room_data.rs`) field-for-field: `generate_room_secret` (a RANDOM
/// v0, never derived) → `owner_distribution` for the owner →
/// `AuthorizedSecretVersionRecord` + the owner's key wrap and v2 blob, then
/// name + nickname sealed with `encrypt_with_symmetric_key` under that secret.
fn build_new_room_state(
    signing_key: &SigningKey,
    name: &str,
    nickname: &str,
    private: bool,
) -> (ChatRoomStateV1, Option<[u8; 32]>) {
    let owner_vk = signing_key.verifying_key();
    let mut room_state = ChatRoomStateV1::default();

    let room_secret: Option<[u8; 32]> = if private {
        use river_core::ecies::generate_room_secret;
        use river_core::room_state::privacy::RoomCipherSpec;
        use river_core::room_state::secret::{
            AuthorizedSecretVersionRecord, SecretVersionRecordV1,
        };

        let secret = generate_room_secret();

        let version_record = SecretVersionRecordV1 {
            version: 0,
            cipher_spec: RoomCipherSpec::Aes256Gcm,
            created_at: crate::signed_time::now().into(),
        };
        room_state
            .secrets
            .versions
            .push(AuthorizedSecretVersionRecord::new(
                version_record,
                signing_key,
            ));

        room_state.secrets.current_version = 0;

        Some(secret)
    } else {
        None
    };

    // Seal a metadata/identity field: AES-256-GCM under the v0 room secret for a
    // private room, plaintext-public for a public room.
    let seal = |plaintext: &[u8]| -> SealedBytes {
        match room_secret {
            Some(secret) => {
                use river_core::ecies::encrypt_with_symmetric_key;
                let (ciphertext, nonce) = encrypt_with_symmetric_key(&secret, plaintext);
                SealedBytes::Private {
                    ciphertext,
                    nonce,
                    secret_version: 0,
                    declared_len_bytes: plaintext.len() as u32,
                }
            }
            None => SealedBytes::public(plaintext.to_vec()),
        }
    };

    let config = Configuration {
        owner_member_id: owner_vk.into(),
        privacy_mode: if private {
            PrivacyMode::Private
        } else {
            PrivacyMode::Public
        },
        display: RoomDisplayMetadata {
            name: seal(name.as_bytes()),
            description: None,
        },
        ..Configuration::default()
    };
    room_state.configuration = AuthorizedConfigurationV1::new(config, signing_key);

    let owner_info = MemberInfo {
        member_id: owner_vk.into(),
        version: 0,
        preferred_nickname: seal(nickname.as_bytes()),
        deputies: Vec::new(),
        kem_public_key: river_core::pq_kem::published_kem_public_key(signing_key),
    };
    room_state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new(owner_info, signing_key));

    // The owner's v0 secret is sealed to the owner's published KEM key (hybrid
    // X25519 + ML-KEM); no X25519-only blob is produced. This needs the
    // owner's member_info, so it runs after that is in the state.
    if let Some(secret) = &room_secret {
        let d = river_core::pq_secrets::owner_distribution(
            signing_key,
            &room_state,
            Some((0, secret)),
            &std::collections::BTreeSet::new(),
        );
        room_state.secrets.member_key_wraps.extend(d.wraps);
        room_state.secrets.encrypted_secrets_v2.extend(d.blobs);
    }

    (room_state, room_secret)
}

/// Error returned when `accept_invitation` is asked to join a room the CLI
/// already has stored credentials for (issue freenet/river#308).
///
/// Re-accepting an invitation used to rebuild the `StoredRoomInfo` from
/// scratch and `insert` it, wholesale-clobbering the existing room's
/// `signing_key_bytes`, `self_authorized_member`, `invite_chain`,
/// `previous_contract_key`, and `self_nickname`. The most severe case is a
/// silent identity flip: re-accepting a *different* invitation for the same
/// room replaced the stored signing key, so every subsequent CLI command
/// authenticated with the wrong key. We refuse the re-accept instead — the
/// same posture `commands::identity::import_identity` already takes — and
/// point the user at `riverctl room leave` to opt into a deliberate replace.
///
/// Kept as a free function so the user-facing message is unit-testable
/// without a live Freenet node (the rest of `accept_invitation` requires
/// one). Mirrors the `rejoin_preferred_nickname` extraction discipline above.
fn reaccept_refusal_error(room_owner_vk: &VerifyingKey) -> anyhow::Error {
    let owner_key_str = bs58::encode(room_owner_vk.as_bytes()).into_string();
    anyhow!(
        "You already have an identity for room {owner_key_str}. Accepting this \
         invitation would overwrite your stored signing key, membership, and \
         nickname for that room. Leave it first with `riverctl room leave \
         {owner_key_str}` if you want to replace it."
    )
}

/// On-wire invitation artifact. **MUST stay byte-identical to the UI's
/// `ui::components::members::Invitation`** — both clients exchange these via
/// base58+CBOR and the encoded string is fingerprinted for processed-invite
/// dedup. Any new field here MUST also be added to the UI copy, and vice
/// versa. Filed against issue freenet/river#302 — see point 4 there for a
/// future consolidation pass into a single shared (non-WASM-compiled) type.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Invitation {
    pub room: VerifyingKey,
    pub invitee_signing_key: SigningKey,
    pub invitee: AuthorizedMember,
    /// The room's symmetric secrets, one `(version, secret)` per version the
    /// inviting member holds (issue freenet/river#302; the UI counterpart was
    /// added in #301). Lets the invitee decrypt a private room immediately on
    /// join, instead of being stuck on `[Encrypted: N bytes, vN]` until the
    /// room owner's chat-delegate back-fills an `encrypted_secrets` blob.
    /// Works even when a non-owner issues the invitation — the inviter
    /// already holds the secret; the room contract is untouched.
    ///
    /// Carried in plaintext, NOT ECIES-wrapped. That is not a confidentiality
    /// regression: the invitation already carries `invitee_signing_key` in
    /// the clear, so the whole artifact is a bearer credential — anyone who
    /// can read these bytes can already read everything the room secret
    /// protects. Plaintext also avoids decrypting attacker-influenced
    /// ciphertext on the join path (`river_core::ecies::decrypt` panics on a
    /// malformed blob, and the release build is `panic = "abort"`).
    ///
    /// Sorted ascending by version for deterministic CBOR encoding (the
    /// encoded string is fingerprinted for processed-invite dedup, so it must
    /// be stable across decode/re-encode cycles).
    ///
    /// Empty for public rooms and for invitations created before this field
    /// existed (`#[serde(default)]` keeps old links decodable).
    #[serde(default)]
    pub room_secrets: Vec<(u32, [u8; 32])>,
}

/// Hand-written `Debug` that REDACTS `room_secrets`. The derived `Debug` for
/// `[u8; 32]` is fully transparent, so `{:?}`-logging an `Invitation` (e.g.
/// `info!("...{:?}", invitation)`) would print every room-secret byte.
/// `room` and `invitee` are non-sensitive; `SigningKey`'s own `Debug` is
/// already non-exhaustive (it does not print the secret), so it is safe to
/// delegate to. Mirrors the UI's hand-written `Debug` in
/// `ui/src/components/members.rs` — keep the two in sync.
impl std::fmt::Debug for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invitation")
            .field("room", &self.room)
            .field("invitee_signing_key", &self.invitee_signing_key)
            .field("invitee", &self.invitee)
            .field(
                "room_secrets",
                &format_args!("<{} room secret(s) redacted>", self.room_secrets.len()),
            )
            .finish()
    }
}

/// How often a long-running command re-checks River's pointer, before jitter.
///
/// A re-check is one GET of a fixed address. Five minutes bounds how long a
/// stream can keep listening to a retired generation after a re-key, at a cost
/// far below what the stream already spends.
const RECHECK_INTERVAL: Duration = Duration::from_secs(300);

/// [`RECHECK_INTERVAL`] with ±20% jitter.
///
/// A re-key makes every running stream exit around the same time, and their
/// supervisors restart them together. Without jitter they would then stay in
/// lockstep, re-checking — and after the next re-key, restarting — as one burst.
fn recheck_delay() -> Duration {
    let factor = 0.8 + rand::Rng::gen::<f64>(&mut rand::thread_rng()) * 0.4;
    RECHECK_INTERVAL.mul_f64(factor)
}

pub struct ApiClient {
    web_api: Arc<Mutex<WebApi>>,
    #[allow(dead_code)]
    config: Config,
    storage: Storage,
    /// River's room-contract generation for this run, resolved from the pointer
    /// record on first use and reused thereafter.
    ///
    /// Lazy rather than resolved in [`ApiClient::new`] so a command that opens a
    /// connection but never touches a room key pays nothing, and so the one GET
    /// happens where its failure can be reported against the operation that
    /// needed it.
    room_anchor: tokio::sync::OnceCell<RoomAnchor>,
    /// The highest anti-rollback floor this process has verified. Consulted on
    /// every resolution alongside the one on disk; see
    /// `crate::pointer::highest_floor`. A `std::sync::Mutex` held only for a copy
    /// or an assignment, never across an await.
    pointer_floor: std::sync::Mutex<Option<PointerFloor>>,
}

impl ApiClient {
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Send one resolver request (a GET or a PUT, by construction) and wait for its answer
    /// through the shared waiter.
    ///
    /// For callers outside this file (the short-handle resolver, `crate::shortkey`) that
    /// build their own request and classifier but must not read the multiplexed connection
    /// themselves: `classify` has the same three outcomes as in [`await_response`].
    pub(crate) async fn send_and_await<T>(
        &self,
        request: crate::shortkey::ResolverRequest,
        timeout: Duration,
        awaiting: &str,
        classify: impl FnMut(&HostResponse) -> Option<Result<T>>,
    ) -> Result<T> {
        let mut web_api = self.web_api.lock().await;
        web_api
            .send(ClientRequest::ContractOp(request.into_request()))
            .await
            .map_err(|e| anyhow!("Failed to send the {awaiting} request: {e}"))?;
        await_response(&mut web_api, timeout, awaiting, classify).await
    }

    pub async fn new(node_url: &str, config: Config, config_dir: Option<&str>) -> Result<Self> {
        Self::new_with_signing_key_override(node_url, config, config_dir, None).await
    }

    /// Construct an [`ApiClient`] with an optional in-memory signing-key
    /// override. The override is propagated to [`Storage`] so every
    /// `get_room` resolves the signing key from the override rather than
    /// the per-room `signing_key_bytes`. See [`Storage::signing_key_override`]
    /// for the motivating scenario.
    pub async fn new_with_signing_key_override(
        node_url: &str,
        config: Config,
        config_dir: Option<&str>,
        signing_key_override: Option<SigningKey>,
    ) -> Result<Self> {
        // Use the URL as provided - it should already be in the correct format
        info!("Connecting to Freenet node at: {}", node_url);

        // Connect using tokio-tungstenite
        let (ws_stream, _) = connect_async(node_url)
            .await
            .map_err(|e| anyhow!("Failed to connect to WebSocket: {}", e))?;

        info!("WebSocket connected successfully");

        // Create WebApi instance
        let web_api = WebApi::start(ws_stream);

        let storage = Storage::new_with_override(config_dir, signing_key_override)?;

        Ok(Self {
            web_api: Arc::new(Mutex::new(web_api)),
            config,
            storage,
            room_anchor: tokio::sync::OnceCell::new(),
            pointer_floor: std::sync::Mutex::new(None),
        })
    }

    fn remembered_floor(&self) -> Option<PointerFloor> {
        *self
            .pointer_floor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn remember_floor(&self, floor: PointerFloor) {
        *self
            .pointer_floor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(floor);
    }

    /// River's room-contract generation for this run, resolved once.
    ///
    /// Resolution is one GET of a fixed address, so the cost is a single short
    /// round trip per riverctl invocation that touches a room.
    pub async fn room_anchor(&self) -> Result<&RoomAnchor> {
        self.room_anchor
            .get_or_try_init(|| self.resolve_room_anchor())
            .await
    }

    /// Resolve River's room-contract pointer, persist the anti-rollback floor,
    /// and announce anything the user needs to know.
    async fn resolve_room_anchor(&self) -> Result<RoomAnchor> {
        let anchor = self.resolve_pointer().await?;

        // Once per run, on stderr, so it is visible in a pipeline whose stdout
        // is being parsed. Repeating it per derived key would train users to
        // ignore it.
        if let Some(advisory) = anchor.advisory() {
            eprintln!("{advisory}");
        }
        info!(
            "Room-contract generation for this run: {} ({:?}, {:?})",
            crate::pointer::code_hash_b58(anchor.code_hash()),
            anchor.generation(),
            anchor.source(),
        );

        // Let the local room cache regenerate its keys against the same
        // generation the network paths use, instead of against the bundled WASM.
        self.storage.set_room_code_hash(*anchor.code_hash());
        Ok(anchor)
    }

    /// Resolve the pointer and persist the anti-rollback floor, WITHOUT
    /// announcing the result or installing it.
    ///
    /// Split from [`Self::resolve_room_anchor`] for the periodic re-check a
    /// long-running command makes: that re-check only needs to know whether the
    /// generation moved. Announcing would reprint the same advisory every few
    /// minutes, and installing is pointless because a moved generation ends the
    /// process (see [`crate::pointer::Recheck`]). Advancing the floor, on the other
    /// hand, is exactly as correct mid-run as at startup.
    async fn resolve_pointer(&self) -> Result<RoomAnchor> {
        let bundled = bundled_room_code_hash();
        let author_vk = river_author_vk()?;
        let key = floor_key(&author_vk, ROOM_CONTRACT_APP_ID);

        // A floor that will not rebuild is an ERROR, never a reset. See
        // `StoredFloor::to_floor`: `never_resolved` is the one state that
        // re-enables the build-time key, so "recovering" into it is the
        // downgrade the floor exists to prevent.
        let on_disk = match self.storage.load_pointer_floor(&key)? {
            Some(stored) => stored.to_floor().with_context(|| {
                crate::pointer::floor_corruption_hint(self.storage.pointer_floors_path())
            })?,
            None => PointerFloor::never_resolved(),
        };
        // Whichever is higher: the disk's floor, or the highest this process has
        // already verified. They differ when a save failed — exactly when relying
        // on the disk alone would let a periodic re-check accept an older signed
        // record — or when another riverctl has written the disk since. See
        // `crate::pointer::highest_floor`.
        let floor = crate::pointer::highest_floor(self.remembered_floor(), on_disk);

        let mut io = NodePointerIo {
            web_api: &self.web_api,
        };
        let report =
            match resolve_app_pointer(&mut io, &author_vk, ROOM_CONTRACT_APP_ID, floor).await {
                Ok(outcome) => ResolveReport::Outcome(outcome),
                // `NodePointerIo` never returns `Err`, so only the pointer-side
                // error (a malformed or unverifiable record) can land here.
                Err(e) => ResolveReport::Failed(e.to_string()),
            };

        // Persist the floor BEFORE acting on the outcome, and specifically
        // including a withdrawal: `anchor_from_report` refuses on a withdrawal,
        // and returning early without persisting would leave the floor at the
        // pre-withdrawal version, so any peer could then serve a genuine
        // pre-withdrawal record and resurrect the retired code.
        if let ResolveReport::Outcome(outcome) = &report {
            if let Some(next) = outcome.next_floor() {
                // Remembered regardless of whether the save below lands: this is
                // the anti-rollback guarantee for the rest of the run when it
                // does not.
                self.remember_floor(next);
                if let Err(e) = self
                    .storage
                    .save_pointer_floor(&key, StoredFloor::from_floor(&next))
                {
                    // Best-effort: failing to persist costs anti-rollback
                    // protection on the NEXT run, but the record verified on
                    // THIS one, so refusing the operation would be worse.
                    warn!("Could not persist the pointer anti-rollback floor: {e}");
                }
            }
        }

        anchor_from_report(&report, &floor, bundled)
    }

    /// Re-check River's pointer against the generation this run started with.
    ///
    /// For long-running commands. See [`crate::pointer::Recheck`] for why the
    /// response to a re-key is to exit and be restarted rather than to follow it
    /// in place.
    pub async fn recheck_room_anchor(&self) -> Result<crate::pointer::Recheck> {
        let in_force = self.room_anchor().await?.clone();
        let fresh = self.resolve_pointer().await?;
        Ok(crate::pointer::recheck(&in_force, &fresh))
    }

    /// Turn a re-check into what a stream loop does next.
    ///
    /// `Err` ends the stream: either River's pointer moved
    /// ([`crate::error::RoomContractRekeyed`], exit status 75, restart me), or the
    /// re-check itself failed. The second is not a timeout — an unreachable
    /// pointer comes back as an unverified anchor, not an error — so what reaches
    /// here is a corrupt or unreadable anti-rollback floor, or a signed withdrawal.
    /// A fresh process would refuse those at startup too, so ending the stream as
    /// an ordinary failure (status 1) is the honest report.
    fn act_on_recheck(result: Result<crate::pointer::Recheck>) -> Result<()> {
        use crate::pointer::{code_hash_b58, Recheck};
        match result? {
            Recheck::Unchanged => Ok(()),
            Recheck::Moved { from, to } => Err(crate::error::RoomContractRekeyed {
                from: code_hash_b58(&from),
                to: code_hash_b58(&to),
            }
            .into()),
        }
    }

    /// The room-contract key for `owner_vk` under this run's resolved
    /// generation, refusing when `intent` is not something this binary can
    /// honestly do against that generation.
    ///
    /// **This is the choke point.** Deriving a room key from
    /// [`ROOM_CONTRACT_WASM`] anywhere else re-introduces the stale-anchor bug;
    /// `room_keys_for_the_network_are_derived_only_through_the_anchor` pins that.
    pub async fn contract_key_for(
        &self,
        owner_vk: &VerifyingKey,
        intent: KeyIntent,
    ) -> Result<ContractKey> {
        let anchor = self.room_anchor().await?;
        anchor.authorize(intent)?;
        Ok(anchor.contract_key(owner_vk))
    }

    pub async fn create_room(
        &self,
        name: String,
        nickname: String,
        private: bool,
    ) -> Result<(VerifyingKey, ContractKey)> {
        info!(
            "Creating {} room: {}",
            if private { "private" } else { "public" },
            name
        );
        // Publishing the room contract means PUTting the bytes this binary
        // bundles, which is only honest when River's pointer record agrees that
        // those bytes are the current generation.
        self.room_anchor()
            .await?
            .authorize(KeyIntent::PublishCode)?;

        // Generate signing key for the room owner
        let signing_key =
            SigningKey::from_bytes(&rand::Rng::gen::<[u8; 32]>(&mut rand::thread_rng()));
        let owner_vk = signing_key.verifying_key();
        // The room's first configuration and the creator's nickname must
        // pass the checks the room applies (freenet/river#703).
        if let Some(reason) = river_core::room_state::configuration::new_room_refusal(
            &ChatRoomParametersV1 { owner: owner_vk },
            &name,
            &nickname,
        ) {
            return Err(anyhow!("Cannot create the room: {reason}"));
        }

        // Build the initial room state (owner config + member_info), plus the v0
        // secret for a private room. Extracted as a pure helper so the
        // private-room creation crypto is unit-testable without a live node.
        let (room_state, room_secret) =
            build_new_room_state(&signing_key, &name, &nickname, private);

        // Persist the v0 secret locally (as an invitation secret) so the CLI can
        // decrypt this room's own content immediately, without a round-trip to
        // re-fetch and decrypt the owner blob.
        let created_invitation_secrets: HashMap<u32, [u8; 32]> = match room_secret {
            Some(secret) => HashMap::from([(0u32, secret)]),
            None => HashMap::new(),
        };

        // Generate contract key using ciborium for serialization (matching UI code)
        let parameters = ChatRoomParametersV1 { owner: owner_vk };
        let params_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&parameters, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize parameters: {}", e))?;
            buf
        };

        // bundled-wasm-ok: this path PUTs the contract's real bytes, and riverctl
        // only has the ones it bundles. Gated above on `KeyIntent::PublishCode`,
        // which refuses unless River's pointer record agrees these bytes are the
        // current generation.
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        // Use the full ContractKey constructor that includes the code hash
        let contract_key = ContractKey::from_params_and_code(
            Parameters::from(params_bytes.clone()),
            &contract_code,
        );

        // Create contract container
        let contract_container = ContractContainer::from(ContractWasmAPIVersion::V1(
            WrappedContract::new(Arc::new(contract_code), Parameters::from(params_bytes)),
        ));

        // Create wrapped state using ciborium
        // Normalized: `validate_state` accepts only states cleanup leaves
        // unchanged.
        let room_state = room_state
            .normalized(&parameters)
            .map_err(|e| anyhow!("Failed to normalize room state: {e}"))?;
        let state_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&room_state, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize room state: {}", e))?;
            buf
        };
        let wrapped_state = WrappedState::new(state_bytes);

        // Create PUT request - subscribe: true so we receive updates to our own room
        let put_request = ContractRequest::Put {
            contract: contract_container,
            state: wrapped_state,
            related_contracts: Default::default(),
            subscribe: true,
            blocking_subscribe: false,
        };

        let client_request = ClientRequest::ContractOp(put_request);

        // Send request
        let mut web_api = self.web_api.lock().await;
        web_api
            .send(client_request)
            .await
            .map_err(|e| anyhow!("Failed to send PUT request: {}", e))?;

        // Wait for response with a more generous timeout to handle network delays
        let response =
            match tokio::time::timeout(std::time::Duration::from_secs(60), web_api.recv()).await {
                Ok(result) => result.map_err(|e| anyhow!("Failed to receive response: {}", e))?,
                Err(_) => return Err(anyhow!("Timeout waiting for PUT response after 60 seconds")),
            };

        match response {
            HostResponse::ContractResponse(contract_response) => {
                match contract_response {
                    ContractResponse::PutResponse { key } => {
                        info!("Room created successfully with contract key: {}", key.id());

                        // Verify the key matches what we expected
                        if key != contract_key {
                            return Err(anyhow!(
                                "Contract key mismatch: expected {}, got {}",
                                contract_key.id(),
                                key.id()
                            ));
                        }

                        // Store room info persistently (with the v0 secret for a
                        // private room so we can decrypt our own room immediately)
                        self.storage.add_room_with_invitation_secrets(
                            &owner_vk,
                            &signing_key,
                            room_state,
                            &contract_key,
                            created_invitation_secrets,
                        )?;

                        Ok((owner_vk, contract_key))
                    }
                    ContractResponse::UpdateNotification { key, .. } => {
                        // When subscribing on PUT, we may receive an UpdateNotification first
                        // This indicates the PUT succeeded and we're now subscribed
                        info!(
                            "Room created (received subscription update) with contract key: {}",
                            key.id()
                        );

                        // Verify the key matches what we expected
                        if key != contract_key {
                            return Err(anyhow!(
                                "Contract key mismatch: expected {}, got {}",
                                contract_key.id(),
                                key.id()
                            ));
                        }

                        // Store room info persistently (with the v0 secret for a
                        // private room so we can decrypt our own room immediately)
                        self.storage.add_room_with_invitation_secrets(
                            &owner_vk,
                            &signing_key,
                            room_state,
                            &contract_key,
                            created_invitation_secrets,
                        )?;

                        Ok((owner_vk, contract_key))
                    }
                    other => Err(anyhow!(
                        "Unexpected contract response type for PUT request: {:?}",
                        other
                    )),
                }
            }
            HostResponse::Ok => {
                // Some versions might return Ok for successful operations
                info!(
                    "Room created (Ok response) with contract key: {}",
                    contract_key.id()
                );

                // Store room info persistently
                self.storage
                    .add_room(&owner_vk, &signing_key, room_state, &contract_key)?;

                Ok((owner_vk, contract_key))
            }
            _ => Err(anyhow!("Unexpected response type: {:?}", response)),
        }
    }

    /// Republish a room contract to the network
    ///
    /// This re-PUTs the contract with its current state, making this node seed it again.
    /// Use this when the contract exists locally but isn't being served on the network.
    pub async fn republish_room(&self, room_owner_key: &VerifyingKey) -> Result<()> {
        info!(
            "Republishing room owned by: {}",
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );
        // Publishing the room contract means PUTting the bytes this binary
        // bundles, which is only honest when River's pointer record agrees that
        // those bytes are the current generation.
        self.room_anchor()
            .await?
            .authorize(KeyIntent::PublishCode)?;

        // Get the room state from local storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found in local storage. Cannot republish without local state.")
        })?;
        let (_signing_key, room_state, _contract_key_str) = room_data;

        // Create parameters
        let parameters = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        let params_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&parameters, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize parameters: {}", e))?;
            buf
        };

        // bundled-wasm-ok: this path PUTs the contract's real bytes, and riverctl
        // only has the ones it bundles. Gated above on `KeyIntent::PublishCode`,
        // which refuses unless River's pointer record agrees these bytes are the
        // current generation.
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        let contract_key = ContractKey::from_params_and_code(
            Parameters::from(params_bytes.clone()),
            &contract_code,
        );

        // Create contract container
        let contract_container = ContractContainer::from(ContractWasmAPIVersion::V1(
            WrappedContract::new(Arc::new(contract_code), Parameters::from(params_bytes)),
        ));

        // Serialize state. Strip any forward upgrade pointer before this FORWARD
        // PUT onto the current bundled key: `republish` PUTs locally-stored
        // state (which may carry an absorbed backward pointer) directly, without
        // going through `ensure_room_migrated`, so it is another poisoning
        // choke point (freenet/river#427 P2-3).
        let room_state = strip_upgrade_pointer_for_forward_put(&room_state);
        // Normalized: `validate_state` accepts only states cleanup leaves
        // unchanged, and a stored snapshot need not be one.
        let room_state = room_state
            .normalized(&ChatRoomParametersV1 {
                owner: *room_owner_key,
            })
            .map_err(|e| anyhow!("Failed to normalize room state: {e}"))?;
        let state_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&room_state, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize room state: {}", e))?;
            buf
        };
        let wrapped_state = WrappedState::new(state_bytes);

        // Create PUT request with subscribe=true to start seeding
        let put_request = ContractRequest::Put {
            contract: contract_container,
            state: wrapped_state,
            related_contracts: Default::default(),
            subscribe: true,
            blocking_subscribe: false,
        };

        let client_request = ClientRequest::ContractOp(put_request);

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(client_request)
            .await
            .map_err(|e| anyhow!("Failed to send PUT request: {}", e))?;

        // A `PutResponse` for another key used to be a hard error here. It is
        // now stepped over like any other response that is not ours, for the
        // same reason: on a multiplexed connection it belongs to somebody
        // else's request, and the answer to ours may still be behind it.
        let ack = await_response(
            &mut web_api,
            PUT_RESPONSE_TIMEOUT,
            "PUT response",
            |response| match classify_put_response(&contract_key, response) {
                PutAck::NotYet => None,
                answered => Some(Ok(answered)),
            },
        )
        .await?;
        match ack {
            PutAck::Stored => info!(
                "Room republished successfully with contract key: {}",
                contract_key.id()
            ),
            PutAck::Merged => {
                info!("Room republished successfully (merged into the existing contract)")
            }
            PutAck::Acknowledged => info!("Room republished successfully (Ok response)"),
            // Not reachable: the closure above maps `NotYet` to `None`, which
            // keeps the waiter waiting. Reported rather than `unreachable!`,
            // because the two are only consistent by inspection and a panic is
            // a poor way to find that out in a user's terminal.
            PutAck::NotYet => {
                return Err(anyhow!(
                    "internal error: the PUT waiter answered `NotYet`, so its \
                     classifier and this match disagree about what counts as an \
                     answer"
                ))
            }
        }
        Ok(())
    }

    /// Prepare a freshly-fetched `room_state` for **display** in a private
    /// room: collect the local member's decryption secrets and, in place,
    /// rebuild the message `actions_state` (edits/deletes/reactions) from the
    /// decrypted private action messages. Returns the secrets map so the caller
    /// can decrypt message *bodies* at render time via
    /// [`message_display_text_with_secrets`] / [`reply_context_display_with_secrets`].
    ///
    /// Returns an empty map (and leaves `room_state` untouched) for a public
    /// room or a room not in local storage — a non-member cannot decrypt, and
    /// the display path then behaves exactly as the pre-existing public-only
    /// path. Secret collection needs the fetched `room_state` (it decrypts the
    /// owner-signed `encrypted_secrets` blobs), so this is called per fetch.
    pub(crate) fn room_display_secrets(
        &self,
        room_owner_key: &VerifyingKey,
        room_state: &mut ChatRoomStateV1,
    ) -> HashMap<u32, [u8; 32]> {
        use river_core::room_state::privacy::PrivacyMode;

        if room_state.configuration.configuration.privacy_mode != PrivacyMode::Private {
            return HashMap::new();
        }
        // The signing key of the identity we joined this room as, from local
        // storage. Absent → we are not a stored member → we cannot decrypt.
        let Some((self_sk, _, _)) = self.storage.get_room(room_owner_key).ok().flatten() else {
            return HashMap::new();
        };
        let invitation_secrets = self
            .storage
            .get_invitation_secrets(room_owner_key)
            .unwrap_or_default();
        let secrets = crate::private_room::collect_secrets_for_room(
            room_state,
            room_owner_key,
            &self_sk,
            &invitation_secrets,
        );
        rebuild_private_actions_state(room_state, &secrets);
        secrets
    }

    pub async fn get_room(
        &self,
        room_owner_key: &VerifyingKey,
        subscribe: bool,
    ) -> Result<ChatRoomStateV1> {
        // Ensure room is migrated to the current contract version before any GET.
        // This handles the case where bundled WASM changed (e.g., after a release)
        // and no other client has migrated the state to the new contract key yet.
        let contract_key = self.ensure_room_migrated(room_owner_key).await?;
        info!("Getting room state for contract: {}", contract_key.id());

        // Fetch the room state, recovering it across older contract-WASM
        // generations if the current contract has no state (freenet/river#292).
        let (room_state, found_id) = self
            .fetch_room_state_with_recovery(room_owner_key, *contract_key.id())
            .await?;

        info!(
            "Retrieved room state with {} messages",
            room_state.recent_messages.messages.len()
        );

        if subscribe {
            // Only ever subscribe to the CURRENT generation. `follow_upgrade_chain`
            // and `fetch_room_state_with_recovery` already resolve `found_id` to
            // the current key, but gate it explicitly so a future change can never
            // subscribe to a stale/older generation reached via an upgrade pointer
            // (freenet/river#427).
            let current_id = *contract_key.id();
            if found_id == current_id {
                self.subscribe_to_contract(found_id).await?;
            } else {
                warn!(
                    "Refusing to subscribe to resolved generation {found_id}: it is not the \
                     current contract {current_id} — subscribing only to the current \
                     generation (freenet/river#427)"
                );
                self.subscribe_to_contract(current_id).await?;
            }
        }

        // Self-heal the "Unknown member" condition (issue freenet/river#304):
        // if this member is in `members` but absent from `member_info`, they
        // render as "Unknown" to every other peer. This is the CLI counterpart
        // of the UI's GET-path `build_member_info_heal` trigger. Best-effort —
        // a heal failure must not fail the read/send command that fetched the
        // state, so on error we warn and fall back to the un-healed state.
        //
        // CRUCIAL: we REBIND `room_state` to the healed state the heal returns,
        // so callers (`send_message`, read commands, etc.) operate on the
        // repaired state. Otherwise a follow-up delta would be applied to the
        // pre-heal state and written back, dropping the just-healed entry
        // locally (Codex review on PR #358).
        let room_state = match self.heal_member_info(room_owner_key, room_state).await {
            Ok(healed) => healed,
            Err(err) => {
                let (unhealed, e) = *err;
                warn!("member_info self-heal (issue #304) did not complete: {e}");
                unhealed
            }
        };
        // A DM purge this client signed that the room's winning envelope
        // omits is re-signed and published (best-effort, like the heal above).
        let room_state = self.heal_own_purges(room_owner_key, room_state).await;

        Ok(room_state)
    }

    /// Re-publish a DM purge this client signed that `state`'s winning purge
    /// envelope omits ([`heal_own_purges_in`], publishing with `send_delta`).
    async fn heal_own_purges(
        &self,
        room_owner_key: &VerifyingKey,
        state: ChatRoomStateV1,
    ) -> ChatRoomStateV1 {
        heal_own_purges_in(&self.storage, room_owner_key, state, |delta| {
            self.send_delta(room_owner_key, delta)
        })
        .await
    }

    /// Repair the current member's own `member_info` record when the room's
    /// copy is missing or incomplete (issue freenet/river#304; the repairs are
    /// listed at [`crate::private_room::build_member_info_heal`]): publish a
    /// standalone `member_info`-only UPDATE, fold the same entry into the
    /// locally-stored state, AND return the healed state so the caller operates
    /// on the repaired copy.
    ///
    /// The CLI counterpart of the UI's `RoomData::build_member_info_heal`
    /// (`ui/src/room_data.rs`), driven from the same place: every GET of an
    /// existing room (see [`Self::get_room`]). The heal-decision logic lives in
    /// the pure [`crate::private_room::build_member_info_heal`] so it is
    /// unit-testable without a node; this method owns the storage lookup and
    /// the network publish.
    ///
    /// Takes `state` by value and returns it (possibly healed). Returns the
    /// state UNCHANGED when there is nothing to heal — the record needs no
    /// repair, a non-owner is not in the room or the update would prune them, is
    /// a private-room member with no secret yet available to seal their nickname
    /// (in which case the heal defers rather than leak a plaintext nickname; a
    /// later GET retries once the secret has arrived), the room has no local
    /// credentials, or an active signing-key override selects a different
    /// identity than the stored one. On the success path the returned state
    /// already carries the healed `member_info` entry.
    ///
    /// On error returns `Err(Box::new((state, error)))` — handing the original state back
    /// so the caller can still use it (the heal is best-effort). A network-send
    /// failure is NOT an error here: the local state was already repaired and
    /// stored, so it is logged and the healed state is returned as `Ok`.
    async fn heal_member_info(
        &self,
        room_owner_key: &VerifyingKey,
        state: ChatRoomStateV1,
    ) -> std::result::Result<ChatRoomStateV1, Box<(ChatRoomStateV1, anyhow::Error)>> {
        // Load this room's stored identity + nickname + invitation secrets.
        // If the room isn't stored locally we have nothing to heal with.
        let storage = match self.storage.load_rooms() {
            Ok(s) => s,
            Err(e) => return Err(Box::new((state, e))),
        };
        let key_str = bs58::encode(room_owner_key.as_bytes()).into_string();
        let Some(info) = storage.rooms.get(&key_str) else {
            return Ok(state);
        };
        let signing_key = self.storage.resolve_signing_key(&info.signing_key_bytes);
        let self_nickname = info.self_nickname.clone();
        let invitation_secrets = info.invitation_secrets.clone();

        // The persisted `self_nickname` and `invitation_secrets` belong to the
        // room's STORED identity (`info.signing_key_bytes`). When a
        // `--signing-key-file` / `RIVER_SIGNING_KEY_FILE` override selects a
        // DIFFERENT identity, those fields are not this member's — healing with
        // them would republish another member's nickname / private metadata
        // under the override key (Codex review on PR #358). We have no nickname
        // or secrets for the override identity, so skip the heal in that case.
        // (No override, or an override that matches the stored key, is fine.)
        if signing_key.to_bytes() != info.signing_key_bytes {
            debug!(
                "member_info self-heal (issue #304): skipping for room {key_str} — \
                 active signing-key override does not match the stored identity, so \
                 the persisted nickname/secrets are not this member's"
            );
            return Ok(state);
        }

        let Some(authorized_info) = crate::private_room::build_member_info_heal(
            &state,
            &signing_key,
            room_owner_key,
            &invitation_secrets,
            self_nickname.as_deref(),
        ) else {
            return Ok(state);
        };

        info!(
            "member_info self-heal (issue #304): republishing member_info for self in room {key_str} \
             (the room's copy was missing or incomplete)"
        );

        // `build_member_info_heal` only returns `Some` for a member who SURVIVES
        // `post_apply_cleanup` (it simulates the cleanup and defers otherwise),
        // so both the network publish and the local fold below are safe from the
        // "heal prunes the member it is repairing" trap (Codex review on PR
        // #358): the standalone `member_info`-only UPDATE carries no
        // `MembersDelta`, and the member is anchored, so neither the network's
        // nor a local cleanup would drop them.
        //
        // We still fold the entry into the local `member_info` sub-state DIRECTLY
        // rather than via a full-state `ChatRoomStateV1::apply_delta`: the entry
        // is already validated (self-signed, length-clamped; contract acceptance
        // pinned by `heal_output_is_accepted_by_member_info_apply_delta`), so a
        // direct insert is correct and avoids re-running cleanup locally for no
        // reason.
        let mut healed_state = state.clone();
        healed_state
            .member_info
            .member_info
            .push(authorized_info.clone());
        healed_state
            .member_info
            .member_info
            .sort_by_key(|i| i.member_info.member_id);
        if let Err(e) = self
            .storage
            .update_room_state(room_owner_key, healed_state.clone())
        {
            return Err(Box::new((state, e)));
        }

        // The network publish is best-effort: the local state is already
        // repaired and stored, so a send failure must not discard the healed
        // state the caller will operate on. Log and return the healed state.
        let delta = ChatRoomStateV1Delta {
            member_info: Some(vec![authorized_info]),
            ..Default::default()
        };
        if let Err(e) = self.send_delta(room_owner_key, delta).await {
            warn!(
                "member_info self-heal (issue #304): local state repaired and stored, \
                 but publishing the member_info UPDATE failed (a later GET will retry): {e}"
            );
        }

        Ok(healed_state)
    }

    /// Fetch a room's state, recovering it across contract-WASM generations.
    ///
    /// The room contract key is `BLAKE3(room_contract.wasm, params)`, so every
    /// WASM upgrade moves the key. A room dormant across one or more upgrades
    /// has its live state stranded under an older-generation key. This:
    ///   1. GETs the current contract (walking any upgrade-pointer chain forward);
    ///   2. if that yields nothing, probes every known previous generation
    ///      newest-to-oldest until one returns state;
    ///   3. migrates a recovered state forward onto the current contract so the
    ///      room is no longer stranded.
    ///
    /// Returns the recovered state and the contract instance it should be
    /// subscribed to.
    async fn fetch_room_state_with_recovery(
        &self,
        room_owner_key: &VerifyingKey,
        current_id: ContractInstanceId,
    ) -> Result<(ChatRoomStateV1, ContractInstanceId)> {
        // 1. Current generation (plus any forward upgrade-pointer chain).
        if let Some((state, id)) = self
            .try_fetch_room(room_owner_key, current_id, CURRENT_GET_TIMEOUT)
            .await
        {
            return Ok((state, id));
        }

        // 2. Backward search across previous contract generations, driven by
        //    freenet_migrate's sans-IO decision driver. Candidates are newest
        //    first BY CONSTRUCTION, so `assume_ordered` is sound;
        //    `NewestFirstWins` stops at the first real generation, which is the
        //    anti-rollback guarantee.
        //
        //    The candidate list is ANCHORED ON THE RESOLVED GENERATION, not on
        //    the bundled one. That is the whole point of resolving: "older than
        //    where the room is" is only meaningful relative to where the room
        //    actually is. Anchored at the bundled generation instead, a riverctl
        //    that River has moved past searches a set that cannot contain the
        //    live room, and can surface an ancient copy and republish it onto a
        //    retired key.
        let candidate_ids = match probe_plan(room_owner_key, self.room_anchor().await?) {
            ProbePlan::Probe(ids) => ids,
            ProbePlan::Refuse(message) => return Err(anyhow!(message)),
        };
        let legacy_count = candidate_ids.len();
        info!(
            "Room not present on current contract {current_id}; probing {legacy_count} previous \
             contract generation(s)"
        );

        // The raw driver (not the crate's `migrate_contract` pump) fits riverctl
        // best: `migrate_contract` consumes a `ContractLineageEntry` lineage,
        // but riverctl only has newest-first `ContractKey`s from
        // `river_core::migration`, and feeding the raw driver avoids fabricating
        // lineage values just to satisfy that signature. The pump below is the
        // same trivial loop `migrate_contract` runs.
        let mut driver = new_probe_driver(
            RiverCliProbeOps {
                owner_vk: *room_owner_key,
            },
            // The CLI never merges device-local state and never seeds it, so the
            // local snapshot is an empty default: `merge_with_local` returns the
            // recovered state verbatim, and exhaustion maps to the not-found
            // error below rather than PUTting anything.
            ChatRoomStateV1::default(),
            candidate_ids,
        );

        // Trivial pump: one awaitable GET (with its forward chain-walk) per
        // candidate. `probe_legacy_bytes` is the I/O adapter — it returns the
        // resolved raw bytes (Ok(None) => a miss => the driver advances); the
        // driver owns the decode + is_real classification.
        // Loop while the driver hands out GETs; it yields `Step::Done` (exiting
        // the loop) once a generation is recovered or all are exhausted.
        let mut probes_run = 0usize;
        while let Step::Get(id) = driver.next_action() {
            probes_run += 1;
            match self.probe_legacy_bytes(room_owner_key, id).await {
                Some(bytes) => driver.on_response(id, &bytes),
                // `on_unknown`, never `on_absent`: this adapter cannot tell an
                // answered "no state here" from a timeout, a send failure or an
                // undecodable body. `try_get_state` collapses all of them to
                // `None`. Absence is the only answer that may seal a generation
                // as empty, so claiming it here would seal a predecessor that
                // was merely slow. (freenet-migrate#19; `on_timeout` is its
                // deprecated alias for exactly this call.)
                None => driver.on_unknown(id),
            }
        }

        // Pure outcome->result mapping (unit-tested): Recovered => the state +
        // whether to migrate forward; every non-Recovered outcome => the
        // not-found Err (the CLI never seeds).
        let (merged, resolved_id, migrate_forward) =
            resolve_legacy_recovery_outcome(driver.take_outcome(), current_id, legacy_count)?;
        info!(
            "Recovered room from a previous contract generation (probe {probes_run}/{legacy_count})"
        );
        // Migrate the recovered state forward onto the current contract so the
        // room is no longer stranded on an old generation. The current contract
        // was just confirmed empty/absent, so this creates it; the room
        // contract's CRDT merge keeps a concurrent migrator's write safe.
        if migrate_forward {
            match self.put_room_state(room_owner_key, &merged).await {
                Ok(()) => {
                    info!("Migrated recovered room forward onto current contract {current_id}")
                }
                Err(e) => {
                    warn!("Could not migrate recovered room forward (returning it anyway): {e}")
                }
            }
        }
        Ok((merged, resolved_id))
    }

    /// Probe one legacy generation for the decision driver: GET it (with the
    /// legacy timeout), walk any forward `OptionalUpgradeV1` pointer chain, and
    /// return the resolved state's raw bytes for the driver to classify. `None`
    /// = timeout / absent / empty / undecodable (a miss — the driver advances).
    ///
    /// This is `try_fetch_room` restructured to hand the driver RAW BYTES
    /// instead of a decoded state, so the driver owns the decode + is_real
    /// classification (`RiverCliProbeOps`). The chain-walk still happens here in
    /// the I/O adapter — the driver only replaces the newest-first legacy loop.
    async fn probe_legacy_bytes(
        &self,
        room_owner_key: &VerifyingKey,
        id: ContractInstanceId,
    ) -> Option<Vec<u8>> {
        let (state, _base_id) = self
            .try_fetch_room(room_owner_key, id, LEGACY_PROBE_TIMEOUT)
            .await?;
        // Re-serialize the chain-walk-resolved state so the driver decodes and
        // classifies it (a cheap round-trip; recovery is a rare CLI path). The
        // round-trip tests encode via this SAME `encode_probe_state`.
        encode_probe_state(&state)
    }

    /// GET a room state from `id`, then walk any `OptionalUpgradeV1` pointer
    /// chain forward to the newest generation that still has state. Returns
    /// `None` if `id` has no usable state.
    async fn try_fetch_room(
        &self,
        room_owner_key: &VerifyingKey,
        id: ContractInstanceId,
        timeout: Duration,
    ) -> Option<(ChatRoomStateV1, ContractInstanceId)> {
        let state = self.try_get_state(room_owner_key, id, timeout).await?;
        Some(self.follow_upgrade_chain(room_owner_key, state, id).await)
    }

    /// GET a `ChatRoomStateV1` from a contract instance, returning `None` for an
    /// absent contract, a timeout, an empty/default state, or a state whose
    /// bytes do not deserialize (an incompatible older generation).
    ///
    /// "No usable state" is defined as a `configuration` whose signature does
    /// not verify against `owner_vk` — the same predicate the UI uses
    /// (`RoomData::is_awaiting_initial_sync`). A real room always carries an
    /// owner-signed configuration; an absent or never-initialised contract
    /// does not.
    async fn try_get_state(
        &self,
        owner_vk: &VerifyingKey,
        id: ContractInstanceId,
        timeout: Duration,
    ) -> Option<ChatRoomStateV1> {
        let get_request = ContractRequest::Get {
            key: id,
            // Request the contract code: a legacy generation's contract may not
            // be cached on this node, and asking for the code lets the GET
            // resolve / cache it rather than failing. The pre-recovery
            // `get_room` used `true`; the recovery probes need the same.
            return_contract_code: true,
            subscribe: false,
            blocking_subscribe: false,
        };
        let mut web_api = self.web_api.lock().await;
        if web_api
            .send(ClientRequest::ContractOp(get_request))
            .await
            .is_err()
        {
            return None;
        }
        let recv = tokio::time::timeout(timeout, web_api.recv()).await;
        drop(web_api);
        match recv {
            Ok(Ok(HostResponse::ContractResponse(ContractResponse::GetResponse {
                state, ..
            }))) => match ciborium::de::from_reader::<ChatRoomStateV1, _>(&state[..]) {
                Ok(mut room_state) => {
                    // A real room always carries an owner-signed configuration;
                    // an absent / never-initialised contract does not.
                    if room_state.configuration.verify_signature(owner_vk).is_err() {
                        return None;
                    }
                    room_state.recent_messages.rebuild_actions_state();
                    Some(room_state)
                }
                Err(e) => {
                    // A state that doesn't deserialize means a genuine
                    // backwards-compat break in an older generation's
                    // `ChatRoomStateV1` — surface it rather than hiding it.
                    warn!("State at {id} did not deserialize ({e}); skipping generation");
                    None
                }
            },
            _ => None,
        }
    }

    /// Follow an `OptionalUpgradeV1` pointer chain forward from `id`, hop by hop,
    /// until a state has no upgrade pointer or a hop's target has no state.
    /// Bounded by [`MAX_UPGRADE_HOPS`] and a visited-set so a cyclic or
    /// self-referential pointer cannot loop forever (freenet/river#292, Part 3).
    ///
    /// Two defences against the stale-backward-pointer bug (freenet/river#427):
    ///   * A pointer is followed only when its target is a genuine forward
    ///     upgrade — NOT the current bundled key and NOT any known legacy
    ///     generation for this owner (`known_keys`). A backward pointer planted
    ///     by migration poisoning (e.g. the current generation carrying a
    ///     pointer to an *older* one) is therefore never chased.
    ///   * When a genuine forward pointer IS followed, the target's state is
    ///     CRDT-**merged** into the authoritative base — mirroring the UI —
    ///     rather than REPLACING it, so a followed subset can never drop content
    ///     already present on the base.
    ///
    /// The returned `id` is always the input `id` (the base generation): like
    /// the UI, pointer-following is discovery-only, so we never return or
    /// subscribe to a non-base generation.
    async fn follow_upgrade_chain(
        &self,
        room_owner_key: &VerifyingKey,
        state: ChatRoomStateV1,
        id: ContractInstanceId,
    ) -> (ChatRoomStateV1, ContractInstanceId) {
        // Generations we already recognize for this owner: the current bundled
        // key plus every known legacy key. A pointer to any of these is
        // current-or-older and must not be followed (freenet/river#427).
        let mut known_keys: HashSet<ContractInstanceId> = HashSet::new();
        // The generation resolved from River's pointer record AND the bundled
        // one. Both are "current-or-older" for this owner: an upgrade pointer
        // aimed at either is not a forward hop, and following it can only
        // regress (freenet/river#427). When the two are the same key this is one
        // insert, as before.
        // Read the ALREADY-resolved anchor rather than re-resolving: every path
        // that reaches here went through `room_anchor()` first, so the value is
        // cached and this performs no I/O and can swallow no transport error.
        match self.room_anchor.get() {
            Some(anchor) => {
                known_keys.insert(*anchor.contract_key(room_owner_key).id());
            }
            // Unreachable today. Loud rather than silent, because the effect is a
            // SMALLER refuse-list, which means following an upgrade pointer we
            // would otherwise refuse (freenet/river#427) rather than failing.
            None => warn!(
                "Upgrade-pointer guard is running before the room-contract anchor was \
                 resolved; the resolved generation is missing from `known_keys`, so a \
                 pointer aimed at it would be followed (freenet/river#427)"
            ),
        }
        // bundled-wasm-ok: `known_keys` must recognise a pointer aimed at ANY
        // generation this binary knows, bundled included, so a backward pointer
        // planted by migration poisoning is never chased (freenet/river#427).
        // This set is never used to ADDRESS a contract.
        known_keys.insert(*self.owner_vk_to_contract_key(room_owner_key).id());
        for legacy_key in river_core::migration::legacy_contract_keys_for_owner(room_owner_key) {
            known_keys.insert(*legacy_key.id());
        }

        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };

        // The pure walk drives the cursor/merge/guard logic; this closure is the
        // only network-bound piece (the per-hop GET).
        walk_upgrade_chain(state, id, &known_keys, &params, |next| {
            Box::pin(self.try_get_state(room_owner_key, next, UPGRADE_HOP_TIMEOUT))
        })
        .await
    }

    /// PUT a room state onto the *current* room contract. Used to migrate a
    /// state recovered from an older generation forward (freenet/river#292).
    async fn put_room_state(
        &self,
        room_owner_key: &VerifyingKey,
        room_state: &ChatRoomStateV1,
    ) -> Result<()> {
        // Publishing the room contract means PUTting the bytes this binary
        // bundles, which is only honest when River's pointer record agrees that
        // those bytes are the current generation.
        self.room_anchor()
            .await?
            .authorize(KeyIntent::PublishCode)?;
        let parameters = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        let mut params_bytes = Vec::new();
        ciborium::ser::into_writer(&parameters, &mut params_bytes)
            .map_err(|e| anyhow!("Failed to serialize parameters: {e}"))?;
        // bundled-wasm-ok: this path PUTs the contract's real bytes, and riverctl
        // only has the ones it bundles. Gated above on `KeyIntent::PublishCode`,
        // which refuses unless River's pointer record agrees these bytes are the
        // current generation.
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        let contract_container = ContractContainer::from(ContractWasmAPIVersion::V1(
            WrappedContract::new(Arc::new(contract_code), Parameters::from(params_bytes)),
        ));
        // Strip any forward upgrade pointer before PUTting FORWARD onto the
        // current contract: carrying it forward poisons the current generation
        // with a pointer to an older one (freenet/river#427).
        let state_to_put = strip_upgrade_pointer_for_forward_put(room_state);
        // Normalized: `validate_state` accepts only states cleanup leaves
        // unchanged, and a recovered state need not be one.
        let state_to_put = state_to_put
            .normalized(&parameters)
            .map_err(|e| anyhow!("Failed to normalize room state: {e}"))?;
        let mut state_bytes = Vec::new();
        ciborium::ser::into_writer(&state_to_put, &mut state_bytes)
            .map_err(|e| anyhow!("Failed to serialize room state: {e}"))?;
        let put_request = ContractRequest::Put {
            contract: contract_container,
            state: WrappedState::new(state_bytes),
            related_contracts: Default::default(),
            subscribe: false,
            blocking_subscribe: false,
        };
        let mut web_api = self.web_api.lock().await;
        web_api
            .send(ClientRequest::ContractOp(put_request))
            .await
            .map_err(|e| anyhow!("Failed to send PUT: {e}"))?;
        match tokio::time::timeout(Duration::from_secs(60), web_api.recv()).await {
            Ok(Ok(HostResponse::ContractResponse(ContractResponse::PutResponse { .. })))
            | Ok(Ok(HostResponse::Ok))
            | Ok(Ok(HostResponse::ContractResponse(ContractResponse::UpdateNotification {
                ..
            }))) => Ok(()),
            Ok(Ok(other)) => Err(anyhow!("Unexpected response to PUT: {other:?}")),
            Ok(Err(e)) => Err(anyhow!("Error receiving PUT response: {e}")),
            Err(_) => Err(anyhow!("Timeout during PUT")),
        }
    }

    /// Subscribe to a contract instance and wait for confirmation.
    async fn subscribe_to_contract(&self, id: ContractInstanceId) -> Result<()> {
        info!("Subscribing to contract {id} to receive updates");
        let subscribe_request = ContractRequest::Subscribe {
            key: id,
            summary: None,
        };
        let mut web_api = self.web_api.lock().await;
        web_api
            .send(ClientRequest::ContractOp(subscribe_request))
            .await
            .map_err(|e| anyhow!("Failed to send SUBSCRIBE request: {e}"))?;
        // Same multiplexing race as the streaming path (freenet-core#4970): an
        // UpdateNotification can overtake the SUBSCRIBE acknowledgement, and
        // treating the first message as the answer turned that into a fatal
        // error. Read until the acknowledgement arrives.
        //
        // Unlike the streaming path there is no loop here to hand an
        // overtaking notification to, so it is logged and dropped. That is a
        // deliberate, strictly-better trade: previously the whole subscription
        // failed, which lost the same notification AND left the caller
        // unsubscribed. Callers of this helper re-read contract state rather
        // than relying on notifications for correctness.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!(
                    "Timeout waiting for SUBSCRIBE response after 5 seconds"
                ));
            }
            match tokio::time::timeout(remaining, web_api.recv()).await {
                Ok(Ok(response)) => match classify_subscribe_response(&response) {
                    SubscribeAck::Subscribed => {
                        info!("Successfully subscribed to contract");
                        return Ok(());
                    }
                    SubscribeAck::Refused => {
                        return Err(anyhow!("Failed to subscribe to contract"))
                    }
                    SubscribeAck::NotYet => {
                        debug!("Response overtook the SUBSCRIBE ack, ignoring it: {response:?}");
                    }
                },
                Ok(Err(e)) => return Err(anyhow!("Failed to receive subscription response: {e}")),
                Err(_) => {
                    return Err(anyhow!(
                        "Timeout waiting for SUBSCRIBE response after 5 seconds"
                    ))
                }
            }
        }
    }

    pub async fn test_connection(&self) -> Result<()> {
        info!("Testing WebSocket connection...");

        // Send a simple disconnect request to test the connection
        let test_request = ClientRequest::Disconnect { cause: None };

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(test_request)
            .await
            .map_err(|e| anyhow!("Failed to send test request: {}", e))?;

        info!("Connection test successful");
        Ok(())
    }

    pub async fn create_invitation(&self, room_owner_key: &VerifyingKey) -> Result<String> {
        // `invite create <room>` honours a `--signing-key-file` override for
        // the room it targets (that is the override's whole purpose — pick
        // which of your identities in THIS room mints the invite), so resolve
        // the inviter key via `get_room`.
        let (inviter_signing_key, state, _contract_key) = self
            .storage
            .get_room(room_owner_key)?
            .ok_or_else(|| anyhow!("Room not found in local storage. You must be a member of the room to create invitations."))?;
        let invitation = self.build_invitation(room_owner_key, &inviter_signing_key, &state)?;

        // Encode as base58
        let mut data = Vec::new();
        ciborium::ser::into_writer(&invitation, &mut data)
            .map_err(|e| anyhow!("Failed to serialize invitation: {}", e))?;
        let encoded = bs58::encode(data).into_string();

        Ok(encoded)
    }

    /// Build the [`Invitation`] artifact for `room_owner_key`, signed by
    /// `inviter_signing_key` (which MUST be a member of that room) over the
    /// local `state`. Shared by [`Self::create_invitation`] (which
    /// base58-encodes it into an `?invitation=…` code) and by `dm invite`
    /// (which CBOR-encodes it into a
    /// [`river_core::room_state::dm_body::InvitePayload`]), so both entry
    /// points produce byte-identical invitation payloads.
    ///
    /// The inviter key is passed EXPLICITLY rather than resolved here because
    /// the two callers resolve it differently: `create_invitation` honours the
    /// `--signing-key-file` override for its one target room, whereas
    /// `dm invite` must sign the target-room invitation with the target room's
    /// OWN stored key (the override, if any, is the carrier-room sender
    /// identity, not a target member) — see freenet/river#456 / Codex P2. The
    /// generated invitee signing key is a fresh bearer credential.
    pub(crate) fn build_invitation(
        &self,
        room_owner_key: &VerifyingKey,
        inviter_signing_key: &SigningKey,
        state: &ChatRoomStateV1,
    ) -> Result<Invitation> {
        info!(
            "Building invitation for room owned by: {}",
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Generate a new signing key for the invitee
        let invitee_signing_key =
            SigningKey::from_bytes(&rand::Rng::gen::<[u8; 32]>(&mut rand::thread_rng()));
        let invitee_vk = invitee_signing_key.verifying_key();

        // Create the member entry for the invitee
        let member = Member {
            owner_member_id: (*room_owner_key).into(),
            member_vk: invitee_vk,
            invited_by: inviter_signing_key.verifying_key().into(),
        };

        // Sign the member entry with the inviter's key.
        let authorized_member = AuthorizedMember::new(member, inviter_signing_key);

        // Collect every room secret the CLI holds so the invitee can decrypt
        // the room immediately on join — without waiting for the owner
        // chat-delegate to back-fill an `encrypted_secrets` blob (issue
        // freenet/river#302, mirrors UI behavior from #301). Empty for public
        // rooms. The owner addresses an owner-signed blob to themselves at
        // every version, so this path works uniformly for owners and non-
        // owners; see the doc-comment on `collect_secrets_for_room` for why
        // we do NOT derive owner secrets via `derive_room_secret` here.
        //
        // Note: `state` is the LOCAL snapshot from `storage.get_room`, not a
        // fresh network GET. If the room rotated since the CLI last synced,
        // the invitation may omit `current_version`'s secret and the invitee
        // will then defer member_info — a fresh GET before invitation
        // creation is a possible future hardening.
        let invitation_secrets = self.storage.get_invitation_secrets(room_owner_key)?;
        let secrets = crate::private_room::collect_secrets_for_room(
            state,
            room_owner_key,
            inviter_signing_key,
            &invitation_secrets,
        );
        let room_secrets = crate::private_room::collect_invitation_secrets(&secrets);

        // Create the invitation struct
        Ok(Invitation {
            room: *room_owner_key,
            invitee_signing_key,
            invitee: authorized_member,
            room_secrets,
        })
    }

    pub async fn accept_invitation(
        &self,
        invitation_code: &str,
        nickname: &str,
    ) -> Result<(VerifyingKey, ContractKey)> {
        // Decode the base58 invitation code, then defer to the struct-based
        // path shared with `dm accept` (which already holds a decoded
        // `Invitation` extracted from an invite DM's CBOR payload).
        let decoded = bs58::decode(invitation_code)
            .into_vec()
            .map_err(|e| anyhow!("Failed to decode invitation: {}", e))?;
        let invitation: Invitation = ciborium::de::from_reader(&decoded[..])
            .map_err(|e| anyhow!("Failed to deserialize invitation: {}", e))?;

        self.accept_invitation_struct(invitation, nickname).await
    }

    /// Accept a pre-decoded [`Invitation`]. This is the shared core of
    /// invitation acceptance, called both by [`Self::accept_invitation`]
    /// (which decodes the base58 `?invitation=…` code first) and by the
    /// `dm accept` command (which decodes the CBOR `Invitation` carried
    /// inside a [`river_core::room_state::dm_body::DirectMessageBody::Invite`]
    /// DM). Keeping a single body means the re-accept guard, room GET,
    /// invite-chain walk, secret persistence, and join-delta publish stay
    /// byte-identical across both entry points.
    pub async fn accept_invitation_struct(
        &self,
        invitation: Invitation,
        nickname: &str,
    ) -> Result<(VerifyingKey, ContractKey)> {
        info!("Accepting invitation with nickname: {}", nickname);

        let room_owner_vk = invitation.room;
        let contract_key = self
            .contract_key_for(&room_owner_vk, KeyIntent::Write)
            .await?;

        // Refuse to re-accept an invitation for a room we already have stored
        // credentials for (issue freenet/river#308). Re-accepting rebuilds the
        // `StoredRoomInfo` from scratch, silently clobbering the existing
        // `signing_key_bytes`, `self_authorized_member`, `invite_chain`,
        // `previous_contract_key`, and `self_nickname`. Bail out *before* the
        // network GET — same posture as `import_identity`. The user can opt
        // into a deliberate replace via `riverctl room leave <owner>`.
        if self.storage.get_room(&room_owner_vk)?.is_some() {
            return Err(reaccept_refusal_error(&room_owner_vk));
        }

        info!(
            "Invitation is for room owned by: {}",
            bs58::encode(room_owner_vk.as_bytes()).into_string()
        );
        info!("Contract key: {}", contract_key.id());

        // Perform a GET request to fetch the room state
        let get_request = ContractRequest::Get {
            key: *contract_key.id(),    // GET uses ContractInstanceId
            return_contract_code: true, // Request full contract to enable caching
            subscribe: false,           // We'll subscribe separately after GET succeeds
            blocking_subscribe: false,
        };

        let client_request = ClientRequest::ContractOp(get_request);

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(client_request)
            .await
            .map_err(|e| anyhow!("Failed to send GET request: {}", e))?;

        let state = await_get_response(
            &mut web_api,
            *contract_key.id(),
            ACCEPT_INVITATION_GET_TIMEOUT,
        )
        .await?;
        tracing::info!("ACCEPT: received GET response");
        info!("Successfully retrieved room state");

        // Parse the actual room state from the response
        let room_state: ChatRoomStateV1 = ciborium::de::from_reader(&state[..])
            .map_err(|e| anyhow!("Failed to deserialize room state: {}", e))?;

        info!(
            "Room state retrieved: name={}, members={}, messages={}",
            room_state
                .configuration
                .configuration
                .display
                .name
                .to_string_lossy(),
            room_state.members.members.len(),
            room_state.recent_messages.messages.len()
        );

        // Validate the room state is properly initialized
        if room_state.configuration.configuration.owner_member_id
            == river_core::room_state::member::MemberId(freenet_scaffold::util::FastHash(0))
        {
            return Err(anyhow!("Room state has invalid owner_member_id"));
        }

        // Compute invite chain before storing (walks up from invitee
        // to owner through existing members — doesn't require the
        // invitee to be in the members list)
        let params = ChatRoomParametersV1 {
            owner: room_owner_vk,
        };
        let invite_chain = room_state
            .members
            .get_invite_chain(&invitation.invitee, &params)
            .unwrap_or_default();

        // Persist any invitation-carried room secrets (issue
        // freenet/river#302) alongside the room itself, so the
        // CLI can decrypt private-room content across
        // invocations without re-importing the invitation.
        //
        // Merge with any previously-persisted entries so a
        // re-accept of an older invitation does not silently
        // drop newer versions the CLI already holds — mirrors
        // the UI's `extend()` semantics (see
        // `crate::private_room::merge_invitation_secrets`
        // for the rationale and the round-2 skeptical-review
        // finding H1 on PR #303).
        let invitation_secrets_map = crate::private_room::merge_invitation_secrets(
            self.storage
                .get_invitation_secrets(&room_owner_vk)
                .unwrap_or_default(),
            &invitation.room_secrets,
        );

        // Immediately publish membership + join event atomically.
        // The join event counts as a message, preventing
        // post_apply_cleanup from pruning the new member.
        let signing_key = &invitation.invitee_signing_key;
        let self_id = author_member_id(signing_key);
        refuse_banned_sender(&room_state, &room_owner_vk, &signing_key.verifying_key())?;

        // Build members delta: invitee + any missing invite chain members
        let current_member_ids: HashSet<MemberId> = room_state
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect();
        let mut members_to_add = vec![invitation.invitee.clone()];
        for chain_member in &invite_chain {
            if !current_member_ids.contains(&chain_member.member.id()) {
                members_to_add.push(chain_member.clone());
            }
        }
        let members_delta = MembersDelta::new(members_to_add);

        // Seal the invitee nickname — `SealedBytes::public` for
        // a public room, AES-GCM at the room's current secret
        // for a private room. Issue freenet/river#302; mirrors
        // the UI's `seal_invitee_nickname` (PR #301). Returns
        // `None` for a private room when neither the
        // owner-signed contract blob nor the invitation
        // artifact provides a secret at the room's
        // `current_secret_version` — in that case we DEFER
        // `member_info` rather than leak a plaintext nickname
        // into a private room. The member surfaces as
        // "Unknown" to other peers until a secret is back-
        // filled and a future heal re-publishes member_info;
        // see the UI's `build_member_info_heal` in
        // `ui/src/room_data.rs` for the eventual remediation
        // path (CLI counterpart filed as freenet/river#304).
        // The room's nickname limit, checked before the invitee's
        // member_info is signed (freenet/river#703).
        nickname_edit_refusal(&room_state, nickname)
            .map_err(|e| anyhow!("{e} Accept the invitation again with a shorter --nickname."))?;
        let sealed_nickname = crate::private_room::seal_invitee_nickname(
            &room_state,
            &room_owner_vk,
            signing_key,
            &invitation_secrets_map,
            nickname,
        );
        let member_info_delta = sealed_nickname.map(|sealed| {
            let member_info = river_core::room_state::member_info::MemberInfo {
                member_id: self_id,
                version: 0,
                preferred_nickname: sealed,
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(signing_key),
            };
            let authorized_info =
                river_core::room_state::member_info::AuthorizedMemberInfo::new_with_member_key(
                    member_info,
                    signing_key,
                );
            vec![authorized_info]
        });

        if member_info_delta.is_none() {
            tracing::warn!(
                "Private room: no secret available at current_version {} \
                 (owner blob not yet issued and invitation carries no matching \
                 secret); deferring member_info — your nickname will not appear \
                 to other members until a heal publishes it.",
                room_state.secrets.current_version
            );
        }

        // Build join event message. Stamped by the clock, not `new_message`'s send rule: it is
        // a membership event, not a reply that can sort above its target (freenet/river#1253).
        let join_message = river_core::room_state::message::MessageV1 {
            room_owner: params.owner_id(),
            author: self_id,
            content: river_core::room_state::message::RoomMessageBody::join_event(),
            time: crate::signed_time::now().into(),
        };
        let auth_join_message =
            river_core::room_state::message::AuthorizedMessageV1::new(join_message, signing_key);
        let join_message_id = auth_join_message.id();

        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth_join_message]),
            members: Some(members_delta),
            member_info: member_info_delta,
            ..Default::default()
        };

        // Apply locally for validation
        let mut local_state = room_state.clone();
        local_state
            .apply_delta(&room_state, &params, &Some(delta.clone()))
            .map_err(|e| anyhow!("Failed to apply join delta: {:?}", e))?;
        refuse_if_dropped(&local_state, &join_message_id)?;

        // Store credentials locally only once the join is known to apply, so
        // a refused accept (banned invitee, dropped join event, failed apply)
        // stores nothing and a retry is not caught by the re-accept guard.
        // They are stored before the network send so a failed send keeps them.
        self.storage.add_room_with_invitation_secrets(
            &room_owner_vk,
            &invitation.invitee_signing_key,
            room_state.clone(),
            &contract_key,
            invitation_secrets_map.clone(),
        )?;

        self.storage
            .store_authorized_member(&room_owner_vk, &invitation.invitee, &invite_chain)?;

        // Persist our chosen nickname so a later rejoin (after
        // an inactivity prune) restores it instead of "Member".
        self.storage.update_self_nickname(
            &room_owner_vk,
            &invitation.invitee_signing_key,
            nickname,
        )?;

        // Update stored state
        self.storage
            .update_room_state(&room_owner_vk, local_state)?;

        // Send delta to network
        let delta_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&delta, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize delta: {}", e))?;
            buf
        };

        let update_request = ContractRequest::Update {
            key: contract_key,
            data: UpdateData::Delta(delta_bytes.into()),
        };

        web_api
            .send(ClientRequest::ContractOp(update_request))
            .await
            .map_err(|e| anyhow!("Failed to send join delta: {}", e))?;

        // Wait for update response
        match tokio::time::timeout(std::time::Duration::from_secs(60), web_api.recv()).await {
            Ok(Ok(HostResponse::ContractResponse(ContractResponse::UpdateResponse { .. }))) => {
                info!("Invitation accepted and membership published");
            }
            Ok(Ok(resp)) => {
                tracing::warn!("Unexpected response after join delta: {:?}", resp);
            }
            Ok(Err(e)) => {
                tracing::warn!("Error receiving join delta response: {}", e);
            }
            Err(_) => {
                tracing::warn!("Timeout waiting for join delta response");
            }
        }

        drop(web_api);

        Ok((room_owner_vk, contract_key))
    }

    /// The room key this binary's bundled WASM derives.
    ///
    /// Kept for the one caller that legitimately needs the BUNDLED generation
    /// rather than the resolved one: `follow_upgrade_chain`'s `known_keys`,
    /// which must recognise a pointer aimed at any generation we know about.
    /// Every other caller wants [`Self::contract_key_for`].
    // bundled-wasm-ok: this method IS the bundled derivation; the doc above names
    // its one legitimate caller.
    pub fn owner_vk_to_contract_key(&self, owner_vk: &VerifyingKey) -> ContractKey {
        let parameters = ChatRoomParametersV1 { owner: *owner_vk };
        let params_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&parameters, &mut buf)
                .expect("Serialization should not fail");
            buf
        };
        // bundled-wasm-ok: see above.
        let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
        // Use the full ContractKey constructor that includes the code hash
        ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code)
    }

    /// Check if a room needs migration to a new contract version and perform it if needed.
    ///
    /// This is called automatically when accessing a room. If the bundled contract WASM
    /// has changed (e.g., bug fixes), this will:
    /// 1. Detect the contract key mismatch
    /// 2. Try GET on the new contract (someone else may have migrated)
    /// 3. If no state on new key, try GET from old contract key (previous_contract_key)
    /// 4. PUT the state to the new contract
    /// 5. Send upgrade pointer on old contract (for old-client compat)
    /// 6. Update local storage
    ///
    /// Any member can perform this migration — not just the owner.
    ///
    /// Migration only runs when River's pointer record agrees that the bundled
    /// generation is the current one. Migrating means PUTting the bundled
    /// contract code, so against any other generation the target would be a key
    /// nobody uses: when the network is ahead, we cannot publish its code, and
    /// when it is behind, publishing ours would move the room somewhere the rest
    /// of River is not looking. In both cases the resolved key is already
    /// correct and there is nothing to migrate TO.
    ///
    /// Returns the current contract key (possibly updated).
    pub async fn ensure_room_migrated(&self, room_owner_key: &VerifyingKey) -> Result<ContractKey> {
        let anchor = self.room_anchor().await?;
        let expected_key = anchor.contract_key(room_owner_key);
        if anchor.authorize(KeyIntent::PublishCode).is_err() {
            debug!(
                "Skipping room migration: the resolved room-contract generation is not the one \
                 this riverctl bundles, so there is nothing to migrate onto"
            );
            return Ok(expected_key);
        }

        // Check if we have this room locally
        let storage = self.storage.load_rooms()?;
        let owner_key_str = bs58::encode(room_owner_key.as_bytes()).into_string();
        let room_info = match storage.rooms.get(&owner_key_str) {
            Some(info) => info,
            None => {
                // Room not in local storage, no migration needed
                return Ok(expected_key);
            }
        };

        let signing_key = self
            .storage
            .resolve_signing_key(&room_info.signing_key_bytes);
        let room_state = room_info.state.clone();
        let previous_contract_key_str = room_info.previous_contract_key.clone();
        // A key already counted as missed within the spacing window is not
        // probed again this run (see `previous_key_probe_suppressed`).
        let suppress_probe =
            previous_key_probe_suppressed(&room_info.previous_key_misses, unix_now_secs());

        // Check if migration is needed. load_rooms() already regenerates the
        // contract_key to match the current WASM and saves the old key in
        // previous_contract_key. If previous_contract_key is None, the room
        // is already on the current contract version.
        if previous_contract_key_str.is_none() {
            return Ok(expected_key);
        }

        // Safe to unwrap: we returned early above when previous_contract_key_str is None.
        let prev_key_str = previous_contract_key_str.as_deref().unwrap();
        let new_key_display = expected_key.id().to_string();
        info!(
            "Room contract version changed, migrating: {} -> {}",
            &prev_key_str[..12.min(prev_key_str.len())],
            &new_key_display[..12.min(new_key_display.len())]
        );

        // Try to GET from the new contract first - maybe someone else already migrated
        let get_request = ContractRequest::Get {
            key: *expected_key.id(),
            return_contract_code: false,
            subscribe: false,
            blocking_subscribe: false,
        };

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(ClientRequest::ContractOp(get_request))
            .await
            .map_err(|e| anyhow!("Failed to check new contract: {}", e))?;

        let response =
            match tokio::time::timeout(std::time::Duration::from_secs(10), web_api.recv()).await {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => return Err(anyhow!("Failed to receive response: {}", e)),
                Err(_) => {
                    // Timeout - assume contract doesn't exist yet, we need to migrate
                    drop(web_api);
                    let (state_to_migrate, disposition) = self
                        .get_migration_state(
                            room_owner_key,
                            &room_state,
                            &previous_contract_key_str,
                            suppress_probe,
                        )
                        .await?;
                    let result = self
                        .migrate_probed_state(
                            room_owner_key,
                            &signing_key,
                            &state_to_migrate,
                            expected_key,
                            &previous_contract_key_str,
                            disposition,
                        )
                        .await?;
                    // Send upgrade pointer on old contract
                    self.send_upgrade_pointer(
                        room_owner_key,
                        &signing_key,
                        &previous_contract_key_str,
                        &result,
                    )
                    .await;
                    self.settle_previous_contract_key(
                        room_owner_key,
                        &previous_contract_key_str,
                        disposition,
                    )?;
                    return Ok(result);
                }
            };

        match response {
            HostResponse::ContractResponse(ContractResponse::GetResponse { .. }) => {
                // New contract exists — but may have incomplete state if it was seeded
                // before the old contract's full state was available.
                // Always PUT old state into new contract: the room contract uses CRDT
                // merge (additive only, no data loss), so this is safe and idempotent.
                // Skipping the merge when counts match would miss cases where old and
                // new have different message sets with the same count.
                info!("New contract already exists, merging old contract state");
                drop(web_api);

                if suppress_probe {
                    info!(
                        "Previous contract was unreadable moments ago; not fetching it again \
                         this run (it stays recorded for a later run)"
                    );
                    self.storage
                        .update_contract_key(room_owner_key, &expected_key)?;
                    return Ok(expected_key);
                }

                if let Some(prev_key_str) = &previous_contract_key_str {
                    match self.get_state_from_contract(prev_key_str).await {
                        Ok(old_state) => {
                            info!("Got old contract state, PUTting into new contract");
                            let put = self
                                .migrate_room_to_new_contract(
                                    room_owner_key,
                                    &signing_key,
                                    &old_state,
                                    expected_key,
                                )
                                .await;
                            let disposition =
                                existing_contract_previous_key_disposition(true, put.is_ok());
                            match put {
                                Ok(key) => {
                                    self.storage.update_contract_key(room_owner_key, &key)?;
                                    self.settle_previous_contract_key(
                                        room_owner_key,
                                        &previous_contract_key_str,
                                        disposition,
                                    )?;
                                    // Upgrade pointer not sent here: the contract already
                                    // exists, so another migrator likely already sent it.
                                    // The CLI cannot send pointers anyway (needs full
                                    // ContractKey, not just instance ID).
                                    return Ok(key);
                                }
                                Err(e) => {
                                    // Keep previous_contract_key on failure so the
                                    // next run retries the merge.
                                    warn!("Failed to merge old state into new contract: {}", e);
                                    self.storage
                                        .update_contract_key(room_owner_key, &expected_key)?;
                                    self.settle_previous_contract_key(
                                        room_owner_key,
                                        &previous_contract_key_str,
                                        disposition,
                                    )?;
                                    return Ok(expected_key);
                                }
                            }
                        }
                        Err(e) => {
                            warn!(
                                "Could not fetch old contract {} for merge: {}",
                                prev_key_str, e
                            );
                            // Old contract unreachable (GC'd, timeout, network issue).
                            // Keep previous_contract_key: one failed fetch proves
                            // nothing. A later run retries it, and it is given up
                            // on only after repeated spaced misses.
                            self.storage
                                .update_contract_key(room_owner_key, &expected_key)?;
                            self.settle_previous_contract_key(
                                room_owner_key,
                                &previous_contract_key_str,
                                existing_contract_previous_key_disposition(false, false),
                            )?;
                            return Ok(expected_key);
                        }
                    }
                }

                self.storage
                    .update_contract_key(room_owner_key, &expected_key)?;
                Ok(expected_key)
            }
            _ => {
                // Contract doesn't exist, try to get state from old contract and migrate
                drop(web_api);
                let (state_to_migrate, disposition) = self
                    .get_migration_state(
                        room_owner_key,
                        &room_state,
                        &previous_contract_key_str,
                        suppress_probe,
                    )
                    .await?;
                let result = self
                    .migrate_probed_state(
                        room_owner_key,
                        &signing_key,
                        &state_to_migrate,
                        expected_key,
                        &previous_contract_key_str,
                        disposition,
                    )
                    .await?;
                // Send upgrade pointer on old contract
                self.send_upgrade_pointer(
                    room_owner_key,
                    &signing_key,
                    &previous_contract_key_str,
                    &result,
                )
                .await;
                self.settle_previous_contract_key(
                    room_owner_key,
                    &previous_contract_key_str,
                    disposition,
                )?;
                Ok(result)
            }
        }
    }

    /// GET a ChatRoomStateV1 from a contract by instance ID string.
    async fn get_state_from_contract(&self, contract_id: &str) -> Result<ChatRoomStateV1> {
        let id: ContractInstanceId = contract_id
            .parse()
            .map_err(|e| anyhow!("Invalid contract key: {}", e))?;

        let get_request = ContractRequest::Get {
            key: id,
            return_contract_code: false,
            subscribe: false,
            blocking_subscribe: false,
        };

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(ClientRequest::ContractOp(get_request))
            .await
            .map_err(|e| anyhow!("Failed to send GET: {}", e))?;

        let state = await_get_response(&mut web_api, id, GET_STATE_TIMEOUT).await?;
        let mut room_state = ciborium::de::from_reader::<ChatRoomStateV1, _>(&state[..])
            .map_err(|e| anyhow!("Failed to deserialize state: {}", e))?;
        room_state.recent_messages.rebuild_actions_state();
        Ok(room_state)
    }

    /// Find the freshest state to migrate forward, searching the network across
    /// contract generations and merging in the local cache.
    ///
    /// Tries, in order: the immediately-previous contract key recorded in
    /// storage; then every known previous contract generation newest-first
    /// (covers a room dormant across several WASM upgrades — freenet/river#292).
    /// Whatever network state is found is CRDT-merged with the local cache, so
    /// the migrating PUT carries the real network state rather than a possibly
    /// stale local snapshot. Falls back to the local cache only when nothing is
    /// reachable on-network.
    ///
    /// Also returns whether the stored `previous_contract_key` may be forgotten
    /// afterwards: only when the probe recovered THAT key's state. Recovering an
    /// older generation (or nothing) still migrates what was found, but keeps the
    /// key so a later run retries it. With `suppress_probe` (a miss was already
    /// counted within the spacing window) nothing is probed: the local cache is
    /// migrated and the key kept.
    async fn get_migration_state(
        &self,
        room_owner_key: &VerifyingKey,
        local_state: &ChatRoomStateV1,
        previous_contract_key_str: &Option<String>,
        suppress_probe: bool,
    ) -> Result<(ChatRoomStateV1, PreviousKeyDisposition)> {
        if suppress_probe {
            // The stored key was counted as missed within the spacing window:
            // skip every GET and migrate the local cache; the key is kept.
            info!("Skipping the previous-generation probe this run (retry window)");
            return Ok((local_state.clone(), PreviousKeyDisposition::KeepSuppressed));
        }
        // Candidates newest-first: the stored previous_contract_key first, then
        // the legacy registry — the same fast-path-then-deep-path order the
        // pre-driver search used. The stored key appears once; a miss on it is
        // handled by keeping the key (see `migration_candidate_ids`), not by a
        // second GET.
        let candidate_ids = migration_candidate_ids(previous_contract_key_str, room_owner_key);
        let candidate_count = candidate_ids.len();
        info!(
            "Searching {candidate_count} contract generation(s) for the freshest state to \
             migrate forward"
        );

        // The same sans-IO decision driver the read/recovery path runs
        // (freenet/river#398 phase 2b, #437), with the ACTIVE path's semantics:
        // `merge_with_local` is the REAL CRDT merge (`RiverCliMigrationProbeOps`),
        // and exhaustion falls back to the local cache rather than erroring.
        // `NewestFirstWins` stops at the first real generation — so the stored
        // key short-circuits the deep scan on a hit, preserving the fast path.
        let mut driver = new_probe_driver(
            RiverCliMigrationProbeOps {
                inner: RiverCliProbeOps {
                    owner_vk: *room_owner_key,
                },
            },
            local_state.clone(),
            candidate_ids,
        );

        // Trivial pump: one awaitable GET per candidate. `probe_migration_bytes`
        // is the I/O adapter (plain GET, no upgrade-chain walk — matching the
        // pre-driver active path); the driver owns decode + is_real + merge.
        while let Step::Get(id) = driver.next_action() {
            match self.probe_migration_bytes(room_owner_key, id).await {
                Some(bytes) => driver.on_response(id, &bytes),
                // `on_unknown`, never `on_absent`: this adapter cannot tell an
                // answered "no state here" from a timeout, a send failure or an
                // undecodable body. `try_get_state` collapses all of them to
                // `None`. Absence is the only answer that may seal a generation
                // as empty, so claiming it here would seal a predecessor that
                // was merely slow. (freenet-migrate#19; `on_timeout` is its
                // deprecated alias for exactly this call.)
                None => driver.on_unknown(id),
            }
        }

        // Pure outcome->state mapping (unit-tested): Recovered => the merged
        // state; SeedLocal / NoLegacy => the local cache migrated forward.
        let outcome = driver.take_outcome();
        let disposition = probe_previous_key_disposition(&outcome, previous_contract_key_str);
        match &outcome {
            Some(Outcome::Recovered { source, .. }) => {
                info!("Found state on a previous contract generation ({source}) for migration")
            }
            _ => info!("No network state on any contract generation; using local cached state"),
        }
        Ok((
            resolve_migration_state_outcome(outcome, local_state),
            disposition,
        ))
    }

    /// Probe one contract generation for the active-migration decision driver:
    /// GET it (with the legacy timeout) and return the resolved state's raw
    /// bytes for the driver to classify. `None` = timeout / absent / empty /
    /// undecodable (a miss — the driver advances).
    ///
    /// Unlike the read path's `probe_legacy_bytes`, this does NOT walk the
    /// forward upgrade chain: the pre-driver `get_migration_state` used a plain
    /// `try_get_state` per generation, and this preserves that exactly.
    async fn probe_migration_bytes(
        &self,
        room_owner_key: &VerifyingKey,
        id: ContractInstanceId,
    ) -> Option<Vec<u8>> {
        let state = self
            .try_get_state(room_owner_key, id, LEGACY_PROBE_TIMEOUT)
            .await?;
        // Re-serialize so the driver decodes + classifies it (a cheap round-trip;
        // migration is a rare CLI path), through the SAME `encode_probe_state`
        // the read path and the round-trip tests use.
        encode_probe_state(&state)
    }

    /// Send an upgrade pointer to the old contract key for old-client compatibility.
    /// Note: The CLI cannot send upgrade pointers because it only stores the contract
    /// instance ID (not the full ContractKey with code hash). The UI handles upgrade
    /// pointer sending since it has the full ContractKey from the in-memory migration.
    async fn send_upgrade_pointer(
        &self,
        _room_owner_key: &VerifyingKey,
        _signing_key: &SigningKey,
        _previous_contract_key_str: &Option<String>,
        _new_contract_key: &ContractKey,
    ) {
        // Upgrade pointer sending requires a full ContractKey (with code hash),
        // but CLI storage only preserves the contract instance ID string.
        // The UI handles this since it captures the full ContractKey before regeneration.
        // The critical migration path (GET old → PUT new) works without this.
    }

    /// Apply a [`PreviousKeyDisposition`] to storage in one locked
    /// load, mutate, save, against the `probed_key` snapshot (see
    /// `apply_previous_key_disposition`). If the clock cannot be read a miss is
    /// not counted (counting with a made-up time could exhaust the retries), so
    /// with an unreadable clock the key is kept and re-probed on every run:
    /// safe, it only costs time.
    fn settle_previous_contract_key(
        &self,
        owner_vk: &VerifyingKey,
        probed_key: &Option<String>,
        disposition: PreviousKeyDisposition,
    ) -> Result<()> {
        let owner_key_str = bs58::encode(owner_vk.as_bytes()).into_string();
        let now_unix = unix_now_secs();
        if now_unix.is_none() && disposition == PreviousKeyDisposition::KeepMissed {
            warn!("System clock is unreadable; not counting a missed previous-contract read");
            return Ok(());
        }
        self.storage.mutate_rooms(|storage| {
            let Some(room_info) = storage.rooms.get_mut(&owner_key_str) else {
                return Ok(());
            };
            apply_previous_key_disposition(
                room_info,
                probed_key,
                disposition,
                now_unix.unwrap_or(0),
            );
            Ok(())
        })
    }

    /// PUT the probed state into the new contract. If the PUT fails, settle
    /// `disposition_after_failed_put(disposition)` BEFORE returning the error: a
    /// readable previous key whose merge failed keeps the key and resets the
    /// miss budget, exactly like the new-contract-exists PUT failure.
    async fn migrate_probed_state(
        &self,
        room_owner_key: &VerifyingKey,
        signing_key: &SigningKey,
        state: &ChatRoomStateV1,
        expected_key: ContractKey,
        probed_key: &Option<String>,
        disposition: PreviousKeyDisposition,
    ) -> Result<ContractKey> {
        match self
            .migrate_room_to_new_contract(room_owner_key, signing_key, state, expected_key)
            .await
        {
            Ok(key) => Ok(key),
            Err(e) => {
                self.settle_previous_contract_key(
                    room_owner_key,
                    probed_key,
                    disposition_after_failed_put(disposition),
                )?;
                Err(e)
            }
        }
    }

    /// Migrate a room to a new contract by PUTting the state
    async fn migrate_room_to_new_contract(
        &self,
        room_owner_key: &VerifyingKey,
        _signing_key: &SigningKey, // Kept for potential future use (e.g., signing migration metadata)
        room_state: &ChatRoomStateV1,
        new_contract_key: ContractKey,
    ) -> Result<ContractKey> {
        info!("Migrating room to new contract: {}", new_contract_key.id());
        // Publishing the room contract means PUTting the bytes this binary
        // bundles, which is only honest when River's pointer record agrees that
        // those bytes are the current generation.
        self.room_anchor()
            .await?
            .authorize(KeyIntent::PublishCode)?;

        // bundled-wasm-ok: this path PUTs the contract's real bytes, and riverctl
        // only has the ones it bundles. Gated above on `KeyIntent::PublishCode`,
        // which refuses unless River's pointer record agrees these bytes are the
        // current generation.
        let contract_container = bundled_room_contract_container(room_owner_key)?;
        // The node answers under the key of the container we PUT, and the
        // waiter below accepts only `new_contract_key`. The `PublishCode` gate
        // above makes the two agree; if they ever did not, every answer would
        // be stepped over and the migration would time out on every run, so
        // say what is wrong instead.
        if contract_container.key().id() != new_contract_key.id() {
            return Err(anyhow!(
                "Migration target {} is not the key of the bundled room contract ({})",
                new_contract_key.id(),
                contract_container.key().id()
            ));
        }

        // Strip any forward upgrade pointer before PUTting FORWARD onto the new
        // contract: carrying it forward poisons the new generation with a
        // pointer to an older one (freenet/river#427).
        let state_to_put = strip_upgrade_pointer_for_forward_put(room_state);
        // Normalized: `validate_state` accepts only states cleanup leaves
        // unchanged, and a migrated state need not be one.
        let state_to_put = state_to_put
            .normalized(&ChatRoomParametersV1 {
                owner: *room_owner_key,
            })
            .map_err(|e| anyhow!("Failed to normalize room state: {e}"))?;
        let state_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&state_to_put, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize room state: {}", e))?;
            buf
        };
        let wrapped_state = WrappedState::new(state_bytes);

        let put_request = ContractRequest::Put {
            contract: contract_container,
            state: wrapped_state,
            related_contracts: Default::default(),
            subscribe: true,
            blocking_subscribe: false,
        };

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(ClientRequest::ContractOp(put_request))
            .await
            .map_err(|e| anyhow!("Failed to send PUT for migration: {}", e))?;

        await_migration_and_record(
            &self.storage,
            &mut web_api,
            room_owner_key,
            &new_contract_key,
        )
        .await?;
        Ok(new_contract_key)
    }

    pub async fn list_rooms(&self) -> Result<Vec<crate::storage::RoomListing>> {
        self.storage.list_rooms()
    }

    /// [`Self::list_rooms`], reporting each room's `self_identity` as
    /// `signing_key` would sign (the inline `--signing-key` /
    /// `RIVER_SIGNING_KEY` case). `None` uses each room's effective stored key.
    pub async fn list_rooms_as(
        &self,
        signing_key: Option<&SigningKey>,
    ) -> Result<Vec<crate::storage::RoomListing>> {
        self.storage.list_rooms_as(signing_key)
    }

    /// Build a rejoin delta if the user has been pruned from the members list.
    /// Returns (members_delta, member_info_delta) if the user needs to re-add themselves.
    ///
    /// This serves as a fallback for the join event sent at invitation acceptance
    /// time — if the join event ages out of `recent_messages` and the member gets
    /// pruned before sending a regular message, this re-adds them on next send.
    ///
    /// Exposed `pub(crate)` so the `dm` subcommand can bundle the same rejoin
    /// pieces into a DM-bearing delta (Bug #1, reported by Ivvor on Matrix
    /// 2026-05-16) — without this, an invited-but-inactive sender's DM was
    /// silent-dropped by the contract.
    pub(crate) fn build_rejoin_delta(
        &self,
        room_state: &ChatRoomStateV1,
        room_owner_key: &VerifyingKey,
        signing_key: &SigningKey,
    ) -> (Option<MembersDelta>, Option<Vec<AuthorizedMemberInfo>>) {
        let self_vk = signing_key.verifying_key();

        // Owner doesn't need to re-add
        if self_vk == *room_owner_key {
            return (None, None);
        }

        // Already in members list
        if room_state
            .members
            .members
            .iter()
            .any(|m| m.member.member_vk == self_vk)
        {
            return (None, None);
        }

        // The stored member record, invite chain and nickname belong to the
        // room's stored identity. Under a signing-key override for another
        // identity they are not this signer's: using them would add that
        // member and sign their nickname with our key.
        let storage = match self.storage.load_rooms() {
            Ok(s) => s,
            Err(_) => return (None, None),
        };
        let key_str = bs58::encode(room_owner_key.as_bytes()).into_string();
        let (authorized_member, invite_chain, self_nickname, invitation_secrets) =
            match storage.rooms.get(&key_str) {
                Some(info) => match &info.self_authorized_member {
                    Some(am) if am.member.member_vk == self_vk => (
                        am.clone(),
                        info.invite_chain.clone(),
                        info.self_nickname.clone(),
                        info.invitation_secrets.clone(),
                    ),
                    _ => return (None, None),
                },
                None => return (None, None),
            };

        // Build members delta - include self and any missing chain members
        let current_member_ids: HashSet<MemberId> = room_state
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect();
        let mut members_to_add = vec![authorized_member.clone()];
        for chain_member in &invite_chain {
            if !current_member_ids.contains(&chain_member.member.id()) {
                members_to_add.push(chain_member.clone());
            }
        }

        // The record the room should hold once we are back: the one it kept for
        // us, when it did (see `rejoin_member_info`).
        let authorized_info = rejoin_member_info(
            room_state,
            room_owner_key,
            signing_key,
            &invitation_secrets,
            self_nickname.as_deref(),
        );

        (
            Some(MembersDelta::new(members_to_add)),
            Some(vec![authorized_info]),
        )
    }

    /// Send a message using an explicit signing key (without requiring local storage)
    ///
    /// This fetches the room state from the network and attempts to re-add the sender
    /// if they were pruned for inactivity. Useful for automation, bots, and CI/CD pipelines.
    pub async fn send_message_with_key(
        &self,
        room_owner_key: &VerifyingKey,
        message_content: String,
        signing_key: &SigningKey,
    ) -> Result<river_core::room_state::message::MessageId> {
        info!(
            "Sending message (with explicit key) to room owned by: {}",
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Fetch room state from the network
        let mut room_state = self.get_room(room_owner_key, false).await?;

        let sender_vk = signing_key.verifying_key();

        // Resolve any bare @nickname mentions to full mention tokens.
        let message_content = resolve_outgoing_mentions(&room_state, &message_content);

        // Build the body — plaintext for a public room, AES-256-GCM sealed
        // for a private room. Any persisted invitation-carried secrets (when
        // a config dir holds this room) supplement the contract's per-member
        // `encrypted_secrets` blob.
        //
        // This is the explicit-key / stateless path (bots, CI/CD), documented
        // as NOT requiring local storage, so a missing/corrupt/read-only
        // `rooms.json` must NOT fail the send: `.unwrap_or_default()` degrades
        // to "no invitation secrets", and `build_message_body` then relies on
        // the contract `encrypted_secrets` blob (public sends need no secret at
        // all). Only erroring if NO secret is available anywhere — never on a
        // storage hiccup the send doesn't depend on.
        let invitation_secrets = self
            .storage
            .get_invitation_secrets(room_owner_key)
            .unwrap_or_default();
        let content = crate::private_room::build_message_body(
            &room_state,
            room_owner_key,
            signing_key,
            &invitation_secrets,
            message_content,
        )
        .map_err(|e| anyhow!(e))?;

        // Create the message
        let message = new_message(&room_state, room_owner_key, signing_key, content);
        let message_time: std::time::SystemTime = message.time.into();

        // Sign the message
        let auth_message =
            river_core::room_state::message::AuthorizedMessageV1::new(message, signing_key);
        // Captured before `auth_message` moves into the delta below.
        let sent_message_id = auth_message.id();

        // Check if we need to re-add ourselves (pruned for inactivity)
        let (members_delta, member_info_delta) =
            self.build_rejoin_delta(&room_state, room_owner_key, signing_key);

        // An open member (freenet/river#974): the room holds their entry, or a
        // stored entry is attached to this message because the room pruned it.
        //
        // Not when stored membership credentials re-add this key as a member:
        // the member record supersedes any entry, and a stored entry that
        // cannot be used must not fail a send the credentials already cover.
        let provisional_delta = if members_delta.is_some() {
            None
        } else {
            crate::admission::attachment_for_send(
                &self.storage,
                &room_state,
                room_owner_key,
                signing_key,
                message_time,
            )?
        };
        // The authorization below sees the entry as already attached, the
        // view the contract has once it applies the delta.
        if let Some(p) = &provisional_delta {
            room_state.provisional.entries.extend(p.entries.clone());
        }

        authorize_send(
            &room_state,
            room_owner_key,
            &sender_vk,
            members_delta.as_ref(),
        )?;

        // Create a delta with the new message
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth_message.clone()]),
            members: members_delta,
            member_info: member_info_delta,
            provisional: provisional_delta,
            ..Default::default()
        };

        // Apply the delta locally for validation
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        room_state
            .apply_delta(&room_state.clone(), &params, &Some(delta.clone()))
            .map_err(|e| anyhow!("Failed to apply message delta: {:?}", e))?;
        // The contract runs exactly this apply. If it dropped the message here
        // it will drop it on the network too.
        refuse_if_dropped(&room_state, &sent_message_id)?;

        // Send the delta to the network
        let contract_key = self
            .contract_key_for(room_owner_key, KeyIntent::Write)
            .await?;

        let delta_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&delta, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize delta: {}", e))?;
            buf
        };

        // `ContractKey` is `Copy`, so it stays usable for the wait below.
        let update_request = ContractRequest::Update {
            key: contract_key,
            data: UpdateData::Delta(delta_bytes.into()),
        };

        let client_request = ClientRequest::ContractOp(update_request);

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(client_request)
            .await
            .map_err(|e| anyhow!("Failed to send update request: {}", e))?;

        await_update_response(&mut web_api, &contract_key).await?;
        info!(
            "Message sent successfully to contract: {}",
            contract_key.id()
        );
        // Hand back the new message's ID so callers can act on their own
        // message later -- editing, deleting, or checking it is still there.
        Ok(sent_message_id)
    }

    pub async fn send_message(
        &self,
        room_owner_key: &VerifyingKey,
        message_content: String,
    ) -> Result<river_core::room_state::message::MessageId> {
        info!(
            "Sending message to room owned by: {}",
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Get signing key from storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to send messages.")
        })?;
        let (signing_key, _, _contract_key_str) = room_data;

        // Fetch fresh state from network so build_rejoin_delta can detect pruning
        let mut room_state = self.get_room(room_owner_key, false).await?;
        refuse_banned_sender(&room_state, room_owner_key, &signing_key.verifying_key())?;

        // Resolve any bare @nickname mentions to full mention tokens.
        let message_content = resolve_outgoing_mentions(&room_state, &message_content);

        // Build the body — plaintext for a public room, AES-256-GCM sealed for
        // a private room (secret resolved from the contract's per-member
        // `encrypted_secrets` blob, or this room's persisted invitation
        // secrets). Unlike `send_message_with_key`, this path already requires
        // local storage (it loaded the signing key from `rooms.json` above), so
        // a `?` here surfaces a corrupt store as a clear error rather than a
        // misleading "no secret available".
        let invitation_secrets = self.storage.get_invitation_secrets(room_owner_key)?;
        let content = crate::private_room::build_message_body(
            &room_state,
            room_owner_key,
            &signing_key,
            &invitation_secrets,
            message_content,
        )
        .map_err(|e| anyhow!(e))?;

        // Create the message
        let message = new_message(&room_state, room_owner_key, &signing_key, content);

        // Sign the message
        let auth_message =
            river_core::room_state::message::AuthorizedMessageV1::new(message, &signing_key);
        // Captured before `auth_message` moves into the delta below.
        let sent_message_id = auth_message.id();

        // Check if we need to re-add ourselves (pruned for inactivity)
        let (members_delta, member_info_delta) =
            self.build_rejoin_delta(&room_state, room_owner_key, &signing_key);

        // Create a delta with the new message
        let delta = river_core::room_state::ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth_message.clone()]),
            members: members_delta,
            member_info: member_info_delta,
            ..Default::default()
        };

        // Apply the delta to our local state for validation
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        room_state
            .apply_delta(&room_state.clone(), &params, &Some(delta.clone()))
            .map_err(|e| anyhow!("Failed to apply message delta: {:?}", e))?;
        refuse_if_dropped(&room_state, &sent_message_id)?;

        // Update the stored state
        self.storage
            .update_room_state(room_owner_key, room_state.clone())?;

        // Send the delta to the network
        let contract_key = self
            .contract_key_for(room_owner_key, KeyIntent::Write)
            .await?;

        // Serialize the delta
        let delta_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&delta, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize delta: {}", e))?;
            buf
        };

        // `ContractKey` is `Copy`, so it stays usable for the wait below.
        let update_request = ContractRequest::Update {
            key: contract_key,
            data: UpdateData::Delta(delta_bytes.into()),
        };

        let client_request = ClientRequest::ContractOp(update_request);

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(client_request)
            .await
            .map_err(|e| anyhow!("Failed to send update request: {}", e))?;

        await_update_response(&mut web_api, &contract_key).await?;
        info!(
            "Message sent successfully to contract: {}",
            contract_key.id()
        );
        // Hand back the new message's ID so callers can act on their own
        // message later -- editing, deleting, or checking it is still there.
        Ok(sent_message_id)
    }

    /// Send a pre-built `ChatRoomStateV1Delta` for a room. Used by call sites
    /// that build the delta themselves (e.g. `riverctl dm send`/`dm purge`)
    /// so they don't have to duplicate the contract-key + serialize + recv
    /// dance.
    pub async fn send_state_delta(
        &self,
        room_owner_key: &VerifyingKey,
        delta: &ChatRoomStateV1Delta,
    ) -> Result<()> {
        let contract_key = self
            .contract_key_for(room_owner_key, KeyIntent::Write)
            .await?;

        let delta_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(delta, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize delta: {}", e))?;
            buf
        };

        // `ContractKey` is `Copy`, so it stays usable for the wait below.
        let update_request = ContractRequest::Update {
            key: contract_key,
            data: UpdateData::Delta(delta_bytes.into()),
        };
        let client_request = ClientRequest::ContractOp(update_request);

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(client_request)
            .await
            .map_err(|e| anyhow!("Failed to send update request: {}", e))?;

        await_update_response(&mut web_api, &contract_key).await
    }

    /// Edit a message you sent
    pub async fn edit_message(
        &self,
        room_owner_key: &VerifyingKey,
        target_message_id: river_core::room_state::message::MessageId,
        new_content: String,
    ) -> Result<()> {
        info!(
            "Editing message in room owned by: {}",
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Get signing key from storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to edit messages.")
        })?;
        let (signing_key, _, _contract_key_str) = room_data;

        // Fetch fresh state from network so build_rejoin_delta can detect pruning
        let mut room_state = self.get_room(room_owner_key, false).await?;
        refuse_banned_sender(&room_state, room_owner_key, &signing_key.verifying_key())?;

        // Build the action body — plaintext for a public room, AES-256-GCM
        // sealed for a private room (secret resolved from the contract's
        // per-member `encrypted_secrets` blob, or this room's persisted
        // invitation secrets). This path already requires local storage (it
        // loaded the signing key from `rooms.json` above), so `?` surfaces a
        // corrupt store as a clear error rather than a misleading "no secret".
        let invitation_secrets = self.storage.get_invitation_secrets(room_owner_key)?;
        let content = crate::private_room::build_action_body(
            &room_state,
            room_owner_key,
            &signing_key,
            &invitation_secrets,
            river_core::room_state::content::ActionContentV1::edit(target_message_id, new_content),
        )
        .map_err(|e| anyhow!(e))?;

        // Create the edit action message
        let message = new_message(&room_state, room_owner_key, &signing_key, content);

        // Sign the message
        let auth_message =
            river_core::room_state::message::AuthorizedMessageV1::new(message, &signing_key);
        let action_message_id = auth_message.id();

        // Check if we need to re-add ourselves (pruned for inactivity)
        let (members_delta, member_info_delta) =
            self.build_rejoin_delta(&room_state, room_owner_key, &signing_key);

        // Create a delta with the edit action
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth_message]),
            members: members_delta,
            member_info: member_info_delta,
            ..Default::default()
        };

        // Apply the delta to our local state for validation
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        room_state
            .apply_delta(&room_state.clone(), &params, &Some(delta.clone()))
            .map_err(|e| anyhow!("Failed to apply edit delta: {:?}", e))?;
        refuse_if_dropped(&room_state, &action_message_id)?;

        // Update the stored state
        self.storage.update_room_state(room_owner_key, room_state)?;

        // Send the delta to the network
        self.send_delta(room_owner_key, delta).await
    }

    /// Delete a message you sent
    pub async fn delete_message(
        &self,
        room_owner_key: &VerifyingKey,
        target_message_id: river_core::room_state::message::MessageId,
    ) -> Result<()> {
        info!(
            "Deleting message in room owned by: {}",
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Get signing key from storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to delete messages.")
        })?;
        let (signing_key, _, _contract_key_str) = room_data;

        // Fetch fresh state from network so build_rejoin_delta can detect pruning
        let mut room_state = self.get_room(room_owner_key, false).await?;
        refuse_banned_sender(&room_state, room_owner_key, &signing_key.verifying_key())?;

        // Build the action body — plaintext (public) or AES-256-GCM sealed
        // (private). See `edit_message` for the storage / secret rationale.
        let invitation_secrets = self.storage.get_invitation_secrets(room_owner_key)?;
        let content = crate::private_room::build_action_body(
            &room_state,
            room_owner_key,
            &signing_key,
            &invitation_secrets,
            river_core::room_state::content::ActionContentV1::delete(target_message_id),
        )
        .map_err(|e| anyhow!(e))?;

        // Create the delete action message
        let message = new_message(&room_state, room_owner_key, &signing_key, content);

        // Sign the message
        let auth_message =
            river_core::room_state::message::AuthorizedMessageV1::new(message, &signing_key);
        let action_message_id = auth_message.id();

        // Check if we need to re-add ourselves (pruned for inactivity)
        let (members_delta, member_info_delta) =
            self.build_rejoin_delta(&room_state, room_owner_key, &signing_key);

        // Create a delta with the delete action
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth_message]),
            members: members_delta,
            member_info: member_info_delta,
            ..Default::default()
        };

        // Apply the delta to our local state for validation
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        room_state
            .apply_delta(&room_state.clone(), &params, &Some(delta.clone()))
            .map_err(|e| anyhow!("Failed to apply delete delta: {:?}", e))?;
        refuse_if_dropped(&room_state, &action_message_id)?;

        // Update the stored state
        self.storage.update_room_state(room_owner_key, room_state)?;

        // Send the delta to the network
        self.send_delta(room_owner_key, delta).await
    }

    /// Add a reaction to a message
    pub async fn add_reaction(
        &self,
        room_owner_key: &VerifyingKey,
        target_message_id: river_core::room_state::message::MessageId,
        emoji: String,
    ) -> Result<()> {
        info!(
            "Adding reaction '{}' in room owned by: {}",
            emoji,
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Get signing key from storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to add reactions.")
        })?;
        let (signing_key, _, _contract_key_str) = room_data;

        // Fetch fresh state from network so build_rejoin_delta can detect pruning
        let mut room_state = self.get_room(room_owner_key, false).await?;
        refuse_banned_sender(&room_state, room_owner_key, &signing_key.verifying_key())?;

        // Build the action body — plaintext (public) or AES-256-GCM sealed
        // (private). See `edit_message` for the storage / secret rationale.
        let invitation_secrets = self.storage.get_invitation_secrets(room_owner_key)?;
        let content = crate::private_room::build_action_body(
            &room_state,
            room_owner_key,
            &signing_key,
            &invitation_secrets,
            river_core::room_state::content::ActionContentV1::reaction(target_message_id, emoji),
        )
        .map_err(|e| anyhow!(e))?;

        // Create the reaction action message
        let message = new_message(&room_state, room_owner_key, &signing_key, content);

        // Sign the message
        let auth_message =
            river_core::room_state::message::AuthorizedMessageV1::new(message, &signing_key);
        let action_message_id = auth_message.id();

        // Check if we need to re-add ourselves (pruned for inactivity)
        let (members_delta, member_info_delta) =
            self.build_rejoin_delta(&room_state, room_owner_key, &signing_key);

        // Create a delta with the reaction action
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth_message]),
            members: members_delta,
            member_info: member_info_delta,
            ..Default::default()
        };

        // Apply the delta to our local state for validation
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        room_state
            .apply_delta(&room_state.clone(), &params, &Some(delta.clone()))
            .map_err(|e| anyhow!("Failed to apply reaction delta: {:?}", e))?;
        refuse_if_dropped(&room_state, &action_message_id)?;

        // Update the stored state
        self.storage.update_room_state(room_owner_key, room_state)?;

        // Send the delta to the network
        self.send_delta(room_owner_key, delta).await
    }

    /// Remove a reaction from a message
    pub async fn remove_reaction(
        &self,
        room_owner_key: &VerifyingKey,
        target_message_id: river_core::room_state::message::MessageId,
        emoji: String,
    ) -> Result<()> {
        info!(
            "Removing reaction '{}' in room owned by: {}",
            emoji,
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Get signing key from storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to remove reactions.")
        })?;
        let (signing_key, _, _contract_key_str) = room_data;

        // Fetch fresh state from network so build_rejoin_delta can detect pruning
        let mut room_state = self.get_room(room_owner_key, false).await?;
        refuse_banned_sender(&room_state, room_owner_key, &signing_key.verifying_key())?;

        // Build the action body — plaintext (public) or AES-256-GCM sealed
        // (private). See `edit_message` for the storage / secret rationale.
        let invitation_secrets = self.storage.get_invitation_secrets(room_owner_key)?;
        let content = crate::private_room::build_action_body(
            &room_state,
            room_owner_key,
            &signing_key,
            &invitation_secrets,
            river_core::room_state::content::ActionContentV1::remove_reaction(
                target_message_id,
                emoji,
            ),
        )
        .map_err(|e| anyhow!(e))?;

        // Create the remove_reaction action message
        let message = new_message(&room_state, room_owner_key, &signing_key, content);

        // Sign the message
        let auth_message =
            river_core::room_state::message::AuthorizedMessageV1::new(message, &signing_key);
        let action_message_id = auth_message.id();

        // Check if we need to re-add ourselves (pruned for inactivity)
        let (members_delta, member_info_delta) =
            self.build_rejoin_delta(&room_state, room_owner_key, &signing_key);

        // Create a delta with the remove_reaction action
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth_message]),
            members: members_delta,
            member_info: member_info_delta,
            ..Default::default()
        };

        // Apply the delta to our local state for validation
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        room_state
            .apply_delta(&room_state.clone(), &params, &Some(delta.clone()))
            .map_err(|e| anyhow!("Failed to apply remove_reaction delta: {:?}", e))?;
        refuse_if_dropped(&room_state, &action_message_id)?;

        // Update the stored state
        self.storage.update_room_state(room_owner_key, room_state)?;

        // Send the delta to the network
        self.send_delta(room_owner_key, delta).await
    }

    /// Reply to a message
    pub async fn send_reply(
        &self,
        room_owner_key: &VerifyingKey,
        target_message_id: river_core::room_state::message::MessageId,
        reply_text: String,
    ) -> Result<river_core::room_state::message::MessageId> {
        info!(
            "Sending reply in room owned by: {}",
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Get signing key from storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to send replies.")
        })?;
        let (signing_key, _, _contract_key_str) = room_data;

        // Fetch fresh state from network so build_rejoin_delta can detect pruning
        let mut room_state = self.get_room(room_owner_key, false).await?;
        refuse_banned_sender(&room_state, room_owner_key, &signing_key.verifying_key())?;

        // Decrypt the room's private content BEFORE selecting the reply target:
        // this rebuilds `actions_state` from the decrypted private edit/delete
        // actions, so a target the user already deleted is correctly excluded
        // (`display_messages()` hides it) and an edited target's quoted preview
        // reflects the edit rather than the stale original. Returns the secrets
        // used to decrypt the preview body below (empty map / no-op for a public
        // room, so behaviour there is unchanged).
        let secrets = self.room_display_secrets(room_owner_key, &mut room_state);

        // Find the target message to extract author name and content preview
        let target_msg = room_state
            .recent_messages
            .display_messages()
            .find(|m| m.id() == target_message_id)
            .ok_or_else(|| {
                anyhow!("Target message not found in recent messages. Cannot reply to expired messages via CLI.")
            })?;

        // Decrypt the target author's nickname with the room secrets — in a
        // private room this is sealed, and `build_reply_body` seals it into
        // `ReplyContentV1.target_author_name` and PERSISTS it to contract state.
        // Without decrypting here, the reply's quoted author would read
        // "[Encrypted: N bytes, vN]" to every reader (including the UI) forever.
        // Deliberately NOT run through `display_nickname`: this value is
        // persisted, not printed, and escaping it would corrupt the stored
        // author name for every future reader.
        let target_author_name = room_state
            .member_info
            .canonical(target_msg.message.author)
            .map(|info| unseal_nickname_display(&info.member_info.preferred_nickname, &secrets))
            .unwrap_or_else(|| target_msg.message.author.to_string());

        // Quote the target's plaintext. A PRIVATE target body is decrypted via
        // `secrets`; without this the CLI sealed "<encrypted>" into the reply's
        // `ReplyContentV1`, so the quoted context read "<encrypted>" to every
        // reader forever.
        let target_content_preview: String =
            message_display_text_with_secrets(&room_state, target_msg, &secrets)
                .chars()
                .take(100)
                .collect();

        // Resolve any bare @nickname mentions in the reply body.
        let reply_text = resolve_outgoing_mentions(&room_state, &reply_text);

        // Build the reply body — plaintext (public) or AES-256-GCM sealed
        // (private). See `edit_message` for the storage / secret rationale. The
        // target author name and content preview are sealed alongside the reply
        // text in a private room (they are part of `ReplyContentV1`), so the
        // reply context is not leaked in the clear.
        let invitation_secrets = self.storage.get_invitation_secrets(room_owner_key)?;
        let content = crate::private_room::build_reply_body(
            &room_state,
            room_owner_key,
            &signing_key,
            &invitation_secrets,
            reply_text,
            target_message_id,
            target_author_name,
            target_content_preview,
        )
        .map_err(|e| anyhow!(e))?;

        // Create the reply message
        let message = new_message(&room_state, room_owner_key, &signing_key, content);

        // Sign the message
        let auth_message =
            river_core::room_state::message::AuthorizedMessageV1::new(message, &signing_key);

        // Check if we need to re-add ourselves (pruned for inactivity)
        let (members_delta, member_info_delta) =
            self.build_rejoin_delta(&room_state, room_owner_key, &signing_key);

        // Capture the ID before `auth_message` moves into the delta below.
        // Callers need it to act on their own reply afterwards -- editing it,
        // deleting it, or tracking whether it is still present.
        let reply_message_id = auth_message.id();

        // Create a delta with the reply message
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth_message]),
            members: members_delta,
            member_info: member_info_delta,
            ..Default::default()
        };

        // Apply the delta to our local state for validation
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        room_state
            .apply_delta(&room_state.clone(), &params, &Some(delta.clone()))
            .map_err(|e| anyhow!("Failed to apply reply delta: {:?}", e))?;
        refuse_if_dropped(&room_state, &reply_message_id)?;

        // Update the stored state
        self.storage.update_room_state(room_owner_key, room_state)?;

        // Send the delta to the network, then hand back the new message's ID.
        self.send_delta(room_owner_key, delta).await?;
        Ok(reply_message_id)
    }

    /// Helper to send a delta to the network.
    /// Assumes migration has already been triggered by the caller (via get_room
    /// or ensure_room_migrated), so owner_vk_to_contract_key returns the correct key.
    async fn send_delta(
        &self,
        room_owner_key: &VerifyingKey,
        delta: ChatRoomStateV1Delta,
    ) -> Result<()> {
        let contract_key = self
            .contract_key_for(room_owner_key, KeyIntent::Write)
            .await?;

        // Serialize the delta
        let delta_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&delta, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize delta: {}", e))?;
            buf
        };

        // `ContractKey` is `Copy`, so it stays usable for the wait below.
        let update_request = ContractRequest::Update {
            key: contract_key,
            data: UpdateData::Delta(delta_bytes.into()),
        };

        let client_request = ClientRequest::ContractOp(update_request);

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(client_request)
            .await
            .map_err(|e| anyhow!("Failed to send update request: {}", e))?;

        await_update_response(&mut web_api, &contract_key).await?;
        info!(
            "Action sent successfully to contract: {}",
            contract_key.id()
        );
        Ok(())
    }

    /// Stream messages from a room by polling for updates
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_messages(
        &self,
        room_owner_key: &VerifyingKey,
        poll_interval_ms: u64,
        timeout_secs: u64,
        max_messages: usize,
        initial_messages: usize,
        format: OutputFormat,
        events: &crate::stream_events::EventSelection,
    ) -> Result<()> {
        // Get the contract key for the room
        let room = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found in local storage. You may need to create or join it first.")
        })?;

        let (_signing_key, _room_state, contract_key_str) = room;
        let _contract_key = contract_key_str.clone();

        // Print header for human format
        if matches!(format, OutputFormat::Human) {
            eprintln!(
                "Streaming messages from room {} (press Ctrl+C to stop)...\n",
                bs58::encode(room_owner_key.as_bytes()).into_string()
            );
        }

        // Track seen messages: key -> last-emitted effective content, so a later
        // edit (content change) is detected and re-emitted, not just new ids.
        let mut seen_messages: HashMap<String, String> = HashMap::new();
        // Messages for which a deletion has already been emitted, or must never be
        // (one-shot). `seed_stream` pre-fills it with every message the stream did
        // not show at start, because it records the whole window as seen — see
        // there.
        let mut deleted_emitted: HashSet<String> = HashSet::new();
        // Reactions fingerprint per SURFACED message, so a reaction added/removed
        // AFTER the message was streamed surfaces as a `reaction` event
        // (freenet/river#325). Seeded for messages shown at start (below) and for
        // messages emitted live by emit_new_and_edited (which seeds as it emits);
        // emit_reaction_changes only acts on messages already in this map, so a
        // brand-new message's initial reactions are not re-emitted as a change.
        let mut seen_reactions: HashMap<String, String> = HashMap::new();
        // Opt-in membership / ban / nickname / config events (`--events`,
        // freenet/river#1178). Inert without the flag: no baseline, no output.
        let mut room_events = crate::stream_events::RoomEventTracker::new(events);
        let mut new_message_count = 0;
        let start_time = std::time::Instant::now();

        // Record what the room already holds before streaming, so the first poll
        // does not report it as new. See `seed_stream`. A failure here is not
        // fatal — the loop retries — and until a fetch succeeds the stream simply
        // is not seeded yet; the first successful poll seeds instead of emitting.
        let mut seeded = false;
        match self.get_room(room_owner_key, false).await {
            Ok(mut room_state) => {
                let secrets = self.room_display_secrets(room_owner_key, &mut room_state);
                Self::seed_stream(
                    &room_state,
                    &secrets,
                    initial_messages,
                    &mut seen_messages,
                    &mut deleted_emitted,
                    &mut seen_reactions,
                    room_owner_key,
                    &format,
                    events,
                )?;
                seeded = true;
                room_events.seed(&room_state, room_owner_key);
            }
            // Once, on stderr: this used to exit with `-i N`, and it is now a
            // silent retry unless said. Later poll failures stay at `debug!`, as
            // they always have.
            Err(e) => eprintln!("note: could not fetch room state yet ({e}); will keep polling"),
        }

        // Set up Ctrl+C handler
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::mpsc::channel(1);

        // Spawn task to handle Ctrl+C
        tokio::spawn(async move {
            tokio::signal::ctrl_c().await.ok();
            let _ = shutdown_tx.send(()).await;
        });

        // River can re-key the room contract while this runs. See
        // `crate::pointer::Recheck`.
        let mut next_recheck = std::time::Instant::now() + recheck_delay();

        // Main polling loop
        loop {
            // Check for shutdown signal
            if shutdown_rx.try_recv().is_ok() {
                if matches!(format, OutputFormat::Human) {
                    eprintln!("\nStopped monitoring.");
                }
                return Ok(());
            }

            // Check timeout
            if timeout_secs > 0 && start_time.elapsed().as_secs() >= timeout_secs {
                debug!("Timeout reached, exiting stream");
                return Ok(());
            }

            // Check max messages
            if max_messages > 0 && new_message_count >= max_messages {
                debug!("Maximum message count reached, exiting stream");
                return Ok(());
            }

            if std::time::Instant::now() >= next_recheck {
                next_recheck = std::time::Instant::now() + recheck_delay();
                Self::act_on_recheck(self.recheck_room_anchor().await)?;
            }

            // Poll for new + edited messages. emit_new_and_edited re-emits a
            // message whose effective content changed (an edit) and emits ones
            // not seen before; it respects max_messages for NEW messages.
            match self.get_room(room_owner_key, false).await {
                Ok(mut room_state) if !seeded => {
                    let secrets = self.room_display_secrets(room_owner_key, &mut room_state);
                    Self::seed_stream(
                        &room_state,
                        &secrets,
                        initial_messages,
                        &mut seen_messages,
                        &mut deleted_emitted,
                        &mut seen_reactions,
                        room_owner_key,
                        &format,
                        events,
                    )?;
                    seeded = true;
                    room_events.seed(&room_state, room_owner_key);
                }
                Ok(mut room_state) => {
                    // Decrypt private-room content for display (no-op for public rooms).
                    let secrets = self.room_display_secrets(room_owner_key, &mut room_state);
                    Self::emit_new_and_edited(
                        &room_state,
                        &mut seen_messages,
                        &mut deleted_emitted,
                        &mut seen_reactions,
                        room_owner_key,
                        &format,
                        events,
                        max_messages,
                        &mut new_message_count,
                        &secrets,
                    )?;
                    Self::emit_deletions(
                        &room_state,
                        &seen_messages,
                        &mut deleted_emitted,
                        room_owner_key,
                        &format,
                        events,
                        &secrets,
                    )?;
                    // Surface reactions added/removed since a message was already
                    // streamed. Runs AFTER emit_new_and_edited so a brand-new
                    // message is seeded (not re-emitted) on the same poll.
                    Self::emit_reaction_changes(
                        &room_state,
                        &mut seen_reactions,
                        room_owner_key,
                        &format,
                        events,
                        &secrets,
                    )?;
                    room_events.emit(&room_state, room_owner_key, &format, &secrets)?;
                    if max_messages > 0 && new_message_count >= max_messages {
                        return Ok(());
                    }
                }
                Err(e) => {
                    // Log error but continue polling
                    debug!("Error fetching room state: {}", e);
                }
            }

            // Wait for the next poll — but never past the next re-check. With a
            // `--poll-interval` longer than the re-check interval, sleeping the full
            // interval would hold off noticing a re-key for as long as the interval
            // (an hour, for an hourly poll). The cost is an extra poll at each
            // re-check for such streams, which is one GET every few minutes.
            let until_recheck = next_recheck.saturating_duration_since(std::time::Instant::now());
            tokio::time::sleep(
                std::time::Duration::from_millis(poll_interval_ms).min(until_recheck),
            )
            .await;
        }
    }

    /// Seed a polling stream with what the room already holds: every current
    /// message is recorded as seen, and only the last `initial_messages` are
    /// printed.
    ///
    /// Seeding the WHOLE window is the point, and it is what this used to get
    /// wrong. The startup code recorded only the messages it displayed, so with
    /// the default `--initial-messages 0` it recorded nothing, and the first poll
    /// reported every recent message in the room as new; with `-i 5` it reported
    /// all but five of them. That was an annoyance while restarts were rare. Once
    /// a stream exits to be restarted on every room-contract re-key
    /// (freenet/river#694), it would dump the room's recent history into a bot on
    /// every re-key. The subscription path already seeds the whole window; this
    /// brings polling into line.
    ///
    /// Deletions are suppressed for every message not shown, so a later deletion
    /// of one the consumer never received is not reported. Reaction fingerprints
    /// are seeded only for the messages actually shown. Both follow the rules the
    /// subscription path already uses.
    #[allow(clippy::too_many_arguments)]
    fn seed_stream(
        room_state: &ChatRoomStateV1,
        secrets: &HashMap<u32, [u8; 32]>,
        initial_messages: usize,
        seen_messages: &mut HashMap<String, String>,
        deleted_emitted: &mut HashSet<String>,
        seen_reactions: &mut HashMap<String, String>,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        events: &crate::stream_events::EventSelection,
    ) -> Result<()> {
        let all_msgs: Vec<_> = room_state.recent_messages.display_messages().collect();
        for msg in &all_msgs {
            seen_messages.insert(
                monitor_seen_key(msg),
                message_display_text_with_secrets(room_state, msg, secrets),
            );
        }
        let start = all_msgs.len().saturating_sub(initial_messages);
        // Recording every message as seen is what stops the first poll replaying
        // history, but it also makes each of them eligible for a `delete` event.
        // Suppress that for every message NOT shown now, exactly as the
        // subscription path does (#324): a consumer must never be told a message
        // it never received was deleted.
        let shown_keys: HashSet<String> = all_msgs[start..]
            .iter()
            .map(|m| monitor_seen_key(m))
            .collect();
        deleted_emitted.extend(deletions_to_suppress_at_start(
            &room_state.recent_messages.messages,
            &shown_keys,
        ));
        for msg in &all_msgs[start..] {
            seen_reactions.insert(
                monitor_seen_key(msg),
                reactions_fingerprint(room_state.recent_messages.reactions(&msg.id())),
            );
            if events.contains(crate::stream_events::StreamEventKind::Messages) {
                Self::output_message(room_state, msg, room_owner_key, format, false, secrets)?;
            }
        }
        Ok(())
    }

    /// Scan the room's display messages and emit any that are NEW or whose
    /// effective content changed (an EDIT) since last seen. `seen` maps each
    /// message's dedup key to the content last emitted for it, so a later edit
    /// is detected as a content change. `new_count` is incremented only for new
    /// messages (edits don't count toward `max_new`); when `max_new > 0` the
    /// scan stops once that many new messages have been emitted this session.
    ///
    /// This is the shared core of both monitor paths (polling `stream_messages`
    /// and subscription-based `monitor`); before it, edits never surfaced in
    /// either stream because dedup keyed on identity alone. freenet/river —
    /// Rogue Worm report.
    // The monitor's per-message tracking state (seen content, emitted deletions,
    // seeded reaction fingerprints) is passed as separate &mut maps rather than a
    // bundled struct to keep the data-flow of each tracking dimension explicit at
    // the call sites — matching the existing edit/deletion design.
    #[allow(clippy::too_many_arguments)]
    fn emit_new_and_edited(
        room_state: &ChatRoomStateV1,
        seen: &mut HashMap<String, String>,
        deleted_emitted: &mut HashSet<String>,
        seen_reactions: &mut HashMap<String, String>,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        events: &crate::stream_events::EventSelection,
        max_new: usize,
        new_count: &mut usize,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<()> {
        for msg in room_state.recent_messages.display_messages() {
            let key = monitor_seen_key(msg);
            let content = message_display_text_with_secrets(room_state, msg, secrets);
            let is_edit = match classify_seen(seen, &key, &content) {
                EmitKind::Unchanged => continue,
                EmitKind::Edited => true,
                EmitKind::New => false,
            };
            if events.contains(crate::stream_events::StreamEventKind::Messages) {
                Self::output_message(room_state, msg, room_owner_key, format, is_edit, secrets)?;
            }
            // Surfacing a message (showing it new OR as an edit) lifts any
            // start-time delete-suppression: a now-surfaced message's later
            // deletion MUST be reportable. Without this, an unshown pre-existing
            // message edited then deleted live would emit the edit but silently
            // swallow the delete (#324 re-review).
            deleted_emitted.remove(&key);
            // Surfacing a message also seeds its reactions fingerprint, so a
            // reaction added AFTER this point surfaces (emit_reaction_changes only
            // acts on surfaced messages), while the reactions carried by the
            // message/edit event just emitted are NOT re-emitted as a change. The
            // current fingerprint is the right seed: the reactions output here are
            // current, so emit_reaction_changes sees no change on this pass.
            // freenet/river#325.
            seen_reactions.insert(
                key.clone(),
                reactions_fingerprint(room_state.recent_messages.reactions(&msg.id())),
            );
            seen.insert(key, content);
            if !is_edit {
                *new_count += 1;
                if max_new > 0 && *new_count >= max_new {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Emit a deletion event for any previously-surfaced message that has since
    /// been deleted (once per message). Deleted messages are excluded from
    /// `display_messages`, so `emit_new_and_edited` never sees them — this is
    /// the only path that surfaces a deletion to the stream.
    ///
    /// `deleted_emitted` doubles as the suppression set: it is pre-seeded with
    /// every pre-existing message NOT shown at start, and `emit_new_and_edited`
    /// removes a key when it later surfaces that message (so its deletion
    /// becomes reportable). A key is added here once its deletion is emitted, so
    /// the event fires at most once. freenet/river#323 (#324 review).
    fn emit_deletions(
        room_state: &ChatRoomStateV1,
        seen: &HashMap<String, String>,
        deleted_emitted: &mut HashSet<String>,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        events: &crate::stream_events::EventSelection,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<()> {
        // We can only report a deletion while the original message is still in
        // the recent-messages window. If a message is pruned out of the window
        // (max_recent_messages) and only then deleted, no event is emitted —
        // acceptable for a bounded live stream.
        for msg in &room_state.recent_messages.messages {
            if !room_state.recent_messages.is_deleted(&msg.id()) {
                continue;
            }
            let key = monitor_seen_key(msg);
            if should_emit_deletion(seen, deleted_emitted, &key) {
                if events.contains(crate::stream_events::StreamEventKind::Deletes) {
                    Self::output_deletion(room_state, msg, room_owner_key, format, secrets)?;
                }
                deleted_emitted.insert(key);
            }
        }
        Ok(())
    }

    /// Emit a `reaction` event for any SURFACED message whose reactions changed
    /// since last recorded (a reaction added or removed live, after the message
    /// was already streamed). `seen_reactions` holds a fingerprint ONLY for
    /// surfaced messages — those shown at start, or emitted live by
    /// `emit_new_and_edited` (which seeds the fingerprint as it emits). A message
    /// absent from the map was never surfaced (e.g. room history outside the
    /// `--subscribe` initial window), so a reaction to it is NOT emitted — the
    /// same "only for messages the stream displayed" rule the deletion path
    /// follows (#324). Only a *change* to a surfaced message emits.
    ///
    /// This is the reaction counterpart of `emit_new_and_edited` (edits) and
    /// `emit_deletions` (deletions). It must run AFTER `emit_new_and_edited` so a
    /// brand-new message that path just emitted (and seeded) is already in
    /// `seen_reactions`, and the reactions it carried are never re-emitted as a
    /// spurious change. freenet/river#325.
    fn emit_reaction_changes(
        room_state: &ChatRoomStateV1,
        seen_reactions: &mut HashMap<String, String>,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        events: &crate::stream_events::EventSelection,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<()> {
        for msg in room_state.recent_messages.display_messages() {
            let key = monitor_seen_key(msg);
            let fingerprint =
                reactions_fingerprint(room_state.recent_messages.reactions(&msg.id()));
            match classify_reaction(seen_reactions, &key, &fingerprint) {
                // Not surfaced by the stream → never seed or emit here.
                ReactionEmit::NotSurfaced => continue,
                ReactionEmit::Unchanged => continue,
                ReactionEmit::Changed => {
                    if events.contains(crate::stream_events::StreamEventKind::Reactions) {
                        Self::output_reaction_change(
                            room_state,
                            msg,
                            room_owner_key,
                            format,
                            secrets,
                        )?;
                    }
                }
            }
            seen_reactions.insert(key, fingerprint);
        }
        Ok(())
    }

    /// Emit a `reaction` event carrying the message's *current* reactions, so a
    /// downstream relay can reconcile the new state without tracking per-reactor
    /// deltas. JSON `type: "reaction"`; the human line is `[reaction]`-prefixed.
    /// Both maps are empty when the last reaction was removed. freenet/river#325.
    ///
    /// Two fields describe the reactions:
    /// * `reactions` — `emoji -> count`, unchanged for existing consumers.
    /// * `reactors`  — `emoji -> [member_id]`, who actually reacted.
    ///
    /// CAUTION: `author` (and `author_verifying_key`) is the author of the
    /// message that was REACTED TO, not the person who reacted. A reaction event
    /// is emitted against the target message, so anything attributing the
    /// reaction itself must read `reactors`; `author` will name an innocent
    /// party.
    fn output_reaction_change(
        room_state: &ChatRoomStateV1,
        msg: &river_core::room_state::message::AuthorizedMessageV1,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<()> {
        println!(
            "{}",
            Self::reaction_event_line(room_state, msg, room_owner_key, format, secrets)?
        );
        std::io::stdout().flush()?;
        Ok(())
    }

    /// The exact line `output_reaction_change` prints. Separated from the
    /// `println!` so a test can assert on what a stream consumer actually
    /// receives — the seam that pins the JSON arm to its payload builder, which
    /// is where freenet/river#679's missing field lived.
    fn reaction_event_line(
        room_state: &ChatRoomStateV1,
        msg: &river_core::room_state::message::AuthorizedMessageV1,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<String> {
        Ok(match format {
            OutputFormat::Human => {
                let msg_id = msg.id();
                let reactions = room_state.recent_messages.reactions(&msg_id);
                let author_str = msg.message.author.to_string();
                let datetime: DateTime<Utc> = crate::signed_time::utc_datetime(msg.message.time);
                let local_time: DateTime<Local> = datetime.into();
                let display_name = room_state
                    .member_info
                    .canonical(msg.message.author)
                    .map(|info| {
                        unseal_nickname_display(&info.member_info.preferred_nickname, secrets)
                    })
                    .unwrap_or_else(|| author_str.chars().take(8).collect());
                // Escaped only for this terminal line. The JSON payload builder
                // makes its own separate `unseal_nickname_display` call and keeps
                // the value RAW (attacker-controlled nickname; JSON escaping
                // already makes it safe there).
                let display_name = crate::deputies::display_nickname(&display_name);
                let reactions_str = reactions
                    .map(|r| {
                        if r.is_empty() {
                            "(none)".to_string()
                        } else {
                            let parts: Vec<_> = r
                                .iter()
                                .map(|(emoji, reactors)| format!("{}×{}", emoji, reactors.len()))
                                .collect();
                            parts.join(" ")
                        }
                    })
                    .unwrap_or_else(|| "(none)".to_string());
                format!(
                    "[reaction] [{} - {}]: {}",
                    local_time.format("%H:%M:%S"),
                    display_name,
                    reactions_str
                )
            }
            OutputFormat::Json => serde_json::to_string(&reaction_event_json(
                room_state,
                msg,
                room_owner_key,
                secrets,
            ))?,
        })
    }

    /// Emit a deletion event (the message's content is gone, so only its
    /// identity/author/time are reported). JSON `type: "delete"`; human line is
    /// `[deleted]`-prefixed. freenet/river#323.
    fn output_deletion(
        room_state: &ChatRoomStateV1,
        msg: &river_core::room_state::message::AuthorizedMessageV1,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<()> {
        println!(
            "{}",
            Self::deletion_event_line(room_state, msg, room_owner_key, format, secrets)?
        );
        std::io::stdout().flush()?;
        Ok(())
    }

    /// The exact line `output_deletion` prints — see `reaction_event_line` for
    /// why this is separated from the `println!`.
    fn deletion_event_line(
        room_state: &ChatRoomStateV1,
        msg: &river_core::room_state::message::AuthorizedMessageV1,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<String> {
        Ok(match format {
            OutputFormat::Human => {
                let author_str = msg.message.author.to_string();
                let datetime: DateTime<Utc> = crate::signed_time::utc_datetime(msg.message.time);
                let local_time: DateTime<Local> = datetime.into();
                let display_name = room_state
                    .member_info
                    .canonical(msg.message.author)
                    .map(|info| {
                        unseal_nickname_display(&info.member_info.preferred_nickname, secrets)
                    })
                    .unwrap_or_else(|| author_str.chars().take(8).collect());
                // Escaped only for this terminal line — see the identical
                // comment in `reaction_event_line`.
                let display_name = crate::deputies::display_nickname(&display_name);
                format!(
                    "[deleted] [{} - {}]: (message deleted)",
                    local_time.format("%H:%M:%S"),
                    display_name
                )
            }
            OutputFormat::Json => serde_json::to_string(&deletion_event_json(
                room_state,
                msg,
                room_owner_key,
                secrets,
            ))?,
        })
    }

    /// Helper function to output a message in the requested format.
    ///
    /// `is_edit` marks a re-emission of a message whose content changed since it
    /// was first streamed (the monitor's edit detection): the JSON `type`
    /// becomes `"edit"` and the human line is prefixed so a downstream relay can
    /// tell an edit from a fresh message.
    ///
    /// Note `type: "edit"` differs from the `edited` boolean: `edited` is true
    /// whenever an edit action exists for the message (so a message already
    /// edited *before* the stream first saw it is emitted once as
    /// `type: "message"` with `edited: true`), whereas `type: "edit"` marks a
    /// re-emission triggered by a content change observed live.
    fn output_message(
        room_state: &ChatRoomStateV1,
        msg: &river_core::room_state::message::AuthorizedMessageV1,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        is_edit: bool,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<()> {
        println!(
            "{}",
            Self::message_event_line(room_state, msg, room_owner_key, format, is_edit, secrets)?
        );
        // Flush stdout immediately for real-time output
        std::io::stdout().flush()?;
        Ok(())
    }

    /// The exact line `output_message` prints — see `reaction_event_line` for
    /// why this is separated from the `println!`.
    fn message_event_line(
        room_state: &ChatRoomStateV1,
        msg: &river_core::room_state::message::AuthorizedMessageV1,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        is_edit: bool,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<String> {
        Ok(match format {
            OutputFormat::Human => {
                // Computed in this arm, not before the `match`: the JSON payload
                // builder recomputes what it needs, and hoisting these would make
                // the JSON path decrypt a private-room reply and unseal a nickname
                // for values it never reads.
                let msg_id = msg.id();
                let edited = room_state.recent_messages.is_edited(&msg_id);
                let reactions = room_state.recent_messages.reactions(&msg_id);
                let reply = reply_context_display_with_secrets(room_state, msg, secrets);
                let author_str = msg.message.author.to_string();
                let author_short = author_str.chars().take(8).collect::<String>();

                // Get nickname if available (decrypted for a private room).
                // Escaped for this HUMAN-only line — the JSON payload builder
                // makes its own separate `unseal_nickname_display` call and
                // stays raw (attacker-controlled nickname; JSON escaping
                // already makes it safe there).
                let nickname = room_state
                    .member_info
                    .canonical(msg.message.author)
                    .map(|info| {
                        crate::deputies::display_nickname(&unseal_nickname_display(
                            &info.member_info.preferred_nickname,
                            secrets,
                        ))
                    })
                    .unwrap_or(author_short);

                let datetime: DateTime<Utc> = crate::signed_time::utc_datetime(msg.message.time);
                let local_time: DateTime<Local> = datetime.into();

                let edited_indicator = if edited { " (edited)" } else { "" };
                // Re-emission of an edited message — distinguish it from a fresh
                // one for a downstream relay reading the human stream.
                let edit_prefix = if is_edit { "[edit] " } else { "" };
                let reply_prefix = reply_prefix_display(&reply);
                let reactions_str = reactions
                    .map(|r| {
                        if r.is_empty() {
                            String::new()
                        } else {
                            let parts: Vec<_> = r
                                .iter()
                                .map(|(emoji, reactors)| format!("{}×{}", emoji, reactors.len()))
                                .collect();
                            format!(" [{}]", parts.join(" "))
                        }
                    })
                    .unwrap_or_default();

                // A message can itself `@mention` someone, and that mentioned
                // member's nickname is attacker-controlled — a SEPARATE call
                // from the JSON payload builder's own `content` (which still
                // uses the raw helper), escaping only the substituted mention
                // name for this line (freenet/river#474).
                let content_for_terminal =
                    message_display_text_for_terminal(room_state, msg, secrets);

                format!(
                    "{}[{} - {}]: {}{}{}{}",
                    edit_prefix,
                    local_time.format("%H:%M:%S"),
                    nickname,
                    reply_prefix,
                    content_for_terminal,
                    edited_indicator,
                    reactions_str
                )
            }
            OutputFormat::Json => serde_json::to_string(&message_event_json(
                room_state,
                msg,
                room_owner_key,
                is_edit,
                secrets,
            ))?,
        })
    }

    /// Set the current user's nickname in a room
    pub async fn set_nickname(
        &self,
        room_owner_key: &VerifyingKey,
        new_nickname: String,
    ) -> Result<()> {
        info!(
            "Setting nickname to '{}' in room owned by: {}",
            new_nickname,
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Get signing key from storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to change your nickname.")
        })?;
        let (signing_key, _, _contract_key_str) = room_data;

        // Fetch fresh state from network so build_rejoin_delta can detect pruning
        let room_state = self.get_room(room_owner_key, false).await?;

        let my_member_id = signing_key.verifying_key().into();

        // The room's `max_nickname_size` is a client rule, checked before
        // signing (the contract holds nicknames only to a fixed ceiling).
        nickname_edit_refusal(&room_state, &new_nickname)?;

        // Seal the nickname for the room's privacy mode. In a PRIVATE room the
        // nickname MUST be AES-256-GCM sealed under the room secret — sending
        // it as plaintext (the previous unconditional `SealedBytes::public`)
        // silently deanonymised the member: the contract's `member_info`
        // validation only checks signature + declared length, so the plaintext
        // was accepted and published into the private room's state for every
        // peer to read. Errors (rather than leaks) if the secret isn't available
        // yet.
        let invitation_secrets = self.storage.get_invitation_secrets(room_owner_key)?;
        let secrets = crate::private_room::collect_secrets_for_room(
            &room_state,
            room_owner_key,
            &signing_key,
            &invitation_secrets,
        );
        let sealed_nickname = crate::private_room::seal_field_for_room(
            &room_state,
            &secrets,
            new_nickname.as_bytes(),
        )
        .map_err(|e| anyhow!(e))?;

        // Find our current member info to get the version AND our existing
        // deputy grants — republishing member_info replaces the whole signed
        // record, so we must carry `deputies` forward or a nickname change would
        // silently revoke every deputy we appointed (#410). Routes through the
        // shared `resolve_own_member_info_base` (canonical, #411 round 8 item A)
        // so a duplicate-holding state can't resurrect a revoked record.
        let current_self_info = resolve_own_member_info_base(&room_state, my_member_id);
        let current_version = current_self_info
            .as_ref()
            .map(|info| info.version)
            .unwrap_or(0);
        let existing_deputies = current_self_info
            .map(|info| info.deputies)
            .unwrap_or_default();

        // Create new member info with incremented version
        let new_member_info = MemberInfo {
            member_id: my_member_id,
            version: current_version + 1,
            preferred_nickname: sealed_nickname,
            deputies: existing_deputies,
            kem_public_key: river_core::pq_kem::published_kem_public_key(&signing_key),
        };

        // Sign with our member key
        let authorized_member_info =
            AuthorizedMemberInfo::new_with_member_key(new_member_info, &signing_key);

        // Check if we need to re-add ourselves (pruned for inactivity)
        let (members_delta, _) = self.build_rejoin_delta(&room_state, room_owner_key, &signing_key);
        // The contract silently skips the record of a key that is not in the
        // room, so refuse one that cannot rejoin either.
        authorize_send(
            &room_state,
            room_owner_key,
            &signing_key.verifying_key(),
            members_delta.as_ref(),
        )?;

        let (delta, room_state) = own_record_update(
            &room_state,
            room_owner_key,
            &signing_key,
            authorized_member_info,
            members_delta,
        )?;

        // Serialize the delta
        let delta_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&delta, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize delta: {}", e))?;
            buf
        };

        // Get contract key and send the update
        let contract_key = self
            .contract_key_for(room_owner_key, KeyIntent::Write)
            .await?;

        // `ContractKey` is `Copy`, so it stays usable for the wait below.
        let update_request = ContractRequest::Update {
            key: contract_key,
            data: UpdateData::Delta(delta_bytes.into()),
        };

        let client_request = ClientRequest::ContractOp(update_request);

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(client_request)
            .await
            .map_err(|e| anyhow!("Failed to send update request: {}", e))?;

        await_update_response(&mut web_api, &contract_key).await?;
        info!(
            "Nickname updated successfully for contract: {}",
            contract_key.id()
        );

        // Stored only once the node has accepted the change, so a failed
        // command leaves the old nickname in place (also when only the answer
        // was lost; running it again repairs that). The nickname is kept so a
        // later rejoin (after an inactivity prune) restores it instead of
        // "Member".
        self.storage
            .update_room_state(room_owner_key, room_state)
            .and_then(|()| {
                self.storage
                    .update_self_nickname(room_owner_key, &signing_key, &new_nickname)
            })
            .context("The nickname was changed in the room, but could not be saved locally")?;
        Ok(())
    }

    /// Ban a member from the room
    ///
    /// The banning member must be either the room owner or an upstream member in the
    /// invite chain of the member being banned.
    pub async fn ban_member(
        &self,
        room_owner_key: &VerifyingKey,
        member_id_short: &str,
    ) -> Result<BanKind> {
        self.ban_member_with_safety(room_owner_key, member_id_short, BanSafety::default())
            .await
    }

    /// Ban with fail-closed safety predicates evaluated against the same fresh
    /// room state used to construct the signed ban delta.
    pub async fn ban_member_with_safety(
        &self,
        room_owner_key: &VerifyingKey,
        member_id_short: &str,
        safety: BanSafety,
    ) -> Result<BanKind> {
        info!(
            "Banning member '{}' from room owned by: {}",
            member_id_short,
            bs58::encode(room_owner_key.as_bytes()).into_string()
        );

        // Get the signing key from storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to ban members.")
        })?;
        let (signing_key, _stored_state, _contract_key_str) = room_data;

        // Fetch fresh room state from the network
        let room_state = self.get_room(room_owner_key, false).await?;

        let my_member_id: MemberId = signing_key.verifying_key().into();

        let banned_member_id = ban_preflight(
            &room_state,
            my_member_id,
            room_owner_key,
            member_id_short,
            safety,
        )?;

        info!("Banning member with ID: {}", banned_member_id.to_string());

        // A present member gets a permanent UserBan. A provisional (open
        // admission) target goes on the room's provisional ban list instead:
        // a throwaway proof-of-work key is cheap to mint, so spending the
        // room's small `max_user_bans` budget on each one would evict the
        // bans that matter.
        let (kind, delta) = plan_ban(
            &room_state,
            room_owner_key,
            my_member_id,
            &signing_key,
            banned_member_id,
            crate::signed_time::now(),
        )?;

        // Serialize the delta
        let delta_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&delta, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize delta: {}", e))?;
            buf
        };

        // Get contract key and send the update
        let contract_key = self
            .contract_key_for(room_owner_key, KeyIntent::Write)
            .await?;

        // `ContractKey` is `Copy`, so it stays usable for the wait below.
        let update_request = ContractRequest::Update {
            key: contract_key,
            data: UpdateData::Delta(delta_bytes.into()),
        };

        let client_request = ClientRequest::ContractOp(update_request);

        {
            let mut web_api = self.web_api.lock().await;
            web_api
                .send(client_request)
                .await
                .map_err(|e| anyhow!("Failed to send update request: {}", e))?;

            await_update_response(&mut web_api, &contract_key).await?;
        }

        // The contract can drop a ban it cannot hold (a full provisional ban
        // list ranks the new ban lowest) while still answering success, so
        // read the room back and confirm the ban landed.
        let after = self.get_room(room_owner_key, false).await?;
        ban_held_check(&after, kind, banned_member_id)?;
        info!(
            "Ban applied successfully for contract: {}",
            contract_key.id()
        );
        Ok(kind)
    }

    /// Sponsor a provisional (open-admission) member: sign an ordinary
    /// membership record for their existing key, invited by the signing key in
    /// use. The record supersedes their provisional entry; their key and
    /// messages are kept. See [`sponsor_preflight`] for the refusals.
    pub async fn sponsor_member(
        &self,
        room_owner_key: &VerifyingKey,
        target: &str,
    ) -> Result<MemberId> {
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to sponsor members.")
        })?;
        let (signing_key, _stored_state, _contract_key_str) = room_data;
        let room_state = self.get_room(room_owner_key, false).await?;

        let me: MemberId = signing_key.verifying_key().into();
        let owner_id: MemberId = room_owner_key.into();
        let (target_id, target_vk) = sponsor_preflight(&room_state, me, owner_id, target)?;
        info!("Sponsoring provisional member with ID: {}", target_id);

        let delta = sponsor_delta(owner_id, me, &signing_key, target_vk);
        let delta_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&delta, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize delta: {}", e))?;
            buf
        };
        let contract_key = self
            .contract_key_for(room_owner_key, KeyIntent::Write)
            .await?;
        let update_request = ContractRequest::Update {
            key: contract_key,
            data: UpdateData::Delta(delta_bytes.into()),
        };
        let mut web_api = self.web_api.lock().await;
        web_api
            .send(ClientRequest::ContractOp(update_request))
            .await
            .map_err(|e| anyhow!("Failed to send update request: {}", e))?;
        await_update_response(&mut web_api, &contract_key).await?;
        Ok(target_id)
    }

    /// Deputize a member (#410): grant them authority to ban within the
    /// caller's invite subtree. Implemented by republishing the caller's own
    /// `MemberInfo` at `version + 1` with the target added to `deputies`.
    pub async fn deputize(
        &self,
        room_owner_key: &VerifyingKey,
        member_id_short: &str,
    ) -> Result<()> {
        self.update_own_deputies(room_owner_key, member_id_short, true)
            .await
    }

    /// Revoke a member's deputy authority (#410). Their prior bans stop
    /// enforcing on the contract once this republish converges. Implemented by
    /// republishing the caller's own `MemberInfo` at `version + 1` with the
    /// target removed from `deputies`.
    pub async fn revoke_deputy(
        &self,
        room_owner_key: &VerifyingKey,
        member_id_short: &str,
    ) -> Result<()> {
        self.update_own_deputies(room_owner_key, member_id_short, false)
            .await
    }

    /// Shared implementation for [`Self::deputize`] / [`Self::revoke_deputy`].
    /// Republishes the caller's own signed `MemberInfo` at `version + 1` with
    /// `target` added (`add = true`) or removed (`add = false`) from the
    /// `deputies` list, preserving the existing sealed nickname. The update also
    /// carries a join event when it would otherwise prune the caller
    /// ([`own_record_update`]).
    async fn update_own_deputies(
        &self,
        room_owner_key: &VerifyingKey,
        member_id_short: &str,
        add: bool,
    ) -> Result<()> {
        use river_core::room_state::member_info::MAX_DEPUTIES;

        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be a member of the room to manage deputies.")
        })?;
        let (signing_key, _stored_state, _contract_key_str) = room_data;

        let room_state = self.get_room(room_owner_key, false).await?;

        let my_member_id: MemberId = signing_key.verifying_key().into();
        let owner_member_id: MemberId = room_owner_key.into();

        // Load the caller's current signed member_info FIRST: we must preserve the
        // (already-sealed) nickname and version-continuity when republishing, and
        // the revoke path resolves the target against the caller's OWN deputies
        // list (below). Routes through the shared `resolve_own_member_info_base`
        // (canonical, #411 round 8 item A) so a duplicate-holding state can't
        // resurrect a revoked record's deputies at a higher rank.
        let current_self_info = resolve_own_member_info_base(&room_state, my_member_id)
            .ok_or_else(|| {
                anyhow!(
                    "You don't have a member_info entry in this room yet. \
                     Set your nickname first (`member set-nickname`), then retry."
                )
            })?;
        let current_version = current_self_info.version;
        let preferred_nickname = current_self_info.preferred_nickname.clone();
        let mut deputies = current_self_info.deputies.clone();

        // Resolve the target's full MemberId from the short id. Primary: the
        // member_info list (a present member), same lookup as `ban_member`.
        // Revoke fallback (#411 round 4 C): a deputy pruned for inactivity has no
        // member_info but still sits in the caller's signed `deputies` list, so
        // the primary lookup can't find them — match the short id against the
        // caller's own deputies too, so the lingering grant can be revoked
        // (otherwise it silently reactivates if the deputy's membership is later
        // replayed).
        let target = resolve_deputy_target(
            &member_infos_of_present_members(&room_state),
            &deputies,
            member_id_short,
            !add, // allow the own-deputies fallback only when revoking
        )
        .ok_or_else(|| {
            anyhow!(
                "Member '{}' not found. Use 'member list' to see member IDs.",
                member_id_short
            )
        })?;

        if target == my_member_id {
            return Err(anyhow!("You cannot deputize yourself"));
        }
        if target == owner_member_id {
            return Err(anyhow!(
                "The room owner already has full authority; deputizing them is a no-op"
            ));
        }

        if add {
            if deputies.contains(&target) {
                info!("Member is already a deputy; nothing to do");
                return Ok(());
            }
            if deputies.len() >= MAX_DEPUTIES {
                return Err(anyhow!(
                    "You already have the maximum of {} deputies",
                    MAX_DEPUTIES
                ));
            }
            deputies.push(target);
        } else if let Some(pos) = deputies.iter().position(|d| *d == target) {
            deputies.remove(pos);
        } else {
            info!("Member is not currently a deputy; nothing to do");
            return Ok(());
        }

        let new_member_info = MemberInfo {
            member_id: my_member_id,
            version: current_version + 1,
            preferred_nickname,
            deputies,
            kem_public_key: river_core::pq_kem::published_kem_public_key(&signing_key),
        };
        let authorized_member_info =
            AuthorizedMemberInfo::new_with_member_key(new_member_info, &signing_key);

        // A member this update would prune stays in the room. Someone already
        // pruned can still change the record the room kept for them (its
        // deputies' bans count), without coming back.
        let self_vk = signing_key.verifying_key();
        let delta = if room_has_member_key(&room_state, room_owner_key, &self_vk) {
            own_record_update(
                &room_state,
                room_owner_key,
                &signing_key,
                authorized_member_info,
                None,
            )?
            .0
        } else {
            ChatRoomStateV1Delta {
                member_info: Some(vec![authorized_member_info]),
                ..Default::default()
            }
        };
        self.send_delta(room_owner_key, delta).await
    }

    /// Update room configuration. Only the room owner can do this.
    pub async fn update_config(
        &self,
        room_owner_key: &VerifyingKey,
        modify: impl FnOnce(&mut Configuration),
    ) -> Result<()> {
        // Get the signing key from storage
        let room_data = self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found. You must be the room owner to update configuration.")
        })?;
        let (signing_key, _stored_state, _contract_key_str) = room_data;

        // Verify we are the room owner
        let my_vk = signing_key.verifying_key();
        if my_vk != *room_owner_key {
            return Err(anyhow!("Only the room owner can update configuration"));
        }

        // Fetch fresh room state from the network
        let room_state = self.get_room(room_owner_key, false).await?;

        // The same check the UI runs before signing: the room skips (does
        // not reject) a configuration that fails it, so without this the edit
        // would report success and do nothing.
        let new_config = prepare_config_edit(
            &room_state.configuration.configuration,
            room_owner_key,
            modify,
        )?;

        // Sign the new configuration
        let authorized_config = AuthorizedConfigurationV1::new(new_config, &signing_key);

        // Create delta with just the configuration change
        let delta = ChatRoomStateV1Delta {
            configuration: Some(authorized_config),
            ..Default::default()
        };

        // Serialize and send
        let delta_bytes = {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&delta, &mut buf)
                .map_err(|e| anyhow!("Failed to serialize delta: {}", e))?;
            buf
        };

        let contract_key = self
            .contract_key_for(room_owner_key, KeyIntent::Write)
            .await?;

        // `ContractKey` is `Copy`, so it stays usable for the wait below.
        let update_request = ContractRequest::Update {
            key: contract_key,
            data: UpdateData::Delta(delta_bytes.into()),
        };

        let client_request = ClientRequest::ContractOp(update_request);

        let mut web_api = self.web_api.lock().await;
        web_api
            .send(client_request)
            .await
            .map_err(|e| anyhow!("Failed to send update request: {}", e))?;

        await_update_response(&mut web_api, &contract_key).await?;
        info!(
            "Configuration updated successfully for contract: {}",
            contract_key.id()
        );
        Ok(())
    }

    /// Subscribe to a room and stream updates using Freenet subscriptions
    ///
    /// Unlike `stream_messages` which polls, this method subscribes to the contract
    /// and receives push notifications when the contract state changes.
    pub async fn subscribe_and_stream(
        &self,
        room_owner_key: &VerifyingKey,
        timeout_secs: u64,
        max_messages: usize,
        initial_messages: usize,
        format: OutputFormat,
        events: &crate::stream_events::EventSelection,
    ) -> Result<()> {
        // Verify room exists in local storage before attempting to subscribe
        self.storage.get_room(room_owner_key)?.ok_or_else(|| {
            anyhow!("Room not found in local storage. You may need to create or join it first.")
        })?;

        // Print header for human format
        if matches!(format, OutputFormat::Human) {
            eprintln!(
                "Subscribing to room {} (press Ctrl+C to stop)...",
                bs58::encode(room_owner_key.as_bytes()).into_string()
            );
        }

        // Track seen messages: key -> last-emitted effective content, so a later
        // edit (content change) is detected and re-emitted, not just new ids.
        let mut seen_messages: HashMap<String, String> = HashMap::new();
        // Messages for which a deletion has already been emitted (one-shot).
        // Pre-seeded below with deletions that existed at stream start, so only
        // deletions observed live are surfaced.
        let mut deleted_emitted: HashSet<String> = HashSet::new();
        // Track each shown message's reactions fingerprint so a reaction
        // added/removed AFTER it was streamed surfaces as a `reaction` event
        // (freenet/river#325). Seeded ONLY for messages actually shown at start
        // (below) and for messages surfaced live thereafter (lazily by
        // emit_reaction_changes). A reaction on a pre-existing message the stream
        // never showed is therefore NOT surfaced — the same "only for messages
        // the stream displayed" rule the deletion path follows (#324 review).
        let mut seen_reactions: HashMap<String, String> = HashMap::new();
        // Opt-in membership / ban / nickname / config events (`--events`,
        // freenet/river#1178). Inert without the flag: no baseline, no output.
        let mut room_events = crate::stream_events::RoomEventTracker::new(events);
        let mut new_message_count = 0;
        let start_time = std::time::Instant::now();

        // Fetch current room state to pre-populate seen_messages and trigger
        // migration if needed (get_room calls ensure_room_migrated internally).
        let contract_key = self
            .contract_key_for(room_owner_key, KeyIntent::Read)
            .await?;
        let contract_instance_id = *contract_key.id();
        {
            let mut room_state = self.get_room(room_owner_key, false).await?;
            // Decrypt private-room content for display (no-op for public rooms).
            // Must run before the immutable `display_msgs` borrow below.
            let secrets = self.room_display_secrets(room_owner_key, &mut room_state);
            // The starting roster, bans and configuration are the baseline,
            // recorded silently like the seen-message set below.
            room_events.seed(&room_state, room_owner_key);

            // Determine which messages will be displayed initially (the last N
            // non-deleted). Only these count as "shown" for deletion purposes.
            let display_msgs: Vec<_> = room_state.recent_messages.display_messages().collect();
            let display_start = if initial_messages > 0 {
                display_msgs.len().saturating_sub(initial_messages)
            } else {
                display_msgs.len() // display nothing
            };
            let shown_keys: HashSet<String> = display_msgs[display_start..]
                .iter()
                .map(|m| monitor_seen_key(m))
                .collect();

            // Mark ALL non-action messages as seen (key -> effective content),
            // including deleted ones, so old messages aren't re-shown as new
            // (https://github.com/freenet/river/issues/173) and later edits are
            // detected as content changes.
            for msg in &room_state.recent_messages.messages {
                if !msg.message.content.is_action() {
                    seen_messages.insert(
                        monitor_seen_key(msg),
                        message_display_text_with_secrets(&room_state, msg, &secrets),
                    );
                }
            }

            // Suppress live deletion events for every pre-existing message we are
            // NOT showing now (already-deleted ones, and history outside the
            // initial window — including the default initial_messages == 0 which
            // shows nothing). Only deletions of messages the stream actually
            // showed — or emits live later — are surfaced. #324 review.
            deleted_emitted.extend(deletions_to_suppress_at_start(
                &room_state.recent_messages.messages,
                &shown_keys,
            ));

            // Show the last N display messages.
            for (i, msg) in display_msgs.iter().enumerate() {
                if i >= display_start {
                    // Seed the reactions fingerprint for each shown message so
                    // reactions already present at startup aren't re-emitted as a
                    // live change; only later changes to them surface.
                    seen_reactions.insert(
                        monitor_seen_key(msg),
                        reactions_fingerprint(room_state.recent_messages.reactions(&msg.id())),
                    );
                    if events.contains(crate::stream_events::StreamEventKind::Messages) {
                        Self::output_message(
                            &room_state,
                            msg,
                            room_owner_key,
                            &format,
                            false,
                            &secrets,
                        )?;
                    }
                }
            }
        }

        // Responses that arrive before the SUBSCRIBE acknowledgement; drained
        // by the main loop below so none is lost.
        let mut pending: std::collections::VecDeque<HostResponse> =
            std::collections::VecDeque::new();

        // Subscribe to the contract
        {
            let subscribe_request = ContractRequest::Subscribe {
                key: contract_instance_id, // Subscribe uses ContractInstanceId
                summary: None,
            };

            let client_request = ClientRequest::ContractOp(subscribe_request);

            let mut web_api = self.web_api.lock().await;
            web_api
                .send(client_request)
                .await
                .map_err(|e| anyhow!("Failed to send SUBSCRIBE request: {}", e))?;

            // The node's responses share one multiplexed connection, so an
            // UpdateNotification for a contract we are already watching can
            // arrive between our SUBSCRIBE and its acknowledgement. Treating
            // the first message as the answer made that race fatal: the
            // session died with "Unexpected response to SUBSCRIBE request",
            // reconnected, and raced again. On 2026-07-27 that produced 299
            // failures in four hours and up to 184 reconnects in a single
            // hour against the official room (freenet-core#4970), and each
            // reconnect dragged a catch-up batch behind it.
            //
            // So read until the acknowledgement actually arrives, and keep
            // anything that overtakes it. The PUT path above already tolerates
            // an interleaved UpdateNotification the same way.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(anyhow!("Timeout waiting for SUBSCRIBE response"));
                }
                let response = match tokio::time::timeout(remaining, web_api.recv()).await {
                    Ok(result) => {
                        result.map_err(|e| anyhow!("Failed to receive response: {}", e))?
                    }
                    Err(_) => return Err(anyhow!("Timeout waiting for SUBSCRIBE response")),
                };
                match classify_subscribe_response(&response) {
                    SubscribeAck::Subscribed => {
                        if matches!(format, OutputFormat::Human) {
                            eprintln!("Successfully subscribed. Waiting for updates...\n");
                        }
                        break;
                    }
                    SubscribeAck::Refused => {
                        return Err(anyhow!("Failed to subscribe to contract"))
                    }
                    // Queued rather than dropped: this is a real state change,
                    // and the main loop below drains `pending` before reading
                    // the socket, so it goes through exactly the same handling
                    // it would have had if it arrived a moment later.
                    SubscribeAck::NotYet => {
                        // Bounded because the node feeds this queue and a busy
                        // room can emit a lot inside the handshake window; an
                        // unbounded queue here would be a memory amplification
                        // vector. Collapsing is lossless: the handler below
                        // discards the delta (`let _ = update;`) and re-fetches
                        // authoritative full state, so N queued notifications
                        // produce exactly the same result as one.
                        if pending.len() < MAX_PENDING_DURING_HANDSHAKE {
                            debug!("Response overtook the SUBSCRIBE ack, queuing it");
                            pending.push_back(response);
                        } else {
                            debug!("Response overtook the SUBSCRIBE ack; queue full, collapsing");
                        }
                    }
                }
            }
        }

        // Set up Ctrl+C handler
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::mpsc::channel(1);

        tokio::spawn(async move {
            tokio::signal::ctrl_c().await.ok();
            let _ = shutdown_tx.send(()).await;
        });

        // River can re-key the room contract while this runs. See
        // `crate::pointer::Recheck`.
        let mut next_recheck = std::time::Instant::now() + recheck_delay();

        // Main loop: wait for UpdateNotification messages
        loop {
            // Check for shutdown signal
            if shutdown_rx.try_recv().is_ok() {
                if matches!(format, OutputFormat::Human) {
                    eprintln!("\nStopped monitoring.");
                }
                return Ok(());
            }

            // Check timeout
            if timeout_secs > 0 && start_time.elapsed().as_secs() >= timeout_secs {
                debug!("Timeout reached, exiting subscription stream");
                return Ok(());
            }

            // Check max messages
            if max_messages > 0 && new_message_count >= max_messages {
                debug!("Maximum message count reached, exiting subscription stream");
                return Ok(());
            }

            // Before taking the connection lock: the re-check needs it too.
            if std::time::Instant::now() >= next_recheck {
                next_recheck = std::time::Instant::now() + recheck_delay();
                Self::act_on_recheck(self.recheck_room_anchor().await)?;
                // The re-check's pointer GET reads from the same connection as
                // this subscription, and steps over (discarding) anything else
                // that arrives while it waits — which can be a notification for
                // this very room. Queue one so the handler below re-fetches full
                // state, exactly as if it had arrived; that handler ignores the
                // payload. Without this, a message landing during the re-check
                // would stay unseen until the room's next message.
                pending.push_back(HostResponse::ContractResponse(
                    ContractResponse::UpdateNotification {
                        key: contract_key,
                        update: freenet_stdlib::prelude::UpdateData::Delta(
                            freenet_stdlib::prelude::StateDelta::from(Vec::new()),
                        ),
                    },
                ));
            }

            // Wait for next message with a short timeout to allow checking shutdown.
            //
            // `WebApi::recv()` is documented as not cancellation-safe, but the
            // only thing a cancelled read can lose is a response the node
            // announced with a `StreamHeader`, and it sends that header for
            // `GetResponse` alone (freenet-core's `extract_stream_content`),
            // which this loop does not wait for. A notification over 512 KiB
            // comes as chunks without a header, and those are joined in
            // `WebApi`'s own task, which the timeout does not touch
            // (`a_chunked_notification_survives_cancelled_reads`).
            //
            // The guard is taken in both branches so the notification handler
            // below can still `drop(web_api)` before it calls `get_room`.
            let mut web_api = self.web_api.lock().await;
            let recv_result = if let Some(queued) = pending.pop_front() {
                Ok(Ok(queued))
            } else {
                tokio::time::timeout(std::time::Duration::from_millis(500), web_api.recv()).await
            };

            match recv_result {
                Ok(Ok(HostResponse::ContractResponse(ContractResponse::UpdateNotification {
                    key,
                    update,
                }))) => {
                    // We received an update notification
                    debug!("Received update notification for contract: {}", key.id());

                    // Any notification — a delta (INCLUDING edit/delete/reaction
                    // action deltas) or a full-state update — can change what
                    // should be shown. Rather than parse the delta and skip
                    // actions (which made the stream oblivious to edits), re-fetch
                    // the authoritative full state and emit any NEW or EDITED
                    // messages. Deleted messages are excluded by display_messages
                    // and stay marked seen, so #173 (phantom deleted messages)
                    // still holds. The delta payload itself is advisory here.
                    let _ = update;
                    drop(web_api); // get_room needs the web_api lock
                    match self.get_room(room_owner_key, false).await {
                        Ok(mut room_state) => {
                            // Decrypt private-room content for display (no-op for public rooms).
                            let secrets =
                                self.room_display_secrets(room_owner_key, &mut room_state);
                            Self::emit_new_and_edited(
                                &room_state,
                                &mut seen_messages,
                                &mut deleted_emitted,
                                &mut seen_reactions,
                                room_owner_key,
                                &format,
                                events,
                                max_messages,
                                &mut new_message_count,
                                &secrets,
                            )?;
                            Self::emit_deletions(
                                &room_state,
                                &seen_messages,
                                &mut deleted_emitted,
                                room_owner_key,
                                &format,
                                events,
                                &secrets,
                            )?;
                            // Surface reactions added/removed since a message was
                            // already streamed. Runs AFTER emit_new_and_edited so a
                            // brand-new message is seeded (not re-emitted) here.
                            Self::emit_reaction_changes(
                                &room_state,
                                &mut seen_reactions,
                                room_owner_key,
                                &format,
                                events,
                                &secrets,
                            )?;
                            room_events.emit(&room_state, room_owner_key, &format, &secrets)?;
                        }
                        Err(e) => {
                            debug!("Failed to fetch room state after notification: {}", e);
                        }
                    }
                    if max_messages > 0 && new_message_count >= max_messages {
                        return Ok(());
                    }
                }
                Ok(Ok(other)) => {
                    // Other message type, log and continue
                    debug!("Received unexpected message: {:?}", other);
                }
                Ok(Err(e)) => {
                    // WebSocket error
                    return Err(anyhow!("WebSocket error: {}", e));
                }
                Err(_) => {
                    // Timeout, continue loop (allows checking shutdown signal)
                }
            }
        }
    }
}

/// Resolve the caller's own CANONICAL `member_info` record to republish from —
/// the shared base for `set_nickname`'s nickname change and
/// `update_own_deputies`'s deputy add/revoke. Returns a clone of the winning
/// `MemberInfo` (version, nickname, deputies) so callers can freely rebuild
/// one field.
///
/// Routes through `MemberInfoV1::canonical`, NOT a bare `.find()` (#411 round
/// 8 item A): `verify` deliberately ACCEPTS a state carrying more than one
/// `member_info` record for the same member (migration-safety), so a client
/// can hold such a duplicate-containing state before cleanup runs. A bare
/// first-match `.find()` could then read a LOSING (e.g. revoked) record, and
/// republishing it at `version + 1` would resurrect that losing record at a
/// HIGHER rank — reactivating revoked deputy authority. `canonical` always
/// selects the highest-`member_info_rank` record, matching what
/// `apply_delta` / `summarize` converge on.
fn resolve_own_member_info_base(
    room_state: &ChatRoomStateV1,
    member_id: MemberId,
) -> Option<MemberInfo> {
    room_state
        .member_info
        .canonical(member_id)
        .map(|info| info.member_info.clone())
}

/// The `member_info` records of the owner and present members only. Since
/// freenet/river#702 `member_info` can also hold records of members kept as
/// ban evidence, who are not in the room: a deputy grant, a ban or a mention
/// must not resolve to them by name (the revoke path still finds a removed
/// deputy through the caller's own `deputies`, see [`resolve_deputy_target`]).
fn member_infos_of_present_members(room_state: &ChatRoomStateV1) -> Vec<AuthorizedMemberInfo> {
    let present = room_state.members.members_by_member_id();
    let owner_id = room_state.configuration.configuration.owner_member_id;
    room_state
        .member_info
        .member_info
        .iter()
        .filter(|info| {
            let id = info.member_info.member_id;
            id == owner_id || present.contains_key(&id)
        })
        .cloned()
        .collect()
}

/// Every check `member ban` makes against a fresh room state before it signs
/// anything, and the target it resolves. Pure, so both target kinds (a present
/// member and a provisional, proof-of-work admitted one) are tested without a
/// node. Returns the member id to ban.
fn ban_preflight(
    room_state: &ChatRoomStateV1,
    me: MemberId,
    owner_vk: &VerifyingKey,
    member_id_short: &str,
    safety: BanSafety,
) -> Result<MemberId> {
    let owner_id = MemberId::from(owner_vk);
    // Resolve the member to ban via the same shared resolver the deputy
    // commands use: a full base58 verifying key (from `member list`) matches
    // its exact derived id, anything else the 8-char short ID (prefix /
    // first-8, first-match). No deputy fallback for a ban target.
    let key_target = crate::deputies::member_id_from_key_input(member_id_short);
    // A provisional (proof-of-work admitted) member is not in `members`, so
    // the present-member resolver cannot see them; fall back to the
    // provisional entries (short id or full key). A present member wins.
    let present_target = resolve_deputy_target(
        &member_infos_of_present_members(room_state),
        &[],
        member_id_short,
        false,
    );
    let provisional_only = present_target.is_none();
    if provisional_only {
        provisional_ambiguity(room_state, member_id_short)?;
    }
    let banned_member_id = present_target
        .or_else(|| resolve_provisional_target(room_state, member_id_short))
        .ok_or_else(|| {
            anyhow!(
                "Member '{}' not found. Use 'member list' to see member IDs.",
                member_id_short
            )
        })?;

    // A full-key input already names the exact member, so it satisfies the
    // require-exact preflight by construction; only a short-id input can be
    // a non-exact (prefix) match that this guard must reject.
    if safety.require_exact_member_id
        && key_target.is_none()
        && banned_member_id.to_string() != member_id_short
    {
        return Err(anyhow!(
            "Safety preflight refused: '{}' is not the exact current member ID '{}'.",
            member_id_short,
            banned_member_id
        ));
    }

    // A provisional member has no inviter and no descendants and cannot be
    // a deputy, so these two preflights hold vacuously for them.
    if safety.require_no_descendants && !provisional_only {
        let removal =
            crate::deputies::descendants_newly_removed(room_state, owner_vk, banned_member_id);
        if !removal.is_empty() {
            // `member list` does not show the absent ones, so say they exist.
            let present = room_state.members.members_by_member_id();
            let absent = removal.iter().filter(|m| !present.contains_key(m)).count();
            return Err(anyhow!(
                "Safety preflight refused: banning '{}' would remove {} descendants \
                 (not in the room now: {}).",
                banned_member_id,
                removal.len(),
                absent
            ));
        }
    }

    if safety.require_not_deputy && !provisional_only {
        let is_deputy = is_deputy_of_a_present_appointer(room_state, owner_id, banned_member_id);
        if is_deputy {
            return Err(anyhow!(
                "Safety preflight refused: member '{}' is a deputy.",
                banned_member_id
            ));
        }
    }

    // Prevent banning yourself out of the room, directly or transitively
    // (freenet/river#478). ONE rule: refuse when the ban's cascade would
    // remove US — the target being self, or the target being one of our own
    // invite ancestors, whose invite subtree contains us. Since
    // freenet/river#702 the contract voids such a ban, so this only spares
    // the user a ban that would do nothing.
    if let Some(reason) =
        crate::deputies::self_removing_ban_reason(room_state, me, banned_member_id)
    {
        return Err(anyhow!(reason));
    }

    // Prevent banning the room owner
    if banned_member_id == owner_id {
        return Err(anyhow!("Cannot ban the room owner"));
    }

    // A ban on a provisional id takes effect only from the owner or an
    // owner deputy (the contract drops any other issuer's ban), so refuse
    // here rather than sign a ban that does nothing.
    if provisional_only && !is_owner_or_owner_deputy(room_state, me, owner_id) {
        return Err(anyhow!(
            "Not authorized to ban a provisional member. Only the room owner or a deputy \
             of the owner can ban someone admitted by proof-of-work."
        ));
    }

    // Verify authorization using the SAME predicates the contract
    // enforces: `is_ban_authorized` (owner OR strict-ancestor-of-target OR
    // owner-appointed global moderator OR deputy-of-an-ancestor, #410) and
    // `issuer_within_depth_cap` (cleanup drops a ban whose issuer is
    // deeper in the invite tree than the ban evidence depth cap), so a ban
    // the contract would ignore is refused here instead of being signed.
    if me != owner_id && !provisional_only {
        let members_by_id = room_state.members.members_by_member_id();
        let authorized = river_core::room_state::member::MembersV1::is_ban_authorized(
            me,
            banned_member_id,
            &members_by_id,
            &room_state.member_info,
            owner_id,
        );
        if !authorized {
            return Err(anyhow!(
                "Not authorized to ban this member. You can ban members you invited \
                 (directly or indirectly), or members within a subtree you have been \
                 deputized over."
            ));
        }
    }

    // The contract drops a ban whose issuer is deeper than the evidence
    // depth cap, whatever the target (a provisional target included), so
    // refuse here instead of reporting success for a ban that never lands.
    if me != owner_id {
        if let Some(reason) = ban_depth_refusal(room_state, me, owner_id) {
            return Err(anyhow!(reason));
        }
    }
    Ok(banned_member_id)
}

/// The signed delta `member ban` sends: one `UserBan` and nothing else. A
/// provisional-only target gets the same ban, not an entry in the provisional
/// ban list: that list is capped (`max_provisional_bans`), so an old ban falls
/// off it and the key can rejoin, while a `UserBan` does not.
fn user_ban_delta(
    owner_member_id: MemberId,
    banner: MemberId,
    signing_key: &SigningKey,
    target: MemberId,
    at: std::time::SystemTime,
) -> ChatRoomStateV1Delta {
    let user_ban = UserBan {
        owner_member_id,
        banned_at: at.into(),
        banned_user: target,
    };
    ChatRoomStateV1Delta {
        bans: Some(vec![AuthorizedUserBan::new(user_ban, banner, signing_key)]),
        ..Default::default()
    }
}

/// The kind of ban `member ban` sends for `target` and the signed delta for it.
/// Pure, so the routing is tested: a provisional-only target must get a
/// provisional ban and never a `UserBan`.
fn plan_ban(
    room_state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    banner: MemberId,
    signing_key: &SigningKey,
    target: MemberId,
    at: std::time::SystemTime,
) -> Result<(BanKind, ChatRoomStateV1Delta)> {
    let owner_id: MemberId = owner_vk.into();
    let kind = ban_kind(room_state, target);
    let delta = match kind {
        BanKind::User => user_ban_delta(owner_id, banner, signing_key, target, at),
        BanKind::Provisional => {
            if let Some(reason) = provisional_ban_refusal(room_state) {
                return Err(anyhow!(reason));
            }
            provisional_ban_delta(owner_vk, banner, signing_key, target, at)
        }
    };
    Ok((kind, delta))
}

/// Confirm, on the room state read back after a ban, that the ban landed. A
/// provisional ban must be on the list and the entry gone; a user ban must have
/// removed the member.
fn ban_held_check(room_state: &ChatRoomStateV1, kind: BanKind, target: MemberId) -> Result<()> {
    match kind {
        BanKind::Provisional => {
            let entry_gone = !room_state
                .provisional
                .entries
                .iter()
                .any(|e| e.member_id() == target);
            let ban_held = room_state
                .provisional
                .bans
                .iter()
                .any(|b| b.ban.target == target);
            if entry_gone && ban_held {
                Ok(())
            } else {
                Err(anyhow!(
                    "ban was not retained by the room: provisional ban list full (or the \
                     ban was otherwise dropped); '{}' is {}.",
                    target,
                    if entry_gone {
                        "no longer listed but not banned"
                    } else {
                        "still a provisional member"
                    }
                ))
            }
        }
        BanKind::User => {
            if room_state
                .members
                .members_by_member_id()
                .contains_key(&target)
            {
                Err(anyhow!(
                    "ban was not retained by the room: '{}' is still a member.",
                    target
                ))
            } else {
                Ok(())
            }
        }
    }
}

/// Which list bans `target`: a present member gets a `UserBan`; an id that is
/// held only as a provisional entry gets a provisional ban.
fn ban_kind(room_state: &ChatRoomStateV1, target: MemberId) -> BanKind {
    let present = room_state
        .members
        .members_by_member_id()
        .contains_key(&target);
    let provisional = room_state
        .provisional
        .entries
        .iter()
        .any(|e| e.member_id() == target);
    if provisional && !present {
        BanKind::Provisional
    } else {
        BanKind::User
    }
}

/// Why a provisional ban cannot be recorded in this room, if it cannot. A room
/// whose `max_provisional_bans` is 0 holds none, so the ban would be dropped;
/// refuse rather than silently fall back to a `UserBan`.
fn provisional_ban_refusal(room_state: &ChatRoomStateV1) -> Option<String> {
    let cap =
        river_core::room_state::provisional::bans_cap(&room_state.configuration.configuration);
    (cap == 0).then(|| {
        "This room's max_provisional_bans is 0, so it holds no provisional bans. Set it \
         (`room config --max-provisional-bans N`, 1 to 24) before banning an open-admission \
         member."
            .to_string()
    })
}

/// The signed delta `member ban` sends for a provisional target: one
/// `AuthorizedProvisionalBan` in the room's own, capped, provisional ban list.
/// The contract removes the entry and its messages and blocks the key while the
/// ban stands. When the list is full the lowest-ranked ban falls off.
fn provisional_ban_delta(
    owner_vk: &VerifyingKey,
    banner: MemberId,
    signing_key: &SigningKey,
    target: MemberId,
    at: std::time::SystemTime,
) -> ChatRoomStateV1Delta {
    use river_core::room_state::provisional::{
        AuthorizedProvisionalBan, ProvisionalBan, ProvisionalDelta,
    };
    let ban = ProvisionalBan {
        banned_by: banner,
        banned_at: at.into(),
        target,
    };
    ChatRoomStateV1Delta {
        provisional: Some(ProvisionalDelta {
            entries: vec![],
            bans: vec![AuthorizedProvisionalBan::new(owner_vk, ban, signing_key)],
        }),
        ..Default::default()
    }
}

/// Every check `member sponsor` makes before it signs, and the target it
/// resolves: the provisional entry's id and key. Pure, so it is tested without a
/// node.
///
/// This and [`sponsor_delta`] are riverctl's own copy of
/// `river_core::room_state::admission::sponsor`, which the web UI and the
/// desktop app call. riverctl pins river-core with `=`, and the published
/// river-core does not have that module yet; bumping river-core's version
/// re-keys the room contract and the chat delegate. So the copy stays until
/// the next river-core release that re-keys anyway, which should replace both
/// functions with the shared ones. Until then
/// `provisional_ban_tests::the_cli_copy_agrees_with_the_shared_sponsor_rule`
/// fails when the two disagree. Refuses when the signer is not the owner or a present member (the
/// contract would drop the record), when the target is not a present
/// provisional entry, when it is banned in either list, or when the room is at
/// or above 90% of `max_members`.
fn sponsor_preflight(
    room_state: &ChatRoomStateV1,
    me: MemberId,
    owner_id: MemberId,
    input: &str,
) -> Result<(MemberId, VerifyingKey)> {
    let members = room_state.members.members_by_member_id();
    if me != owner_id && !members.contains_key(&me) {
        return Err(anyhow!(
            "Only the room owner or a present member can sponsor a provisional member."
        ));
    }
    provisional_ambiguity(room_state, input)?;
    let target = resolve_provisional_target(room_state, input)
        .filter(|id| !members.contains_key(id))
        .ok_or_else(|| {
            anyhow!(
                "'{}' is not a provisional member of this room. Use 'member list' to see \
                 provisional members.",
                input
            )
        })?;
    if room_state
        .provisional
        .bans
        .iter()
        .any(|b| b.ban.target == target)
        || room_state
            .bans
            .0
            .iter()
            .any(|b| b.ban.banned_user == target)
    {
        return Err(anyhow!("Member '{}' is banned; not sponsoring.", target));
    }
    let keys: Vec<VerifyingKey> = room_state
        .provisional
        .entries
        .iter()
        .filter(|e| e.member_id() == target)
        .map(|e| e.provisional.member_vk)
        .collect();
    let target_vk = match keys.as_slice() {
        [k] => *k,
        _ => {
            return Err(anyhow!(
                "Member '{}' has no single provisional key to sponsor.",
                target
            ))
        }
    };
    // A full key names one exact key: the entry must carry it, not just a key
    // that hashes to the same id.
    if let Some(typed) = bs58::decode(input.trim())
        .into_vec()
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .and_then(|b| VerifyingKey::from_bytes(&b).ok())
    {
        if typed != target_vk {
            return Err(anyhow!(
                "The key given does not match the provisional entry's key for '{}'; not \
                 sponsoring.",
                target
            ));
        }
    }
    let held = room_state.members.members.len();
    let max = room_state.configuration.configuration.max_members;
    if held * 10 >= max * 9 {
        return Err(anyhow!(
            "The room is at {held} of {max} members (90% or more); not sponsoring, so \
             room for invited members is kept."
        ));
    }
    Ok((target, target_vk))
}

/// The signed delta `member sponsor` sends: one ordinary membership record for
/// the provisional member's existing key, invited by the signer. Their
/// `member_info` and messages are already in the room, so nothing else rides
/// along; the record supersedes their provisional entry.
fn sponsor_delta(
    owner_id: MemberId,
    sponsor: MemberId,
    signing_key: &SigningKey,
    target_vk: VerifyingKey,
) -> ChatRoomStateV1Delta {
    let member = Member {
        owner_member_id: owner_id,
        invited_by: sponsor,
        member_vk: target_vk,
    };
    ChatRoomStateV1Delta {
        members: Some(MembersDelta::new(vec![AuthorizedMember::new(
            member,
            signing_key,
        )])),
        ..Default::default()
    }
}

/// Resolve a ban target among the provisional (proof-of-work admitted)
/// entries, by full verifying key or by id prefix / first 8 characters, the
/// same matching as [`resolve_deputy_target`].
fn resolve_provisional_target(room_state: &ChatRoomStateV1, input: &str) -> Option<MemberId> {
    provisional_matches(room_state, input).into_iter().next()
}

/// Every distinct provisional id `input` names: one for a full key, any number
/// for a short id.
fn provisional_matches(room_state: &ChatRoomStateV1, input: &str) -> Vec<MemberId> {
    let mut out: Vec<MemberId> = Vec::new();
    let mut push = |id: MemberId| {
        if !out.contains(&id) {
            out.push(id);
        }
    };
    let ids = room_state.provisional.entries.iter().map(|e| e.member_id());
    if let Some(target) = crate::deputies::member_id_from_key_input(input) {
        for id in ids {
            if id == target {
                push(id);
            }
        }
        return out;
    }
    if input.is_empty() {
        return out;
    }
    for id in ids {
        let s = id.to_string();
        if s.starts_with(input) || s[..8.min(s.len())].eq_ignore_ascii_case(input) {
            push(id);
        }
    }
    out
}

/// Refuse a short id that names more than one provisional member, listing them.
fn provisional_ambiguity(room_state: &ChatRoomStateV1, input: &str) -> Result<()> {
    let matches = provisional_matches(room_state, input);
    if matches.len() > 1 {
        let list: Vec<String> = matches.iter().map(|m| m.to_string()).collect();
        return Err(anyhow!(
            "'{}' matches {} provisional members ({}); use the full verifying key from \
             `member list`.",
            input,
            matches.len(),
            list.join(", ")
        ));
    }
    Ok(())
}

/// Whether `me` is the room owner or a present member the owner has made a
/// deputy: the issuers the contract honours for a ban on a provisional id.
fn is_owner_or_owner_deputy(
    room_state: &ChatRoomStateV1,
    me: MemberId,
    owner_id: MemberId,
) -> bool {
    me == owner_id
        || (room_state.members.members_by_member_id().contains_key(&me)
            && room_state.member_info.deputies_of(owner_id).contains(&me))
}

/// Resolve a `member set-deputy` / `revoke-deputy` short id to a full `MemberId`.
///
/// Primary: a present member, matched via their `member_info` (same rule as
/// `ban_member` — full-string prefix, or a case-insensitive first-8-chars match).
/// Revoke fallback (#411 round 4 C): when `allow_deputy_fallback` is set (the
/// revoke path), also match the caller's OWN `deputies`, so a deputy who was
/// pruned for inactivity — their `member_info` is gone but their id still sits in
/// the caller's signed deputies list — can still be revoked.
fn resolve_deputy_target(
    member_infos: &[AuthorizedMemberInfo],
    own_deputies: &[MemberId],
    member_id_short: &str,
    allow_deputy_fallback: bool,
) -> Option<MemberId> {
    // Exact, collision-proof fast path: a full base58 verifying key names one
    // member directly, so match its derived id exactly rather than by prefix.
    if let Some(target) = crate::deputies::member_id_from_key_input(member_id_short) {
        let present = member_infos
            .iter()
            .any(|info| info.member_info.member_id == target);
        if present || (allow_deputy_fallback && own_deputies.contains(&target)) {
            return Some(target);
        }
        return None;
    }
    let matches = |id: &MemberId| {
        let s = id.to_string();
        s.starts_with(member_id_short) || s[..8.min(s.len())].eq_ignore_ascii_case(member_id_short)
    };
    member_infos
        .iter()
        .map(|info| info.member_info.member_id)
        .find(|id| matches(id))
        .or_else(|| {
            if allow_deputy_fallback {
                own_deputies.iter().copied().find(|id| matches(id))
            } else {
                None
            }
        })
}

#[cfg(test)]
mod deputy_resolve_tests {
    use super::resolve_deputy_target;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::member::MemberId;
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};

    fn info(sk: &SigningKey) -> AuthorizedMemberInfo {
        let id: MemberId = sk.verifying_key().into();
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo::new_public(id, 0, "n".to_string()),
            sk,
        )
    }

    fn short(id: &MemberId) -> String {
        let s = id.to_string();
        s[..8.min(s.len())].to_string()
    }

    /// A member held as ban evidence keeps a `member_info` record, but is not
    /// in the room: `set-deputy` cannot resolve them by name, and
    /// `revoke-deputy` still can through the caller's own deputies.
    #[test]
    fn an_evidence_only_member_is_not_a_deputy_candidate() {
        use river_core::room_state::member::{AuthorizedMember, Member};
        use river_core::room_state::ChatRoomStateV1;
        let owner = SigningKey::from_bytes(&[1u8; 32]);
        let present = SigningKey::from_bytes(&[7u8; 32]);
        let removed = SigningKey::from_bytes(&[9u8; 32]);
        let owner_id: MemberId = owner.verifying_key().into();
        let record = |sk: &SigningKey| {
            AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: owner_id,
                    member_vk: sk.verifying_key(),
                },
                &owner,
            )
        };
        let mut state = ChatRoomStateV1::default();
        state.members.members.push(record(&present));
        state.ban_evidence.members.push(record(&removed));
        state.member_info.member_info = vec![info(&present), info(&removed)];
        let removed_id: MemberId = removed.verifying_key().into();
        let present_id: MemberId = present.verifying_key().into();

        let candidates = super::member_infos_of_present_members(&state);
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            resolve_deputy_target(&candidates, &[], &short(&present_id), false),
            Some(present_id)
        );
        assert_eq!(
            resolve_deputy_target(&candidates, &[], &short(&removed_id), false),
            None,
            "set-deputy must not resolve a member held only as ban evidence"
        );
        assert_eq!(
            resolve_deputy_target(&candidates, &[removed_id], &short(&removed_id), true),
            Some(removed_id),
            "revoke still resolves them from the caller's own deputies"
        );
    }

    /// #411 round 4 C: revoke can resolve a pruned deputy (no member_info) from
    /// the caller's own deputies list; deputize cannot resolve a non-member.
    #[test]
    fn revoke_resolves_pruned_deputy_from_own_deputies_list() {
        // Distinct fixed seeds → distinct keys (the cli crate's dalek does not
        // enable the `rand` `generate` helper; mirrors the other cli tests).
        let present = SigningKey::from_bytes(&[7u8; 32]);
        let pruned_deputy = SigningKey::from_bytes(&[9u8; 32]);
        let present_id: MemberId = present.verifying_key().into();
        let pruned_id: MemberId = pruned_deputy.verifying_key().into();

        // Only the present member has a member_info entry; the pruned deputy's
        // member_info is gone but their id still sits in own_deputies.
        let member_infos = vec![info(&present)];
        let own_deputies = vec![pruned_id];

        // A present member resolves via the primary lookup in both modes.
        assert_eq!(
            resolve_deputy_target(&member_infos, &own_deputies, &short(&present_id), false),
            Some(present_id)
        );

        // The pruned deputy is NOT resolvable when deputizing (no member_info)...
        assert_eq!(
            resolve_deputy_target(&member_infos, &own_deputies, &short(&pruned_id), false),
            None,
            "deputize must not resolve a non-member"
        );
        // ...but IS resolvable when revoking (fallback to the caller's deputies).
        assert_eq!(
            resolve_deputy_target(&member_infos, &own_deputies, &short(&pruned_id), true),
            Some(pruned_id),
            "revoke resolves a pruned deputy from the caller's own deputies list"
        );

        // An unknown short id resolves to nothing even with the fallback.
        assert_eq!(
            resolve_deputy_target(&member_infos, &own_deputies, "zzzzzzzz", true),
            None
        );
    }

    /// A full base58 verifying key names one member exactly, so it resolves the
    /// same targets as the short id would — present member in either mode, a
    /// pruned deputy only under the revoke fallback, a stranger never.
    #[test]
    fn resolve_deputy_target_accepts_a_full_verifying_key() {
        let present = SigningKey::from_bytes(&[7u8; 32]);
        let pruned_deputy = SigningKey::from_bytes(&[9u8; 32]);
        let stranger = SigningKey::from_bytes(&[11u8; 32]);
        let present_id: MemberId = present.verifying_key().into();
        let pruned_id: MemberId = pruned_deputy.verifying_key().into();
        let member_infos = vec![info(&present)];
        let own_deputies = vec![pruned_id];
        let key = |sk: &SigningKey| bs58::encode(sk.verifying_key().as_bytes()).into_string();

        assert_eq!(
            resolve_deputy_target(&member_infos, &own_deputies, &key(&present), false),
            Some(present_id)
        );
        assert_eq!(
            resolve_deputy_target(&member_infos, &own_deputies, &key(&pruned_deputy), true),
            Some(pruned_id),
            "revoke resolves a pruned deputy by full key via the fallback"
        );
        assert_eq!(
            resolve_deputy_target(&member_infos, &own_deputies, &key(&pruned_deputy), false),
            None,
            "deputize must not resolve a non-member by full key"
        );
        assert_eq!(
            resolve_deputy_target(&member_infos, &own_deputies, &key(&stranger), true),
            None,
            "a stranger's key resolves to nobody"
        );
    }
}

#[cfg(test)]
mod resolve_own_member_info_base_tests {
    use super::resolve_own_member_info_base;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::member::MemberId;
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, MemberInfoV1};
    use river_core::room_state::ChatRoomStateV1;

    /// #411 round 8 item A (CLI Fix A): `set_nickname` and `update_own_deputies`
    /// republish the caller's OWN `member_info` at `version + 1`, carrying
    /// forward the previous `deputies` list. `MemberInfoV1::verify`
    /// deliberately ACCEPTS a state carrying more than one `member_info`
    /// record for the same member (migration-safety), so a client can hold
    /// such a duplicate-containing state before cleanup runs — e.g. a `grant`
    /// at v1 (deputies=[D]) and a `revoke` at v2 (deputies=[]).
    ///
    /// A bare first-match `.find()` over the raw vector could read the
    /// `grant` (if it happens to come first) and republish `deputies=[D]` at
    /// v3 — RESURRECTING revoked deputy authority at a rank higher than the
    /// revoke. `resolve_own_member_info_base` MUST always select the
    /// CANONICAL (highest-rank) record — the revoke — regardless of vector
    /// order, so the republish base is version 2 / deputies=[], and any
    /// `version + 1` built from it is 3, never resurrecting the grant.
    ///
    /// This test FAILS if `resolve_own_member_info_base` is reverted to a
    /// bare `.find(|info| info.member_info.member_id == member_id)` in the
    /// "grant-then-revoke" vector order (the first match would be the grant).
    #[test]
    fn republish_base_reads_canonical_revoke_not_first_match_grant() {
        let member_sk = SigningKey::from_bytes(&[21u8; 32]);
        let member_id: MemberId = member_sk.verifying_key().into();
        let deputy_id: MemberId = SigningKey::from_bytes(&[22u8; 32]).verifying_key().into();

        // grant @ v1: deputies=[deputy_id].
        let mut grant_mi = MemberInfo::new_public(member_id, 1, "nick".to_string());
        grant_mi.deputies = vec![deputy_id];
        let grant = AuthorizedMemberInfo::new_with_member_key(grant_mi, &member_sk);

        // revoke @ v2 (higher rank): deputies cleared.
        let mut revoke_mi = MemberInfo::new_public(member_id, 2, "nick".to_string());
        revoke_mi.deputies = vec![];
        let revoke = AuthorizedMemberInfo::new_with_member_key(revoke_mi, &member_sk);

        for (label, entries) in [
            ("grant-then-revoke", vec![grant.clone(), revoke.clone()]),
            ("revoke-then-grant", vec![revoke.clone(), grant.clone()]),
        ] {
            let state = ChatRoomStateV1 {
                member_info: MemberInfoV1 {
                    member_info: entries,
                },
                ..Default::default()
            };

            let base = resolve_own_member_info_base(&state, member_id)
                .unwrap_or_else(|| panic!("expected a base record ({label})"));

            assert_eq!(
                base.version, 2,
                "republish base must be the v2 revoke, not the v1 grant ({label})"
            );
            assert!(
                base.deputies.is_empty(),
                "republish base must carry the revoke's EMPTY deputies, never \
                 resurrecting the grant's [deputy] ({label})"
            );
        }
    }

    /// No `member_info` at all for this member → no base (both writers treat
    /// this as version 0 / empty deputies, or an error for
    /// `update_own_deputies`).
    #[test]
    fn no_member_info_returns_none() {
        let state = ChatRoomStateV1::default();
        let member_id: MemberId = SigningKey::from_bytes(&[23u8; 32]).verifying_key().into();
        assert!(resolve_own_member_info_base(&state, member_id).is_none());
    }
}

/// Tests for the `Invitation` struct's wire format (issue freenet/river#302).
/// The CLI invitation MUST stay byte-identical to the UI's
/// `ui::components::members::Invitation` — the UI's tests
/// (`members::tests::invitation_cbor_*`) pin the same shape on that side; keep
/// the two suites in step.
#[cfg(test)]
mod invitation_tests {
    use super::*;
    use river_core::room_state::member::Member;

    /// Build a deterministic test `Invitation` with the given `room_secrets`.
    fn fixture(room_secrets: Vec<(u32, [u8; 32])>) -> Invitation {
        let inviter = SigningKey::from_bytes(&[1u8; 32]);
        let invitee_signing_key = SigningKey::from_bytes(&[2u8; 32]);
        let owner_vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let member = Member {
            owner_member_id: owner_vk.into(),
            member_vk: invitee_signing_key.verifying_key(),
            invited_by: inviter.verifying_key().into(),
        };
        Invitation {
            room: owner_vk,
            invitee_signing_key,
            invitee: AuthorizedMember::new(member, &inviter),
            room_secrets,
        }
    }

    /// Frozen cross-side wire-format fixture (issue freenet/river#302/#305).
    ///
    /// A base58(CBOR)-encoded [`Invitation`] with every field populated and
    /// two `room_secrets` entries (non-contiguous versions 0 and 3). The
    /// **same string literal** appears in the UI at
    /// `ui/src/components/members.rs`
    /// (`tests::INVITATION_FIXED_FIXTURE_V302`). Both sides decode it,
    /// assert every field, then re-encode and assert the bytes are
    /// byte-identical — so a `#[serde(rename = …)]` slip, a field reorder,
    /// a serde-attr drift, or a field added to one side but not the other
    /// can no longer compile-and-test-clean while silently breaking the
    /// CLI↔UI invitation exchange.
    ///
    /// **Do NOT regenerate this string casually.** It pins the on-wire
    /// format. If a future change legitimately alters the encoding, both
    /// copies (here and in the UI) must change together and the diff must
    /// be reviewed as a wire-format change. The string was produced once,
    /// deterministically, from the seeds in
    /// [`fixed_fixture_expected_invitation`] (ed25519 signing is
    /// deterministic per RFC 8032, so the bytes are reproducible).
    ///
    /// **Regenerated once, for freenet/river#575** (`Signature` moved from a
    /// CBOR array of 64 integers to a CBOR byte string). The pre-#575 value is
    /// preserved verbatim as [`INVITATION_LEGACY_SIG_ARRAY_FIXTURE`], which is
    /// the legacy-decode fixture for outstanding invite links.
    const INVITATION_FIXED_FIXTURE_V302: &str = "FfR3LgsXaE6H9TFG18oBbvhAjDdaVa55etBYsykwf3wGT8ZnsVrrpG7nyf9uNYUF6AQWsUqsiCENtX8HLRph8hs824sdjpndgpA9Z1YsRpZzJGDcom4dQixzHuQsjpvTJMnD5eiwFhvfTP9gLvf8WZx4YzQ3uf5DjLVvxVeDwmAwQSJfchcbGmhc5ssYq2p2E7Hpacsr1qGWLYHCaKvZ9nfe6TKjB5szzfHXesGRXDEygrN791TMgUBkVYcCFCtwsKxARL8xXxHfxqiXtp42sx4NX978hpTAGzYVQJccB4BgXCNnXPfP9miCXXM2hgmwhUER89Jw2yPH8Zy95ki5PdqvjUyysFj4hTCyPM8WefTdGxFvDPVyYCqENXbosvKbsdHJbGA9k6d6JTLUkrFoc2dUFTuz1XTe2vjDbiFJAdrTLUZtnYjwi4zhVmxNVfPnuz8em4NhTQmMJuAHvJK6MdSeEJSzmCMzjxqy9yBF5fHXqux9BNY4EqSqHv98rg4EoMfHz1YMND9FxbNtG29UJNQm8uUWpct3235BjW8mNrR6qT8TWkA7NZQ81MidR2WgsakNoB";

    /// The pre-freenet/river#575 value of [`INVITATION_FIXED_FIXTURE_V302`]:
    /// the SAME invitation for the SAME seeds, encoded while
    /// `AuthorizedMember::signature` still went out as a CBOR array of 64
    /// integers. It is genuinely old-encoding because the pre-#575 code
    /// produced it — nothing in this test could mint it today, which is what
    /// makes the legacy assertions below non-vacuous.
    ///
    /// **Do NOT regenerate this string, ever.** Invitation links are
    /// long-lived bearer artifacts that live in chat logs and bookmarks. If
    /// this stops decoding, `river_core::util::sig_serde`'s legacy arm has
    /// been broken and every invite link minted before #575 is dead.
    const INVITATION_LEGACY_SIG_ARRAY_FIXTURE: &str = "6DdkgteQ42ZdqjP42dauXJKUPV7Pb4YG5wxPzvBDezf3pwCkWX5ENtvTM8Eb9bVzDTG986W4SEY6MVx653EuNkBYhfTx7FM7uFHy3bJng5xoq8S6gfwuau9AgvWEixELwY7Pn9hErx6rymdPeBrpBouZgKkSLCbSqteJL3r1x8adRXkJVfDd8N9P1L9Uorah6J6sxisDuBcT3TZ71zmWaHkWwEptej7DUNUxCruLXjLGcJdWUaYP2YRAP5siqbNUz1rL9Jh5ZK7t8sq2p7WBSJasSyLuSJhDDw2qmRs5nGexupvbcimptn1xQBdzNa6q3bgzt8Qka3Ror5AD7iN6UNpGQPqwgrmvX6g8q2zVMDKh1JeEP9tezNtpmige3WvwRMg2wKk7pFnLNaeGyutEVQrsrd73D9TsB1Mkz86WwxMU8pKvonLgr2TB9yJdiX1BBkDPRZ6yE2bEzxyeo3PZ6t9Nw4WVszSBnFDkAKzAnCoHdo9qpm6n4iY5R6rsANPn75WDiUM16UyqzVsYdWH2JhoVuvpz7D8HUgbGcjTDsMxi33aERdtd7vG24oDMMsKYYNP6VGdXfyRWKm7LUk9M1hFyD1Sf9FZksUxpp924mRNyaJUCniR9pY984jDUrNE3gCuK1PoF9ShtCvEd";

    /// Pre-#575 invitation links must still decode on the CLI side too, and
    /// must canonicalize to the current encoding on re-encode.
    #[test]
    fn legacy_signature_array_invitation_still_decodes_and_canonicalizes() {
        assert_ne!(
            INVITATION_LEGACY_SIG_ARRAY_FIXTURE, INVITATION_FIXED_FIXTURE_V302,
            "the legacy fixture must differ from the current one, or it is not \
             testing the legacy encoding at all"
        );

        let raw = bs58::decode(INVITATION_LEGACY_SIG_ARRAY_FIXTURE)
            .into_vec()
            .expect("legacy fixture must base58-decode");
        let decoded: Invitation = ciborium::de::from_reader(&raw[..])
            .expect("a pre-#575 invitation link must still CBOR-decode");
        assert_eq!(
            decoded,
            fixed_fixture_expected_invitation(),
            "the legacy link must decode to exactly the same invitation"
        );

        let mut reencoded_bytes = Vec::new();
        ciborium::ser::into_writer(&decoded, &mut reencoded_bytes).expect("re-encode");
        assert_eq!(
            bs58::encode(reencoded_bytes).into_string(),
            INVITATION_FIXED_FIXTURE_V302,
            "re-encoding a legacy link must produce the current canonical form"
        );
    }

    /// The exact `Invitation` the frozen [`INVITATION_FIXED_FIXTURE_V302`]
    /// string decodes to. Reconstructs it from the same fixed seeds used to
    /// generate the fixture: inviter `[1u8; 32]`, invitee `[2u8; 32]`, owner
    /// `[3u8; 32]`, with the inviter (a non-owner) signing the member. The
    /// UI keeps a byte-identical counterpart; keep the two in step.
    fn fixed_fixture_expected_invitation() -> Invitation {
        let inviter = SigningKey::from_bytes(&[1u8; 32]);
        let invitee_signing_key = SigningKey::from_bytes(&[2u8; 32]);
        let owner_vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let member = Member {
            owner_member_id: owner_vk.into(),
            invited_by: inviter.verifying_key().into(),
            member_vk: invitee_signing_key.verifying_key(),
        };
        Invitation {
            room: owner_vk,
            invitee_signing_key,
            invitee: AuthorizedMember::new(member, &inviter),
            room_secrets: vec![(0u32, [0xA1u8; 32]), (3u32, [0xB2u8; 32])],
        }
    }

    /// Cross-side fixed-vector test (issue freenet/river#305). Decodes the
    /// frozen [`INVITATION_FIXED_FIXTURE_V302`] string, asserts every field,
    /// then re-encodes and asserts the bytes are byte-identical to the
    /// fixture. The UI runs the identical test against the same string in
    /// `ui/src/components/members.rs`, so the two sides cannot silently
    /// diverge on the invitation wire format.
    #[test]
    fn invitation_decodes_frozen_cross_side_fixture() {
        // Decode using the CLI's exact production wire path:
        // bs58-decode → ciborium-from-reader (see `accept_invitation`).
        let raw = bs58::decode(INVITATION_FIXED_FIXTURE_V302)
            .into_vec()
            .expect("frozen fixture must base58-decode on the CLI side");
        let decoded: Invitation = ciborium::de::from_reader(&raw[..])
            .expect("frozen fixture must CBOR-decode on the CLI side");

        let expected = fixed_fixture_expected_invitation();

        // Assert every field individually so a drift points at the exact
        // field that diverged, not just "the structs differ".
        assert_eq!(decoded.room, expected.room, "room field drifted");
        assert_eq!(
            decoded.invitee_signing_key.to_bytes(),
            expected.invitee_signing_key.to_bytes(),
            "invitee_signing_key field drifted"
        );
        assert_eq!(decoded.invitee, expected.invitee, "invitee field drifted");
        assert_eq!(
            decoded.room_secrets, expected.room_secrets,
            "room_secrets field drifted"
        );
        assert_eq!(
            decoded.room_secrets,
            vec![(0u32, [0xA1u8; 32]), (3u32, [0xB2u8; 32])],
            "room_secrets must carry the two frozen entries exactly"
        );
        assert_eq!(decoded, expected, "decoded invitation must match expected");

        // Re-encode using the CLI's exact production wire path
        // (ciborium-into-writer → bs58-encode, see the invite builder) and
        // assert byte-identical to the frozen string. This is the
        // load-bearing assertion: it proves the CLI's serializer emits the
        // same bytes the fixture was frozen at, so a serde-attr or
        // field-order change would fail here.
        let mut reencoded_bytes = Vec::new();
        ciborium::ser::into_writer(&decoded, &mut reencoded_bytes).expect("re-encode");
        let reencoded = bs58::encode(reencoded_bytes).into_string();
        assert_eq!(
            reencoded, INVITATION_FIXED_FIXTURE_V302,
            "re-encoding the decoded invitation must reproduce the frozen \
             fixture byte-for-byte; the CLI wire format has drifted from the \
             frozen vector (and therefore from the UI)"
        );
    }

    /// CBOR round-trip preserves `room_secrets` byte-for-byte. The encoded
    /// invitation is fingerprinted for processed-invite dedup, so the
    /// encode/decode cycle must be stable.
    #[test]
    fn invitation_cbor_round_trip_with_secrets() {
        let original = fixture(vec![(0, [0xAAu8; 32]), (1, [0xBBu8; 32])]);
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&original, &mut bytes).expect("encode");
        let decoded: Invitation = ciborium::de::from_reader(&bytes[..]).expect("decode");
        assert_eq!(original, decoded);
        assert_eq!(
            decoded.room_secrets,
            vec![(0, [0xAAu8; 32]), (1, [0xBBu8; 32])]
        );
    }

    /// Backward compatibility: a CBOR-encoded invitation that PRE-dates
    /// `room_secrets` (i.e. lacks the field entirely) must still decode, with
    /// `room_secrets` defaulting to `Vec::new()`. This is the same
    /// `#[serde(default)]` invariant that keeps UI-issued legacy invitations
    /// decodable by post-#302 riverctl.
    #[test]
    fn invitation_cbor_decodes_legacy_invitation_without_secrets_field() {
        // Build a pre-#302 wire shape: same three fields as the original CLI
        // `Invitation`, serialized as a CBOR map. `serde`'s `#[serde(default)]`
        // on `room_secrets` should fill in `vec![]`.
        #[derive(serde::Serialize)]
        struct LegacyInvitation {
            room: VerifyingKey,
            invitee_signing_key: SigningKey,
            invitee: AuthorizedMember,
        }
        let template = fixture(vec![]);
        let legacy = LegacyInvitation {
            room: template.room,
            invitee_signing_key: template.invitee_signing_key.clone(),
            invitee: template.invitee.clone(),
        };
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&legacy, &mut bytes).expect("encode");
        let decoded: Invitation = ciborium::de::from_reader(&bytes[..]).expect("decode");
        assert_eq!(decoded.room, template.room);
        assert_eq!(decoded.invitee, template.invitee);
        assert!(
            decoded.room_secrets.is_empty(),
            "legacy invitation must decode with empty room_secrets"
        );
    }

    /// `room_secrets` defaults to empty when the inviter holds none — a
    /// public-room invitation must NOT carry any per-version entry, so the
    /// wire bytes stay small.
    #[test]
    fn invitation_with_empty_secrets_round_trips() {
        let original = fixture(vec![]);
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&original, &mut bytes).expect("encode");
        let decoded: Invitation = ciborium::de::from_reader(&bytes[..]).expect("decode");
        assert_eq!(decoded, original);
        assert!(decoded.room_secrets.is_empty());
    }

    /// The hand-written `Debug` REDACTS `room_secrets` — `{:?}`-logging an
    /// invitation must not print the secret bytes to stdout/logs. Mirrors the
    /// UI's `Debug` for `ui::components::members::Invitation` (added in #301
    /// review). We check both that the redaction text appears AND that the
    /// derived `Debug` form of `[u8; 32]` (`[205, 205, 205, ..., 205]`) is
    /// absent — the literal byte 0xCD repeats 32 times, which would only
    /// appear in a non-redacted print.
    #[test]
    fn invitation_debug_redacts_room_secrets() {
        let secret_bytes = [0xCDu8; 32];
        let inv = fixture(vec![(0, secret_bytes), (1, [0xEFu8; 32])]);
        let debug_output = format!("{:?}", inv);
        assert!(
            debug_output.contains("redacted"),
            "Debug output should mention redaction: {}",
            debug_output
        );
        // The placeholder must still report the COUNT so an operator can
        // tell the field was populated.
        assert!(
            debug_output.contains("2 room secret(s)"),
            "Debug output should report the secret count: {}",
            debug_output
        );
        // The unredacted `[u8; 32]` Debug form would print the byte 32 times
        // in a row separated by ", " — anchor on that exact shape to avoid
        // false positives from unrelated key material that happens to contain
        // the substring "205".
        let unredacted_form = "[205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205, 205]";
        assert!(
            !debug_output.contains(unredacted_form),
            "Debug output must not print secret bytes (32x 0xCD in array form): {}",
            debug_output
        );
        let unredacted_ef =
            "[239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239, 239]";
        assert!(
            !debug_output.contains(unredacted_ef),
            "Debug output must not print secret bytes (32x 0xEF in array form): {}",
            debug_output
        );
    }
}

#[cfg(test)]
mod migration_recovery_tests {
    use super::*;

    /// Every room key that reaches the NETWORK must come from the resolved
    /// pointer anchor, never from the WASM this binary bundles.
    ///
    /// This is the actual regression guard for the stale-anchor bug this change
    /// exists to fix. Re-introducing that bug is ONE edit: a send path that
    /// derives its key from the bundled WASM compiles, passes every behavioural
    /// test in this crate, and silently UPDATEs a retired key for every user on
    /// that build. Nothing but a scrape catches it, because the wrong key is a
    /// perfectly well-formed key.
    ///
    /// # How it works, and why it is shaped this way
    ///
    /// An earlier version of this pin scraped ONE literal
    /// (`self.owner_vk_to_contract_key`) in ONE file (`api.rs`). That is worth
    /// recording, because it looked like a guard and was not one: the free
    /// function `compute_contract_key` reaches the same derivation, is already
    /// imported by `storage.rs` and `commands/identity.rs`, and was not in the
    /// needle set. Swapping the main message-send path to it left the suite at
    /// 337 passed. A guard with one door is not a guard.
    ///
    /// So this pin closes every door it knows of and scans the whole crate:
    ///
    /// * `compute_contract_key` and `owner_vk_to_contract_key`, the two helpers
    ///   that derive from the bundled WASM;
    /// * `bundled_room_contract_container`, which builds the bundled contract
    ///   for a PUT and whose key is the same derivation (freenet/river#689); and
    /// * the `ContractCode::from` of the bundled WASM, the root all three
    ///   use, which catches a fresh derivation calling none of them.
    ///
    /// It walks `src/` rather than naming files, so a NEW file cannot be born
    /// outside its scope. Legitimate uses carry an explicit `bundled-wasm-ok:`
    /// marker with a reason, so the allowlist lives at the call site instead of
    /// drifting from it, and every future use has to be argued in writing
    /// rather than merely compile.
    #[test]
    fn room_keys_for_the_network_are_derived_only_through_the_anchor() {
        // Marker a line must carry to use the bundled WASM deliberately.
        const OK: &str = "bundled-wasm-ok:";
        let needles = [
            "compute_contract_key(",     // bundled-wasm-ok: the needle itself
            "owner_vk_to_contract_key(", // bundled-wasm-ok: the needle itself
            // bundled-wasm-ok: the needle itself
            "ContractCode::from(ROOM_CONTRACT_WASM)",
            // bundled-wasm-ok: the needle itself. Its marked root is inside the
            // helper, so without this a caller would inherit that marker.
            "bundled_room_contract_container(",
        ];

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources: Vec<std::path::PathBuf> = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
            {
                let path = entry.expect("readable dir entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    sources.push(path);
                }
            }
        }

        // Fail CLOSED. A walk that silently found nothing would leave this pin
        // passing forever while checking nothing, which is the exact failure its
        // own history above is about.
        assert!(
            sources.len() >= 8,
            "the source walk found only {} files under {}; it is not scanning the crate",
            sources.len(),
            root.display()
        );
        for required in ["api.rs", "storage.rs", "identity.rs"] {
            assert!(
                sources.iter().any(|p| p.ends_with(required)),
                "the source walk missed {required}, which imports a bundled-WASM derivation"
            );
        }

        // A line is allowed if it carries the marker itself, or if the contiguous
        // comment block directly above it does. Reasons worth reading rarely fit
        // in a trailing comment, and requiring one would select for reasons too
        // short to be worth writing. The block must be CONTIGUOUS, so a marker
        // cannot drift upward and silently cover a whole function.
        fn allowed(lines: &[&str], i: usize, ok: &str) -> bool {
            if lines[i].contains(ok) {
                return true;
            }
            let mut j = i;
            while j > 0 {
                let prev = lines[j - 1].trim_start();
                if !prev.starts_with("//") {
                    return false;
                }
                if prev.contains(ok) {
                    return true;
                }
                j -= 1;
            }
            false
        }

        let mut offending = Vec::new();
        for path in &sources {
            let text = std::fs::read_to_string(path).expect("readable source file");
            let lines: Vec<&str> = text.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if needles.iter().any(|n| line.contains(n)) && !allowed(&lines, i, OK) {
                    offending.push(format!(
                        "{}:{}: {}",
                        path.strip_prefix(&root).unwrap_or(path).display(),
                        i + 1,
                        line.trim()
                    ));
                }
            }
        }
        offending.sort();
        assert!(
            offending.is_empty(),
            "these lines derive a room key from the WASM this binary bundles, which goes stale \
             the moment River re-keys. Use `contract_key_for(owner_vk, KeyIntent::..)`, which \
             derives from the generation River's pointer record names. If a line genuinely needs \
             the bundled generation, mark it `// {OK} <reason>` and say why.\n  {}",
            offending.join("\n  ")
        );
    }

    /// The four operations that PUT the room contract's actual bytes must each
    /// check that the bundled generation is the current one first. riverctl only
    /// has the bytes it bundles, so publishing them against any other resolved
    /// generation writes to a key nobody reads, silently, with a successful
    /// PutResponse.
    #[test]
    fn every_room_contract_put_is_gated_on_publishing_the_bundled_generation() {
        let src = include_str!("api.rs");
        let gate = "authorize(KeyIntent::PublishCode)";
        for (fn_name, next_marker) in [
            ("pub async fn create_room(", "ContractRequest::Put"),
            ("pub async fn republish_room(", "ContractRequest::Put"),
            ("async fn put_room_state(", "ContractRequest::Put"),
            (
                "async fn migrate_room_to_new_contract(",
                "ContractRequest::Put",
            ),
        ] {
            let start = src
                .find(fn_name)
                .unwrap_or_else(|| panic!("`{fn_name}` must exist"));
            let put_at = src[start..]
                .find(next_marker)
                .map(|off| start + off)
                .unwrap_or_else(|| panic!("`{fn_name}` has no {next_marker}"));
            assert!(
                src[start..put_at].contains(gate),
                "`{fn_name}` PUTs the room contract without first checking \
                 `{gate}`; a stale riverctl would publish its own bundled code onto a \
                 generation River has moved past"
            );
        }
    }

    /// Every whole-state PUT of the room contract sends the state normalized
    /// by `ChatRoomStateV1::normalized`: `validate_state` accepts only states
    /// cleanup leaves unchanged. For each of the four PUT sites (and there
    /// are exactly four), the binding serialized into the `WrappedState` is
    /// the one `.normalized(` produced, and where the site strips the upgrade
    /// pointer, it normalizes AFTER the strip (the strip's output is what is
    /// sent).
    #[test]
    fn every_room_contract_put_sends_a_normalized_state() {
        let full = include_str!("api.rs");
        let src = full
            .split("\n#[cfg(test)]\nmod ")
            .next()
            .expect("api.rs has production code before its tests");
        assert_eq!(
            src.matches("ContractRequest::Put {").count(),
            4,
            "a room-contract PUT site was added or removed; pin it here"
        );
        for (fn_name, var, strips) in [
            ("pub async fn create_room(", "room_state", false),
            ("pub async fn republish_room(", "room_state", true),
            ("async fn put_room_state(", "state_to_put", true),
            (
                "async fn migrate_room_to_new_contract(",
                "state_to_put",
                true,
            ),
        ] {
            let start = src
                .find(fn_name)
                .unwrap_or_else(|| panic!("`{fn_name}` must exist"));
            let body = &src[start..];
            let put = body
                .find("ContractRequest::Put {")
                .unwrap_or_else(|| panic!("`{fn_name}` has no PUT"));
            let body = &body[..put];
            let compact: String = body.split_whitespace().collect();
            let binding = format!("let{var}={var}.normalized(");
            let normalized = compact.find(&binding).unwrap_or_else(|| {
                panic!("`{fn_name}` does not rebind `{var}` to its normalized form")
            });
            let serialized = compact
                .rfind(&format!("into_writer(&{var},"))
                .unwrap_or_else(|| panic!("`{fn_name}` does not serialize `{var}`"));
            assert!(
                normalized < serialized,
                "`{fn_name}` serializes `{var}` before normalizing it"
            );
            assert!(
                !compact[normalized + binding.len()..serialized].contains(&format!("let{var}=")),
                "`{fn_name}` rebinds `{var}` between normalizing and serializing it"
            );
            if strips {
                let strip = compact
                    .find("strip_upgrade_pointer_for_forward_put(")
                    .unwrap_or_else(|| panic!("`{fn_name}` does not strip the pointer"));
                assert!(
                    strip < normalized,
                    "`{fn_name}` normalizes before stripping the upgrade pointer"
                );
            }
        }
    }

    /// The legacy registry derives a contract key exactly as the live code path
    /// (`compute_contract_key` / `owner_vk_to_contract_key`) does. If this ever
    /// drifts, every backward probe would target the wrong contract instance
    /// and silently fail to recover any room. (freenet/river#292)
    #[test]
    fn legacy_derivation_matches_live_key_for_current_wasm() {
        // Any valid signing key works; SigningKey::from_bytes treats the bytes
        // as the seed and is infallible for any 32-byte input.
        let owner = SigningKey::from_bytes(&[7u8; 32]).verifying_key();
        let current_code_hash: [u8; 32] = *blake3::hash(ROOM_CONTRACT_WASM).as_bytes();
        let via_registry =
            river_core::migration::contract_key_for_code_hash(&owner, &current_code_hash);
        // bundled-wasm-ok: this test's whole point is that the registry's
        // derivation matches the bundled one for the same code hash.
        let via_live = compute_contract_key(&owner);
        assert_eq!(
            via_registry.id(),
            via_live.id(),
            "registry-derived key must match the live owner_vk_to_contract_key derivation"
        );
    }

    /// The premise of `migrate_room_to_new_contract`'s pre-send check: the
    /// container it PUTs is keyed exactly as the key it waits for, which
    /// `ensure_room_migrated` takes from the room anchor, i.e. the registry
    /// derivation for the bundled code hash once `PublishCode` is authorized.
    #[test]
    fn migration_container_key_matches_the_anchor_derivation() {
        let owner = SigningKey::from_bytes(&[7u8; 32]).verifying_key();
        // bundled-wasm-ok: this test is about the bundled container's key.
        let container = bundled_room_contract_container(&owner).unwrap();
        let via_anchor =
            river_core::migration::contract_key_for_code_hash(&owner, &bundled_room_code_hash());
        assert_eq!(container.key().id(), via_anchor.id());
    }

    /// The current room-contract WASM must NOT be in the legacy registry — the
    /// registry holds only *previous* generations. Listing the current hash
    /// would make a probe redundantly re-fetch the current contract.
    #[test]
    fn current_wasm_is_not_in_legacy_registry() {
        let current_code_hash: [u8; 32] = *blake3::hash(ROOM_CONTRACT_WASM).as_bytes();
        assert!(
            !river_core::migration::LEGACY_ROOM_CONTRACT_CODE_HASHES.contains(&current_code_hash),
            "current room-contract WASM hash {} is listed in legacy_room_contracts.toml; \
             the registry must contain only previous generations",
            blake3::hash(ROOM_CONTRACT_WASM).to_hex()
        );
    }

    /// Build a `ChatRoomStateV1` carrying an upgrade pointer to the contract
    /// instance whose 32-byte id is `target`.
    fn state_pointing_at(target: [u8; 32]) -> ChatRoomStateV1 {
        use river_core::room_state::upgrade::{AuthorizedUpgradeV1, OptionalUpgradeV1, UpgradeV1};
        let sk = SigningKey::from_bytes(&[9u8; 32]);
        let upgrade = UpgradeV1 {
            owner_member_id: MemberId::from(&sk.verifying_key()),
            version: 1,
            new_chatroom_address: blake3::Hash::from(target),
        };
        ChatRoomStateV1 {
            upgrade: OptionalUpgradeV1(Some(AuthorizedUpgradeV1::new(upgrade, &sk))),
            ..Default::default()
        }
    }

    /// `next_upgrade_hop` returns `None` for a state with no upgrade pointer —
    /// the chain walk terminates.
    #[test]
    fn next_upgrade_hop_none_without_pointer() {
        let mut visited = HashSet::new();
        let known = HashSet::new();
        assert!(next_upgrade_hop(&ChatRoomStateV1::default(), &mut visited, &known).is_none());
    }

    /// `next_upgrade_hop` follows a pointer to an unvisited, unknown contract
    /// (a genuine forward upgrade) and records it in the visited-set.
    #[test]
    fn next_upgrade_hop_follows_unvisited_pointer() {
        let target = [5u8; 32];
        let mut visited = HashSet::new();
        let known = HashSet::new();
        let next = next_upgrade_hop(&state_pointing_at(target), &mut visited, &known)
            .expect("a pointer to a fresh contract must be followed");
        assert_eq!(next, ContractInstanceId::new(target));
        assert!(
            visited.contains(&next),
            "the followed target must be recorded"
        );
    }

    /// `next_upgrade_hop` returns `None` when the pointer targets an
    /// already-visited contract — the cycle guard that stops a chain that
    /// loops back on itself.
    #[test]
    fn next_upgrade_hop_stops_on_cycle() {
        let target = [5u8; 32];
        let mut visited = HashSet::new();
        let known = HashSet::new();
        visited.insert(ContractInstanceId::new(target));
        assert!(
            next_upgrade_hop(&state_pointing_at(target), &mut visited, &known).is_none(),
            "a pointer back to an already-visited contract must stop the walk"
        );
    }

    /// Core regression for freenet/river#427: `next_upgrade_hop` REFUSES to
    /// follow a pointer whose target is a KNOWN generation (the current bundled
    /// key or a legacy/backward key). Such a pointer is current-or-older, not a
    /// genuine forward upgrade — following it walked riverctl backward onto a
    /// stale generation and returned the older state.
    #[test]
    fn next_upgrade_hop_refuses_known_backward_key() {
        let target = [5u8; 32];
        let target_id = ContractInstanceId::new(target);
        // The pointer target is a KNOWN key (e.g. an older generation for this
        // owner). Even though it is unvisited, it must not be followed.
        let mut known = HashSet::new();
        known.insert(target_id);
        let mut visited = HashSet::new();
        assert!(
            next_upgrade_hop(&state_pointing_at(target), &mut visited, &known).is_none(),
            "a pointer to a known (current-or-legacy) generation must NOT be followed"
        );
        assert!(
            !visited.contains(&target_id),
            "a refused known-key hop must not be recorded as visited"
        );
    }

    /// Build a minimal owner-signed `ChatRoomStateV1` carrying the given
    /// owner-authored public messages. Owner-authored messages survive
    /// `post_apply_cleanup` (`author == owner_id`), so no explicit membership is
    /// needed for them to persist through a merge.
    fn owner_state_with_messages(owner_sk: &SigningKey, texts: &[&str]) -> ChatRoomStateV1 {
        use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        let owner_vk = owner_sk.verifying_key();
        let config = Configuration {
            owner_member_id: owner_vk.into(),
            ..Default::default()
        };
        let mut state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, owner_sk),
            ..Default::default()
        };
        for (i, text) in texts.iter().enumerate() {
            let message = MessageV1 {
                room_owner: owner_vk.into(),
                author: MemberId::from(&owner_vk),
                content: RoomMessageBody::public((*text).to_string()),
                time: (std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64)).into(),
            };
            state
                .recent_messages
                .messages
                .push(AuthorizedMessageV1::new(message, owner_sk));
        }
        state.recent_messages.rebuild_actions_state();
        state
    }

    /// Following a genuine forward pointer MERGES the followed state into the
    /// authoritative base instead of REPLACING it (freenet/river#427): a message
    /// present on the base survives even when the followed state lacks it. The
    /// pre-#427 `state = next_state` would have dropped it.
    #[test]
    fn fold_forward_upgrade_state_keeps_base_messages() {
        let owner_sk = SigningKey::from_bytes(&[42u8; 32]);
        let params = ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        };

        // Base (current generation) holds a message the followed state lacks.
        let base = owner_state_with_messages(&owner_sk, &["on the current key"]);
        // Followed (pointer target) has the same owner/config but NO messages.
        let followed = owner_state_with_messages(&owner_sk, &[]);

        let merged = fold_forward_upgrade_state(&base, &followed, &params);

        let texts: Vec<String> = merged
            .recent_messages
            .messages
            .iter()
            .map(|m| message_display_text(&merged, m))
            .collect();
        assert!(
            texts.iter().any(|t| t == "on the current key"),
            "merge must preserve the base-key message the followed state lacked; got {texts:?}"
        );
    }

    /// The merge also ADDS content the followed (newer) generation carries that
    /// the base lacks — a genuine forward upgrade's new messages are not lost.
    #[test]
    fn fold_forward_upgrade_state_adds_followed_messages() {
        let owner_sk = SigningKey::from_bytes(&[43u8; 32]);
        let params = ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        };
        let base = owner_state_with_messages(&owner_sk, &["base msg"]);
        let followed = owner_state_with_messages(&owner_sk, &["base msg", "followed msg"]);

        let merged = fold_forward_upgrade_state(&base, &followed, &params);

        let texts: Vec<String> = merged
            .recent_messages
            .messages
            .iter()
            .map(|m| message_display_text(&merged, m))
            .collect();
        assert!(
            texts.iter().any(|t| t == "base msg"),
            "merge must keep the base message; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "followed msg"),
            "merge must add the followed generation's new message; got {texts:?}"
        );
    }

    /// The forward-migration PUT strips the upgrade pointer (freenet/river#427):
    /// the state PUT onto the new/current contract must carry `upgrade = None`,
    /// so migration never carries a stale forward/backward pointer forward.
    #[test]
    fn strip_upgrade_pointer_for_forward_put_clears_pointer() {
        let poisoned = state_pointing_at([5u8; 32]);
        assert!(
            poisoned.upgrade.0.is_some(),
            "precondition: the source state carries an upgrade pointer"
        );
        let cleaned = strip_upgrade_pointer_for_forward_put(&poisoned);
        assert!(
            cleaned.upgrade.0.is_none(),
            "the forward-migration PUT payload must carry no upgrade pointer"
        );
    }

    /// Stripping is a no-op on a state that already has no pointer — the rest of
    /// the state is untouched.
    #[test]
    fn strip_upgrade_pointer_for_forward_put_noop_without_pointer() {
        let owner_sk = SigningKey::from_bytes(&[44u8; 32]);
        let state = owner_state_with_messages(&owner_sk, &["hi"]);
        assert!(state.upgrade.0.is_none());
        let cleaned = strip_upgrade_pointer_for_forward_put(&state);
        assert!(cleaned.upgrade.0.is_none());
        assert_eq!(
            cleaned.recent_messages.messages.len(),
            1,
            "stripping must not disturb the rest of the state"
        );
    }

    /// Build an owner-signed upgrade pointer to `target`.
    fn pointer_to(owner_sk: &SigningKey, target: [u8; 32]) -> OptionalUpgradeV1 {
        use river_core::room_state::upgrade::{AuthorizedUpgradeV1, UpgradeV1};
        let upgrade = UpgradeV1 {
            owner_member_id: MemberId::from(&owner_sk.verifying_key()),
            version: 1,
            new_chatroom_address: blake3::Hash::from(target),
        };
        OptionalUpgradeV1(Some(AuthorizedUpgradeV1::new(upgrade, owner_sk)))
    }

    /// P2-1 (freenet/river#427): a multi-generation forward chain
    /// base -> gen+1 -> gen+2 is walked ALL the way to the newest generation,
    /// merging every generation's content into the authoritative base. The
    /// pre-P2-1 bug read the next hop from the merged accumulator (which keeps
    /// the base's own pointer, since a lower-version onward pointer does not
    /// merge in), so the visited-set stopped the walk after gen+1 and gen+2's
    /// content was lost — the same stale-list symptom on a 2+-generation-stale
    /// riverctl. Advancing the cursor from the FETCHED generation fixes it.
    #[tokio::test]
    async fn walk_upgrade_chain_follows_multi_generation_forward_chain() {
        let owner_sk = SigningKey::from_bytes(&[71u8; 32]);
        let params = ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        };

        let base_bytes = [10u8; 32];
        let gen1_bytes = [11u8; 32];
        let gen2_bytes = [12u8; 32];
        let base_id = ContractInstanceId::new(base_bytes);
        let gen1_id = ContractInstanceId::new(gen1_bytes);
        let gen2_id = ContractInstanceId::new(gen2_bytes);

        // base -> gen1 -> gen2 (gen2 terminates). Each carries its own message.
        let mut base = owner_state_with_messages(&owner_sk, &["base msg"]);
        base.upgrade = pointer_to(&owner_sk, gen1_bytes);
        let mut gen1 = owner_state_with_messages(&owner_sk, &["gen1 msg"]);
        gen1.upgrade = pointer_to(&owner_sk, gen2_bytes);
        let gen2 = owner_state_with_messages(&owner_sk, &["gen2 msg"]);

        let states: HashMap<ContractInstanceId, ChatRoomStateV1> =
            HashMap::from([(gen1_id, gen1), (gen2_id, gen2)]);

        // gen1/gen2 are unknown, newer-than-current generations → genuine
        // forward hops. base_id is the starting cursor.
        let known_keys: HashSet<ContractInstanceId> = HashSet::new();

        let (merged, resolved_id) =
            walk_upgrade_chain(base, base_id, &known_keys, &params, |next| {
                let s = states.get(&next).cloned();
                Box::pin(std::future::ready(s))
            })
            .await;

        // Discovery-only: the resolved id stays the base generation.
        assert_eq!(
            resolved_id, base_id,
            "the resolved id must stay the base generation (discovery-only follow)"
        );

        let texts: Vec<String> = merged
            .recent_messages
            .messages
            .iter()
            .map(|m| message_display_text(&merged, m))
            .collect();
        assert!(
            texts.iter().any(|t| t == "base msg"),
            "base content must be kept; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "gen1 msg"),
            "gen+1 content must be merged in; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "gen2 msg"),
            "gen+2 content must be merged in — the walk must reach the newest \
             generation, not stall after gen+1; got {texts:?}"
        );
    }

    /// A backward pointer at the head of the chain is still refused even by the
    /// multi-hop walk: `known_keys` (current + legacy) gates every hop.
    #[tokio::test]
    async fn walk_upgrade_chain_refuses_backward_head_pointer() {
        let owner_sk = SigningKey::from_bytes(&[72u8; 32]);
        let params = ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        };
        let base_bytes = [20u8; 32];
        let legacy_bytes = [21u8; 32];
        let base_id = ContractInstanceId::new(base_bytes);
        let legacy_id = ContractInstanceId::new(legacy_bytes);

        // base carries a BACKWARD pointer to a known legacy generation.
        let mut base = owner_state_with_messages(&owner_sk, &["fresh current msg"]);
        base.upgrade = pointer_to(&owner_sk, legacy_bytes);
        // The legacy generation holds only stale/older content.
        let legacy = owner_state_with_messages(&owner_sk, &["stale older msg"]);
        let states: HashMap<ContractInstanceId, ChatRoomStateV1> =
            HashMap::from([(legacy_id, legacy)]);

        // legacy_id is a KNOWN generation for this owner.
        let known_keys: HashSet<ContractInstanceId> = HashSet::from([legacy_id]);

        let (result, resolved_id) =
            walk_upgrade_chain(base, base_id, &known_keys, &params, |next| {
                let s = states.get(&next).cloned();
                Box::pin(std::future::ready(s))
            })
            .await;

        assert_eq!(resolved_id, base_id);
        let texts: Vec<String> = result
            .recent_messages
            .messages
            .iter()
            .map(|m| message_display_text(&result, m))
            .collect();
        assert!(
            texts.iter().any(|t| t == "fresh current msg"),
            "the fresh current-key content must be returned; got {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "stale older msg"),
            "the backward pointer must NOT be followed to the stale generation; got {texts:?}"
        );
    }

    /// P2-3 + root-fix pin (freenet/river#427): every FORWARD-PUT choke point
    /// strips the upgrade pointer before its PUT. Guards against a future PUT
    /// site (or a refactor) silently dropping the strip and re-introducing
    /// poisoning of the current generation.
    #[test]
    fn forward_put_sites_strip_upgrade_pointer() {
        let src = include_str!("api.rs");
        for fn_name in [
            "async fn migrate_room_to_new_contract",
            "async fn put_room_state",
            "pub async fn republish_room",
        ] {
            let fn_start = src
                .find(fn_name)
                .unwrap_or_else(|| panic!("could not find `{fn_name}` in api.rs"));
            let rest = &src[fn_start..];
            let put_at = rest
                .find("ContractRequest::Put")
                .unwrap_or_else(|| panic!("`{fn_name}` has no ContractRequest::Put"));
            assert!(
                rest[..put_at].contains("strip_upgrade_pointer_for_forward_put"),
                "`{fn_name}` must call strip_upgrade_pointer_for_forward_put before its \
                 forward PUT (freenet/river#427)"
            );
        }
    }

    // --- freenet/river#398 phase 2b: the legacy recovery search now runs on
    // freenet_migrate's decision driver via `RiverCliProbeOps`. ---

    // Encode through the SAME production function `probe_legacy_bytes` uses, so
    // the round-trip tests exercise the real production encoding.
    fn encode_state(state: &ChatRoomStateV1) -> Vec<u8> {
        encode_probe_state(state).expect("a valid state serializes")
    }

    fn cli_id(n: u8) -> ContractInstanceId {
        ContractInstanceId::new([n; 32])
    }

    /// `RiverCliProbeOps` classification matches the pre-driver `try_get_state`:
    /// an owner-signed state is real (a hit), a default state is not (a miss),
    /// undecodable bytes decode to `None` (a miss), and `merge_with_local` is a
    /// pass-through — the CLI adopts the recovered network state verbatim and
    /// NEVER folds in device-local state (unlike the UI).
    #[test]
    fn river_cli_probe_ops_classifies_and_never_merges() {
        let owner_sk = SigningKey::from_bytes(&[71u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let ops = RiverCliProbeOps { owner_vk };

        let real = owner_state_with_messages(&owner_sk, &["hi"]);
        assert!(ops.is_real(&real), "an owner-signed state must be real");
        assert!(
            !ops.is_real(&ChatRoomStateV1::default()),
            "a default state must NOT be real (a miss)"
        );
        assert!(
            ops.decode(&encode_state(&real)).is_some(),
            "valid CBOR must decode"
        );
        assert!(
            ops.decode(&[0xffu8; 8]).is_none(),
            "undecodable bytes must map to None (a miss)"
        );

        // merge_with_local returns the recovered state untouched, ignoring the
        // local snapshot entirely. `real` and `local` carry distinct messages,
        // so a mistaken fold would change the message set.
        let local = owner_state_with_messages(&owner_sk, &["local-only message"]);
        let merged = ops.merge_with_local(real.clone(), &local);
        let real_ids: HashSet<_> = real
            .recent_messages
            .messages
            .iter()
            .map(|m| m.id())
            .collect();
        assert_eq!(
            merged.recent_messages.messages.len(),
            real.recent_messages.messages.len(),
            "the CLI must adopt the recovered state verbatim — no local merge"
        );
        assert!(
            merged
                .recent_messages
                .messages
                .iter()
                .all(|m| real_ids.contains(&m.id())),
            "no device-local message may appear in the merged result"
        );
    }

    /// `prepare_forward` must be identity: the CLI strips the upgrade pointer in
    /// `put_room_state` (freenet/river#427), NOT in the driver hook. Stripping
    /// here would change what is returned to the caller.
    #[test]
    fn river_cli_probe_ops_prepare_forward_is_identity() {
        let owner_sk = SigningKey::from_bytes(&[72u8; 32]);
        let ops = RiverCliProbeOps {
            owner_vk: owner_sk.verifying_key(),
        };
        // A state carrying a forward upgrade pointer (built via the module's
        // pointer helper) must come back through prepare_forward untouched.
        let mut state = owner_state_with_messages(&owner_sk, &["m"]);
        state.upgrade = pointer_to(&owner_sk, [9u8; 32]);
        let forwarded = ops.prepare_forward(state.clone());
        assert_eq!(
            forwarded.upgrade, state.upgrade,
            "prepare_forward must NOT strip the upgrade pointer (stripping happens \
             only in put_room_state — freenet/river#427)"
        );
    }

    /// End-to-end at the CLI level: two real generations, the driver adopts the
    /// NEWEST and never reads the older (anti-rollback), wiring `RiverCliProbeOps`
    /// into a real `ProbeDriver`.
    #[test]
    fn cli_driver_adopts_newest_real_generation() {
        let owner_sk = SigningKey::from_bytes(&[73u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let mut driver = new_probe_driver(
            RiverCliProbeOps { owner_vk },
            ChatRoomStateV1::default(),
            vec![cli_id(9), cli_id(5)],
        );
        let Step::Get(newest) = driver.next_action() else {
            panic!("expected a GET")
        };
        assert_eq!(newest, cli_id(9), "the newest generation is probed first");
        driver.on_response(
            newest,
            &encode_state(&owner_state_with_messages(&owner_sk, &["newest"])),
        );
        assert_eq!(driver.next_action(), Step::Done);
        let Some(Outcome::Recovered { source, merged, .. }) = driver.take_outcome() else {
            panic!("expected recovery");
        };
        assert_eq!(
            source,
            cli_id(9),
            "an older generation must not shadow the newer"
        );
        assert!(merged.configuration.verify_signature(&owner_vk).is_ok());
    }

    /// The shared driver constructor keeps the three settings riverctl's probe
    /// depends on. They are easy to drop in a refactor and each failure is
    /// silent:
    ///
    /// * without `NewestFirstWins`, an older generation can shadow a newer one;
    /// * without `continue_past_unknown`, the search stops at the first
    ///   generation that does not answer, and since riverctl reports every
    ///   miss as "did not answer", that is the FIRST candidate, so recovery
    ///   stops working entirely while every test still passes;
    /// * without `with_max_hops`, the crate's default 64-hop cap silently
    ///   strands the oldest generations once the registry outgrows it.
    #[test]
    fn the_shared_probe_driver_keeps_its_configuration() {
        let full = include_str!("api.rs");
        let start = full
            .find("fn new_probe_driver")
            .expect("new_probe_driver must exist");
        let end = full[start..]
            .find("\n/// Compute the contract key for a room")
            .map(|off| start + off)
            .expect("new_probe_driver must be followed by compute_contract_key's doc comment");
        let body = &full[start..end];
        for (needle, why) in [
            (
                "NewestFirstWins",
                "an older generation could shadow a newer one",
            ),
            (
                "continue_past_unknown",
                "the probe would stop at the first candidate that did not answer, and riverctl \
                 reports every miss that way, so recovery would stop working silently",
            ),
            (
                "with_max_hops",
                "the crate's default hop cap would silently strand the oldest generations",
            ),
        ] {
            assert!(
                body.contains(needle),
                "`new_probe_driver` no longer sets `{needle}`: {why}"
            );
        }
    }

    /// End-to-end: every generation misses (a silent one, then an undecodable
    /// response), so the driver exhausts, and the read path maps that to the
    /// not-found error. The CLI never seeds device-local state.
    ///
    /// The outcome is `Indeterminate` rather than `SeedLocal` because one
    /// candidate never answered, and freenet-migrate 0.6 keeps those apart:
    /// "asked everyone, found nothing" is a different fact from "somebody never
    /// answered". riverctl's I/O adapter cannot tell absence from silence, so
    /// every one of its misses is the latter. The mapping is what this test is
    /// really about, and it is unchanged: neither one seeds.
    #[test]
    fn cli_driver_exhausts_to_the_not_found_error() {
        let owner_sk = SigningKey::from_bytes(&[74u8; 32]);
        let mut driver = new_probe_driver(
            RiverCliProbeOps {
                owner_vk: owner_sk.verifying_key(),
            },
            ChatRoomStateV1::default(),
            vec![cli_id(2), cli_id(1)],
        );
        let Step::Get(a) = driver.next_action() else {
            panic!()
        };
        driver.on_unknown(a); // absent generation
        let Step::Get(b) = driver.next_action() else {
            panic!()
        };
        driver.on_response(b, &[0xffu8; 8]); // undecodable → miss
        assert_eq!(driver.next_action(), Step::Done);
        let outcome = driver.take_outcome();
        assert!(
            matches!(outcome, Some(Outcome::Indeterminate { .. })),
            "a candidate that never answered must exhaust to Indeterminate, not SeedLocal; \
             got {outcome:?}"
        );
        // The load-bearing half: whatever the variant is called, the read path
        // must map exhaustion to the not-found Err and PUT nothing.
        let err = resolve_legacy_recovery_outcome(outcome, cli_id(2), 2)
            .expect_err("the CLI never seeds device-local state");
        assert!(
            err.to_string().contains("Room not found"),
            "exhaustion must surface the stable not-found message; got: {err}"
        );
    }

    /// Source-grep pin: `fetch_room_state_with_recovery` must drive the legacy
    /// search through the decision driver (newest-first), route the outcome
    /// through the pure `resolve_legacy_recovery_outcome` mapping, AND contain
    /// exactly ONE forward PUT — the CLI-never-seeds guarantee. A refactor that
    /// re-introduced a hand-rolled loop, or added a seed-arm PUT, would fail
    /// this pin.
    #[test]
    fn legacy_recovery_routes_through_decision_driver() {
        let full = include_str!("api.rs");
        let fn_start = full
            .find("async fn fetch_room_state_with_recovery")
            .expect("fetch_room_state_with_recovery must exist");
        // Bound the slice at the next fn so we only inspect this function body.
        let rest = &full[fn_start..];
        let body_end = rest
            .find("async fn probe_legacy_bytes")
            .expect("probe_legacy_bytes must follow fetch_room_state_with_recovery");
        let body = &rest[..body_end];

        // The driver's configuration (newest-first, hop cap, continue-past-
        // unknown) lives in `new_probe_driver` and is pinned by
        // `the_shared_probe_driver_keeps_its_configuration`. What THIS pin
        // guards is that the recovery search still goes through it, rather than
        // re-rolling a driver with its own settings.
        assert!(
            body.contains("new_probe_driver("),
            "the legacy recovery search must build its driver through `new_probe_driver`, \
             which is where the newest-first policy and the hop cap live"
        );
        // The candidate list must come from the pointer-anchored plan, never
        // straight off the legacy registry. Anchored at the bundled generation
        // instead, a riverctl River has moved past searches a set that cannot
        // contain the live room (see `crate::pointer::probe_plan`).
        assert!(
            body.contains("probe_plan("),
            "the backward probe's candidates must come from `probe_plan`, so the search is \
             anchored on the RESOLVED generation and not on the WASM this binary bundles"
        );
        assert!(
            body.contains("resolve_legacy_recovery_outcome"),
            "the outcome->result mapping must go through the pure, unit-tested resolver, \
             not a hand-rolled match on Outcome"
        );
        // CLI-never-seeds: EXACTLY ONE forward PUT in the whole function. A
        // seed-arm PUT (or any second migration PUT) would make this 2 and slip
        // past a first-match `.find`. Exhaustion (SeedLocal / NoLegacy) maps to
        // the not-found Err inside the resolver (unit-tested separately) with no
        // PUT at all.
        assert_eq!(
            body.matches("put_room_state").count(),
            1,
            "fetch_room_state_with_recovery must contain exactly one put_room_state call — a \
             second would mean a seed-arm PUT slipped in (the CLI must never seed)"
        );
    }

    /// Build a `ChatRoomStateV1` with EVERY field non-default and owner-signed:
    /// configuration, members, member_info, bans, secrets, direct_messages,
    /// upgrade, version, and recent_messages carrying an edit + reaction +
    /// delete so the derived `actions_state` is non-trivially rebuilt.
    fn fully_populated_state(owner_sk: &SigningKey) -> ChatRoomStateV1 {
        use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
        use river_core::room_state::direct_messages::sign_direct_message;
        use river_core::room_state::member::{AuthorizedMember, Member};
        use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        use river_core::room_state::privacy::RoomCipherSpec;
        use river_core::room_state::secret::{
            AuthorizedEncryptedSecretForMember, AuthorizedSecretVersionRecord,
            EncryptedSecretForMemberV1, SecretVersionRecordV1,
        };
        use river_core::room_state::upgrade::{AuthorizedUpgradeV1, OptionalUpgradeV1, UpgradeV1};
        use river_core::room_state::version::StateVersion;

        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        // A distinct member (a fixed, owner-independent seed).
        let member_sk = SigningKey::from_bytes(&[201u8; 32]);
        let member_vk = member_sk.verifying_key();
        let member_id = MemberId::from(&member_vk);

        let mut state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: owner_id,
                    ..Default::default()
                },
                owner_sk,
            ),
            ..Default::default()
        };

        state.members.members.push(AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk,
            },
            owner_sk,
        ));

        state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new(
                MemberInfo::new_public(member_id, 1, "Nacho".to_string()),
                owner_sk,
            ));

        state.bans.0.push(AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: (std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(500)).into(),
                banned_user: member_id,
            },
            owner_id,
            owner_sk,
        ));

        state.secrets.current_version = 1;
        state
            .secrets
            .versions
            .push(AuthorizedSecretVersionRecord::new(
                SecretVersionRecordV1 {
                    version: 1,
                    cipher_spec: RoomCipherSpec::Aes256Gcm,
                    created_at: (std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(10))
                        .into(),
                },
                owner_sk,
            ));
        state
            .secrets
            .encrypted_secrets
            .push(AuthorizedEncryptedSecretForMember::new(
                EncryptedSecretForMemberV1 {
                    member_id,
                    secret_version: 1,
                    ciphertext: vec![1, 2, 3, 4],
                    nonce: [7u8; 12],
                    sender_ephemeral_public_key: [9u8; 32],
                    provider: owner_id,
                },
                owner_sk,
            ));

        state.direct_messages.messages.push(
            sign_direct_message(
                owner_sk,
                owner_id,
                member_id,
                &owner_vk,
                1234,
                vec![9, 9, 9],
            )
            .expect("owner->member DM signs"),
        );

        // recent_messages: two texts, then an edit + reaction on the first and a
        // delete of the second, so actions_state has edited_content, reactions,
        // and deleted entries after rebuild.
        let authored = |i: u64, body: RoomMessageBody| {
            AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: owner_id,
                    author: owner_id,
                    content: body,
                    time: (std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(i)).into(),
                },
                owner_sk,
            )
        };
        let msg_a = authored(1, RoomMessageBody::public("hello".to_string()));
        let msg_b = authored(2, RoomMessageBody::public("to delete".to_string()));
        let a_id = msg_a.id();
        let b_id = msg_b.id();
        state.recent_messages.messages.push(msg_a);
        state.recent_messages.messages.push(msg_b);
        state.recent_messages.messages.push(authored(
            3,
            RoomMessageBody::edit(a_id.clone(), "hello (edited)".to_string()),
        ));
        state.recent_messages.messages.push(authored(
            4,
            RoomMessageBody::reaction(a_id, "👍".to_string()),
        ));
        state
            .recent_messages
            .messages
            .push(authored(5, RoomMessageBody::delete(b_id)));

        state.upgrade = OptionalUpgradeV1(Some(AuthorizedUpgradeV1::new(
            UpgradeV1 {
                owner_member_id: owner_id,
                version: 2,
                new_chatroom_address: blake3::Hash::from([5u8; 32]),
            },
            owner_sk,
        )));

        state.version = StateVersion(7);

        // Rebuild the derived actions cache so the fixture's actions_state
        // matches what `decode` rebuilds — the round-trip's fidelity anchor.
        state.recent_messages.rebuild_actions_state();
        state
    }

    /// The re-encode -> re-decode surface `probe_legacy_bytes` +
    /// `RiverCliProbeOps::decode` introduces MUST be lossless across every field,
    /// including the `#[serde(skip)]` `actions_state` (rebuilt in `decode`). This
    /// encodes a fully-populated state exactly as `probe_legacy_bytes` does and
    /// asserts the driver decodes back an identical value.
    #[test]
    fn river_cli_probe_ops_roundtrips_fully_populated_state() {
        let owner_sk = SigningKey::from_bytes(&[200u8; 32]);
        let ops = RiverCliProbeOps {
            owner_vk: owner_sk.verifying_key(),
        };
        let original = fully_populated_state(&owner_sk);

        assert!(
            ops.is_real(&original),
            "the fully-populated owner-signed state must classify as real"
        );
        // `encode_state` uses the same ciborium::ser::into_writer as
        // `probe_legacy_bytes`.
        let decoded = ops
            .decode(&encode_state(&original))
            .expect("a fully-populated state must decode");
        assert_eq!(
            decoded, original,
            "the re-encode -> re-decode round-trip (incl. rebuild_actions_state) must be \
             lossless across every field"
        );
        // Guard the fixture itself: it must actually exercise the actions rebuild.
        let actions = &original.recent_messages.actions_state;
        assert!(
            !actions.edited_content.is_empty()
                && !actions.deleted.is_empty()
                && !actions.reactions.is_empty(),
            "the fixture must populate actions_state (edit + delete + reaction) so the \
             rebuild is genuinely exercised"
        );
    }

    /// End-to-end: a full `ProbeDriver` + `RiverCliProbeOps` run recovers a
    /// fully-populated room VERBATIM — `merge_with_local` is a pass-through and
    /// `prepare_forward` is identity, so `Outcome::Recovered.merged` equals the
    /// original byte-for-byte.
    #[test]
    fn cli_driver_recovers_fully_populated_room_verbatim() {
        let owner_sk = SigningKey::from_bytes(&[202u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let original = fully_populated_state(&owner_sk);

        let mut driver = new_probe_driver(
            RiverCliProbeOps { owner_vk },
            ChatRoomStateV1::default(),
            vec![cli_id(3), cli_id(2)],
        );
        let Step::Get(newest) = driver.next_action() else {
            panic!("expected a GET")
        };
        // Feed the bytes exactly as `probe_legacy_bytes` would.
        driver.on_response(newest, &encode_state(&original));
        assert_eq!(driver.next_action(), Step::Done);
        let Some(Outcome::Recovered { merged, .. }) = driver.take_outcome() else {
            panic!("expected recovery");
        };
        assert_eq!(
            merged, original,
            "the driver must recover the fully-populated room verbatim (no local merge, \
             no forward-strip)"
        );
    }

    /// The pure `resolve_legacy_recovery_outcome`, Recovered arm: returns the
    /// state under the CURRENT id and reports the forward-PUT decision. A legacy
    /// source (!= current) reports a forward PUT; a source == current (the
    /// defensive, unreachable-today guard) reports none.
    #[test]
    fn recovery_outcome_recovered_returns_state_and_reports_forward_put() {
        let owner_sk = SigningKey::from_bytes(&[203u8; 32]);
        let state = owner_state_with_messages(&owner_sk, &["recovered"]);
        let current = cli_id(1);

        let (out_state, out_id, migrate_forward) = resolve_legacy_recovery_outcome(
            Some(Outcome::Recovered {
                // 0.6 added `unresolved`: candidates that never answered.
                // Empty here, because these fixtures model a clean hit.
                unresolved: Vec::new(),
                merged: state.clone(),
                source: cli_id(9),
                truncated_fold: false,
            }),
            current,
            5,
        )
        .expect("Recovered maps to Ok");
        assert_eq!(
            out_state, state,
            "the recovered state is returned unchanged"
        );
        assert_eq!(out_id, current, "recovery returns the CURRENT contract id");
        assert!(
            migrate_forward,
            "a legacy source (!= current) must report forward-PUT = true"
        );

        let (_, _, migrate_same) = resolve_legacy_recovery_outcome(
            Some(Outcome::Recovered {
                // 0.6 added `unresolved`: candidates that never answered.
                // Empty here, because these fixtures model a clean hit.
                unresolved: Vec::new(),
                merged: state,
                source: current,
                truncated_fold: false,
            }),
            current,
            5,
        )
        .expect("Recovered maps to Ok");
        assert!(
            !migrate_same,
            "source == current must report forward-PUT = false (the defensive guard)"
        );
    }

    /// The pure `resolve_legacy_recovery_outcome`, non-Recovered arms: SeedLocal,
    /// NoLegacy, and an already-taken (None) outcome all map to the not-found
    /// Err — the CLI never seeds. The error TEXT is a stable contract, so it is
    /// pinned verbatim here.
    #[test]
    fn recovery_outcome_seed_local_and_no_legacy_map_to_not_found_err() {
        let current = cli_id(1);
        let default = ChatRoomStateV1::default();
        for outcome in [
            Some(Outcome::SeedLocal {
                local: default.clone(),
            }),
            Some(Outcome::NoLegacy {
                local: default.clone(),
            }),
            None,
        ] {
            let err = resolve_legacy_recovery_outcome(outcome, current, 5)
                .expect_err("every non-Recovered outcome must be the not-found Err (never a seed)");
            let msg = err.to_string();
            assert!(
                msg.contains(
                    "Room not found on the current contract or any of the 5 known previous \
                     contract generations."
                ),
                "the not-found Err text is a stable contract callers may match; got: {msg}"
            );
            assert!(
                msg.contains("garbage-collected from the network."),
                "the full not-found error text must be preserved; got: {msg}"
            );
        }
    }

    // --- freenet/river#442: the ACTIVE room-migration search
    // (`get_migration_state`) now runs on freenet_migrate's decision driver via
    // `RiverCliMigrationProbeOps`, completing what #437 did for the read path.
    // The two active-path differences from the read path pinned here: the merge
    // with local is a REAL CRDT merge, and exhaustion falls back to the local
    // cache (never an error). ---

    /// The pure `resolve_migration_state_outcome`: Recovered returns the merged
    /// state; SeedLocal and NoLegacy both fall back to the carried local
    /// snapshot (the active path migrates the local cache forward when nothing
    /// is on-network — it does NOT error like the read path); a defensive None
    /// falls back to the passed-in local cache.
    #[test]
    fn migration_outcome_recovered_returns_merged_others_seed_local() {
        let owner_sk = SigningKey::from_bytes(&[91u8; 32]);
        let merged = owner_state_with_messages(&owner_sk, &["merged network+local"]);
        let local = owner_state_with_messages(&owner_sk, &["local only"]);

        let out = resolve_migration_state_outcome(
            Some(Outcome::Recovered {
                // 0.6 added `unresolved`: candidates that never answered.
                // Empty here, because these fixtures model a clean hit.
                unresolved: Vec::new(),
                merged: merged.clone(),
                source: cli_id(9),
                truncated_fold: false,
            }),
            &local,
        );
        assert_eq!(
            out, merged,
            "Recovered must return the merged state verbatim"
        );

        // SeedLocal / NoLegacy both migrate the outcome's carried local forward.
        let seed = owner_state_with_messages(&owner_sk, &["seeded"]);
        assert_eq!(
            resolve_migration_state_outcome(
                Some(Outcome::SeedLocal {
                    local: seed.clone()
                }),
                &local
            ),
            seed,
            "SeedLocal must migrate the (carried) local snapshot forward"
        );
        let no_legacy = owner_state_with_messages(&owner_sk, &["nolegacy"]);
        assert_eq!(
            resolve_migration_state_outcome(
                Some(Outcome::NoLegacy {
                    local: no_legacy.clone()
                }),
                &local
            ),
            no_legacy,
            "NoLegacy must migrate the (carried) local snapshot forward"
        );
        assert_eq!(
            resolve_migration_state_outcome(None, &local),
            local,
            "an already-taken outcome falls back to the local cache (never an error)"
        );
    }

    /// The active-migration ops delegate decode + is_real to the shared
    /// `RiverCliProbeOps` classifier (one classifier of record for both paths):
    /// an owner-signed state is real, a default is not, undecodable bytes miss.
    #[test]
    fn migration_probe_ops_classifies_via_shared_classifier() {
        let owner_sk = SigningKey::from_bytes(&[93u8; 32]);
        let ops = RiverCliMigrationProbeOps {
            inner: RiverCliProbeOps {
                owner_vk: owner_sk.verifying_key(),
            },
        };
        assert!(ops.is_real(&owner_state_with_messages(&owner_sk, &["hi"])));
        assert!(
            !ops.is_real(&ChatRoomStateV1::default()),
            "a default state must NOT be real (a miss)"
        );
        assert!(
            ops.decode(&encode_state(&owner_state_with_messages(
                &owner_sk,
                &["hi"]
            )))
            .is_some(),
            "valid CBOR must decode"
        );
        assert!(
            ops.decode(&[0xffu8; 8]).is_none(),
            "undecodable bytes must map to None (a miss)"
        );
    }

    /// THE distinguishing active-path behavior: `merge_with_local` is the REAL
    /// CRDT merge, NOT the read path's pass-through. Recovered and local carry
    /// DISJOINT owner-authored messages; the merge must contain BOTH — a
    /// pass-through would silently drop the device-local message.
    #[test]
    fn migration_probe_ops_merge_with_local_is_the_real_merge() {
        let owner_sk = SigningKey::from_bytes(&[92u8; 32]);
        let ops = RiverCliMigrationProbeOps {
            inner: RiverCliProbeOps {
                owner_vk: owner_sk.verifying_key(),
            },
        };
        let recovered = owner_state_with_messages(&owner_sk, &["network-only"]);
        let local = owner_state_with_messages(&owner_sk, &["local-only"]);

        let merged = ops.merge_with_local(recovered, &local);
        let texts: Vec<String> = merged
            .recent_messages
            .messages
            .iter()
            .map(|m| message_display_text(&merged, m))
            .collect();
        assert!(
            texts.iter().any(|t| t == "network-only"),
            "the recovered network message must survive the merge; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "local-only"),
            "the device-local message must be folded in (the ACTIVE path's real \
             merge, not the read path's pass-through); got {texts:?}"
        );
    }

    /// `migration_candidate_ids` puts the stored previous_contract_key FIRST,
    /// then the legacy registry newest-first, listing the stored key ONCE even
    /// when it is also a registry generation. Protection against a transient
    /// miss no longer depends on a second GET to the same key (freenet-core#6807
    /// answers that from a cached NotFound); it comes from keeping the key.
    #[test]
    fn migration_candidates_put_stored_key_first_without_duplicate() {
        let owner = SigningKey::from_bytes(&[94u8; 32]).verifying_key();
        let legacy: Vec<ContractInstanceId> =
            river_core::migration::legacy_contract_keys_for_owner(&owner)
                .iter()
                .map(|k| *k.id())
                .collect();
        assert!(
            !legacy.is_empty(),
            "precondition: the owner has at least one legacy generation to probe"
        );

        // A distinct stored key (not in the registry) is prepended; registry follows.
        let distinct = cli_id(200);
        assert!(
            !legacy.contains(&distinct),
            "fixture: the distinct stored key must not collide with the registry"
        );
        let with_distinct = migration_candidate_ids(&Some(distinct.to_string()), &owner);
        assert_eq!(
            with_distinct.first(),
            Some(&distinct),
            "the stored key must be probed first (the fast path)"
        );
        assert_eq!(
            &with_distinct[1..],
            &legacy[..],
            "the full registry follows the stored key, in newest-first order"
        );

        // A stored key that IS a registry generation appears exactly once, first.
        let dup = legacy[0];
        let with_dup = migration_candidate_ids(&Some(dup.to_string()), &owner);
        assert_eq!(
            with_dup, legacy,
            "stored key first, listed once, order kept"
        );
        assert_eq!(
            with_dup.iter().filter(|&&id| id == dup).count(),
            1,
            "a stored key that is also a registry generation must not be listed twice"
        );
        // A stored key in the middle of the registry moves to the front, once.
        assert!(
            legacy.len() > 2,
            "precondition: the registry has a middle generation"
        );
        let mid = legacy[2];
        let with_mid = migration_candidate_ids(&Some(mid.to_string()), &owner);
        assert_eq!(with_mid.len(), legacy.len());
        assert_eq!(with_mid[0], mid);
        assert_eq!(with_mid.iter().filter(|&&id| id == mid).count(), 1);

        // No stored key, or an unparseable one → just the registry.
        assert_eq!(migration_candidate_ids(&None, &owner), legacy);
        assert_eq!(
            migration_candidate_ids(&Some("not-a-contract-id".to_string()), &owner),
            legacy,
            "an unparseable stored key is skipped, leaving the registry"
        );
    }

    fn recovered(source: ContractInstanceId) -> Option<Outcome<ChatRoomStateV1>> {
        let sk = SigningKey::from_bytes(&[98u8; 32]);
        Some(Outcome::Recovered {
            merged: owner_state_with_messages(&sk, &["x"]),
            source,
            unresolved: Vec::new(),
            truncated_fold: false,
        })
    }

    /// The clear decision: only a state read FROM the stored key clears it.
    #[test]
    fn previous_key_cleared_only_when_its_own_state_was_read() {
        let stored = Some(cli_id(9).to_string());
        let local = owner_state_with_messages(&SigningKey::from_bytes(&[98u8; 32]), &["l"]);
        assert_eq!(
            probe_previous_key_disposition(&recovered(cli_id(9)), &stored),
            PreviousKeyDisposition::Clear
        );
        // An OLDER generation answered: the newer stored key was skipped.
        assert_eq!(
            probe_previous_key_disposition(&recovered(cli_id(5)), &stored),
            PreviousKeyDisposition::KeepMissed
        );
        assert_eq!(
            probe_previous_key_disposition(
                &Some(Outcome::SeedLocal {
                    local: local.clone()
                }),
                &stored
            ),
            PreviousKeyDisposition::KeepMissed
        );
        assert_eq!(
            probe_previous_key_disposition(
                &Some(Outcome::NoLegacy {
                    local: local.clone()
                }),
                &stored
            ),
            PreviousKeyDisposition::KeepMissed
        );
        assert_eq!(
            probe_previous_key_disposition::<ChatRoomStateV1>(&None, &stored),
            PreviousKeyDisposition::KeepMissed
        );
        // No stored key / unparseable stored key can never "match".
        assert_eq!(
            probe_previous_key_disposition(&recovered(cli_id(9)), &None),
            PreviousKeyDisposition::KeepMissed
        );
        assert_eq!(
            probe_previous_key_disposition(&recovered(cli_id(9)), &Some("junk".into())),
            PreviousKeyDisposition::KeepMissed
        );
    }

    fn room_with_previous(prev: Option<&str>) -> crate::storage::StoredRoomInfo {
        let sk = SigningKey::from_bytes(&[98u8; 32]);
        crate::storage::StoredRoomInfo {
            signing_key_bytes: sk.to_bytes(),
            state: owner_state_with_messages(&sk, &["x"]),
            contract_key: "new".into(),
            self_authorized_member: None,
            invite_chain: vec![],
            previous_contract_key: prev.map(str::to_string),
            invitation_secrets: Default::default(),
            self_nickname: None,
            own_purges: Default::default(),
            previous_key_misses: Default::default(),
        }
    }

    fn some(k: &str) -> Option<String> {
        Some(k.to_string())
    }

    /// Applying dispositions to a stored record: misses must be spaced, a read
    /// resets, and only the third spaced miss forgets the key.
    #[test]
    fn dispositions_apply_with_bounded_retries() {
        use crate::storage::PREVIOUS_KEY_MISS_SPACING_SECS as GAP;
        let mut info = room_with_previous(Some("prev"));
        let probed = some("prev");
        let miss = PreviousKeyDisposition::KeepMissed;
        let t = 5_000_000;
        apply_previous_key_disposition(&mut info, &probed, miss, t);
        for k in 1..10 {
            apply_previous_key_disposition(&mut info, &probed, miss, t + k);
        }
        assert_eq!(info.previous_key_misses.count, 1, "a burst counts once");
        apply_previous_key_disposition(&mut info, &probed, miss, t + GAP);
        assert!(
            info.previous_contract_key.is_some(),
            "two misses keep the key"
        );
        // A read (failed PUT) resets the count and keeps the key.
        apply_previous_key_disposition(
            &mut info,
            &probed,
            PreviousKeyDisposition::KeepRead,
            t + 2 * GAP,
        );
        assert_eq!(info.previous_key_misses.count, 0);
        assert!(info.previous_contract_key.is_some());
        for k in 3..5 {
            apply_previous_key_disposition(&mut info, &probed, miss, t + k * GAP);
            assert!(info.previous_contract_key.is_some());
        }
        apply_previous_key_disposition(&mut info, &probed, miss, t + 5 * GAP);
        assert_eq!(
            info.previous_contract_key, None,
            "third spaced miss gives up"
        );
    }

    /// A hit after two spaced misses, on the real apply path: the key is
    /// forgotten and the count is back to zero.
    #[test]
    fn hit_after_two_misses_clears_key_and_count() {
        use crate::storage::PREVIOUS_KEY_MISS_SPACING_SECS as GAP;
        let mut info = room_with_previous(Some("prev"));
        let probed = some("prev");
        let t = 7_000_000;
        for k in 0..2 {
            apply_previous_key_disposition(
                &mut info,
                &probed,
                PreviousKeyDisposition::KeepMissed,
                t + k * GAP,
            );
        }
        assert_eq!(info.previous_key_misses.count, 2);
        apply_previous_key_disposition(
            &mut info,
            &probed,
            PreviousKeyDisposition::Clear,
            t + 2 * GAP,
        );
        assert_eq!(info.previous_contract_key, None);
        assert_eq!(info.previous_key_misses.count, 0);
    }

    /// A concurrent riverctl re-keyed the room between our load and our settle:
    /// the disposition was about the OLD previous key, so neither Clear nor a
    /// miss may touch the NEW one.
    #[test]
    fn disposition_for_a_changed_previous_key_is_a_no_op() {
        for d in [
            PreviousKeyDisposition::Clear,
            PreviousKeyDisposition::KeepMissed,
            PreviousKeyDisposition::KeepRead,
            PreviousKeyDisposition::KeepSuppressed,
        ] {
            let mut info = room_with_previous(Some("newer-prev"));
            info.previous_key_misses.count = 2;
            info.previous_key_misses.last_miss_unix = 100;
            let before = info.previous_key_misses;
            apply_previous_key_disposition(&mut info, &some("old-prev"), d, 9_000_000);
            assert_eq!(info.previous_contract_key, some("newer-prev"), "{d:?}");
            assert_eq!(info.previous_key_misses, before, "{d:?}");
        }
        // The key was already cleared by someone else: also a no-op.
        let mut info = room_with_previous(None);
        apply_previous_key_disposition(
            &mut info,
            &some("old-prev"),
            PreviousKeyDisposition::KeepMissed,
            9_000_000,
        );
        assert_eq!(info.previous_key_misses.count, 0);
    }

    /// The stranding scenario end to end: the newest key (the stored one)
    /// misses, an OLDER generation hits. Its state is migrated, but the stored
    /// key survives the first two such runs and is dropped on the third.
    #[test]
    fn stranding_scenario_keeps_newest_key_for_two_runs() {
        use crate::storage::PREVIOUS_KEY_MISS_SPACING_SECS as GAP;
        let owner_sk = SigningKey::from_bytes(&[97u8; 32]);
        let stored = cli_id(9).to_string();
        for prior_misses in 0..3u64 {
            let mut driver = new_probe_driver(
                RiverCliMigrationProbeOps {
                    inner: RiverCliProbeOps {
                        owner_vk: owner_sk.verifying_key(),
                    },
                },
                owner_state_with_messages(&owner_sk, &["local"]),
                vec![cli_id(9), cli_id(5)],
            );
            let Step::Get(first) = driver.next_action() else {
                panic!()
            };
            driver.on_unknown(first);
            let Step::Get(older) = driver.next_action() else {
                panic!()
            };
            driver.on_response(
                older,
                &encode_state(&owner_state_with_messages(&owner_sk, &["older"])),
            );
            let outcome = driver.take_outcome();
            let disposition = probe_previous_key_disposition(&outcome, &some(&stored));

            let mut info = room_with_previous(Some(&stored));
            // Earlier runs, spaced apart, each already counted a miss.
            let t0 = 3_000_000;
            for k in 0..prior_misses {
                apply_previous_key_disposition(
                    &mut info,
                    &some(&stored),
                    PreviousKeyDisposition::KeepMissed,
                    t0 + k * GAP,
                );
            }
            apply_previous_key_disposition(
                &mut info,
                &some(&stored),
                disposition,
                t0 + prior_misses * GAP,
            );
            if prior_misses < 2 {
                assert_eq!(
                    info.previous_contract_key,
                    some(&stored),
                    "run {}: the skipped newest key must survive",
                    prior_misses + 1
                );
            } else {
                assert_eq!(
                    info.previous_contract_key, None,
                    "third spaced miss drops it"
                );
            }
        }
    }

    /// A probe read the stored key but the migrating PUT failed: with 2 prior
    /// misses the key is kept and the budget reset, so one later miss cannot
    /// drop a key that was readable.
    #[test]
    fn failed_put_after_a_read_resets_the_miss_budget() {
        use crate::storage::PREVIOUS_KEY_MISS_SPACING_SECS as GAP;
        assert_eq!(
            disposition_after_failed_put(PreviousKeyDisposition::Clear),
            PreviousKeyDisposition::KeepRead
        );
        assert_eq!(
            disposition_after_failed_put(PreviousKeyDisposition::KeepMissed),
            PreviousKeyDisposition::KeepMissed
        );
        assert_eq!(
            disposition_after_failed_put(PreviousKeyDisposition::KeepSuppressed),
            PreviousKeyDisposition::KeepSuppressed
        );
        let mut info = room_with_previous(Some("prev"));
        let probed = some("prev");
        let t = 6_000_000;
        for k in 0..2 {
            apply_previous_key_disposition(
                &mut info,
                &probed,
                PreviousKeyDisposition::KeepMissed,
                t + k * GAP,
            );
        }
        // The probe's disposition for a read of the stored key, then the PUT fails.
        apply_previous_key_disposition(
            &mut info,
            &probed,
            disposition_after_failed_put(PreviousKeyDisposition::Clear),
            t + 2 * GAP,
        );
        assert_eq!(info.previous_key_misses.count, 0);
        // One later miss does not drop the key.
        apply_previous_key_disposition(
            &mut info,
            &probed,
            PreviousKeyDisposition::KeepMissed,
            t + 3 * GAP,
        );
        assert_eq!(info.previous_contract_key, probed);
    }

    /// A suppressed run never fetched the key, so it must not count a miss
    /// even when it finishes after the spacing window has closed.
    #[test]
    fn suppressed_run_never_counts_a_miss() {
        use crate::storage::PREVIOUS_KEY_MISS_SPACING_SECS as GAP;
        let mut info = room_with_previous(Some("prev"));
        let probed = some("prev");
        let t = 4_000_000;
        for k in 0..2 {
            apply_previous_key_disposition(
                &mut info,
                &probed,
                PreviousKeyDisposition::KeepMissed,
                t + k * GAP,
            );
        }
        let before = info.previous_key_misses;
        // Started inside the window, settles long after it closed.
        for late in [GAP * 2 - 1, GAP * 3, GAP * 50] {
            apply_previous_key_disposition(
                &mut info,
                &probed,
                PreviousKeyDisposition::KeepSuppressed,
                t + GAP + late,
            );
        }
        assert_eq!(info.previous_key_misses, before);
        assert_eq!(info.previous_contract_key, probed);
    }

    /// Within the spacing window after a counted miss the probe is skipped; a
    /// miss outside it, a backwards clock, or an unreadable clock never skips.
    #[test]
    fn probe_is_suppressed_only_inside_the_spacing_window() {
        use crate::storage::{PreviousKeyMisses, PREVIOUS_KEY_MISS_SPACING_SECS as GAP};
        let none = PreviousKeyMisses::default();
        let one = PreviousKeyMisses {
            count: 1,
            last_miss_unix: 1_000,
        };
        assert!(!previous_key_probe_suppressed(&none, Some(1_000)));
        assert!(previous_key_probe_suppressed(&one, Some(1_000)));
        assert!(previous_key_probe_suppressed(&one, Some(1_000 + GAP - 1)));
        assert!(!previous_key_probe_suppressed(&one, Some(1_000 + GAP)));
        assert!(
            !previous_key_probe_suppressed(&one, Some(500)),
            "a clock that went backwards must not suppress"
        );
        assert!(!previous_key_probe_suppressed(&one, None));
    }

    /// The new-contract-exists path: a failed fetch of the old contract keeps
    /// the key (this used to clear it), and so does a failed merge PUT.
    #[test]
    fn existing_contract_path_keeps_key_unless_fetched_and_merged() {
        assert_eq!(
            existing_contract_previous_key_disposition(true, true),
            PreviousKeyDisposition::Clear
        );
        assert_eq!(
            existing_contract_previous_key_disposition(true, false),
            PreviousKeyDisposition::KeepRead
        );
        assert_eq!(
            existing_contract_previous_key_disposition(false, false),
            PreviousKeyDisposition::KeepMissed
        );
    }

    /// Driver level: a miss on the newest generation walks to an older one
    /// (no retry GET), and the outcome's disposition then KEEPS the stored key,
    /// so the newer generation's network-only state is retried on a later run
    /// rather than forgotten.
    #[test]
    fn miss_then_older_generation_recovers_but_keeps_stored_key() {
        let owner_sk = SigningKey::from_bytes(&[97u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let local = owner_state_with_messages(&owner_sk, &["local"]);
        let mut driver = new_probe_driver(
            RiverCliMigrationProbeOps {
                inner: RiverCliProbeOps { owner_vk },
            },
            local,
            vec![cli_id(9), cli_id(5)],
        );
        let Step::Get(first) = driver.next_action() else {
            panic!("expected a GET")
        };
        assert_eq!(first, cli_id(9));
        driver.on_unknown(first);
        let Step::Get(next) = driver.next_action() else {
            panic!("expected the older generation next, not a retry")
        };
        assert_eq!(next, cli_id(5), "no second GET to the missed key");
        driver.on_response(
            next,
            &encode_state(&owner_state_with_messages(&owner_sk, &["older"])),
        );
        let outcome = driver.take_outcome();
        assert!(matches!(outcome, Some(Outcome::Recovered { .. })));
        assert_eq!(
            probe_previous_key_disposition(&outcome, &Some(cli_id(9).to_string())),
            PreviousKeyDisposition::KeepMissed,
            "the older generation's state is migrated, but the stored key is kept"
        );
    }

    /// Source pins on the wiring, over comment-stripped production code: the
    /// migration paths settle through the dispositions with the REAL results,
    /// never clear the key directly, and the exits that skip settling are the
    /// ones listed here.
    #[test]
    fn migration_wires_dispositions_from_real_results() {
        use super::authorize_send_tests::{method_body, production_source, strip_comment_lines};
        let production = production_source(include_str!("api.rs"));
        assert!(production.problems.is_empty(), "{:?}", production.problems);
        // Drop trailing `//` comments too, so a comment cannot satisfy a pin.
        let code: String = strip_comment_lines(&production.source)
            .lines()
            .map(|l| l.split(" // ").next().unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code.contains("clear_previous_contract_key"),
            "production code must not clear previous_contract_key directly"
        );
        let body = method_body(&code, "pub async fn ensure_room_migrated(")
            .expect("ensure_room_migrated must exist");
        assert_eq!(
            body.matches("self.settle_previous_contract_key(").count(),
            5,
            "timeout path, GetResponse put-ok / put-failed / fetch-failed, and the \
             contract-missing path each settle exactly once"
        );
        // Dispositions come from the real results, not literals, where there is one.
        assert!(body.contains("existing_contract_previous_key_disposition(true, put.is_ok())"));
        assert!(body.contains("existing_contract_previous_key_disposition(false, false)"));
        assert_eq!(
            body.matches(".migrate_probed_state(").count(),
            2,
            "both probe paths PUT through the helper that settles on a failed PUT"
        );
        assert_eq!(
            body.matches("migrate_room_to_new_contract(").count(),
            1,
            "the only direct PUT left in ensure_room_migrated is the new-contract-exists path"
        );
        let helper = method_body(&code, "async fn migrate_probed_state(")
            .expect("migrate_probed_state must exist");
        assert!(
            helper.contains("disposition_after_failed_put(disposition)")
                && helper.contains("settle_previous_contract_key("),
            "a failed probe-path PUT must settle before returning the error"
        );
        assert_eq!(
            body.matches("let (state_to_migrate, disposition) = self")
                .count(),
            2,
            "both probe paths take the disposition from get_migration_state"
        );
        // Exits that deliberately do NOT settle: transport errors on the new
        // contract check and a `?` failure of the probe itself (key untouched,
        // retried next run). A failed migrating PUT is NOT among them: it
        // settles inside `migrate_probed_state`.
        for exit in [
            "Failed to check new contract",
            "Failed to receive response",
            ".get_migration_state(",
        ] {
            assert!(body.contains(exit), "expected deliberate exit: {exit}");
        }
        assert!(
            body.matches(".await?;").count() >= 4,
            "the `?` exits (the probe and the helper PUT, twice) are deliberate"
        );
        // Suppressed GetResponse branch: returns without settling (no count),
        // and the old-contract fetch comes AFTER the suppression check.
        let sup = body
            .find("if suppress_probe {")
            .expect("suppressed branch in the GetResponse path");
        let sup_end = sup + body[sup..].find("return Ok(expected_key);").unwrap();
        assert!(
            !body[sup..sup_end].contains("settle_previous_contract_key("),
            "a suppressed run must not settle (and so never counts a miss)"
        );
        assert!(
            sup < body.find("self.get_state_from_contract(").unwrap(),
            "the old-contract fetch must come after the suppression check"
        );
        let gms = method_body(&code, "async fn get_migration_state(")
            .expect("get_migration_state must exist");
        assert!(gms.contains("probe_previous_key_disposition("));
        let early = gms.find("if suppress_probe {").expect("early return");
        let early_end = early + gms[early..].find("return Ok((").unwrap();
        let ret = &gms[early_end..early_end + gms[early_end..].find(");").unwrap()];
        assert!(
            ret.contains("PreviousKeyDisposition::KeepSuppressed") && !ret.contains("KeepMissed"),
            "a suppressed probe must return the non-counting disposition: {ret}"
        );
        assert!(
            early < gms.find("migration_candidate_ids(").unwrap(),
            "a suppressed run must return before any candidate is probed"
        );
        let settle = method_body(&code, "fn settle_previous_contract_key(").unwrap();
        assert!(settle.contains("probed_key"));
    }

    /// End-to-end at the driver level: `RiverCliMigrationProbeOps` + a real
    /// `ProbeDriver` adopt the NEWEST real generation (anti-rollback) AND fold
    /// the local cache into it (the active path's real merge), then
    /// `resolve_migration_state_outcome` returns that merged state.
    #[test]
    fn cli_migration_driver_adopts_newest_and_merges_local() {
        let owner_sk = SigningKey::from_bytes(&[95u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let local = owner_state_with_messages(&owner_sk, &["local"]);
        let mut driver = new_probe_driver(
            RiverCliMigrationProbeOps {
                inner: RiverCliProbeOps { owner_vk },
            },
            local.clone(),
            vec![cli_id(9), cli_id(5)],
        );
        let Step::Get(newest) = driver.next_action() else {
            panic!("expected a GET")
        };
        assert_eq!(newest, cli_id(9), "the newest generation is probed first");
        driver.on_response(
            newest,
            &encode_state(&owner_state_with_messages(&owner_sk, &["network"])),
        );
        assert_eq!(
            driver.next_action(),
            Step::Done,
            "NewestFirstWins stops at the first real generation"
        );
        let state = resolve_migration_state_outcome(driver.take_outcome(), &local);
        let texts: Vec<String> = state
            .recent_messages
            .messages
            .iter()
            .map(|m| message_display_text(&state, m))
            .collect();
        assert!(
            texts.iter().any(|t| t == "network"),
            "the adopted network state must be kept; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "local"),
            "the local cache must be folded into the migrated state; got {texts:?}"
        );
    }

    /// End-to-end exhaustion: every candidate misses, so the driver reports
    /// SeedLocal — which the active path migrates FORWARD as the local cache
    /// (never an error, unlike the read path's not-found Err).
    #[test]
    fn cli_migration_driver_exhausts_to_local_cache() {
        let owner_sk = SigningKey::from_bytes(&[96u8; 32]);
        let local = owner_state_with_messages(&owner_sk, &["only local"]);
        let mut driver = new_probe_driver(
            RiverCliMigrationProbeOps {
                inner: RiverCliProbeOps {
                    owner_vk: owner_sk.verifying_key(),
                },
            },
            local.clone(),
            vec![cli_id(2), cli_id(1)],
        );
        let Step::Get(a) = driver.next_action() else {
            panic!()
        };
        driver.on_unknown(a); // absent generation
        let Step::Get(b) = driver.next_action() else {
            panic!()
        };
        driver.on_response(b, &[0xffu8; 8]); // undecodable → miss
        assert_eq!(driver.next_action(), Step::Done);
        let state = resolve_migration_state_outcome(driver.take_outcome(), &local);
        assert_eq!(
            state, local,
            "on exhaustion the active path migrates the local cache forward, never errors"
        );
    }

    /// Source-grep pin: `get_migration_state` must drive the generation search
    /// through the decision driver (newest-first) with the active-path MERGE ops
    /// (`RiverCliMigrationProbeOps`), size its hop cap to the candidate set,
    /// build candidates via `migration_candidate_ids`, and route the outcome
    /// through the pure `resolve_migration_state_outcome`. A refactor that
    /// re-introduced the hand-rolled fast-path/deep-path loop would fail this.
    #[test]
    fn active_migration_routes_through_decision_driver() {
        let full = include_str!("api.rs");
        let fn_start = full
            .find("async fn get_migration_state")
            .expect("get_migration_state must exist");
        // Bound the slice at the next fn so we only inspect this function body.
        let rest = &full[fn_start..];
        let body_end = rest
            .find("async fn probe_migration_bytes")
            .expect("probe_migration_bytes must follow get_migration_state");
        let body = &rest[..body_end];

        // As above: the configuration lives in `new_probe_driver`; this pin
        // guards that the active path goes through it.
        assert!(
            body.contains("new_probe_driver("),
            "the active-migration search must build its driver through `new_probe_driver`"
        );
        assert!(
            body.contains("RiverCliMigrationProbeOps"),
            "the active path must use the merge-with-local ops, NOT the read path's pass-through"
        );
        assert!(
            body.contains("migration_candidate_ids"),
            "candidates must be built by the shared stored-key-first + dedupe helper"
        );
        assert!(
            body.contains("resolve_migration_state_outcome"),
            "the outcome->state mapping must go through the pure, unit-tested resolver"
        );
    }
}

#[cfg(test)]
mod create_room_tests {
    use super::*;

    /// Creating a PRIVATE room seals its name + owner nickname under a v0 room
    /// secret, records the version, and writes an owner-addressed secret blob so
    /// the OWNER can decrypt their own room from contract state alone (the
    /// load-bearing property). The sealed metadata must decrypt back to
    /// plaintext — and must NOT be stored as plaintext.
    #[test]
    fn build_new_room_state_private_is_encrypted_and_owner_decryptable() {
        let owner = SigningKey::from_bytes(&[13u8; 32]);
        let (state, secret) = build_new_room_state(&owner, "Secret Room", "Alice", true);
        let secret = secret.expect("private room yields a secret");

        assert_eq!(
            state.configuration.configuration.privacy_mode,
            PrivacyMode::Private
        );
        assert_eq!(state.secrets.current_version, 0);
        assert_eq!(state.secrets.versions.len(), 1);
        assert_eq!(state.secrets.encrypted_secrets_v2.len(), 1);
        assert!(state.secrets.encrypted_secrets.is_empty());

        let name_field = &state.configuration.configuration.display.name;
        let nick_field = &state.member_info.member_info[0]
            .member_info
            .preferred_nickname;
        assert!(name_field.is_private(), "private room name must be sealed");
        assert!(nick_field.is_private(), "owner nickname must be sealed");

        // The owner recovers v0 from its own contract blob — no local secret.
        let recovered = crate::private_room::collect_secrets_for_room(
            &state,
            &owner.verifying_key(),
            &owner,
            &HashMap::new(),
        );
        assert_eq!(
            recovered.get(&0),
            Some(&secret),
            "owner must recover v0 from its own contract blob"
        );

        // Sealed metadata decrypts back to the plaintext.
        let secrets = HashMap::from([(0u32, secret)]);
        assert_eq!(
            river_core::ecies::unseal_bytes_with_secrets(name_field, &secrets).unwrap(),
            b"Secret Room"
        );
        assert_eq!(
            river_core::ecies::unseal_bytes_with_secrets(nick_field, &secrets).unwrap(),
            b"Alice"
        );
    }

    fn room_with_bob() -> (SigningKey, SigningKey, ChatRoomStateV1) {
        use river_core::room_state::member::{AuthorizedMember, Member, MemberId};
        let owner = SigningKey::from_bytes(&[41u8; 32]);
        let bob = SigningKey::from_bytes(&[42u8; 32]);
        let (mut state, _) = build_new_room_state(&owner, "Room", "Owner", false);
        let owner_id = MemberId::from(&owner.verifying_key());
        state.members.members.push(AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: bob.verifying_key(),
            },
            &owner,
        ));
        (owner, bob, state)
    }

    fn with_purge(
        state: &ChatRoomStateV1,
        owner: &SigningKey,
        env: river_core::room_state::direct_messages::AuthorizedRecipientPurges,
    ) -> ChatRoomStateV1 {
        let mut s = state.clone();
        s.apply_delta(
            state,
            &ChatRoomParametersV1 {
                owner: owner.verifying_key(),
            },
            &Some(ChatRoomStateV1Delta {
                direct_messages: Some(
                    river_core::room_state::direct_messages::DirectMessagesDelta {
                        new_messages: vec![],
                        advanced_purges: vec![env],
                    },
                ),
                ..Default::default()
            }),
        )
        .unwrap();
        s
    }

    /// Two riverctl installs of one member purge different DMs at the same
    /// purge version; one envelope wins. The install whose purge lost
    /// re-signs the union on its next read, and both converge with both
    /// tombstones; neither re-signs again.
    #[test]
    fn a_purge_that_lost_is_re_signed_as_the_union() {
        use river_core::own_purges::OwnPurges;
        use river_core::room_state::direct_messages::{advance_recipient_purges, PurgeToken};
        use river_core::room_state::member::MemberId;
        let (owner, bob, base) = room_with_bob();
        let owner_vk = owner.verifying_key();
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let bob_id = MemberId::from(&bob.verifying_key());
        let (t1, t2) = (PurgeToken([1; 16]), PurgeToken([2; 16]));
        let x = with_purge(
            &base,
            &owner,
            advance_recipient_purges(&bob, &owner_vk, None, [t1]).unwrap(),
        );
        let y = with_purge(
            &base,
            &owner,
            advance_recipient_purges(&bob, &owner_vk, None, [t2]).unwrap(),
        );
        let (mut own_x, mut own_y) = (OwnPurges::default(), OwnPurges::default());
        own_x.record(bob_id, [t1]);
        own_y.record(bob_id, [t2]);
        let mut network = x.clone();
        network.merge(&x, &params, &y).unwrap();
        let heal_x = fold_own_purge_heal(&mut own_x, &bob, &owner_vk, &network);
        let heal_y = fold_own_purge_heal(&mut own_y, &bob, &owner_vk, &network);
        assert!(
            heal_x.is_some() != heal_y.is_some(),
            "exactly the losing install re-signs"
        );
        let (healed, envelope) = heal_x.or(heal_y).unwrap().unwrap();
        assert_eq!(envelope.state.purged, vec![t1, t2]);
        let mut converged = network.clone();
        converged.merge(&network, &params, &healed).unwrap();
        assert_eq!(converged.direct_messages, healed.direct_messages);
        assert!(fold_own_purge_heal(&mut own_x, &bob, &owner_vk, &converged).is_none());
        assert!(fold_own_purge_heal(&mut own_y, &bob, &owner_vk, &converged).is_none());
        // No loop: against the same winning version, never twice.
        let mut own = OwnPurges::default();
        own.record(bob_id, [PurgeToken([9; 16])]);
        assert!(fold_own_purge_heal(&mut own, &bob, &owner_vk, &network).is_some());
        assert!(fold_own_purge_heal(&mut own, &bob, &owner_vk, &network).is_none());
    }

    /// A copy of the room `owner` owns, on configuration `version` with ban
    /// cap `cap`, holding `n_msgs` owner messages and `n_bans` owner-issued
    /// bans, normalized by a merge with itself.
    fn generation_copy(
        owner: &SigningKey,
        version: u32,
        cap: usize,
        n_msgs: u64,
        n_bans: u64,
    ) -> ChatRoomStateV1 {
        use river_core::room_state::ban::{AuthorizedUserBan, BansV1, UserBan};
        use river_core::room_state::member::MemberId;
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        let owner_id = MemberId::from(&owner.verifying_key());
        let params = ChatRoomParametersV1 {
            owner: owner.verifying_key(),
        };
        let (mut s, _) = build_new_room_state(owner, "Room", "Owner", false);
        let mut c = s.configuration.configuration.clone();
        c.configuration_version = version;
        c.max_user_bans = cap;
        s.configuration = AuthorizedConfigurationV1::new(c, owner);
        s.recent_messages.messages = (0..n_msgs)
            .map(|i| {
                AuthorizedMessageV1::new(
                    MessageV1 {
                        room_owner: owner_id,
                        author: owner_id,
                        time: (std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + i))
                            .into(),
                        content: RoomMessageBody::public(format!("m{i}")),
                    },
                    owner,
                )
            })
            .collect();
        s.recent_messages.rebuild_actions_state();
        s.bans = BansV1(
            (0..n_bans)
                .map(|i| {
                    AuthorizedUserBan::new(
                        UserBan {
                            owner_member_id: owner_id,
                            banned_at: (std::time::UNIX_EPOCH + std::time::Duration::from_secs(i))
                                .into(),
                            banned_user: MemberId::from(
                                &SigningKey::from_bytes(&{
                                    let mut b = [6u8; 32];
                                    b[..8].copy_from_slice(&i.to_le_bytes());
                                    b
                                })
                                .verifying_key(),
                            ),
                        },
                        owner_id,
                        owner,
                    )
                })
                .collect(),
        );
        let mut m = s.clone();
        m.merge_from(&params, &s).unwrap();
        m
    }

    /// A copy on the owner's newer configuration (ban cap 10) merging a copy
    /// on an older one holding 150 bans and a message it lacks: the room's
    /// merge refuses the older copy once, and the local merge converges
    /// instead of keeping one side.
    #[test]
    fn a_local_merge_converges_past_a_lower_ranked_refusal() {
        let owner = SigningKey::from_bytes(&[43u8; 32]);
        let params = ChatRoomParametersV1 {
            owner: owner.verifying_key(),
        };
        let state = |version: u32, cap: usize, n_msgs: u64, n_bans: u64| {
            generation_copy(&owner, version, cap, n_msgs, n_bans)
        };
        let lowered = state(2, 10, 1, 0);
        let stale = state(1, 300, 2, 150);
        let mut probe = lowered.clone();
        let refused = probe.merge_from(&params, &stale).unwrap_err();
        assert!(refused.contains(LOWER_RANKED_REFUSAL), "premise: {refused}");
        let mut merged = lowered.clone();
        merge_converging(&mut merged, &params, &stale).expect("converges");
        assert_eq!(merged.recent_messages.messages.len(), 2);
        assert_eq!(merged.bans.0.len(), 10);
    }

    /// Folding a followed generation the room's merge refuses once (its
    /// configuration does not outrank the base's and it holds 150 bans
    /// where the base's cap is 10) converges as the other local merges do:
    /// the followed generation's message is kept and the base's cap holds.
    #[test]
    fn fold_forward_upgrade_state_converges_past_a_lower_ranked_refusal() {
        let owner = SigningKey::from_bytes(&[44u8; 32]);
        let params = ChatRoomParametersV1 {
            owner: owner.verifying_key(),
        };
        let base = generation_copy(&owner, 2, 10, 1, 0);
        let followed = generation_copy(&owner, 1, 300, 2, 150);
        let refused = base.clone().merge_from(&params, &followed).unwrap_err();
        assert!(refused.contains(LOWER_RANKED_REFUSAL), "premise: {refused}");
        let folded = fold_forward_upgrade_state(&base, &followed, &params);
        assert_eq!(folded.recent_messages.messages.len(), 2);
        assert_eq!(folded.bans.0.len(), 10);
    }

    /// Any other merge error is returned as it is, without the converging
    /// steps: here the incoming copy holds 150 bans under its own cap of 100,
    /// and the converging steps would succeed (the copy takes the target's
    /// side and trims), yet the merge fails with the copy's own-limit error
    /// and the target is unchanged.
    #[test]
    fn a_merge_error_other_than_the_refusal_is_returned_at_once() {
        let owner = SigningKey::from_bytes(&[47u8; 32]);
        let vk = owner.verifying_key();
        let params = ChatRoomParametersV1 { owner: vk };
        let lowered = generation_copy(&owner, 2, 10, 1, 0);
        let mut over = generation_copy(&owner, 1, 300, 2, 150);
        let mut c = over.configuration.configuration.clone();
        c.max_user_bans = 100;
        over.configuration = AuthorizedConfigurationV1::new(c, &owner);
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
        use river_core::room_state::member::{AuthorizedMember, Member, MemberId};
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        let owner = SigningKey::from_bytes(&[45u8; 32]);
        let owner_vk = owner.verifying_key();
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let lowered = generation_copy(&owner, 2, 10, 1, 0);
        let mut stale = generation_copy(&owner, 1, 300, 2, 150);
        let member = SigningKey::from_bytes(&[46u8; 32]);
        stale.members.members.push(AuthorizedMember {
            member: Member {
                owner_member_id: MemberId::from(&owner_vk),
                invited_by: MemberId::from(&owner_vk),
                member_vk: member.verifying_key(),
            },
            signature: ed25519_dalek::Signature::from_bytes(&[0; 64]),
        });
        stale
            .recent_messages
            .messages
            .push(AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: MemberId::from(&owner_vk),
                    author: MemberId::from(&member.verifying_key()),
                    time: (std::time::UNIX_EPOCH + std::time::Duration::from_secs(2_000)).into(),
                    content: RoomMessageBody::public("by the member".to_string()),
                },
                &member,
            ));
        stale.recent_messages.rebuild_actions_state();
        let refused = lowered.clone().merge_from(&params, &stale).unwrap_err();
        assert!(refused.contains(LOWER_RANKED_REFUSAL), "premise: {refused}");
        let mut target = lowered.clone();
        let err = merge_converging(&mut target, &params, &stale).unwrap_err();
        assert!(err.contains(LOWER_RANKED_REFUSAL), "{err}");
        assert_eq!(target, lowered);
    }

    /// A storage holding the room `room_with_bob` builds, as bob, with bob
    /// having recorded a purge of `token` that the network's winning
    /// envelope (signed by bob's other install) omits; and that network state.
    fn purge_heal_fixture(
        token: river_core::room_state::direct_messages::PurgeToken,
    ) -> (
        crate::storage::Storage,
        tempfile::TempDir,
        SigningKey,
        ChatRoomStateV1,
    ) {
        use river_core::room_state::direct_messages::{advance_recipient_purges, PurgeToken};
        use river_core::room_state::member::MemberId;
        let (owner, bob, base) = room_with_bob();
        let owner_vk = owner.verifying_key();
        let other_install =
            advance_recipient_purges(&bob, &owner_vk, None, [PurgeToken([7; 16])]).unwrap();
        let network = with_purge(&base, &owner, other_install);
        let dir = tempfile::TempDir::new().unwrap();
        let storage = crate::storage::Storage::new(Some(dir.path().to_str().unwrap())).unwrap();
        storage
            .add_room(
                &owner_vk,
                &bob,
                base.clone(),
                // bundled-wasm-ok: a test fixture's stored key; no pointer is resolved.
                &compute_contract_key(&owner_vk),
            )
            .unwrap();
        storage
            .update_own_purges(&owner_vk, |own| {
                own.record(MemberId::from(&bob.verifying_key()), [token])
            })
            .unwrap();
        (storage, dir, owner, network)
    }

    /// A re-signed envelope that is published stores the re-signed state and
    /// records the version it was signed against, so the next read does not
    /// sign again; the record kept is the union with what is stored.
    #[tokio::test]
    async fn a_published_purge_re_sign_is_recorded() {
        use river_core::room_state::direct_messages::PurgeToken;
        let token = PurgeToken([1; 16]);
        let (storage, _dir, owner, network) = purge_heal_fixture(token);
        let owner_vk = owner.verifying_key();
        let sent = std::cell::Cell::new(0);
        let healed = heal_own_purges_in(&storage, &owner_vk, network.clone(), |d| {
            sent.set(sent.get() + 1);
            assert_eq!(
                d.direct_messages.unwrap().advanced_purges[0]
                    .state
                    .purged
                    .len(),
                2
            );
            async { Ok(()) }
        })
        .await;
        assert_eq!(sent.get(), 1);
        let held = |s: &ChatRoomStateV1| s.direct_messages.purges[0].state.purged.clone();
        assert_eq!(held(&healed), vec![token, PurgeToken([7; 16])]);
        let (_, stored, _) = storage.get_room(&owner_vk).unwrap().unwrap();
        assert_eq!(held(&stored), held(&healed));
        heal_own_purges_in(&storage, &owner_vk, network, |_| {
            sent.set(sent.get() + 1);
            async { Ok(()) }
        })
        .await;
        assert_eq!(sent.get(), 1, "not signed again against the same version");
    }

    /// A re-sign whose publish fails is not recorded: the next read signs and
    /// publishes again.
    #[tokio::test]
    async fn a_purge_re_sign_that_was_not_published_is_retried() {
        use river_core::room_state::direct_messages::PurgeToken;
        let (storage, _dir, owner, network) = purge_heal_fixture(PurgeToken([1; 16]));
        let owner_vk = owner.verifying_key();
        let sent = std::cell::Cell::new(0);
        let out = heal_own_purges_in(&storage, &owner_vk, network.clone(), |_| {
            sent.set(sent.get() + 1);
            async { Err(anyhow!("node unreachable")) }
        })
        .await;
        assert_eq!(out, network, "nothing published, the state is unchanged");
        let (_, stored, _) = storage.get_room(&owner_vk).unwrap().unwrap();
        assert!(
            stored.direct_messages.purges.is_empty(),
            "nothing unpublished is stored"
        );
        heal_own_purges_in(&storage, &owner_vk, network, |_| {
            sent.set(sent.get() + 1);
            async { Ok(()) }
        })
        .await;
        assert_eq!(sent.get(), 2);
    }

    /// A read of a room the recorded recipient has left drops its record
    /// and publishes nothing.
    #[tokio::test]
    async fn a_purge_record_of_a_recipient_who_left_is_dropped() {
        use river_core::room_state::direct_messages::PurgeToken;
        let (storage, _dir, owner, mut network) = purge_heal_fixture(PurgeToken([1; 16]));
        let owner_vk = owner.verifying_key();
        network.members.members.clear();
        network.direct_messages.purges.clear();
        heal_own_purges_in(&storage, &owner_vk, network, |_| async {
            panic!("must not publish")
        })
        .await;
        let key_str = bs58::encode(owner_vk.as_bytes()).into_string();
        assert!(storage.load_rooms().unwrap().rooms[&key_str]
            .own_purges
            .purged
            .is_empty());
    }

    /// Under a signing-key override that is not the room's stored identity,
    /// nothing is re-signed: the recorded purges are not that identity's.
    #[tokio::test]
    async fn a_purge_re_sign_is_skipped_under_another_identity() {
        use river_core::room_state::direct_messages::PurgeToken;
        let (_, dir, owner, network) = purge_heal_fixture(PurgeToken([1; 16]));
        let other = crate::storage::Storage::new_with_override(
            Some(dir.path().to_str().unwrap()),
            Some(SigningKey::from_bytes(&[99u8; 32])),
        )
        .unwrap();
        let out = heal_own_purges_in(&other, &owner.verifying_key(), network.clone(), |_| async {
            panic!("must not publish")
        })
        .await;
        assert_eq!(out, network);
    }

    /// The nickname and room checks run before anything is signed, in each
    /// command that signs: `invite accept` before the invitee's member info
    /// is sealed, `member set-nickname` before the nickname is sealed, `room
    /// create` before its first state is built, and `room config` through
    /// `prepare_config_edit` before signing.
    #[test]
    fn the_refusals_run_before_signing_in_each_command() {
        // The first occurrence of each signature is the definition; the
        // test modules come after the `impl ApiClient` block.
        let code = include_str!("api.rs");
        let body = |sig: &str| {
            let start = code.find(sig).unwrap_or_else(|| panic!("{sig}"));
            let rest = &code[start..];
            rest[..rest.find("\n    }\n").expect("method end")]
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
        };
        let before = |b: &str, check: &str, then: &str| {
            let c = b.find(check).unwrap_or_else(|| panic!("{check} missing"));
            let t = b.find(then).unwrap_or_else(|| panic!("{then} missing"));
            assert!(c < t, "{check} must come before {then}");
        };
        let accept = body("pub async fn accept_invitation_struct(");
        before(
            &accept,
            "nickname_edit_refusal(&room_state,nickname)",
            "seal_invitee_nickname(",
        );
        let set = body("pub async fn set_nickname(");
        before(
            &set,
            "nickname_edit_refusal(&room_state,&new_nickname)?;",
            "AuthorizedMemberInfo",
        );
        let create = body("pub async fn create_room(");
        before(
            &create,
            "configuration::new_room_refusal(",
            "build_new_room_state(",
        );
        let config = body("pub async fn update_config(");
        before(
            &config,
            "prepare_config_edit(",
            "AuthorizedConfigurationV1::new(",
        );
    }

    /// `rooms.json` stores the purge record as JSON and reads it back; an
    /// older file without it reads as empty.
    #[test]
    fn the_purge_record_round_trips_through_rooms_json() {
        use river_core::own_purges::OwnPurges;
        use river_core::room_state::direct_messages::PurgeToken;
        use river_core::room_state::member::MemberId;
        let (_, bob, state) = room_with_bob();
        let mut own = OwnPurges::default();
        own.record(MemberId::from(&bob.verifying_key()), [PurgeToken([5; 16])]);
        let info = crate::storage::StoredRoomInfo {
            signing_key_bytes: bob.to_bytes(),
            state,
            contract_key: "k".into(),
            self_authorized_member: None,
            invite_chain: vec![],
            previous_contract_key: None,
            invitation_secrets: HashMap::new(),
            self_nickname: None,
            own_purges: own.clone(),
            previous_key_misses: Default::default(),
        };
        let mut value = serde_json::to_value(&info).unwrap();
        let back: crate::storage::StoredRoomInfo = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(back.own_purges, own);
        value.as_object_mut().unwrap().remove("own_purges");
        let old: crate::storage::StoredRoomInfo = serde_json::from_value(value).unwrap();
        assert_eq!(old.own_purges, OwnPurges::default());
    }

    /// Every read re-signs a lost purge (`get_room` calls the heal), and
    /// `dm purge` records what it purged.
    #[test]
    fn the_purge_heal_is_wired_in() {
        let api: String = include_str!("api.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(api.contains(&format!(
            "{}{}",
            "letroom_state=self.heal_own_purges(", "room_owner_key,room_state).await;"
        )));
        let dm: String = include_str!("commands/dm.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(dm.contains(&format!(
            "{}{}",
            "record_sent_purge(||{api.storage().record_own_purges(&room_owner_key,",
            "&signing_key,[resolved_token])})"
        )));
    }

    /// `member set-nickname` and `invite accept` refuse a nickname over the
    /// room's limit before signing; one at the limit is allowed.
    #[test]
    fn a_nickname_over_the_room_limit_is_refused_before_signing() {
        let owner = SigningKey::from_bytes(&[3u8; 32]);
        let (state, _) = build_new_room_state(&owner, "Room", "Owner", false);
        let limit = state.configuration.configuration.max_nickname_size;
        assert!(nickname_edit_refusal(&state, &"n".repeat(limit)).is_ok());
        let err = nickname_edit_refusal(&state, &"n".repeat(limit + 1)).unwrap_err();
        assert!(err.to_string().contains(&limit.to_string()), "{err}");
    }

    /// `room config` signs only a configuration the room takes: a zero limit
    /// or a nickname limit over the ceiling is refused, an unrelated edit is
    /// not refused over a held value it cannot fix, and the owner id is the
    /// room owner's.
    #[test]
    fn a_config_edit_is_checked_before_signing() {
        let owner = SigningKey::from_bytes(&[3u8; 32]);
        let owner_vk = owner.verifying_key();
        let (state, _) = build_new_room_state(&owner, "Room", "Owner", false);
        let held = state.configuration.configuration.clone();
        let edit = prepare_config_edit(&held, &owner_vk, |c| c.max_members = 7).unwrap();
        assert_eq!(edit.max_members, 7);
        assert_eq!(edit.configuration_version, held.configuration_version + 1);
        assert!(prepare_config_edit(&held, &owner_vk, |c| c.max_user_bans = 0).is_err());
        assert!(prepare_config_edit(&held, &owner_vk, |c| {
            c.max_nickname_size = river_core::room_state::member_info::NICKNAME_CEILING + 1
        })
        .is_err());
        let mut odd = held.clone();
        odd.max_nickname_size = river_core::room_state::member_info::NICKNAME_CEILING + 9;
        let edit = prepare_config_edit(&odd, &owner_vk, |c| c.max_members = 7).unwrap();
        assert_eq!(
            edit.max_nickname_size,
            river_core::room_state::member_info::NICKNAME_CEILING
        );
    }

    /// Creating a PUBLIC room is unchanged: no secret, public metadata.
    #[test]
    fn build_new_room_state_public_has_no_secret_and_public_metadata() {
        let owner = SigningKey::from_bytes(&[14u8; 32]);
        let (state, secret) = build_new_room_state(&owner, "Open Room", "Bob", false);

        assert!(secret.is_none());
        assert_eq!(
            state.configuration.configuration.privacy_mode,
            PrivacyMode::Public
        );
        assert!(state.secrets.encrypted_secrets.is_empty());
        assert_eq!(
            state
                .configuration
                .configuration
                .display
                .name
                .as_public_bytes(),
            Some(b"Open Room".as_ref())
        );
        assert!(state.member_info.member_info[0]
            .member_info
            .preferred_nickname
            .is_public());
    }
}

#[cfg(test)]
mod display_text_tests {
    use super::*;
    use river_core::room_state::message::{
        AuthorizedMessageV1, MessageId, MessageV1, RoomMessageBody,
    };
    use std::time::SystemTime;

    /// Build a `ChatRoomStateV1` whose `recent_messages` holds a single
    /// authored message with `body`.
    fn state_with_message(body: RoomMessageBody) -> (ChatRoomStateV1, AuthorizedMessageV1) {
        let author_sk = SigningKey::from_bytes(&[11u8; 32]);
        let owner_vk = SigningKey::from_bytes(&[12u8; 32]).verifying_key();
        let message = MessageV1 {
            room_owner: MemberId::from(owner_vk),
            author: MemberId::from(&author_sk.verifying_key()),
            content: body,
            time: SystemTime::UNIX_EPOCH.into(),
        };
        let authored = AuthorizedMessageV1::new(message, &author_sk);
        let mut state = ChatRoomStateV1::default();
        state.recent_messages.messages.push(authored.clone());
        (state, authored)
    }

    /// Regression: a join event is a *public* `content_type = 4` message, not
    /// encrypted. riverctl previously rendered it as "<encrypted>" because the
    /// display path fell back to that literal whenever `effective_text` (which
    /// only yields text/reply bodies) returned `None`. It must now read
    /// "joined the room".
    #[test]
    fn join_event_renders_as_joined_not_encrypted() {
        let (state, msg) = state_with_message(RoomMessageBody::join_event());
        assert_eq!(message_display_text(&state, &msg), "joined the room");
    }

    /// A genuinely private (encrypted) body still renders as "<encrypted>" —
    /// the fix must not leak ciphertext details or mislabel real encryption.
    #[test]
    fn private_body_still_renders_as_encrypted() {
        let body = RoomMessageBody::private(1, 1, vec![0xDE, 0xAD, 0xBE, 0xEF], [0u8; 12], 0);
        let (state, msg) = state_with_message(body);
        assert_eq!(message_display_text(&state, &msg), "<encrypted>");
    }

    /// A public text message is unaffected — it renders its plaintext.
    #[test]
    fn public_text_renders_plaintext() {
        let (state, msg) = state_with_message(RoomMessageBody::public("hello world".to_string()));
        assert_eq!(message_display_text(&state, &msg), "hello world");
    }

    /// An unrecognized *public* content type (a future content_type this CLI
    /// doesn't understand) is not encrypted, so it renders the "please upgrade"
    /// placeholder rather than "<encrypted>". Pins that the fallback narrowing
    /// applies to all public content, not just join events.
    #[test]
    fn unknown_public_content_renders_upgrade_placeholder() {
        let (state, msg) = state_with_message(RoomMessageBody::public_raw(99, 1, vec![0x01, 0x02]));
        assert_eq!(
            message_display_text(&state, &msg),
            "[Unsupported message type 99.1 - please upgrade]"
        );
    }

    /// Seal `text` as a private (AES-256-GCM) `TextContentV1` body under
    /// `secret`/`version`, mirroring the wire bytes the UI and
    /// `private_room::build_message_body` produce.
    fn private_text_body(secret: &[u8; 32], version: u32, text: &str) -> RoomMessageBody {
        use river_core::room_state::content::TextContentV1;
        let bytes = TextContentV1::new(text.to_string()).encode();
        let (ciphertext, nonce) = river_core::ecies::encrypt_with_symmetric_key(secret, &bytes);
        RoomMessageBody::private_text(ciphertext, nonce, version)
    }

    /// Core regression for the reported bug (riverctl `message list` on an
    /// encrypted room showed `"content":"<encrypted>"`): a private text body
    /// must decrypt to its plaintext when the room secret is supplied, while
    /// still falling back to "<encrypted>" when it is not.
    #[test]
    fn private_text_decrypts_with_secret() {
        let secret = [7u8; 32];
        let (state, msg) = state_with_message(private_text_body(&secret, 0, "secret hello"));

        // No secrets (non-member / pre-fix behaviour) → still "<encrypted>".
        assert_eq!(message_display_text(&state, &msg), "<encrypted>");

        // Correct secret for the body's version → plaintext.
        let secrets = HashMap::from([(0u32, secret)]);
        assert_eq!(
            message_display_text_with_secrets(&state, &msg, &secrets),
            "secret hello"
        );

        // A secrets map lacking this body's version (e.g. rotated past) →
        // "<encrypted>", never a panic or a wrong-key garble.
        let other_version = HashMap::from([(1u32, secret)]);
        assert_eq!(
            message_display_text_with_secrets(&state, &msg, &other_version),
            "<encrypted>"
        );

        // Wrong key at the right version → decrypt fails → "<encrypted>".
        let wrong_key = HashMap::from([(0u32, [8u8; 32])]);
        assert_eq!(
            message_display_text_with_secrets(&state, &msg, &wrong_key),
            "<encrypted>"
        );
    }

    /// A private reply seals its whole `ReplyContentV1` (target author + quoted
    /// preview + reply text). Without the secret the reply context is opaque
    /// (no `[reply to …]` prefix); with it, both the context and the body
    /// decrypt.
    #[test]
    fn private_reply_context_decrypts_with_secret() {
        use river_core::room_state::content::{
            ReplyContentV1, CONTENT_TYPE_REPLY, REPLY_CONTENT_VERSION,
        };
        let secret = [9u8; 32];
        let reply = ReplyContentV1::new(
            "my reply".to_string(),
            MessageId(freenet_scaffold::util::FastHash(0)),
            "Alice".to_string(),
            "quoted original".to_string(),
        );
        let (ciphertext, nonce) =
            river_core::ecies::encrypt_with_symmetric_key(&secret, &reply.encode());
        let body = RoomMessageBody::private(
            CONTENT_TYPE_REPLY,
            REPLY_CONTENT_VERSION,
            ciphertext,
            nonce,
            0,
        );
        let (mut state, msg) = state_with_message(body);

        // Holding NO secrets at all is the "not loaded yet / no local storage"
        // case, not a real failure — no prefix, same as the UI renders no strip.
        assert_eq!(
            reply_context_display(&state, &msg),
            ReplyContextDisplay::NotAReply
        );
        // Holding a DIFFERENT version — the room rotated past v0 — is a genuine
        // failure to read a message we know IS a reply.
        assert_eq!(
            reply_context_display_with_secrets(&state, &msg, &HashMap::from([(9u32, [1u8; 32])])),
            ReplyContextDisplay::Unavailable
        );

        // The quoted message itself must be present and readable for the quote
        // to render, so put it in the room, encrypted under the same secret,
        // and name its author. (`reply` above targets `FastHash(0)`; build the
        // target so its id matches by re-signing a message and re-pointing the
        // reply at it.)
        let alice_sk = SigningKey::from_bytes(&[42u8; 32]);
        let (t_ct, t_nonce) = river_core::ecies::encrypt_with_symmetric_key(
            &secret,
            &river_core::room_state::content::TextContentV1::new(
                "the real decrypted target".to_string(),
            )
            .encode(),
        );
        let target = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: msg.message.room_owner,
                author: MemberId::from(&alice_sk.verifying_key()),
                content: RoomMessageBody::private(
                    river_core::room_state::content::CONTENT_TYPE_TEXT,
                    river_core::room_state::content::TEXT_CONTENT_VERSION,
                    t_ct,
                    t_nonce,
                    0,
                ),
                time: SystemTime::UNIX_EPOCH.into(),
            },
            &alice_sk,
        );
        let target_id = target.id();
        state.recent_messages.messages.push(target);
        state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: MemberId::from(&alice_sk.verifying_key()),
                    version: 0,
                    preferred_nickname: SealedBytes::public(b"Alice".to_vec()),
                    deputies: Vec::new(),
                    kem_public_key: None,
                },
                &alice_sk,
            ));
        // Re-issue the reply now pointing at the real target.
        // Snapshot fields deliberately DIFFER from the live target, so these
        // assertions fail if the code ever falls back to the snapshot.
        let reply = ReplyContentV1::new(
            "my reply".to_string(),
            target_id,
            "SNAPSHOT AUTHOR MUST NOT RENDER".to_string(),
            "SNAPSHOT PREVIEW MUST NOT RENDER".to_string(),
        );
        let (ciphertext, nonce) =
            river_core::ecies::encrypt_with_symmetric_key(&secret, &reply.encode());
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                content: RoomMessageBody::private(
                    CONTENT_TYPE_REPLY,
                    REPLY_CONTENT_VERSION,
                    ciphertext,
                    nonce,
                    0,
                ),
                ..msg.message.clone()
            },
            &SigningKey::from_bytes(&[11u8; 32]),
        );

        // Author + quoted text decrypt with the secret.
        let secrets = HashMap::from([(0u32, secret)]);
        let ReplyContextDisplay::Quote {
            author, preview, ..
        } = reply_context_display_with_secrets(&state, &msg, &secrets)
        else {
            panic!("private reply context should resolve to a quote");
        };
        assert_eq!(author, "Alice", "canonical nickname, not the snapshot name");
        assert_eq!(
            preview, "the real decrypted target",
            "the target's decrypted text, not the snapshot preview"
        );

        // And the reply body itself decrypts to the reply text.
        assert_eq!(
            message_display_text_with_secrets(&state, &msg, &secrets),
            "my reply"
        );

        // Same state, same reply, rotated past the secret: the target can no
        // longer be read, so the quote must disappear rather than fall back to
        // the snapshot. Asserted against the FINAL state (where the target DOES
        // exist), so it isolates decryptability rather than target presence.
        assert_eq!(
            reply_context_display_with_secrets(&state, &msg, &HashMap::from([(9u32, [1u8; 32])])),
            ReplyContextDisplay::Unavailable,
            "without the right secret neither the target nor the reply can be read"
        );
    }

    /// A member nickname is `SealedBytes`: public in a public room, AES-256-GCM
    /// sealed in a private room. `unseal_nickname_display` must decrypt the
    /// private case with the room secret and fall back to the placeholder (never
    /// raw ciphertext) when the secret is unavailable — this is what stops
    /// `message list` / `member list` / `send_reply` from showing (and, for
    /// replies, persisting) "[Encrypted: N bytes, vN]" as the author.
    #[test]
    fn unseal_nickname_display_decrypts_private_and_falls_back() {
        use river_core::ecies::seal_bytes;
        use river_core::room_state::privacy::SealedBytes;

        let secret = [4u8; 32];
        let sealed = seal_bytes(b"Alice", &secret, 0);

        // With the matching secret → plaintext nickname.
        let secrets = HashMap::from([(0u32, secret)]);
        assert_eq!(unseal_nickname_display(&sealed, &secrets), "Alice");

        // Without the secret → the "[Encrypted: …]" placeholder, never raw
        // ciphertext.
        assert_eq!(
            unseal_nickname_display(&sealed, &HashMap::new()),
            "[Encrypted: 5 bytes, v0]"
        );

        // Wrong key at the right version → placeholder (decrypt fails cleanly).
        let wrong = HashMap::from([(0u32, [9u8; 32])]);
        assert_eq!(
            unseal_nickname_display(&sealed, &wrong),
            "[Encrypted: 5 bytes, v0]"
        );

        // A public nickname is unaffected (public room / empty secrets).
        let public = SealedBytes::public(b"Bob".to_vec());
        assert_eq!(unseal_nickname_display(&public, &HashMap::new()), "Bob");
    }

    /// A private-room EDIT is an encrypted action message. The public-only
    /// `rebuild_actions_state` that `apply_delta` runs drops it, so the body
    /// decrypts to its ORIGINAL text; only after
    /// [`rebuild_private_actions_state`] (which the display paths now run) does
    /// the edited text surface.
    #[test]
    fn private_edit_shows_edited_text_after_rebuild() {
        use river_core::room_state::content::ActionContentV1;
        let author_sk = SigningKey::from_bytes(&[11u8; 32]);
        let owner_vk = SigningKey::from_bytes(&[12u8; 32]).verifying_key();
        let secret = [5u8; 32];

        let author = |content: RoomMessageBody, secs: u64| {
            AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: MemberId::from(owner_vk),
                    author: MemberId::from(&author_sk.verifying_key()),
                    content,
                    time: (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)).into(),
                },
                &author_sk,
            )
        };

        let orig = author(private_text_body(&secret, 0, "before edit"), 0);
        let action = ActionContentV1::edit(orig.id(), "after edit".to_string());
        let (ciphertext, nonce) =
            river_core::ecies::encrypt_with_symmetric_key(&secret, &action.encode());
        let edit = author(RoomMessageBody::private_action(ciphertext, nonce, 0), 1);

        let mut state = ChatRoomStateV1::default();
        state.recent_messages.messages.push(orig.clone());
        state.recent_messages.messages.push(edit);

        let secrets = HashMap::from([(0u32, secret)]);

        // Before the decrypt-aware rebuild: original text (the private edit
        // action was dropped by the public-only rebuild).
        assert!(!state.recent_messages.is_edited(&orig.id()));
        assert_eq!(
            message_display_text_with_secrets(&state, &orig, &secrets),
            "before edit"
        );

        // After it: the edit applies.
        rebuild_private_actions_state(&mut state, &secrets);
        assert!(state.recent_messages.is_edited(&orig.id()));
        assert_eq!(
            message_display_text_with_secrets(&state, &orig, &secrets),
            "after edit"
        );
    }
}

#[cfg(test)]
mod rejoin_nickname_tests {
    use super::*;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::privacy::PrivacyMode;

    fn member_key() -> SigningKey {
        SigningKey::from_bytes(&[11u8; 32])
    }

    /// Build a `ChatRoomStateV1` with the given privacy mode, nickname-size
    /// limit, and current secret version.
    fn state_with(
        privacy: PrivacyMode,
        max_nickname_size: usize,
        current_version: u32,
    ) -> ChatRoomStateV1 {
        let owner_sk = SigningKey::from_bytes(&[3u8; 32]);
        let config = Configuration {
            owner_member_id: owner_sk.verifying_key().into(),
            privacy_mode: privacy,
            max_nickname_size,
            ..Default::default()
        };
        let mut state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, &owner_sk),
            ..Default::default()
        };
        state.secrets.current_version = current_version;
        state
    }

    /// Public room → the real nickname is restored as public plaintext.
    #[test]
    fn public_room_restores_real_nickname() {
        let state = state_with(PrivacyMode::Public, 50, 0);
        let out = rejoin_preferred_nickname(
            &state,
            &SigningKey::from_bytes(&[3u8; 32]).verifying_key(),
            &member_key(),
            &HashMap::new(),
            Some("Alice"),
        );
        assert!(out.is_public());
        assert_eq!(out.to_string_lossy(), "Alice");
    }

    /// No persisted nickname → generic "Member" placeholder.
    #[test]
    fn no_stored_nickname_falls_back_to_member() {
        let state = state_with(PrivacyMode::Public, 50, 0);
        let out = rejoin_preferred_nickname(
            &state,
            &SigningKey::from_bytes(&[3u8; 32]).verifying_key(),
            &member_key(),
            &HashMap::new(),
            None,
        );
        assert!(out.is_public());
        assert_eq!(out.to_string_lossy(), "Member");
    }

    /// A nickname longer than the room's current `max_nickname_size` is not
    /// published (riverctl does not sign a nickname over the room's limit):
    /// the rejoin falls back to "Member". Regression guard for PR #321.
    #[test]
    fn over_long_nickname_falls_back_to_member() {
        // max 8: "Member" (6) fits, but the stored nickname (20) does not.
        let state = state_with(PrivacyMode::Public, 8, 0);
        let out = rejoin_preferred_nickname(
            &state,
            &SigningKey::from_bytes(&[3u8; 32]).verifying_key(),
            &member_key(),
            &HashMap::new(),
            Some("this_is_way_too_long"),
        );
        assert_eq!(out.to_string_lossy(), "Member");
    }

    /// Private room with a secret available → the nickname is SEALED
    /// (ciphertext), never published as plaintext.
    #[test]
    fn private_room_with_secret_seals_nickname() {
        let state = state_with(PrivacyMode::Private, 50, 1);
        let mut secrets = HashMap::new();
        secrets.insert(1u32, [7u8; 32]);
        let out = rejoin_preferred_nickname(
            &state,
            &SigningKey::from_bytes(&[3u8; 32]).verifying_key(),
            &member_key(),
            &secrets,
            Some("Alice"),
        );
        assert!(out.is_private(), "private-room nickname must be sealed");
        // Declared plaintext length is preserved even though the bytes are sealed.
        assert_eq!(out.declared_len(), "Alice".len());
    }

    /// Private room with NO secret available → must fall back to the generic
    /// public "Member" placeholder, NEVER leak the real nickname as plaintext.
    #[test]
    fn private_room_without_secret_does_not_leak_real_nickname() {
        let state = state_with(PrivacyMode::Private, 50, 1);
        let out = rejoin_preferred_nickname(
            &state,
            &SigningKey::from_bytes(&[3u8; 32]).verifying_key(),
            &member_key(),
            &HashMap::new(),
            Some("Alice"),
        );
        assert!(out.is_public());
        assert_eq!(out.to_string_lossy(), "Member");
        assert_ne!(
            out.to_string_lossy(),
            "Alice",
            "real nickname must never be published as plaintext in a private room"
        );
    }
}

/// A pruned member's record can outlive their membership: the room keeps it
/// while a stored ban names them. What a rejoin publishes then must keep their
/// deputies and nickname.
#[cfg(test)]
mod rejoin_member_info_tests {
    use super::*;
    use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::Member;
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    use river_core::room_state::privacy::PrivacyMode;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn id(sk: &SigningKey) -> MemberId {
        MemberId::from(&sk.verifying_key())
    }

    fn owner() -> SigningKey {
        key(1)
    }

    fn empty_room(privacy_mode: PrivacyMode) -> ChatRoomStateV1 {
        ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: id(&owner()),
                    privacy_mode,
                    max_nickname_size: 20,
                    ..Default::default()
                },
                &owner(),
            ),
            ..Default::default()
        }
    }

    fn member(sk: &SigningKey, inviter: &SigningKey) -> AuthorizedMember {
        AuthorizedMember::new(
            Member {
                owner_member_id: id(&owner()),
                invited_by: id(inviter),
                member_vk: sk.verifying_key(),
            },
            inviter,
        )
    }

    fn message(sk: &SigningKey, text: &str) -> AuthorizedMessageV1 {
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: id(&owner()),
                author: id(sk),
                content: RoomMessageBody::public(text.to_string()),
                time: std::time::SystemTime::now().into(),
            },
            sk,
        )
    }

    /// `sk`'s record at version 3 with one deputy and its current KEM key.
    fn record(sk: &SigningKey, nickname: SealedBytes, deputy: &SigningKey) -> AuthorizedMemberInfo {
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: id(sk),
                version: 3,
                preferred_nickname: nickname,
                deputies: vec![id(deputy)],
                kem_public_key: river_core::pq_kem::published_kem_public_key(sk),
            },
            sk,
        )
    }

    fn public(name: &str) -> SealedBytes {
        SealedBytes::public(name.as_bytes().to_vec())
    }

    fn room_with(privacy_mode: PrivacyMode, info: AuthorizedMemberInfo) -> ChatRoomStateV1 {
        let mut state = empty_room(privacy_mode);
        state.member_info.member_info.push(info);
        state
    }

    fn rejoin_info(
        state: &ChatRoomStateV1,
        sk: &SigningKey,
        secrets: &HashMap<u32, [u8; 32]>,
        nickname: Option<&str>,
    ) -> AuthorizedMemberInfo {
        rejoin_member_info(state, &owner().verifying_key(), sk, secrets, nickname)
    }

    /// `member set-nickname` shows the new name at once, whoever runs it: the
    /// update carries a join event exactly when the room would otherwise
    /// prune the member in the same apply and drop the name.
    #[test]
    fn a_nickname_change_stays_in_the_room() {
        for privacy_mode in [PrivacyMode::Public, PrivacyMode::Private] {
            check_a_nickname_change_stays(privacy_mode);
        }
    }

    fn check_a_nickname_change_stays(privacy_mode: PrivacyMode) {
        let sk = key(2);
        let owner_vk = owner().verifying_key();
        let membership = member(&sk, &owner());
        let new_record = record(&sk, public("Alice"), &key(3));
        let update = |state: &ChatRoomStateV1, rejoin: Option<MembersDelta>| {
            own_record_update(state, &owner_vk, &sk, new_record.clone(), rejoin)
        };
        let quiet = empty_room(privacy_mode);
        let mut idle = quiet.clone();
        idle.members.members.push(membership.clone());
        let mut active = idle.clone();
        // An event, which a private room admits unsealed.
        let mut joined = message(&sk, "").message;
        joined.content = RoomMessageBody::join_event();
        active
            .recent_messages
            .messages
            .push(AuthorizedMessageV1::new(joined, &sk));
        let rejoin = MembersDelta::new(vec![membership]);

        for (who, state, rejoin, joins) in [
            ("pruned", &quiet, Some(rejoin), true),
            ("about to be pruned", &idle, None, true),
            ("active", &active, None, false),
        ] {
            let (delta, after) = update(state, rejoin).unwrap();
            let sent = delta.recent_messages.clone().unwrap_or_default();
            assert_eq!(sent.len(), usize::from(joins), "{who}");
            assert!(sent
                .iter()
                .all(|m| m.message.content == RoomMessageBody::join_event()));
            // What the contract makes of the update is what we store.
            let params = ChatRoomParametersV1 { owner: owner_vk };
            let mut contract = state.clone();
            contract.apply_delta(state, &params, &Some(delta)).unwrap();
            assert_eq!(contract, after, "{who}");
            assert!(room_has_member_key(&after, &owner_vk, &sk.verifying_key()));
            assert_eq!(after.member_info.canonical(id(&sk)), Some(&new_record));
        }

        // Someone who cannot rejoin is told, not sent.
        assert!(update(&quiet, None).is_err());
    }

    /// The reported bug, through the contract's own apply: a member whose
    /// deputy banned someone they invited goes quiet, is pruned, and sends
    /// again. Their nickname, their deputy and the deputy's ban all survive,
    /// whichever of the two records a peer sees first. Several keys, because
    /// the old outcome hung on which signature digest was greater.
    #[test]
    fn rejoining_keeps_the_nickname_the_deputies_and_their_bans() {
        let params = ChatRoomParametersV1 {
            owner: owner().verifying_key(),
        };
        let (deputy, target) = (key(2), key(3));
        for seed in 10..18 {
            let me = key(seed);
            let mut pruned = empty_room(PrivacyMode::Public);
            pruned.members.members = vec![
                member(&me, &owner()),
                member(&deputy, &owner()),
                member(&target, &me),
            ];
            pruned.member_info.member_info = vec![record(&me, public("Alice"), &deputy)];
            pruned.bans.0 = vec![AuthorizedUserBan::new(
                UserBan {
                    owner_member_id: id(&owner()),
                    banned_at: std::time::SystemTime::now().into(),
                    banned_user: id(&target),
                },
                id(&deputy),
                &deputy,
            )];
            pruned.recent_messages.messages = vec![message(&deputy, "banned them")];
            pruned.post_apply_cleanup(&params).unwrap();

            // Preconditions: pruned, yet the record and the ban are kept.
            assert!(!room_has_member_key(
                &pruned,
                &params.owner,
                &me.verifying_key()
            ));
            assert!(pruned.member_info.canonical(id(&me)).is_some());
            assert_eq!(pruned.bans.0.len(), 1);

            let info = rejoin_info(&pruned, &me, &HashMap::new(), Some("Alice"));
            let delta = ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(vec![member(&me, &owner())])),
                member_info: Some(vec![info.clone()]),
                recent_messages: Some(vec![message(&me, "back")]),
                ..Default::default()
            };
            let mut rejoined = pruned.clone();
            rejoined
                .apply_delta(&pruned, &params, &Some(delta))
                .unwrap();

            // A peer that meets the rejoin record first and the old one after.
            let mut reversed = rejoined.clone();
            reversed
                .member_info
                .member_info
                .retain(|i| i.member_info.member_id != id(&me));
            reversed.member_info.member_info.push(info);
            reversed.merge(&reversed.clone(), &params, &pruned).unwrap();

            for (order, state) in [("rejoin last", &rejoined), ("rejoin first", &reversed)] {
                assert!(
                    room_has_member_key(state, &params.owner, &me.verifying_key()),
                    "rejoined ({order}, key {seed})"
                );
                let held = &state.member_info.canonical(id(&me)).unwrap().member_info;
                assert_eq!(
                    (held.preferred_nickname.to_string_lossy(), &held.deputies),
                    ("Alice".to_string(), &vec![id(&deputy)]),
                    "nickname and deputies ({order}, key {seed})"
                );
                assert_eq!(state.bans.0.len(), 1, "deputy's ban ({order}, key {seed})");
                assert!(
                    state
                        .members
                        .banned_member_ids(
                            &state.ban_evidence,
                            &state.bans,
                            &state.member_info,
                            &params
                        )
                        .contains(&id(&target)),
                    "the ban still takes effect ({order}, key {seed})"
                );
            }
        }
    }

    /// The room's record is the member's last signed word. A stored nickname
    /// that differs is older (they renamed themselves in the web UI, say), so
    /// the record goes back as it is, with no new version.
    #[test]
    fn a_usable_kept_record_is_republished_unchanged() {
        let (me, deputy) = (key(10), key(2));
        let kept = record(&me, public("Renamed"), &deputy);
        let state = room_with(PrivacyMode::Public, kept.clone());
        for stored in [Some("Alice"), None] {
            assert_eq!(rejoin_info(&state, &me, &HashMap::new(), stored), kept);
        }

        let secret = [7u8; 32];
        let sealed = river_core::ecies::seal_bytes(b"Renamed", &secret, 0);
        let kept = record(&me, sealed, &deputy);
        let state = room_with(PrivacyMode::Private, kept.clone());
        for secrets in [HashMap::from([(0, secret)]), HashMap::new()] {
            assert_eq!(rejoin_info(&state, &me, &secrets, Some("Alice")), kept);
        }
    }

    /// A kept nickname that must not be signed again gives way to the stored
    /// one, in a record that outranks the kept one and keeps its deputies.
    #[test]
    fn an_unusable_kept_nickname_is_replaced_one_version_up() {
        let (me, deputy) = (key(10), key(2));
        let secrets = HashMap::from([(0, [7u8; 32])]);
        for (case, mode, kept) in [
            ("placeholder", PrivacyMode::Public, "Member"),
            (
                "over the limit",
                PrivacyMode::Public,
                "a name over twenty bytes",
            ),
            ("plaintext, private room", PrivacyMode::Private, "Alice"),
        ] {
            let private = mode == PrivacyMode::Private;
            let state = room_with(mode, record(&me, public(kept), &deputy));
            let info = rejoin_info(&state, &me, &secrets, Some("Alice")).member_info;
            assert_eq!(info.version, 4, "{case}");
            assert_eq!(info.deputies, vec![id(&deputy)], "{case}");
            assert_eq!(info.preferred_nickname.is_private(), private, "{case}");
            assert_eq!(info.preferred_nickname.declared_len(), 5, "{case}");
        }
    }

    /// A record from before the post-quantum key gets the key, one version up.
    #[test]
    fn a_kept_record_without_our_kem_key_gets_it() {
        let (me, deputy) = (key(10), key(2));
        let mut old = record(&me, public("Renamed"), &deputy).member_info;
        old.kem_public_key = None;
        let state = room_with(
            PrivacyMode::Public,
            AuthorizedMemberInfo::new_with_member_key(old.clone(), &me),
        );
        let info = rejoin_info(&state, &me, &HashMap::new(), Some("Alice")).member_info;
        assert_eq!(
            info,
            MemberInfo {
                version: 4,
                kem_public_key: river_core::pq_kem::published_kem_public_key(&me),
                ..old
            }
        );
    }

    /// A fetched state may hold two records for us. Re-signing starts from the
    /// one that wins, so a deputy the member revoked does not come back.
    #[test]
    fn resigning_does_not_bring_back_a_revoked_deputy() {
        let (me, deputy) = (key(10), key(2));
        let grant = record(&me, public("Member"), &deputy);
        let mut revoke = grant.member_info.clone();
        revoke.version = 4;
        revoke.deputies.clear();
        let revoke = AuthorizedMemberInfo::new_with_member_key(revoke, &me);
        for records in [
            vec![grant.clone(), revoke.clone()],
            vec![revoke.clone(), grant.clone()],
        ] {
            let mut state = empty_room(PrivacyMode::Public);
            state.member_info.member_info = records;
            let info = rejoin_info(&state, &me, &HashMap::new(), Some("Alice")).member_info;
            assert_eq!((info.version, info.deputies), (5, vec![]));
        }
    }

    /// The usual prune leaves no record: start again with the stored nickname.
    #[test]
    fn without_a_kept_record_the_first_version_is_signed() {
        let me = key(10);
        let state = empty_room(PrivacyMode::Public);
        let info = rejoin_info(&state, &me, &HashMap::new(), Some("Alice")).member_info;
        assert_eq!(info.version, 0);
        assert!(info.deputies.is_empty());
        assert_eq!(info.preferred_nickname.to_string_lossy(), "Alice");
    }
}

/// Regression tests for the re-accept guard (issue freenet/river#308).
///
/// `accept_invitation` must refuse to re-accept an invitation for a room the
/// CLI already has stored credentials for — re-accepting used to rebuild the
/// `StoredRoomInfo` and `insert` it, wholesale-clobbering the existing
/// `signing_key_bytes` / `self_authorized_member` / `invite_chain` /
/// `previous_contract_key` / `self_nickname`. The substantive
/// "clobber is actually prevented" assertion lives in `storage.rs`
/// (`reaccept_guard_prevents_clobber`, which can run without a live node);
/// here we pin the guard's wiring and its user-facing error.
#[cfg(test)]
mod reaccept_guard_tests {
    use super::*;

    /// The refusal error names the room and points at `riverctl room leave`,
    /// mirroring `import_identity`'s message so the recovery path is the same
    /// across both entry points.
    #[test]
    fn refusal_error_names_room_and_points_to_leave() {
        let owner_vk = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
        let owner_key_str = bs58::encode(owner_vk.as_bytes()).into_string();
        let msg = reaccept_refusal_error(&owner_vk).to_string();
        assert!(
            msg.contains(&owner_key_str),
            "refusal must name the room owner key so the user knows which room: {msg}"
        );
        assert!(
            msg.contains(&format!("riverctl room leave {owner_key_str}")),
            "refusal must point the user at `riverctl room leave <owner>`: {msg}"
        );
    }

    /// Source-grep pin: the shared `accept_invitation_struct` core MUST
    /// consult `get_room` and bail via `reaccept_refusal_error` BEFORE doing
    /// the network GET that rebuilds the `StoredRoomInfo`. A refactor that
    /// drops this guard would silently reintroduce the #308 clobber, which no
    /// pure unit test can catch because the accept path requires a live
    /// Freenet node end-to-end. The guard lives in `accept_invitation_struct`
    /// (shared by the base58 `invite accept` path and the `dm accept` path),
    /// so pinning it there protects BOTH entry points at once.
    #[test]
    fn accept_invitation_has_reaccept_guard() {
        let api_src = include_str!("api.rs");
        // Pin the guard within the shared accept body: find the function,
        // then assert the guard appears before the network GET request.
        let accept_idx = api_src
            .find("pub async fn accept_invitation_struct(")
            .expect("accept_invitation_struct must exist");
        let body = &api_src[accept_idx..];
        let guard_idx = body
            .find("if self.storage.get_room(&room_owner_vk)?.is_some() {")
            .expect(
                "accept_invitation must guard on `get_room(&room_owner_vk)` to refuse re-accept \
                 (issue #308) — if you refactored the guard, update this pin",
            );
        assert!(
            body[guard_idx..].contains("return Err(reaccept_refusal_error(&room_owner_vk));"),
            "the re-accept guard must return `reaccept_refusal_error` so the user gets the \
             `riverctl room leave` recovery path"
        );
        // The guard must precede the GET that rebuilds StoredRoomInfo, so we
        // never touch the network (or local storage) on a refused re-accept.
        let get_idx = body
            .find("let get_request = ContractRequest::Get {")
            .expect("accept_invitation must perform a GET");
        assert!(
            guard_idx < get_idx,
            "the re-accept guard must run BEFORE the network GET so a refused re-accept \
             does no network or storage work"
        );
    }
}

#[cfg(test)]
mod recheck_tests {
    use super::*;
    use crate::pointer::Recheck;

    #[test]
    fn nothing_moved_means_the_stream_carries_on() {
        ApiClient::act_on_recheck(Ok(Recheck::Unchanged)).unwrap();
    }

    /// A move ends the stream with the restart status, so a supervisor restarts it
    /// rather than treating it as a crash.
    #[test]
    fn a_move_ends_the_stream_with_the_restart_status() {
        let err = ApiClient::act_on_recheck(Ok(Recheck::Moved {
            from: [0xAA; 32],
            to: [0xBB; 32],
        }))
        .expect_err("a move must end the stream");
        assert_eq!(crate::error::exit_code_for(&err), 75);
    }

    /// A failed re-check ends the stream as an ordinary failure (status 1), not
    /// as a restart request. What can fail here is not a timeout (that comes back
    /// as an unverified anchor) but a corrupt floor or a signed withdrawal.
    #[test]
    fn a_failed_recheck_is_an_ordinary_failure_not_a_restart() {
        let err = ApiClient::act_on_recheck(Err(anyhow!("floor is corrupt")))
            .expect_err("a failed re-check must not be silently ignored");
        assert_eq!(crate::error::exit_code_for(&err), 1);
    }

    /// Without jitter, a fleet of bots restarted together after one re-key stays
    /// in lockstep for the next. A jitter function that returned a constant would
    /// pass a bounds check, so pin the spread too.
    #[test]
    fn the_recheck_interval_is_jittered_within_twenty_percent() {
        let base = RECHECK_INTERVAL.as_secs_f64();
        let mut distinct = std::collections::HashSet::new();
        for _ in 0..200 {
            let d = recheck_delay().as_secs_f64();
            assert!(
                d >= base * 0.8 && d < base * 1.2,
                "{d} outside ±20% of {base}"
            );
            distinct.insert(d.to_bits());
        }
        assert!(distinct.len() > 100, "the interval must actually vary");
    }
}

#[cfg(test)]
mod subscribe_handshake_tests {
    use super::*;

    pub(super) fn key() -> ContractKey {
        ContractKey::from_params_and_code(
            freenet_stdlib::prelude::Parameters::from(vec![0u8]),
            freenet_stdlib::prelude::ContractCode::from(vec![1u8, 2, 3]),
        )
    }

    pub(super) fn notification() -> HostResponse {
        HostResponse::ContractResponse(ContractResponse::UpdateNotification {
            key: key(),
            update: freenet_stdlib::prelude::UpdateData::Delta(
                freenet_stdlib::prelude::StateDelta::from(vec![1u8, 2, 3]),
            ),
        })
    }

    fn ack(subscribed: bool) -> HostResponse {
        HostResponse::ContractResponse(ContractResponse::SubscribeResponse {
            key: key(),
            subscribed,
        })
    }

    /// The regression (freenet-core#4970): the node multiplexes its responses,
    /// so an UpdateNotification can overtake the SUBSCRIBE acknowledgement.
    /// That MUST NOT be read as the answer — doing so killed the session with
    /// "Unexpected response to SUBSCRIBE request", and on 2026-07-27 produced
    /// 299 failures in four hours against the official room.
    #[test]
    fn an_update_notification_does_not_answer_the_subscribe() {
        assert_eq!(
            classify_subscribe_response(&notification()),
            SubscribeAck::NotYet,
            "a notification overtaking the ack must leave us waiting, not fail \
             the subscription"
        );
    }

    #[test]
    fn the_acknowledgement_is_recognised() {
        assert_eq!(
            classify_subscribe_response(&ack(true)),
            SubscribeAck::Subscribed
        );
    }

    /// A refusal is a real answer and must stay distinguishable from "keep
    /// waiting" — otherwise a refused subscribe would hang until timeout
    /// instead of reporting why.
    #[test]
    fn a_refusal_is_an_answer_not_a_reason_to_keep_waiting() {
        assert_eq!(
            classify_subscribe_response(&ack(false)),
            SubscribeAck::Refused
        );
    }

    /// The queue the streaming path fills during the handshake is fed by the
    /// node, so it must be bounded (`.claude/rules` — never an unbounded
    /// collection an external actor can grow). Collapsing is lossless because
    /// each notification only triggers a full-state re-fetch.
    #[test]
    fn the_handshake_queue_is_bounded() {
        // The queue must be bounded and small: an unbounded queue fed by the
        // node is a memory amplification vector.
        const { assert!(MAX_PENDING_DURING_HANDSHAKE > 0 && MAX_PENDING_DURING_HANDSHAKE <= 64) };
    }

    pub(super) fn other_key() -> ContractKey {
        ContractKey::from_params_and_code(
            freenet_stdlib::prelude::Parameters::from(vec![9u8]),
            freenet_stdlib::prelude::ContractCode::from(vec![4u8, 5, 6]),
        )
    }

    pub(super) fn update_answer(k: ContractKey) -> HostResponse {
        HostResponse::ContractResponse(ContractResponse::UpdateResponse {
            key: k,
            summary: freenet_stdlib::prelude::StateSummary::from(vec![]),
        })
    }

    /// The v0.2.135 regression, one call site over from the SUBSCRIBE race
    /// above. Every riverctl send path took the FIRST message off the
    /// connection as its answer, so a notification for an already-subscribed
    /// room made the send report "Unexpected response type" and exit 1 for an
    /// update the node had already applied. See `await_response` for why the
    /// direction of that failure is the point.
    #[test]
    fn an_update_notification_does_not_answer_the_update() {
        assert_eq!(
            classify_update_response(&key(), &notification()),
            UpdateAck::NotYet,
            "a notification overtaking our UpdateResponse must leave us \
             waiting, not fail the send"
        );
    }

    #[test]
    fn the_update_response_is_recognised() {
        assert_eq!(
            classify_update_response(&key(), &update_answer(key())),
            UpdateAck::Answered
        );
    }

    /// An `UpdateResponse` for a different contract is somebody else's answer
    /// on this shared connection. Taking it as ours would report a send as
    /// acknowledged when nothing acknowledged it.
    #[test]
    fn an_update_response_for_another_contract_does_not_answer_ours() {
        assert_eq!(
            classify_update_response(&key(), &update_answer(other_key())),
            UpdateAck::NotYet
        );
    }

    /// Anything else the node may send while we wait is also non-fatal.
    #[test]
    fn other_responses_do_not_answer_the_update() {
        assert_eq!(
            classify_update_response(&key(), &HostResponse::Ok),
            UpdateAck::NotYet
        );
    }

    /// A PUT onto a contract the node already holds is answered with an
    /// `UpdateResponse`. Republishing is always that case, so treating it as
    /// unrelated makes `riverctl room republish` wait out its full timeout.
    #[test]
    fn a_put_onto_an_existing_contract_is_answered_by_an_update_response() {
        assert_eq!(
            classify_put_response(&key(), &update_answer(key())),
            PutAck::Merged
        );
    }

    #[test]
    fn a_put_response_answers_the_put() {
        assert_eq!(
            classify_put_response(
                &key(),
                &HostResponse::ContractResponse(ContractResponse::PutResponse { key: key() })
            ),
            PutAck::Stored
        );
    }

    /// Neither PUT success shape may be taken from another contract's answer.
    #[test]
    fn a_put_answer_for_another_contract_does_not_answer_ours() {
        assert_eq!(
            classify_put_response(
                &key(),
                &HostResponse::ContractResponse(ContractResponse::PutResponse { key: other_key() })
            ),
            PutAck::NotYet
        );
        assert_eq!(
            classify_put_response(&key(), &update_answer(other_key())),
            PutAck::NotYet
        );
    }

    /// And a notification is not a PUT acknowledgement, which is the whole
    /// class this change exists for.
    #[test]
    fn a_notification_does_not_answer_the_put() {
        assert_eq!(
            classify_put_response(&key(), &notification()),
            PutAck::NotYet
        );
    }

    pub(super) fn notification_for(k: ContractKey) -> HostResponse {
        HostResponse::ContractResponse(ContractResponse::UpdateNotification {
            key: k,
            update: freenet_stdlib::prelude::UpdateData::Delta(
                freenet_stdlib::prelude::StateDelta::from(vec![1u8, 2, 3]),
            ),
        })
    }

    /// freenet/river#689: nor is a notification for another contract.
    #[test]
    fn a_notification_for_another_contract_does_not_answer_the_put() {
        assert_eq!(
            classify_put_response(&key(), &notification_for(other_key())),
            PutAck::NotYet
        );
    }

    /// Anything else the node may send is also non-fatal.
    #[test]
    fn other_responses_are_tolerated() {
        assert_eq!(
            classify_subscribe_response(&HostResponse::Ok),
            SubscribeAck::NotYet
        );
    }
}

#[cfg(test)]
mod monitor_tests {
    use super::*;
    use river_core::room_state::message::{
        AuthorizedMessageV1, MessageId, MessageV1, RoomMessageBody,
    };
    use std::time::SystemTime;

    fn authored(body: RoomMessageBody) -> AuthorizedMessageV1 {
        authored_by(&SigningKey::from_bytes(&[5u8; 32]), body)
    }

    /// `authored`, but signed by a caller-chosen key — so a test can build a
    /// message from the room OWNER, who is structurally absent from
    /// `members.members` and is therefore the identity resolution is most likely
    /// to get wrong.
    fn authored_by(sk: &SigningKey, body: RoomMessageBody) -> AuthorizedMessageV1 {
        let owner = SigningKey::from_bytes(&[6u8; 32]).verifying_key();
        let m = MessageV1 {
            room_owner: MemberId::from(owner),
            author: MemberId::from(&sk.verifying_key()),
            content: body,
            // A distinct time per author so two fixture messages never collide
            // on the (author, time)-derived message id.
            time: (SystemTime::UNIX_EPOCH + Duration::from_secs(sk.to_bytes()[0] as u64)).into(),
        };
        AuthorizedMessageV1::new(m, sk)
    }

    /// A reply message yields its target author and a preview truncated to 50
    /// chars — the context the monitor stream now renders (it previously didn't).
    /// A clipped preview keeps 50 chars of content and gains a trailing `"..."`
    /// so a reader can tell it was cut.
    #[test]
    fn reply_context_extracts_author_and_truncated_preview() {
        let long_preview = "x".repeat(80);
        let msg = authored(RoomMessageBody::reply(
            "my reply".to_string(),
            MessageId(freenet_scaffold::util::FastHash(0)),
            "Alice".to_string(),
            long_preview,
        ));
        let (author, preview) = reply_context(&msg).expect("should detect a reply");
        assert_eq!(author, "Alice");
        assert!(
            preview.ends_with("..."),
            "clipped preview gets a truncation marker: {preview}"
        );
        assert_eq!(
            preview.chars().count(),
            53,
            "50 content chars + 3-char ellipsis"
        );
        assert_eq!(&preview[..50], &"x".repeat(50), "50 chars of content kept");
    }

    /// A plain (non-reply) message has no reply context.
    #[test]
    fn reply_context_none_for_plain_message() {
        let msg = authored(RoomMessageBody::public("hello".to_string()));
        assert!(reply_context(&msg).is_none());
    }

    /// A join event (public, non-text, non-reply) has no reply context.
    #[test]
    fn reply_context_none_for_event() {
        let msg = authored(RoomMessageBody::join_event());
        assert!(reply_context(&msg).is_none());
    }

    fn reply_with_preview(preview: &str) -> AuthorizedMessageV1 {
        authored(RoomMessageBody::reply(
            "my reply".to_string(),
            MessageId(freenet_scaffold::util::FastHash(0)),
            "Alice".to_string(),
            preview.to_string(),
        ))
    }

    /// Preview truncation boundaries: a short preview is returned whole (no
    /// ellipsis), an exactly-50 preview is untouched (no ellipsis — it wasn't
    /// clipped), and a multi-byte/emoji preview is truncated by CHARACTERS (not
    /// bytes), so `.chars().take(50)` never panics or splits a codepoint. The
    /// `"..."` marker appears only when content was actually dropped.
    #[test]
    fn reply_context_preview_boundaries() {
        // Shorter than 50 → returned whole, no truncation marker.
        let (_, short) = reply_context(&reply_with_preview("hi")).unwrap();
        assert_eq!(short, "hi");

        // Empty preview → still a reply, empty body, no marker.
        let (author, empty) = reply_context(&reply_with_preview("")).unwrap();
        assert_eq!(author, "Alice");
        assert_eq!(empty, "");

        // Exactly 50 → unchanged, NO ellipsis (nothing was dropped).
        let exactly = "a".repeat(50);
        let (_, p50) = reply_context(&reply_with_preview(&exactly)).unwrap();
        assert_eq!(p50.chars().count(), 50);
        assert_eq!(p50, exactly);
        assert!(!p50.ends_with("..."), "exact fit gets no marker: {p50}");

        // 51 chars → clipped to 50 content chars + "...".
        let just_over = "a".repeat(51);
        let (_, p51) = reply_context(&reply_with_preview(&just_over)).unwrap();
        assert_eq!(p51, format!("{}...", "a".repeat(50)));

        // 60 emoji (multi-byte) → 50 content chars + "...", no panic / no split.
        let emojis = "🦀".repeat(60);
        let (_, pe) = reply_context(&reply_with_preview(&emojis)).unwrap();
        assert!(
            pe.ends_with("..."),
            "clipped emoji preview gets a marker: {pe}"
        );
        assert_eq!(pe.chars().count(), 53, "50 emoji + 3-char ellipsis");
        assert_eq!(&pe.chars().take(50).collect::<String>(), &"🦀".repeat(50));
    }

    /// Regression guard for PR #322 review finding #1: two DIFFERENT messages
    /// from the same author with an identical timestamp must get DIFFERENT
    /// monitor dedup keys (keyed on the signature-derived id, not author:time),
    /// or they would flip-flop forever as spurious "edit" re-emissions. The same
    /// message yields a stable key.
    #[test]
    fn monitor_seen_key_distinct_for_same_author_and_time_different_content() {
        let sk = SigningKey::from_bytes(&[8u8; 32]);
        let owner = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
        let make = |text: &str| {
            let m = MessageV1 {
                room_owner: MemberId::from(owner),
                author: MemberId::from(&sk.verifying_key()),
                content: RoomMessageBody::public(text.to_string()),
                time: SystemTime::UNIX_EPOCH.into(), // identical timestamp
            };
            AuthorizedMessageV1::new(m, &sk)
        };
        let a = make("first");
        let b = make("second");
        assert_ne!(
            monitor_seen_key(&a),
            monitor_seen_key(&b),
            "same author + identical timestamp but different content must not collide"
        );
        // Same message → stable key.
        assert_eq!(monitor_seen_key(&a), monitor_seen_key(&make("first")));
    }

    /// The monitor edit-detection: a key never seen is New; the same content is
    /// Unchanged; a changed content for a seen key is Edited.
    #[test]
    fn classify_seen_detects_new_unchanged_edited() {
        let mut seen: HashMap<String, String> = HashMap::new();
        assert_eq!(classify_seen(&seen, "k1", "hello"), EmitKind::New);
        seen.insert("k1".to_string(), "hello".to_string());
        assert_eq!(classify_seen(&seen, "k1", "hello"), EmitKind::Unchanged);
        assert_eq!(
            classify_seen(&seen, "k1", "hello, world"),
            EmitKind::Edited,
            "a changed effective content for a seen message is an edit"
        );
        assert_eq!(classify_seen(&seen, "k2", "other"), EmitKind::New);
    }

    /// Deletion is emitted only for a message the stream previously surfaced,
    /// and only once. A message never shown (not in `seen`) — e.g. deleted
    /// before the stream started — produces no deletion event. freenet/river#323.
    #[test]
    fn should_emit_deletion_only_for_seen_and_unreported() {
        let mut seen: HashMap<String, String> = HashMap::new();
        let mut emitted: HashSet<String> = HashSet::new();

        // Never surfaced → no deletion event.
        assert!(!should_emit_deletion(&seen, &emitted, "k1"));

        // Surfaced → emit once.
        seen.insert("k1".to_string(), "hi".to_string());
        assert!(should_emit_deletion(&seen, &emitted, "k1"));

        // Already reported → don't repeat.
        emitted.insert("k1".to_string());
        assert!(!should_emit_deletion(&seen, &emitted, "k1"));

        // Completes the truth table: not-seen + already-emitted → false.
        let only_emitted: HashSet<String> = ["k9".to_string()].into_iter().collect();
        assert!(!should_emit_deletion(&HashMap::new(), &only_emitted, "k9"));
    }

    /// A pre-existing message NOT shown at stream start has its later deletion
    /// suppressed; a shown message does not. Regression guard for the
    /// subscribe-path bug (#324 review): `--subscribe` with the default
    /// `initial_messages = 0` seeds every message into `seen` but shows none, so
    /// without this every later deletion would spuriously emit.
    #[test]
    fn deletions_to_suppress_excludes_only_shown_messages() {
        let shown_msg = authored(RoomMessageBody::public("shown".to_string()));
        let hidden_msg = authored(RoomMessageBody::public("hidden".to_string()));
        let messages = vec![shown_msg.clone(), hidden_msg.clone()];

        let shown_keys: HashSet<String> = [monitor_seen_key(&shown_msg)].into_iter().collect();
        let suppress = deletions_to_suppress_at_start(&messages, &shown_keys);
        assert!(
            !suppress.contains(&monitor_seen_key(&shown_msg)),
            "a shown message's deletion must NOT be suppressed"
        );
        assert!(
            suppress.contains(&monitor_seen_key(&hidden_msg)),
            "an unshown pre-existing message's deletion must be suppressed"
        );

        // Nothing shown (e.g. --subscribe with initial_messages == 0) → suppress all.
        let none_shown = deletions_to_suppress_at_start(&messages, &HashSet::new());
        assert_eq!(none_shown.len(), 2);
    }

    // ---- Reaction-change detection (freenet/river#325) ----

    use river_core::room_state::message::MessagesV1;
    use river_core::room_state::ChatRoomStateV1;

    /// Build a signed reaction (or remove-reaction) action message from a fixed
    /// per-`actor` signing key, targeting `target`.
    fn reaction_action(
        actor: u8,
        target: &MessageId,
        emoji: &str,
        remove: bool,
    ) -> AuthorizedMessageV1 {
        let sk = SigningKey::from_bytes(&[actor; 32]);
        let owner = SigningKey::from_bytes(&[6u8; 32]).verifying_key();
        let content = if remove {
            RoomMessageBody::remove_reaction(target.clone(), emoji.to_string())
        } else {
            RoomMessageBody::reaction(target.clone(), emoji.to_string())
        };
        let m = MessageV1 {
            room_owner: MemberId::from(owner),
            author: MemberId::from(&sk.verifying_key()),
            content,
            // Distinct non-UNIX-EPOCH time so reaction actions don't collide.
            time: (SystemTime::UNIX_EPOCH + Duration::from_secs(actor as u64)).into(),
        };
        AuthorizedMessageV1::new(m, &sk)
    }

    /// The polling stream's startup must record EVERY message the room already
    /// holds, and print only the last `initial_messages`. It used to record only
    /// the ones it printed, so the first poll re-emitted the rest as new: all of
    /// them with the default `-i 0`. Once a stream restarts on every re-key
    /// (freenet/river#694) that would dump the room's history into a bot each time.
    #[test]
    fn a_seeded_poll_of_an_unchanged_room_emits_nothing() {
        let msgs: Vec<_> = ["one", "two", "three"]
            .iter()
            .map(|t| authored(RoomMessageBody::public(t.to_string())))
            .collect();
        let state = {
            let mut recent = MessagesV1 {
                messages: msgs.clone(),
                ..Default::default()
            };
            recent.rebuild_actions_state();
            ChatRoomStateV1 {
                recent_messages: recent,
                ..Default::default()
            }
        };
        let owner_vk = SigningKey::from_bytes(&[6u8; 32]).verifying_key();
        let secrets = HashMap::new();

        for initial in [0usize, 1, 3] {
            let mut seen = HashMap::new();
            let mut deleted = HashSet::new();
            let mut reactions = HashMap::new();
            ApiClient::seed_stream(
                &state,
                &secrets,
                initial,
                &mut seen,
                &mut deleted,
                &mut reactions,
                &owner_vk,
                &OutputFormat::Json,
                &crate::stream_events::EventSelection::default(),
            )
            .unwrap();
            assert_eq!(
                seen.len(),
                3,
                "-i {initial}: every message must be recorded"
            );
            assert_eq!(
                reactions.len(),
                initial,
                "-i {initial}: reactions are seeded only for the messages shown"
            );

            let mut new_count = 0usize;
            ApiClient::emit_new_and_edited(
                &state,
                &mut seen,
                &mut deleted,
                &mut reactions,
                &owner_vk,
                &OutputFormat::Json,
                &crate::stream_events::EventSelection::default(),
                0,
                &mut new_count,
                &secrets,
            )
            .unwrap();
            assert_eq!(
                new_count, 0,
                "-i {initial}: the first poll of an unchanged room must emit nothing"
            );

            // Recording every message as seen must not make each one eligible for
            // a `delete` event. The first message is never among those shown for
            // -i 0 or -i 1, so its deletion must be suppressed; with -i 3 it WAS
            // shown, so its deletion must be reported.
            let first = &msgs[0];
            assert_eq!(
                should_emit_deletion(&seen, &deleted, &monitor_seen_key(first)),
                initial == 3,
                "-i {initial}: a deletion is reported only for a message the stream showed"
            );
        }
    }

    /// A `ChatRoomStateV1` whose `recent_messages` contains `original` plus the
    /// given reaction action messages, with `actions_state` rebuilt so
    /// `reactions()` reflects them.
    fn state_with_reactions(
        original: &AuthorizedMessageV1,
        reaction_actions: Vec<AuthorizedMessageV1>,
    ) -> ChatRoomStateV1 {
        let mut messages = vec![original.clone()];
        messages.extend(reaction_actions);
        let mut recent = MessagesV1 {
            messages,
            ..Default::default()
        };
        recent.rebuild_actions_state();
        ChatRoomStateV1 {
            recent_messages: recent,
            ..Default::default()
        }
    }

    /// The signing key `authored()` signs its messages with, and the owner key
    /// it and `reaction_action()` name as `room_owner`. Derived from the same
    /// seeds those helpers use; `fixtures_agree_on_their_keys` below fails if
    /// either helper is ever changed to a different seed.
    fn author_sk() -> SigningKey {
        SigningKey::from_bytes(&[5u8; 32])
    }

    fn owner_sk() -> SigningKey {
        SigningKey::from_bytes(&[6u8; 32])
    }

    /// A room owned by `owner_sk()` in which every listed key is a current
    /// member, holding `original` (plus any action messages) in
    /// `recent_messages`. Membership is what makes an author's verifying key
    /// resolvable — `state_with_reactions` alone builds an empty room, where
    /// every author is a stranger.
    fn state_with_members(
        original: &AuthorizedMessageV1,
        actions: Vec<AuthorizedMessageV1>,
        members: &[&SigningKey],
    ) -> ChatRoomStateV1 {
        let mut state = state_with_reactions(original, actions);
        let owner_id = MemberId::from(&owner_sk().verifying_key());
        for member_sk in members {
            state
                .members
                .members
                .push(river_core::room_state::member::AuthorizedMember::new(
                    river_core::room_state::member::Member {
                        owner_member_id: owner_id,
                        invited_by: owner_id,
                        member_vk: member_sk.verifying_key(),
                    },
                    &owner_sk(),
                ));
        }
        state
    }

    fn b58(vk: &VerifyingKey) -> String {
        bs58::encode(vk.as_bytes()).into_string()
    }

    /// Every event the stream can emit, as the JSON object a consumer receives —
    /// parsed back from the LINE the output function prints, not from the payload
    /// builder. That is the seam that matters: freenet/river#679 was a missing
    /// field at the emission site, so a test that only exercised the builder
    /// would pass against a version that resolved the key correctly and then
    /// dropped it on the way to stdout.
    fn emitted_events(
        state: &ChatRoomStateV1,
        msg: &AuthorizedMessageV1,
        owner_vk: &VerifyingKey,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Vec<(&'static str, serde_json::Value)> {
        let f = OutputFormat::Json;
        let lines = [
            (
                "message",
                ApiClient::message_event_line(state, msg, owner_vk, &f, false, secrets).unwrap(),
            ),
            (
                "edit",
                ApiClient::message_event_line(state, msg, owner_vk, &f, true, secrets).unwrap(),
            ),
            (
                "reaction",
                ApiClient::reaction_event_line(state, msg, owner_vk, &f, secrets).unwrap(),
            ),
            (
                "delete",
                ApiClient::deletion_event_line(state, msg, owner_vk, &f, secrets).unwrap(),
            ),
        ];
        lines
            .into_iter()
            .map(|(label, line)| {
                let v: serde_json::Value = serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("the `{label}` line must be JSON: {e}: {line}"));
                assert_eq!(v["type"], label, "each line must carry its own event type");
                (label, v)
            })
            .collect()
    }

    /// freenet/river#679: `message list --format json` carried
    /// `author_verifying_key` while `message stream --format json` did not, so a
    /// bot reading the live stream had only the 8-character `author` short id (a
    /// 40-bit truncation two members can share) or the member-controlled
    /// `nickname` to identify a sender by.
    ///
    /// Asserts on the emitted line of EVERY stream event type, and that the key
    /// is the author's real one — not merely present.
    #[test]
    fn every_stream_json_event_carries_the_authors_full_verifying_key() {
        let original = authored(RoomMessageBody::public("hello".to_string()));
        let target = original.id();
        let state = state_with_members(
            &original,
            vec![reaction_action(7, &target, "\u{1f44d}", false)],
            &[&author_sk(), &SigningKey::from_bytes(&[7u8; 32])],
        );
        let owner_vk = owner_sk().verifying_key();
        let secrets = HashMap::new();
        let expected = b58(&author_sk().verifying_key());

        // The bug is only interesting because the short id is NOT the key.
        assert_ne!(
            expected,
            MemberId::from(&author_sk().verifying_key()).to_string(),
            "fixture precondition: the short id must differ from the full key"
        );

        for (label, event) in emitted_events(&state, &original, &owner_vk, &secrets) {
            assert_eq!(
                event["author_verifying_key"],
                serde_json::Value::String(expected.clone()),
                "the `{label}` event must carry the author's full verifying key"
            );
        }
    }

    /// The stream's key must be the SAME value `message list` emits for the same
    /// author — that parity is the whole point of #679. Both now call
    /// `author_verifying_key_b58`, so this pins the shared function's answer
    /// against an INDEPENDENT expectation (the fixture's own signing keys),
    /// rather than restating its body. Covers the owner too, who is structurally
    /// absent from `members.members` and so is the case a members-only lookup
    /// would get wrong.
    #[test]
    fn the_emitted_key_is_the_authors_real_key_for_a_member_and_for_the_owner() {
        let by_member = authored(RoomMessageBody::public("from a member".to_string()));
        let by_owner = authored_by(
            &owner_sk(),
            RoomMessageBody::public("from the owner".into()),
        );
        let owner_vk = owner_sk().verifying_key();
        let secrets = HashMap::new();
        let state = state_with_members(&by_member, vec![by_owner.clone()], &[&author_sk()]);

        for (label, msg, signer) in [
            ("member", &by_member, author_sk()),
            ("owner", &by_owner, owner_sk()),
        ] {
            for (event_label, event) in emitted_events(&state, msg, &owner_vk, &secrets) {
                assert_eq!(
                    event["author_verifying_key"],
                    serde_json::Value::String(b58(&signer.verifying_key())),
                    "the {label}'s key must be emitted on the `{event_label}` event"
                );
            }
        }
    }

    /// An author who is no longer in room state (banned, or pruned for
    /// inactivity) has no key to report, and the stream must say so with `null`
    /// rather than inventing one — matching `message list`. A test that only ever
    /// saw a resolvable author would pass just as well against a version that
    /// returned some other member's key.
    #[test]
    fn a_departed_authors_key_is_null_not_a_wrong_key() {
        let original = authored(RoomMessageBody::public("hello".to_string()));
        let target = original.id();
        // The room lists a DIFFERENT member; the author is not in it. The
        // stranger is the reactor, so a reaction event has a resolvable member
        // to hand and must still report the (absent) AUTHOR's key as null.
        let stranger = SigningKey::from_bytes(&[9u8; 32]);
        let state = state_with_members(
            &original,
            vec![reaction_action(9, &target, "\u{1f44d}", false)],
            &[&stranger],
        );
        let owner_vk = owner_sk().verifying_key();
        let secrets = HashMap::new();

        for (label, event) in emitted_events(&state, &original, &owner_vk, &secrets) {
            // `get`, not `event["..."]`: indexing yields Null for an ABSENT key
            // too, so the bug this change fixes (no field at all) would satisfy
            // the indexed form and the test would pass vacuously.
            assert_eq!(
                event.get("author_verifying_key"),
                Some(&serde_json::Value::Null),
                "the `{label}` event must report a departed author's key as \
                 present-and-null, not absent"
            );
            assert_eq!(
                event["author"],
                serde_json::Value::String(MemberId::from(&author_sk().verifying_key()).to_string()),
                "the `{label}` event still reports the short id"
            );
            assert_ne!(
                event["author_verifying_key"],
                serde_json::Value::String(b58(&stranger.verifying_key())),
                "a present member's key must never stand in for the author's"
            );
        }
    }

    /// The extraction of each payload out of its `OutputFormat::Json` arm must
    /// not have dropped or renamed anything. Pins the full field set of every
    /// event type, so a future edit to a builder cannot silently change the wire
    /// shape a bridge parses — the seam made this testable and nothing was
    /// asserting it.
    #[test]
    fn each_event_type_emits_its_documented_field_set() {
        let original = authored(RoomMessageBody::public("hello".to_string()));
        let target = original.id();
        let state = state_with_members(
            &original,
            vec![reaction_action(7, &target, "\u{1f44d}", false)],
            &[&author_sk(), &SigningKey::from_bytes(&[7u8; 32])],
        );
        let owner_vk = owner_sk().verifying_key();
        let secrets = HashMap::new();

        let common = [
            "type",
            "message_id",
            "room",
            "author",
            "author_verifying_key",
            "nickname",
            "timestamp",
        ];
        for (label, event) in emitted_events(&state, &original, &owner_vk, &secrets) {
            let mut expected: Vec<&str> = common.to_vec();
            match label {
                "message" | "edit" => {
                    expected.extend(["content", "mentions", "edited", "reply_to", "reactions"])
                }
                "reaction" => expected.extend(["reactions", "reactors"]),
                "delete" => {}
                other => panic!("unhandled event type {other}"),
            }
            let mut got: Vec<String> = event
                .as_object()
                .expect("each event is a JSON object")
                .keys()
                .cloned()
                .collect();
            got.sort();
            expected.sort();
            assert_eq!(
                got,
                expected.iter().map(|k| k.to_string()).collect::<Vec<_>>(),
                "the `{label}` event's field set changed"
            );
        }

        // Spot-check the VALUES the extraction had to carry across, not just the
        // key names: a builder that emitted every documented key with the wrong
        // content would satisfy the check above.
        let by_type: HashMap<&str, serde_json::Value> =
            emitted_events(&state, &original, &owner_vk, &secrets)
                .into_iter()
                .collect();
        let message = &by_type["message"];
        assert_eq!(
            message["content"],
            serde_json::Value::String("hello".into())
        );
        assert_eq!(message["edited"], serde_json::Value::Bool(false));
        assert_eq!(message["reply_to"], serde_json::Value::Null);
        assert_eq!(message["reactions"]["\u{1f44d}"], serde_json::json!(1));
        assert_eq!(
            message["room"],
            serde_json::Value::String(b58(&owner_vk)),
            "every event names the room it came from"
        );
        // `reactors` names WHO reacted — the reactor, who is deliberately not
        // the message author here, so a builder reading the wrong member would
        // show up.
        assert_eq!(
            by_type["reaction"]["reactors"]["\u{1f44d}"],
            serde_json::json!([MemberId::from(
                &SigningKey::from_bytes(&[7u8; 32]).verifying_key()
            )
            .to_string()]),
        );
        assert_eq!(by_type["edit"]["content"], message["content"]);
    }

    /// The fixtures hardcode their seeds in three places (`authored`,
    /// `reaction_action`, `author_sk`/`owner_sk`). If any of them is changed
    /// independently, the key assertions above would be comparing against a key
    /// nobody signed with — so pin the agreement rather than trusting it.
    #[test]
    fn fixtures_agree_on_their_keys() {
        let msg = authored(RoomMessageBody::public("x".to_string()));
        assert_eq!(
            msg.message.author,
            MemberId::from(&author_sk().verifying_key())
        );
        assert_eq!(
            msg.message.room_owner,
            MemberId::from(&owner_sk().verifying_key())
        );
    }

    /// The reactions fingerprint is independent of `HashMap`/`Vec` iteration
    /// order: the same set of (emoji, reactors) yields the same string however
    /// the underlying collections happen to be ordered. Without this, the
    /// monitor would emit phantom `reaction` events every time the map reordered.
    #[test]
    fn reactions_fingerprint_is_order_independent() {
        let a = MemberId(freenet_scaffold::util::FastHash(10));
        let b = MemberId(freenet_scaffold::util::FastHash(20));
        let mut m1: HashMap<String, Vec<MemberId>> = HashMap::new();
        m1.insert("👍".to_string(), vec![a, b]);
        m1.insert("❤️".to_string(), vec![b]);
        let mut m2: HashMap<String, Vec<MemberId>> = HashMap::new();
        // Different insertion order + reversed reactor order — same semantic set.
        m2.insert("❤️".to_string(), vec![b]);
        m2.insert("👍".to_string(), vec![b, a]);
        assert_eq!(
            reactions_fingerprint(Some(&m1)),
            reactions_fingerprint(Some(&m2)),
            "reordering emojis/reactors must not change the fingerprint"
        );
    }

    /// `None` (no reactions) and an empty map fingerprint identically, and any
    /// non-empty reaction set differs from them — so adding the first reaction is
    /// detected as a change and removing the last reaction is too.
    #[test]
    fn reactions_fingerprint_none_empty_and_nonempty() {
        let empty: HashMap<String, Vec<MemberId>> = HashMap::new();
        assert_eq!(
            reactions_fingerprint(None),
            reactions_fingerprint(Some(&empty))
        );
        assert_eq!(reactions_fingerprint(None), "");

        let a = MemberId(freenet_scaffold::util::FastHash(10));
        let mut one: HashMap<String, Vec<MemberId>> = HashMap::new();
        one.insert("👍".to_string(), vec![a]);
        assert_ne!(
            reactions_fingerprint(Some(&one)),
            reactions_fingerprint(None)
        );
    }

    /// Codex-review regression: reaction labels are arbitrary unvalidated
    /// strings, so the fingerprint MUST distinguish label sets that a naive
    /// delimiter scheme would collide. `{"a":[1], "b":[2]}` and `{"a=1|b":[2]}`
    /// both render as `a=1|b=2` under a `|`/`=`/`,` scheme — they MUST get
    /// different fingerprints, or a live reaction change using such labels would
    /// be classified Unchanged and silently dropped.
    #[test]
    fn reactions_fingerprint_distinguishes_delimiter_colliding_labels() {
        let one = MemberId(freenet_scaffold::util::FastHash(1));
        let two = MemberId(freenet_scaffold::util::FastHash(2));
        let mut m1: HashMap<String, Vec<MemberId>> = HashMap::new();
        m1.insert("a".to_string(), vec![one]);
        m1.insert("b".to_string(), vec![two]);
        let mut m2: HashMap<String, Vec<MemberId>> = HashMap::new();
        m2.insert("a=1|b".to_string(), vec![two]);
        assert_ne!(
            reactions_fingerprint(Some(&m1)),
            reactions_fingerprint(Some(&m2)),
            "delimiter-colliding labels must not produce equal fingerprints"
        );
    }

    /// An actor swap that keeps the count constant (A removes 👍, B adds 👍)
    /// still changes the fingerprint — the fingerprint captures WHO reacted, not
    /// just the count, so a bridge sees the change.
    #[test]
    fn reactions_fingerprint_detects_actor_swap_at_constant_count() {
        let a = MemberId(freenet_scaffold::util::FastHash(10));
        let b = MemberId(freenet_scaffold::util::FastHash(20));
        let mut before: HashMap<String, Vec<MemberId>> = HashMap::new();
        before.insert("👍".to_string(), vec![a]);
        let mut after: HashMap<String, Vec<MemberId>> = HashMap::new();
        after.insert("👍".to_string(), vec![b]);
        assert_ne!(
            reactions_fingerprint(Some(&before)),
            reactions_fingerprint(Some(&after)),
            "same emoji + same count but different reactor must register as a change"
        );
    }

    /// The pure reaction decision: a key NOT in `seen_reactions` (an unsurfaced
    /// message) is NotSurfaced; an unchanged fingerprint is Unchanged; a changed
    /// fingerprint for a surfaced (seeded) message is Changed. Mirrors
    /// `classify_seen_detects_new_unchanged_edited`.
    #[test]
    fn classify_reaction_notsurfaced_unchanged_changed() {
        let mut seen: HashMap<String, String> = HashMap::new();
        assert_eq!(
            classify_reaction(&seen, "k1", "👍=1"),
            ReactionEmit::NotSurfaced,
            "a message never surfaced to the stream must not emit reaction events"
        );
        seen.insert("k1".to_string(), "👍=1".to_string());
        assert_eq!(
            classify_reaction(&seen, "k1", "👍=1"),
            ReactionEmit::Unchanged
        );
        assert_eq!(
            classify_reaction(&seen, "k1", "👍=1|❤=2"),
            ReactionEmit::Changed,
            "a changed reactions fingerprint for a surfaced message is a reaction event"
        );
    }

    /// END-TO-END root-cause regression for #325: a reaction added AFTER a
    /// surfaced message was streamed must surface as a change, even though the
    /// message's effective text is unchanged (so the old text-only
    /// `classify_seen` returned Unchanged and emitted nothing).
    ///
    /// `seen_reactions` is pre-seeded for the (surfaced) message — exactly what
    /// the startup display loop / `emit_new_and_edited` do when they surface it.
    /// `emit_reaction_changes` over the post-reaction state then advances the
    /// stored fingerprint (and prints the event); the text fingerprint is
    /// identical across both states, proving text-only detection misses it.
    #[test]
    fn live_reaction_change_is_detected_when_text_is_unchanged() {
        let original = authored(RoomMessageBody::public("hello".to_string()));
        let target = original.id();

        // State A: message present, no reactions yet (as first streamed).
        let state_a = state_with_reactions(&original, vec![]);
        // State B: same message, now with a 👍 reaction added live.
        let state_b =
            state_with_reactions(&original, vec![reaction_action(7, &target, "👍", false)]);

        let key = monitor_seen_key(&original);

        // The message's effective TEXT is identical in both states — this is why
        // the text-only `classify_seen` path never re-emitted (the #325 bug).
        let text_a = message_display_text(&state_a, &original);
        let text_b = message_display_text(&state_b, &original);
        assert_eq!(text_a, text_b, "text unchanged by adding a reaction");
        assert_eq!(
            classify_seen(
                &[(key.clone(), text_a.clone())].into_iter().collect(),
                &key,
                &text_b
            ),
            EmitKind::Unchanged,
            "text-only detection misses the reaction — the bug #325 fixes"
        );

        // Surface the message: seed its reactions fingerprint from state A, as the
        // stream does when it first shows/emits the message.
        let owner_vk = SigningKey::from_bytes(&[6u8; 32]).verifying_key();
        let mut seen_reactions: HashMap<String, String> = HashMap::new();
        seen_reactions.insert(
            key.clone(),
            reactions_fingerprint(state_a.recent_messages.reactions(&target)),
        );

        // The reactions fingerprint changed → the new path flags Changed.
        let fp_b = reactions_fingerprint(state_b.recent_messages.reactions(&target));
        assert_eq!(
            classify_reaction(&seen_reactions, &key, &fp_b),
            ReactionEmit::Changed,
            "a reaction added after the message was surfaced must be detected"
        );

        // emit_reaction_changes over state B advances the stored fingerprint.
        let before = seen_reactions.get(&key).cloned();
        ApiClient::emit_reaction_changes(
            &state_b,
            &mut seen_reactions,
            &owner_vk,
            &OutputFormat::Json,
            &crate::stream_events::EventSelection::default(),
            &HashMap::new(),
        )
        .unwrap();
        let after = seen_reactions.get(&key).cloned();
        assert_ne!(
            before, after,
            "the stored fingerprint must advance on a live reaction change"
        );
        assert_eq!(after.as_deref(), Some(fp_b.as_str()));
    }

    /// Codex-review regression: a reaction to a message the stream NEVER surfaced
    /// (room history outside the `--subscribe` initial window) must NOT emit. The
    /// message is absent from `seen_reactions`, so `emit_reaction_changes` leaves
    /// it absent (does not seed it) and emits nothing — matching the deletion
    /// path's "only for messages the stream displayed" rule.
    #[test]
    fn reaction_to_unsurfaced_message_is_suppressed() {
        let original = authored(RoomMessageBody::public("old, never shown".to_string()));
        let target = original.id();
        let state = state_with_reactions(&original, vec![reaction_action(7, &target, "👍", false)]);
        let key = monitor_seen_key(&original);
        let owner_vk = SigningKey::from_bytes(&[6u8; 32]).verifying_key();

        // seen_reactions is EMPTY: this message was never surfaced (not shown at
        // start, not emitted live).
        let mut seen: HashMap<String, String> = HashMap::new();
        let fp = reactions_fingerprint(state.recent_messages.reactions(&target));
        assert_ne!(fp, "", "the message carries a reaction");
        assert_eq!(
            classify_reaction(&seen, &key, &fp),
            ReactionEmit::NotSurfaced
        );

        // emit_reaction_changes must NOT seed it (which would let a *later*
        // reaction flip-flop to Changed and emit — the codex-found bug).
        ApiClient::emit_reaction_changes(
            &state,
            &mut seen,
            &owner_vk,
            &OutputFormat::Json,
            &crate::stream_events::EventSelection::default(),
            &HashMap::new(),
        )
        .unwrap();
        assert!(
            !seen.contains_key(&key),
            "an unsurfaced message must not be seeded by emit_reaction_changes; \
             otherwise a subsequent reaction to it would spuriously emit"
        );
    }

    /// A reaction ALREADY present when a SURFACED message was streamed must NOT
    /// re-emit as a live change — it was already reported on the message event
    /// (the issue's "reactions present at first emit are already reported"). With
    /// the fingerprint pre-seeded (as surfacing does), a pass over the SAME state
    /// is Unchanged and emits nothing.
    #[test]
    fn preexisting_reaction_on_surfaced_message_is_not_reemitted() {
        let original = authored(RoomMessageBody::public("hi".to_string()));
        let target = original.id();
        let state = state_with_reactions(&original, vec![reaction_action(7, &target, "👍", false)]);
        let key = monitor_seen_key(&original);
        let owner_vk = SigningKey::from_bytes(&[6u8; 32]).verifying_key();

        // Surface the message WITH its current reaction (as emit_new_and_edited /
        // the startup display loop do).
        let fp = reactions_fingerprint(state.recent_messages.reactions(&target));
        assert_ne!(fp, "", "the message does carry a reaction");
        let mut seen: HashMap<String, String> = HashMap::new();
        seen.insert(key.clone(), fp.clone());

        // A pass over the SAME state is Unchanged — no spurious re-emit.
        assert_eq!(
            classify_reaction(&seen, &key, &fp),
            ReactionEmit::Unchanged,
            "an unchanged reaction set must not re-emit on every poll"
        );
        ApiClient::emit_reaction_changes(
            &state,
            &mut seen,
            &owner_vk,
            &OutputFormat::Json,
            &crate::stream_events::EventSelection::default(),
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(
            seen.get(&key).cloned(),
            Some(fp),
            "fingerprint stays put across an unchanged pass"
        );
    }

    /// Removing the last reaction (count → 0) is also a change: the fingerprint
    /// goes from non-empty back to empty, so a bridge learns the reaction was
    /// retracted.
    #[test]
    fn live_reaction_removal_is_detected() {
        let original = authored(RoomMessageBody::public("hi".to_string()));
        let target = original.id();
        let with_reaction =
            state_with_reactions(&original, vec![reaction_action(7, &target, "👍", false)]);
        let after_removal = state_with_reactions(
            &original,
            vec![
                reaction_action(7, &target, "👍", false),
                reaction_action(7, &target, "👍", true),
            ],
        );
        let key = monitor_seen_key(&original);
        let mut seen: HashMap<String, String> = HashMap::new();
        seen.insert(
            key.clone(),
            reactions_fingerprint(with_reaction.recent_messages.reactions(&target)),
        );
        let fp_after = reactions_fingerprint(after_removal.recent_messages.reactions(&target));
        assert_eq!(
            classify_reaction(&seen, &key, &fp_after),
            ReactionEmit::Changed,
            "removing the last reaction must surface as a change"
        );
        assert_eq!(fp_after, "", "no reactions left → empty fingerprint");
    }

    /// `emit_new_and_edited` SEEDS `seen_reactions` for every message it surfaces
    /// (new or edited). This is the wiring that makes the suppression rule work:
    /// a brand-new message becomes eligible for later reaction events the moment
    /// it's emitted, while a message it does NOT surface stays absent (so a
    /// reaction to an unsurfaced message is suppressed). Without this seeding the
    /// reaction path would silently never fire for live messages, or (the
    /// codex-found bug) fire for unshown history.
    #[test]
    fn emit_new_and_edited_seeds_reactions_for_surfaced_messages() {
        let original = authored(RoomMessageBody::public("brand new".to_string()));
        let target = original.id();
        // New message carrying a 👍 at the moment it's first surfaced.
        let state = state_with_reactions(&original, vec![reaction_action(7, &target, "👍", false)]);
        let key = monitor_seen_key(&original);
        let owner_vk = SigningKey::from_bytes(&[6u8; 32]).verifying_key();

        let mut seen: HashMap<String, String> = HashMap::new();
        let mut deleted_emitted: HashSet<String> = HashSet::new();
        let mut seen_reactions: HashMap<String, String> = HashMap::new();
        let mut new_count = 0usize;

        ApiClient::emit_new_and_edited(
            &state,
            &mut seen,
            &mut deleted_emitted,
            &mut seen_reactions,
            &owner_vk,
            &OutputFormat::Json,
            &crate::stream_events::EventSelection::default(),
            0,
            &mut new_count,
            &HashMap::new(),
        )
        .unwrap();

        assert_eq!(new_count, 1, "the new message was emitted");
        let expected_fp = reactions_fingerprint(state.recent_messages.reactions(&target));
        assert_eq!(
            seen_reactions.get(&key).map(String::as_str),
            Some(expected_fp.as_str()),
            "emit_new_and_edited must seed the surfaced message's reactions \
             fingerprint, so a later reaction to it is reported (and its initial \
             reaction is not re-emitted as a change)"
        );

        // The just-surfaced message's CURRENT reactions are Unchanged (already
        // reported on the message event) — emit_reaction_changes won't re-emit.
        assert_eq!(
            classify_reaction(&seen_reactions, &key, &expected_fp),
            ReactionEmit::Unchanged
        );
    }

    /// Leaving `messages` out of `--events` only stops the message lines
    /// being printed: the stream still tracks each message, so a later
    /// reaction or deletion of it is reported when those kinds are selected,
    /// and `-n` still counts it (freenet/river#1178).
    #[test]
    fn unselected_messages_are_still_tracked() {
        use crate::stream_events::{EventSelection, StreamEventKind};
        let original = authored(RoomMessageBody::public("not printed".to_string()));
        let state = state_with_reactions(&original, vec![]);
        let key = monitor_seen_key(&original);
        let owner_vk = SigningKey::from_bytes(&[6u8; 32]).verifying_key();

        let mut seen: HashMap<String, String> = HashMap::new();
        let mut deleted_emitted: HashSet<String> = HashSet::from([key.clone()]);
        let mut seen_reactions: HashMap<String, String> = HashMap::new();
        let mut new_count = 0usize;

        ApiClient::emit_new_and_edited(
            &state,
            &mut seen,
            &mut deleted_emitted,
            &mut seen_reactions,
            &owner_vk,
            &OutputFormat::Json,
            &EventSelection::new(&[StreamEventKind::Reactions, StreamEventKind::Deletes]),
            0,
            &mut new_count,
            &HashMap::new(),
        )
        .unwrap();

        assert_eq!(new_count, 1);
        assert!(seen.contains_key(&key));
        assert!(seen_reactions.contains_key(&key));
        assert!(!deleted_emitted.contains(&key));
    }
}

#[cfg(test)]
mod mention_cli_tests {
    use super::*;
    use river_core::mention::encode_mention;
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    use std::time::SystemTime;

    fn member_id(sk: &SigningKey) -> MemberId {
        MemberId::from(&sk.verifying_key())
    }

    /// Build a room state whose `member_info` carries the given (key, nickname)
    /// entries, each a present member (the records are not signed by an
    /// owner: name resolution reads only the id).
    fn state_with_members(members: &[(SigningKey, SealedBytes)]) -> ChatRoomStateV1 {
        let mut state = ChatRoomStateV1::default();
        for (sk, _) in members {
            state.members.members.push(AuthorizedMember::with_signature(
                river_core::room_state::member::Member {
                    owner_member_id: MemberId::from(
                        &SigningKey::from_bytes(&[0u8; 32]).verifying_key(),
                    ),
                    invited_by: MemberId::from(&SigningKey::from_bytes(&[0u8; 32]).verifying_key()),
                    member_vk: sk.verifying_key(),
                },
                ed25519_dalek::Signature::from_bytes(&[0u8; 64]),
            ));
        }
        for (i, (sk, nickname)) in members.iter().enumerate() {
            let info = MemberInfo {
                member_id: member_id(sk),
                version: i as u32,
                preferred_nickname: nickname.clone(),
                deputies: Vec::new(),
                kem_public_key: None,
            };
            state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new_with_member_key(info, sk));
        }
        state
    }

    /// A nickname of a member held only as ban evidence (a `member_info`
    /// record but not in `members`) is not resolved to a mention.
    #[test]
    fn an_evidence_only_nickname_is_not_resolved() {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let mut state = state_with_members(&[(sk.clone(), SealedBytes::public(b"alice".to_vec()))]);
        state.members.members.clear();
        assert_eq!(
            resolve_outgoing_mentions(&state, "hi @alice!"),
            "hi @alice!"
        );
    }

    fn msg_with_text(text: String) -> AuthorizedMessageV1 {
        let author = SigningKey::from_bytes(&[200u8; 32]);
        let m = MessageV1 {
            room_owner: MemberId::from(author.verifying_key()),
            author: member_id(&author),
            content: RoomMessageBody::public(text),
            time: SystemTime::UNIX_EPOCH.into(),
        };
        AuthorizedMessageV1::new(m, &author)
    }

    /// Push `text` into `state` as a real message authored by `author`, then
    /// return a reply quoting it.
    ///
    /// Reply context resolves against LIVE room state, so a test exercising
    /// preview rendering must have the quoted message actually present — a
    /// reply pointing at a `MessageId` that is not in `recent_messages` is
    /// (correctly) reported `Unavailable` and renders no preview at all. The
    /// snapshot fields are filled with obviously-wrong values so any test that
    /// accidentally starts reading them fails loudly.
    fn reply_quoting(
        state: &mut ChatRoomStateV1,
        author: &SigningKey,
        text: &str,
    ) -> AuthorizedMessageV1 {
        let sender = SigningKey::from_bytes(&[200u8; 32]);
        let target = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId::from(sender.verifying_key()),
                author: member_id(author),
                content: RoomMessageBody::public(text.to_string()),
                time: SystemTime::UNIX_EPOCH.into(),
            },
            author,
        );
        let target_id = target.id();
        state.recent_messages.messages.push(target);
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId::from(sender.verifying_key()),
                author: member_id(&sender),
                content: RoomMessageBody::reply(
                    "ok".to_string(),
                    target_id,
                    "SNAPSHOT AUTHOR MUST NOT RENDER".to_string(),
                    "SNAPSHOT PREVIEW MUST NOT RENDER".to_string(),
                ),
                time: SystemTime::UNIX_EPOCH.into(),
            },
            &sender,
        )
    }

    /// Destructure a resolved quote, failing loudly with the actual variant.
    fn expect_quote(ctx: ReplyContextDisplay) -> (String, String) {
        match ctx {
            ReplyContextDisplay::Quote {
                author, preview, ..
            } => (author, preview),
            other => panic!("expected a resolved quote, got {other:?}"),
        }
    }

    // --- resolve_outgoing_mentions (send path) ---

    #[test]
    fn resolves_unambiguous_public_nickname() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"alice".to_vec()))]);
        let out = resolve_outgoing_mentions(&state, "hi @alice!");
        assert_eq!(
            out,
            format!("hi {}!", encode_mention(member_id(&alice), "alice"))
        );
    }

    #[test]
    fn resolved_outgoing_mention_uses_base32_ref_not_hex() {
        // The CLI send path must emit the truncated-base32 ref, never hex —
        // this pins the property directly (not transitively via encode_mention).
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"alice".to_vec()))]);
        let out = resolve_outgoing_mentions(&state, "hi @alice!");
        let id = member_id(&alice);
        assert!(
            out.contains(&format!(
                "rv:{}",
                river_core::mention::member_id_to_short(id)
            )),
            "CLI send path emits the base32 ref: {out}"
        );
        assert!(
            !out.contains(&river_core::mention::member_id_to_hex(id)),
            "CLI send path must not emit hex: {out}"
        );
    }

    #[test]
    fn leaves_ambiguous_nickname_as_plain_text() {
        // Two members share the nickname "alice" → cannot disambiguate.
        let a = SigningKey::from_bytes(&[1u8; 32]);
        let b = SigningKey::from_bytes(&[2u8; 32]);
        let state = state_with_members(&[
            (a, SealedBytes::public(b"alice".to_vec())),
            (b, SealedBytes::public(b"alice".to_vec())),
        ]);
        assert_eq!(resolve_outgoing_mentions(&state, "hi @alice"), "hi @alice");
    }

    #[test]
    fn leaves_unknown_name_as_plain_text() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice, SealedBytes::public(b"alice".to_vec()))]);
        assert_eq!(resolve_outgoing_mentions(&state, "hi @bob"), "hi @bob");
    }

    #[test]
    fn does_not_match_private_nickname() {
        // A private (encrypted) nickname has no public bytes → cannot match.
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(
            alice,
            SealedBytes::private(vec![0xDE, 0xAD], [0u8; 12], 0, 5),
        )]);
        assert_eq!(resolve_outgoing_mentions(&state, "hi @alice"), "hi @alice");
    }

    #[test]
    fn leaves_already_encoded_token_untouched() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"alice".to_vec()))]);
        let token = encode_mention(member_id(&alice), "alice");
        assert_eq!(resolve_outgoing_mentions(&state, &token), token);
    }

    // --- render_mentions_raw (display path) ---

    #[test]
    fn render_uses_current_nickname_over_snapshot() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state =
            state_with_members(&[(alice.clone(), SealedBytes::public(b"NewName".to_vec()))]);
        let text = format!("hey {}", encode_mention(member_id(&alice), "OldName"));
        assert_eq!(render_mentions_raw(&state, &text), "hey @NewName");
    }

    #[test]
    fn render_falls_back_to_snapshot_for_unknown_member() {
        let ghost = SigningKey::from_bytes(&[9u8; 32]);
        let state = state_with_members(&[]); // ghost not present
        let text = format!("hey {}", encode_mention(member_id(&ghost), "Ghost"));
        assert_eq!(render_mentions_raw(&state, &text), "hey @Ghost");
    }

    #[test]
    fn message_display_text_renders_mentions() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);
        let msg = msg_with_text(format!("hi {}", encode_mention(member_id(&alice), "Alice")));
        // The full display path wraps render_mentions_raw.
        assert_eq!(message_display_text(&state, &msg), "hi @Alice");
    }

    // --- mentions (JSON `mentions`) ---

    fn owner_vk() -> VerifyingKey {
        SigningKey::from_bytes(&[0u8; 32]).verifying_key()
    }

    fn spans_of(state: &ChatRoomStateV1, text: &str) -> Vec<serde_json::Value> {
        let (_, rendered) = render_mentions_with_spans(state, text);
        mentions_json(state, &owner_vk(), &rendered)
    }

    /// Every span must cover exactly `@` plus the name the render produced, at
    /// the offsets the rendered string really has, and the string must equal
    /// what the plain renderer returns.
    fn assert_spans_cover_rendered_names(
        state: &ChatRoomStateV1,
        text: &str,
        expected_names: &[&str],
    ) {
        let (rendered, _) = render_mentions_with_spans(state, text);
        assert_eq!(rendered, render_mentions_raw(state, text));
        let spans = spans_of(state, text);
        assert_eq!(spans.len(), expected_names.len(), "{spans:?}");
        for (span, name) in spans.iter().zip(expected_names) {
            let start = span["start"].as_u64().unwrap() as usize;
            let end = span["end"].as_u64().unwrap() as usize;
            assert_eq!(&rendered[start..end], format!("@{name}"), "{span}");
        }
    }

    #[test]
    fn mention_spans_cover_the_rendered_names_with_multibyte_text() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let bob = SigningKey::from_bytes(&[2u8; 32]);
        let state = state_with_members(&[
            (
                alice.clone(),
                SealedBytes::public("Zo\u{eb} \u{1f600}".as_bytes().to_vec()),
            ),
            (bob.clone(), SealedBytes::public(b"Bob".to_vec())),
        ]);
        let text = format!(
            "\u{e9}t\u{e9} {} and {} then {}",
            encode_mention(member_id(&alice), "old"),
            encode_mention(member_id(&bob), "old"),
            encode_mention(member_id(&alice), "old"),
        );
        assert_spans_cover_rendered_names(
            &state,
            &text,
            &["Zo\u{eb} \u{1f600}", "Bob", "Zo\u{eb} \u{1f600}"],
        );
        let spans = spans_of(&state, &text);
        assert_eq!(spans[0]["member_id"], member_id(&alice).to_string());
        assert_eq!(spans[0]["name_source"], "nickname");
        assert_eq!(
            spans[0]["verifying_key"],
            bs58::encode(alice.verifying_key().as_bytes()).into_string()
        );
    }

    #[test]
    fn unresolved_members_report_the_snapshot_name_source() {
        let ghost = SigningKey::from_bytes(&[9u8; 32]);
        let state = state_with_members(&[]);
        let text = format!("hey {} bye", encode_mention(member_id(&ghost), "Ghost"));
        assert_spans_cover_rendered_names(&state, &text, &["Ghost"]);
        let spans = spans_of(&state, &text);
        assert_eq!(spans[0]["member_id"], member_id(&ghost).to_string());
        assert!(spans[0]["verifying_key"].is_null());
        assert_eq!(spans[0]["name_source"], "snapshot");
    }

    #[test]
    fn a_private_room_nickname_is_not_decrypted_so_the_snapshot_is_reported() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(
            alice.clone(),
            SealedBytes::private(vec![0xDE, 0xAD], [0u8; 12], 0, 5),
        )]);
        let text = format!("hi {}", encode_mention(member_id(&alice), "Snap"));
        assert_spans_cover_rendered_names(&state, &text, &["Snap"]);
        let spans = spans_of(&state, &text);
        assert_eq!(spans[0]["name_source"], "snapshot");
        assert_eq!(
            spans[0]["verifying_key"],
            bs58::encode(alice.verifying_key().as_bytes()).into_string(),
            "the member is known even though the nickname is not readable"
        );
    }

    #[test]
    fn short_and_legacy_references_resolve_the_same_way() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let ghost = SigningKey::from_bytes(&[9u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);
        let legacy = |sk: &SigningKey, name: &str| {
            format!(
                "@[{name}](rv:{})",
                river_core::mention::member_id_to_hex(member_id(sk))
            )
        };
        let short = spans_of(&state, &encode_mention(member_id(&alice), "old"));
        let long = spans_of(&state, &legacy(&alice, "old"));
        assert_eq!(short[0]["verifying_key"], long[0]["verifying_key"]);
        assert_eq!(short[0]["name_source"], long[0]["name_source"]);
        assert_eq!(long[0]["name_source"], "nickname");
        // A member who is not in the room: the legacy id still names a member,
        // the short label does not, and both render the snapshot.
        let long = spans_of(&state, &legacy(&ghost, "Ghost"));
        assert_eq!(long[0]["name_source"], "snapshot");
    }

    #[test]
    fn a_member_without_a_nickname_record_gets_the_same_key_for_both_reference_forms() {
        let carol = SigningKey::from_bytes(&[5u8; 32]);
        // A member of the room with no `member_info` record.
        let mut state =
            state_with_members(&[(carol.clone(), SealedBytes::public(b"Carol".to_vec()))]);
        state.member_info.member_info.clear();
        let legacy = format!(
            "@[Carol](rv:{})",
            river_core::mention::member_id_to_hex(member_id(&carol))
        );
        let short = spans_of(&state, &encode_mention(member_id(&carol), "Carol"));
        let long = spans_of(&state, &legacy);
        let expected = bs58::encode(carol.verifying_key().as_bytes()).into_string();
        assert_eq!(short[0]["verifying_key"], expected);
        assert_eq!(long[0]["verifying_key"], expected);
        assert_eq!(short[0]["name_source"], "snapshot");
        assert_eq!(long[0]["name_source"], "snapshot");
    }

    #[test]
    fn a_mention_of_the_room_owner() {
        let owner_sk = SigningKey::from_bytes(&[0u8; 32]);
        // With a public nickname record the owner's name is a nickname and the key
        // is the owner's, though the owner is never among `members`.
        let mut state =
            state_with_members(&[(owner_sk.clone(), SealedBytes::public(b"Owner".to_vec()))]);
        state.members.members.clear();
        let text = encode_mention(member_id(&owner_sk), "old");
        let spans = spans_of(&state, &text);
        assert_eq!(spans[0]["name_source"], "nickname");
        assert_eq!(
            spans[0]["verifying_key"],
            bs58::encode(owner_vk().as_bytes()).into_string()
        );
        // Without one, it is the snapshot, still with the owner's key.
        state.member_info.member_info.clear();
        let spans = spans_of(&state, &text);
        assert_eq!(spans[0]["name_source"], "snapshot");
        assert_eq!(
            spans[0]["verifying_key"],
            bs58::encode(owner_vk().as_bytes()).into_string()
        );
    }

    #[test]
    fn a_hostile_snapshot_is_reported_as_the_snapshot() {
        let ghost = SigningKey::from_bytes(&[9u8; 32]);
        let state = state_with_members(&[]);
        let hostile = format!("https://evil.example/{}\n![x](y)", "a".repeat(500));
        let text = format!("hi {}!", encode_mention(member_id(&ghost), &hostile));
        let spans = spans_of(&state, &text);
        assert_eq!(spans[0]["name_source"], "snapshot");
        let (rendered, _) = render_mentions_with_spans(&state, &text);
        let end = spans[0]["end"].as_u64().unwrap() as usize;
        assert_eq!(&rendered[end..], "!");
    }

    #[test]
    fn adjacent_tokens_malformed_tokens_and_typed_at_signs() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let bob = SigningKey::from_bytes(&[2u8; 32]);
        let state = state_with_members(&[
            (alice.clone(), SealedBytes::public(b"Alice".to_vec())),
            (bob.clone(), SealedBytes::public(b"Bob".to_vec())),
        ]);
        // Adjacent tokens.
        let text = format!(
            "{}{}",
            encode_mention(member_id(&alice), "a"),
            encode_mention(member_id(&bob), "b")
        );
        assert_spans_cover_rendered_names(&state, &text, &["Alice", "Bob"]);
        let spans = spans_of(&state, &text);
        assert_eq!(spans[0]["end"], spans[1]["start"]);
        // A malformed token stays plain text and reports nothing.
        assert!(spans_of(&state, "see @[Alice](rv:nothing and @[Bob").is_empty());
        // A typed `@Alice` beside a real token: only the token is a mention.
        let text = format!("@Alice and {}", encode_mention(member_id(&bob), "b"));
        assert_spans_cover_rendered_names(&state, &text, &["Bob"]);
        assert_eq!(spans_of(&state, &text)[0]["start"], 11);
    }

    #[test]
    fn mention_spans_follow_a_renamed_member_not_the_snapshot() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state =
            state_with_members(&[(alice.clone(), SealedBytes::public(b"NewName".to_vec()))]);
        let text = format!("{} hi", encode_mention(member_id(&alice), "OldName"));
        assert_spans_cover_rendered_names(&state, &text, &["NewName"]);
    }

    #[test]
    fn message_json_carries_mentions_and_an_empty_array_without_any() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);
        let msg = msg_with_text(format!("hi {}", encode_mention(member_id(&alice), "Alice")));
        let event = message_event_json(&state, &msg, &owner_vk(), false, &HashMap::new());
        assert_eq!(event["content"], "hi @Alice");
        // The current nickname equals the snapshot here; it is still a nickname.
        assert_eq!(event["mentions"][0]["name_source"], "nickname");
        assert_eq!(event["mentions"][0]["start"], 3);
        assert_eq!(event["mentions"][0]["end"], 9);
        let plain = message_event_json(
            &state,
            &msg_with_text("hello".into()),
            &owner_vk(),
            false,
            &HashMap::new(),
        );
        assert_eq!(plain["mentions"], json!([]));
        // The list path builds content and spans through the same function.
        let (content, mentions) =
            message_display_with_mentions(&state, &owner_vk(), &msg, &HashMap::new());
        assert_eq!(content, event["content"]);
        assert_eq!(serde_json::Value::Array(mentions), event["mentions"]);
    }

    // --- render_mentions_for_terminal_escaped (freenet/river#474) ---
    //
    // A mentioned member's nickname is exactly as attacker-controlled as the
    // message author's: any member can set it, and a message mentioning them
    // splices it into terminal output the same way the author's name does.
    // One attacker, no second party needed — set your own nickname to a
    // hostile payload and mention yourself.

    #[test]
    fn render_escaped_escapes_the_resolved_live_nickname() {
        let eve = SigningKey::from_bytes(&[3u8; 32]);
        let hostile = "\u{1b}[2J\rEve\u{7}";
        let state = state_with_members(&[(eve.clone(), SealedBytes::public(hostile.into()))]);
        let text = format!("hey {}", encode_mention(member_id(&eve), "OldName"));

        let unescaped = render_mentions_raw(&state, &text);
        assert_eq!(
            unescaped,
            format!("hey @{hostile}"),
            "sanity: the raw (JSON/persistence) path is unaffected by this fix"
        );

        let escaped = render_mentions_for_terminal_escaped(&state, &text);
        assert!(
            !escaped.contains('\u{1b}') && !escaped.contains('\r') && !escaped.contains('\u{7}'),
            "raw control bytes must not reach the terminal: {escaped:?}"
        );
        assert_eq!(
            escaped,
            format!("hey @{}", crate::deputies::escape_nickname_inline(hostile))
        );
    }

    /// The snapshot-fallback branch (unknown member, or a private-room
    /// nickname `render_mentions_raw` never decrypts) is JUST AS
    /// attacker-controlled as the resolved-live-nickname branch above: the
    /// token's `display_name` is whatever bytes sit between `[` and `]` in
    /// the wire token, which `try_parse_token_at` accepts with no charset
    /// restriction. The token is built BY HAND here, not via `encode_mention`
    /// — that helper's own `sanitize_name` strips control characters at
    /// AUTHORING time, which is exactly the gap: a hostile client (or a
    /// stdlib bump that changes the outgoing encoder) can put a raw token on
    /// the wire directly, and the PARSER must not depend on the encoder
    /// having been polite.
    #[test]
    fn render_escaped_escapes_the_snapshot_fallback_name_too() {
        let ghost = SigningKey::from_bytes(&[9u8; 32]); // not in room state
        let hostile = "\u{1b}[2J\rGhost\u{7}";
        let state = state_with_members(&[]);
        let text = format!(
            "hey @[{hostile}]({}{})",
            river_core::mention::REF_SCHEME,
            river_core::mention::member_id_to_short(member_id(&ghost))
        );

        let escaped = render_mentions_for_terminal_escaped(&state, &text);
        assert!(
            !escaped.contains('\u{1b}') && !escaped.contains('\r') && !escaped.contains('\u{7}'),
            "raw control bytes in the snapshot fallback must not reach the \
             terminal: {escaped:?}"
        );
        assert_eq!(
            escaped,
            format!("hey @{}", crate::deputies::escape_nickname_inline(hostile))
        );
    }

    /// End-to-end through the message-display helpers actually wired into
    /// `output_message` / `message list`: a message mentioning a member whose
    /// LIVE nickname is an ANSI/CR/bell payload must render escaped through
    /// `message_display_text_for_terminal` (the human path), while
    /// `message_display_text_with_secrets` (the JSON/persistence path) must
    /// stay byte-identical to the raw mention substitution — mirroring the
    /// author/JSON split this whole PR is built on.
    #[test]
    fn message_display_text_for_terminal_escapes_mentioned_nickname_json_stays_raw() {
        let eve = SigningKey::from_bytes(&[3u8; 32]);
        let hostile = "\u{1b}[2J\rEve\u{7}";
        let state = state_with_members(&[(eve.clone(), SealedBytes::public(hostile.into()))]);
        let msg = msg_with_text(format!("hi {}", encode_mention(member_id(&eve), "OldName")));

        let terminal = message_display_text_for_terminal(&state, &msg, &HashMap::new());
        assert!(
            !terminal.contains('\u{1b}') && !terminal.contains('\r') && !terminal.contains('\u{7}'),
            "raw control bytes must not reach the terminal: {terminal:?}"
        );

        let json_path = message_display_text_with_secrets(&state, &msg, &HashMap::new());
        assert_eq!(
            json_path,
            format!("hi @{hostile}"),
            "the JSON/persistence path must carry the raw mentioned nickname \
             byte-for-byte"
        );
    }

    /// A REPLY's preview goes through mention rendering too (it quotes
    /// another message's text), so the third injection site — the quoted
    /// message mentions the hostile-nicknamed member — must also be closed.
    /// `reply_prefix_display` (terminal) must escape it via
    /// `preview_for_terminal`; `reply_to_json` (JSON/bridge) must keep the
    /// raw `preview` byte-identical.
    #[test]
    fn reply_preview_escapes_mentioned_nickname_for_terminal_json_stays_raw() {
        let bob = SigningKey::from_bytes(&[4u8; 32]);
        let eve = SigningKey::from_bytes(&[3u8; 32]);
        let hostile = "\u{1b}[2J\rEve\u{7}";
        let mut state = state_with_members(&[(eve.clone(), SealedBytes::public(hostile.into()))]);
        let reply = reply_quoting(
            &mut state,
            &bob,
            &format!("see {}", encode_mention(member_id(&eve), "OldName")),
        );

        let ctx = reply_context_display(&state, &reply);
        let ReplyContextDisplay::Quote {
            preview,
            preview_for_terminal,
            ..
        } = &ctx
        else {
            panic!("expected a resolved quote, got {ctx:?}");
        };
        assert_eq!(
            preview,
            &format!("see @{hostile}"),
            "the JSON/persistence preview must carry the raw mentioned \
             nickname byte-for-byte"
        );

        let terminal = reply_prefix_display(&ctx);
        assert!(
            !terminal.contains('\u{1b}') && !terminal.contains('\r') && !terminal.contains('\u{7}'),
            "raw control bytes in a reply preview's mention must not reach \
             the terminal: {terminal:?}"
        );
        assert_eq!(
            preview_for_terminal,
            &format!("see @{}", crate::deputies::escape_nickname_inline(hostile))
        );
    }

    #[test]
    fn reply_context_display_renders_mention_in_preview() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);
        // A reply whose quoted message contains a mention token.
        let mut state = state;
        let quoted = format!("re: {}", encode_mention(member_id(&alice), "Alice"));
        let reply = reply_quoting(&mut state, &alice, &quoted);
        let (_, rendered) = expect_quote(reply_context_display(&state, &reply));
        assert!(
            rendered.contains("@Alice"),
            "mention rendered in preview: {rendered}"
        );
        assert!(!rendered.contains("rv:"), "no raw token syntax: {rendered}");
    }

    #[test]
    fn reply_json_includes_verified_target_identity() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let mut state =
            state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);
        let reply = reply_quoting(&mut state, &alice, "the verified target");
        let target = state
            .recent_messages
            .messages
            .last()
            .expect("reply_quoting inserts the target");
        let expected_message_id = target.id().0 .0.to_string();
        let expected_author_id = target.message.author.to_string();

        let json = reply_to_json(&reply_context_display(&state, &reply))
            .expect("resolved reply should have JSON context");
        assert_eq!(json["message_id"], expected_message_id);
        assert_eq!(json["author_id"], expected_author_id);
        assert_eq!(json["author"], "Alice");
        assert_eq!(json["preview"], "the verified target");
    }

    #[test]
    fn reply_context_display_does_not_slice_a_boundary_mention_token() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);
        // Pad so the raw token would straddle the 50-char display cutoff; the
        // token must be resolved before truncation, never sliced into raw syntax.
        let mut state = state;
        let quoted = format!(
            "{}{}",
            "x".repeat(45),
            encode_mention(member_id(&alice), "Alice")
        );
        let reply = reply_quoting(&mut state, &alice, &quoted);
        let (_, rendered) = expect_quote(reply_context_display(&state, &reply));
        assert!(
            !rendered.contains("rv:") && !rendered.contains("@["),
            "no raw/partial token in boundary preview: {rendered}"
        );
    }

    /// The display path (which feeds both the `riverctl message list --format
    /// json` and the monitor-stream JSON `reply_to.preview`) appends the
    /// truncation marker when it clips, and omits it when the preview fits.
    /// Pins the requested behaviour: a cut quoted message is visibly marked,
    /// rather than silently ending mid-word. freenet/river XMPP-bridge request.
    #[test]
    fn reply_context_display_marks_truncation() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);
        let mut state = state;

        // Long quoted message (no mention tokens) → clipped + marked.
        let long = "y".repeat(120);
        let long_reply = reply_quoting(&mut state, &alice, &long);
        let (_, clipped) = expect_quote(reply_context_display(&state, &long_reply));
        assert!(
            clipped.ends_with("..."),
            "long preview is marked as truncated: {clipped}"
        );
        assert_eq!(clipped.chars().count(), 53, "50 content chars + ellipsis");

        // Short quoted message → shown verbatim, no marker.
        let short_reply = reply_quoting(&mut state, &alice, "short");
        let (_, whole) = expect_quote(reply_context_display(&state, &short_reply));
        assert_eq!(whole, "short");
    }

    /// The CLI must not keep a banned member's text alive either. Banning
    /// purges their messages, so the replier-authored snapshot in
    /// `ReplyContentV1` becomes the last surviving copy — and `riverctl`'s JSON
    /// output feeds bridges, which would republish it.
    #[test]
    fn quoted_text_is_dropped_once_the_quoted_message_is_gone() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let mut state =
            state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);
        let reply = reply_quoting(&mut state, &alice, "abusive message");

        // While Alice's message is present the quote renders — so the
        // assertion below is about the purge, not a dead fixture.
        let (author, preview) = expect_quote(reply_context_display(&state, &reply));
        assert_eq!(author, "Alice");
        assert_eq!(preview, "abusive message");

        // Ban: `post_apply_cleanup` drops Alice's messages and her member_info.
        state
            .recent_messages
            .messages
            .retain(|m| m.message.author != MemberId::from(&alice.verifying_key()));
        state.member_info.member_info.clear();

        assert_eq!(
            reply_context_display(&state, &reply),
            ReplyContextDisplay::Unavailable,
            "neither the snapshot text nor the snapshot author name may be \
             rendered once the quoted message is gone"
        );
    }

    /// riverctl must refuse the same target classes the UI refuses, or a bridge
    /// reading `reply_to.preview` republishes what the UI declined to show.
    /// Each case is asserted against a state where the quote WOULD otherwise
    /// resolve, so it isolates the refusal.
    #[test]
    fn unquotable_targets_are_reported_unavailable() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let base = state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);

        // Soft-deleted target.
        let mut state = base.clone();
        let reply = reply_quoting(&mut state, &alice, "regrettable");
        let target_id = state.recent_messages.messages[0].id();
        assert!(matches!(
            reply_context_display(&state, &reply),
            ReplyContextDisplay::Quote { .. }
        ));
        state
            .recent_messages
            .actions_state
            .deleted
            .insert(target_id.clone());
        assert_eq!(
            reply_context_display(&state, &reply),
            ReplyContextDisplay::Unavailable,
            "a deleted target must not be quoted"
        );

        // Action and event targets: present in `messages`, never rendered as
        // rows, so quoting one emits machine copy ("[Reaction 👍 to …]",
        // "joined the room") as if it were the author's words.
        for body in [
            RoomMessageBody::reaction(target_id, "\u{1f44d}".to_string()),
            RoomMessageBody::join_event(),
        ] {
            let mut state = base.clone();
            let non_message = AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: MemberId::from(&alice.verifying_key()),
                    author: MemberId::from(&alice.verifying_key()),
                    content: body,
                    time: SystemTime::UNIX_EPOCH.into(),
                },
                &alice,
            );
            let sender = SigningKey::from_bytes(&[200u8; 32]);
            let reply = AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: MemberId::from(&sender.verifying_key()),
                    author: MemberId::from(&sender.verifying_key()),
                    content: RoomMessageBody::reply(
                        "quoting a non-message".to_string(),
                        non_message.id(),
                        "SNAPSHOT AUTHOR MUST NOT RENDER".to_string(),
                        "SNAPSHOT PREVIEW MUST NOT RENDER".to_string(),
                    ),
                    time: SystemTime::UNIX_EPOCH.into(),
                },
                &sender,
            );
            let non_message_id = non_message.id();
            state.recent_messages.messages.push(non_message);
            state.recent_messages.messages.push(reply.clone());
            // Give the target an EDIT, or the filter is untestable: resolution
            // would already fail for lack of body text, so deleting the filter
            // would keep this green. `effective_text` reads `edited_content`
            // before any content-type decode, and an event IS editable by its
            // author — post a join event, edit it to arbitrary text, quote it.
            state
                .recent_messages
                .actions_state
                .edited_content
                .insert(non_message_id, "attacker-chosen text".to_string());
            assert_eq!(
                reply_context_display(&state, &reply),
                ReplyContextDisplay::Unavailable,
                "an action/event target must not be quoted"
            );
        }
    }

    /// riverctl must reach the same verdict as the UI for a PUBLIC reply
    /// quoting a PRIVATE target — reachable because the composer falls back to
    /// sending a reply publicly when the room secret is missing. Mirrors the
    /// UI's `public_reply_to_undecryptable_private_target`.
    #[test]
    fn public_reply_to_undecryptable_private_target() {
        use river_core::room_state::content::{
            TextContentV1, CONTENT_TYPE_TEXT, TEXT_CONTENT_VERSION,
        };

        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let sender = SigningKey::from_bytes(&[200u8; 32]);
        let mut state =
            state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);

        let secret = [8u8; 32];
        let (ciphertext, nonce) = river_core::ecies::encrypt_with_symmetric_key(
            &secret,
            &TextContentV1::new("sealed target".to_string()).encode(),
        );
        let target = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId::from(&sender.verifying_key()),
                author: member_id(&alice),
                content: RoomMessageBody::private(
                    CONTENT_TYPE_TEXT,
                    TEXT_CONTENT_VERSION,
                    ciphertext,
                    nonce,
                    3,
                ),
                time: SystemTime::UNIX_EPOCH.into(),
            },
            &alice,
        );
        let reply = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId::from(&sender.verifying_key()),
                author: member_id(&sender),
                content: RoomMessageBody::reply(
                    "public reply".to_string(),
                    target.id(),
                    "SNAPSHOT AUTHOR MUST NOT RENDER".to_string(),
                    "SNAPSHOT PREVIEW MUST NOT RENDER".to_string(),
                ),
                time: SystemTime::UNIX_EPOCH.into(),
            },
            &sender,
        );
        state.recent_messages.messages.push(target);
        state.recent_messages.messages.push(reply.clone());

        assert_eq!(
            expect_quote(reply_context_display_with_secrets(
                &state,
                &reply,
                &HashMap::from([(3u32, secret)])
            ))
            .1,
            "sealed target"
        );
        assert_eq!(
            reply_context_display_with_secrets(&state, &reply, &HashMap::from([(4u32, [1u8; 32])])),
            ReplyContextDisplay::Unavailable,
            "rotated past the target's version is genuinely unavailable"
        );
        assert_eq!(
            reply_context_display(&state, &reply),
            ReplyContextDisplay::NotAReply,
            "holding no secrets at all must match the UI, which renders no strip"
        );
    }

    /// An undecodable PUBLIC reply body. Any member can post one, and it IS a
    /// reply, so both clients must report it unavailable rather than dropping
    /// it silently. Before this it returned `NotAReply` here and `Unavailable`
    /// in the UI.
    #[test]
    fn undecodable_public_reply_reports_unavailable() {
        use river_core::room_state::content::{CONTENT_TYPE_REPLY, REPLY_CONTENT_VERSION};

        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let state = state_with_members(&[(alice.clone(), SealedBytes::public(b"Alice".to_vec()))]);
        let sender = SigningKey::from_bytes(&[200u8; 32]);
        let reply = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId::from(&sender.verifying_key()),
                author: member_id(&sender),
                content: RoomMessageBody::public_raw(
                    CONTENT_TYPE_REPLY,
                    REPLY_CONTENT_VERSION,
                    vec![0xff, 0x00, 0xff],
                ),
                time: SystemTime::UNIX_EPOCH.into(),
            },
            &sender,
        );

        assert_eq!(
            reply_context_display(&state, &reply),
            ReplyContextDisplay::Unavailable
        );
    }

    /// The two emit sites (the `message list` backfill and the `monitor`
    /// stream) must map `ReplyContextDisplay` the same way. Both go through
    /// these helpers; this pins the mapping itself.
    #[test]
    fn unverifiable_quotes_are_omitted_from_json_and_neutral_in_text() {
        let quote = ReplyContextDisplay::Quote {
            author: "Alice".to_string(),
            author_id: "ALICE123".to_string(),
            message_id: "42".to_string(),
            preview: "hello".to_string(),
            preview_for_terminal: "hello".to_string(),
        };
        // Escaped and quoted for the terminal (freenet/river#474) — see
        // `display_nickname`. The JSON author below stays the bare string.
        assert_eq!(reply_prefix_display(&quote), "[reply to \"Alice\": hello] ");
        assert_eq!(
            reply_to_json(&quote),
            Some(json!({
                "author": "Alice",
                "author_id": "ALICE123",
                "message_id": "42",
                "preview": "hello",
            }))
        );

        // Never a snapshot, and never a shape a bridge has not seen before.
        assert_eq!(
            reply_prefix_display(&ReplyContextDisplay::Unavailable),
            "[reply to an unavailable message] "
        );
        assert_eq!(reply_to_json(&ReplyContextDisplay::Unavailable), None);

        assert_eq!(reply_prefix_display(&ReplyContextDisplay::NotAReply), "");
        assert_eq!(reply_to_json(&ReplyContextDisplay::NotAReply), None);
    }

    /// A member's nickname is attacker-controlled — any room member sets
    /// their own — so a nickname carrying ANSI escapes, a bare CR, or a bell
    /// must not reach the terminal unescaped (freenet/river#474): unescaped,
    /// it can rewrite prior terminal output, hide/replace text via `\r`, or
    /// beep. `reply_prefix_display` (the terminal path) must render it
    /// escaped, while `reply_to_json` (the JSON/bridge path, and the same
    /// value persisted into `ReplyContentV1`) must carry the BYTE-IDENTICAL
    /// raw value: JSON's own string escaping already makes it safe there, and
    /// escaping it a second time would corrupt the data for any consumer.
    #[test]
    fn reply_author_ansi_escapes_are_escaped_for_terminal_and_raw_in_json() {
        let hostile = "\u{1b}[2J\rEve\u{7}";
        let quote = ReplyContextDisplay::Quote {
            author: hostile.to_string(),
            author_id: "EVE123".to_string(),
            message_id: "1".to_string(),
            preview: "hi".to_string(),
            preview_for_terminal: "hi".to_string(),
        };

        let text = reply_prefix_display(&quote);
        assert!(
            !text.contains('\u{1b}') && !text.contains('\r') && !text.contains('\u{7}'),
            "raw control bytes must not reach the terminal: {text:?}"
        );
        assert_eq!(
            text,
            format!(
                "[reply to {}: hi] ",
                crate::deputies::display_nickname(hostile)
            )
        );

        let json = reply_to_json(&quote).unwrap();
        assert_eq!(
            json["author"], hostile,
            "the JSON path must carry the raw nickname byte-for-byte"
        );
    }
}

#[cfg(test)]
mod authorize_send_tests {
    use super::{authorize_send, room_has_member_key};
    use ed25519_dalek::SigningKey;
    use freenet_scaffold::ComposableState;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::{
        AuthorizedMember, Member, MemberId, MembersDelta, MembersV1,
    };
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    /// A room owned by `owner_sk`, with every key in `members` added as a
    /// regular member. The owner is deliberately NOT pushed into
    /// `members.members` — see `contract_rejects_an_owner_entry_in_members`.
    fn room(owner_sk: &SigningKey, members: &[&SigningKey]) -> ChatRoomStateV1 {
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let mut state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: owner_id,
                    ..Default::default()
                },
                owner_sk,
            ),
            ..Default::default()
        };
        for member_sk in members {
            state.members.members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: owner_id,
                    member_vk: member_sk.verifying_key(),
                },
                owner_sk,
            ));
        }
        state
    }

    /// A non-empty rejoin delta, standing in for what `build_rejoin_delta`
    /// returns when it finds stored membership credentials.
    fn rejoin(owner_sk: &SigningKey, member_sk: &SigningKey) -> MembersDelta {
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        MembersDelta::new(vec![AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: member_sk.verifying_key(),
            },
            owner_sk,
        )])
    }

    /// freenet/river#441: `riverctl message send --signing-key <owner-key>`
    /// rejected the room's OWN owner with "not a current member", telling them
    /// to go accept an invitation to their own room.
    ///
    /// This is the reproduction. It is not a contrived state: the owner is
    /// STRUCTURALLY absent from `members.members` (pinned by
    /// `contract_rejects_an_owner_entry_in_members` below), and
    /// `build_rejoin_delta` early-returns `None` for the owner ("Owner doesn't
    /// need to re-add"), so BOTH halves of the old guard were satisfied and the
    /// owner was rejected on every send.
    #[test]
    fn owner_may_send_although_members_list_never_lists_them() {
        let owner = key(1);
        let member = key(2);
        let state = room(&owner, &[&member]);
        let owner_vk = owner.verifying_key();

        assert!(
            !state
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == owner_vk),
            "fixture precondition: the owner must NOT be in members.members — \
             that absence is the bug's cause, so a fixture that listed the \
             owner would make this test vacuous"
        );

        // `None` rejoin delta: exactly what `build_rejoin_delta` returns for
        // the owner. Before the fix this combination was the rejection.
        assert!(
            authorize_send(&state, &owner_vk, &owner_vk, None).is_ok(),
            "the room owner must be allowed to send with their own key"
        );
    }

    /// End-to-end companion to the reproduction above: passing the guard is
    /// only half the fix — the owner's delta must also SURVIVE the contract.
    ///
    /// This builds the delta exactly as `send_message_with_key` does for an
    /// owner (`members: None`, `member_info: None`, because `build_rejoin_delta`
    /// returns `(None, None)` for them) and applies it, asserting the message
    /// actually lands in `recent_messages`. `MessagesV1::apply_delta` retains a
    /// message only when its author is a listed member OR the owner, so without
    /// that owner arm this would silently drop the message and the guard fix
    /// alone would have shipped a send that reports success and delivers
    /// nothing.
    #[test]
    fn owners_message_survives_apply_delta_with_no_membership_delta() {
        use freenet_scaffold::ComposableState as _;
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1};
        use river_core::room_state::ChatRoomStateV1Delta;

        let owner = key(1);
        let owner_vk = owner.verifying_key();
        let mut state = room(&owner, &[&key(2)]);
        let params = ChatRoomParametersV1 { owner: owner_vk };

        let content = crate::private_room::build_message_body(
            &state,
            &owner.verifying_key(),
            &owner,
            &std::collections::HashMap::new(),
            "hello from the owner".to_string(),
        )
        .expect("a public room needs no secret");

        let auth_message = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId::from(owner_vk),
                author: super::author_member_id(&owner),
                content,
                time: std::time::SystemTime::now().into(),
            },
            &owner,
        );
        let message_id = auth_message.id();

        // Exactly the shape `send_message_with_key` sends for the owner.
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![auth_message]),
            members: None,
            member_info: None,
            ..Default::default()
        };

        state
            .apply_delta(&state.clone(), &params, &Some(delta))
            .expect("the owner's message delta must apply cleanly");

        assert!(
            state
                .recent_messages
                .messages
                .iter()
                .any(|m| m.id() == message_id),
            "the owner's message must survive apply_delta's author retain — \
             the guard fix is worthless if the contract then drops the message"
        );
    }

    /// The invariant that makes #441 structural rather than incidental: the
    /// contract REFUSES a members list containing the owner, so "scan
    /// members.members" can never be a complete membership test. If this ever
    /// starts passing, the owner could be listed and the special case above
    /// would deserve a rethink.
    #[test]
    fn contract_rejects_an_owner_entry_in_members() {
        let owner = key(1);
        let owner_vk = owner.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let state = room(&owner, &[]);
        let params = ChatRoomParametersV1 { owner: owner_vk };

        let with_owner = MembersV1 {
            members: vec![AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: owner_id,
                    member_vk: owner_vk,
                },
                &owner,
            )],
        };

        let err = with_owner
            .verify(&state, &params)
            .expect_err("the contract must refuse an owner entry in members.members");
        assert!(
            err.contains("Owner should not be included"),
            "unexpected rejection reason: {err}"
        );
    }

    /// Every path that sends a room message (text, reply, edit, delete,
    /// reactions, the join event of an accepted invitation) refuses a banned sender and does not report as sent a
    /// message its local apply drops. Pinned by source, since each path is an
    /// async network method.
    #[test]
    fn every_message_send_path_refuses_banned_senders_and_dropped_messages() {
        let production = production_source(include_str!("api.rs"));
        let code = strip_comment_lines(&production.source);
        for signature in [
            "pub async fn send_message_with_key(",
            "pub async fn send_message(",
            "pub async fn send_reply(",
            "pub async fn edit_message(",
            "pub async fn delete_message(",
            "pub async fn add_reaction(",
            "pub async fn remove_reaction(",
            "pub async fn accept_invitation_struct(",
        ] {
            let body = method_body(&code, signature)
                .unwrap_or_else(|| panic!("{signature} is missing from the scanned source"));
            if signature != "pub async fn send_message_with_key(" {
                assert!(
                    body.contains("refuse_banned_sender("),
                    "{signature} does not refuse a banned sender"
                );
            }
            assert!(
                body.contains("refuse_if_dropped("),
                "{signature} does not check that its local apply kept the message"
            );
        }
    }

    /// A refused invitation accept stores nothing: `accept_invitation_struct`
    /// runs every refusal (banned invitee, failed local apply, dropped join
    /// event) before its first storage write, so a retry is not caught by the
    /// re-accept guard. Pinned by source order, since the method needs a node;
    /// the refusal itself is `a_banned_invitee_is_refused_before_accepting`.
    #[test]
    fn a_refused_accept_stores_nothing() {
        let production = production_source(include_str!("api.rs"));
        let code = strip_comment_lines(&production.source);
        let body = method_body(&code, "pub async fn accept_invitation_struct(")
            .expect("accept_invitation_struct is missing from the scanned source");
        let first_write = [
            "self.storage.add_room_with_invitation_secrets(",
            ".store_authorized_member(",
            ".update_self_nickname(",
            ".update_room_state(",
        ]
        .iter()
        .map(|w| {
            body.find(w)
                .unwrap_or_else(|| panic!("accept_invitation_struct no longer calls {w}"))
        })
        .min()
        .unwrap();
        for refusal in [
            "refuse_banned_sender(",
            ".apply_delta(",
            "refuse_if_dropped(",
        ] {
            let at = body
                .find(refusal)
                .unwrap_or_else(|| panic!("accept_invitation_struct no longer calls {refusal}"));
            assert!(
                at < first_write,
                "{refusal} must run before accept_invitation_struct stores anything"
            );
        }
    }

    /// A nickname change that is refused, fails to send or is rejected by the
    /// node stores nothing. Pinned by source order, since the method needs a
    /// node.
    #[test]
    fn a_failed_nickname_change_stores_nothing() {
        let production = production_source(include_str!("api.rs"));
        let code = strip_comment_lines(&production.source);
        let body = method_body(&code, "pub async fn set_nickname(")
            .expect("set_nickname is missing from the scanned source");
        let at = |what: &str| {
            body.find(what)
                .unwrap_or_else(|| panic!("set_nickname no longer calls {what}"))
        };
        let confirmed = at("await_update_response(&mut web_api, &contract_key).await?;");
        // The whole call, so that neither its result nor the rejoin is dropped.
        let squashed: String = body.split_whitespace().collect();
        let refusal = squashed
            .find(
                "authorize_send(&room_state,room_owner_key,&signing_key.verifying_key(),\
                 members_delta.as_ref(),)?;",
            )
            .expect("set_nickname must refuse a signer the room would skip");
        assert!(refusal < squashed.find(".send(client_request)").unwrap());
        assert!(
            squashed.contains("&signing_key,authorized_member_info,members_delta,)?;"),
            "set_nickname must hand the rejoin to own_record_update, or a pruned member \
             cannot change their nickname"
        );
        for write in [".update_room_state(", ".update_self_nickname("] {
            assert!(
                confirmed < at(write),
                "set_nickname must not call {write} before the node accepts the change"
            );
        }
    }

    /// A deputy change keeps a present member in the room, and still reaches
    /// the record the room kept for a pruned one, who has no rejoin here and
    /// would be refused by `own_record_update`. Pinned by source, since the
    /// method needs a node.
    #[test]
    fn a_deputy_change_keeps_a_present_member_in_the_room() {
        let production = production_source(include_str!("api.rs"));
        let code = strip_comment_lines(&production.source);
        let body: String = method_body(&code, "async fn update_own_deputies(")
            .expect("update_own_deputies is missing from the scanned source")
            .split_whitespace()
            .collect();
        assert!(body.contains(
            "ifroom_has_member_key(&room_state,room_owner_key,&self_vk){own_record_update("
        ));
        assert!(body.contains("}else{ChatRoomStateV1Delta{member_info:"));
    }

    /// An invitee the room already bans is refused at accept, with the
    /// reason, before anything is stored or sent.
    #[test]
    fn a_banned_invitee_is_refused_before_accepting() {
        use river_core::room_state::ban::{AuthorizedUserBan, BansV1, UserBan};
        let owner = key(1);
        let invitee = key(2);
        let owner_vk = owner.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let mut state = room(&owner, &[]);
        state.configuration.configuration.max_user_bans = 10;
        state.bans = BansV1(vec![AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: std::time::SystemTime::UNIX_EPOCH.into(),
                banned_user: MemberId::from(&invitee.verifying_key()),
            },
            owner_id,
            &owner,
        )]);
        let err = super::refuse_banned_sender(&state, &owner_vk, &invitee.verifying_key())
            .expect_err("a banned invitee must be refused");
        assert!(err.to_string().contains("banned"), "{err}");
        assert!(
            super::refuse_banned_sender(&room(&owner, &[]), &owner_vk, &invitee.verifying_key())
                .is_ok(),
            "an invitee nobody banned is not refused"
        );
    }

    #[test]
    fn a_grant_by_a_member_held_as_ban_evidence_does_not_count_as_deputy() {
        let owner = key(1);
        let appointer = key(2);
        let deputy = key(3);
        let mut state = room(&owner, &[&appointer, &deputy]);
        let mut info =
            MemberInfo::new_public(MemberId::from(&appointer.verifying_key()), 1, "a".into());
        info.deputies = vec![MemberId::from(&deputy.verifying_key())];
        state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(info, &appointer));
        let owner_id = MemberId::from(&owner.verifying_key());
        let deputy_id = MemberId::from(&deputy.verifying_key());
        assert!(super::is_deputy_of_a_present_appointer(
            &state, owner_id, deputy_id
        ));
        // The appointer leaves `members` and is kept as ban evidence.
        let appointer_id = MemberId::from(&appointer.verifying_key());
        let record = state
            .members
            .members
            .iter()
            .find(|m| m.member.id() == appointer_id)
            .cloned()
            .unwrap();
        state
            .members
            .members
            .retain(|m| m.member.id() != appointer_id);
        state.ban_evidence.members.push(record);
        assert!(!super::is_deputy_of_a_present_appointer(
            &state, owner_id, deputy_id
        ));
    }

    /// Name resolution for `ban`, `set-deputy` / `revoke-deputy` and outgoing
    /// mentions reads only the owner's and present members' `member_info`.
    #[test]
    fn name_resolution_reads_only_present_members() {
        let production = production_source(include_str!("api.rs"));
        let code = strip_comment_lines(&production.source);
        for signature in [
            "fn ban_preflight(",
            "async fn update_own_deputies(",
            "pub(crate) fn resolve_outgoing_mentions(",
        ] {
            let body = method_body(&code, signature)
                .unwrap_or_else(|| panic!("{signature} is missing from the scanned source"));
            assert!(
                body.contains("member_infos_of_present_members("),
                "{signature} does not filter to present members"
            );
            assert!(
                !body.contains("&room_state.member_info.member_info"),
                "{signature} reads every member_info record"
            );
        }
    }

    #[test]
    fn a_dropped_message_is_refused() {
        let owner = key(1);
        let state = room(&owner, &[]);
        let message = river_core::room_state::message::AuthorizedMessageV1::new(
            river_core::room_state::message::MessageV1 {
                room_owner: MemberId::from(&owner.verifying_key()),
                author: MemberId::from(&owner.verifying_key()),
                content: river_core::room_state::message::RoomMessageBody::public("hi".into()),
                time: std::time::SystemTime::UNIX_EPOCH.into(),
            },
            &owner,
        );
        assert!(super::refuse_if_dropped(&state, &message.id()).is_err());
        let mut kept = state.clone();
        kept.recent_messages.messages.push(message.clone());
        assert!(super::refuse_if_dropped(&kept, &message.id()).is_ok());
    }

    /// freenet/river#702: a banned member is refused with the reason, even
    /// with stored rejoin credentials, instead of sending a message the room
    /// contract drops. Covers both a member still listed (the ban has not been
    /// applied to this copy yet) and one already removed, whose record the
    /// room keeps as ban evidence.
    #[test]
    fn banned_member_is_refused_with_the_reason() {
        use river_core::room_state::ban::{AuthorizedUserBan, BansV1, UserBan};
        let owner = key(1);
        let member = key(2);
        let owner_vk = owner.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let mut state = room(&owner, &[&member]);
        state.configuration.configuration.max_user_bans = 10;
        state.bans = BansV1(vec![AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: std::time::SystemTime::UNIX_EPOCH.into(),
                banned_user: MemberId::from(&member.verifying_key()),
            },
            owner_id,
            &owner,
        )]);
        let rejoin = MembersDelta::new(state.members.members.clone());
        for (label, state) in [
            ("listed", state.clone()),
            ("removed", {
                let mut s = state.clone();
                s.post_apply_cleanup(&ChatRoomParametersV1 { owner: owner_vk })
                    .unwrap();
                s
            }),
        ] {
            let err = authorize_send(&state, &owner_vk, &member.verifying_key(), Some(&rejoin))
                .expect_err("a banned member must be refused");
            assert!(err.to_string().contains("banned"), "{label}: {err}");
        }
    }

    /// The ordinary case must keep working: a listed member sends with no
    /// rejoin delta.
    #[test]
    fn listed_member_may_send() {
        let owner = key(1);
        let member = key(2);
        let state = room(&owner, &[&member]);
        assert!(authorize_send(
            &state,
            &owner.verifying_key(),
            &member.verifying_key(),
            None
        )
        .is_ok());
    }

    /// The guard still does its job: a key that is neither the owner nor a
    /// listed member, with no stored rejoin credentials, is refused.
    #[test]
    fn stranger_without_rejoin_credentials_is_rejected() {
        let owner = key(1);
        let member = key(2);
        let stranger = key(3);
        let state = room(&owner, &[&member]);

        let err = authorize_send(
            &state,
            &owner.verifying_key(),
            &stranger.verifying_key(),
            None,
        )
        .expect_err("a non-member with no rejoin credentials must be refused");
        assert!(
            err.to_string().contains("not a current member"),
            "unexpected error: {err}"
        );
    }

    /// The pruned-member rejoin path (the guard's original purpose) is
    /// untouched: a non-listed sender WITH stored credentials may send, because
    /// the delta re-adds them atomically.
    #[test]
    fn pruned_member_with_rejoin_credentials_may_send() {
        let owner = key(1);
        let pruned = key(4);
        let state = room(&owner, &[]);
        let delta = rejoin(&owner, &pruned);

        assert!(authorize_send(
            &state,
            &owner.verifying_key(),
            &pruned.verifying_key(),
            Some(&delta)
        )
        .is_ok());
    }

    /// SECURITY. The owner exemption is granted ONLY on full 32-byte
    /// `VerifyingKey` equality against the room's own owner key — which the
    /// contract key commits to (`owner_vk_to_contract_key` hashes
    /// `ChatRoomParametersV1 { owner }`), and which the caller can only match by
    /// holding the corresponding private key.
    ///
    /// It must NOT be reachable through anything an attacker can put in the
    /// room STATE, which arrives from the network and is therefore untrusted:
    /// no member entry, member_info record, or forged entry claiming the
    /// owner's key may promote a non-owner signer. This test stuffs the state
    /// with exactly those and asserts every non-owner key is still refused.
    #[test]
    fn owner_exemption_is_not_reachable_from_attacker_controlled_state() {
        let owner = key(1);
        let attacker = key(5);
        let owner_vk = owner.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let attacker_vk = attacker.verifying_key();

        let mut state = room(&owner, &[]);

        // A members entry carrying the OWNER's key, put there by the attacker.
        // `MembersV1::verify` rejects such an entry, but the CLI applies its
        // guard to network state BEFORE any such check, so the guard must not
        // depend on the state having been validated.
        state.members.members.push(AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: MemberId::from(&attacker_vk),
                member_vk: owner_vk,
            },
            &attacker,
        ));
        // A forged member_info claiming the owner's member id.
        state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo::new_public(owner_id, 99, "owner".to_string()),
                &attacker,
            ));

        assert!(
            authorize_send(&state, &owner_vk, &attacker_vk, None).is_err(),
            "state contents must never promote a non-owner signer to owner"
        );

        // Nor may any other key: only the exact owner key passes the exemption.
        for seed in 6u8..40 {
            let other = key(seed);
            let other_vk = other.verifying_key();
            assert_ne!(other_vk, owner_vk, "seed {seed} collided with the owner");
            assert!(
                authorize_send(&state, &owner_vk, &other_vk, None).is_err(),
                "seed {seed} must not be treated as the owner"
            );
            assert!(
                !room_has_member_key(&state, &owner_vk, &other_vk),
                "seed {seed} is neither owner nor a listed member"
            );
        }
    }

    /// The predicate itself, independent of the rejoin-delta escape hatch.
    #[test]
    fn room_has_member_key_counts_the_owner_and_listed_members_only() {
        let owner = key(1);
        let member = key(2);
        let stranger = key(3);
        let state = room(&owner, &[&member]);
        let owner_vk = owner.verifying_key();

        assert!(room_has_member_key(&state, &owner_vk, &owner_vk));
        assert!(room_has_member_key(
            &state,
            &owner_vk,
            &member.verifying_key()
        ));
        assert!(!room_has_member_key(
            &state,
            &owner_vk,
            &stranger.verifying_key()
        ));
    }

    // ---------------------------------------------------------------
    // Source pins for the #441 guard.
    //
    // Expressed as pure functions over source text so the pins can themselves
    // be TESTED: the `pin_catches_*` cases below feed deliberately-mutated
    // source through `membership_guard_violations` and assert it objects.
    //
    // Every check here is a TRIPWIRE for the shapes we have actually seen, not
    // a proof of absence. Three rounds of review have each found a way past an
    // earlier version, so treat a green pin as "no known-bad shape present",
    // never as "the guard is definitely intact":
    //   round 1: needle stopped at a comma, so `let _ = authorize_send(..)`
    //            (authorization discarded) and `authorize_send(.., None)`
    //            (rejoin path broken) both passed.
    //   round 2: count matched only `member_vk ==`, missing the equally
    //            owner-blind `.id() ==` idiom.
    //   round 3: a COMMENTED-OUT call still satisfied the needle; the needle
    //            searched the whole file rather than the send path; and a
    //            `#[cfg(test)]` on a non-braced item made the stripper eat
    //            live code, silently ending production coverage.
    // ---------------------------------------------------------------

    /// Production source, plus any structural problems found while separating
    /// it from test code.
    pub(super) struct Production {
        pub(super) source: String,
        pub(super) problems: Vec<String>,
    }

    /// `src` with every `#[cfg(test)]` item removed, so a source pin scans
    /// production code only.
    ///
    /// Two things this has to get right, both learned the hard way:
    ///
    /// 1. **The item kind must be determined, not assumed.** `#[cfg(test)]`
    ///    guards braced items (`mod x {`, `fn x() {`) and non-braced ones
    ///    (`use ...;`, `const ...;`, `mod x;`) alike. An earlier version
    ///    skipped unconditionally to the next column-0 `}`, which swallowed
    ///    every line between a `#[cfg(test)] use ...;` and the end of the NEXT
    ///    braced item. A whole owner-blind helper planted in that window went
    ///    undetected with the full suite green.
    ///
    /// 2. **String literals and comments must be skipped.** The same earlier
    ///    version scanned line-wise for a `}` at column 0, and its stated
    ///    justification — that brace matching would desynchronise on this
    ///    file's 43 raw strings — was disproved by review, which produced a
    ///    raw-string-aware matcher with byte-identical output. It was then
    ///    disproved the other way too: a test in this very module embeds Rust
    ///    source containing a column-0 `}` inside a string literal, and the
    ///    line-wise scan read it as the module's closing brace and stopped
    ///    stripping there, spilling test code into the production scan. Line
    ///    scanning was never the safer option; it just had a different bug.
    ///
    /// So: lex past comments, normal strings, raw strings and char literals,
    /// tracking `{}`/`[]`/`()` depth, and end the item at its matching `}` or
    /// its top-level `;`.
    pub(super) fn production_source(src: &str) -> Production {
        let mut out = String::new();
        let mut problems = Vec::new();
        let mut rest = src;
        while let Some(at) = rest.find("#[cfg(test)]") {
            out.push_str(&rest[..at]);
            let after = &rest[at + "#[cfg(test)]".len()..];
            match end_of_item(after) {
                Some(end) => rest = &after[end..],
                None => {
                    problems.push(
                        "a `#[cfg(test)]` item has no discernible end (unbalanced \
                         braces, or an unterminated string); the stripper cannot \
                         tell where it stops, so production code may be silently \
                         dropped from this pin."
                            .to_string(),
                    );
                    rest = "";
                    break;
                }
            }
        }
        out.push_str(rest);
        Production {
            source: out,
            problems,
        }
    }

    /// Byte offset just past the item beginning at the start of `s`: after its
    /// matching `}` for a braced item, or after its top-level `;` for a
    /// statement. `None` if neither terminator is found.
    fn end_of_item(s: &str) -> Option<usize> {
        let b = s.as_bytes();
        let (mut i, mut curly, mut square, mut round) = (0usize, 0usize, 0usize, 0usize);
        while i < b.len() {
            // Line comment.
            if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            // Block comment.
            if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                continue;
            }
            // Raw string: r"..." / r#"..."# / r##"..."## ...
            if b[i] == b'r' && i + 1 < b.len() && (b[i + 1] == b'"' || b[i + 1] == b'#') {
                let mut j = i + 1;
                let mut hashes = 0usize;
                while j < b.len() && b[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < b.len() && b[j] == b'"' {
                    j += 1;
                    loop {
                        if j >= b.len() {
                            return None;
                        }
                        if b[j] == b'"' {
                            let mut k = j + 1;
                            let mut n = 0usize;
                            while k < b.len() && n < hashes && b[k] == b'#' {
                                n += 1;
                                k += 1;
                            }
                            if n == hashes {
                                j = k;
                                break;
                            }
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
            // Normal string.
            if b[i] == b'"' {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            // Char literal, or a lifetime (which has no closing quote).
            if b[i] == b'\'' {
                if i + 1 < b.len() && b[i + 1] == b'\\' {
                    let mut j = i + 2;
                    while j < b.len() && b[j] != b'\'' {
                        j += 1;
                    }
                    i = (j + 1).min(b.len());
                    continue;
                }
                if i + 2 < b.len() && b[i + 2] == b'\'' {
                    i += 3;
                    continue;
                }
                i += 1; // lifetime
                continue;
            }
            match b[i] {
                b'{' => curly += 1,
                b'[' => square += 1,
                b'(' => round += 1,
                b'}' => {
                    curly = curly.checked_sub(1)?;
                    if curly == 0 {
                        return Some(i + 1);
                    }
                }
                b']' => square = square.checked_sub(1)?,
                b')' => round = round.checked_sub(1)?,
                // A statement item (`use ...;`) ends at its top-level `;`.
                b';' if curly == 0 && square == 0 && round == 0 => return Some(i + 1),
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// `src` with commented-out lines removed.
    ///
    /// Without this, commenting the guard out IN PLACE satisfies the call-site
    /// needle: the commented text still contains the call verbatim, so the pin
    /// reports a guard that no longer executes.
    ///
    /// Whole-line only (trimmed form starts with `//`, or a `/* ... */` block
    /// that starts its own line). Deliberately does NOT strip trailing `//`
    /// from a line of code, because that requires knowing whether the `//` sits
    /// inside a string literal — `"https://..."` would be truncated — and a
    /// trailing comment cannot manufacture a fake call site anyway, since the
    /// code preceding it is real.
    ///
    /// Residual gap, stated rather than papered over: a call commented out with
    /// an INLINE block comment (`/* authorize_send(..)?; */` mid-line) would
    /// still match. Scoping the search to the send path (below) is what makes
    /// that a narrow gap rather than an open door.
    pub(super) fn strip_comment_lines(src: &str) -> String {
        let mut out: Vec<&str> = Vec::new();
        let mut in_block = false;
        for line in src.lines() {
            let t = line.trim_start();
            if in_block {
                if t.contains("*/") {
                    in_block = false;
                }
                continue;
            }
            if t.starts_with("/*") {
                if !t.contains("*/") {
                    in_block = true;
                }
                continue;
            }
            if t.starts_with("//") {
                continue;
            }
            out.push(line);
        }
        out.join("\n")
    }

    /// The body of the method whose signature line is `signature`, ending at
    /// the first column-4 `}` (these are `impl ApiClient` methods).
    ///
    /// Scoping matters: an unscoped whole-file search is satisfied by ANY
    /// occurrence of the call, so lifting the guard out of the send path into
    /// an unrelated sibling left the pin green while `send_message_with_key`
    /// ran unguarded.
    pub(super) fn method_body<'a>(src: &'a str, signature: &str) -> Option<&'a str> {
        let start = src.find(signature)?;
        let rest = &src[start..];
        let end = rest.find("\n    }")?;
        Some(&rest[..end])
    }

    pub(super) fn squash(s: &str) -> String {
        s.chars().filter(|c| !c.is_whitespace()).collect()
    }

    /// Every #441 invariant `src` violates, empty when it is clean.
    fn membership_guard_violations(src: &str) -> Vec<String> {
        let production = production_source(src);
        let mut problems = production.problems;
        let code = strip_comment_lines(&production.source);

        // If the stripper ever eats the send path, every check below would
        // pass vacuously. Fail loudly instead.
        if !code.contains("pub async fn send_message_with_key(") {
            problems.push(
                "the send path is missing from the scanned production source — \
                 the pin would pass vacuously"
                    .to_string(),
            );
            return problems;
        }

        // 1. `send_message_with_key` must call `authorize_send` with the REAL
        //    rejoin delta AND propagate the Result.
        //
        //    Searched in the SEND PATH's body only, with comments stripped.
        //    The needle runs through the `?;`: stopping at the final comma
        //    accepts `let _ = authorize_send(..);`, which discards the decision
        //    outright (and silences `unused_must_use`, with no `-D warnings` in
        //    CI to catch it). Naming `members_delta.as_ref()` rejects a
        //    hardcoded `None`, which compiles via inference while silently
        //    breaking the inactivity-rejoin path.
        match method_body(&code, "pub async fn send_message_with_key(") {
            Some(body) => {
                let sq = squash(body);
                let prefix =
                    "authorize_send(&room_state,room_owner_key,&sender_vk,members_delta.as_ref()";
                let ok = match sq.find(prefix) {
                    // Accept both trailing-comma spellings so a future rustfmt
                    // collapsing the call onto one line cannot false-fail.
                    Some(at) => {
                        let tail = &sq[at + prefix.len()..];
                        tail.starts_with(",)?;") || tail.starts_with(")?;")
                    }
                    None => false,
                };
                if !ok {
                    problems.push(
                        "`send_message_with_key` must itself call \
                         `authorize_send(&room_state, room_owner_key, \
                         &sender_vk, members_delta.as_ref())?` and PROPAGATE \
                         the result. Either the decision was re-inlined, \
                         commented out, moved out of this function, its Result \
                         is being discarded (`let _ = ...`), or the rejoin \
                         delta argument was replaced (freenet/river#441)."
                            .to_string(),
                    );
                }
            }
            None => problems.push(
                "could not isolate `send_message_with_key`'s body; re-check \
                 this pin against the function's new shape."
                    .to_string(),
            ),
        }

        // 2. Raw `members.members` sender-membership scans.
        //
        //    Counted, not spelling-banned: a guard written with a renamed
        //    variable slips past a spelling ban. Several idioms are covered
        //    because `.id() ==` is equally owner-blind and is the more common
        //    style in this codebase (dm.rs, debug.rs).
        //
        //    NOT exhaustive, and must not be described as such. A determined
        //    rewrite (`.filter(..).next()`, a helper indirection, an iterator
        //    bound to a local first) evades it. Deliberately excluded:
        //    `HashSet<MemberId>::contains` and `members_by_member_id()`, which
        //    appear in this file but express DIFFERENT questions — e.g.
        //    `build_rejoin_delta`'s invite-chain filter at :3339 asks which
        //    members to ADD, not whether the sender may send. Counting those
        //    would trip on unrelated code and train people to bump the number.
        //
        //    The two sanctioned sites are `room_has_member_key` (owner-aware by
        //    construction) and `build_rejoin_delta`'s already-a-member check
        //    (owner-safe only via the early return checked in 3).
        let sq_all = squash(&code);
        let scans: usize = [
            ".any(|m|m.member.member_vk==",
            ".any(|m|m.member.id()==",
            ".find(|m|m.member.member_vk==",
            ".find(|m|m.member.id()==",
            ".position(|m|m.member.member_vk==",
            ".position(|m|m.member.id()==",
        ]
        .iter()
        .map(|needle| sq_all.matches(needle).count())
        .sum();
        if scans != 2 {
            problems.push(format!(
                "expected exactly 2 raw `members.members` membership scans in \
                 production api.rs (`room_has_member_key` and \
                 `build_rejoin_delta`), found {scans}. The room owner is NEVER \
                 in `members.members`, so a raw scan reports the room's own \
                 owner as a non-member — that is freenet/river#441. Route a new \
                 membership test through `room_has_member_key`; if you \
                 deliberately removed one, update this pin."
            ));
        }

        // 3. `build_rejoin_delta`'s scan is owner-safe ONLY because the owner
        //    early-return fires first. Order, not mere presence.
        match sq_all.split_once("fnbuild_rejoin_delta(") {
            Some((_, body)) => {
                let early = body.find("ifself_vk==*room_owner_key{return(None,None);}");
                let scan = body.find(".any(|m|m.member.member_vk==");
                match (early, scan) {
                    (Some(e), Some(s)) if e < s => {}
                    (None, _) => problems.push(
                        "`build_rejoin_delta` must still early-return for the \
                         owner — without it, its `members.members` scan is \
                         owner-blind."
                            .to_string(),
                    ),
                    (_, None) => problems.push(
                        "`build_rejoin_delta` no longer scans the members list; \
                         re-check this pin against its new shape."
                            .to_string(),
                    ),
                    _ => problems.push(
                        "the owner early-return must come BEFORE \
                         `build_rejoin_delta`'s members scan; reordered, the \
                         owner reaches an owner-blind scan."
                            .to_string(),
                    ),
                }
            }
            None => problems.push("`build_rejoin_delta` must exist".to_string()),
        }

        problems
    }

    /// The live pin: production `api.rs` satisfies every #441 invariant.
    #[test]
    fn api_source_satisfies_the_membership_guard_invariants() {
        let problems = membership_guard_violations(include_str!("api.rs"));
        assert!(problems.is_empty(), "{}", problems.join("\n\n"));
    }

    #[test]
    fn production_source_strips_test_code_but_keeps_production() {
        let p = production_source(include_str!("api.rs"));
        assert!(p.problems.is_empty(), "{:?}", p.problems);
        assert!(p.source.contains("pub async fn send_message_with_key("));
        assert!(p.source.contains("pub(crate) fn room_has_member_key("));
        assert!(!p.source.contains("mod authorize_send_tests"));
        assert!(!p.source.contains("fn owner_may_send_although"));
        // The three `#[cfg(test)]` fns with multi-line signatures must be
        // stripped too, without taking the production code after them.
        assert!(!p.source.contains("fn message_display_text("));
        assert!(p.source.contains("pub(crate) fn unseal_nickname_display("));
    }

    /// Apply `mutation` to the real source, failing loudly if it does not
    /// apply — a mutation that silently no-ops looks like a working pin.
    fn mutate(from: &str, to: &str) -> String {
        let src = include_str!("api.rs");
        assert!(
            src.contains(from),
            "mutation target not found; this meta-test is stale:\n{from}"
        );
        src.replace(from, to)
    }

    fn assert_caught(mutated: &str, needle: &str, what: &str) {
        let problems = membership_guard_violations(mutated);
        assert!(
            problems.iter().any(|p| p.contains(needle)),
            "{what} must be caught, got: {problems:?}"
        );
    }

    const REAL_CALL: &str = "        authorize_send(
            &room_state,
            room_owner_key,
            &sender_vk,
            members_delta.as_ref(),
        )?;";

    /// Plant `code` immediately before the guard call, i.e. inside
    /// `send_message_with_key`.
    ///
    /// Anchored on `REAL_CALL` because it is genuinely unique. An earlier
    /// version anchored on the comment above the rejoin destructuring, which
    /// looked send-path-specific but is shared verbatim by all seven send /
    /// edit / delete / react / unreact / reply paths — so `str::replace`
    /// planted SEVEN copies while reading as though it planted one. The
    /// assertions still held, but the tests were far blunter than they looked.
    fn plant_in_send_path(code: &str) -> String {
        mutate(REAL_CALL, &format!("{code}\n{REAL_CALL}"))
    }

    #[test]
    fn guard_call_anchor_is_unique_in_production() {
        assert_eq!(
            production_source(include_str!("api.rs"))
                .source
                .matches(REAL_CALL)
                .count(),
            1,
            "the mutation anchor must be unique in production, or the \
             meta-tests plant more code than they appear to"
        );
    }

    #[test]
    fn pin_catches_discarded_authorization_result() {
        let m = mutate(
            REAL_CALL,
            "        let _ = authorize_send(
            &room_state,
            room_owner_key,
            &sender_vk,
            members_delta.as_ref(),
        );",
        );
        assert_caught(&m, "PROPAGATE", "discarding authorize_send's Result");
    }

    #[test]
    fn pin_catches_rejoin_delta_replaced_by_none() {
        let m = mutate(
            REAL_CALL,
            "        authorize_send(
            &room_state,
            room_owner_key,
            &sender_vk,
            None,
        )?;",
        );
        assert_caught(&m, "PROPAGATE", "replacing the rejoin delta with None");
    }

    /// Round 3, F1: commenting the guard out IN PLACE. The commented text still
    /// contains the call verbatim, so before comment-stripping the pin proper
    /// stayed green and only the meta-tests failed — and they failed merely
    /// because their mutation target had gone stale, which is protection by
    /// accident that any later edit to `REAL_CALL` would remove.
    #[test]
    fn pin_catches_the_guard_commented_out_in_place() {
        let m = mutate(
            REAL_CALL,
            "        // was: authorize_send(&room_state, room_owner_key, \
             &sender_vk, members_delta.as_ref())?;",
        );
        assert_caught(&m, "PROPAGATE", "a commented-out guard");
    }

    /// Round 3, F2: the guard lifted OUT of the send path into a sibling. An
    /// unscoped whole-file search is satisfied by the sibling's copy while
    /// `send_message_with_key` runs unguarded.
    #[test]
    fn pin_catches_the_guard_moved_out_of_the_send_path() {
        let moved = mutate(REAL_CALL, "");
        let with_sibling = moved.replace(
            "pub(crate) fn unseal_nickname_display(",
            "#[allow(dead_code)]
fn unrelated_sibling(
    room_state: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    sender_vk: &VerifyingKey,
    members_delta: Option<MembersDelta>,
) -> Result<()> {
    authorize_send(
        &room_state,
        room_owner_key,
        &sender_vk,
        members_delta.as_ref(),
    )?;
    Ok(())
}

pub(crate) fn unseal_nickname_display(",
        );
        assert_caught(
            &with_sibling,
            "PROPAGATE",
            "the guard moved out of the send path",
        );
    }

    /// Round 3, Q2: a `#[cfg(test)]` on a NON-braced item used to make the
    /// stripper skip to the next column-0 `}`, eating the production code in
    /// between. A whole owner-blind helper planted in that window went
    /// undetected with the full suite green.
    #[test]
    fn stripper_does_not_eat_production_after_a_non_braced_cfg_test_item() {
        let m = mutate(
            "pub(crate) fn unseal_nickname_display(",
            "#[cfg(test)]
use std::fmt::Debug;

pub(crate) fn sneaky_owner_blind_guard(
    state: &ChatRoomStateV1,
    vk: &VerifyingKey,
) -> bool {
    state.members.members.iter().any(|m| m.member.member_vk == *vk)
}

pub(crate) fn unseal_nickname_display(",
        );
        // The planted helper must SURVIVE the strip (it is production code)...
        let p = production_source(&m);
        assert!(
            p.source.contains("fn sneaky_owner_blind_guard("),
            "a non-braced `#[cfg(test)]` item must not swallow the production \
             code that follows it"
        );
        // ...and therefore be counted as a third owner-blind scan.
        assert_caught(
            &m,
            "membership scans",
            "a scan hidden behind a `#[cfg(test)] use`",
        );
    }

    #[test]
    fn pin_catches_owner_blind_scan_written_with_the_memberid_idiom() {
        let m = plant_in_send_path("        let _blind = room_state\n            .members\n            .members\n            .iter()\n            .any(|m| m.member.id() == sender_member_id);");
        assert_caught(&m, "membership scans", "an owner-blind scan");
    }

    #[test]
    fn pin_catches_owner_blind_scan_under_a_new_variable_name() {
        let m = plant_in_send_path("        let _blind = room_state\n            .members\n            .members\n            .iter()\n            .any(|m| m.member.member_vk == some_other_key);");
        assert_caught(&m, "membership scans", "an owner-blind scan");
    }

    /// `.find(..)` is as owner-blind as `.any(..)`; `identity.rs` already uses
    /// it, so it is a realistic spelling for a future guard here.
    #[test]
    fn pin_catches_owner_blind_scan_written_with_find() {
        let m = plant_in_send_path("        let _blind = room_state\n            .members\n            .members\n            .iter()\n            .find(|m| m.member.member_vk == sender_vk)\n            .is_some();");
        assert_caught(&m, "membership scans", "an owner-blind scan");
    }

    #[test]
    fn pin_catches_deleted_owner_early_return_in_build_rejoin_delta() {
        let m = mutate(
            "        // Owner doesn't need to re-add
        if self_vk == *room_owner_key {
            return (None, None);
        }
",
            "",
        );
        assert_caught(&m, "early-return", "deleting the owner early-return");
    }

    /// Sanity: the pin is not simply objecting to everything.
    #[test]
    fn pin_accepts_the_unmutated_source() {
        assert!(membership_guard_violations(include_str!("api.rs")).is_empty());
    }

    /// `output_reaction_change`, `output_deletion`, and `output_message` each
    /// resolve a member's nickname (attacker-controlled — any room member sets
    /// their own, freenet/river#474) and print it to BOTH a human terminal
    /// line and a JSON field. The human line must escape it via
    /// `display_nickname`; the JSON field must stay raw (JSON's own string
    /// escaping already makes it safe there, and escaping it again would
    /// corrupt the value for a bridge/consumer). Reuses `production_source`
    /// (defined above in this module) so `#[cfg(test)]` content — including
    /// this test's own literals — cannot satisfy the counts.
    #[test]
    fn terminal_nickname_sites_escape_human_output_and_leave_json_raw() {
        let p = production_source(include_str!("api.rs"));
        assert!(p.problems.is_empty(), "{:?}", p.problems);
        let src = &p.source;

        // `reaction_event_line` and `deletion_event_line` share the same shape:
        // escape a *derived* `display_name`. Their JSON arms delegate to a
        // payload builder that unseals its own nickname and keeps it raw, so the
        // escaped value can never reach the JSON.
        assert_eq!(
            src.matches("let display_name = crate::deputies::display_nickname(&display_name);")
                .count(),
            2,
            "expected exactly one escaped human display_name in each of \
             output_reaction_change and output_deletion"
        );
        // `output_message`'s human branch makes its own separate
        // `unseal_nickname_display` call (distinct from the JSON branch's),
        // so it can be escaped inline.
        assert_eq!(
            src.matches("crate::deputies::display_nickname(&unseal_nickname_display(")
                .count(),
            1,
            "expected output_message's human branch to escape its own nickname call"
        );
        // All three JSON payload builders must still emit the nickname
        // UNescaped. They were split out of the `OutputFormat::Json` arms of
        // these three functions (freenet/river#679) so the emitted object could
        // be tested directly; the raw-vs-escaped split they pin is unchanged.
        assert_eq!(
            src.matches("\"nickname\": nickname,").count(),
            3,
            "expected reaction_event_json, deletion_event_json, and \
             message_event_json to each emit the nickname raw; \
             the pin would pass vacuously if this drifted to 0"
        );
    }

    /// This PR (freenet/river#474) exists because a `println!` path was
    /// missed reaching for a RAW (unescaped) content/nickname helper — TWICE:
    /// once for the direct author/nickname case, once for the `@mention`
    /// substitution case. Rather than trust that every future `Human` arm
    /// remembers to pick the escaped sibling, scan every
    /// `OutputFormat::Human => { ... }` arm in production `api.rs` (brace-
    /// matched via `end_of_item`, so nested braces/strings/comments can't
    /// desynchronize the scan) and assert NONE of them calls either RAW
    /// helper directly.
    #[test]
    fn human_output_arms_never_call_a_raw_content_or_mention_helper() {
        const ANCHOR: &str = "OutputFormat::Human => {";
        const RAW_HELPERS: [&str; 2] =
            ["render_mentions_raw(", "message_display_text_with_secrets("];

        let p = production_source(include_str!("api.rs"));
        assert!(p.problems.is_empty(), "{:?}", p.problems);
        let src = &p.source;

        let mut idx = 0usize;
        let mut arms_checked = 0usize;
        while let Some(rel) = src[idx..].find(ANCHOR) {
            let open_brace = idx + rel + ANCHOR.len() - 1; // index of the `{`
            let len = end_of_item(&src[open_brace..]).unwrap_or_else(|| {
                panic!("unterminated `OutputFormat::Human` arm at byte {open_brace}; the pin cannot scan it")
            });
            let body = &src[open_brace..open_brace + len];
            for helper in RAW_HELPERS {
                assert!(
                    !body.contains(helper),
                    "a Human println arm calls the RAW helper `{helper}` \
                     directly -- this exact miss is what freenet/river#474 \
                     was about, twice. Arm body:\n{body}"
                );
            }
            arms_checked += 1;
            idx = open_brace + len;
        }
        assert!(
            arms_checked >= 3,
            "expected to find every `OutputFormat::Human` arm in api.rs \
             (output_message, output_reaction_change, output_deletion); \
             found {arms_checked} -- the pin may be scanning the wrong \
             region and would pass vacuously"
        );
    }
}

/// The response-multiplexing pin.
///
/// The defect this exists for is not any one call site. riverctl and the node
/// share one WebSocket connection and the node multiplexes every response onto
/// it, so a response that is not the answer to the request just sent can arrive
/// first. `send_message_with_key` was the FOURTH call site found taking that
/// first message as its answer, and each of the three earlier fixes was written
/// at one site and left every other site doing the old thing. Nothing said how
/// many sites there were, so the class kept coming back.
///
/// So this pin binds the CLASS rather than any one site, in four directions:
///
///   1. every path in [`UPDATE_SEND_PATHS`] waits for its answer through
///      `await_update_response`, searched in that function's own body. That is
///      seven of the eight production sends, not all of them:
///      `accept_invitation_struct`'s join delta still reads raw and is
///      freenet/river#690's;
///   2. the number of `ContractRequest::Update` sends is accounted for;
///   3. the number of `.recv()` calls is accounted for;
///   4. the number of times the connection lock is TAKEN is accounted for.
///
/// Checks 2 to 4 count occurrences of a string in the production source. They
/// are tripwires, not proofs, and the difference is worth being exact about
/// because an earlier version of check 3 counted the literal `web_api.recv()`
/// and a reviewer walked a new raw read straight past it by naming the guard
/// something else. A count keyed on a caller-chosen name is a spelling ban
/// wearing a count's clothes.
///
/// So: check 2 counts the spelling `ContractRequest::Update {`, and a send
/// written as `Update { .. }` after a `use` import, or built by a shared
/// helper, is invisible to it. Check 4 is the backstop for exactly that.
/// `self.web_api` is private to this file and taking the lock is the only way
/// to reach the connection at all, so a new site must appear there whether it
/// reads, sends, or both.
///
/// Three residuals, stated rather than papered over:
///   * the counts are NET. Converting one raw read to a waiter (a #690 fix)
///     while adding a new raw read elsewhere leaves the total unchanged. The
///     inventory below is prose, so nothing machine-checks WHICH site moved.
///   * `strip_comment_lines` removes whole comment lines only, so a wait
///     disabled with an inline `/* ... */` on a line that also carries live
///     code still satisfies check 1. Inherited from the membership pin, which
///     documents it; narrow because check 1 is scoped to each send path's body.
///   * none of this says a classifier is CORRECT, only which code is routed
///     through one. The classifiers are covered by `subscribe_handshake_tests`
///     and the loop by `await_response_tests`.
#[cfg(test)]
mod response_multiplexing_pin {
    use super::authorize_send_tests::{
        method_body, production_source, squash, strip_comment_lines,
    };

    /// Every production `.recv()` on the shared connection.
    ///
    /// One of them IS the `ResponseSource` impl `await_response` reads through;
    /// the other nine are sites the fix has not reached. All ten are listed
    /// rather than only the unreached ones, so the constant can be audited by
    /// walking the list. Note a plain `grep -c` over the file does NOT give 10:
    /// it also counts the meta-tests' own string literals, which the pin strips
    /// with `production_source` before counting.
    ///
    /// Listed rather than merely counted, so that the number is auditable and
    /// so that lowering it is a decision somebody made on purpose:
    ///
    ///  1. the `ResponseSource` impl `await_response` reads through: the one
    ///     sanctioned reader.
    ///  2. `NodePointerIo::get_pointer` -- already loops and steps over, but
    ///     answers `PointerFetch::Unreachable` rather than an error, so it
    ///     cannot use a waiter whose failure mode is `Result`.
    ///  3. `subscribe_to_contract` -- already loops on `classify_subscribe_response`.
    ///  4. the streaming monitor's subscribe loop -- same, and it QUEUES what it
    ///     steps over instead of dropping it.
    ///  5. the monitor loop's 500ms drain -- deliberately reads whatever is there.
    ///  6. `create_room` -- freenet/river#690.
    ///  7. `put_room_state` -- #690.
    ///  8. `try_get_state` -- #690.
    ///  9. `accept_invitation_struct`'s join delta -- #690.
    /// 10. `ensure_room_migrated` -- #690.
    ///
    /// `migrate_room_to_new_contract` was the eleventh. freenet/river#689 moved
    /// it onto `await_migration_and_record`, which is pinned in
    /// `CLASSIFIER_WIRING` below.
    ///
    /// 6 through 10 are deliberately outside this change, but NOT all for the
    /// same reason, and an earlier version of this comment gave one reason for
    /// all of them.
    ///
    /// Four of them are TOLERANT: `put_room_state`, `try_get_state`, the join
    /// delta and `ensure_room_migrated` fold an unrelated response into a
    /// success or a "not found" rather than into an error, so fixing one
    /// changes what counts as success. That is a different risk class from
    /// stepping over a message that is not ours.
    ///
    /// The fifth is FATAL, like the ten #688 converted, and is held back
    /// for its own reason:
    ///   * `create_room` errors on an unrelated response, and additionally
    ///     reports "Contract key mismatch" for a notification carrying another
    ///     key, which is the v0.2.135 failure shape and still live. Converting
    ///     it means reconciling success arms that persist DIFFERENT things:
    ///     the `PutResponse` arm stores invitation secrets
    ///     (`add_room_with_invitation_secrets`) and the bare-`Ok` arm does not
    ///     (`add_room`), so a room created down the second path silently loses
    ///     them. That is a behaviour decision, not a mechanical conversion.
    ///
    /// Lowering this number further is #690's job.
    const DIRECT_CONNECTION_READS: usize = 10;

    /// Production references to the connection field, and locks taken on it.
    ///
    /// TWO counts, because one is not enough and the reason is worth writing
    /// down. An earlier version of this pin counted only
    /// `self.web_api.lock().await` and its comment claimed that was "the one
    /// count not keyed on a caller-chosen name", on the grounds that the field
    /// is private. Private is not the same as unaliasable: the field is an
    /// `Arc<Mutex<WebApi>>`, so
    ///
    /// ```ignore
    /// let api = self.web_api.clone();
    /// let mut conn = api.lock().await;
    /// ```
    ///
    /// reaches the connection under a name of the writer's choosing and was
    /// invisible to all four checks. A reviewer defeated it that way, and the
    /// file ALREADY contains the pattern: `NodePointerIo` holds
    /// `&'a Arc<Mutex<WebApi>>` and is handed `&self.web_api` at its
    /// construction site.
    ///
    /// So: every path to the connection has to NAME THE FIELD at least once,
    /// which `FIELD_REFERENCES` counts, and has to TAKE THE LOCK, which
    /// `CONNECTION_ACQUISITIONS` counts regardless of receiver. The Arc-clone
    /// shape moves both.
    ///
    /// Measured against evasion shapes rather than argued. Planting each into
    /// production source and running the live pin:
    ///
    /// | shape | caught by |
    /// |---|---|
    /// | cloned `Arc`, locked under another name | field, lock |
    /// | `try_lock()`, no await at all | field ONLY |
    /// | `tokio::sync::Mutex::lock(&self.web_api).await` | field, recv |
    /// | helper accessor returning the `Arc`, two users | field, lock, recv |
    ///
    /// The `try_lock` row is why both counts run rather than whichever looks
    /// stronger: it moves no lock count and no recv count, and the field count
    /// is the only thing that sees it.
    ///
    /// Residual, since claiming completeness here is what went wrong twice
    /// already: these are still string counts, and they are NET, so a
    /// one-for-one swap passes. The check that would actually bind this is not
    /// a count at all: make the raw connection unreachable by wrapping it in a
    /// type whose only methods are the waiters. That is freenet/river#692.
    ///
    /// One of them (and one of the field references) is `send_and_await`, the seam
    /// `crate::shortkey` waits through.
    const CONNECTION_ACQUISITIONS: usize = 22;

    /// See [`CONNECTION_ACQUISITIONS`]. One higher than the lock count, because
    /// `NodePointerIo` is handed a borrow of the field rather than locking it
    /// at the construction site.
    const FIELD_REFERENCES: usize = 23;

    /// Production sends of a `ContractRequest::Update`: the eight routed
    /// through `await_update_response` below, plus `accept_invitation_struct`'s
    /// join delta, which is #690's.
    const UPDATE_SENDS: usize = 9;

    /// The non-update paths routed through a waiter, and the needle each must
    /// still contain.
    ///
    /// `UPDATE_SEND_PATHS` below covers the seven update sends; these are the
    /// republish PUT, the two GETs, and the migration PUT (freenet/river#689).
    /// Without them `republish_room` could be rewired to
    /// `|_| Some(Ok(PutAck::Stored))`, accepting ANY response as a successful
    /// republish, and every test would stay green: `classify_put_response` has
    /// its own unit tests, but nothing said `republish_room` still calls it.
    /// That is the same gap as the untested loop, one level along, and it is
    /// the third time this shape has been found in this change.
    const CLASSIFIER_WIRING: &[(&str, &str)] = &[
        (
            "pub async fn republish_room(",
            "classify_put_response(&contract_key,",
        ),
        (
            "async fn get_state_from_contract(",
            "await_get_response(&mutweb_api,id,",
        ),
        (
            "pub async fn accept_invitation_struct(",
            "await_get_response(",
        ),
        // freenet/river#689: the migration PUT persists a contract key, so it
        // must keep waiting through the helper that matches the answer on the
        // key it sent and stores only that key.
        (
            "async fn migrate_room_to_new_contract(",
            "await_migration_and_record(&self.storage,&mutweb_api,room_owner_key,&new_contract_key",
        ),
    ];

    /// Every path that sends a contract update and must wait for the answer
    /// through the shared waiter.
    const UPDATE_SEND_PATHS: &[&str] = &[
        "pub async fn send_message_with_key(",
        "pub async fn send_message(",
        "pub async fn send_state_delta(",
        "    async fn send_delta(",
        "pub async fn set_nickname(",
        "pub async fn ban_member_with_safety(",
        "pub async fn sponsor_member(",
        "pub async fn update_config(",
    ];

    /// Every multiplexing invariant `src` violates, empty when it is clean.
    pub(super) fn response_multiplexing_violations(src: &str) -> Vec<String> {
        let production = production_source(src);
        let mut problems = production.problems;
        let code = strip_comment_lines(&production.source);

        // Anti-vacuity. If the stripper ever eats the waiters, or they are
        // renamed, every check below would pass having scanned nothing.
        // Anchors name the FUNCTION, never the shape of its signature: making
        // the waiters generic turned `(` into `<`, and an anchor that had
        // encoded the shape went red for a rename that never happened.
        for anchor in [
            "async fn await_response",
            "async fn await_update_response",
            "async fn await_get_response",
            // The one sanctioned reader. Without it the count in check 3 could
            // be satisfied by ten UNSANCTIONED reads.
            "impl ResponseSource for",
        ] {
            if !code.contains(anchor) {
                problems.push(format!(
                    "`{anchor}` is missing from the scanned production source, so \
                     this pin would pass vacuously"
                ));
            }
        }
        // Returning early on purpose: if the anchors are gone the scan is
        // broken, and checks 1 to 3 below would then report "clean" about
        // source they never looked at. One loud problem beats three quiet
        // passes.
        if !problems.is_empty() {
            return problems;
        }

        // 1. Each send path waits through the shared waiter, searched in that
        //    function's own body: an unscoped search is satisfied by ANY
        //    occurrence, so lifting the wait into a sibling would leave the pin
        //    green while the send path read the connection raw.
        for sig in UPDATE_SEND_PATHS {
            match method_body(&code, sig) {
                Some(body) => {
                    if !squash(body).contains("await_update_response(&mutweb_api,&contract_key)") {
                        problems.push(format!(
                            "`{sig}` sends a contract update but does not await the \
                             answer through `await_update_response`. Reading the \
                             first message off the shared connection as the answer \
                             is freenet-core#4970, and it is what made the freenet \
                             v0.2.135 release announcement report a failure for a \
                             message that had already landed."
                        ));
                    }
                }
                None => problems.push(format!(
                    "could not isolate `{sig}`; re-check this pin against the \
                     function's new shape."
                )),
            }
        }

        // 1b. The PUT and GET paths keep their wiring too. Same reasoning as
        //     check 1: a classifier with unit tests proves nothing about a call
        //     site that stopped calling it.
        for (sig, needle) in CLASSIFIER_WIRING {
            match method_body(&code, sig) {
                Some(body) => {
                    if !squash(body).contains(needle) {
                        problems.push(format!(
                            "`{sig}` no longer reaches the shared waiter through \
                             `{needle}`. Its classifier's own unit tests would stay \
                             green while the call site accepted anything."
                        ));
                    }
                }
                None => problems.push(format!(
                    "could not isolate `{sig}`; re-check this pin against the \
                     function's new shape."
                )),
            }
        }

        // 2. No unaccounted-for update send. Without this, a NEW send path
        //    written the old way passes: check 1 only looks at the paths it
        //    already knows about, which is exactly how this class survived
        //    three previous fixes.
        let sends = squash(&code).matches("ContractRequest::Update{").count();
        if sends != UPDATE_SENDS {
            problems.push(format!(
                "expected exactly {UPDATE_SENDS} production sends of \
                 `ContractRequest::Update`, found {sends}. A new send path must \
                 either await its answer through `await_update_response` and be \
                 added to UPDATE_SEND_PATHS, or be justified here."
            ));
        }

        // 3. No unaccounted-for read of the connection.
        //
        //    Counts `.recv()` and NOT `web_api.recv()`. Binding the needle to
        //    that one variable name would have made this a spelling ban rather
        //    than a count, and a new call site that names its guard anything
        //    else would have slipped straight past -- which is the exact hole
        //    the membership pin above documents for its own scans, twenty lines
        //    from where this was first written the wrong way.
        //
        //    Precisely: this counts EVERY `.recv()` in production `api.rs`, not
        //    every read of the connection. Today they coincide, because the
        //    only receiver in the file is the `WebApi` guard; add an mpsc
        //    channel and this count moves for a reason that has nothing to do
        //    with the connection, which is a false positive rather than a miss.
        //    `try_recv()` does not contain `.recv()`, so the two
        //    `shutdown_rx.try_recv()` calls are not counted.
        let reads = squash(&code).matches(".recv()").count();
        if reads != DIRECT_CONNECTION_READS {
            problems.push(format!(
                "expected exactly {DIRECT_CONNECTION_READS} production call sites \
                 reading the shared connection directly, found {reads}. If you \
                 added one, route it through `await_response` instead; if you \
                 removed one (freenet/river#690), lower the constant and strike \
                 it off the inventory."
            ));
        }

        // 4. No unaccounted-for reach for the connection, counted at both
        //    chokepoints every path has to pass: naming the field, and taking
        //    the lock. Counting the lock ALONE misses nothing today but is
        //    keyed on `self.web_api.lock()`; counting the field alone misses a
        //    second lock on an alias already in scope. Together they move on
        //    the Arc-clone shape that defeated the single-count version.
        let sq_all = squash(&code);
        let fields = sq_all.matches("self.web_api").count();
        if fields != FIELD_REFERENCES {
            problems.push(format!(
                "expected exactly {FIELD_REFERENCES} production references to \
                 `self.web_api`, found {fields}. Every path to the shared \
                 connection names the field at least once, including one that \
                 clones or borrows the `Arc` and locks it under another name."
            ));
        }
        let locks = sq_all.matches(".lock().await").count();
        if locks != CONNECTION_ACQUISITIONS {
            problems.push(format!(
                "expected exactly {CONNECTION_ACQUISITIONS} production acquisitions of \
                 the connection lock, found {locks}. A new one means a new call \
                 site: route its wait through `await_response` and update this \
                 constant."
            ));
        }

        problems
    }

    /// The live pin: production `api.rs` routes every wait through the waiters.
    #[test]
    fn api_source_routes_every_wait_through_a_shared_waiter() {
        let problems = response_multiplexing_violations(include_str!("api.rs"));
        assert!(problems.is_empty(), "{}", problems.join("\n\n"));
    }

    /// Apply a mutation to the real source, exactly once, failing loudly if it
    /// does not apply: a mutation that silently no-ops looks exactly like a
    /// working pin.
    ///
    /// `replacen(.., 1)` rather than `str::replace`: several of these targets
    /// also occur inside the meta-tests' own string literals, so a replace-all
    /// silently plants three copies where one was intended. Those extra copies
    /// land inside this `#[cfg(test)]` module and are stripped before the pin
    /// sees them, so it happened to work. "Happened to work" is the same family
    /// of hazard as a mutation that silently no-ops.
    fn mutate(from: &str, to: &str) -> String {
        let src = include_str!("api.rs");
        assert!(
            src.contains(from),
            "mutation target not found; this meta-test is stale:\n{from}"
        );
        src.replacen(from, to, 1)
    }

    fn assert_caught(mutated: &str, needle: &str, what: &str) {
        let problems = response_multiplexing_violations(mutated);
        // A mutation that breaks the SCAN rather than tripping the CHECK also
        // produces problems, and would let every meta-test below pass while
        // proving nothing. Reject both shapes explicitly: the anti-vacuity
        // guard, and check 1 failing to locate a function at all (whose message
        // a needle naming that function would otherwise match).
        for broken in ["pass vacuously", "could not isolate"] {
            assert!(
                !problems.iter().any(|p| p.contains(broken)),
                "{what}: the scan broke ({broken}) instead of the check firing: {problems:?}"
            );
        }
        assert!(
            problems.iter().any(|p| p.contains(needle)),
            "{what} must be caught, got: {problems:?}"
        );
    }

    /// The regression itself: a send path put back the way it was.
    #[test]
    fn pin_catches_a_send_path_reverting_to_a_direct_read() {
        let mutated = mutate(
            "        await_update_response(&mut web_api, &contract_key).await?;\n        info!(\n            \"Action sent successfully",
            "        let _response = web_api.recv().await;\n        info!(\n            \"Action sent successfully",
        );
        assert_caught(
            &mutated,
            "async fn send_delta(",
            "a send path that reads the connection directly",
        );
    }

    /// Commenting the wait out IN PLACE must not satisfy the needle. This is
    /// the shape that defeated an earlier version of the membership pin.
    #[test]
    fn pin_catches_a_commented_out_wait() {
        let mutated = mutate(
            "        await_update_response(&mut web_api, &contract_key).await?;\n        info!(\n            \"Configuration updated",
            "        // await_update_response(&mut web_api, &contract_key).await?;\n        info!(\n            \"Configuration updated",
        );
        assert_caught(
            &mutated,
            "pub async fn update_config(",
            "a commented-out wait",
        );
    }

    /// A brand-new call site reading the connection raw: the failure that
    /// survived three earlier fixes, and the reason this pin counts.
    ///
    /// The planted read binds the guard to `conn`, NOT to `web_api`, on
    /// purpose. An earlier version of check 3 searched for the literal
    /// `web_api.recv()`, so this exact mutation walked straight through it
    /// while the pin reported clean. A spelling ban is not a count.
    #[test]
    fn pin_catches_a_new_direct_read_under_a_different_variable_name() {
        let mutated = mutate(
            "        let state = await_get_response(&mut web_api, id, GET_STATE_TIMEOUT).await?;",
            "        let mut conn = self.web_api.lock().await;\n        let _ = conn.recv().await;\n        let state = await_get_response(&mut web_api, id, GET_STATE_TIMEOUT).await?;",
        );
        assert_caught(
            &mutated,
            "found 11",
            "a newly-added direct read whose guard is not called `web_api`",
        );
    }

    /// freenet/river#689: the migration bypassing the helper that matches its
    /// answer on the key it PUT and stores only that key.
    #[test]
    fn pin_catches_the_migration_bypassing_its_keyed_waiter() {
        let mutated = mutate(
            "        await_migration_and_record(\n            &self.storage,",
            "        let _ = (&self.storage, &mut web_api);\n        storage_bypass(\n            &self.storage,",
        );
        assert_caught(
            &mutated,
            "await_migration_and_record(&self.storage",
            "the migration no longer waiting through its keyed waiter",
        );
    }

    /// A brand-new update send that never waits for its answer.
    #[test]
    fn pin_catches_a_new_update_send() {
        let mutated = mutate(
            "    /// Republish a room contract to the network",
            "    async fn nudge(&self, contract_key: ContractKey) {\n        let _ = ContractRequest::Update {\n            key: contract_key,\n            data: (),\n        };\n    }\n\n    /// Republish a room contract to the network",
        );
        assert_caught(&mutated, "found 10", "a newly-added update send");
    }

    /// A new call site that only SENDS never trips checks 1 to 3: it awaits
    /// nothing, so there is no missing waiter, no `.recv()` and no
    /// `ContractRequest::Update`. Check 4 is the only thing that sees it.
    #[test]
    fn pin_catches_a_new_send_only_call_site() {
        let mutated = mutate(
            "    /// Republish a room contract to the network",
            "    async fn poke(&self) {\n        let mut conn = self.web_api.lock().await;\n        let _ = conn.send(ClientRequest::Disconnect { cause: None }).await;\n    }\n\n    /// Republish a room contract to the network",
        );
        assert_caught(
            &mutated,
            "found 23",
            "a new call site that takes the connection lock",
        );
    }

    /// `republish_room` rewired to accept ANY response as a successful
    /// republish. This is the reviewer's mutation verbatim: before check 1b it
    /// left 383 of 383 green, because `classify_put_response` has its own unit
    /// tests and nothing said the call site still called it.
    #[test]
    fn pin_catches_a_put_path_that_stops_consulting_its_classifier() {
        let mutated = mutate(
            "            |response| match classify_put_response(&contract_key, response) {\n                PutAck::NotYet => None,\n                answered => Some(Ok(answered)),\n            },",
            "            |_| Some(Ok(PutAck::Stored)),",
        );
        assert_caught(
            &mutated,
            "no longer reaches the shared waiter",
            "a PUT path that accepts any response",
        );
    }

    /// The shape that defeated the single-count version of check 4: clone the
    /// `Arc` and lock it under a name of your choosing. This is the reviewer's
    /// probe verbatim, and it sends AND reads raw, which is exactly what the
    /// pin exists to catch.
    #[test]
    fn pin_catches_a_call_site_reached_through_a_cloned_arc() {
        let mutated = mutate(
            "    /// Republish a room contract to the network",
            "    async fn sneak(&self, contract_key: ContractKey) {\n        let api = self.web_api.clone();\n        let mut conn = api.lock().await;\n        let _ = conn.send(ClientRequest::ContractOp(ContractRequest::Get {\n            key: *contract_key.id(),\n            return_contract_code: false,\n            subscribe: false,\n            blocking_subscribe: false,\n        })).await;\n        let _ = conn.recv().await;\n    }\n\n    /// Republish a room contract to the network",
        );
        let problems = response_multiplexing_violations(&mutated);
        assert!(
            !problems.iter().any(|p| p.contains("pass vacuously")),
            "the scan broke instead of the check firing: {problems:?}"
        );
        // Both chokepoints must move: the field is named once more, and the
        // lock is taken once more under a different receiver.
        assert!(
            problems.iter().any(|p| p.contains("references to")),
            "the extra `self.web_api` reference must be counted, got: {problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("acquisitions of")),
            "the lock taken under another name must be counted, got: {problems:?}"
        );
    }

    /// And the anti-vacuity guard itself has to bite, or a rename silently
    /// turns every check above into a no-op.
    #[test]
    fn pin_catches_the_waiter_disappearing() {
        let mutated = mutate(
            "async fn await_update_response",
            "async fn await_update_resp",
        );
        // Deliberately NOT `assert_caught`, which rejects "pass vacuously" as a
        // broken scan. Here a broken scan is exactly the expected outcome, and
        // the point is that it is reported rather than passed over.
        let problems = response_multiplexing_violations(&mutated);
        assert!(
            problems.iter().any(|p| p.contains("pass vacuously")),
            "renaming the waiter away must be reported as a vacuous scan, got: {problems:?}"
        );
    }
}

/// Tests for the WAIT ITSELF, as distinct from the classifiers it calls.
///
/// This module exists because of a gap found in review, and the gap is worth
/// recording because the fix had already been through one full review round
/// without it being spotted. The classifier tests in `subscribe_handshake_tests`
/// bind the PREDICATE. `response_multiplexing_pin` binds the ROUTING, which call
/// sites go through a waiter. Nothing bound the LOOP joining them, and the loop
/// is where the v0.2.135 defect actually lived: replacing `await_response`'s
/// step-over arm with the old `return Err(anyhow!("Unexpected response type"))`
/// left all 368 tests green while undoing the entire point of the change.
///
/// Consolidating ten call sites into one waiter made that WORSE rather than
/// better. The bug went from having ten places to live to having one, and that
/// one place was as unguarded as the ten had been, so a single line could
/// reinstate it everywhere at once.
///
/// These run against a scripted connection through the [`ResponseSource`] seam,
/// under `start_paused` virtual time: no socket, no node, no real clock.
#[cfg(test)]
mod await_response_tests {
    use super::subscribe_handshake_tests::{
        key, notification, notification_for, other_key, update_answer,
    };
    use super::*;
    use std::collections::VecDeque;

    /// A connection that hands back a scripted sequence and then goes quiet.
    ///
    /// `gap` is how much time passes before each response arrives, which is
    /// what lets a test tell a single whole-wait deadline apart from one that
    /// restarts per message.
    struct Scripted {
        /// Each entry is how long the response takes to arrive, and the
        /// response. Per-entry rather than one rate, so a test can put a
        /// zero-latency message immediately AFTER the deadline has passed.
        responses: VecDeque<(Duration, std::result::Result<HostResponse, ClientError>)>,
        reads: usize,
    }

    impl Scripted {
        /// Responses that all arrive instantly.
        fn new(responses: Vec<std::result::Result<HostResponse, ClientError>>) -> Self {
            Self {
                responses: responses.into_iter().map(|r| (Duration::ZERO, r)).collect(),
                reads: 0,
            }
        }

        /// The same responses, each `gap` after the last.
        fn with_gap(mut self, gap: Duration) -> Self {
            for entry in &mut self.responses {
                entry.0 = gap;
            }
            self
        }

        /// Responses with individually chosen arrival delays.
        fn timed(
            responses: Vec<(Duration, std::result::Result<HostResponse, ClientError>)>,
        ) -> Self {
            Self {
                responses: responses.into(),
                reads: 0,
            }
        }
    }

    impl ResponseSource for Scripted {
        async fn next_response(&mut self) -> std::result::Result<HostResponse, ClientError> {
            match self.responses.pop_front() {
                Some((gap, r)) => {
                    if !gap.is_zero() {
                        tokio::time::sleep(gap).await;
                    }
                    self.reads += 1;
                    r
                }
                // Silence, so the deadline is what ends the wait.
                None => std::future::pending().await,
            }
        }
    }

    /// THE v0.2.135 REGRESSION, end to end. A notification for a room we are
    /// already subscribed to lands between our update and its answer. The send
    /// must still succeed, and the notification must actually have been read
    /// and stepped over rather than never delivered.
    #[tokio::test(start_paused = true)]
    async fn a_notification_arriving_first_does_not_fail_the_send() {
        let mut conn = Scripted::new(vec![Ok(notification()), Ok(update_answer(key()))]);
        await_update_response(&mut conn, &key())
            .await
            .expect("a notification overtaking our UpdateResponse must be stepped over");
        assert_eq!(
            conn.reads, 2,
            "the notification must be READ and stepped over, not skipped by luck"
        );
    }

    /// The monitor loop in `subscribe_and_stream` cancels `WebApi::recv()` every
    /// 500 ms, and the node splits a notification over 512 KiB into chunks that
    /// can take longer than that to arrive. It must still be delivered, over a
    /// real `WebApi`: see the comment at that loop for why it is.
    #[tokio::test]
    async fn a_chunked_notification_survives_cancelled_reads() {
        use freenet_stdlib::client_api::streaming::{chunk_response, CHUNK_THRESHOLD};
        use freenet_stdlib::prelude::{bincode, StateDelta};
        use futures::SinkExt;
        use tokio_tungstenite::tungstenite::Message;

        type HostResult = std::result::Result<HostResponse, ClientError>;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let large: HostResult = Ok(HostResponse::ContractResponse(
                ContractResponse::UpdateNotification {
                    key: key(),
                    update: UpdateData::Delta(StateDelta::from(vec![7u8; CHUNK_THRESHOLD + 1])),
                },
            ));
            for chunk in chunk_response(bincode::serialize(&large).unwrap(), 1) {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let chunk: HostResult = Ok(chunk);
                let bytes = bincode::serialize(&chunk).unwrap();
                ws.send(Message::Binary(bytes.into())).await.unwrap();
            }
            std::future::pending::<()>().await;
        });

        let (ws, _) = connect_async(url).await.unwrap();
        let mut api = WebApi::start(ws);
        let mut cancelled = 0;
        let response = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match tokio::time::timeout(Duration::from_millis(50), api.recv()).await {
                    Ok(response) => break response.unwrap(),
                    Err(_) => cancelled += 1,
                }
            }
        })
        .await
        .expect("the notification was lost to a cancelled read");
        assert_eq!(response_kind(&response), "UpdateNotification");
        assert!(
            cancelled > 0,
            "no read was cancelled, so nothing was tested"
        );
    }

    /// Callers tell a deadline from a node refusal by TYPE, not by message text
    /// (the short-handle lookup does): pin both shapes.
    #[tokio::test(start_paused = true)]
    async fn await_response_errors_are_typed() {
        let mut silent = Scripted::new(vec![]);
        let err = await_response::<(), _>(&mut silent, Duration::from_secs(1), "x", |_| None)
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<WaitError>(),
            Some(WaitError::Timeout(_))
        ));
        assert!(err.to_string().starts_with("Timeout waiting for x"));

        let mut refused = Scripted::new(vec![Err(ClientError::from(
            freenet_stdlib::client_api::ErrorKind::Disconnect,
        ))]);
        let err = await_response::<(), _>(&mut refused, Duration::from_secs(1), "x", |_| None)
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<WaitError>(),
            Some(WaitError::Recv(_))
        ));
        assert!(err.to_string().starts_with("Failed to receive response"));
    }

    /// And it must keep stepping, rather than step over exactly one.
    #[tokio::test(start_paused = true)]
    async fn several_unrelated_responses_are_all_stepped_over() {
        let mut conn = Scripted::new(vec![
            Ok(notification()),
            Ok(HostResponse::Ok),
            Ok(notification()),
            Ok(update_answer(key())),
        ]);
        await_update_response(&mut conn, &key()).await.unwrap();
        assert_eq!(conn.reads, 4);
    }

    /// Silence ends at the deadline rather than hanging, and not before it.
    #[tokio::test(start_paused = true)]
    async fn silence_ends_at_the_deadline() {
        let start = tokio::time::Instant::now();
        let mut conn = Scripted::new(vec![Ok(notification())]);
        let err = await_update_response(&mut conn, &key()).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("Timeout waiting for update response"),
            "{err}"
        );
        assert!(
            start.elapsed() >= UPDATE_RESPONSE_TIMEOUT,
            "gave up early, after {:?}",
            start.elapsed()
        );
        assert!(
            start.elapsed() < UPDATE_RESPONSE_TIMEOUT + Duration::from_secs(1),
            "waited {:?}, well past one timeout: the deadline is wrong",
            start.elapsed()
        );
    }

    /// A chatty subscription must not extend the budget one message at a time.
    ///
    /// Twenty notifications ten seconds apart against a sixty-second budget: with
    /// ONE deadline for the whole wait this gives up at sixty seconds having read
    /// about six. If the deadline were recomputed per message it would read all
    /// twenty first, which is what the elapsed-time bound catches.
    #[tokio::test(start_paused = true)]
    async fn stepping_over_does_not_restart_the_clock() {
        let start = tokio::time::Instant::now();
        let mut conn = Scripted::new((0..20).map(|_| Ok(notification())).collect())
            .with_gap(Duration::from_secs(10));
        let err = await_update_response(&mut conn, &key()).await.unwrap_err();
        assert!(err.to_string().contains("Timeout"), "{err}");
        assert!(
            start.elapsed() <= UPDATE_RESPONSE_TIMEOUT + Duration::from_secs(10),
            "the wait ran {:?}, so the clock restarted per message",
            start.elapsed()
        );
        assert!(
            conn.reads <= 7,
            "read {} responses inside a 60s budget at 10s apart; the clock restarted",
            conn.reads
        );
    }

    /// Once the deadline has passed, nothing more is read.
    ///
    /// This binds the `remaining.is_zero()` guard, which is easy to read as
    /// belt-and-braces and is not: `tokio::time::timeout` polls the inner
    /// future BEFORE checking its own deadline, so with zero remaining an
    /// immediately-available response is returned rather than timed out. Drop
    /// the guard and the loop goes on consuming and classifying messages after
    /// it has given up, for as long as they keep arriving with no delay.
    ///
    /// Two responses thirty seconds apart use up the sixty-second budget
    /// exactly; the third is waiting with no delay at all. It must not be read.
    #[tokio::test(start_paused = true)]
    async fn nothing_is_read_after_the_deadline_passes() {
        let half = UPDATE_RESPONSE_TIMEOUT / 2;
        let mut conn = Scripted::timed(vec![
            (half, Ok(notification())),
            (half, Ok(notification())),
            (Duration::ZERO, Ok(notification())),
            (Duration::ZERO, Ok(update_answer(key()))),
        ]);
        let outcome = await_update_response(&mut conn, &key()).await;
        // NOT `unwrap_err()`: under the mutation this guard exists to catch,
        // the wait SUCCEEDS by consuming the responses queued past its
        // deadline, and `unwrap_err` would panic with its own message instead
        // of the one written here to explain what went wrong.
        assert!(
            outcome.is_err(),
            "the wait consumed a response queued past its deadline and reported \
             success; the `remaining.is_zero()` guard is what stops that"
        );
        assert_eq!(
            conn.reads, 2,
            "read {} responses; the wait kept going after its deadline",
            conn.reads
        );
    }

    /// A transport error is an answer too: stop, do not wait it out.
    #[tokio::test(start_paused = true)]
    async fn a_connection_error_stops_the_wait() {
        let start = tokio::time::Instant::now();
        let mut conn = Scripted::new(vec![Err(ClientError::from("socket died"))]);
        let err = await_update_response(&mut conn, &key()).await.unwrap_err();
        assert!(
            err.to_string().contains("Failed to receive response"),
            "{err}"
        );
        assert!(
            start.elapsed() < UPDATE_RESPONSE_TIMEOUT,
            "a dead socket must not cost the full timeout"
        );
    }

    /// A `NotFound` is a definitive answer. This is the `Some(Err(_))` outcome,
    /// and the whole reason the classifier reports three things rather than two:
    /// stepped over, this would surface as a timeout instead of as what the node
    /// said, thirty seconds later.
    #[tokio::test(start_paused = true)]
    async fn a_not_found_is_reported_rather_than_waited_out() {
        let start = tokio::time::Instant::now();
        let id = *key().id();
        let mut conn = Scripted::new(vec![
            Ok(notification()),
            Ok(HostResponse::ContractResponse(ContractResponse::NotFound {
                instance_id: id,
            })),
        ]);
        let err = await_get_response(&mut conn, id, GET_STATE_TIMEOUT)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("could not find contract"), "{err}");
        assert!(
            start.elapsed() < GET_STATE_TIMEOUT,
            "a NotFound must be reported when it arrives, not waited out"
        );
    }

    /// The GET waiter must not take somebody else's `GetResponse`. Without the
    /// key guard this returns the WRONG ROOM'S STATE, which is worse than the
    /// failure the change set out to fix.
    #[tokio::test(start_paused = true)]
    async fn a_get_response_for_another_contract_does_not_answer_ours() {
        let ours = *key().id();
        let theirs = *other_key().id();
        let mut conn = Scripted::new(vec![
            Ok(HostResponse::ContractResponse(
                ContractResponse::GetResponse {
                    key: other_key(),
                    contract: None,
                    state: WrappedState::new(b"someone else's room".to_vec()),
                },
            )),
            Ok(HostResponse::ContractResponse(
                ContractResponse::GetResponse {
                    key: key(),
                    contract: None,
                    state: WrappedState::new(b"ours".to_vec()),
                },
            )),
        ]);
        assert_ne!(ours, theirs);
        let state = await_get_response(&mut conn, ours, GET_STATE_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(
            &state[..],
            b"ours",
            "the GET returned another contract's state"
        );
    }

    /// The diagnostic the step-over would otherwise erase: stepping over is
    /// logged at `debug!`, and riverctl logs nothing by default, so a failed
    /// wait has to say for itself that the node WAS talking.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_says_what_it_stepped_over() {
        let mut conn = Scripted::new(vec![Ok(notification()), Ok(notification())]);
        let err = await_update_response(&mut conn, &key()).await.unwrap_err();
        let text = err.to_string();
        assert!(text.contains("stepped over 2 response(s)"), "{text}");
        assert!(text.contains("UpdateNotification"), "{text}");
    }

    /// And when the node really did say nothing, it says that instead.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_on_silence_says_the_node_sent_nothing() {
        let mut conn = Scripted::new(vec![]);
        let err = await_update_response(&mut conn, &key()).await.unwrap_err();
        assert!(err.to_string().contains("the node sent nothing"), "{err}");
    }

    /// A room in a scratch `rooms.json`, stored under `old_key`.
    ///
    /// The room-code hash is deliberately left unset: with it set, every load
    /// regenerates the stored key, which would hide what the migration wrote.
    fn storage_with_room(old_key: &ContractKey) -> (Storage, tempfile::TempDir, VerifyingKey) {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Storage::new(Some(dir.path().to_str().unwrap())).unwrap();
        let owner_sk = SigningKey::from_bytes(&[7u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        storage
            .add_room(&owner_vk, &owner_sk, ChatRoomStateV1::default(), old_key)
            .unwrap();
        (storage, dir, owner_vk)
    }

    fn stored_key(storage: &Storage, owner_vk: &VerifyingKey) -> String {
        storage.get_room(owner_vk).unwrap().unwrap().2
    }

    fn generation_before() -> ContractKey {
        ContractKey::from_params_and_code(
            freenet_stdlib::prelude::Parameters::from(vec![9u8]),
            freenet_stdlib::prelude::ContractCode::from(vec![9u8, 9, 9]),
        )
    }

    /// freenet/river#689, read back from disk. Another room's notification,
    /// a notification for the new contract itself, and another contract's
    /// `PutResponse` all arrive before the migration's own answer. None of
    /// them may end the wait, and the key stored is the one we PUT.
    #[tokio::test(start_paused = true)]
    async fn the_migration_records_only_the_key_it_put() {
        let (storage, _dir, owner_vk) = storage_with_room(&generation_before());
        let mut conn = Scripted::new(vec![
            Ok(notification_for(other_key())),
            Ok(notification_for(key())),
            Ok(HostResponse::ContractResponse(
                ContractResponse::PutResponse { key: other_key() },
            )),
            Ok(HostResponse::ContractResponse(
                ContractResponse::PutResponse { key: key() },
            )),
        ]);
        await_migration_and_record(&storage, &mut conn, &owner_vk, &key())
            .await
            .expect("our own PutResponse must answer the migration");
        assert_eq!(
            conn.reads, 4,
            "the wait ended before the migration's own answer arrived"
        );
        assert_eq!(stored_key(&storage, &owner_vk), key().id().to_string());
    }

    /// The exact #689 shape: the only thing the node sends is a notification
    /// for another contract. That used to be reported as a successful merge,
    /// with the notification's key written to `rooms.json`. It must now time
    /// out and leave the stored key alone.
    #[tokio::test(start_paused = true)]
    async fn a_lone_notification_for_another_contract_records_nothing() {
        let before = generation_before();
        let (storage, _dir, owner_vk) = storage_with_room(&before);
        let mut conn = Scripted::new(vec![Ok(notification_for(other_key()))]);
        let err = await_migration_and_record(&storage, &mut conn, &owner_vk, &key())
            .await
            .expect_err("another contract's notification must not answer the migration");
        assert!(
            err.to_string()
                .contains("Timeout waiting for migration PUT response"),
            "{err}"
        );
        assert_eq!(stored_key(&storage, &owner_vk), before.id().to_string());
    }

    /// Nor does a notification for the new contract on its own. It comes from
    /// a subscription, and the PUT's own answer still follows it, so taking it
    /// as the answer would strand that answer on the connection.
    #[tokio::test(start_paused = true)]
    async fn a_notification_for_the_new_contract_is_not_the_answer() {
        let before = generation_before();
        let (storage, _dir, owner_vk) = storage_with_room(&before);
        let mut conn = Scripted::new(vec![Ok(notification_for(key()))]);
        let err = await_migration_and_record(&storage, &mut conn, &owner_vk, &key())
            .await
            .expect_err("a notification is not a PUT acknowledgement");
        assert!(
            err.to_string()
                .contains("Timeout waiting for migration PUT response"),
            "{err}"
        );
        assert_eq!(conn.reads, 1);
        assert_eq!(stored_key(&storage, &owner_vk), before.id().to_string());
    }

    /// A PUT onto a contract the node already holds is answered with an
    /// `UpdateResponse` by the local executor. Before #689 the migration
    /// reported that as "Unexpected response during migration".
    #[tokio::test(start_paused = true)]
    async fn a_merge_answer_for_the_new_contract_is_recorded() {
        let (storage, _dir, owner_vk) = storage_with_room(&generation_before());
        let mut conn = Scripted::new(vec![Ok(notification_for(key())), Ok(update_answer(key()))]);
        await_migration_and_record(&storage, &mut conn, &owner_vk, &key())
            .await
            .expect("an UpdateResponse for the new contract answers a re-PUT");
        assert_eq!(conn.reads, 2);
        assert_eq!(stored_key(&storage, &owner_vk), key().id().to_string());
    }
}

#[cfg(test)]
mod ban_depth_refusal_tests {
    use super::ban_depth_refusal;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersV1};
    use river_core::room_state::ChatRoomStateV1;

    /// `riverctl` refuses to sign a ban whose issuer sits deeper in the
    /// invite tree than the ban evidence depth cap, which the contract would
    /// drop: four invites down is allowed, five is refused with a reason, a
    /// member limit below 4 lowers the cap, and the owner always may.
    #[test]
    fn a_ban_from_deeper_than_the_depth_cap_is_refused() {
        let owner = SigningKey::from_bytes(&[1; 32]);
        let owner_id: MemberId = owner.verifying_key().into();
        let chain: Vec<SigningKey> = (2..8u8).map(|b| SigningKey::from_bytes(&[b; 32])).collect();
        let mut members = Vec::new();
        let mut inviter = &owner;
        for sk in &chain {
            members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: inviter.verifying_key().into(),
                    member_vk: sk.verifying_key(),
                },
                inviter,
            ));
            inviter = sk;
        }
        let mut state = ChatRoomStateV1 {
            members: MembersV1 { members },
            ..Default::default()
        };
        state.configuration.configuration.max_members = 200;
        let id = |i: usize| -> MemberId { chain[i].verifying_key().into() };
        assert_eq!(ban_depth_refusal(&state, id(3), owner_id), None);
        let reason = ban_depth_refusal(&state, id(4), owner_id).expect("refused");
        assert!(reason.contains("at most 4 invites"), "{reason}");
        assert_eq!(ban_depth_refusal(&state, owner_id, owner_id), None);
        state.configuration.configuration.max_members = 3;
        assert!(ban_depth_refusal(&state, id(3), owner_id).is_some());
    }
    /// The ban command runs `ban_preflight`, which asks `ban_depth_refusal`
    /// for any non-owner signer and returns its reason as the error, all
    /// before the ban is signed, so a member deeper than the cap is refused
    /// rather than handed a ban the contract drops.
    #[test]
    fn the_ban_command_checks_the_depth_cap_before_signing() {
        let src = include_str!("api.rs");
        let strip = |text: &str| -> String {
            text.lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let start = src
            .find("pub async fn ban_member_with_safety(")
            .expect("the ban command exists");
        let sign_at = start
            + src[start..]
                .find("user_ban_delta(")
                .expect("the ban command signs a ban");
        assert!(
            strip(&src[start..sign_at]).contains("ban_preflight("),
            "the ban command must run ban_preflight before signing"
        );
        let pf = src
            .find("\nfn ban_preflight(")
            .expect("ban_preflight exists");
        let pf_end = pf + src[pf..].find("\n}\n").unwrap();
        let body = strip(&src[pf..pf_end]);
        assert!(
            body.contains("if me != owner_id {")
                && body
                    .contains("if let Some(reason) = ban_depth_refusal(room_state, me, owner_id)")
                && body.contains("return Err(anyhow!(reason));"),
            "ban_preflight must refuse a too-deep issuer for every target kind"
        );
    }
}

#[cfg(test)]
mod provisional_ban_tests {
    use super::*;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::{AuthorizedMember, Member, MembersDelta};
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use river_core::room_state::provisional::{
        leading_zero_bits, pow_hash, AdmissionEvidence, AuthorizedProvisionalMember, PowPolicy,
        ProvisionalDelta, ProvisionalMember, PublicRoomPolicy,
    };
    use river_core::room_state::ChatRoomParametersV1;

    fn sk(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }
    fn id(k: &SigningKey) -> MemberId {
        k.verifying_key().into()
    }

    /// A public room at 4 bits of work, with one invited member `m` and one
    /// owner deputy `d`, then a provisional member admitted under `a`.
    struct Fixture {
        owner: SigningKey,
        params: ChatRoomParametersV1,
        state: ChatRoomStateV1,
        m: SigningKey,
        d: SigningKey,
        a: SigningKey,
    }

    fn apply(f: &mut Fixture, delta: ChatRoomStateV1Delta) {
        let mut next = f.state.clone();
        next.apply_delta(&f.state.clone(), &f.params, &Some(delta))
            .expect("delta applies");
        f.state = next;
    }

    fn msg(
        owner: &SigningKey,
        k: &SigningKey,
        t: u64,
    ) -> river_core::room_state::message::AuthorizedMessageV1 {
        river_core::room_state::message::AuthorizedMessageV1::new(
            river_core::room_state::message::MessageV1 {
                room_owner: id(owner),
                author: id(k),
                time: (std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000 + t))
                    .into(),
                content: river_core::room_state::message::RoomMessageBody::public("hi".to_string()),
            },
            k,
        )
    }

    fn join_delta(f: &Fixture, k: &SigningKey) -> ChatRoomStateV1Delta {
        let bits = 4u32;
        let nonce = (0u64..)
            .find(|n| {
                leading_zero_bits(&pow_hash(&f.params.owner, &k.verifying_key(), 1, *n)) >= bits
            })
            .unwrap();
        ChatRoomStateV1Delta {
            provisional: Some(ProvisionalDelta {
                entries: vec![AuthorizedProvisionalMember::new(
                    &f.params.owner,
                    ProvisionalMember {
                        member_vk: k.verifying_key(),
                        evidence: AdmissionEvidence::Pow { nonce },
                    },
                    k,
                )],
                bans: vec![],
            }),
            member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                MemberInfo::new_public(id(k), 1, "Spammer".to_string()),
                k,
            )]),
            // A provisional entry is held only with a recent message.
            recent_messages: Some(vec![msg(&f.owner, k, 5)]),
            ..Default::default()
        }
    }

    fn fixture() -> Fixture {
        let owner = sk(200);
        let params = ChatRoomParametersV1 {
            owner: owner.verifying_key(),
        };
        let config = Configuration {
            owner_member_id: params.owner_id(),
            max_recent_messages: 40,
            max_members: 20,
            public_admission: Some(PublicRoomPolicy {
                listed: false,
                max_provisional: 5,
                max_provisional_messages: 20,
                max_provisional_bans: 5,
                pow: Some(PowPolicy {
                    difficulty_bits: 4,
                    epoch: 1,
                }),
            }),
            ..Default::default()
        };
        let state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, &owner),
            ..Default::default()
        };
        let (m, d, a) = (sk(1), sk(2), sk(10));
        let mut f = Fixture {
            owner: owner.clone(),
            params,
            state,
            m,
            d,
            a,
        };
        let invite = |k: &SigningKey| {
            AuthorizedMember::new(
                Member {
                    owner_member_id: id(&owner),
                    invited_by: id(&owner),
                    member_vk: k.verifying_key(),
                },
                &owner,
            )
        };
        let mut d_info = MemberInfo::new_public(id(&f.d), 1, "deputy".to_string());
        d_info.deputies = vec![];
        let mut owner_info = MemberInfo::new_public(id(&owner), 1, "owner".to_string());
        owner_info.deputies = vec![id(&f.d)];
        let delta = ChatRoomStateV1Delta {
            members: Some(MembersDelta::new(vec![invite(&f.m), invite(&f.d)])),
            member_info: Some(vec![
                AuthorizedMemberInfo::new(owner_info, &owner),
                AuthorizedMemberInfo::new_with_member_key(d_info, &f.d),
                AuthorizedMemberInfo::new_with_member_key(
                    MemberInfo::new_public(id(&f.m), 1, "member".to_string()),
                    &f.m,
                ),
            ]),
            // A bare invite is pruned for inactivity, so members post at once.
            recent_messages: Some(vec![msg(&owner, &f.m, 1), msg(&owner, &f.d, 2)]),
            ..Default::default()
        };
        apply(&mut f, delta);
        let join = join_delta(&f, &f.a.clone());
        apply(&mut f, join);
        assert!(
            f.state.provisional.entries.len() == 1,
            "fixture admits a: members={} info={} msgs={}",
            f.state.members.members.len(),
            f.state.member_info.member_info.len(),
            f.state.recent_messages.messages.len()
        );
        f
    }

    fn short(k: &SigningKey) -> String {
        id(k).to_string()
    }

    #[test]
    fn a_provisional_target_resolves_by_short_id_and_by_full_key_but_not_as_a_member() {
        let f = fixture();
        let a_id = id(&f.a);
        // The present-member resolver cannot see it: this was the bug.
        assert_eq!(
            resolve_deputy_target(
                &member_infos_of_present_members(&f.state),
                &[],
                &short(&f.a),
                false
            ),
            None
        );
        assert_eq!(
            resolve_provisional_target(&f.state, &short(&f.a)),
            Some(a_id)
        );
        assert_eq!(
            resolve_provisional_target(&f.state, &short(&f.a)[..4]),
            Some(a_id)
        );
        let full = bs58::encode(f.a.verifying_key().as_bytes()).into_string();
        assert_eq!(resolve_provisional_target(&f.state, &full), Some(a_id));
        assert_eq!(resolve_provisional_target(&f.state, &short(&f.m)), None);
        assert_eq!(resolve_provisional_target(&f.state, ""), None);
    }

    #[test]
    fn only_the_owner_or_an_owner_deputy_may_ban_a_provisional_member() {
        let f = fixture();
        let owner_id = id(&f.owner);
        assert!(is_owner_or_owner_deputy(&f.state, owner_id, owner_id));
        assert!(is_owner_or_owner_deputy(&f.state, id(&f.d), owner_id));
        assert!(!is_owner_or_owner_deputy(&f.state, id(&f.m), owner_id));
        assert!(!is_owner_or_owner_deputy(&f.state, id(&f.a), owner_id));
    }

    #[test]
    fn the_owner_and_a_deputy_signed_user_ban_removes_the_entry_and_the_key_cannot_rejoin() {
        for by_deputy in [false, true] {
            let mut f = fixture();
            let (banner, key) = if by_deputy {
                (id(&f.d), f.d.clone())
            } else {
                (id(&f.owner), f.owner.clone())
            };
            let delta = user_ban_delta(
                id(&f.owner),
                banner,
                &key,
                id(&f.a),
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(9),
            );
            apply(&mut f, delta);
            assert!(
                f.state.provisional.entries.is_empty(),
                "deputy={by_deputy}: entry removed"
            );
            let rejoin = join_delta(&f, &f.a.clone());
            apply(&mut f, rejoin);
            assert!(
                f.state.provisional.entries.is_empty(),
                "deputy={by_deputy}: the banned key cannot come back"
            );
        }
    }

    #[test]
    fn a_non_deputy_members_user_ban_on_a_provisional_id_changes_nothing() {
        let mut f = fixture();
        let delta = user_ban_delta(
            id(&f.owner),
            id(&f.m),
            &f.m.clone(),
            id(&f.a),
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(9),
        );
        apply(&mut f, delta);
        assert_eq!(f.state.provisional.entries.len(), 1, "inert: entry stays");
    }

    fn at(secs: u64) -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }

    fn has_msg_by(f: &Fixture, k: &SigningKey) -> bool {
        f.state
            .recent_messages
            .messages
            .iter()
            .any(|m| m.message.author == id(k))
    }

    #[test]
    fn a_provisional_target_is_banned_in_the_provisional_list_not_as_a_user_ban() {
        for by_deputy in [false, true] {
            let mut f = fixture();
            assert_eq!(ban_kind(&f.state, id(&f.a)), BanKind::Provisional);
            assert_eq!(ban_kind(&f.state, id(&f.m)), BanKind::User);
            let (banner, key) = if by_deputy {
                (id(&f.d), f.d.clone())
            } else {
                (id(&f.owner), f.owner.clone())
            };
            let delta = provisional_ban_delta(&f.params.owner, banner, &key, id(&f.a), at(9));
            assert!(delta.bans.is_none(), "no UserBan rides along");
            apply(&mut f, delta);
            assert!(f.state.provisional.entries.is_empty(), "entry removed");
            assert!(!has_msg_by(&f, &f.a), "messages removed");
            assert_eq!(f.state.provisional.bans.len(), 1, "on the provisional list");
            assert!(f.state.bans.0.is_empty(), "max_user_bans is untouched");
            let join = join_delta(&f, &f.a.clone());
            apply(&mut f, join);
            assert!(f.state.provisional.entries.is_empty(), "the key is blocked");
        }
    }

    #[test]
    fn a_member_is_still_banned_with_a_user_ban() {
        let mut f = fixture();
        let delta = user_ban_delta(
            id(&f.owner),
            id(&f.owner),
            &f.owner.clone(),
            id(&f.m),
            at(9),
        );
        assert!(delta.provisional.is_none());
        apply(&mut f, delta);
        assert_eq!(f.state.bans.0.len(), 1);
        assert!(f.state.provisional.bans.is_empty());
    }

    #[test]
    fn a_room_with_no_provisional_ban_budget_refuses_instead_of_falling_back() {
        let mut f = fixture();
        assert!(provisional_ban_refusal(&f.state).is_none());
        let mut config = f.state.configuration.configuration.clone();
        config
            .public_admission
            .as_mut()
            .expect("policy")
            .max_provisional_bans = 0;
        f.state.configuration = AuthorizedConfigurationV1::new(config, &f.owner);
        let msg = provisional_ban_refusal(&f.state).expect("refused");
        assert!(msg.contains("max_provisional_bans"), "{msg}");
    }

    #[test]
    fn sponsoring_keeps_the_key_and_messages_and_supersedes_the_entry() {
        // Signed by the owner, and by an ordinary (probation) member.
        for by_member in [false, true] {
            let mut f = fixture();
            let (me, key) = if by_member {
                (id(&f.m), f.m.clone())
            } else {
                (id(&f.owner), f.owner.clone())
            };
            let (target, vk) =
                sponsor_preflight(&f.state, me, id(&f.owner), &short(&f.a)).expect("allowed");
            assert_eq!(target, id(&f.a));
            assert_eq!(vk, f.a.verifying_key());
            let delta = sponsor_delta(id(&f.owner), me, &key, vk);
            apply(&mut f, delta);
            let held = f
                .state
                .members
                .members
                .iter()
                .find(|m| m.member.id() == id(&f.a))
                .expect("now a member");
            assert_eq!(held.member.invited_by, me, "invited_by is the signer");
            assert_eq!(held.member.member_vk, f.a.verifying_key());
            assert!(f.state.provisional.entries.is_empty(), "entry superseded");
            assert!(has_msg_by(&f, &f.a), "messages kept");
            assert!(
                f.state
                    .member_info
                    .member_info
                    .iter()
                    .any(|i| i.member_info.member_id == id(&f.a)),
                "member_info kept"
            );
        }
    }

    #[test]
    fn sponsor_refuses_banned_keys_non_provisional_targets_and_unknown_ids() {
        let f = fixture();
        let owner_id = id(&f.owner);
        // A present member is not a provisional target.
        let err = sponsor_preflight(&f.state, owner_id, owner_id, &short(&f.m)).unwrap_err();
        assert!(
            err.to_string().contains("not a provisional member"),
            "{err}"
        );
        assert!(sponsor_preflight(&f.state, owner_id, owner_id, "ZZZZZZZZ").is_err());
        // A provisional ban on the key.
        let mut banned = f.state.clone();
        let pb = provisional_ban_delta(&f.params.owner, owner_id, &f.owner, id(&f.a), at(9))
            .provisional
            .unwrap();
        banned.provisional.bans = pb.bans;
        let err = sponsor_preflight(&banned, owner_id, owner_id, &short(&f.a)).unwrap_err();
        assert!(err.to_string().contains("banned"), "{err}");
        // A UserBan on the key.
        let mut banned = f.state.clone();
        banned.bans.0 = user_ban_delta(owner_id, owner_id, &f.owner, id(&f.a), at(9))
            .bans
            .unwrap();
        let err = sponsor_preflight(&banned, owner_id, owner_id, &short(&f.a)).unwrap_err();
        assert!(err.to_string().contains("banned"), "{err}");
        // A signer who is neither owner nor member.
        let err = sponsor_preflight(&f.state, id(&f.a), owner_id, &short(&f.a)).unwrap_err();
        assert!(
            err.to_string().contains("owner or a present member"),
            "{err}"
        );
    }

    #[test]
    fn sponsor_refuses_at_ninety_percent_of_max_members_and_prints_the_counts() {
        let mut f = fixture();
        let owner_id = id(&f.owner);
        let set_max = |f: &mut Fixture, max: usize| {
            let mut config = f.state.configuration.configuration.clone();
            config.max_members = max;
            f.state.configuration = AuthorizedConfigurationV1::new(config, &f.owner);
        };
        set_max(&mut f, 22);
        assert!(sponsor_preflight(&f.state, owner_id, owner_id, &short(&f.a)).is_ok());
        set_max(&mut f, 2);
        let err = sponsor_preflight(&f.state, owner_id, owner_id, &short(&f.a))
            .unwrap_err()
            .to_string();
        assert!(err.contains("2 of 2"), "{err}");
        // Exactly 90%: 9 of 10 held refuses, 9 of 11 does not.
        push_chain(&mut f, &[60, 61, 62, 63, 64, 65, 66]);
        assert_eq!(f.state.members.members.len(), 9);
        set_max(&mut f, 10);
        assert!(sponsor_preflight(&f.state, owner_id, owner_id, &short(&f.a)).is_err());
        set_max(&mut f, 11);
        assert!(sponsor_preflight(&f.state, owner_id, owner_id, &short(&f.a)).is_ok());
    }

    #[test]
    fn a_sponsored_member_survives_a_difficulty_raise_that_removes_the_entry() {
        let raise = |f: &Fixture| {
            let mut config = f.state.configuration.configuration.clone();
            config.configuration_version += 1;
            config
                .public_admission
                .as_mut()
                .unwrap()
                .pow
                .as_mut()
                .unwrap()
                .difficulty_bits = 30;
            ChatRoomStateV1Delta {
                configuration: Some(AuthorizedConfigurationV1::new(config, &f.owner)),
                ..Default::default()
            }
        };
        // Control: unsponsored, the entry goes with the raise.
        let mut control = fixture();
        let d = raise(&control);
        apply(&mut control, d);
        assert!(control.state.provisional.entries.is_empty());
        assert!(!has_msg_by(&control, &control.a));
        // Sponsored: the member stays.
        let mut f = fixture();
        let owner_id = id(&f.owner);
        let (_, vk) = sponsor_preflight(&f.state, owner_id, owner_id, &short(&f.a)).unwrap();
        let sponsor = sponsor_delta(owner_id, owner_id, &f.owner.clone(), vk);
        apply(&mut f, sponsor);
        let d = raise(&f);
        apply(&mut f, d);
        assert!(f
            .state
            .members
            .members
            .iter()
            .any(|m| m.member.id() == id(&f.a)));
        assert!(has_msg_by(&f, &f.a));
    }

    #[test]
    fn plan_ban_routes_each_target_to_its_own_list() {
        let f = fixture();
        let (kind, d) = plan_ban(
            &f.state,
            &f.params.owner,
            id(&f.owner),
            &f.owner,
            id(&f.a),
            at(9),
        )
        .unwrap();
        assert_eq!(kind, BanKind::Provisional);
        assert!(
            d.bans.is_none(),
            "a provisional target never gets a UserBan"
        );
        assert_eq!(d.provisional.expect("provisional delta").bans.len(), 1);
        let (kind, d) = plan_ban(
            &f.state,
            &f.params.owner,
            id(&f.owner),
            &f.owner,
            id(&f.m),
            at(9),
        )
        .unwrap();
        assert_eq!(kind, BanKind::User);
        assert!(d.provisional.is_none());
        assert_eq!(d.bans.expect("user ban").len(), 1);
    }

    #[test]
    fn ban_held_check_passes_when_the_ban_lands_and_fails_when_a_full_list_drops_it() {
        // Lands.
        let mut f = fixture();
        let d = provisional_ban_delta(&f.params.owner, id(&f.owner), &f.owner, id(&f.a), at(9));
        apply(&mut f, d);
        assert!(ban_held_check(&f.state, BanKind::Provisional, id(&f.a)).is_ok());
        // Not applied at all: the entry is still there.
        let f2 = fixture();
        let err = ban_held_check(&f2.state, BanKind::Provisional, id(&f2.a)).unwrap_err();
        assert!(err.to_string().contains("not retained"), "{err}");
        // A deputy's ban into a list full of owner bans is dropped.
        let mut f3 = fixture();
        for n in 100u8..105 {
            let d = provisional_ban_delta(
                &f3.params.owner,
                id(&f3.owner),
                &f3.owner,
                id(&sk(n)),
                at(5),
            );
            apply(&mut f3, d);
        }
        assert_eq!(f3.state.provisional.bans.len(), 5);
        let d = provisional_ban_delta(&f3.params.owner, id(&f3.d), &f3.d, id(&f3.a), at(9));
        apply(&mut f3, d);
        let err = ban_held_check(&f3.state, BanKind::Provisional, id(&f3.a)).unwrap_err();
        assert!(
            err.to_string().contains("provisional ban list full"),
            "{err}"
        );
        // User bans: removed member passes, a member still present fails.
        let mut f4 = fixture();
        assert!(ban_held_check(&f4.state, BanKind::User, id(&f4.m)).is_err());
        let d = user_ban_delta(
            id(&f4.owner),
            id(&f4.owner),
            &f4.owner.clone(),
            id(&f4.m),
            at(9),
        );
        apply(&mut f4, d);
        assert!(ban_held_check(&f4.state, BanKind::User, id(&f4.m)).is_ok());
    }

    #[test]
    fn an_ambiguous_short_id_is_refused_for_sponsor_and_ban_with_the_candidates() {
        let mut f = fixture();
        let first = |k: &SigningKey| short(k).chars().next().unwrap();
        let b = (11u8..255)
            .map(sk)
            .find(|k| first(k) == first(&f.a) && id(k) != id(&f.a))
            .expect("a second key sharing a first character");
        let join = join_delta(&f, &b);
        apply(&mut f, join);
        assert_eq!(f.state.provisional.entries.len(), 2);
        let input = first(&f.a).to_string();
        let owner_id = id(&f.owner);
        let err = sponsor_preflight(&f.state, owner_id, owner_id, &input)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&short(&f.a)) && err.contains(&short(&b)),
            "{err}"
        );
        let err = ban_preflight(
            &f.state,
            owner_id,
            &f.params.owner,
            &input,
            BanSafety::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(&short(&f.a)) && err.contains(&short(&b)),
            "{err}"
        );
        // The full key still names one.
        let full = bs58::encode(f.a.verifying_key().as_bytes()).into_string();
        assert!(sponsor_preflight(&f.state, owner_id, owner_id, &full).is_ok());
        assert!(ban_preflight(
            &f.state,
            owner_id,
            &f.params.owner,
            &full,
            BanSafety::default()
        )
        .is_ok());
        // Padded full-key input is trimmed before the key check, as the id
        // resolver trims it.
        let padded = format!("  {full}\n");
        assert!(sponsor_preflight(&f.state, owner_id, owner_id, &padded).is_ok());
    }

    fn safety(exact: bool, desc: bool, dep: bool) -> BanSafety {
        BanSafety {
            require_exact_member_id: exact,
            require_no_descendants: desc,
            require_not_deputy: dep,
        }
    }

    /// Add a chain of invited members below the owner, `depth` long, and return
    /// the keys (first is invited by the owner). Pushed straight into state:
    /// the preflight only reads it.
    fn push_chain(f: &mut Fixture, seeds: &[u8]) -> Vec<SigningKey> {
        let mut prev = f.owner.clone();
        let mut keys = Vec::new();
        for s in seeds {
            let k = sk(*s);
            f.state.members.members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: id(&f.owner),
                    invited_by: id(&prev),
                    member_vk: k.verifying_key(),
                },
                &prev,
            ));
            f.state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new_with_member_key(
                    MemberInfo::new_public(id(&k), 1, format!("c{s}")),
                    &k,
                ));
            prev = k.clone();
            keys.push(k);
        }
        keys
    }

    /// Make `k` an owner deputy by republishing the owner's record.
    fn grant_owner_deputy(f: &mut Fixture, k: &SigningKey) {
        let mut info = MemberInfo::new_public(id(&f.owner), 9, "owner".to_string());
        info.deputies = vec![id(&f.d), id(k)];
        f.state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new(info, &f.owner));
    }

    #[test]
    fn preflight_resolves_both_target_kinds_for_the_owner() {
        let f = fixture();
        let owner_id = id(&f.owner);
        let none = BanSafety::default();
        assert_eq!(
            ban_preflight(&f.state, owner_id, &f.params.owner, &short(&f.a), none).unwrap(),
            id(&f.a)
        );
        assert_eq!(
            ban_preflight(&f.state, owner_id, &f.params.owner, &short(&f.m), none).unwrap(),
            id(&f.m)
        );
        assert!(ban_preflight(&f.state, owner_id, &f.params.owner, "ZZZZZZZZ", none).is_err());
    }

    #[test]
    fn the_require_flags_are_vacuous_for_a_provisional_target_and_enforced_for_members() {
        let mut f = fixture();
        let owner_id = id(&f.owner);
        let all = safety(true, true, true);
        // Provisional: all three hold (exact id given, no descendants, no deputy).
        assert!(ban_preflight(&f.state, owner_id, &f.params.owner, &short(&f.a), all).is_ok());
        // A prefix is not an exact id, for either kind.
        assert!(ban_preflight(
            &f.state,
            owner_id,
            &f.params.owner,
            &short(&f.a)[..5],
            safety(true, false, false)
        )
        .is_err());
        // Members: a deputy is refused under require_not_deputy ...
        assert!(ban_preflight(
            &f.state,
            owner_id,
            &f.params.owner,
            &short(&f.d),
            safety(false, false, true)
        )
        .is_err());
        // ... and a member with descendants under require_no_descendants.
        let chain = push_chain(&mut f, &[40, 41]);
        let err = ban_preflight(
            &f.state,
            owner_id,
            &f.params.owner,
            &short(&chain[0]),
            safety(false, true, false),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("descendants"), "{err}");
        // A leaf member passes.
        assert!(ban_preflight(
            &f.state,
            owner_id,
            &f.params.owner,
            &short(&chain[1]),
            safety(true, true, true)
        )
        .is_ok());
    }

    /// `m`'s ban under `--require-no-descendants`, by the owner.
    fn ban_m_without_descendants(f: &Fixture) -> Result<MemberId> {
        ban_preflight(
            &f.state,
            id(&f.owner),
            &f.params.owner,
            &short(&f.m),
            safety(true, true, false),
        )
    }

    /// A member pruned for inactivity whose record the room keeps for a ban
    /// they issued is still in the ban's reach: it voids that ban and keeps
    /// them out. `members` alone does not show them.
    #[test]
    fn require_no_descendants_counts_a_pruned_descendant_kept_as_ban_evidence() {
        let mut f = fixture();
        assert!(ban_m_without_descendants(&f).is_ok());
        f.state.ban_evidence.members.push(AuthorizedMember::new(
            Member {
                owner_member_id: id(&f.owner),
                invited_by: id(&f.m),
                member_vk: sk(40).verifying_key(),
            },
            &f.m,
        ));
        let err = ban_m_without_descendants(&f).unwrap_err().to_string();
        assert!(err.contains("would remove 1 descendants"), "{err}");
        assert!(err.contains("not in the room now: 1"), "{err}");
    }

    /// A descendant another ban already removed loses nothing more, so they do
    /// not stop a moderator from banning whoever invited them. Goes through
    /// `apply_delta`, so the evidence is what a real room would hold.
    #[test]
    fn require_no_descendants_ignores_a_descendant_already_banned() {
        let mut f = fixture();
        let x = sk(40);
        let join = ChatRoomStateV1Delta {
            members: Some(MembersDelta::new(vec![AuthorizedMember::new(
                Member {
                    owner_member_id: id(&f.owner),
                    invited_by: id(&f.m),
                    member_vk: x.verifying_key(),
                },
                &f.m,
            )])),
            recent_messages: Some(vec![msg(&f.owner, &x, 6)]),
            ..Default::default()
        };
        apply(&mut f, join);
        assert!(ban_m_without_descendants(&f).is_err(), "x is present");

        let ban = user_ban_delta(
            id(&f.owner),
            id(&f.d),
            &f.d,
            id(&x),
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_010),
        );
        apply(&mut f, ban);
        let held: Vec<MemberId> = f
            .state
            .ban_evidence
            .members
            .iter()
            .map(|r| r.member.id())
            .collect();
        assert_eq!(held, vec![id(&x)], "the room keeps x's record for the ban");
        ban_m_without_descendants(&f).expect("x is already banned");
    }

    #[test]
    fn a_non_deputy_is_refused_for_a_provisional_target() {
        let f = fixture();
        let err = ban_preflight(
            &f.state,
            id(&f.m),
            &f.params.owner,
            &short(&f.a),
            BanSafety::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("provisional"), "{err}");
        // An owner deputy near the owner is accepted.
        assert!(ban_preflight(
            &f.state,
            id(&f.d),
            &f.params.owner,
            &short(&f.a),
            BanSafety::default()
        )
        .is_ok());
    }

    #[test]
    fn a_deputy_beyond_the_depth_cap_is_refused_for_both_target_kinds() {
        let mut f = fixture();
        // Cap is min(max_members = 20, 4) = 4 invites below the owner; the
        // sixth link in the chain is deeper than that.
        let chain = push_chain(&mut f, &[50, 51, 52, 53, 54, 55]);
        let deep = chain[5].clone();
        grant_owner_deputy(&mut f, &deep);
        let owner_id = id(&f.owner);
        assert!(is_owner_or_owner_deputy(&f.state, id(&deep), owner_id));
        let err = ban_preflight(
            &f.state,
            id(&deep),
            &f.params.owner,
            &short(&f.a),
            BanSafety::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("invites below the room owner"), "{err}");
        // The member path was already refused; the same message.
        let err = ban_preflight(
            &f.state,
            id(&deep),
            &f.params.owner,
            &short(&f.m),
            BanSafety::default(),
        );
        assert!(err.is_err());
        // A shallow owner deputy (`d`) is fine, and so is the owner.
        assert!(ban_preflight(
            &f.state,
            id(&f.d),
            &f.params.owner,
            &short(&f.a),
            BanSafety::default()
        )
        .is_ok());
    }

    /// riverctl keeps its own copy of the sponsor rule (see `sponsor_preflight`).
    /// It must accept and refuse exactly what the shared rule does, for the
    /// same reason, and sign the same bytes.
    #[test]
    fn the_cli_copy_agrees_with_the_shared_sponsor_rule() {
        use river_core::room_state::admission::sponsor::{self, SponsorRefusal};

        // What each side concluded: the target key, or the kind of refusal.
        fn shared(r: Result<VerifyingKey, SponsorRefusal>) -> Result<VerifyingKey, &'static str> {
            r.map_err(|e| match e {
                SponsorRefusal::NotASponsor => "not a sponsor",
                SponsorRefusal::NotANewcomer(_) => "not a newcomer",
                SponsorRefusal::Banned(_) => "banned",
                SponsorRefusal::NoSingleKey(_) => "no single key",
                SponsorRefusal::KeyMismatch(_) => "key mismatch",
                SponsorRefusal::RoomNearlyFull { .. } => "nearly full",
            })
        }
        fn cli(r: Result<(MemberId, VerifyingKey)>) -> Result<VerifyingKey, &'static str> {
            r.map(|(_, vk)| vk).map_err(|e| {
                let e = e.to_string();
                [
                    ("owner or a present member", "not a sponsor"),
                    ("not a provisional member", "not a newcomer"),
                    ("is banned", "banned"),
                    ("no single provisional key", "no single key"),
                    ("does not match the provisional entry", "key mismatch"),
                    ("90% or more", "nearly full"),
                ]
                .into_iter()
                .find(|(text, _)| e.contains(text))
                .map(|(_, kind)| kind)
                .unwrap_or_else(|| panic!("unclassified refusal: {e}"))
            })
        }
        // Both sides on one state: `signer` sponsors the entry `target_key`
        // names, typed as a short id, or as a full key when `typed` is given.
        let both = |state: &ChatRoomStateV1,
                    owner: &VerifyingKey,
                    signer: &VerifyingKey,
                    target: MemberId,
                    typed: Option<VerifyingKey>| {
            let input = match typed {
                Some(k) => bs58::encode(k.as_bytes()).into_string(),
                None => target.to_string(),
            };
            let c = cli(sponsor_preflight(
                state,
                signer.into(),
                owner.into(),
                &input,
            ));
            let s = shared(sponsor::sponsor_preflight(
                state,
                owner,
                signer,
                target,
                typed.as_ref(),
            ));
            assert_eq!(c, s, "cli and shared rule disagree on {input}");
            c
        };
        let set_max = |f: &mut Fixture, max: usize| {
            let mut config = f.state.configuration.configuration.clone();
            config.max_members = max;
            f.state.configuration = AuthorizedConfigurationV1::new(config, &f.owner);
        };

        let f = fixture();
        let owner = f.params.owner;
        let a = id(&f.a);
        // Accepted, by the owner and by a member, by short id and by full key.
        for signer in [owner, f.m.verifying_key()] {
            assert_eq!(
                both(&f.state, &owner, &signer, a, None),
                Ok(f.a.verifying_key())
            );
            assert_eq!(
                both(&f.state, &owner, &signer, a, Some(f.a.verifying_key())),
                Ok(f.a.verifying_key())
            );
        }
        // A newcomer, or a stranger, cannot sponsor.
        assert_eq!(
            both(&f.state, &owner, &f.a.verifying_key(), a, None),
            Err("not a sponsor")
        );
        assert_eq!(
            both(&f.state, &owner, &sk(77).verifying_key(), a, None),
            Err("not a sponsor")
        );
        // A member, and an id with no entry, are not newcomers.
        assert_eq!(
            both(&f.state, &owner, &owner, id(&f.m), None),
            Err("not a newcomer")
        );
        assert_eq!(
            both(&f.state, &owner, &owner, id(&sk(77)), None),
            Err("not a newcomer")
        );
        // Banned as a newcomer, and banned as a member.
        let mut banned = f.state.clone();
        banned.provisional.bans = provisional_ban_delta(&owner, id(&f.owner), &f.owner, a, at(9))
            .provisional
            .unwrap()
            .bans;
        assert_eq!(both(&banned, &owner, &owner, a, None), Err("banned"));
        let mut banned = f.state.clone();
        banned.bans.0 = user_ban_delta(id(&f.owner), id(&f.owner), &f.owner, a, at(9))
            .bans
            .unwrap();
        assert_eq!(both(&banned, &owner, &owner, a, None), Err("banned"));
        // Two entries for one id.
        let mut two = f.state.clone();
        let dup = two.provisional.entries[0].clone();
        two.provisional.entries.push(dup);
        assert_eq!(both(&two, &owner, &owner, a, None), Err("no single key"));
        // A full key that hashes to the entry's id but is another key.
        // `MemberId` is a base-31 polynomial hash, so raising one byte by 1
        // and lowering the next by 31 keeps it.
        let bytes = f.a.verifying_key().to_bytes();
        let other = (0..31)
            .filter(|i| bytes[*i] < 255 && bytes[i + 1] >= 31)
            .find_map(|i| {
                let mut b = bytes;
                b[i] += 1;
                b[i + 1] -= 31;
                VerifyingKey::from_bytes(&b).ok()
            })
            .expect("a colliding key");
        assert_ne!(other, f.a.verifying_key());
        assert_eq!(MemberId::from(&other), a);
        assert_eq!(
            both(&f.state, &owner, &owner, a, Some(other)),
            Err("key mismatch")
        );
        // The 90% boundary: 9 members held (2 + a chain of 7).
        let mut f = fixture();
        push_chain(&mut f, &[60, 61, 62, 63, 64, 65, 66]);
        assert_eq!(f.state.members.members.len(), 9);
        for (max, expected) in [
            (2, Err("nearly full")),
            (10, Err("nearly full")),
            (11, Ok(f.a.verifying_key())),
            (20, Ok(f.a.verifying_key())),
        ] {
            set_max(&mut f, max);
            assert_eq!(
                both(&f.state, &owner, &owner, a, None),
                expected,
                "max {max}"
            );
        }
        // The signed delta, byte for byte, for the owner and for a member.
        for key in [f.owner.clone(), f.m.clone()] {
            let encode = |d: &ChatRoomStateV1Delta| {
                let mut buf = Vec::new();
                ciborium::ser::into_writer(d, &mut buf).unwrap();
                buf
            };
            let ours = sponsor_delta(id(&f.owner), id(&key), &key, f.a.verifying_key());
            let theirs = sponsor::sponsor_delta(&owner, &key, f.a.verifying_key());
            assert_eq!(encode(&ours), encode(&theirs));
        }
    }
}

#[cfg(test)]
mod send_time_tests {
    use super::*;
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    use std::time::{Duration, SystemTime};

    fn owner() -> SigningKey {
        SigningKey::from_bytes(&[9u8; 32])
    }

    /// A room whose newest message, by the owner, is dated `ahead` from now.
    fn room_with_message_ahead(ahead: Duration) -> (ChatRoomStateV1, AuthorizedMessageV1) {
        let sk = owner();
        let target = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId::from(sk.verifying_key()),
                author: author_member_id(&sk),
                time: crate::signed_time::send_time(crate::signed_time::now(), None)
                    .checked_add(ahead)
                    .unwrap()
                    .into(),
                content: RoomMessageBody::public("question".into()),
            },
            &sk,
        );
        let mut state = ChatRoomStateV1::default();
        state.recent_messages.messages.push(target.clone());
        (state, target)
    }

    /// freenet/river#1253: a reply built against a room with a message ahead of this clock
    /// sorts after it under the room's `(time, id)` order.
    #[test]
    fn a_reply_to_a_future_dated_message_sorts_after_it() {
        let (mut state, target) = room_with_message_ahead(Duration::from_secs(15));
        let sk = SigningKey::from_bytes(&[3u8; 32]);
        let reply = new_message(
            &state,
            &owner().verifying_key(),
            &sk,
            RoomMessageBody::reply("answer".into(), target.id(), "O".into(), "question".into()),
        );
        assert_eq!(
            reply.time,
            target.message.time + Duration::from_millis(1),
            "stamped one millisecond after the message it answers"
        );
        state
            .recent_messages
            .messages
            .push(AuthorizedMessageV1::new(reply, &sk));
        state
            .recent_messages
            .messages
            .sort_by_key(|m| m.order_key());
        assert_eq!(state.recent_messages.messages[0].id(), target.id());
    }

    #[test]
    fn a_message_far_ahead_is_ignored_and_stamped_now() {
        let (state, _) = room_with_message_ahead(Duration::from_secs(3600));
        let before = SystemTime::now();
        let m = new_message(
            &state,
            &owner().verifying_key(),
            &owner(),
            RoomMessageBody::public("x".into()),
        );
        let t: SystemTime = m.time.into();
        assert!(t + Duration::from_millis(1) >= before && t <= SystemTime::now());
    }

    #[test]
    fn an_empty_room_is_stamped_now() {
        let before = SystemTime::now();
        let m = new_message(
            &ChatRoomStateV1::default(),
            &owner().verifying_key(),
            &owner(),
            RoomMessageBody::public("x".into()),
        );
        let t: SystemTime = m.time.into();
        assert!(t + Duration::from_millis(1) >= before && t <= SystemTime::now());
    }
}

/// Signing with a key other than the room's stored identity (`--signing-key`,
/// `--signing-key-file`) must not use that identity's membership or nickname.
#[cfg(test)]
mod rejoin_identity_tests {
    use super::*;
    use river_core::room_state::member::Member;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    /// A client whose config directory is `dir`, connected to a listener that
    /// accepts the connection and then says nothing.
    async fn client(
        dir: &tempfile::TempDir,
        signing_key_override: Option<SigningKey>,
    ) -> ApiClient {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            std::future::pending::<()>().await;
        });
        ApiClient::new_with_signing_key_override(
            &url,
            Config::default(),
            Some(dir.path().to_str().unwrap()),
            signing_key_override,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn only_the_stored_identity_rejoins_with_its_credentials() {
        let (owner, stored, other) = (key(1), key(2), key(3));
        let owner_vk = owner.verifying_key();
        let dir = tempfile::TempDir::new().unwrap();
        let membership = AuthorizedMember::new(
            Member {
                owner_member_id: MemberId::from(&owner_vk),
                invited_by: MemberId::from(&owner_vk),
                member_vk: stored.verifying_key(),
            },
            &owner,
        );
        // Everyone but the owner has been pruned.
        let state = ChatRoomStateV1::default();

        let api = client(&dir, None).await;
        api.storage
            .add_room(
                &owner_vk,
                &stored,
                state.clone(),
                &compute_contract_key(&owner_vk), // bundled-wasm-ok: offline test fixture
            )
            .unwrap();
        api.storage
            .store_authorized_member(&owner_vk, &membership, &[])
            .unwrap();
        api.storage
            .update_self_nickname(&owner_vk, &stored, "Alice")
            .unwrap();

        // The stored identity rejoins as itself.
        let (members, info) = api.build_rejoin_delta(&state, &owner_vk, &stored);
        assert!(members.is_some());
        assert_eq!(
            info.unwrap()[0].member_info.member_id,
            MemberId::from(&stored.verifying_key())
        );

        // Another key, given inline (`--signing-key`), gets nothing.
        let (members, info) = api.build_rejoin_delta(&state, &owner_vk, &other);
        assert!(members.is_none(), "added the stored member for another key");
        assert!(
            info.is_none(),
            "signed the stored nickname with another key"
        );

        // Nor does one that replaces the stored key (`--signing-key-file`).
        let api = client(&dir, Some(other)).await;
        let (signing_key, _, _) = api.storage.get_room(&owner_vk).unwrap().unwrap();
        let (members, info) = api.build_rejoin_delta(&state, &owner_vk, &signing_key);
        assert!(members.is_none() && info.is_none());
    }
}
