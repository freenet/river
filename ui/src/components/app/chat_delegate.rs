use crate::components::app::{CURRENT_ROOM, ROOMS, WEB_API};
use crate::room_data::{RoomData, RoomSlot, RoomsMeta};
use dioxus::logger::tracing::{debug, error, info, warn};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::client_api::ClientRequest::DelegateOp;
use freenet_stdlib::client_api::DelegateRequest;
use freenet_stdlib::prelude::{
    CodeHash, Delegate, DelegateCode, DelegateContainer, DelegateKey, DelegateWasmAPIVersion,
    Parameters,
};
use futures::channel::oneshot;
use futures::future::{select, Either};
use river_core::chat_delegate::{
    CasStoreResult, ChatDelegateKey, ChatDelegateRequestMsg, ChatDelegateResponseMsg,
    HiddenDmThreadEntry, OutboundDmEntry, OutboundDmStore, RequestId, RoomKey,
};
use river_core::room_state::direct_messages::{PurgeToken, MAX_DM_MESSAGES_PER_PAIR};
use river_core::room_state::member::MemberId;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

// Legacy single-blob rooms key. Still read for the one-time client-side
// migration into per-room keys (and for legacy-delegate migration); no longer
// written. Per-room storage uses `room:<base58(owner_vk)>` keys + `rooms_meta`
// (freenet/river#345 / #65).
pub const ROOMS_STORAGE_KEY: &[u8] = b"rooms_data";

/// Delegate key holding the list-level [`RoomsMeta`] (current room, per-room
/// notification prefs, room order). Membership/tombstones live in the per-room
/// `room:<vk>` keys.
pub const ROOMS_META_KEY: &[u8] = b"rooms_meta";

/// Prefix for per-room delegate keys: `room:<base58(owner_vk)>`. Base58, NOT
/// raw bytes — the delegate's `create_origin_key` is utf8-lossy, so a raw
/// 32-byte VK would be corrupted.
pub const ROOM_KEY_PREFIX: &str = "room:";

/// Build the per-room delegate key for a room owner verifying key.
pub fn room_storage_key(owner_vk: &ed25519_dalek::VerifyingKey) -> Vec<u8> {
    format!(
        "{ROOM_KEY_PREFIX}{}",
        bs58::encode(owner_vk.to_bytes()).into_string()
    )
    .into_bytes()
}

/// Parse a per-room delegate key back into its owner verifying key, or `None`
/// if `key` isn't a well-formed `room:<base58(vk)>` key.
pub fn parse_room_storage_key(key: &[u8]) -> Option<ed25519_dalek::VerifyingKey> {
    let s = std::str::from_utf8(key).ok()?;
    let b58 = s.strip_prefix(ROOM_KEY_PREFIX)?;
    let bytes = bs58::decode(b58).into_vec().ok()?;
    let arr: [u8; 32] = bytes.try_into().ok()?;
    ed25519_dalek::VerifyingKey::from_bytes(&arr).ok()
}

// Re-export so other UI modules don't have to reach into `river_core` for the key.
pub use river_core::chat_delegate::OUTBOUND_DMS_STORAGE_KEY;

/// Cached `DelegateKey` for the chat delegate.
///
/// The delegate WASM is `include_bytes!`-bundled, so the bytes are
/// `'static` and the derived key is invariant for the entire session.
/// Computing it requires allocating the 710 KB WASM as a `Vec<u8>` and
/// BLAKE3-hashing it. Previously every `send_delegate_request` (and a
/// few other paths) repeated that work per call — on cold open with N
/// rooms that adds up to tens of MB of pure waste in the burst window
/// (freenet/river#246). Computing it once via `LazyLock` removes that
/// contribution entirely.
static CHAT_DELEGATE_KEY: LazyLock<DelegateKey> = LazyLock::new(|| {
    let bytes = include_bytes!("../../../public/contracts/chat_delegate.wasm");
    let delegate_code = DelegateCode::from(bytes.to_vec());
    let params = Parameters::from(Vec::<u8>::new());
    let delegate = Delegate::from((&delegate_code, &params));
    delegate.key().clone()
});

/// Bundled coalesce-state for one save path. The three correlated
/// pieces (mutex, dirty flag, last-result store) must agree on which
/// path they belong to — packing them into a struct makes mismatches
/// across call sites impossible at the type level (skeptical-review
/// M3 on PR #311). Each save path declares one `static` of this type
/// and hands a `&CoalesceState` to [`coalesce_save`].
struct CoalesceState {
    /// Serializes the critical section so at most one save runs at a
    /// time. `futures::lock::Mutex` (async-aware) is held across the
    /// entire dirty-check loop, which closes the TOCTOU window the
    /// earlier `IN_FLIGHT` + `DIRTY` atomic-pair shape had on PR #259:
    /// in that window a concurrent caller could see `IN_FLIGHT==true`,
    /// set `DIRTY=true`, and return, while the in-flight save released
    /// `IN_FLIGHT` without re-checking `DIRTY` — stranding the dirty
    /// update with no save running. The mutex+dirty-flag pattern this
    /// struct embodies has no such window.
    mutex: futures::lock::Mutex<()>,
    /// "There is unsaved state." Set by every caller before queueing,
    /// drained by the in-flight save's loop. Mutex + dirty flag is
    /// the proven coalesce shape this primitive extracts.
    dirty: AtomicBool,
    /// Most recent save iteration's result. Read by callers whose own
    /// loop runs zero iterations (because another caller's catch-up
    /// drained `dirty` between our store and our mutex acquisition) —
    /// see the `last_result` paragraph on [`coalesce_save`].
    last_result: Mutex<Result<(), String>>,
}

impl CoalesceState {
    /// `const`-callable so the struct can live in a `static`. Verified
    /// const-callable: `futures::lock::Mutex::new`, `AtomicBool::new`,
    /// and `std::sync::Mutex::new` are all `const` (the last one since
    /// Rust 1.63).
    const fn new() -> Self {
        Self {
            mutex: futures::lock::Mutex::new(()),
            dirty: AtomicBool::new(false),
            last_result: Mutex::new(Ok(())),
        }
    }
}

/// Generic coalescing primitive for the fire-and-forget delegate save
/// paths. Mirrors the `save_outbound_dms_to_delegate` rationale: many
/// callers `spawn_local(save_*_to_delegate())` during burst events
/// (cold-start state ingestion, catch-up deltas, etc.), and without
/// coalescing each one re-clones / re-serializes its full payload,
/// allocating MB-scale chunks per call — exactly the symptom that
/// produced the 100-400 MB/s open-time burst Ivvor reported in
/// freenet/river#246.
///
/// Mark `dirty` first (so a caller that lands *after* we swap below
/// re-triggers the loop), take the mutex to serialize, then drain
/// `dirty` in a loop. A chain of N rapid calls produces at most 2
/// actual saves (the in-flight one, plus one final catch-up that
/// observes `dirty == true` after the in-flight save returned).
///
/// **`do_save` contract — snapshot inside, not before:** the `do_save`
/// closure MUST snapshot the shared state it's persisting from inside
/// its own body, not via captured-closure state. The loop calls
/// `do_save()` multiple times; if the snapshot were taken before the
/// call and reused, the catch-up save would write a stale snapshot and
/// defeat the entire coalescing rationale (re-introducing the burst).
/// See `do_save_rooms_to_delegate` for the canonical shape.
///
/// **Memory ordering** is consciously written for portability: the
/// `Release` store + `AcqRel` swap synchronizes via the dirty flag, and
/// `futures::lock::Mutex::lock().await` adds a task-level happens-before
/// edge. On the default `wasm32-unknown-unknown` target (single-threaded,
/// no `+atomics` feature) LLVM lowers the orderings to plain loads and
/// stores, so they cost nothing — the mutex's task serialization carries
/// correctness on its own. The orderings exist so the helper would also
/// be correct on multi-threaded targets (`wasm32` with `+atomics`, or
/// any future native build).
///
/// **`last_result` — propagate failures to queued callers.** When a
/// queued caller (whose `dirty.store(true)` ran before another
/// caller's loop drained the flag) acquires the mutex it may find
/// `dirty == false` and run zero iterations. Without consulting
/// `last_result` such a caller would return the synthetic `Ok(())`
/// initialized at the top, even if the catch-up save that covered its
/// mutation actually failed. That false-`Ok` would silently strand
/// callers that gate on success (e.g. the migration walk's flush, which
/// seals a predecessor `Done` on `Ok`). The
/// store is updated after every save iteration; a zero-iteration
/// caller returns the most recent stored result instead.
///
/// Over-pessimism is possible but safe: if a more recent unrelated
/// save has since failed, a zero-iteration caller reads that `Err`
/// even though its own mutation may have been covered by an earlier
/// successful save. Downstream consumers gated on `Ok` (the
/// legacy-migration path) handle this conservatively — they retry on
/// next startup. False `Err` is strictly better than false `Ok`.
///
/// **Poisoning recovery.** `state.last_result` is `std::sync::Mutex`.
/// On the default `panic = abort` release WASM profile poisoning is
/// unreachable. On `panic = unwind` (used by `cargo test` and dev
/// builds) a panic in a `Mutex`-holding closure would otherwise
/// permanently poison it; we recover via `PoisonError::into_inner` at
/// both lock sites so the bug-fix this helper exists for doesn't
/// silently regress in non-release profiles.
async fn coalesce_save<F, Fut>(
    state: &CoalesceState,
    label: &'static str,
    do_save: F,
) -> Result<(), String>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    state.dirty.store(true, Ordering::Release);
    let _guard = state.mutex.lock().await;

    let mut ran_any = false;
    let mut local_result: Result<(), String> = Ok(());
    while state.dirty.swap(false, Ordering::AcqRel) {
        let result = do_save().await;
        if let Err(e) = &result {
            // The error is surfaced to the caller below. The loop re-runs only
            // if another caller has since re-marked `dirty` (a newer snapshot
            // is pending) — it does NOT auto-retry this same failed snapshot.
            warn!("{} save failed mid-coalesce: {}", label, e);
        }
        // Publish this iteration's result so any caller whose own loop
        // observes dirty=false (drained by us) returns the real outcome
        // instead of a synthetic Ok(()). Recover from a (test-profile)
        // poisoned mutex so the publish doesn't silently no-op and
        // re-introduce the false-Ok bug.
        let mut slot = match state.last_result.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *slot = result.clone();
        drop(slot);
        local_result = result;
        ran_any = true;
    }
    if ran_any {
        local_result
    } else {
        // Loop ran zero iterations: a concurrent caller's save drained
        // dirty AFTER our `dirty.store(true)` at entry but BEFORE we
        // acquired the mutex. That save's snapshot included our
        // mutation (it was visible by then), so its result is the
        // authoritative outcome for our caller too.
        match state.last_result.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }
}

// =============================================================================
// LEGACY DELEGATE MIGRATION
// When the delegate WASM changes (dependency updates, code changes), the delegate
// key changes and old secrets become inaccessible. This migration code attempts
// to load room data from known previous delegate keys and migrate it to the
// current delegate.
//
// Legacy entries are defined in legacy_delegates.toml at the repo root.
// The build.rs generates the const array at compile time.
// To add a new entry: cargo make add-migration
// =============================================================================

/// Previous delegate keys for migration, generated from legacy_delegates.toml.
mod generated_legacy {
    include!(concat!(env!("OUT_DIR"), "/legacy_delegates.rs"));
}
use generated_legacy::LEGACY_DELEGATES;

/// Check if a delegate key matches any known legacy delegate
pub fn is_legacy_delegate_key(key_bytes: &[u8]) -> bool {
    LEGACY_DELEGATES
        .iter()
        .any(|(dk, _)| dk.as_slice() == key_bytes)
}

/// The generated legacy registry, `(delegate_key, code_hash)` oldest-first.
/// Exposed for the crate-migration walk (`delegate_migration.rs`), which
/// builds its lineage from the SAME table the sweep probes so the two paths
/// can never disagree about which generations exist.
pub(crate) fn legacy_delegate_pairs() -> &'static [([u8; 32], [u8; 32])] {
    LEGACY_DELEGATES
}

/// The current chat delegate's key (session-cached; see [`CHAT_DELEGATE_KEY`]).
pub(crate) fn current_delegate_key() -> DelegateKey {
    CHAT_DELEGATE_KEY.clone()
}

/// Whether `key` is the CURRENT chat delegate. Decides bare vs.
/// delegate-scoped correlation in the crate-migration transport.
pub(crate) fn is_current_delegate_key(key: &DelegateKey) -> bool {
    *key == *CHAT_DELEGATE_KEY
}

/// Number of active awaited load workers (see [`PENDING_LOADS`]). The
/// crate-migration walk polls this to let the initial load settle before
/// starting its own round-trips.
pub(crate) fn pending_load_workers() -> u32 {
    PENDING_LOADS.load(Ordering::Relaxed)
}

/// Bumped when a load worker starts and when the last one of the current
/// attempt settles, so a render that reads [`pending_load_workers`] (a plain
/// atomic) re-renders when it changes between zero and non-zero. The rail's
/// "Restoring more rooms" note shows `Migrating` only while a worker is
/// still running (freenet/river#802): with rooms present, a worker settling
/// leaves `Migrating` as it is (`settle_terminal`, since the list renders
/// anyway) until the hard-max backstop turns it into `LoadFailed`, so a stale
/// one would otherwise keep the note up for up to that long, or for good when
/// it is set after the backstop fired (the recovery path).
pub static LOAD_WORKERS_CHANGED: GlobalSignal<u64> = Global::new(|| 0);

// =============================================================================
// DELEGATE-GENERATION AUTHORITY (freenet/river#527)
// =============================================================================
//
// `fire_legacy_migration_request` probes EVERY legacy delegate generation (in
// waves since freenet/river#809), and each one that still holds data hydrates
// independently. Their responses race, so something has to decide which copy
// of a room is authoritative when two generations disagree about the user's
// identity for it.
//
// Before #527 nothing did: `Rooms::merge` kept whichever copy landed FIRST and
// silently skipped the rest. Probes were then dispatched oldest-generation-first
// (the `LEGACY_DELEGATES` order; newest-first since #809), so the oldest
// surviving copy usually answered first — rolling a long-time user back to an
// identity from months earlier.
//
// The rank below is that missing order. `LEGACY_DELEGATES` is generated from
// `legacy_delegates.toml` in age order (oldest retained generation first), so
// an entry's INDEX is its generation: higher index = newer delegate = more
// authoritative, and the current delegate outranks every legacy generation.

/// Rank of the CURRENT delegate — above every legacy generation.
pub(crate) fn current_delegate_source_rank() -> u32 {
    LEGACY_DELEGATES.len() as u32
}

/// Rank of `key_bytes` within an oldest-first legacy table `table` (or
/// `table.len()` if absent, representing the current delegate). Factored out
/// so multi-generation ordering and lineage-parity tests stay non-vacuous even
/// when `LEGACY_DELEGATES` holds a single retained generation.
pub(crate) fn source_rank_in(table: &[([u8; 32], [u8; 32])], key_bytes: &[u8]) -> u32 {
    table
        .iter()
        .position(|(dk, _)| dk.as_slice() == key_bytes)
        .map(|i| i as u32)
        .unwrap_or(table.len() as u32)
}

/// Rank of the delegate generation `key_bytes` identifies. An unrecognised key
/// is the current delegate (the only non-legacy delegate River talks to).
pub(crate) fn source_rank_for_delegate_key(key_bytes: &[u8]) -> u32 {
    source_rank_in(LEGACY_DELEGATES, key_bytes)
}

/// Which source supplied the identity each room in `ROOMS` currently carries,
/// so a later-arriving copy can be ranked against it. Runtime-only (never
/// persisted): it describes where the in-memory copy came from this session.
///
/// A plain `Mutex`, not a signal — it is read from `Rooms::merge` inside a
/// `with_mut`, and from spawned tasks with no Dioxus runtime, where reading a
/// `GlobalSignal` would panic (the same reasoning as `CURRENT_ROOM_IDENTITY` in
/// `signing.rs`). Single-threaded WASM, so it never contends.
static ROOM_IDENTITY_SOURCE_RANKS: LazyLock<Mutex<crate::room_data::MergeRanks>> =
    LazyLock::new(|| Mutex::new(crate::room_data::MergeRanks::default()));

/// Run `f` against the identity-source-rank registry.
pub(crate) fn with_identity_source_ranks<R>(
    f: impl FnOnce(&mut crate::room_data::MergeRanks) -> R,
) -> R {
    let mut guard = ROOM_IDENTITY_SOURCE_RANKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

/// Record that this room's identity was chosen DELIBERATELY by the user (an
/// identity import, or accepting an invitation) rather than loaded from a
/// delegate. Nothing outranks an explicit choice, so no delegate copy — however
/// new its generation — can overwrite it (this is what preserves the
/// freenet/river#414 guarantee now that merge can adopt an incoming identity).
pub(crate) fn mark_identity_source_authoritative(room_key: RoomKey) {
    with_identity_source_ranks(|ranks| {
        ranks
            .identity
            .insert(room_key, crate::room_data::SOURCE_RANK_AUTHORITATIVE);
    });
}

// Prefixes for different pending request types
const SIGNING_KEY_PREFIX: &[u8] = b"__signing_key:";
const PUBLIC_KEY_PREFIX: &[u8] = b"__public_key:";
const SIGN_PREFIX: &[u8] = b"__sign:";
/// Tracking-key prefix for an in-flight `EnsureRoomSubscription` request.
/// Must match the bytes built in `get_request_key()` so `send_delegate_request`
/// and the response router agree on the lookup key.
const ROOM_SUBSCRIPTION_PREFIX: &[u8] = b"__room_subscription:";

/// Atomic counter for generating unique request IDs
static REQUEST_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generate a unique request ID for signing requests
pub fn generate_request_id() -> RequestId {
    REQUEST_ID_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Registry for pending delegate requests.
/// Maps request keys to oneshot senders that will receive the response.
static PENDING_REQUESTS: std::sync::LazyLock<
    Mutex<HashMap<Vec<u8>, oneshot::Sender<ChatDelegateResponseMsg>>>,
> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Complete a pending delegate request with the given response.
/// Called by the response handler when a delegate response is received.
pub fn complete_pending_request(key: &ChatDelegateKey, response: ChatDelegateResponseMsg) -> bool {
    let key_bytes = key.as_bytes().to_vec();
    complete_pending_request_bytes(&key_bytes, response)
}

/// Complete a pending signing key store request.
pub fn complete_pending_signing_key_request(
    room_key: &RoomKey,
    response: ChatDelegateResponseMsg,
) -> bool {
    let mut key_bytes = SIGNING_KEY_PREFIX.to_vec();
    key_bytes.extend_from_slice(room_key);
    complete_pending_request_bytes(&key_bytes, response)
}

/// Complete a pending public key request.
pub fn complete_pending_public_key_request(
    room_key: &RoomKey,
    response: ChatDelegateResponseMsg,
) -> bool {
    let mut key_bytes = PUBLIC_KEY_PREFIX.to_vec();
    key_bytes.extend_from_slice(room_key);
    complete_pending_request_bytes(&key_bytes, response)
}

/// Complete a pending signing request using room_key and request_id for correlation.
pub fn complete_pending_sign_request(
    room_key: &RoomKey,
    request_id: RequestId,
    response: ChatDelegateResponseMsg,
) -> bool {
    let mut key_bytes = SIGN_PREFIX.to_vec();
    key_bytes.extend_from_slice(room_key);
    key_bytes.extend_from_slice(&request_id.to_le_bytes());
    complete_pending_request_bytes(&key_bytes, response)
}

/// Complete a pending `EnsureRoomSubscription` request.
///
/// Routed from the response handler so callers awaiting the delegate's
/// acknowledgement actually receive it. Without this routing the response is
/// silently dropped (the pending-request entry would leak and the awaited
/// future would never resolve), which is exactly why the load-time
/// EnsureRoomSubscription path was previously fire-and-forget — and which
/// caused Bug #6 (owner's delegate not back-filling encrypted_secrets for
/// newly-invited members after a delegate-WASM migration race).
///
/// The lookup key includes `request_id` so concurrent or sequential calls
/// for the same `room_owner_vk` cannot collide on the same registry slot.
/// Without the request_id mix-in, a 10-second timeout on an earlier call
/// could clear that call's pending entry, a fresh second call could install
/// its sender into the same slot, and a late-arriving response for the
/// first call would resolve the second caller with the wrong epoch's ACK —
/// see PR #276 review feedback.
pub fn complete_pending_room_subscription_request(
    room_owner_vk: &RoomKey,
    request_id: RequestId,
    response: ChatDelegateResponseMsg,
) -> bool {
    let mut key_bytes = ROOM_SUBSCRIPTION_PREFIX.to_vec();
    key_bytes.extend_from_slice(room_owner_vk);
    key_bytes.extend_from_slice(&request_id.to_le_bytes());
    complete_pending_request_bytes(&key_bytes, response)
}

/// Internal function to complete a pending request by key bytes.
fn complete_pending_request_bytes(key_bytes: &[u8], response: ChatDelegateResponseMsg) -> bool {
    if let Ok(mut pending) = PENDING_REQUESTS.lock() {
        if let Some(sender) = pending.remove(key_bytes) {
            if sender.send(response).is_ok() {
                info!(
                    "Completed pending request for key: {:?}",
                    String::from_utf8_lossy(key_bytes)
                );
                return true;
            }
        }
    }
    false
}

/// localStorage keys for the persisted per-install chat-delegate registration
/// cipher/nonce (base58-encoded). See [`chat_delegate_cipher_material`].
const CHAT_DELEGATE_CIPHER_KEY: &str = "river_chat_delegate_cipher_v1";
const CHAT_DELEGATE_NONCE_KEY: &str = "river_chat_delegate_nonce_v1";

/// The (cipher, nonce) to register the chat delegate with.
///
/// stdlib 0.8 removed the world-known `DelegateRequest::DEFAULT_CIPHER` /
/// `DEFAULT_NONCE` constants River previously passed here. They were a PUBLIC
/// 32-byte XChaCha20 key + 24-byte nonce baked into stdlib, so every node
/// encrypted its delegate secrets at rest under a key anyone could reproduce.
/// We replace them with a random 32-byte cipher + 24-byte nonce that is
/// generated once and kept STABLE, so:
///
///   * Stability: every registration within a page's lifetime re-registers the
///     SAME delegate with the SAME material. `set_up_chat_delegate()` fires on
///     every reconnect and sleep/wake, so a fresh random value per call would
///     make a node that still honors the client-supplied cipher unable to
///     decrypt the previous registration's secrets — bricking room data.
///   * Confidentiality: the at-rest key becomes a per-install secret instead of
///     a world-known constant.
///
/// Where the material lives depends on what the browser context allows:
///
///   * `localStorage` available (normal top-level origin): the value is
///     persisted there, so it is stable ACROSS page reloads and browser
///     restarts, keyed per browser profile.
///   * `localStorage` unavailable — the PRODUCTION gateway iframe runs with an
///     opaque origin, so `window.localStorage` THROWS `SecurityError` and both
///     `load_persisted_cipher_material` and `persist_cipher_material` silently
///     no-op. In that case we fall back to a process-memory value
///     ([`in_memory_cipher_material`]) that is generated once and stable for the
///     PAGE LIFETIME. This is what eliminates the within-page cipher rotation
///     that the pre-fix code hit on every reconnect / sleep-wake in the iframe
///     (each call re-generated fresh material because both localStorage sides
///     no-op'd). It is not stable across a full page RELOAD (a reload restarts
///     the wasm process and re-generates it) — but the NOTE below is why that
///     is harmless on the 0.8 fleet.
///
/// We still write-through to `localStorage` whenever it is available, so the
/// first process-memory value is captured for later reloads on origins that
/// permit storage.
///
/// NOTE — on a node built against stdlib-0.8 core (freenet-core #4140/#4143)
/// this cipher/nonce are IGNORED server-side: the node derives a per-delegate
/// DEK from its own KEK via HKDF and, for pre-0.8 secrets written under the old
/// world-known cipher, decrypts them via a built-in `LEGACY_DEFAULT_CIPHER`
/// fallback. So migration of OLD delegate secrets does NOT depend on River
/// supplying any particular key — the node performs the decrypt/re-encrypt, and
/// cross-reload rotation of the client value is therefore HARMLESS on the entire
/// 0.8 fleet. The ONLY context in which the client cipher still matters is a
/// pre-0.8 node that HONORS the client-supplied value (freenet-core ≲ 0.2.58,
/// stdlib pre-0.8, ~April 2026, before #4143/#4144); every release from ~0.2.60
/// onward ignores it. There is no protocol-version handshake and the
/// `RegisterDelegate` bincode layout is byte-identical from stdlib v0.1.22
/// through 0.8.3 (verified for freenet/river#394), and still through 0.12.1
/// (stdlib 0.9.0 removed only the last `DelegateRequest` variant), so a River
/// client CAN connect to and register a delegate on such an ancient node — the residual
/// is reachable at the protocol level, NOT gated out by wire incompatibility. In
/// practice it needs a very old, non-auto-updated peer that the live ~0.2.9x
/// fleet almost certainly no longer contains. For that residual node the
/// page-stable material above removes the within-page (reconnect / sleep-wake)
/// rotation that was the real regression; it does NOT make the value stable
/// across a full page RELOAD in the iframe (localStorage still no-ops there), so
/// it reduces rather than fully eliminates the theoretical cross-reload brick
/// for that node class. See the PR (freenet/river#394) for the full assessment.
fn chat_delegate_cipher_material() -> ([u8; 32], [u8; 24]) {
    // 1. Prefer localStorage where available — it survives reloads/restarts.
    #[cfg(target_arch = "wasm32")]
    {
        if let Some((cipher, nonce)) = load_persisted_cipher_material() {
            return (cipher, nonce);
        }
    }
    // 2. localStorage missing or unreadable (e.g. the sandboxed gateway iframe).
    //    Use a page-stable process-memory value instead of generating a fresh
    //    one every call, so the delegate re-registers with identical material on
    //    every reconnect / sleep-wake within the page's lifetime.
    let (cipher, nonce) = in_memory_cipher_material();
    // 3. Write through to localStorage when it IS available (a harmless no-op in
    //    the iframe) so a subsequent reload can recover the same value.
    #[cfg(target_arch = "wasm32")]
    persist_cipher_material(&cipher, &nonce);
    (cipher, nonce)
}

thread_local! {
    /// Process-memory fallback for the chat-delegate cipher/nonce. `None` until
    /// first use; see [`in_memory_cipher_material`]. wasm is single-threaded, so
    /// this thread-local is effectively process-global for the page lifetime.
    static IN_MEMORY_CIPHER_MATERIAL: std::cell::RefCell<Option<([u8; 32], [u8; 24])>> =
        const { std::cell::RefCell::new(None) };
}

/// Page-stable process-memory cipher/nonce, used when `localStorage` is
/// unavailable (the sandboxed gateway iframe). Generated once on first use and
/// returned unchanged thereafter, so the delegate re-registers with identical
/// material on every reconnect within the page's lifetime. The native build
/// only reaches this from unit tests.
fn in_memory_cipher_material() -> ([u8; 32], [u8; 24]) {
    IN_MEMORY_CIPHER_MATERIAL.with(|cell| {
        *cell
            .borrow_mut()
            .get_or_insert_with(generate_cipher_material)
    })
}

/// Generate a fresh random (cipher, nonce). `OsRng` routes through the UI's
/// `getrandom` backend (`window.crypto.getRandomValues` on wasm; the OS entropy
/// pool natively), so this is a CSPRNG on every target.
fn generate_cipher_material() -> ([u8; 32], [u8; 24]) {
    use rand::RngCore;
    let mut cipher = [0u8; 32];
    let mut nonce = [0u8; 24];
    let mut rng = rand::rngs::OsRng;
    rng.fill_bytes(&mut cipher);
    rng.fill_bytes(&mut nonce);
    (cipher, nonce)
}

#[cfg(target_arch = "wasm32")]
fn load_persisted_cipher_material() -> Option<([u8; 32], [u8; 24])> {
    let window = web_sys::window()?;
    let storage = window.local_storage().ok()??;
    let cipher_b58 = storage.get_item(CHAT_DELEGATE_CIPHER_KEY).ok()??;
    let nonce_b58 = storage.get_item(CHAT_DELEGATE_NONCE_KEY).ok()??;
    let cipher: [u8; 32] = bs58::decode(&cipher_b58).into_vec().ok()?.try_into().ok()?;
    let nonce: [u8; 24] = bs58::decode(&nonce_b58).into_vec().ok()?.try_into().ok()?;
    Some((cipher, nonce))
}

#[cfg(target_arch = "wasm32")]
fn persist_cipher_material(cipher: &[u8; 32], nonce: &[u8; 24]) {
    if let Some(window) = web_sys::window() {
        if let Ok(Some(storage)) = window.local_storage() {
            if let Err(e) = storage.set_item(
                CHAT_DELEGATE_CIPHER_KEY,
                &bs58::encode(cipher).into_string(),
            ) {
                warn!("Failed to persist chat-delegate cipher: {:?}", e);
            }
            if let Err(e) =
                storage.set_item(CHAT_DELEGATE_NONCE_KEY, &bs58::encode(nonce).into_string())
            {
                warn!("Failed to persist chat-delegate nonce: {:?}", e);
            }
        }
    }
}

/// Set up the chat delegate and load rooms from it: on the initial connect and
/// on every reconnect/wake.
///
/// Lists rooms FIRST, without registering the delegate (freenet/river#757).
/// The node keeps a registered delegate across restarts, so re-sending the
/// ~740 KB WASM on every load bought nothing but a slower start: the room list
/// waited for its ack (#709). If the node does not have the delegate (the
/// first load after a delegate re-key, or a fresh node), it says so, as a
/// typed `missing delegate` error or, before freenet-core#5729 (0.2.136 and
/// earlier), as an empty reply; [`on_current_delegate_missing`] then registers
/// it and lists again. A user-initiated Retry registers up front
/// ([`set_up_chat_delegate_registering`]).
pub async fn set_up_chat_delegate() -> Result<(), String> {
    set_up_chat_delegate_with(false).await
}

/// [`set_up_chat_delegate`], but registering the delegate before listing, as
/// every load did before freenet/river#757. Used by Retry, whose job includes
/// repairing a registration that failed.
pub async fn set_up_chat_delegate_registering() -> Result<(), String> {
    set_up_chat_delegate_with(true).await
}

async fn set_up_chat_delegate_with(register_first: bool) -> Result<(), String> {
    // freenet/river#397 Codex review 8 (P2#2): treat EVERY setup-triggered load
    // as a fresh attempt — the initial load AND every reconnect/wake, since this
    // fn re-runs on each. `begin_load_attempt` advances LOAD_ATTEMPT_GEN, so every
    // worker spawned by the PREVIOUS pass is now stale and its Drop/mark/
    // set_load_state all no-op (attempt-scoped guard) — overlap is harmless. It
    // also resets SAW_FETCH_FAILURE, returns the rail to `Loading`, and arms a
    // fresh gen-guarded hard-max BEFORE anything is sent, so even a registration
    // failure eventually resolves.
    begin_load_attempt();
    // Capture the attempt this continuation belongs to (review 11): the sends
    // below run across awaits, so a reconnect can advance the attempt
    // mid-flight — gate the failure resolve on still-current.
    let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
    reset_outbound_dms_hydration_request();

    if register_first {
        claim_registration(attempt);
        return register_then_load(attempt, Reload::All).await;
    }

    // An earlier attempt's register wait must not outlive it: on a node
    // without typed `Missing` (0.2.136 and earlier) this attempt's list is
    // answered by an EMPTY reply, which a still-armed earlier wait would take
    // as its ack, so this attempt would never register (freenet/river#757).
    // The earlier waiter is told it was superseded.
    cancel_register_ack();

    // The legacy sweep is NOT fired here: it is gated on the current
    // delegate's response (fired only if it is empty, #253). The journaled
    // walk is separate and runs whatever the current delegate holds while the
    // journal is incomplete (#763), through the ranked merge, so it cannot
    // clobber newer state either (`migration_journal.rs`, river-publish.md).
    //
    // Only the list goes out now. The outbound-DM load follows once the
    // delegate is known to be there (`request_outbound_dms_once`, from the
    // `ListResponse` or after a registration). Sent alongside the list, on a
    // node without the delegate it would be a second "missing" answer, and on
    // a pre-#5729 node its empty reply could land after the register is armed
    // and pass for the register's ack, letting the re-list overtake the
    // register (#709) and leave the user on "No rooms yet".
    fire_list_rooms_request().await;

    // Backstop: if the list is neither answered nor reported missing (a lost
    // reply), still send the DM load, so the outbound-DM saves waiting on its
    // hydration get their bound instead of parking until the next pass.
    // Not once this attempt is registering: the register path sends the DM
    // load itself after its ack, and a DM request sent while the register
    // wait is armed could, on a pre-#5729 node, answer it as the ack.
    crate::util::safe_spawn_local(async move {
        crate::util::sleep(std::time::Duration::from_millis(DM_LOAD_FALLBACK_MS)).await;
        if load_attempt_is_current(attempt) && !registered_this_attempt() {
            request_outbound_dms_once();
        }
    });
    Ok(())
}

/// How long the list-first load waits for its room list to be answered (or
/// the delegate registered) before sending the outbound-DM load anyway
/// (freenet/river#757).
const DM_LOAD_FALLBACK_MS: u64 = 2 * REGISTER_ACK_TIMEOUT_MS;
const _: () = assert!(DM_LOAD_FALLBACK_MS > REGISTER_ACK_TIMEOUT_MS);
const _: () = assert!(DM_LOAD_FALLBACK_MS < LOAD_HARD_MAX_MS);

/// `attempt + 1` of the load attempt that has sent its outbound-DM load; 0
/// when none has (freenet/river#757).
static DMS_REQUESTED_FOR_ATTEMPT: AtomicU32 = AtomicU32::new(0);

/// Send this attempt's outbound-DM load, once, now that the chat delegate is
/// known to be on the node: its room list was answered. See
/// `set_up_chat_delegate_with` for why it no longer goes out with the list.
pub(crate) fn request_outbound_dms_once() {
    let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
    if claim_once_per_attempt(&DMS_REQUESTED_FOR_ATTEMPT, attempt) {
        crate::util::safe_spawn_local(async move {
            fire_load_outbound_dms_request(attempt).await;
        });
    }
}

/// Longer than core's per-connection delegate backoff after one failure
/// (100 ms +-20%) or two (200 ms +-20%), `client_events/websocket.rs`
/// `DelegateRateLimiter`. A third consecutive failure on one socket (480 ms
/// at most) is not covered; the register then waits out its timeout and the
/// load fails to Retry.
const MISSING_BACKOFF_LAPSE_MS: u64 = 250;
const _: () = assert!(MISSING_BACKOFF_LAPSE_MS > 240);

/// Whether [`register_then_load`] sends the room list after the register wait.
fn should_relist(reload: Reload, list_answered: bool) -> bool {
    reload == Reload::All || !list_answered
}

/// Whether [`register_then_load`] re-sends the room list once the delegate is
/// registered. The outbound-DM load goes out once per attempt either way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reload {
    /// Unconditionally: nothing has been sent for this attempt yet (Retry).
    All,
    /// Only if this attempt has no `ListResponse`: the first list reached a
    /// delegate the node did not have (freenet/river#757).
    Unanswered,
}

/// `attempt + 1` of the load attempt that has registered the chat delegate;
/// 0 when none has (freenet/river#757). At most one registration per attempt,
/// however many requests report the delegate missing.
static REGISTERED_FOR_ATTEMPT: AtomicU32 = AtomicU32::new(0);

/// Claim this attempt's one registration. Returns false if it already
/// registered.
fn claim_registration(attempt: u32) -> bool {
    claim_once_per_attempt(&REGISTERED_FOR_ATTEMPT, attempt)
}

/// Mark `slot` taken for `attempt`; true only for the first claim in that
/// attempt. `slot` holds `attempt + 1`, 0 meaning never claimed.
fn claim_once_per_attempt(slot: &AtomicU32, attempt: u32) -> bool {
    let marker = attempt.wrapping_add(1);
    slot.swap(marker, Ordering::Relaxed) != marker
}

fn registered_this_attempt() -> bool {
    REGISTERED_FOR_ATTEMPT.load(Ordering::Relaxed)
        == LOAD_ATTEMPT_GEN.load(Ordering::Relaxed).wrapping_add(1)
}

/// Register the chat delegate, wait for the node's reply, then load.
async fn register_then_load(attempt: u32, reload: Reload) -> Result<(), String> {
    if reload == Reload::Unanswered {
        // The "missing" answer that brought us here armed the node's
        // per-connection backoff for this delegate key (100 ms, +-20%). Before
        // core 0.2.137 registrations share that lane, so a register sent at
        // once is refused as rate limited and the load stalls for the whole
        // register wait. Let the backoff lapse first.
        crate::util::sleep(std::time::Duration::from_millis(MISSING_BACKOFF_LAPSE_MS)).await;
        if !load_attempt_is_current(attempt) {
            return Ok(());
        }
    }
    let delegate = create_chat_delegate_container();

    // freenet/river#709: arm the ack slot BEFORE sending, so the node's reply
    // cannot arrive ahead of the waiter. Re-arming here also cancels a waiter
    // left by a previous pass (reconnect/wake/Retry).
    let register_ack = arm_register_ack(CHAT_DELEGATE_KEY.clone());

    // Get a write lock on the API and use it directly
    let api_result = {
        let mut web_api = WEB_API.write();
        if let Some(api) = web_api.as_mut() {
            // Perform the operation while holding the lock
            info!("Registering chat delegate");
            let (cipher, nonce) = chat_delegate_cipher_material();
            note_delegate_send();
            api.send(DelegateOp(DelegateRequest::RegisterDelegate {
                delegate,
                cipher,
                nonce,
            }))
            .await
        } else {
            Err(freenet_stdlib::client_api::Error::ConnectionClosed)
        }
    };

    match api_result {
        Ok(_) => {
            info!("RegisterDelegate sent; waiting for the node's reply before loading rooms");
            // freenet/river#709: `WebApi::send` resolves once the bytes are on
            // the socket, not when the node has registered the delegate. The
            // node can run a request queued behind the RegisterDelegate before
            // the registration completes, and that request then finds no
            // delegate. So the loads wait for the node's reply to the register.
            //
            // The wait runs in its own task: the reply arrives through the same
            // message loop that called us, so awaiting it here would deadlock.
            crate::util::safe_spawn_local(async move {
                let timeout =
                    crate::util::sleep(std::time::Duration::from_millis(REGISTER_ACK_TIMEOUT_MS));
                let generation = register_ack.generation;
                match wait_for_register_ack(register_ack.receiver, timeout).await {
                    RegisterAckWait::Acked => {
                        info!("Chat delegate registered successfully");
                    }
                    RegisterAckWait::Failed => {
                        // Load anyway, as on a timeout: an earlier registration
                        // may still serve the requests. If it does not, the
                        // list's `missing delegate` reply resolves LoadFailed
                        // (`on_current_delegate_missing`).
                        warn!("RegisterDelegate was refused; loading rooms anyway");
                    }
                    RegisterAckWait::TimedOut => {
                        // No reply in time. Load anyway: this is what every
                        // load did before #709, and a stuck rail is worse.
                        // Drop the wait, so a late empty reply is not taken
                        // as an ack by it (freenet/river#757).
                        disarm_register_ack(generation);
                        warn!(
                            "No reply to RegisterDelegate after {}ms; loading rooms anyway",
                            REGISTER_ACK_TIMEOUT_MS
                        );
                    }
                    RegisterAckWait::Superseded => {
                        // A later setup pass re-armed the slot and owns the load.
                        return;
                    }
                }
                if !load_attempt_is_current(attempt) {
                    return;
                }
                if should_relist(reload, list_answered_this_attempt(attempt)) {
                    fire_list_rooms_request().await;
                }
                if !load_attempt_is_current(attempt) {
                    return;
                }
                if claim_once_per_attempt(&DMS_REQUESTED_FOR_ATTEMPT, attempt) {
                    fire_load_outbound_dms_request(attempt).await;
                }
            });

            Ok(())
        }
        Err(e) => {
            disarm_register_ack(register_ack.generation);
            // The send failed before a load worker could start. Settle this
            // attempt even with cached rooms showing, or the pill stays on
            // "Loading your rooms" until the hard-max.
            settle_register_send_failure(attempt, reload);
            Err(format!("Failed to register chat delegate: {}", e))
        }
    }
}

/// A `RegisterDelegate` send failed before any load worker started.
///
/// Settle `LoadFailed` even when cached rooms are showing. [`Reload::Unanswered`]
/// does not own the load once a list response has claimed this attempt; that
/// is the same question as [`should_relist`], read inside the deferred write
/// so a listing that lands first is not overwritten. A superseded attempt
/// writes nothing.
fn settle_register_send_failure(attempt: u32, reload: Reload) {
    crate::util::defer(move || {
        if !load_attempt_is_current(attempt)
            || !should_relist(reload, list_answered_this_attempt(attempt))
        {
            return;
        }
        mark_fetch_failure_if_current(attempt);
        write_load_state_now(RoomsLoadState::LoadFailed);
    });
}

/// How long the room load waits for the node's reply to `RegisterDelegate`
/// before loading anyway (freenet/river#709). A register normally completes in
/// 10-20 ms; the budget covers a cold WASM compile on a slow or busy node. It is
/// well under [`LOAD_HARD_MAX_MS`], so a lost reply still leaves time for the
/// load itself.
///
/// A refused register ends the wait early ([`note_register_error_for_register_ack`])
/// when the error names the current delegate: typed as
/// `DelegateError::RegisterError(<key>)`, or, as freenet-core main sends it
/// today, flattened to an untyped error whose text contains `error while
/// registering delegate <key>` (core wraps `RegisterError` in
/// `ExecutorError::other`, `runtime/delegates.rs`, and the client sees
/// `OperationError { cause }`). That text match comes from reading core, not
/// from a captured reply. Failures that do not name the delegate, such as
/// core's per-key rate limiter (`ExecutionError`), still spend the full
/// budget.
const REGISTER_ACK_TIMEOUT_MS: u64 = 15_000;
const _: () = assert!(REGISTER_ACK_TIMEOUT_MS < LOAD_HARD_MAX_MS);

/// The one outstanding wait for the node's reply to our `RegisterDelegate`
/// (freenet/river#709).
///
/// The client API has no request ids, and the register's reply carries no
/// payload to hold a correlation key, so the generic `PENDING_REQUESTS` waiter
/// cannot be used. Instead: the node answers a successful register with
/// `DelegateResponse { key, values: [] }` for the registered key, while every
/// `ChatDelegateRequestMsg` handler in `delegates/chat-delegate` answers with
/// exactly one `ApplicationMessage`. So an empty response for the armed key is
/// the register's reply, with two known exceptions, both of which fall back to
/// the pre-#709 race rather than to anything worse:
///
/// - a node that answers a request to a not-yet-registered delegate with an
///   empty response (freenet 0.2.136 and earlier; freenet-core#5729 changed it
///   to a typed `Missing`). Any other request to the current delegate that
///   overtakes the register on the first load after a re-key (a user action in
///   that window, or a request a timed-out earlier pass already sent) then
///   reads as the ack.
/// - a chat-delegate handler that one day answers with no messages.
///
/// Keys are compared by their 32 key bytes, the same identity the node and
/// `is_legacy_delegate_key` use.
#[derive(Default)]
pub(crate) struct RegisterAckSlot {
    /// The armed wait: its generation, the key, and where to report the
    /// outcome (`true` registered, `false` the node refused the register).
    pending: Option<(u64, DelegateKey, oneshot::Sender<bool>)>,
    next_generation: u64,
}

/// One armed wait: its generation (to disarm only this wait) and receiver.
pub(crate) struct ArmedRegisterAck {
    generation: u64,
    receiver: oneshot::Receiver<bool>,
}

impl RegisterAckSlot {
    /// Arm a wait for `key`'s register reply. Replaces (and so cancels) any
    /// earlier wait.
    pub(crate) fn arm(&mut self, key: DelegateKey) -> ArmedRegisterAck {
        let (tx, receiver) = oneshot::channel();
        self.next_generation += 1;
        let generation = self.next_generation;
        self.pending = Some((generation, key, tx));
        ArmedRegisterAck {
            generation,
            receiver,
        }
    }

    /// Drop whatever wait is armed, from any pass (freenet/river#757). Its
    /// waiter sees `Superseded`.
    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    /// Drop the wait armed as `generation`. A later pass's wait is left alone.
    pub(crate) fn disarm(&mut self, generation: u64) {
        if matches!(&self.pending, Some((armed, _, _)) if *armed == generation) {
            self.pending = None;
        }
    }

    /// Complete the armed wait for `key` with `registered`. Returns true when
    /// a wait for that key was armed. Matched by key only: a late reply or
    /// error to an earlier pass's register on the same socket completes the
    /// current wait. A late ack is harmless (the delegate is registered); a late
    /// error only makes the load start early, as on a timeout.
    fn complete(&mut self, key: &DelegateKey, registered: bool) -> bool {
        match self.pending.take() {
            Some((_, armed, tx)) if armed.bytes() == key.bytes() => {
                let _ = tx.send(registered);
                true
            }
            other => {
                self.pending = other;
                false
            }
        }
    }

    /// Feed a `DelegateResponse`. Returns true when it completed the armed
    /// wait: an empty response for the armed key.
    pub(crate) fn on_delegate_response(&mut self, key: &DelegateKey, values_len: usize) -> bool {
        values_len == 0 && self.complete(key, true)
    }

    /// Feed a typed `DelegateError::RegisterError(key)`. Returns true when it
    /// failed the armed wait for that key.
    pub(crate) fn on_register_error(&mut self, key: &DelegateKey) -> bool {
        self.complete(key, false)
    }
}

static REGISTER_ACK: LazyLock<Mutex<RegisterAckSlot>> =
    LazyLock::new(|| Mutex::new(RegisterAckSlot::default()));

fn arm_register_ack(key: DelegateKey) -> ArmedRegisterAck {
    REGISTER_ACK.lock().unwrap().arm(key)
}

fn disarm_register_ack(generation: u64) {
    REGISTER_ACK.lock().unwrap().disarm(generation);
}

/// Drop whatever register wait is armed; its waiter sees `Superseded`.
fn cancel_register_ack() {
    REGISTER_ACK.lock().unwrap().cancel();
}

/// Called from the synchronizer's error arm for a typed
/// `DelegateError::RegisterError`, so the room load stops waiting at once
/// instead of sitting out [`REGISTER_ACK_TIMEOUT_MS`].
pub(crate) fn note_register_error_for_register_ack(key: &DelegateKey) {
    if REGISTER_ACK.lock().unwrap().on_register_error(key) {
        warn!("The node refused RegisterDelegate for the chat delegate");
    }
}

/// Called by the response handler for every `DelegateResponse`, so a pending
/// register wait can complete (freenet/river#709).
///
/// It is also how a node older than freenet-core#5729 (0.2.136 and earlier)
/// reports that the chat delegate is not registered: an empty reply instead of
/// a `missing delegate` error. Every chat-delegate request handler answers with
/// exactly one message (and core does not forward a delegate's empty output for
/// a contract notification to clients, `route_notification_outbound`), so an
/// empty reply for the current delegate that is not our own register's ack,
/// while this attempt has not registered and its room list is still
/// unanswered, means the list-first load (freenet/river#757) reached a
/// delegate the node does not have. Outside that window an unclaimed empty
/// reply is more likely a late register ack (this attempt's, or a superseded
/// one's) than a missing delegate, and is left alone.
pub(crate) fn note_delegate_response_for_register_ack(key: &DelegateKey, values_len: usize) {
    if REGISTER_ACK
        .lock()
        .unwrap()
        .on_delegate_response(key, values_len)
    {
        debug!("RegisterDelegate reply received");
        return;
    }
    if values_len == 0
        && is_current_delegate_key(key)
        && !registered_this_attempt()
        && list_outstanding_this_attempt()
    {
        warn!("Empty reply from the chat delegate: the node does not have it (pre-#5729 node)");
        on_current_delegate_missing();
    }
}

/// `attempt + 1` of the load whose room `ListRequest` to the current delegate
/// has been sent with no `ListResponse` yet; 0 when none is outstanding.
static LIST_OUTSTANDING: AtomicU32 = AtomicU32::new(0);

/// The current delegate answered a `ListRequest`. Clears the marker only if
/// it belongs to the current attempt. A reply to an earlier attempt's list
/// cannot be told apart from the current one (no request ids), so a stale
/// reply can still clear it; the cost is only the hard-max wait this marker
/// exists to shorten.
pub(crate) fn note_current_list_response() {
    let _ = claim_outstanding_list(&LIST_OUTSTANDING, LOAD_ATTEMPT_GEN.load(Ordering::Relaxed));
}

/// `attempt + 1` of the load attempt whose current-delegate `ListResponse` has
/// started the room load; 0 when none has (freenet/river#757).
static LIST_ANSWERED_FOR_ATTEMPT: AtomicU32 = AtomicU32::new(0);

/// Claim the current attempt's one room load for a `ListResponse`. Returns
/// false for a second `ListResponse` in the same attempt, which must not
/// start a second load: two per-room loads in one attempt register their
/// per-room GETs under the same single-waiter correlation keys and orphan
/// each other's waiters, reading as fetch failures. A second one arrives when
/// the list-first load re-lists after registering a missing delegate and the
/// first list was answered after all, or when a previous attempt's list is
/// answered late on the same socket. Both lists carry the same keys.
pub(crate) fn claim_list_load() -> bool {
    claim_once_per_attempt(
        &LIST_ANSWERED_FOR_ATTEMPT,
        LOAD_ATTEMPT_GEN.load(Ordering::Relaxed),
    )
}

/// Whether this attempt's room list has been sent and is still unanswered.
/// An empty reply means "missing" only then: once the list is answered, an
/// unclaimed empty reply is a superseded attempt's late register ack.
fn list_outstanding_this_attempt() -> bool {
    LIST_OUTSTANDING.load(Ordering::Relaxed)
        == LOAD_ATTEMPT_GEN.load(Ordering::Relaxed).wrapping_add(1)
}

fn list_answered_this_attempt(attempt: u32) -> bool {
    LIST_ANSWERED_FOR_ATTEMPT.load(Ordering::Relaxed) == attempt.wrapping_add(1)
}

/// Take the outstanding-list marker if it belongs to `attempt`.
fn claim_outstanding_list(outstanding: &AtomicU32, attempt: u32) -> bool {
    outstanding
        .compare_exchange(
            attempt.wrapping_add(1),
            0,
            Ordering::Relaxed,
            Ordering::Relaxed,
        )
        .is_ok()
}

/// The node reported the CURRENT chat delegate missing (freenet/river#707).
/// This is not a legacy probe result: it is never recorded as a legacy
/// delegate "not installed".
///
/// The first time in an attempt, this is the list-first load meeting a node
/// that lacks the delegate (freenet/river#757): register it and reload.
///
/// After that, the error carries no request id. If this attempt's room list is
/// still unanswered, the list is what failed (a failed or lost register), no
/// `ListResponse` will come to start the load, and the user would otherwise
/// wait for the hard-max and then see "No rooms yet". So record the failure
/// and show Retry, which re-registers. Once the list has been answered, a
/// Missing belongs to some other request and is left alone: marking the
/// attempt failed then would turn a correct Empty into LoadFailed.
///
/// Retry re-registers, so it fails the same way again while the node keeps
/// refusing the delegate's requests.
pub(crate) fn on_current_delegate_missing() {
    let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
    // freenet/river#757: the load lists before registering, so on a node that
    // lacks the delegate (the first load after a delegate re-key, a fresh node)
    // this is the expected answer. Register once, then send again whatever has
    // not been answered. Only a delegate still missing AFTER this attempt
    // registered it falls through to the failure below.
    match missing_action(&REGISTERED_FOR_ATTEMPT, &LIST_OUTSTANDING, attempt) {
        MissingAction::Register => {
            warn!("The node does not have the chat delegate; registering it and reloading");
            crate::util::safe_spawn_local(async move {
                if let Err(e) = register_then_load(attempt, Reload::Unanswered).await {
                    error!("{}", e);
                }
            });
        }
        MissingAction::FailLoad => {
            mark_fetch_failure_if_current(attempt);
            // A reconnect keeps cached rooms. LoadFailed either way, or the
            // attempt stays Loading and the pill says "Loading your rooms"
            // until the hard-max (see on_current_list_refused).
            set_load_state_if_current(attempt, RoomsLoadState::LoadFailed);
        }
        MissingAction::Ignore => {}
    }
}

/// Whether an error from the node is the CURRENT delegate refusing this
/// attempt's room listing (freenet/river#768 round 3, S1). The node passes a
/// delegate's error text to the client inside an untyped error that names no
/// key, so it is recognised by the delegate's [`LIST_REFUSED_MARKER`], and only
/// while this attempt's listing is outstanding: the listing is the first
/// request of a load, and predecessors are not listed before it is answered.
///
/// The error carries no delegate key, so this attribution is by timing only.
/// Once this build's delegate is itself a predecessor, a refusal it returns
/// inside the NEXT build's listing window would read as that build's own
/// listing failing: the load shows Retry, and nothing is lost.
pub(crate) fn is_current_list_refusal(err_text: &str, list_outstanding: bool) -> bool {
    list_outstanding && err_text.contains(river_core::chat_delegate::LIST_REFUSED_MARKER)
}

/// The current delegate refused this attempt's room listing (an index it
/// cannot read). No `ListResponse` will start the load, so fail the attempt
/// now rather than wait out the 60 s backstop.
///
/// `LoadFailed` is written even with rooms showing: a reconnect keeps cached
/// rooms, and leaving the attempt in `Loading` holds the pill on "Loading your
/// rooms" until the backstop. The rail keeps its list.
pub(crate) fn on_current_list_refused(err_text: &str) {
    if !is_current_list_refusal(err_text, list_outstanding_this_attempt()) {
        return;
    }
    let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
    let _ = claim_outstanding_list(&LIST_OUTSTANDING, attempt);
    warn!("The chat delegate refused the room listing; failing the load (freenet/river#592)");
    mark_fetch_failure_if_current(attempt);
    set_load_state_if_current(attempt, RoomsLoadState::LoadFailed);
}

/// Test hook (example-data + no-sync builds only): start a load attempt with
/// its current-delegate room listing outstanding, the state
/// `fire_list_rooms_request` leaves a real load in. `begin_load_attempt`
/// defers its own signal write.
#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
pub(crate) fn test_begin_listed_load() {
    begin_load_attempt();
    let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
    LIST_OUTSTANDING.store(attempt.wrapping_add(1), Ordering::Relaxed);
}

/// What a current-delegate "missing" answer does to load attempt `attempt`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MissingAction {
    /// First in the attempt: register the delegate and reload.
    Register,
    /// The delegate is still missing after this attempt registered it, and
    /// the (re-)list it answers will never be answered: fail to Retry.
    FailLoad,
    /// Belongs to some other request; the list was answered or already failed.
    Ignore,
}

/// Decide [`MissingAction`], claiming the attempt's registration and/or its
/// outstanding list as it does. Pure over the two markers so the sequence can
/// be tested.
///
/// The `Register` arm also drops the outstanding-list marker: the list this
/// answers will never get a `ListResponse`, and the re-list after the ack
/// re-arms it. Otherwise any further "missing" before that re-list (a request
/// that was already in flight) would find the marker and fail a load that is
/// in the middle of recovering.
fn missing_action(
    registered: &AtomicU32,
    list_outstanding: &AtomicU32,
    attempt: u32,
) -> MissingAction {
    if claim_once_per_attempt(registered, attempt) {
        let _ = claim_outstanding_list(list_outstanding, attempt);
        return MissingAction::Register;
    }
    if claim_outstanding_list(list_outstanding, attempt) {
        MissingAction::FailLoad
    } else {
        MissingAction::Ignore
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RegisterAckWait {
    /// The node replied to the register.
    Acked,
    /// The node answered the register with a typed `RegisterError`.
    Failed,
    /// No reply within the timeout.
    TimedOut,
    /// A later setup pass re-armed (or disarmed) the slot.
    Superseded,
}

/// Wait for the armed register reply, or `timeout`, whichever comes first.
pub(crate) async fn wait_for_register_ack<T>(
    ack: oneshot::Receiver<bool>,
    timeout: T,
) -> RegisterAckWait
where
    T: std::future::Future<Output = ()>,
{
    let timeout = Box::pin(timeout);
    match select(ack, timeout).await {
        Either::Left((Ok(true), _)) => RegisterAckWait::Acked,
        Either::Left((Ok(false), _)) => RegisterAckWait::Failed,
        Either::Left((Err(oneshot::Canceled), _)) => RegisterAckWait::Superseded,
        Either::Right(_) => RegisterAckWait::TimedOut,
    }
}

/// Per-session dedup map for `EnsureRoomSubscription` calls. The UI may
/// re-fire its load-rooms path on every `rooms_data` reload, but we only
/// need to ask the delegate to (re-)subscribe each room once per session —
/// the delegate's secret store keeps the sub_index across `process()`
/// invocations.
///
/// The value is the `request_id` of the call that currently owns the slot.
/// It makes the failure-path clear (`clear_ensure_subscription_sent`)
/// epoch-aware: a clear only removes the entry if it still belongs to the
/// caller doing the clearing. Without this, a slow in-flight call that
/// times out AFTER a reconnect re-armed the dedup (freenet/river#277) and a
/// newer call re-claimed and succeeded would wrongly erase the newer call's
/// success marker, causing avoidable repeat `EnsureRoomSubscription` calls
/// on later reloads (codex review on PR #364). Same epoch-correlation shape
/// as the `request_id` mix-in already used for `PENDING_REQUESTS`.
static ENSURE_SUBSCRIPTION_SENT: std::sync::LazyLock<Mutex<HashMap<RoomKey, RequestId>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Clear the entire per-session ensure-subscription dedup set so the next
/// load-rooms pass re-fires `ensure_room_subscription_once` for every owned
/// private room.
///
/// Called from the synchronizer before each load-rooms pass on a
/// reconnect/wake (freenet/river#277), at the two entry points that re-run
/// `set_up_chat_delegate()`:
///  - the `Connect` handler (a real transport drop, or the sleep/wake
///    `PageBecameVisible` check finding the connection dead);
///  - the `RefreshAllRooms` handler (the sleep/wake `PageBecameVisible` check
///    with an apparently-live connection, which refreshes instead of
///    reconnecting — yet the node-side subscription may have died while
///    suspended). This path does NOT route through `Connect`, so it re-arms
///    on its own.
///
/// Clearing here rather than in `ConnectionLost` covers both, including the
/// refresh-only wake path that never emits a `ConnectionLost`.
///
/// The dedup set is process-global and survives a transport reconnect, but the
/// node-level subscriptions it tracks do NOT — a WebSocket drop tears down the
/// underlying contract subscription on the node. Without this clear, a room
/// whose `EnsureRoomSubscription` succeeded before the blip stays marked
/// "done", so the reconnect's load-rooms pass returns `Ok(false)` (dedup hit)
/// and the delegate is never re-subscribed; delegate-driven secret rotation
/// then stays silently disabled until the user reloads the tab. It also covers
/// the issue's stated case where a transient blip made `migrate_signing_key`
/// return `Failed` and the chained `EnsureRoomSubscription` was skipped.
///
/// This does NOT re-introduce the retry storm PR #276 fixed: clearing only
/// re-arms the dedup; the actual re-subscribe still flows through the existing
/// once-per-reconnect load-rooms path (gated on a non-`Failed` signing-key
/// migration), not a tight retry loop. It is a no-op on the first connection
/// (the set is already empty).
pub(crate) fn reset_ensure_subscription_dedup() {
    if let Ok(mut s) = ENSURE_SUBSCRIPTION_SENT.lock() {
        s.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #768 round 3, S1: the current delegate's refused listing (its marker
    /// inside the node's untyped error text) fails the load only while this
    /// attempt's listing is outstanding; any other error, or the same text
    /// once the listing was answered, is not taken for it.
    #[test]
    fn a_refused_current_listing_is_recognised_only_while_outstanding() {
        let text = format!(
            "error while executing operation in the network: execution error, cause {}: \
             the key index read back absent",
            river_core::chat_delegate::LIST_REFUSED_MARKER
        );
        assert!(is_current_list_refusal(&text, true));
        assert!(!is_current_list_refusal(&text, false));
        assert!(!is_current_list_refusal(
            "error while executing operation in the network: execution error: runtime: trap",
            true
        ));
    }

    /// See `on_current_list_refused` for why cached rooms must not hold `Loading`.
    #[test]
    fn missing_delegate_after_registration_settles_even_with_cached_rooms() {
        let production = chat_delegate_production();
        let missing = fn_body(&production, "pub(crate) fn on_current_delegate_missing(");
        let fail_at = missing
            .find("MissingAction::FailLoad => {")
            .expect("FailLoad arm");
        let ignore_at = missing[fail_at..]
            .find("MissingAction::Ignore")
            .expect("Ignore arm");
        let fail_arm = &missing[fail_at..fail_at + ignore_at];
        assert!(fail_arm.contains("set_load_state_if_current(attempt, RoomsLoadState::LoadFailed)"));
        assert!(!fail_arm.contains("resolve_load_failed_if_empty"));
    }
    use ed25519_dalek::SigningKey;

    fn register_test_key(b: u8) -> DelegateKey {
        DelegateKey::new([b; 32], CodeHash::new([b.wrapping_add(1); 32]))
    }

    /// freenet/river#709: only an EMPTY `DelegateResponse` for the ARMED key
    /// completes the register wait. A reply carrying values is a real delegate
    /// response, and another key's reply belongs to someone else.
    #[test]
    fn register_ack_completes_only_on_empty_reply_for_armed_key() {
        let key = register_test_key(0x11);
        let other = register_test_key(0x22);
        let mut slot = RegisterAckSlot::default();
        let mut ack = slot.arm(key.clone()).receiver;

        assert!(!slot.on_delegate_response(&other, 0), "another key's reply");
        assert!(!slot.on_delegate_response(&key, 1), "a reply with values");
        assert!(
            !slot.on_register_error(&other),
            "another key's register error"
        );
        assert_eq!(ack.try_recv(), Ok(None), "still waiting");

        assert!(slot.on_delegate_response(&key, 0));
        assert_eq!(ack.try_recv(), Ok(Some(true)));
        assert!(
            !slot.on_delegate_response(&key, 0),
            "one ack per arm: a second empty reply completes nothing"
        );
    }

    /// freenet/river#709: the room load must not start before the node has
    /// answered the register. Drives `wait_for_register_ack` the way
    /// `set_up_chat_delegate` does and checks the load stays parked until the
    /// ack arrives.
    #[test]
    fn room_load_waits_for_register_reply() {
        use futures::executor::LocalPool;
        use futures::task::LocalSpawnExt;
        use std::cell::Cell;
        use std::rc::Rc;

        let key = register_test_key(0x33);
        let mut slot = RegisterAckSlot::default();
        let ack = slot.arm(key.clone()).receiver;
        let loaded = Rc::new(Cell::new(false));

        let mut pool = LocalPool::new();
        let loaded_in_task = loaded.clone();
        pool.spawner()
            .spawn_local(async move {
                let outcome = wait_for_register_ack(ack, futures::future::pending()).await;
                assert_eq!(outcome, RegisterAckWait::Acked);
                loaded_in_task.set(true);
            })
            .unwrap();

        pool.run_until_stalled();
        assert!(
            !loaded.get(),
            "the list request must not go out before the register reply"
        );

        assert!(slot.on_delegate_response(&key, 0));
        pool.run_until_stalled();
        assert!(loaded.get(), "the register reply must release the load");
    }

    /// A later setup pass re-arms the slot; the earlier waiter must stand down
    /// rather than fire a second load. A missing reply falls back to loading.
    #[test]
    fn register_wait_is_superseded_by_rearm_and_bounded_by_timeout() {
        let key = register_test_key(0x44);
        let mut slot = RegisterAckSlot::default();
        let first = slot.arm(key.clone());
        let second = slot.arm(key.clone());
        assert_eq!(
            futures::executor::block_on(wait_for_register_ack(
                first.receiver,
                futures::future::pending()
            )),
            RegisterAckWait::Superseded
        );

        // Disarming the superseded pass's generation must not touch the live
        // wait (a failing Retry pass racing a later one).
        slot.disarm(first.generation);
        assert!(
            slot.on_delegate_response(&key, 0),
            "the later wait survives"
        );
        assert_eq!(
            futures::executor::block_on(wait_for_register_ack(
                second.receiver,
                futures::future::pending()
            )),
            RegisterAckWait::Acked
        );

        let third = slot.arm(key.clone());
        assert_eq!(
            futures::executor::block_on(wait_for_register_ack(
                third.receiver,
                futures::future::ready(())
            )),
            RegisterAckWait::TimedOut
        );

        // A typed RegisterError for the armed key ends the wait at once.
        let fourth = slot.arm(key.clone());
        assert!(slot.on_register_error(&key));
        assert_eq!(
            futures::executor::block_on(wait_for_register_ack(
                fourth.receiver,
                futures::future::pending()
            )),
            RegisterAckWait::Failed
        );
    }

    /// This file's production code (the mid-file test module excised), with
    /// comments stripped.
    fn chat_delegate_production() -> String {
        let src = include_str!("chat_delegate.rs");
        let tests_start = src
            .find("#[cfg(test)]\nmod tests {")
            .expect("test module must exist");
        let tests_end = tests_start
            + src
                .get(tests_start..)
                .unwrap()
                .find("\n}\n")
                .expect("test module must terminate")
            + 3;
        crate::util::strip_comments(&format!(
            "{}{}",
            src.get(..tests_start).unwrap(),
            src.get(tests_end..).unwrap()
        ))
    }

    /// `response_handler.rs` production code with comments stripped.
    fn response_handler_production() -> String {
        crate::util::strip_comments(
            include_str!("freenet_api/response_handler.rs")
                .split("mod tests {")
                .next()
                .unwrap(),
        )
    }

    /// The body of the function whose signature starts with `signature`.
    fn fn_body<'a>(production: &'a str, signature: &str) -> &'a str {
        let start = production
            .find(signature)
            .unwrap_or_else(|| panic!("`{signature}` must exist"));
        let rest = production.get(start..).unwrap();
        rest.get(..rest.find("\n}\n").expect("function must end"))
            .unwrap()
    }

    #[test]
    fn strip_comments_drops_commented_code_only() {
        let src = concat!(
            "a();\n",
            "// b();\n",
            "c(); // d();\n",
            "let u = \"http://x /* not a comment */\"; e();\n",
            "let q = '\"'; f(); // g();\n",
            "let r = '\\\"'; h(); // k();\n",
            "/* m();\n n(); /* nested */ o(); */ p();\n",
            "let s = \"multi\n// still string\"; t();",
        );
        let out = crate::util::strip_comments(src);
        for kept in [
            "a();",
            "c();",
            "e();",
            "f();",
            "h();",
            "p();",
            "t();",
            "http://x /* not a comment */",
            "// still string",
        ] {
            assert!(out.contains(kept), "`{kept}` must survive: {out}");
        }
        for dropped in ["b();", "d();", "g();", "k();", "m();", "n();", "o();"] {
            assert!(
                !out.contains(dropped),
                "`{dropped}` must be stripped: {out}"
            );
        }
        assert_eq!(
            out.lines().count(),
            src.lines().count(),
            "line structure survives"
        );
    }

    /// freenet/river#707 follow-up: a current-key Missing fails the load only
    /// while THIS attempt's room list is unanswered, and only once.
    #[test]
    fn current_missing_claims_only_this_attempts_outstanding_list() {
        let outstanding = AtomicU32::new(0);
        assert!(
            !claim_outstanding_list(&outstanding, 7),
            "no list outstanding"
        );

        outstanding.store(7 + 1, Ordering::Relaxed);
        assert!(
            !claim_outstanding_list(&outstanding, 8),
            "another attempt's list"
        );
        assert!(claim_outstanding_list(&outstanding, 7));
        assert!(!claim_outstanding_list(&outstanding, 7), "claimed once");

        let rh = response_handler_production();
        let current_list = rh
            .find("load_rooms_per_room(keys).await;")
            .expect("current-delegate ListResponse branch must exist");
        assert!(
            rh.get(current_list.saturating_sub(900)..current_list)
                .unwrap()
                .contains("note_current_list_response();"),
            "the current delegate's ListResponse must clear the outstanding marker"
        );
        // freenet/river#757: the first Missing in an attempt registers and
        // reloads; only a Missing after the re-list fails the load.
        let production = chat_delegate_production();
        let body = fn_body(&production, "pub(crate) fn on_current_delegate_missing() {");
        assert!(
            body.contains("missing_action(&REGISTERED_FOR_ATTEMPT, &LIST_OUTSTANDING, attempt)")
        );
        let register = body.find("MissingAction::Register => {").unwrap();
        let fail = body.find("MissingAction::FailLoad => {").unwrap();
        assert!(body[register..fail].contains("register_then_load(attempt, Reload::Unanswered)"));
        assert!(body[fail..].contains("mark_fetch_failure_if_current(attempt)"));
    }

    /// freenet/river#757: the list-first load meets a node without the
    /// delegate. Every "missing" answer that arrives before the re-list (the
    /// list's own, and any request already in flight) must lead to exactly one
    /// registration and NO load failure; only a missing answer to the re-list
    /// sent after registering fails the load to Retry.
    #[test]
    fn missing_answers_register_once_and_fail_only_after_the_relist() {
        let (registered, list) = (AtomicU32::new(0), AtomicU32::new(0));
        let attempt = 4;
        list.store(attempt + 1, Ordering::Relaxed); // the first list is out

        assert_eq!(
            missing_action(&registered, &list, attempt),
            MissingAction::Register
        );
        assert_eq!(
            missing_action(&registered, &list, attempt),
            MissingAction::Ignore,
            "a second missing answer before the re-list must not fail a recovering load"
        );

        list.store(attempt + 1, Ordering::Relaxed); // the re-list after the ack
        assert_eq!(
            missing_action(&registered, &list, attempt),
            MissingAction::FailLoad,
            "still missing after registering: Retry"
        );
        assert_eq!(
            missing_action(&registered, &list, attempt),
            MissingAction::Ignore
        );

        // A new attempt registers again.
        assert_eq!(
            missing_action(&registered, &list, attempt + 1),
            MissingAction::Register
        );
    }

    /// freenet/river#757: cancelling drops a wait armed by any pass, so a later
    /// empty reply is not mistaken for its ack, and the waiter is superseded.
    #[test]
    fn a_cancelled_register_wait_takes_no_ack() {
        let mut slot = RegisterAckSlot::default();
        let key = register_test_key(3);
        let armed = slot.arm(key.clone());
        slot.cancel();
        assert!(
            !slot.on_delegate_response(&key, 0),
            "no wait left to complete"
        );
        let outcome = futures::executor::block_on(wait_for_register_ack(
            armed.receiver,
            futures::future::pending::<()>(),
        ));
        assert_eq!(outcome, RegisterAckWait::Superseded);
    }

    /// freenet/river#757: after the register wait, Retry always lists; the
    /// recovery from a missing delegate re-lists unless the list was answered
    /// after all.
    #[test]
    fn relist_after_registering_unless_the_list_was_answered() {
        assert!(should_relist(Reload::All, false));
        assert!(should_relist(Reload::All, true));
        assert!(should_relist(Reload::Unanswered, false));
        assert!(!should_relist(Reload::Unanswered, true));
    }

    /// A failed register send uses that same answer. `Reload::All` always
    /// settles. `Reload::Unanswered` does not once the list was claimed, and
    /// that read sits inside the deferred write with the generation check, so
    /// a listing that lands first is not overwritten.
    #[test]
    fn failed_register_send_settles_unless_the_list_was_answered() {
        let production = chat_delegate_production();
        let settle = fn_body(&production, "fn settle_register_send_failure(");
        let current = settle
            .find("load_attempt_is_current(attempt)")
            .expect("the deferred write must re-check the attempt");
        let answered = settle
            .find("should_relist(reload, list_answered_this_attempt(attempt))")
            .expect("an answered list must keep a late register error from settling");
        let mark = settle
            .find("mark_fetch_failure_if_current(attempt)")
            .expect("a settling register error must record the fetch failure");
        let write = settle
            .find("write_load_state_now(RoomsLoadState::LoadFailed)")
            .expect("a settling register error must write LoadFailed");
        let early_return = settle.find("return;").expect("the guard must return");
        assert!(
            settle.find("crate::util::defer(").unwrap() < current
                && current < answered
                && answered < early_return
                && early_return < mark
                && mark < write,
            "check the attempt and the answered list before marking or writing"
        );

        let register = fn_body(&production, "async fn register_then_load(");
        assert_eq!(
            register.matches("settle_register_send_failure(").count(),
            1,
            "only the send-error arm settles"
        );
        for arm in [
            "RegisterAckWait::Failed => {",
            "RegisterAckWait::TimedOut => {",
        ] {
            let at = register
                .find(arm)
                .unwrap_or_else(|| panic!("`{arm}` must be handled"));
            let next = register[at + arm.len()..]
                .find("RegisterAckWait::")
                .unwrap_or_else(|| panic!("`{arm}` must be followed by another wait arm"));
            let body = &register[at..at + arm.len() + next];
            assert!(
                !body.contains("settle_register_send_failure") && !body.contains("LoadFailed"),
                "`{arm}` must still load rooms, not fail the attempt"
            );
        }
    }

    /// freenet/river#757 wiring for the list-first load's edges: a stale
    /// register wait is cancelled before listing; a timed-out wait is
    /// disarmed; the recovery waits out the node's backoff before registering;
    /// the DM load has a backstop; the list marker is armed before the send
    /// (the recovery drops it and relies on the re-list re-arming it); and the
    /// DM load is claimed once per attempt, from the current delegate's
    /// first ListResponse.
    #[test]
    fn list_first_load_edges_are_wired() {
        let production = chat_delegate_production();
        let with_body: String = fn_body(&production, "async fn set_up_chat_delegate_with(")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let register_first_end = with_body
            .find("returnregister_then_load(attempt,Reload::All).await;}")
            .expect("the register-first branch must return");
        let cancel = with_body
            .find("cancel_register_ack();")
            .expect("a stale register wait must be cancelled");
        let list = with_body.find("fire_list_rooms_request().await").unwrap();
        assert!(
            register_first_end < cancel && cancel < list,
            "the list-first path itself must cancel a stale wait before listing"
        );
        assert!(
            with_body[list..].contains(
                "crate::util::safe_spawn_local(asyncmove{crate::util::sleep(std::time::Duration::from_millis(DM_LOAD_FALLBACK_MS)).await;ifload_attempt_is_current(attempt)&&!registered_this_attempt(){request_outbound_dms_once();}});"
            ),
            "the DM backstop must wait, and skip a superseded or registering attempt"
        );

        let register: String = fn_body(&production, "async fn register_then_load(")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            register.starts_with("asyncfnregister_then_load(attempt:u32,reload:Reload)->Result<(),String>{ifreload==Reload::Unanswered{crate::util::sleep(std::time::Duration::from_millis(MISSING_BACKOFF_LAPSE_MS)).await;if!load_attempt_is_current(attempt){returnOk(());}}"),
            "only the recovery waits out the backoff, and re-checks the attempt after"
        );
        let timed_out = register.find("RegisterAckWait::TimedOut=>{").unwrap();
        let timed_out_arm = &register[timed_out..];
        let timed_out_arm =
            &timed_out_arm[..timed_out_arm.find("RegisterAckWait::Superseded").unwrap()];
        assert!(timed_out_arm.contains("disarm_register_ack(generation);"));
        assert!(register.contains("should_relist(reload,list_answered_this_attempt(attempt))"));

        let fire_list = fn_body(&production, "async fn fire_list_rooms_request()");
        let marker = fire_list
            .find("LIST_OUTSTANDING.store(attempt.wrapping_add(1)")
            .expect("the list send must arm the outstanding marker");
        assert!(marker < fire_list.find("api.send(delegate_request)").unwrap());

        assert!(
            fn_body(&production, "pub(crate) fn request_outbound_dms_once()")
                .contains("claim_once_per_attempt(&DMS_REQUESTED_FOR_ATTEMPT, attempt)")
        );
        let rh = response_handler_production();
        let gate = rh.find("if claim_list_load() {").unwrap();
        let load = rh.find("load_rooms_per_room(keys).await;").unwrap();
        assert!(
            rh[gate..load].contains("request_outbound_dms_once();"),
            "the DM load must start from the current delegate's first ListResponse"
        );
    }

    /// freenet/river#757 / #629: the save must classify a write after the
    /// load's seed as the session's first.
    #[test]
    fn save_passes_the_seed_aware_first_write_flag() {
        let production = chat_delegate_production();
        let save = fn_body(&production, "async fn do_save_rooms_to_delegate(");
        let squashed: String = save.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(squashed.contains("slot_after_write(outcome,is_first_write_of_session(prev),"));
    }

    /// freenet/river#757: one registration per attempt, however many requests
    /// come back Missing, and a new attempt may register again.
    #[test]
    fn registration_is_claimed_once_per_attempt() {
        let slot = AtomicU32::new(0);
        assert!(claim_once_per_attempt(&slot, 7));
        assert!(
            !claim_once_per_attempt(&slot, 7),
            "the list and the DM load both report Missing: one registration"
        );
        assert!(
            claim_once_per_attempt(&slot, 8),
            "a later attempt registers again"
        );
        let production = chat_delegate_production();
        assert!(fn_body(&production, "fn claim_registration(")
            .contains("claim_once_per_attempt(&REGISTERED_FOR_ATTEMPT, attempt)"));
    }

    /// The page load's own attempt is `LOAD_ATTEMPT_GEN == 0` and every claim
    /// slot starts at 0, so the marker is `attempt + 1`: a fresh slot must GRANT
    /// attempt 0, or the first `ListResponse` of every page load is ignored as
    /// "already claimed" and no room ever loads. `registration_is_claimed_once`
    /// uses attempt 7, which hides this.
    #[test]
    fn a_fresh_slot_grants_the_first_attempt_of_a_page_load() {
        let slot = AtomicU32::new(0);
        assert!(claim_once_per_attempt(&slot, 0));
        assert!(!claim_once_per_attempt(&slot, 0), "once per attempt");
    }

    /// freenet/river#757: a normal setup lists rooms (and loads outbound DMs)
    /// WITHOUT registering the delegate first; only Retry registers up front.
    #[test]
    fn set_up_chat_delegate_lists_before_registering() {
        let production = chat_delegate_production();
        let body = fn_body(&production, "async fn set_up_chat_delegate_with(");
        let register_first = body
            .find("if register_first {")
            .expect("the register-first path must be explicit");
        let register_arm = body.get(register_first..).unwrap();
        let register_arm = register_arm
            .get(..register_arm.find("}").expect("arm closes"))
            .unwrap();
        assert!(register_arm.contains("register_then_load(attempt, Reload::All)"));
        let after = body.get(register_first + register_arm.len()..).unwrap();
        assert!(
            !after.contains("RegisterDelegate") && !after.contains("register_then_load("),
            "the normal path must not register before listing"
        );
        assert!(after.contains("fire_list_rooms_request().await"));
        assert!(
            !after.contains("fire_load_outbound_dms_request("),
            "the DM load must wait until the delegate is known present"
        );
        assert!(
            response_handler_production().contains("request_outbound_dms_once();"),
            "an answered room list must start the outbound-DM load"
        );
        assert!(fn_body(&production, "async fn register_then_load(")
            .contains("if claim_once_per_attempt(&DMS_REQUESTED_FOR_ATTEMPT, attempt) {"));
        assert!(
            fn_body(&production, "pub async fn set_up_chat_delegate()")
                .contains("set_up_chat_delegate_with(false)"),
            "a connect or wake must take the list-first path"
        );
        assert!(
            fn_body(
                &production,
                "pub async fn set_up_chat_delegate_registering()"
            )
            .contains("set_up_chat_delegate_with(true)"),
            "Retry must take the register-first path"
        );

        // A pre-#5729 node's empty reply is routed to the same handler, but
        // only while this attempt has not registered.
        let note = fn_body(
            &production,
            "pub(crate) fn note_delegate_response_for_register_ack(",
        );
        let squashed: String = note.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(squashed.contains(
            "values_len==0&&is_current_delegate_key(key)&&!registered_this_attempt()&&list_outstanding_this_attempt()"
        ));
        assert!(note.contains("on_current_delegate_missing();"));
    }

    /// freenet/river#757: a second current-delegate ListResponse in one attempt
    /// must not start a second room load.
    #[test]
    fn a_second_list_response_in_an_attempt_is_ignored() {
        let slot = AtomicU32::new(0);
        assert!(claim_once_per_attempt(&slot, 3));
        assert!(
            !claim_once_per_attempt(&slot, 3),
            "same attempt: no second load"
        );
        let production = chat_delegate_production();
        assert!(fn_body(&production, "pub(crate) fn claim_list_load()")
            .contains("&LIST_ANSWERED_FOR_ATTEMPT,"));
        let rh = response_handler_production();
        let spawn = rh
            .find("load_rooms_per_room(keys).await;")
            .expect("current-delegate ListResponse branch must exist");
        let gate = rh
            .find("if claim_list_load() {")
            .expect("the room load must be gated on claim_list_load");
        let note = rh.find("note_current_list_response();").unwrap();
        assert!(note < gate && gate < spawn);
    }

    /// freenet/river#709 wiring: whenever the delegate is registered
    /// (`register_then_load`), the list and outbound-DM requests are sent only
    /// after `wait_for_register_ack`, the slot is armed before the register is
    /// sent, and the response handler feeds every `DelegateResponse` to the
    /// slot.
    #[test]
    fn register_then_load_lists_rooms_only_after_register_reply() {
        let production = chat_delegate_production();
        let body = fn_body(&production, "async fn register_then_load(");

        let arm = body
            .find("arm_register_ack(")
            .expect("the ack slot must be armed");
        let send = body
            .find("DelegateRequest::RegisterDelegate")
            .expect("the delegate must be registered");
        assert!(arm < send, "arm the ack slot BEFORE sending the register");

        // The fire calls must sit inside the spawned waiter, after the wait,
        // after the Superseded arm returns, and behind the attempt gate.
        let spawn = body
            .find("crate::util::safe_spawn_local(async move {")
            .expect("the load must run in a spawned waiter");
        let spawn_end = spawn
            + body
                .get(spawn..)
                .unwrap()
                .find("\n            });\n")
                .expect("the spawned waiter must end");
        let waiter = body.get(spawn..spawn_end).unwrap();
        let wait = waiter
            .find("wait_for_register_ack(")
            .expect("the load must wait for the register reply");
        let superseded_arm = "RegisterAckWait::Superseded => {";
        let superseded = waiter
            .find(superseded_arm)
            .expect("a superseded waiter must be handled");
        let arm_body = waiter.get(superseded + superseded_arm.len()..).unwrap();
        let arm_body = arm_body
            .get(..arm_body.find('}').expect("the Superseded arm must close"))
            .unwrap();
        assert!(
            arm_body.contains("return;"),
            "a superseded waiter must return without loading"
        );
        for arm in [
            "RegisterAckWait::Failed => {",
            "RegisterAckWait::TimedOut => {",
        ] {
            let at = waiter
                .find(arm)
                .unwrap_or_else(|| panic!("`{arm}` must be handled"));
            let arm_body = waiter.get(at + arm.len()..).unwrap();
            let arm_body = arm_body
                .get(..arm_body.find("RegisterAckWait::").unwrap_or(arm_body.len()))
                .unwrap();
            assert!(
                !arm_body.contains("return"),
                "`{arm}` must load anyway, not return"
            );
        }
        let gate = waiter
            .find("if !load_attempt_is_current(attempt) {")
            .expect("the load must be gated on the attempt still being current");
        for call in [
            "fire_list_rooms_request().await",
            "fire_load_outbound_dms_request(attempt).await",
        ] {
            assert_eq!(body.matches(call).count(), 1, "exactly one `{call}`");
            let at = waiter
                .find(call)
                .unwrap_or_else(|| panic!("`{call}` must be inside the spawned waiter"));
            assert!(
                at > wait && at > superseded && at > gate,
                "`{call}` must come after the wait, the Superseded return and the attempt gate"
            );
        }
        // A pass superseded while its list was being sent must not send the DM
        // request on the new pass's connection.
        let list = waiter.find("fire_list_rooms_request().await").unwrap();
        let dms = waiter
            .find("fire_load_outbound_dms_request(attempt).await")
            .unwrap();
        assert!(
            waiter
                .get(list..dms)
                .unwrap()
                .contains("if !load_attempt_is_current(attempt) {"),
            "the attempt must be re-checked between the list and the DM request"
        );
        let err_arm = body
            .find("Err(e) => {")
            .expect("the send's Err arm must exist");
        assert!(
            body.get(err_arm..)
                .unwrap()
                .contains("disarm_register_ack(register_ack.generation)"),
            "the send failure must disarm only the wait it armed"
        );

        let rh = response_handler_production();
        let arm_start = rh
            .find("HostResponse::DelegateResponse { key, values } => {")
            .expect("DelegateResponse arm must exist");
        assert!(
            rh.get(arm_start..arm_start + 300)
                .unwrap()
                .contains("note_delegate_response_for_register_ack(&key, values.len())"),
            "the response handler must feed every DelegateResponse to the register ack slot"
        );
    }

    /// freenet/river#590: leaving a room must record an AUTHORITATIVE tombstone
    /// rank, and rejoining must clear it.
    ///
    /// This is the hole a reviewer actively cleared as safe before probing it, so
    /// it is exactly the one that gets tidied away later. Without the stamp, an
    /// in-session leave sits UNRANKED, a legacy generation that AGREES the room
    /// is gone stamps its own concrete rank over the implicit maximum, and a
    /// higher-ranked `Present` from a later generation then resurrects the room —
    /// which the migration's re-save persists.
    #[test]
    fn leaving_records_an_authoritative_tombstone_rank_and_rejoining_clears_it() {
        // A room key no other test uses: the registry is a process-global.
        let vk = SigningKey::from_bytes(&[0x7Eu8; 32]).verifying_key();
        let key = vk.to_bytes();

        clear_room_rejoined(&vk);
        let after_leave = with_identity_source_ranks(|r| r.tombstone.get(&key).copied());
        assert_eq!(
            after_leave,
            Some(crate::room_data::SOURCE_RANK_AUTHORITATIVE),
            "an in-session leave must be recorded as authoritative, not left to \
             the `unwrap_or` default that any agreeing source can displace"
        );

        mark_room_rejoined(vk);
        let after_rejoin = with_identity_source_ranks(|r| r.tombstone.get(&key).copied());
        assert_eq!(
            after_rejoin, None,
            "rejoining must clear the tombstone rank — `removed_rooms` and the \
             rank are two halves of one record and must be cleared together, or a \
             stale high rank suppresses a later legitimate Present"
        );
    }

    /// freenet/river#527: the whole generation-ranked identity fix rests on
    /// `LEGACY_DELEGATES` being in AGE order (oldest first), because an entry's
    /// INDEX is used as its authority. `legacy_delegates.toml` is append-only
    /// and `freenet-migrate-build` emits it in file order, but nothing else
    /// enforces that — if a future generator ever sorted or reversed the list,
    /// the fix would silently INVERT and start preferring the oldest copy,
    /// which is the exact bug it exists to prevent.
    ///
    /// The load-bearing check is the DATE MONOTONICITY assertion below. Every
    /// index-based assertion here is an identity — `source_rank_for_delegate_key`
    /// IS `position()` over this array, so "rank == index" holds for ANY
    /// ordering — and anchoring on two specific keys is not enough either: a
    /// lexicographic sort by version string ("V10" < "V2") leaves V1 first and
    /// V29 late, so `rank(V1) < rank(V29)` would still pass while V3 outranked
    /// V29. Only reading the emitted DATES, which the array position cannot
    /// influence, actually detects a reordering.
    #[test]
    fn legacy_delegate_ranks_run_oldest_to_newest_and_below_the_current_delegate() {
        assert!(
            !LEGACY_DELEGATES.is_empty(),
            "need at least one legacy generation to check"
        );

        // THE REAL CHECK: the generated registry carries each entry's date as a
        // trailing `(YYYY-MM-DD)` comment, emitted in array order. Those dates
        // must be non-decreasing, or the array is no longer in age order and
        // every rank derived from it is wrong.
        let generated = include_str!(concat!(env!("OUT_DIR"), "/legacy_delegates.rs"));
        let dates: Vec<&str> = generated
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("// V"))
            .filter_map(|l| {
                // The description itself may contain parentheses, so take the
                // LAST parenthesised group on the line.
                let open = l.rfind('(')?;
                let close = l.rfind(')')?;
                (close > open).then(|| &l[open + 1..close])
            })
            .filter(|d| d.len() == 10 && d.as_bytes()[4] == b'-')
            .collect();

        // Vacuity guard: if the comment format ever changes, the parse above
        // would silently yield nothing and the monotonicity check would pass
        // over an empty list.
        assert_eq!(
            dates.len(),
            LEGACY_DELEGATES.len(),
            "must parse one date per legacy entry — got {dates:?}; if the codegen's \
             comment format changed, this pin has gone blind and must be updated"
        );

        // ISO-8601 dates compare chronologically as strings.
        for pair in dates.windows(2) {
            assert!(
                pair[0] <= pair[1],
                "legacy delegate registry is NOT in age order ({} comes before {}) — \
                 an entry's index is its authority rank, so the #527 identity \
                 ordering is now inverted and the OLDEST copy would win conflicts",
                pair[0],
                pair[1]
            );
        }

        // Each entry's rank is its index (identity given the implementation, but
        // it also catches duplicate keys, which would collapse two generations
        // onto one rank).
        for (i, (key_bytes, _)) in LEGACY_DELEGATES.iter().enumerate() {
            assert_eq!(
                source_rank_for_delegate_key(key_bytes.as_slice()),
                i as u32,
                "legacy entry {i} must rank at its index"
            );
        }

        // Anchor to V42 (2026-12-03, the oldest retained generation after
        // pruning pre-December 2026 entries) and check it ranks below the
        // current delegate.
        fn hex32(s: &str) -> [u8; 32] {
            let mut out = [0u8; 32];
            for (i, b) in out.iter_mut().enumerate() {
                *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).expect("valid hex byte");
            }
            out
        }
        let v42 = hex32("d39166581bb0a449ab02f4f0206de646df67c14c4f24aded4ec637d9aff016f7");

        assert!(
            is_legacy_delegate_key(&v42),
            "V42 must still be in the registry for this test to mean anything"
        );

        let v42_rank = source_rank_for_delegate_key(&v42);
        assert!(
            v42_rank < current_delegate_source_rank(),
            "the current delegate must outrank every legacy generation"
        );

        // Multi-generation ordering check on a synthetic oldest-first table so
        // rank monotonicity stays tested even when the live registry has 1 row.
        let synthetic = [
            ([1u8; 32], [11u8; 32]),
            ([2u8; 32], [12u8; 32]),
            ([3u8; 32], [13u8; 32]),
        ];
        assert_eq!(source_rank_in(&synthetic, &[1u8; 32]), 0);
        assert_eq!(source_rank_in(&synthetic, &[2u8; 32]), 1);
        assert_eq!(source_rank_in(&synthetic, &[3u8; 32]), 2);
        assert_eq!(source_rank_in(&synthetic, &[99u8; 32]), 3);
    }

    /// An unrecognised key is the current delegate — the only non-legacy
    /// delegate River talks to — so it must get the top delegate rank rather
    /// than accidentally ranking as the oldest generation (index 0).
    #[test]
    fn an_unknown_delegate_key_ranks_as_the_current_delegate() {
        let unknown = [0xABu8; 32];
        assert!(
            !is_legacy_delegate_key(&unknown),
            "fixture must not collide with a real legacy key"
        );
        assert_eq!(
            source_rank_for_delegate_key(&unknown),
            current_delegate_source_rank()
        );
    }

    /// freenet/river#763 review A1: migrated data may be merged and saved only
    /// for the CURRENT load attempt, once it read the whole current room set,
    /// and while nothing it loaded failed.
    #[test]
    fn the_room_set_is_complete_only_for_the_current_clean_attempt() {
        // latch = attempt + 1; a LEGACY probe's failure is not an input
        // (#768 round 2 item 1).
        assert!(room_set_complete_core(1, 0, 0), "first attempt, clean");
        assert!(
            !room_set_complete_core(0, 0, 0),
            "never marked (or the current read failed)"
        );
        assert!(!room_set_complete_core(1, 0, 1), "a newer attempt began");
        assert!(
            !room_set_complete_core(1, 1, 1),
            "a mark for an older attempt does not vouch for the new one"
        );
        assert!(room_set_complete_core(8, 7, 7));
    }

    /// freenet/river#763: the journal is the ONLY migration authority. The
    /// `localStorage` "done" seal and "in progress" flag it replaced never
    /// persisted in the gateway's sandboxed iframe (localStorage throws there),
    /// and outside it they were a second authority that could disagree with
    /// the journal: a seal suppressing a walk the journal still needs. This
    /// pins that neither comes back.
    #[test]
    fn no_localstorage_migration_authority_remains() {
        let files = [
            ("chat_delegate.rs", include_str!("chat_delegate.rs")),
            (
                "freenet_api/response_handler.rs",
                include_str!("freenet_api/response_handler.rs"),
            ),
            (
                "freenet_api/freenet_synchronizer.rs",
                include_str!("freenet_api/freenet_synchronizer.rs"),
            ),
        ];
        // Built from parts so this test's own source cannot match itself.
        let needles = [
            ["mark_legacy_migration", "_done("].concat(),
            ["is_legacy_migration", "_done("].concat(),
            ["legacy_migration", "_in_progress("].concat(),
            ["LEGACY_SEAL", "_PENDING"].concat(),
            ["river_legacy_migration", "_done:"].concat(),
        ];
        for (name, src) in files {
            for needle in &needles {
                assert!(
                    !src.contains(needle.as_str()),
                    "{name} still mentions `{needle}`: the migration journal must be the \
                     only authority (freenet/river#763)"
                );
            }
        }
    }

    /// A deliberate identity choice must outrank every delegate generation, so
    /// no load — however new — can undo an import (freenet/river#414 + #527).
    #[test]
    fn an_authoritative_identity_source_outranks_every_delegate() {
        // A room key no other test uses: the registry is a process-global.
        let room_key = [0x5Au8; 32];
        mark_identity_source_authoritative(room_key);
        let rank = with_identity_source_ranks(|ranks| ranks.identity.get(&room_key).copied());
        assert_eq!(rank, Some(crate::room_data::SOURCE_RANK_AUTHORITATIVE));
        assert!(
            rank.unwrap() > current_delegate_source_rank(),
            "an explicit choice must outrank the current delegate too"
        );
    }

    /// Blocker-1 pin (freenet/river#394): the chat-delegate cipher/nonce must be
    /// STABLE within a process. In the production gateway iframe `localStorage`
    /// throws (opaque origin), so both persistence sides no-op; the pre-fix code
    /// therefore re-generated fresh material on every `set_up_chat_delegate()`
    /// (fired on each reconnect / sleep-wake), rotating the cipher within a page.
    /// On the native target there is no `localStorage` cfg block, so this
    /// exercises exactly that fallback: repeated calls must return identical
    /// bytes via the in-memory cache.
    #[test]
    fn cipher_material_is_stable_within_process() {
        let a = chat_delegate_cipher_material();
        let b = chat_delegate_cipher_material();
        assert_eq!(a.0, b.0, "cipher must be stable within the process");
        assert_eq!(a.1, b.1, "nonce must be stable within the process");
        // And it must actually be generated (a CSPRNG value, not left zeroed).
        assert_ne!(a.0, [0u8; 32], "cipher must be randomly generated");
        assert_ne!(a.1, [0u8; 24], "nonce must be randomly generated");
    }

    /// freenet/river#345 round-9 (pure decision): a `Present` save overwrites a
    /// remote tombstone ONLY when the user explicitly rejoined this session; a
    /// background update to a room left in another tab adopts the leave instead
    /// of resurrecting it. This is what per-room keys + this rule give us that
    /// the single-blob design could not.
    #[test]
    fn present_action_resolves_rejoin_vs_remote_leave() {
        assert_eq!(
            present_action(SlotKind::Absent, false),
            PresentAction::StoreFresh
        );
        assert_eq!(
            present_action(SlotKind::Absent, true),
            PresentAction::StoreFresh
        );
        assert_eq!(
            present_action(SlotKind::Present, false),
            PresentAction::MergeState
        );
        assert_eq!(
            present_action(SlotKind::Present, true),
            PresentAction::MergeState
        );
        // The round-9 crux:
        assert_eq!(
            present_action(SlotKind::Tombstone, false),
            PresentAction::AbortAdoptLeave,
            "a background update must NOT resurrect a room left in another tab"
        );
        assert_eq!(
            present_action(SlotKind::Tombstone, true),
            PresentAction::StoreFresh,
            "an explicit rejoin overwrites the tombstone"
        );
    }

    fn empty_rooms() -> crate::room_data::Rooms {
        use std::collections::{HashMap, HashSet};
        crate::room_data::Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: HashSet::new(),
            notification_modes: HashMap::new(),
            room_order: Vec::new(),
            migrated_rooms: Vec::new(),
        }
    }

    /// `cas_write_key` stores the reconciled bytes at the generation just read,
    /// and reports `Stored` (a write happened).
    #[test]
    fn cas_write_key_stores_reconciled_value() {
        let stored = std::cell::RefCell::new(None);
        let wrote = futures::executor::block_on(cas_write_key(
            |_current| Ok(Some(b"v1".to_vec())),
            || async { Ok::<_, String>((None, 0u64)) },
            |value, expected| {
                assert_eq!(expected, 0, "stores at the generation just read");
                *stored.borrow_mut() = Some(value);
                async move { Ok(CasStoreResult::Stored { generation: 1 }) }
            },
        ))
        .unwrap_or_else(|e| panic!("cas_write_key failed: {e}"));
        assert_eq!(wrote, CasWriteOutcome::Stored, "a store must report Stored");
        assert_eq!(*stored.borrow(), Some(b"v1".to_vec()));
    }

    /// `reconcile` returning `None` aborts the write — nothing is stored, and
    /// the call reports `Aborted` so the caller records the delegate's actual
    /// (un-overwritten) state rather than a phantom `Present` (code-first review).
    #[test]
    fn cas_write_key_abort_does_not_store() {
        let stores = std::cell::RefCell::new(0u32);
        let wrote = futures::executor::block_on(cas_write_key(
            |_current| Ok(None),
            || async { Ok::<_, String>((Some(b"remote".to_vec()), 5u64)) },
            |_value, _expected| {
                *stores.borrow_mut() += 1;
                async move { Ok(CasStoreResult::Stored { generation: 6 }) }
            },
        ))
        .unwrap_or_else(|e| panic!("cas_write_key failed: {e}"));
        assert_eq!(
            wrote,
            CasWriteOutcome::Aborted,
            "abort (None) must report Aborted"
        );
        assert_eq!(*stores.borrow(), 0, "abort (None) must not store");
    }

    /// On a `Conflict` the key is RE-READ and `reconcile` re-runs against the
    /// fresh value/generation, storing at the new generation.
    #[test]
    fn cas_write_key_retries_on_conflict() {
        let gets = std::cell::RefCell::new(0u32);
        let reconciles = std::cell::RefCell::new(0u32);
        let get_gens = std::cell::RefCell::new(vec![7u64, 0u64]); // popped: 0 then 7
        let store_script = std::cell::RefCell::new(vec![
            CasStoreResult::Stored { generation: 8 },
            CasStoreResult::Conflict {
                current_generation: 7,
                current_value: None,
            },
        ]);
        let store_expected = std::cell::RefCell::new(Vec::new());

        futures::executor::block_on(cas_write_key(
            |_current| {
                *reconciles.borrow_mut() += 1;
                Ok(Some(b"v".to_vec()))
            },
            || {
                *gets.borrow_mut() += 1;
                let g = get_gens.borrow_mut().pop().expect("get gen");
                async move { Ok::<_, String>((None, g)) }
            },
            |_value, expected| {
                store_expected.borrow_mut().push(expected);
                let r = store_script.borrow_mut().pop().expect("store response");
                async move { Ok(r) }
            },
        ))
        .unwrap_or_else(|e| panic!("cas_write_key failed: {e}"));

        assert_eq!(*gets.borrow(), 2, "must re-read on conflict");
        assert_eq!(*reconciles.borrow(), 2, "reconcile re-runs on conflict");
        assert_eq!(
            *store_expected.borrow(),
            vec![0, 7],
            "the retry stores at the re-read generation"
        );
    }

    /// Re-storing the bytes the delegate ALREADY holds is reported as
    /// `Unchanged` and issues no store at all (freenet/river#629).
    ///
    /// This covers the write-amplification saving only. Whether the load-time
    /// save arms the debounce is decided by `first_write_of_session` in
    /// [`slot_after_write`], not here — a byte comparison cannot be relied on
    /// to fire, which is the whole reason the arming rule does not use one.
    #[test]
    fn cas_write_key_reports_unchanged_and_skips_identical_store() {
        let stores = std::cell::RefCell::new(0u32);
        let outcome = futures::executor::block_on(cas_write_key(
            |_current| Ok(Some(b"same".to_vec())),
            || async { Ok::<_, String>((Some(b"same".to_vec()), 3u64)) },
            |_value, _expected| {
                *stores.borrow_mut() += 1;
                async move { Ok(CasStoreResult::Stored { generation: 4 }) }
            },
        ))
        .unwrap_or_else(|e| panic!("cas_write_key failed: {e}"));
        assert_eq!(outcome, CasWriteOutcome::Unchanged);
        assert_eq!(*stores.borrow(), 0, "identical bytes must not be re-stored");
    }

    /// A byte DIFFERENCE against the stored value is still a real write, so the
    /// no-op detection above cannot swallow a genuine change.
    #[test]
    fn cas_write_key_stores_when_bytes_differ() {
        let stores = std::cell::RefCell::new(0u32);
        let outcome = futures::executor::block_on(cas_write_key(
            |_current| Ok(Some(b"new".to_vec())),
            || async { Ok::<_, String>((Some(b"old".to_vec()), 3u64)) },
            |_value, _expected| {
                *stores.borrow_mut() += 1;
                async move { Ok(CasStoreResult::Stored { generation: 4 }) }
            },
        ))
        .unwrap_or_else(|e| panic!("cas_write_key failed: {e}"));
        assert_eq!(outcome, CasWriteOutcome::Stored);
        assert_eq!(*stores.borrow(), 1);
    }

    /// The freenet/river#629 invariant, exercised against the real
    /// [`slot_after_write`] mapping rather than restating it.
    ///
    /// The load-time save must NOT arm the snapshot debounce, whether or not
    /// the CAS happened to prove the bytes identical. Resting this on byte
    /// equality alone is what an earlier cut of the fix did, and it failed
    /// silently for rooms carrying a nondeterministically-encoded field.
    ///
    /// Pinned as a unit because the end-to-end sequence (hydrate -> self-save
    /// -> network converges -> save) spans the synchronizer, the Dioxus effect
    /// in `app.rs` and the websocket, and was therefore never covered by
    /// #534's own tests — which is exactly why the regression shipped.
    #[test]
    fn the_first_write_of_a_session_never_arms_the_snapshot_debounce() {
        let present_without_timestamp = SavedSlot::Present {
            content: 1,
            critical: Some(2),
            written_at_ms: None,
        };

        // Bytes provably identical: nothing was persisted at all.
        assert_eq!(
            slot_after_write(CasWriteOutcome::Unchanged, true, 1, Some(2), 9_000.0),
            present_without_timestamp,
            "an Unchanged write persists nothing and must record no timestamp"
        );
        // The load-time echo, where the bytes did NOT compare equal (e.g. a
        // map re-encoded in a different order, or hydration legitimately
        // rewriting the room). Still the snapshot we just loaded, so still
        // must not start the window. This is the case byte equality missed.
        assert_eq!(
            slot_after_write(CasWriteOutcome::Stored, true, 1, Some(2), 9_000.0),
            present_without_timestamp,
            "the first write of a session is the hydrated snapshot, not new state"
        );

        // A later write IS new state, and arms the window — so #534's
        // write-amplification fix is preserved, not weakened.
        assert_eq!(
            slot_after_write(CasWriteOutcome::Stored, false, 3, Some(2), 9_000.0),
            SavedSlot::Present {
                content: 3,
                critical: Some(2),
                written_at_ms: Some(9_000.0),
            },
            "a subsequent real write must arm the debounce window"
        );
        assert!(
            should_defer_cache_only_save(0.0),
            "a cache-only change right after a real write is still deferred"
        );

        // An Unchanged write later in the session still persisted nothing.
        assert_eq!(
            slot_after_write(CasWriteOutcome::Unchanged, false, 1, Some(2), 9_000.0),
            present_without_timestamp
        );

        // An abort records the tombstone the delegate actually holds.
        assert_eq!(
            slot_after_write(CasWriteOutcome::Aborted, false, 4, Some(2), 9_000.0),
            SavedSlot::Tombstone
        );
    }

    /// The defer branch matches only `written_at_ms: Some(_)`, so a slot the
    /// rule above recorded can never reach `should_defer_cache_only_save`.
    /// Pins the coupling between the two halves of the fix.
    #[test]
    fn a_slot_with_no_write_timestamp_is_not_deferrable() {
        for outcome in [CasWriteOutcome::Unchanged, CasWriteOutcome::Stored] {
            let slot = slot_after_write(outcome, true, 1, Some(2), 9_000.0);
            assert!(
                !matches!(
                    slot,
                    SavedSlot::Present {
                        written_at_ms: Some(_),
                        ..
                    }
                ),
                "{outcome:?} on the first write of a session must not be deferrable against"
            );
        }
    }

    /// `RoomData::invitation_secrets` must encode canonically, so that a
    /// hydrate-then-re-serialize reproduces the on-disk bytes and the no-op
    /// detection can actually fire. It was a `HashMap`, whose CBOR key order
    /// follows each map's own random seed (freenet/river#629).
    ///
    /// Deliberately uses several entries and several independent round trips:
    /// a single entry, or a single trip, would pass under the old type too.
    #[test]
    fn a_persisted_room_re_serializes_to_identical_bytes() {
        let mut room = room_fixture();
        for v in 0..8u32 {
            room.invitation_secrets.insert(v, [v as u8; 32]);
        }
        // CONTROL: prove the hazard this test guards against is real, so the
        // test cannot pass merely because CBOR happens to be deterministic for
        // everything. A `HashMap` with the same contents must actually
        // re-encode differently across round trips; if this control ever stops
        // failing to match, the guard above has become vacuous and the whole
        // rationale needs re-checking.
        {
            #[derive(serde::Serialize, serde::Deserialize)]
            struct HashMapControl {
                secrets: HashMap<u32, [u8; 32]>,
            }
            let control = HashMapControl {
                secrets: (0..8u32).map(|v| (v, [v as u8; 32])).collect(),
            };
            let mut first = Vec::new();
            ciborium::ser::into_writer(&control, &mut first).expect("serialize control");
            let differed = (0..8).any(|_| {
                let hydrated: HashMapControl =
                    ciborium::de::from_reader(&first[..]).expect("deserialize control");
                let mut again = Vec::new();
                ciborium::ser::into_writer(&hydrated, &mut again).expect("re-serialize control");
                again != first
            });
            assert!(
                differed,
                "control: a HashMap field was expected to re-encode differently \
                 across round trips. If it no longer does, this test proves nothing."
            );
        }

        let mut on_disk = Vec::new();
        ciborium::ser::into_writer(&room, &mut on_disk).expect("serialize");

        for trip in 0..8 {
            let hydrated: crate::room_data::RoomData =
                ciborium::de::from_reader(&on_disk[..]).expect("deserialize");
            let mut again = Vec::new();
            ciborium::ser::into_writer(&hydrated, &mut again).expect("re-serialize");
            assert_eq!(
                again, on_disk,
                "round trip {trip} re-encoded the same room to different bytes; \
                 a persisted field has a nondeterministic encoding"
            );
        }
    }

    /// Exhaustion after `ROOMS_CAS_MAX_ATTEMPTS` consecutive conflicts errors.
    #[test]
    fn cas_write_key_exhaustion_errors() {
        let stores = std::cell::RefCell::new(0u32);
        let result = futures::executor::block_on(cas_write_key(
            |_current| Ok(Some(b"v".to_vec())),
            || async { Ok::<_, String>((None, 0u64)) },
            |_value, _expected| {
                *stores.borrow_mut() += 1;
                async move {
                    Ok(CasStoreResult::Conflict {
                        current_generation: 1,
                        current_value: None,
                    })
                }
            },
        ));
        assert!(result.is_err());
        assert_eq!(*stores.borrow(), ROOMS_CAS_MAX_ATTEMPTS);
    }

    /// A `Failed` store propagates immediately.
    #[test]
    fn cas_write_key_propagates_failed() {
        let result = futures::executor::block_on(cas_write_key(
            |_current| Ok(Some(b"v".to_vec())),
            || async { Ok::<_, String>((None, 0u64)) },
            |_value, _expected| async move {
                Ok(CasStoreResult::Failed("secret store error".to_string()))
            },
        ));
        match result {
            Err(e) => assert_eq!(e, "secret store error"),
            Ok(_) => panic!("expected the Failed result to propagate as an error"),
        }
    }

    /// `reconcile_room_tombstone`: absent → writes a Tombstone slot; already a
    /// Tombstone → no-op (None), so we don't churn.
    #[test]
    fn reconcile_room_tombstone_writes_then_noops() {
        let out = reconcile_room_tombstone(None)
            .unwrap()
            .expect("absent slot should store a tombstone");
        assert!(matches!(
            ciborium::from_reader::<RoomSlot, _>(out.as_slice()),
            Ok(RoomSlot::Tombstone)
        ));
        assert!(
            reconcile_room_tombstone(Some(&out)).unwrap().is_none(),
            "already-tombstoned slot must be a no-op"
        );
    }

    // ---- freenet/river#533: room-state snapshot debounce ----
    //
    // These pin the field classification that makes the debounce safe. If a
    // field that CANNOT be reconstructed from the room contract ever stops
    // moving `critical_hash`, its write would be deferred by up to
    // ROOM_SNAPSHOT_MIN_INTERVAL_MS, and a tab closed inside that window would
    // lose it permanently. `self_sk` is the sharp case: lose it and the user
    // loses their identity in that room.

    fn room_fixture() -> RoomData {
        crate::room_data::test_minimal_room_data(SigningKey::from_bytes(&[9u8; 32]).verifying_key())
    }

    /// A room as a current build stores it: `self_vk` already backfilled, so
    /// the load seeds it.
    fn seedable_room() -> RoomData {
        let mut room = room_fixture();
        room.backfill_self_vk();
        room
    }

    /// The save's view of a room: its content and critical hashes, computed
    /// exactly as `do_save_rooms_to_delegate` computes them.
    fn save_hashes(room: &RoomData) -> (u64, Option<u64>) {
        let mut buf = Vec::new();
        ciborium::ser::into_writer(room, &mut buf).unwrap();
        (content_hash(&buf), critical_hash(room))
    }

    /// freenet/river#757: the save right after a load must not re-read (or
    /// rewrite) a room the load just read and hydration left unchanged. The
    /// load seeds the slot from the bytes the delegate returned, the save finds
    /// the same content, and does nothing.
    #[test]
    fn load_seed_makes_the_post_load_save_skip_an_unchanged_room() {
        let room = seedable_room();
        let vk = room.owner_vk;
        ROOM_SLOT_STATE.with(|c| c.borrow_mut().remove(&vk));
        let loaded: RoomSlot =
            ciborium::from_reader(&present_slot_bytes(&room)[..]).expect("slot decodes");
        seed_saved_slots_from_load(&[(vk, loaded)], None);

        let prev = ROOM_SLOT_STATE.with(|c| c.borrow().get(&vk).copied());
        let (h, crit) = save_hashes(&room);
        assert_eq!(prev, Some(SavedSlot::Loaded { content: h }));
        assert_eq!(
            present_save_decision(prev, h, crit, false, now_ms()),
            PresentSaveDecision::Unchanged
        );
        // Without the seed, the same save had to read the room back.
        assert_eq!(
            present_save_decision(None, h, crit, false, now_ms()),
            PresentSaveDecision::Write
        );
    }

    /// A room that hydration (or the network, moments later) changed must
    /// still be written, and written NOW: the seed records no write time, so
    /// the #533 debounce cannot defer it (that would be freenet/river#629).
    /// A critical change is written either way.
    #[test]
    fn load_seed_never_skips_or_defers_a_changed_room() {
        let room = seedable_room();
        let vk = room.owner_vk;
        ROOM_SLOT_STATE.with(|c| c.borrow_mut().remove(&vk));
        let loaded: RoomSlot =
            ciborium::from_reader(&present_slot_bytes(&room)[..]).expect("slot decodes");
        seed_saved_slots_from_load(&[(vk, loaded)], None);
        let prev = ROOM_SLOT_STATE.with(|c| c.borrow().get(&vk).copied());

        let mut cache_changed = room.clone();
        cache_changed
            .room_state
            .configuration
            .configuration
            .configuration_version += 1;
        let (h, crit) = save_hashes(&cache_changed);
        assert_eq!(
            crit,
            save_hashes(&room).1,
            "fixture: only the cache changed"
        );
        assert_eq!(
            present_save_decision(prev, h, crit, false, now_ms()),
            PresentSaveDecision::Write,
            "the first change after a load must be written immediately (#629)"
        );

        // ...and that write is still the session's first for the room, so it
        // records no write time and cannot arm the debounce for the network
        // state that lands next (#629), exactly as with no seed at all.
        assert!(is_first_write_of_session(prev));
        assert!(is_first_write_of_session(None));
        assert_eq!(
            slot_after_write(
                CasWriteOutcome::Stored,
                is_first_write_of_session(prev),
                h,
                crit,
                5.0
            ),
            SavedSlot::Present {
                content: h,
                critical: crit,
                written_at_ms: None
            }
        );
        assert!(!is_first_write_of_session(Some(SavedSlot::Present {
            content: h,
            critical: crit,
            written_at_ms: None
        })));

        let mut critical_changed = room.clone();
        critical_changed.self_nickname = Some("renamed".to_string());
        let (h, crit) = save_hashes(&critical_changed);
        assert_ne!(
            crit,
            save_hashes(&room).1,
            "fixture: a critical field changed"
        );
        assert_eq!(
            present_save_decision(prev, h, crit, false, now_ms()),
            PresentSaveDecision::Write
        );
    }

    /// The seed fills only empty slots: on a reconnect's re-load the existing
    /// entry describes what this tab itself wrote, and its write time is what
    /// the #534 debounce runs on. Tombstones and `rooms_meta` are seeded too.
    #[test]
    fn load_seed_keeps_existing_slots_and_covers_tombstones_and_meta() {
        let room = seedable_room();
        let vk = room.owner_vk;
        let left = SigningKey::from_bytes(&[10u8; 32]).verifying_key();
        let written = SavedSlot::Present {
            content: 1,
            critical: Some(2),
            written_at_ms: Some(3.0),
        };
        ROOM_SLOT_STATE.with(|c| c.borrow_mut().insert(vk, written));
        META_SLOT_HASH.with(|c| *c.borrow_mut() = None);

        let meta = RoomsMeta::default();
        seed_saved_slots_from_load(
            &[
                (vk, RoomSlot::Present(Box::new(room))),
                (left, RoomSlot::Tombstone),
            ],
            Some(&meta),
        );

        assert_eq!(
            ROOM_SLOT_STATE.with(|c| c.borrow().get(&vk).copied()),
            Some(written)
        );
        assert_eq!(
            ROOM_SLOT_STATE.with(|c| c.borrow().get(&left).copied()),
            Some(SavedSlot::Tombstone)
        );
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&meta, &mut buf).unwrap();
        assert_eq!(
            META_SLOT_HASH.with(|c| *c.borrow()),
            Some(content_hash(&buf))
        );
    }

    /// A room whose stored blob predates `self_vk` is left unseeded, so the
    /// save still writes it once and its `self_vk` backfill
    /// (`reconcile_room_present`) is not starved by the skip.
    #[test]
    fn load_seed_leaves_a_room_needing_the_self_vk_backfill_to_the_save() {
        let mut room = room_fixture();
        room.self_vk = None;
        assert!(
            room.signing_key().is_some(),
            "fixture holds the private key"
        );
        let vk = room.owner_vk;
        ROOM_SLOT_STATE.with(|c| c.borrow_mut().remove(&vk));
        seed_saved_slots_from_load(&[(vk, RoomSlot::Present(Box::new(room)))], None);
        assert_eq!(ROOM_SLOT_STATE.with(|c| c.borrow().get(&vk).copied()), None);
    }

    /// Extracting the decision must not change the #533 debounce: a cache-only
    /// change shortly after a real write still defers, a flush never does.
    #[test]
    fn present_save_decision_keeps_the_snapshot_debounce() {
        let room = room_fixture();
        let (h, crit) = save_hashes(&room);
        let written = Some(SavedSlot::Present {
            content: h.wrapping_add(1),
            critical: crit,
            written_at_ms: Some(1_000.0),
        });
        assert_eq!(
            present_save_decision(written, h, crit, false, 2_000.0),
            PresentSaveDecision::Defer
        );
        assert_eq!(
            present_save_decision(written, h, crit, true, 2_000.0),
            PresentSaveDecision::Write
        );
        assert_eq!(
            present_save_decision(
                written,
                h,
                crit,
                false,
                1_000.0 + ROOM_SNAPSHOT_MIN_INTERVAL_MS
            ),
            PresentSaveDecision::Write
        );
    }

    /// Boundary + clock-skew behaviour of the debounce decision.
    ///
    /// The negative case is the important one. `now_ms()` is a WALL clock and
    /// can jump backwards (NTP correction, sleep/resume). A naive
    /// `elapsed < INTERVAL` test would read a backwards jump as "not elapsed
    /// yet" and defer the snapshot until the clock caught back up, stranding it
    /// for an unbounded time. It must fail safe toward writing instead.
    #[test]
    fn cache_only_save_defers_only_within_a_sane_elapsed_window() {
        assert!(should_defer_cache_only_save(0.0), "just written — defer");
        assert!(
            should_defer_cache_only_save(ROOM_SNAPSHOT_MIN_INTERVAL_MS - 1.0),
            "just inside the interval — defer"
        );
        assert!(
            !should_defer_cache_only_save(ROOM_SNAPSHOT_MIN_INTERVAL_MS),
            "at the interval — write"
        );
        assert!(
            !should_defer_cache_only_save(ROOM_SNAPSHOT_MIN_INTERVAL_MS + 1.0),
            "past the interval — write"
        );
        assert!(
            !should_defer_cache_only_save(-1000.0),
            "clock jumped BACKWARDS — must write, not defer, or the snapshot is \
             stranded until the wall clock catches up"
        );
        assert!(
            !should_defer_cache_only_save(f64::NAN),
            "non-finite elapsed must fail safe toward writing"
        );
        assert!(
            !should_defer_cache_only_save(f64::INFINITY),
            "non-finite elapsed must fail safe toward writing"
        );
    }

    /// The whole point: a new message mutates `room_state`, and that must NOT
    /// register as critical, otherwise nothing is ever deferred and the fix is
    /// inert.
    #[test]
    fn critical_hash_ignores_room_state_changes() {
        let base = room_fixture();
        let mut with_message = base.clone();
        with_message
            .room_state
            .configuration
            .configuration
            .max_recent_messages = 999;

        assert_ne!(
            content_hash(&{
                let mut b = Vec::new();
                ciborium::ser::into_writer(&with_message, &mut b).unwrap();
                b
            }),
            content_hash(&{
                let mut b = Vec::new();
                ciborium::ser::into_writer(&base, &mut b).unwrap();
                b
            }),
            "precondition: the mutation must change the FULL serialization, \
             otherwise this test proves nothing about the critical projection"
        );
        assert_eq!(
            critical_hash(&base),
            critical_hash(&with_message),
            "a room_state change must not be treated as critical — it is \
             reconstructible from the room contract"
        );
    }

    /// `last_read_message_id` advances on every message received while the room
    /// is open, so it must ride the cache tier too or the debounce never fires.
    #[test]
    fn critical_hash_ignores_last_read_message_id() {
        let base = room_fixture();
        let mut read = base.clone();
        read.last_read_message_id = Some(river_core::room_state::message::MessageId(
            freenet_scaffold::util::fast_hash(&[7u8]),
        ));

        assert_eq!(
            critical_hash(&base),
            critical_hash(&read),
            "last_read_message_id is a cache field (unread badge), not critical"
        );
    }

    /// THE data-loss guard. `self_sk` cannot be re-derived from the network, so
    /// a change to it must force an immediate write and never be debounced.
    #[test]
    fn critical_hash_reacts_to_self_sk() {
        let base = room_fixture();
        let mut rotated = base.clone();
        rotated.self_sk = Some(SigningKey::from_bytes(&[42u8; 32]));

        assert_ne!(
            critical_hash(&base),
            critical_hash(&rotated),
            "self_sk MUST be critical — it is unrecoverable, so deferring its \
             write risks permanent loss of the user's room identity"
        );
    }

    /// Membership proof and invite provenance are likewise not reconstructible
    /// from local state alone.
    #[test]
    fn critical_hash_reacts_to_invite_chain() {
        let base = room_fixture();
        let mut invited = base.clone();
        let owner_sk = SigningKey::from_bytes(&[5u8; 32]);
        let member = river_core::room_state::member::Member {
            owner_member_id: owner_sk.verifying_key().into(),
            invited_by: owner_sk.verifying_key().into(),
            member_vk: SigningKey::from_bytes(&[6u8; 32]).verifying_key(),
        };
        invited.invite_chain = vec![river_core::room_state::member::AuthorizedMember::new(
            member, &owner_sk,
        )];

        assert_ne!(
            critical_hash(&base),
            critical_hash(&invited),
            "invite_chain must be critical"
        );
    }

    /// Identity of the room itself must never be deferred.
    #[test]
    fn critical_hash_reacts_to_owner_vk() {
        let base = room_fixture();
        let mut other = base.clone();
        other.owner_vk = SigningKey::from_bytes(&[11u8; 32]).verifying_key();

        assert_ne!(
            critical_hash(&base),
            critical_hash(&other),
            "owner_vk must be critical"
        );
    }

    /// freenet/river#590 — THE SESSION BOUNDARY, end to end.
    ///
    /// Every other test for this fix stops at one side of the boundary: the
    /// merge tests prove the room comes back in memory, and the
    /// The delegate-side mechanism that makes `self_sk` migrate at all
    /// (freenet/river#612), turned from prose into a checked fact.
    ///
    /// A secret survives a delegate WASM re-key only if the migration probe's
    /// `ListRequest` can SEE it, and `ListRequest` returns exactly the delegate's
    /// `key_index`. So the two generic storage handlers add every key they write
    /// to that index, and `handle_store_signing_key` — the bespoke,
    /// deliberately-invisible path — does not. That asymmetry is the whole
    /// reason a room's private identity key survives today (it rides in the
    /// indexed `room:<vk>` blob) and the whole reason relocating it to a
    /// `signing_key:`-style secret would silently destroy it.
    ///
    /// The doc comments on `RoomData::self_sk` and `reconcile_room_present`
    /// assert this asymmetry; without this pin they are unverified prose that
    /// could rot the moment the delegate changes. Source-scraped because the
    /// behavioral version is untestable: on native targets `DelegateCtx`'s
    /// `set_secret` is a no-op and `get_secret` always returns `None`, so a test
    /// asserting "this secret never appears in a ListResponse" would pass
    /// whether or not the handler indexed it — a verification that cannot fail.
    ///
    /// Lives in the UI crate rather than beside the code it scrapes because the
    /// `chat-delegate` crate's own tests are not wired into CI (freenet/river#614);
    /// move it there once they are. Scraping another crate's file cannot
    /// self-match the needles the way an in-file pin can.
    #[test]
    fn only_the_indexed_delegate_paths_register_keys_for_migration() {
        let src = include_str!("../../../../delegates/chat-delegate/src/handlers.rs");

        let body = |anchor: &str| -> &str {
            let start = src
                .find(anchor)
                .unwrap_or_else(|| panic!("{anchor} must exist in the delegate handlers"));
            let end = src[start..]
                .find("\n}\n")
                .unwrap_or_else(|| panic!("{anchor} must terminate"));
            &src[start..start + end]
        };

        // The generic, indexed paths — the ones a `room:<vk>` blob is written
        // through. These MUST keep registering their keys, or every room stops
        // migrating, not just its identity key.
        // Both go through `write_value` (the crash-safe intent/value/index
        // sequence, #768 review), which is what indexes the key.
        assert!(
            body("fn write_value(").contains("set_key_index("),
            "write_value must add the key to the delegate's key_index (freenet/river#612)"
        );
        for anchor in ["fn handle_store_request(", "fn handle_cas_store_request("] {
            assert!(
                body(anchor).contains("write_value("),
                "{anchor} must add its key to the delegate's key_index — that \
                 index is what the migration probe's ListRequest enumerates, so \
                 a write that skips it is a write that never migrates \
                 (freenet/river#612)"
            );
        }

        // The bespoke path, which is invisible to migration BY DESIGN: the
        // `signing_key:` secret is regenerable, re-derived from `self_sk` after
        // every migration by `crate::signing::migrate_signing_key`.
        let signing = body("fn handle_store_signing_key(");
        assert!(
            !signing.contains("set_key_index(") && !signing.contains("get_key_index("),
            "handle_store_signing_key is expected to stay OUT of the key_index \
             (its secret is regenerable, so it is deliberately not migrated). \
             If it now indexes itself, the reasoning recorded on \
             `RoomData::self_sk` and `reconcile_room_present` is stale and must \
             be rewritten — do not just delete this assertion"
        );

        // The claim above is only meaningful if ListRequest really is fed by the
        // index rather than by enumerating the secret store directly.
        assert!(
            body("fn handle_list_request(").contains("open_kv_with(")
                && body("fn open_kv_with(").contains("get_key_index("),
            "ListRequest must answer from the key_index — if it ever enumerates \
             secrets directly, un-indexed secrets would become discoverable and \
             the entire migration hazard in freenet/river#612 changes shape"
        );
    }

    /// `reconcile_room_present` tests prove an explicit rejoin overwrites a
    /// tombstone. Neither exercises the seam BETWEEN them, and the seam is where
    /// the bug lived — the merge restored the room, nothing carried that across
    /// to the save path, and `reconcile_room_present` read the delegate's
    /// tombstone and wrote nothing. The room then survived exactly one session.
    ///
    /// So drive the whole path: merge an older generation's tombstone and a
    /// newer generation's `Present` through ONE shared `MergeRanks`, drain the
    /// resurrections the way `hydrate_loaded_rooms` does, and check that the
    /// delegate write actually happens against a stored `Tombstone`.
    #[test]
    fn a_ranked_resurrection_survives_into_the_delegate_write() {
        use crate::room_data::{MergeAuthority, Rooms};

        let vk = SigningKey::from_bytes(&[23u8; 32]).verifying_key();
        let local = crate::room_data::test_minimal_room_data(vk);
        // NB: do NOT "reset" with `clear_room_rejoined` here. It stamps
        // SOURCE_RANK_AUTHORITATIVE on the tombstone rank, which is exactly what
        // makes an in-session leave unresurrectable — it would defeat the
        // scenario under test. The key is unique to this test, so there is
        // nothing to reset.

        let mut live = Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: Default::default(),
            room_order: Vec::new(),
            migrated_rooms: Vec::new(),
        };

        // Merge through the SHARED registry, as `hydrate_loaded_rooms` does — the
        // resurrection has to survive in the same place the drain reads from, and
        // a locally-owned `MergeRanks` would prove nothing about that wiring.
        //
        // G3 (older) says the user left.
        let mut g3 = live.clone();
        g3.removed_rooms.insert(vk);
        with_identity_source_ranks(|r| {
            live.merge_from_source(g3, 3, MergeAuthority::OlderSnapshot, r)
        })
        .expect("merge must succeed");

        // G20 (newer) says the room is present — a ranked resurrection.
        let mut g20 = live.clone();
        g20.removed_rooms.clear();
        g20.map.insert(vk, local.clone());
        with_identity_source_ranks(|r| {
            live.merge_from_source(g20, 20, MergeAuthority::OlderSnapshot, r)
        })
        .expect("merge must succeed");
        assert!(live.map.contains_key(&vk), "restored in memory");

        // The drain, exactly as the production call site does it: COLLECT OUT of
        // the ranks closure first. `mark_room_rejoined` takes the same
        // non-reentrant mutex, so marking inside the closure deadlocks — on
        // single-threaded WASM that hangs the tab rather than failing here.
        //
        // The registry is a process-wide static, so assert about THIS room's key
        // rather than the set's total size; a concurrently-running test may hold
        // resurrections of its own.
        let resurrected: Vec<[u8; 32]> =
            with_identity_source_ranks(|r| r.resurrected.drain().collect());
        assert!(
            resurrected.contains(&vk.to_bytes()),
            "the resurrection must be recorded where the drain can find it"
        );
        for k in resurrected {
            mark_room_rejoined(VerifyingKey::from_bytes(&k).expect("valid key"));
        }
        // A second drain must not see it again: `drain()` EMPTIES the set, where a
        // plain iteration would re-mark every past resurrection on every later
        // response — the over-broad marking arriving by the back door.
        assert!(
            !with_identity_source_ranks(|r| r.resurrected.contains(&vk.to_bytes())),
            "the drain must REMOVE the key, not merely read it"
        );

        // The save path is rank-blind: all it has is this flag.
        let rejoined = REJOINED_THIS_SESSION.with(|s| s.borrow().contains(&vk));
        assert!(rejoined, "the drain must reach REJOINED_THIS_SESSION");

        let out = reconcile_room_present(Some(&tombstone_slot_bytes()), &vk, &local, rejoined)
            .expect("reconcile must succeed");
        let bytes = out.expect(
            "a ranked resurrection MUST overwrite the delegate's tombstone — \
             without it the room lives one session and is then gone for good",
        );
        match ciborium::de::from_reader::<RoomSlot, _>(&bytes[..]).expect("slot must decode") {
            RoomSlot::Present(r) => assert_eq!(r.owner_vk, vk),
            RoomSlot::Tombstone => panic!("wrote a tombstone over a resurrected room"),
        }
        clear_room_rejoined(&vk);
    }

    fn present_slot_bytes(room: &RoomData) -> Vec<u8> {
        let mut b = Vec::new();
        ciborium::ser::into_writer(&RoomSlot::Present(Box::new(room.clone())), &mut b).unwrap();
        b
    }

    fn tombstone_slot_bytes() -> Vec<u8> {
        let mut b = Vec::new();
        ciborium::ser::into_writer(&RoomSlot::Tombstone, &mut b).unwrap();
        b
    }

    /// `reconcile_room_present` against an ABSENT slot stores the local room
    /// fresh (round-9 `present_action(Absent, _) = StoreFresh`), exercised at the
    /// byte level (not just the pure `present_action`).
    #[test]
    fn reconcile_room_present_absent_stores_fresh() {
        let vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let local = crate::room_data::test_minimal_room_data(vk);
        let out = reconcile_room_present(None, &vk, &local, false)
            .unwrap()
            .expect("absent slot must store fresh");
        match ciborium::from_reader::<RoomSlot, _>(out.as_slice()).unwrap() {
            RoomSlot::Present(r) => assert_eq!(r.owner_vk, vk),
            RoomSlot::Tombstone => panic!("expected Present"),
        }
    }

    /// The round-9 crux at byte level: a BACKGROUND content update (not an
    /// explicit rejoin) against a remote `Tombstone` ABORTS (adopt the leave),
    /// returning `None` so the delegate's tombstone is never overwritten.
    #[test]
    fn reconcile_room_present_tombstone_background_adopts_leave() {
        let vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let local = crate::room_data::test_minimal_room_data(vk);
        let current = tombstone_slot_bytes();
        assert!(
            reconcile_room_present(Some(&current), &vk, &local, false)
                .unwrap()
                .is_none(),
            "background update to a remotely-left room must adopt the leave"
        );
    }

    /// An EXPLICIT rejoin against a remote `Tombstone` overwrites it with
    /// `Present` (round-9 `present_action(Tombstone, rejoined=true) = StoreFresh`).
    #[test]
    fn reconcile_room_present_tombstone_explicit_rejoin_overwrites() {
        let vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let local = crate::room_data::test_minimal_room_data(vk);
        let current = tombstone_slot_bytes();
        let out = reconcile_room_present(Some(&current), &vk, &local, true)
            .unwrap()
            .expect("explicit rejoin must overwrite the tombstone");
        assert!(matches!(
            ciborium::from_reader::<RoomSlot, _>(out.as_slice()).unwrap(),
            RoomSlot::Present(_)
        ));
    }

    /// M1: a remote `Present` slot with a DIFFERENT `self_sk` (diverged identity
    /// for the same room) keeps the local room — it does NOT merge the other
    /// identity's state and does NOT error (so it can't wedge the whole save).
    #[test]
    fn reconcile_room_present_diverged_identity_keeps_local() {
        let vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let local = crate::room_data::test_minimal_room_data(vk); // self_sk = [1u8;32]
        let mut remote = crate::room_data::test_minimal_room_data(vk);
        remote.self_sk = Some(SigningKey::from_bytes(&[2u8; 32])); // diverged identity
        let current = present_slot_bytes(&remote);
        let out = reconcile_room_present(Some(&current), &vk, &local, false)
            .unwrap()
            .expect("diverged identity keeps local, must still store");
        match ciborium::from_reader::<RoomSlot, _>(out.as_slice()).unwrap() {
            RoomSlot::Present(r) => assert_eq!(
                r.self_sk.as_ref().map(|k| k.to_bytes()),
                local.self_sk.as_ref().map(|k| k.to_bytes()),
                "must keep local's identity, not adopt the remote's"
            ),
            RoomSlot::Tombstone => panic!("expected Present"),
        }
    }

    /// freenet/river#801: the save path must keep the read marker furthest
    /// along in the merged buffer, whichever side holds it. A tab that loaded
    /// a stale legacy marker must not write it over the delegate's later one,
    /// and the delegate's stale one must not survive a later local one.
    #[test]
    fn reconcile_room_present_keeps_the_furthest_read_marker() {
        let owner = SigningKey::from_bytes(&[3u8; 32]);
        let me = SigningKey::from_bytes(&[1u8; 32]);
        let vk = owner.verifying_key();
        let (mut early, ids) = crate::room_data::test_room_with_messages(&owner, &me, 2, 4);
        early.last_read_message_id = Some(ids[0].clone());
        let (mut late, _) = crate::room_data::test_room_with_messages(&owner, &me, 4, 4);
        late.last_read_message_id = Some(ids[2].clone());

        let stored_marker = |local: &RoomData, remote: &RoomData| {
            let out = reconcile_room_present(Some(&present_slot_bytes(remote)), &vk, local, false)
                .unwrap()
                .expect("a present slot merges and stores");
            match ciborium::from_reader::<RoomSlot, _>(out.as_slice()).unwrap() {
                RoomSlot::Present(r) => r.last_read_message_id,
                RoomSlot::Tombstone => panic!("expected Present"),
            }
        };
        assert_eq!(
            stored_marker(&early, &late),
            Some(ids[2].clone()),
            "a local stale marker must not overwrite the delegate's later one"
        );
        assert_eq!(
            stored_marker(&late, &early),
            Some(ids[2].clone()),
            "the local later marker must replace the delegate's stale one"
        );
        // A side with no marker at all (a slot written before markers existed,
        // or a fresh local copy) never erases the other side's.
        let mut unmarked = late.clone();
        unmarked.last_read_message_id = None;
        assert_eq!(stored_marker(&unmarked, &late), Some(ids[2].clone()));
        assert_eq!(stored_marker(&late, &unmarked), Some(ids[2].clone()));
    }

    /// A save whose stored copy of the room is on an older configuration (ban
    /// cap 300, 150 bans, a message the local copy lacks) while the local
    /// copy is on the owner's newer one (cap 10): the room's merge refuses
    /// the stored copy once, and the save converges and stores rather than
    /// failing (which would leave the local edits unsaved).
    #[test]
    fn reconcile_room_present_converges_past_a_lower_ranked_refusal() {
        let owner = SigningKey::from_bytes(&[94u8; 32]);
        let vk = owner.verifying_key();
        let params = river_core::room_state::ChatRoomParametersV1 { owner: vk };
        let mut local = crate::room_data::test_minimal_room_data(vk);
        local.room_state = crate::room_data::test_generation_copy(&owner, 2, 10, &["m1"], 0);
        let mut stored = local.clone();
        stored.room_state =
            crate::room_data::test_generation_copy(&owner, 1, 300, &["m1", "m2"], 150);
        let refused = local
            .room_state
            .clone()
            .merge_from(&params, &stored.room_state)
            .unwrap_err();
        assert!(
            refused.contains(crate::room_data::LOWER_RANKED_REFUSAL),
            "premise: {refused}"
        );
        let out = reconcile_room_present(Some(&present_slot_bytes(&stored)), &vk, &local, false)
            .expect("the save converges")
            .expect("a present slot merges and stores");
        match ciborium::from_reader::<RoomSlot, _>(out.as_slice()).unwrap() {
            RoomSlot::Present(r) => {
                assert_eq!(r.room_state.recent_messages.messages.len(), 2);
                assert_eq!(r.room_state.bans.0.len(), 10);
            }
            RoomSlot::Tombstone => panic!("expected Present"),
        }
    }

    /// An unparseable current slot is a hard error (surfaced, not silently
    /// treated as absent — which could clobber a slot the delegate holds).
    #[test]
    fn reconcile_room_present_unparseable_slot_errs() {
        let vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let local = crate::room_data::test_minimal_room_data(vk);
        assert!(reconcile_room_present(Some(b"garbage"), &vk, &local, false).is_err());
    }

    /// Matching-identity merge (the `MergeState` branch) UNIONS `invitation_secrets`:
    /// a version only the remote (delegate-stored) copy carries is preserved, and
    /// local wins on a version collision — so a concurrent tab's private-room
    /// Every per-room save funnels through `reconcile_room_present`, so that is
    /// where `self_vk` has to be stamped onto the blob — otherwise the field
    /// depends on which of the many `RoomData` construction sites happened to
    /// build the in-memory copy, and blobs written before the field existed
    /// would never gain it.
    ///
    /// This matters for the eventual relocation of the private key: `self_vk`
    /// is how a future River will know who the local user is once `self_sk` is
    /// no longer in the blob, and it can only rely on that if today's build has
    /// been writing it all along.
    ///
    /// Writing it here does NOT make it durable — an older tab or build saving
    /// the same room strips it again, and the backfill never runs on decode.
    /// See the `RoomData::self_vk` field docs: the relocation writer must check
    /// per-room that the STORED blob already carries it, not assume it.
    #[test]
    fn a_saved_slot_always_carries_self_vk() {
        let vk = SigningKey::from_bytes(&[31u8; 32]).verifying_key();
        let mut local = crate::room_data::test_minimal_room_data(vk);
        let expected = local
            .self_sk
            .as_ref()
            .expect("fixture carries a key")
            .verifying_key();
        // Simulate a blob loaded from an older writer: key present, self_vk not.
        local.self_vk = None;

        let out = reconcile_room_present(None, &vk, &local, false)
            .unwrap()
            .expect("an absent slot stores fresh");
        let stored = match ciborium::from_reader::<RoomSlot, _>(out.as_slice()).unwrap() {
            RoomSlot::Present(r) => r,
            RoomSlot::Tombstone => panic!("expected Present"),
        };
        assert_eq!(
            stored.self_vk,
            Some(expected),
            "the save path must backfill self_vk from the private key"
        );
        assert_eq!(
            stored.self_sk.as_ref().map(|k| k.to_bytes()),
            local.self_sk.as_ref().map(|k| k.to_bytes()),
            "and must not disturb the private key while doing it"
        );
    }

    /// LATENT, and it goes live exactly when the relocation lands.
    ///
    /// `reconcile_room_present` builds `merged` from `local.clone()` on every
    /// branch, and `backfill_self_vk` can only derive `self_vk` from a held
    /// `self_sk`. So a local copy carrying NEITHER half would serialize
    /// `self_vk: None` over a stored `Some` and erase the only record of who
    /// the user is in that room — orphaning it with no way to recover the
    /// identity.
    ///
    /// Unreachable today: every production construction site writes
    /// `self_sk: Some(..)`, which the paired-field pin in `room_data.rs`
    /// enforces. The test exists because "unreachable" is a property of the
    /// current writers, and the relocation changes exactly those writers —
    /// at which point this becomes a live data-loss path. Cheap to pin now,
    /// while someone still remembers why it matters.
    #[test]
    fn a_save_never_erases_a_stored_self_vk() {
        let vk = SigningKey::from_bytes(&[41u8; 32]).verifying_key();

        // What the delegate already holds: a full identity record.
        let mut stored = crate::room_data::test_minimal_room_data(vk);
        stored.backfill_self_vk();
        let stored_identity = stored.self_vk.expect("fixture has an identity");

        // A local copy that has lost BOTH halves — the shape the relocation
        // makes reachable.
        let mut local = stored.clone();
        local.self_sk = None;
        local.self_vk = None;

        let out =
            reconcile_room_present(Some(&present_slot_bytes(&stored)), &vk, &local, false).unwrap();

        if let Some(bytes) = out {
            let written = match ciborium::from_reader::<RoomSlot, _>(bytes.as_slice()).unwrap() {
                RoomSlot::Present(r) => r,
                RoomSlot::Tombstone => panic!("expected Present"),
            };
            assert_eq!(
                written.self_vk,
                Some(stored_identity),
                "a save must never write self_vk: None over a stored identity — \
                 once self_sk is no longer in the blob that erases the only \
                 record of who the user is and orphans the room"
            );
        }
    }

    /// A copy that merely LACKS the private key is not a different identity.
    /// Treating it as one would send every save down the diverged-identity
    /// branch, which discards the remote's state — so this is a data-loss
    /// guard, not a tidiness one.
    #[test]
    fn a_missing_private_key_is_not_a_diverged_identity() {
        let vk = SigningKey::from_bytes(&[32u8; 32]).verifying_key();
        let a = crate::room_data::test_minimal_room_data(vk);

        let mut no_key = a.clone();
        no_key.backfill_self_vk();
        no_key.self_sk = None;
        assert!(
            !identities_diverged(&a, &no_key),
            "same identity, one copy just does not hold the private half"
        );

        let mut nothing = a.clone();
        nothing.self_sk = None;
        nothing.self_vk = None;
        assert!(
            !identities_diverged(&a, &nothing),
            "a copy that names no identity says nothing, so it cannot disagree"
        );

        let mut other = a.clone();
        other.self_sk = Some(SigningKey::from_bytes(&[33u8; 32]));
        other.self_vk = None;
        assert!(
            identities_diverged(&a, &other),
            "two NAMED and different identities really do diverge"
        );
    }

    /// secret isn't dropped (skeptical review; this path was previously untested).
    #[test]
    fn reconcile_room_present_unions_invitation_secrets() {
        let vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let mut local = crate::room_data::test_minimal_room_data(vk); // self_sk = [1;32]
        local.invitation_secrets.insert(0, [10u8; 32]); // local-only v0
        local.invitation_secrets.insert(1, [11u8; 32]); // collides with remote v1

        let mut remote = crate::room_data::test_minimal_room_data(vk); // same self_sk
        remote.invitation_secrets.insert(1, [99u8; 32]); // remote v1 (local must win)
        remote.invitation_secrets.insert(2, [22u8; 32]); // remote-only v2 (must be kept)

        let out = reconcile_room_present(Some(&present_slot_bytes(&remote)), &vk, &local, false)
            .unwrap()
            .expect("matching-identity merge stores");
        let merged = match ciborium::from_reader::<RoomSlot, _>(out.as_slice()).unwrap() {
            RoomSlot::Present(r) => r,
            RoomSlot::Tombstone => panic!("expected Present"),
        };
        assert_eq!(
            merged.invitation_secrets.get(&0),
            Some(&[10u8; 32]),
            "local-only kept"
        );
        assert_eq!(
            merged.invitation_secrets.get(&1),
            Some(&[11u8; 32]),
            "local wins on version collision"
        );
        assert_eq!(
            merged.invitation_secrets.get(&2),
            Some(&[22u8; 32]),
            "remote-only version must be absorbed, not dropped"
        );
    }

    /// The DM purges each tab recorded as its own are unioned by the save-side
    /// merge, so one tab's save never drops a purge another tab recorded.
    #[test]
    fn reconcile_room_present_unions_own_purges() {
        use river_core::room_state::direct_messages::PurgeToken;
        let vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let me = river_core::room_state::member::MemberId::from(
            SigningKey::from_bytes(&[1u8; 32]).verifying_key(),
        );
        let mut local = crate::room_data::test_minimal_room_data(vk);
        local.own_purges.record(me, [PurgeToken([1; 16])]);
        let mut remote = crate::room_data::test_minimal_room_data(vk);
        remote.own_purges.record(me, [PurgeToken([2; 16])]);
        let out = reconcile_room_present(Some(&present_slot_bytes(&remote)), &vk, &local, false)
            .unwrap()
            .expect("matching-identity merge stores");
        let merged = match ciborium::from_reader::<RoomSlot, _>(out.as_slice()).unwrap() {
            RoomSlot::Present(r) => r,
            RoomSlot::Tombstone => panic!("expected Present"),
        };
        assert_eq!(
            merged.own_purges.purged,
            vec![(me, PurgeToken([1; 16])), (me, PurgeToken([2; 16]))]
        );
    }

    /// `legacy_scoped_correlation` namespaces a read by the target delegate, so a
    /// legacy read of `room:A` can't collide with a current/other-legacy read of
    /// `room:A` on the single-waiter PENDING_REQUESTS slot (codex/skeptical
    /// re-review). Distinct delegates → distinct keys; bare base stays distinct.
    #[test]
    fn legacy_scoped_correlation_is_per_delegate() {
        use freenet_stdlib::prelude::CodeHash;
        let base = room_storage_key(&SigningKey::from_bytes(&[7u8; 32]).verifying_key());
        let d1 = DelegateKey::new([1u8; 32], CodeHash::new([1u8; 32]));
        let d2 = DelegateKey::new([2u8; 32], CodeHash::new([2u8; 32]));
        let s1 = legacy_scoped_correlation(&d1, &base);
        let s2 = legacy_scoped_correlation(&d2, &base);
        assert_ne!(s1, s2, "different delegates must scope to different keys");
        assert_ne!(s1, base, "scoped key must differ from the bare storage key");
        // stable: same inputs → same key (request and response sides must agree)
        assert_eq!(s1, legacy_scoped_correlation(&d1, &base));
    }

    /// **Both sides of the correlation seam, for every variant that uses it.**
    ///
    /// The request side (`get_request_key`) and the response side
    /// (`response_correlation_base`) are two independent derivations that MUST
    /// agree, or the waiter registered by the request can never be completed by
    /// the response. They disagreed for `ListResponse`, and no pre-existing pin
    /// could see it. `legacy_scoped_correlation_is_per_delegate` checks only
    /// that the REQUEST side produces distinct keys per delegate;
    /// `walk_is_sequential_and_prewarm_keys_are_distinct` (a different test, in
    /// `delegate_migration.rs`) did the same against a stand-in base literal.
    /// Neither asserted anything about the RESPONSE side, so a mismatch across
    /// the seam was the only interesting failure and the only one neither
    /// could detect.
    ///
    /// This drives the REAL functions on both sides, over matched
    /// request/response pairs, so the seam is checked as a round trip.
    #[test]
    fn request_and_response_correlation_keys_round_trip() {
        use river_core::chat_delegate::CasStoreResult;

        let skey = ChatDelegateKey::new(b"room:some-owner-vk".to_vec());
        let pairs: Vec<(&str, ChatDelegateRequestMsg, ChatDelegateResponseMsg)> = vec![
            (
                "Get",
                ChatDelegateRequestMsg::GetRequest { key: skey.clone() },
                ChatDelegateResponseMsg::GetResponse {
                    key: skey.clone(),
                    value: None,
                },
            ),
            (
                "Store",
                ChatDelegateRequestMsg::StoreRequest {
                    key: skey.clone(),
                    value: vec![1, 2, 3],
                },
                ChatDelegateResponseMsg::StoreResponse {
                    key: skey.clone(),
                    value_size: 3,
                    result: Ok(()),
                },
            ),
            (
                "Delete",
                ChatDelegateRequestMsg::DeleteRequest { key: skey.clone() },
                ChatDelegateResponseMsg::DeleteResponse {
                    key: skey.clone(),
                    result: Ok(()),
                },
            ),
            (
                "GetVersioned",
                ChatDelegateRequestMsg::GetVersionedRequest { key: skey.clone() },
                ChatDelegateResponseMsg::GetVersionedResponse {
                    key: skey.clone(),
                    value: None,
                    generation: 0,
                },
            ),
            (
                "CasStore",
                ChatDelegateRequestMsg::CasStoreRequest {
                    key: skey.clone(),
                    value: vec![4, 5],
                    expected_generation: 0,
                },
                ChatDelegateResponseMsg::CasStoreResponse {
                    key: skey.clone(),
                    result: CasStoreResult::Stored { generation: 1 },
                },
            ),
            (
                // The variant that was broken. `ListRequest` carries no key, so
                // there is nothing in the response to rebuild the base FROM —
                // which is exactly why it is the one that drifted.
                "List",
                ChatDelegateRequestMsg::ListRequest,
                ChatDelegateResponseMsg::ListResponse { keys: vec![] },
            ),
        ];

        let legacy = DelegateKey::new([9u8; 32], freenet_stdlib::prelude::CodeHash::new([9u8; 32]));

        for (name, request, response) in pairs {
            let request_side = get_request_key(&request);
            let response_side = response_correlation_base(&response).unwrap_or_else(|| {
                panic!("{name}: response must correlate through PENDING_REQUESTS")
            });
            assert_eq!(
                request_side, response_side,
                "{name}: the request registers its waiter under one key and the \
                 response completes under another — the waiter can never fire"
            );

            // Round-trip through the REGISTRY, not just the two derivations:
            // register a waiter exactly as `enqueue_delegate_request_to` does
            // for a legacy target, then complete it exactly as the response
            // handler does. This is the half B1 actually broke — the bases
            // matched, the SCOPING did not — and comparing the two pure
            // functions cannot observe it, because the scoping DECISION lives
            // in `response_handler.rs` rather than in either function.
            //
            // A bare-key completion must NOT satisfy a scoped waiter, and the
            // scoped one must.
            let scoped_key = legacy_scoped_correlation(&legacy, &request_side);
            let reply = response.clone();

            let (tx, _rx) = futures::channel::oneshot::channel();
            PENDING_REQUESTS
                .lock()
                .expect("pending requests lock")
                .insert(scoped_key.clone(), tx);

            assert!(
                !complete_pending_request(
                    &ChatDelegateKey::new(response_side.clone()),
                    reply.clone()
                ),
                "{name}: completing under the BARE base must not satisfy a \
                 legacy waiter — that is exactly B1"
            );
            assert!(
                complete_pending_request(&ChatDelegateKey::new(scoped_key), reply),
                "{name}: completing under the scoped base must satisfy the \
                 waiter the request registered"
            );
        }
    }

    /// The response side must apply the legacy scoping in ONE place, over a
    /// base it gets from the shared `response_correlation_base`.
    ///
    /// B1 existed because the scoping was applied per-variant, by hand, six
    /// times — and one of the six forgot. The round-trip test above proves the
    /// two derivations agree; this proves `response_handler.rs` actually routes
    /// through them rather than reconstructing a key inline, which is the shape
    /// that let a variant skip `scoped()` in the first place.
    #[test]
    fn response_handler_derives_correlation_keys_from_one_place() {
        let rh_src = include_str!("freenet_api/response_handler.rs");
        let production = rh_src
            .split("mod tests {")
            .next()
            .expect("production code before `mod tests`");

        assert!(
            production.contains("response_correlation_base(&response)"),
            "response_handler.rs must derive storage-response correlation keys \
             from the shared response_correlation_base()"
        );
        // No variant may rebuild the list base inline again — that literal
        // living at the response side is precisely what drifted.
        assert!(
            !production.contains("b\"__list_request__\""),
            "response_handler.rs must not hand-build the list correlation base; \
             use list_request_correlation_key() via response_correlation_base()"
        );
        // The single site must actually APPLY the legacy scoping. Without this
        // assertion the "one place" is only a tidier way to be wrong
        // everywhere at once: dropping `scoped` here reproduces B1 for every
        // storage variant, and now also kills the hand-rolled sweep's own
        // per-room recovery (`migrate_legacy_per_room` reads through
        // `send_delegate_request_to`, which is legacy-scoped) — a strictly
        // wider blast radius than the bug this consolidation fixed.
        assert!(
            production.contains("&scoped(base)"),
            "the single correlation site must scope the base by the responding \
             delegate (scoped(base)); completing under the bare base is B1"
        );
        assert!(
            production.contains("legacy_scoped_correlation("),
            "the scoping helper must still be applied in production"
        );
        // Exactly one scoping site for the whole storage-response family.
        assert_eq!(
            production.matches("complete_pending_request(").count(),
            1,
            "there must be exactly ONE complete_pending_request call for storage \
             responses, so no variant can be left unscoped (B1). Adding a second \
             re-opens the per-variant shape that broke ListResponse."
        );
    }

    /// A legacy `ListResponse` that a waiter already consumed must NOT also
    /// spawn `migrate_legacy_per_room`.
    ///
    /// The sweep fires its ListRequest fire-and-forget (no waiter), so it still
    /// drives the migration. The crate walk AWAITS its probes, so once B1's
    /// routing fix lands its response is consumed — and spawning here as well
    /// would run a second concurrent migration against the same legacy
    /// delegate, whose per-key reads share the walk's scoped correlation keys.
    /// Single-waiter displacement, `Cancelled` reads, and a possible false
    /// `LoadFailed` for a user whose migration actually SUCCEEDED.
    #[test]
    fn consumed_legacy_list_response_does_not_double_spawn_migration() {
        let rh_src = include_str!("freenet_api/response_handler.rs");
        let production = rh_src
            .split("mod tests {")
            .next()
            .expect("production code before `mod tests`");

        // Find the legacy branch of the ListResponse processing arm.
        let arm = production
            .split("ChatDelegateResponseMsg::ListResponse { keys }")
            .nth(1)
            .expect("the ListResponse processing arm must exist");
        let spawn_at = arm
            .find("migrate_legacy_per_room(")
            .expect("the legacy branch must still spawn the sweep's migration");
        let guard_at = arm.find("if !completed {").expect(
            "the migrate_legacy_per_room spawn must be gated on !completed, \
                 or a walk-consumed ListResponse spawns a duplicate concurrent \
                 migration (B1)",
        );
        assert!(
            guard_at < spawn_at,
            "the !completed guard must precede the migrate_legacy_per_room spawn"
        );
        // Ordering alone would also pass for `if !completed { debug!(..); }`
        // followed by an UNGATED spawn, so require the spawn to be the guarded
        // block's own first statement.
        let guarded = &arm[guard_at + "if !completed {".len()..];
        assert!(
            guarded.trim_start().starts_with("let legacy_key"),
            "the migrate_legacy_per_room spawn must be INSIDE the !completed \
             block, not merely after it"
        );
    }

    /// `mark_room_rejoined` (set) / `clear_room_rejoined` (consume on leave) are
    /// the inputs to `present_action`'s rejoin override. A rejoin then a leave
    /// must NOT leave the flag set, or a later background update would resurrect
    /// a room left elsewhere (skeptical/big-picture review).
    #[test]
    fn rejoin_flag_set_and_cleared() {
        let vk = SigningKey::from_bytes(&[42u8; 32]).verifying_key();
        clear_room_rejoined(&vk); // ensure clean (thread-local may persist across tests)
        assert!(!REJOINED_THIS_SESSION.with(|s| s.borrow().contains(&vk)));
        mark_room_rejoined(vk);
        assert!(REJOINED_THIS_SESSION.with(|s| s.borrow().contains(&vk)));
        clear_room_rejoined(&vk);
        assert!(
            !REJOINED_THIS_SESSION.with(|s| s.borrow().contains(&vk)),
            "leaving a room must consume any earlier same-session rejoin intent"
        );
    }

    /// Pin the round-9 rejoin wiring (testing review): the two explicit-rejoin
    /// sites must call `mark_room_rejoined`, and the leave site must call
    /// `clear_room_rejoined`. If a future refactor drops any of these, an
    /// explicit rejoin would silently adopt a remote tombstone (rejoin lost) or
    /// a stale flag would resurrect a room left elsewhere — re-introducing the
    /// #345 symptom with no other failing test.
    #[test]
    fn rejoin_flag_wiring_pinned() {
        let members = include_str!("../members.rs");
        assert!(
            members.contains("mark_room_rejoined("),
            "members.rs import-identity rejoin must call mark_room_rejoined"
        );
        let get_response = include_str!("freenet_api/response_handler/get_response.rs");
        assert!(
            get_response.contains("mark_room_rejoined("),
            "get_response.rs invitation-accept rejoin must call mark_room_rejoined"
        );
        let edit_modal = include_str!("../room_list/edit_room_modal.rs");
        assert!(
            edit_modal.contains("clear_room_rejoined("),
            "edit_room_modal.rs leave must call clear_room_rejoined"
        );
    }

    /// `room_storage_key` round-trips through `parse_room_storage_key`, and the
    /// parser rejects malformed keys (so a corrupt key is ignored, never
    /// mis-classified as a room).
    #[test]
    fn room_storage_key_round_trips_and_rejects_malformed() {
        let vk = SigningKey::from_bytes(&[5u8; 32]).verifying_key();
        assert_eq!(parse_room_storage_key(&room_storage_key(&vk)), Some(vk));
        assert_eq!(parse_room_storage_key(ROOMS_META_KEY), None);
        assert_eq!(parse_room_storage_key(ROOMS_STORAGE_KEY), None);
        assert_eq!(parse_room_storage_key(b"room:not-base58!!!"), None);
        assert_eq!(parse_room_storage_key(b"room:"), None);
        assert_eq!(parse_room_storage_key(b"nope:abc"), None);
        // valid base58 but wrong length (not 32 bytes)
        assert_eq!(
            parse_room_storage_key(
                format!("room:{}", bs58::encode([1u8; 16]).into_string()).as_bytes()
            ),
            None
        );
    }

    /// #768 round 2 item 3: a concurrent tab's identity provenance for a room
    /// THIS tab does not represent survives this tab's `rooms_meta` save; for a
    /// room this tab does represent, its own view wins (including "no entry").
    #[test]
    fn reconcile_meta_keeps_another_tabs_identity_sources() {
        let mine = SigningKey::from_bytes(&[1u8; 32]).verifying_key();
        let theirs = SigningKey::from_bytes(&[2u8; 32]).verifying_key();
        let stale = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let remote = RoomsMeta {
            identity_sources: vec![(theirs, [9u8; 32]), (stale, [8u8; 32])],
            ..Default::default()
        };
        let mut rb = Vec::new();
        ciborium::ser::into_writer(&remote, &mut rb).unwrap();
        let local = RoomsMeta {
            identity_sources: vec![(mine, [7u8; 32])],
            ..Default::default()
        };
        // This tab holds `mine` and `stale` (the latter at a current or chosen
        // rank, so no entry), not `theirs`.
        let represents = std::collections::HashSet::from([mine, stale]);
        let out = reconcile_meta(Some(&rb), &local, &represents, &Default::default())
            .unwrap()
            .unwrap();
        let merged: RoomsMeta = ciborium::from_reader(out.as_slice()).unwrap();
        assert!(merged.identity_sources.contains(&(mine, [7u8; 32])));
        assert!(
            merged.identity_sources.contains(&(theirs, [9u8; 32])),
            "another tab's provenance for a room this tab does not hold is kept"
        );
        assert!(
            !merged.identity_sources.iter().any(|(v, _)| *v == stale),
            "for a room this tab holds, its own view wins"
        );
    }

    fn meta_bytes(meta: &RoomsMeta) -> Vec<u8> {
        let mut out = Vec::new();
        ciborium::ser::into_writer(meta, &mut out).unwrap();
        out
    }

    fn reconciled_order(
        stored: Option<&RoomsMeta>,
        local_order: Vec<VerifyingKey>,
        left: &[VerifyingKey],
    ) -> Vec<VerifyingKey> {
        let stored = stored.map(meta_bytes);
        let local = RoomsMeta {
            room_order: local_order,
            ..Default::default()
        };
        let left: std::collections::HashSet<VerifyingKey> = left.iter().copied().collect();
        // The tab holds the rooms it places, plus the ones it left.
        let represents: std::collections::HashSet<VerifyingKey> = local
            .room_order
            .iter()
            .chain(left.iter())
            .copied()
            .collect();
        let out = reconcile_meta(stored.as_deref(), &local, &represents, &left)
            .unwrap()
            .expect("stores merged meta");
        ciborium::from_reader::<RoomsMeta, _>(out.as_slice())
            .unwrap()
            .room_order
    }

    /// freenet/river#802 cause 3: a tab whose order is empty (it has not
    /// loaded or placed any rooms yet) must not wipe the stored order.
    #[test]
    fn reconcile_meta_does_not_let_an_empty_order_wipe_the_stored_one() {
        let k: Vec<VerifyingKey> = (1..=3u8)
            .map(|i| SigningKey::from_bytes(&[i; 32]).verifying_key())
            .collect();
        let stored = RoomsMeta {
            room_order: vec![k[2], k[0], k[1]],
            ..Default::default()
        };
        assert_eq!(
            reconciled_order(Some(&stored), Vec::new(), &[]),
            vec![k[2], k[0], k[1]]
        );
    }

    /// freenet/river#802 cause 3: a tab holding only some of the rooms keeps
    /// its own order for those, and the stored positions of the others.
    #[test]
    fn reconcile_meta_keeps_stored_positions_of_rooms_the_tab_lacks() {
        let k: Vec<VerifyingKey> = (1..=4u8)
            .map(|i| SigningKey::from_bytes(&[i; 32]).verifying_key())
            .collect();
        let stored = RoomsMeta {
            room_order: vec![k[0], k[1], k[2], k[3]],
            ..Default::default()
        };
        // The tab has k[1] and k[3] and placed k[3] first.
        assert_eq!(
            reconciled_order(Some(&stored), vec![k[3], k[1]], &[]),
            vec![k[3], k[0], k[1], k[2]],
            "the tab's own order wins for its rooms; the others keep their \
             stored neighbours"
        );
    }

    /// An entry this tab only carries for a room it never loaded (a ghost)
    /// does not undo another tab's placement of that room; it is kept only
    /// where the store lacks it.
    #[test]
    fn reconcile_meta_does_not_let_a_ghost_entry_undo_another_tabs_move() {
        let k: Vec<VerifyingKey> = (1..=3u8)
            .map(|i| SigningKey::from_bytes(&[i; 32]).verifying_key())
            .collect();
        // Another tab moved k[2] to the front.
        let stored = meta_bytes(&RoomsMeta {
            room_order: vec![k[2], k[0], k[1]],
            ..Default::default()
        });
        // This tab holds k[0] and k[1]; k[2] is a ghost at its old position.
        let local = RoomsMeta {
            room_order: vec![k[0], k[1], k[2]],
            ..Default::default()
        };
        let represents = std::collections::HashSet::from([k[0], k[1]]);
        let out = reconcile_meta(Some(&stored), &local, &represents, &Default::default())
            .unwrap()
            .unwrap();
        let merged: RoomsMeta = ciborium::from_reader(out.as_slice()).unwrap();
        assert_eq!(merged.room_order, vec![k[2], k[0], k[1]]);
        // With nothing stored, the ghost entry is kept where the tab had it.
        let out = reconcile_meta(None, &local, &represents, &Default::default())
            .unwrap()
            .unwrap();
        let merged: RoomsMeta = ciborium::from_reader(out.as_slice()).unwrap();
        assert_eq!(merged.room_order, vec![k[0], k[1], k[2]]);
    }

    /// A room this tab left is dropped from the stored order, and a tab's own
    /// complete order still replaces a stale stored one.
    #[test]
    fn reconcile_meta_drops_left_rooms_and_keeps_a_full_local_order() {
        let k: Vec<VerifyingKey> = (1..=3u8)
            .map(|i| SigningKey::from_bytes(&[i; 32]).verifying_key())
            .collect();
        let stored = RoomsMeta {
            room_order: vec![k[0], k[1], k[2]],
            ..Default::default()
        };
        assert_eq!(
            reconciled_order(Some(&stored), vec![k[2], k[0]], &[k[1]]),
            vec![k[2], k[0]]
        );
        assert_eq!(
            reconciled_order(Some(&stored), vec![k[2], k[1], k[0]], &[]),
            vec![k[2], k[1], k[0]]
        );
        // Nothing stored yet: the local order as is.
        assert_eq!(reconciled_order(None, vec![k[1]], &[]), vec![k[1]]);
    }

    /// `reconcile_meta`: this tab's prefs win, but a remote notification-mode
    /// for a room we don't track is absorbed (not lost on a concurrent write).
    #[test]
    fn reconcile_meta_absorbs_remote_notification_modes() {
        use crate::room_data::NotificationMode;

        let vk_local = SigningKey::from_bytes(&[1u8; 32]).verifying_key();
        let vk_remote = SigningKey::from_bytes(&[2u8; 32]).verifying_key();

        let mut local = RoomsMeta::default();
        local
            .notification_modes
            .insert(vk_local, NotificationMode::default());
        let mut remote = RoomsMeta::default();
        remote
            .notification_modes
            .insert(vk_remote, NotificationMode::default());
        let mut rb = Vec::new();
        ciborium::ser::into_writer(&remote, &mut rb).unwrap();

        let out = reconcile_meta(Some(&rb), &local, &Default::default(), &Default::default())
            .unwrap()
            .expect("stores merged meta");
        let merged: RoomsMeta = ciborium::from_reader(out.as_slice()).unwrap();
        assert!(merged.notification_modes.contains_key(&vk_local));
        assert!(
            merged.notification_modes.contains_key(&vk_remote),
            "a concurrent tab's notification pref must not be lost"
        );
    }

    /// freenet/river#345 (M1): CAS/GetVersioned ops MUST register under a
    /// different pending-request key than a plain Get/Store for the same
    /// storage key, or a concurrent plain `GetResponse` (the cold-start load)
    /// could steal an in-flight CAS save's response slot. A regression that
    /// reverted to the bare key bytes would silently reintroduce slot-stealing
    /// and no other test would fail.
    #[test]
    fn cas_correlation_keys_diverge_from_plain_storage_keys() {
        let key = ChatDelegateKey::new(ROOMS_STORAGE_KEY.to_vec());
        let plain_get = get_request_key(&ChatDelegateRequestMsg::GetRequest { key: key.clone() });
        let cas = get_request_key(&ChatDelegateRequestMsg::CasStoreRequest {
            key: key.clone(),
            value: vec![],
            expected_generation: 0,
        });
        let getver =
            get_request_key(&ChatDelegateRequestMsg::GetVersionedRequest { key: key.clone() });
        assert_ne!(
            cas, plain_get,
            "CAS store must not share the plain Get slot"
        );
        assert_ne!(
            getver, plain_get,
            "GetVersioned must not share the plain Get slot"
        );
        assert_ne!(cas, getver, "CAS and GetVersioned must use distinct slots");
    }

    /// The request side (`get_request_key`) must produce the EXACT bytes the
    /// response side rebuilds from the echoed key, or responses can't correlate
    /// and the awaiting save hangs. Pins both sides to the shared helpers.
    #[test]
    fn cas_correlation_keys_round_trip_request_to_response() {
        let key = ChatDelegateKey::new(ROOMS_STORAGE_KEY.to_vec());
        assert_eq!(
            get_request_key(&ChatDelegateRequestMsg::CasStoreRequest {
                key: key.clone(),
                value: vec![1, 2, 3],
                expected_generation: 9,
            }),
            cas_store_correlation_key(&key),
        );
        assert_eq!(
            get_request_key(&ChatDelegateRequestMsg::GetVersionedRequest { key: key.clone() }),
            get_versioned_correlation_key(&key),
        );
    }

    /// Pins the delegate's envelope-tag invariant from the client side: a real
    /// CBOR `Rooms` blob is a map (major type 5, first byte `0xA0..=0xBF`) and
    /// never starts with the delegate's `ENVELOPE_TAG` (`0x01`), so the
    /// defensive raw-vs-enveloped decode can never misread stored rooms.
    #[test]
    fn rooms_cbor_never_collides_with_envelope_tag() {
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&empty_rooms(), &mut bytes).unwrap();
        assert!(!bytes.is_empty());
        assert_ne!(
            bytes[0], 0x01,
            "Rooms CBOR must not start with ENVELOPE_TAG"
        );
        assert!(
            (0xA0..=0xBF).contains(&bytes[0]),
            "Rooms serializes as a CBOR map (got first byte {:#x})",
            bytes[0]
        );
    }

    /// Current delegate returned no `rooms_data` value at all — fire migration.
    #[test]
    fn decide_value_absent_fires_migration() {
        assert_eq!(
            decide_legacy_migration_action(false, false, false),
            LegacyMigrationAction::FireMigration,
        );
    }

    /// Current delegate returned `Some(serialized empty Rooms)` (placeholder
    /// written by save_rooms_to_delegate before any room existed). This is
    /// indistinguishable from "user has no data yet" — fire migration so users
    /// with rooms only under a legacy delegate aren't stranded.
    #[test]
    fn decide_value_present_but_empty_fires_migration() {
        assert_eq!(
            decide_legacy_migration_action(true, false, false),
            LegacyMigrationAction::FireMigration,
        );
    }

    /// Current delegate has actual rooms — it is the source of truth.
    /// Block legacy migration permanently to prevent the freenet/river#253
    /// race where stale legacy data overwrites it.
    #[test]
    fn decide_has_rooms_marks_done() {
        assert_eq!(
            decide_legacy_migration_action(true, true, false),
            LegacyMigrationAction::MarkDone,
        );
    }

    /// Current delegate has only tombstones (user left all rooms). Still
    /// authoritative state — the tombstones must be preserved, and a legacy
    /// migration that re-introduces the abandoned rooms would defeat the
    /// freenet/river#247 tombstone fix.
    #[test]
    fn decide_has_tombstones_only_marks_done() {
        assert_eq!(
            decide_legacy_migration_action(true, false, true),
            LegacyMigrationAction::MarkDone,
        );
    }

    /// Both rooms and tombstones present — definitely authoritative.
    #[test]
    fn decide_has_rooms_and_tombstones_marks_done() {
        assert_eq!(
            decide_legacy_migration_action(true, true, true),
            LegacyMigrationAction::MarkDone,
        );
    }

    /// Per-room load gating (freenet/river#345 follow-up, #760, #763). A
    /// per-room set with no interrupted import is the user's data: no sweep
    /// re-run. An interrupted import (the journal's `interrupted_import()`)
    /// must re-run the sweep to recover rooms a partial migration failed to
    /// write.
    #[test]
    fn per_room_load_action_gates_on_interrupted_flag() {
        assert!(
            !decide_per_room_load_action(false).recover,
            "a per-room set with no interrupted import must not re-probe legacy"
        );
        assert!(
            decide_per_room_load_action(true).recover,
            "an interrupted migration must re-run to recover stranded rooms"
        );
    }

    /// freenet/river#397: when the current delegate is empty and we DID dispatch
    /// legacy probes, we cannot yet tell a new user (nothing coming) from an
    /// existing user whose legacy data is about to migrate, so we must stay
    /// `Loading` — never optimistically `Loaded`, which would flash "no rooms
    /// yet" at the migrating user before their migration starts.
    #[test]
    fn probe_legacy_fired_stays_loading() {
        assert_eq!(
            load_state_after_probe_legacy(true),
            RoomsLoadState::Loading,
            "dispatched probes: a migration might still arrive, so stay Loading"
        );
    }

    /// freenet/river#397: when the probe was SKIPPED (already migrated / already
    /// attempted this session) nothing more is coming, so the load is resolved —
    /// the fast path that lets a returning empty user reach the calm empty state
    /// immediately instead of waiting on the backstop.
    #[test]
    fn probe_legacy_skipped_resolves_loaded() {
        assert_eq!(
            load_state_after_probe_legacy(false),
            RoomsLoadState::Loaded,
            "skipped probes: nothing is coming, resolve immediately"
        );
    }

    /// freenet/river#417 follow-up: the empty-load quiescence window is calibrated
    /// to the ~1-RTT legacy-probe response burst (all in by ~490 ms on a fast
    /// link), because it was measured as ~89% of a brand-new user's cold-load
    /// time-to-"No rooms yet" on try.freenet.org. Guard BOTH directions:
    /// - too LARGE re-introduces the old ~4 s new-user cold-load pad (was 4_000 ms);
    /// - too SMALL re-opens the #397 anti-flash margin — the anti-flash protection
    ///   is timing-dependent (a delegate-bump migrator's late legacy response must
    ///   arrive before this window elapses, else the rail flashes "No rooms yet"
    ///   then self-corrects), so the window must keep a comfortable margin over
    ///   browser↔node RTT for that cohort.
    #[test]
    fn load_idle_window_stays_calibrated() {
        assert!(
            (1_000..=2_500).contains(&LOAD_IDLE_MS),
            "LOAD_IDLE_MS ({LOAD_IDLE_MS}ms) must stay calibrated to the legacy-probe \
             burst: small enough not to pad the new-user cold-load, large enough to \
             keep the #397 anti-flash margin over RTT for delegate-bump migrators"
        );
        const {
            assert!(
                LOAD_IDLE_MS < LOAD_HARD_MAX_MS,
                "idle window must stay well below the last-resort hard-max backstop"
            )
        };
    }

    /// freenet/river#397 Codex review 5: the UNIVERSAL backstop resolves EVERY
    /// non-terminal state to a terminal, and a stalled `Migrating` (which we set
    /// ONLY after a non-empty index proved rooms exist) resolves to `LoadFailed`,
    /// NOT Empty — an honest error+retry for a known-non-empty load that stalled.
    /// Already-terminal states pass through unchanged.
    #[test]
    fn backstop_resolves_every_non_terminal_state() {
        // A stalled Migrating → LoadFailed, regardless of the fetch-failure flag
        // (rooms are KNOWN to exist; showing Empty would be a lie).
        assert_eq!(
            backstop_terminal(RoomsLoadState::Migrating, false),
            RoomsLoadState::LoadFailed,
            "a stalled Migrating resolves to LoadFailed, never Empty"
        );
        assert_eq!(
            backstop_terminal(RoomsLoadState::Migrating, true),
            RoomsLoadState::LoadFailed,
        );
        // Loading with no fetch failure → Loaded (genuine empty / new user).
        assert_eq!(
            backstop_terminal(RoomsLoadState::Loading, false),
            RoomsLoadState::Loaded,
            "Loading with no fetch failure resolves to Loaded (Empty)"
        );
        // Loading with a known-rooms fetch failure → LoadFailed.
        assert_eq!(
            backstop_terminal(RoomsLoadState::Loading, true),
            RoomsLoadState::LoadFailed,
            "Loading with a fetch failure resolves to LoadFailed, not a false Empty"
        );
        // Already-terminal states pass through, regardless of the flag.
        assert_eq!(
            backstop_terminal(RoomsLoadState::Loaded, true),
            RoomsLoadState::Loaded,
            "Loaded is terminal and passes through"
        );
        assert_eq!(
            backstop_terminal(RoomsLoadState::LoadFailed, false),
            RoomsLoadState::LoadFailed,
            "LoadFailed is terminal and passes through"
        );
    }

    /// freenet/river#397: no state strands — every non-terminal input to the
    /// backstop is a terminal output (`Loaded` or `LoadFailed`), so termination is
    /// guaranteed for ANY load/migration path that fails to resolve itself.
    #[test]
    fn backstop_guarantees_termination_from_any_state() {
        for state in [
            RoomsLoadState::Loading,
            RoomsLoadState::Migrating,
            RoomsLoadState::Loaded,
            RoomsLoadState::LoadFailed,
        ] {
            for saw in [false, true] {
                let out = backstop_terminal(state, saw);
                assert!(
                    matches!(out, RoomsLoadState::Loaded | RoomsLoadState::LoadFailed),
                    "{state:?} (saw_fetch_failure={saw}) must terminate at a terminal state, got {out:?}"
                );
            }
        }
    }

    /// freenet/river#397 Codex review 5 (P2a): a backstop timer armed at
    /// generation N is a no-op once the generation advances (a Retry bumped it),
    /// so a stale timer can't resolve the retry's fresh state prematurely.
    #[test]
    fn stale_backstop_timer_is_a_noop() {
        assert!(
            backstop_should_apply(3, 3),
            "same generation → the timer still applies"
        );
        assert!(
            !backstop_should_apply(3, 4),
            "a newer attempt superseded this timer → no-op"
        );
        assert!(
            !backstop_should_apply(0, 1),
            "the first retry invalidates the initial-load timer"
        );
    }

    /// freenet/river#397 Codex review 6: the definitive completion decision once
    /// every worker has settled. Rooms present → `None` (List renders, leave the
    /// state); empty + a known-rooms fetch failure → `LoadFailed`; empty + no
    /// failure → `None` (caller arms the idle timer → Empty after quiescence).
    #[test]
    fn settle_terminal_decides_completion() {
        // Rooms present → None regardless of the failure flag.
        assert_eq!(settle_terminal(false, false), None);
        assert_eq!(settle_terminal(false, true), None);
        // Empty + fetch failure → LoadFailed.
        assert_eq!(
            settle_terminal(true, true),
            Some(RoomsLoadState::LoadFailed),
            "empty with a known-rooms fetch failure completes to LoadFailed"
        );
        // Empty + no failure → None (arm idle → genuine Empty after quiescence),
        // NOT LoadFailed — this is what makes an all-tombstone/empty legacy
        // migration resolve to Empty, not error.
        assert_eq!(
            settle_terminal(true, false),
            None,
            "empty + no failure defers to the idle timer, never LoadFailed"
        );
    }

    /// freenet/river#397 Codex review 6: an armed idle resolution applies ONLY
    /// when nothing superseded it — same activity gen, same attempt gen, and no
    /// worker active. Any of: a new worker (gen bump), a retry (attempt bump), or
    /// a pending worker cancels it.
    #[test]
    fn idle_resolution_cancelled_by_any_activity() {
        // All match, no pending → applies.
        assert!(idle_should_apply(5, 5, 2, 2, 0));
        // A new worker started (activity gen advanced) → cancelled.
        assert!(
            !idle_should_apply(5, 6, 2, 2, 0),
            "a new worker (activity-gen bump) cancels the idle timer"
        );
        // A retry bumped the attempt gen → cancelled.
        assert!(
            !idle_should_apply(5, 5, 2, 3, 0),
            "a retry (attempt-gen bump) cancels the idle timer"
        );
        // A worker is active again → cancelled (must not resolve while loading).
        assert!(
            !idle_should_apply(5, 5, 2, 2, 1),
            "a pending worker prevents idle resolution"
        );
    }

    /// freenet/river#397 Codex review 6, composed: an all-tombstone / empty
    /// legacy migration (worker ran, found no LIVE rooms, recorded no fetch
    /// failure) resolves to Empty, NOT LoadFailed. The worker settles with
    /// `settle_terminal(empty=true, saw=false) → None` (arm idle), and the idle
    /// timer's own branch (empty + no failure) resolves to `Loaded` (Empty).
    #[test]
    fn all_tombstone_legacy_migration_resolves_to_empty_not_loadfailed() {
        // Completion decision: empty + no failure defers (arm idle), not LoadFailed.
        assert_eq!(settle_terminal(true, false), None);
        // The idle timer applies (nothing superseded it)...
        assert!(idle_should_apply(9, 9, 1, 1, 0));
        // ...and its terminal for empty + no failure is Loaded (Empty), not
        // LoadFailed. (`backstop_terminal(Loading, false)` mirrors that terminal.)
        assert_eq!(
            backstop_terminal(RoomsLoadState::Loading, false),
            RoomsLoadState::Loaded,
            "empty + no fetch failure resolves to Empty, never LoadFailed"
        );
    }

    /// freenet/river#397 review 6/7: the `LoadWorkerGuard` RAII + attempt-scope
    /// contract — `new` captures the attempt, increments the pending counter, and
    /// bumps the activity gen; `Drop` is a complete NO-OP for a superseded attempt
    /// (guarded by `guard_drop_applies`), else saturating-decs and settles.
    /// Source-scrape (it drives global signals, so it can't be unit-driven).
    #[test]
    fn load_worker_guard_counts_and_pulses() {
        let src = include_str!("chat_delegate.rs");
        let new_start = src
            .rfind("impl LoadWorkerGuard {")
            .expect("LoadWorkerGuard impl must exist");
        let new_end = src[new_start..]
            .find("impl Drop for LoadWorkerGuard")
            .map(|i| new_start + i)
            .unwrap_or(src.len());
        let new_body = &src[new_start..new_end];
        assert!(
            new_body.contains("let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed)")
                && new_body.contains("PENDING_LOADS.fetch_add(1")
                && new_body.contains("LOAD_ACTIVITY_GEN.fetch_add(1"),
            "LoadWorkerGuard::new must capture the attempt, inc PENDING_LOADS, bump LOAD_ACTIVITY_GEN"
        );
        // The guard exposes attempt() (for spawned/late writes) and attempt-gated
        // mark/set helpers.
        assert!(
            new_body.contains("fn attempt(&self) -> u32")
                && new_body.contains("fn mark_fetch_failure(&self)")
                && new_body.contains("fn set_load_state(&self,"),
            "LoadWorkerGuard must expose attempt() + attempt-gated mark/set helpers"
        );
        let drop_start = src
            .rfind("impl Drop for LoadWorkerGuard")
            .expect("LoadWorkerGuard Drop must exist");
        let drop_end = src[drop_start..]
            .find("\n}\n")
            .map(|i| drop_start + i)
            .unwrap_or(src.len());
        let drop_body = &src[drop_start..drop_end];
        // The stale-attempt no-op MUST precede the decrement (return early).
        let guard_pos = drop_body
            .find("guard_drop_applies(")
            .expect("Drop must check guard_drop_applies");
        let dec_pos = drop_body
            .find("saturating_sub(1)")
            .expect("Drop must saturating-dec PENDING_LOADS");
        assert!(
            guard_pos < dec_pos && drop_body[guard_pos..dec_pos].contains("return"),
            "a superseded worker's Drop must return BEFORE decrementing the new attempt's count"
        );
        assert!(
            drop_body.contains("on_load_worker_settled()"),
            "a current worker's Drop must settle"
        );
    }

    /// freenet/river#397 review 7 (P2#1): `guard_drop_applies` — a worker's Drop
    /// and writes apply only while its attempt matches the current attempt. A
    /// Retry advances the attempt, making the old worker's Drop a no-op.
    #[test]
    fn stale_worker_guard_is_inert() {
        assert!(
            guard_drop_applies(4, 4),
            "same attempt → the worker still applies"
        );
        assert!(
            !guard_drop_applies(4, 5),
            "a retry advanced the attempt → the stale worker is a no-op"
        );
    }

    /// freenet/river#397 Codex review 4: the authoritative current-delegate
    /// per-room terminal. Rooms present → `Loaded` (List); empty + listed + a
    /// fetch error → `LoadFailed` (never a false Empty); a genuine empty (nothing
    /// listed, or every listed slot a clean skip) → `Loaded` (Empty).
    #[test]
    fn per_room_terminal_distinguishes_failure_from_empty() {
        // Rooms present → Loaded, regardless of listed/error.
        assert_eq!(
            per_room_terminal(false, 3, true),
            RoomsLoadState::Loaded,
            "a non-empty map always resolves to Loaded (List)"
        );
        assert_eq!(per_room_terminal(false, 0, false), RoomsLoadState::Loaded);

        // Empty + listed + fetch error → LoadFailed.
        assert_eq!(
            per_room_terminal(true, 3, true),
            RoomsLoadState::LoadFailed,
            "empty with a known-rooms fetch failure must be LoadFailed, not Empty"
        );

        // Empty + listed + NO fetch error → genuine empty (Loaded → Empty).
        assert_eq!(
            per_room_terminal(true, 3, false),
            RoomsLoadState::Loaded,
            "empty with all slots cleanly skipped is a genuine empty"
        );
        // Empty + nothing listed → genuine empty (new-user).
        assert_eq!(per_room_terminal(true, 0, false), RoomsLoadState::Loaded);
        assert_eq!(per_room_terminal(true, 0, true), RoomsLoadState::Loaded);
    }

    /// freenet/river#397: a brand-new user fires legacy probes (→ `Loading`),
    /// nothing responds and NO known-rooms fetch failed, so the universal backstop
    /// resolves them to `Loaded` (→ Empty) — NEVER stuck, and NEVER LoadFailed.
    #[test]
    fn new_user_resolves_to_empty_never_stuck_never_failed() {
        let after_probe = load_state_after_probe_legacy(true);
        assert_eq!(after_probe, RoomsLoadState::Loading);
        assert_eq!(
            backstop_terminal(after_probe, false),
            RoomsLoadState::Loaded,
            "no fetch failure → Empty, not LoadFailed"
        );
    }

    /// freenet/river#397 Codex review 8: `set_up_chat_delegate` (initial +
    /// reconnect/wake) begins a fresh load attempt BEFORE `RegisterDelegate`, and
    /// its `RegisterDelegate` `Err` path settles the load even with cached rooms,
    /// so a registration failure doesn't leave the rail stuck `Loading`. The
    /// response handler must NOT arm the backstop.
    #[test]
    fn set_up_chat_delegate_begins_load_attempt_before_register() {
        // freenet/river#757: the begin must precede BOTH ways a setup pass
        // first talks to the delegate, the list-first send and the
        // register-first path, so either failing has an armed hard-max.
        let with_body = fn_body(
            &chat_delegate_production(),
            "async fn set_up_chat_delegate_with(",
        )
        .to_string();
        let begin = with_body
            .find("begin_load_attempt();")
            .expect("set_up_chat_delegate must begin a fresh load attempt");
        let register = with_body
            .find("register_then_load(attempt, Reload::All)")
            .expect("the register-first path must exist");
        let list = with_body
            .find("fire_list_rooms_request().await")
            .expect("the list-first path must exist");
        assert!(
            begin < register && begin < list,
            "begin_load_attempt() must run BEFORE the delegate is first contacted \
             so even a registration or list failure has an armed hard-max"
        );

        // The RegisterDelegate Err path settles the load, cached rooms included.
        let production = chat_delegate_production();
        let register = fn_body(&production, "async fn register_then_load(");
        let err_at = register
            .find("Err(e) => {")
            .expect("the RegisterDelegate error arm must exist");
        let err_arm = &register[err_at..];
        assert!(
            err_arm.contains("disarm_register_ack(register_ack.generation);")
                && err_arm.contains("settle_register_send_failure(attempt, reload);")
                && err_arm.contains("Err(format!(\"Failed to register chat delegate: {}\", e))"),
            "a failed register send must disarm its waiter, settle the attempt, and return the error"
        );

        // And the response handler must NOT arm the backstop.
        let rh_src = include_str!("freenet_api/response_handler.rs");
        let rh_production = rh_src
            .split("mod tests {")
            .next()
            .expect("production code before `mod tests`");
        assert!(
            !rh_production.contains("schedule_rooms_load_backstop"),
            "the response handler must NOT arm the backstop — it is armed by \
             begin_load_attempt at every load entry"
        );
    }

    /// freenet/river#397 Codex review 8: `begin_load_attempt` (the shared load
    /// entry point) advances the attempt gen, zeroes the pending count, resets
    /// SAW_FETCH_FAILURE, bumps the activity gen, returns the rail to `Loading`,
    /// and arms the hard-max. It must NOT touch `LEGACY_MIGRATION_ATTEMPTED` (a
    /// plain reconnect must not force a legacy re-probe — that's retry-only).
    #[test]
    fn begin_load_attempt_resets_and_arms() {
        // Defined after this mid-file test module → rfind the real definition.
        let src = include_str!("chat_delegate.rs");
        let fn_start = src
            .rfind("pub(crate) fn begin_load_attempt()")
            .expect("begin_load_attempt must exist");
        let rest = &src[fn_start + 1..];
        let fn_end = rest
            .find("\nfn schedule_rooms_load_backstop()")
            .or_else(|| rest.find("\n/// "))
            .map(|i| fn_start + 1 + i)
            .unwrap_or(src.len());
        let body = &src[fn_start..fn_end];
        for needle in [
            "LOAD_ATTEMPT_GEN.fetch_add(1",
            "PENDING_LOADS.store(0",
            "SAW_FETCH_FAILURE.store(false",
            "LOAD_ACTIVITY_GEN.fetch_add(1",
            "set_rooms_load_state(RoomsLoadState::Loading)",
            "schedule_rooms_load_backstop();",
        ] {
            assert!(body.contains(needle), "begin_load_attempt must `{needle}`");
        }
        assert!(
            !body.contains("LEGACY_MIGRATION_ATTEMPTED"),
            "begin_load_attempt must NOT touch LEGACY_MIGRATION_ATTEMPTED (a plain reconnect must not re-probe)"
        );
    }

    /// freenet/river#397 Codex review 9 (P2): a retry re-runs the FULL setup
    /// (`set_up_chat_delegate` → re-register + load) so a RegisterDelegate failure
    /// can be repaired, PLUS re-enables the legacy probe (retry-only). It must NOT
    /// call `begin_load_attempt()` directly (set_up owns it — avoid a double bump)
    /// nor a bare `fire_list_rooms_request()` (which can't re-register).
    #[test]
    fn retry_rooms_load_resets_and_refires() {
        let src = include_str!("chat_delegate.rs");
        let fn_start = src
            .rfind("pub(crate) fn retry_rooms_load()")
            .expect("retry_rooms_load must exist");
        let rest = &src[fn_start + 1..];
        let fn_end = rest
            .find("\nstatic ")
            .or_else(|| rest.find("\npub"))
            .or_else(|| rest.find("\nfn "))
            .map(|i| fn_start + 1 + i)
            .unwrap_or(src.len());
        let body = &src[fn_start..fn_end];
        assert!(
            body.contains("LEGACY_MIGRATION_ATTEMPTED.store(false"),
            "retry must re-enable the legacy probe so a failed legacy source is retried (P1b)"
        );
        assert!(
            body.contains("set_up_chat_delegate_registering().await"),
            "retry must re-run full setup and re-register up front \
             (set_up_chat_delegate_registering), not a bare list request"
        );
        assert!(
            !body.contains("begin_load_attempt()"),
            "retry must NOT call begin_load_attempt directly — set_up_chat_delegate owns the fresh attempt (avoid double bump)"
        );
        assert!(
            !body.contains("fire_list_rooms_request()"),
            "retry must NOT bypass registration with a bare fire_list_rooms_request"
        );
    }

    /// freenet/river#397 Codex review 5/8: `schedule_rooms_load_backstop` captures
    /// the attempt generation at arm time and guards its resolution with
    /// `backstop_should_apply`, so a stale timer (from a superseded attempt/
    /// reconnect) is a no-op. It is now armed PER ATTEMPT (no once-per-session
    /// guard).
    #[test]
    fn backstop_scheduler_is_generation_guarded() {
        let src = include_str!("chat_delegate.rs");
        let fn_start = src
            .rfind("fn schedule_rooms_load_backstop()")
            .expect("schedule_rooms_load_backstop must exist");
        let rest = &src[fn_start + 1..];
        let fn_end = rest
            .find("\npub(crate) fn retry_rooms_load()")
            .or_else(|| rest.find("\n/// "))
            .map(|i| fn_start + 1 + i)
            .unwrap_or(src.len());
        let body = &src[fn_start..fn_end];
        assert!(
            body.contains("LOAD_ATTEMPT_GEN.load(Ordering::Relaxed)"),
            "the scheduler must capture/compare the attempt generation"
        );
        assert!(
            body.contains("backstop_should_apply("),
            "the scheduler's resolve closure must bail via backstop_should_apply on a stale gen"
        );
        assert!(
            !body.contains("LOAD_BACKSTOP_SCHEDULED"),
            "the once-per-session arming guard must be gone (per-attempt arming now)"
        );
    }

    /// freenet/river#397 review 5/7/11: `fire_list_rooms_request` runs OUTSIDE any
    /// load worker, ACROSS an awaited send. It captures the attempt and routes
    /// both serialize/send-error exits through the attempt-gated helpers,
    /// settling `LoadFailed` even when cached rooms are showing, so a reconnect
    /// mid-send isn't polluted and the pill does not wait out the hard-max.
    #[test]
    fn list_request_send_failure_marks_fetch_failure() {
        // `fire_list_rooms_request` is defined AFTER this mid-file test module;
        // `rfind` (last occurrence) finds the real definition, not this literal.
        let src = include_str!("chat_delegate.rs");
        let fn_start = src
            .rfind("async fn fire_list_rooms_request()")
            .expect("fire_list_rooms_request must exist");
        let rest = &src[fn_start + 1..];
        let fn_end = rest
            .find("\n#[allow(dead_code)]")
            .or_else(|| rest.find("\npub async fn "))
            .or_else(|| rest.find("\nasync fn "))
            .map(|i| fn_start + 1 + i)
            .unwrap_or(src.len());
        let body = &src[fn_start..fn_end];
        assert!(
            body.contains("let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);"),
            "fire_list_rooms_request must capture the attempt it belongs to"
        );
        assert_eq!(
            body.matches("mark_fetch_failure_if_current(attempt)").count(),
            2,
            "both the serialize-error and send-error arms must mark_fetch_failure_if_current(attempt)"
        );
        assert_eq!(
            body.matches("set_load_state_if_current(attempt, RoomsLoadState::LoadFailed)")
                .count(),
            2,
            "both error arms must settle LoadFailed for this attempt, cached rooms included"
        );
        assert!(
            !body.contains("mark_fetch_failure();")
                && !body.contains("resolve_load_failed_if_empty"),
            "no ungated bare marks, and no empty-map resolve, in fire_list_rooms_request"
        );
    }

    /// freenet/river#397 Codex review 11 — the class is closed in chat_delegate
    /// too: the async load entry points capture the attempt and route EVERY
    /// post-await load-state / failure write through the attempt-gated helpers.
    /// The ONLY bare `set_rooms_load_state(RoomsLoadState::` in production is
    /// `begin_load_attempt`'s synchronous, attempt-DEFINING `Loading` (idempotent
    /// across attempts, no await), and the ONLY bare `mark_fetch_failure()` is the
    /// internal call inside `mark_fetch_failure_if_current`.
    #[test]
    fn async_load_state_writes_gated_on_captured_attempt() {
        // These helpers/fns are defined AFTER this mid-file test module, so
        // `rfind` locates the real definitions (not this test's own literals) and
        // we slice each body forward to check its content robustly.
        let src = include_str!("chat_delegate.rs");

        // The uniform gated write helpers exist as real fns (the trailing ` {`
        // ensures we match the definition, not a call or a comment).
        for def in [
            "pub(crate) fn set_load_state_if_current(attempt: u32, state: RoomsLoadState) {",
            "pub(crate) fn mark_fetch_failure_if_current(attempt: u32) {",
        ] {
            // At least the definition (last occurrence) — and `set_load_state_if_current`
            // routes through `write_load_state_now` inside the gated closure.
            let pos = src
                .rfind(def)
                .unwrap_or_else(|| panic!("attempt-gated helper `{def}` must be defined"));
            assert!(
                pos > src.rfind("mod tests {").unwrap_or(0),
                "must be a production def"
            );
        }
        assert!(
            !chat_delegate_production().contains("resolve_load_failed_if_empty"),
            "a failed list or register send settles with cached rooms; the empty-map resolve is gone"
        );
        // set_load_state_if_current checks the attempt inside the deferred write.
        let helper = src
            .rfind("pub(crate) fn set_load_state_if_current(attempt: u32, state: RoomsLoadState) {")
            .unwrap();
        let helper_body = &src[helper..(helper + 300).min(src.len())];
        assert!(
            helper_body.contains("load_attempt_is_current(attempt)")
                && helper_body.contains("write_load_state_now(state)"),
            "set_load_state_if_current must re-check the attempt inside the deferred write"
        );

        // on_load_worker_settled's DEFERRED decision gates on the armed attempt
        // (the Drop is gated too, but the defer runs later — review 11).
        let settled = src
            .rfind("pub(crate) fn on_load_worker_settled() {")
            .expect("on_load_worker_settled must exist");
        let settled_body = &src[settled..(settled + 1200).min(src.len())];
        assert!(
            settled_body.contains("load_attempt_is_current(armed_attempt)"),
            "on_load_worker_settled must gate its deferred settle on the armed attempt"
        );

        // fire_legacy_migration_request marks via the gated helper.
        let fire = src
            .rfind("pub(crate) async fn fire_legacy_migration_request() -> bool {")
            .expect("fire_legacy_migration_request must exist");
        let fire_body = &src[fire..];
        assert!(
            fire_body.contains("mark_fetch_failure_if_current(attempt)"),
            "fire_legacy marks must route through mark_fetch_failure_if_current(attempt)"
        );

        // The LoadWorkerGuard exposes attempt() so spawned closures / hydrate can
        // gate their late writes on the same attempt.
        assert!(
            src.contains("pub(crate) fn attempt(&self) -> u32 {"),
            "LoadWorkerGuard must expose attempt() for spawned/late writes"
        );
    }

    /// freenet/river#397 Codex review 9/10: a legacy probe SEND that returns Err
    /// is a transport failure — it marks fetch failure; and if NO probe dispatched
    /// (all sends failed / connection down) the once-per-session
    /// `LEGACY_MIGRATION_ATTEMPTED` guard is reset so a reconnect re-probes. A send
    /// that SUCCEEDS sets `any_dispatched` and does NOT mark (the genuine new-user
    /// case). Review 10 (P2#1): the probe captures the attempt and gates the mark
    /// on still-current, and the guard reset on being the latest sweep
    /// (freenet/river#809), so a stale probe (superseded by a reconnect's
    /// begin_load_attempt) can't pollute the new attempt.
    #[test]
    fn legacy_probe_transport_failure_marks_and_resets_guard() {
        // `fire_legacy_migration_request` is the last fn in the file, defined
        // AFTER this mid-file test module → rfind the real definition.
        let src = include_str!("chat_delegate.rs");
        let fn_start = src
            .rfind("pub(crate) async fn fire_legacy_migration_request()")
            .expect("fire_legacy_migration_request must exist");
        let body = &src[fn_start..];

        // Transport-Err arms mark via the attempt-gated helper (review 10/11:
        // both the GetRequest and ListRequest sends).
        assert!(
            body.matches("mark_fetch_failure_if_current(attempt)").count() >= 2,
            "both legacy send-Err arms (GetRequest + ListRequest) must mark_fetch_failure_if_current(attempt)"
        );
        // Dispatch is tracked, and a successful send does NOT mark.
        assert!(
            body.contains("any_dispatched = true;"),
            "must track whether any probe actually dispatched (send returned Ok)"
        );
        // Review 10 P2#1: the attempt is captured and the guard reset is gated on
        // still-current so a stale probe can't pollute a reconnect.
        assert!(
            body.contains("let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);"),
            "the probe must capture the attempt it belongs to"
        );
        // If nothing dispatched, the guard is reset (still-current) so a reconnect
        // re-probes.
        let reset_pos = body
            .find("if !any_dispatched")
            .expect("must reset the guard when no probe dispatched");
        let reset_block = &body[reset_pos..(reset_pos + 200).min(body.len())];
        assert!(
            reset_block.contains("SWEEP_EPOCH.load(Ordering::Relaxed) == epoch")
                && reset_block.contains("LEGACY_MIGRATION_ATTEMPTED.store(false"),
            "all-sends-failed (latest sweep) must reset LEGACY_MIGRATION_ATTEMPTED so a reconnect re-probes"
        );
    }

    /// freenet/river#809: the sweep asks the NEWEST legacy generation first, so
    /// its answer is not queued on the node behind every older generation.
    #[test]
    fn legacy_sweep_asks_newest_first_in_bounded_waves() {
        let src = include_str!("chat_delegate.rs");
        let body = &src[src
            .rfind("pub(crate) async fn fire_legacy_migration_request() -> bool {")
            .expect("fire_legacy_migration_request must exist")..];
        assert!(body.contains("sweep_wave_plan(&asked)"));
        assert!(
            body[body.find("async fn send_sweep_generation(").unwrap()..]
                .matches("expect_sweep_answer(wave, key_bytes);")
                .count()
                == 2,
            "every sent request (the two GETs and the ListRequest) must be expected"
        );
        assert!(body.contains("await_sweep_wave(wave).await"));
        // The caller writes the load state right after this returns, so no
        // wave may be awaited before it does: otherwise that
        // write lands after the first wave's merge and undoes its `Loaded`.
        let spawn = body
            .find("crate::util::safe_spawn_local(async move {")
            .expect("later waves run from a background task");
        assert!(!body[..spawn].contains("await_sweep_wave("));
        // The worker is taken before returning, outside the task, so the idle
        // timer cannot arm before the task first runs.
        assert!(body[..spawn].contains("let worker = LoadWorkerGuard::new();"));
        let task = &body[spawn..];
        assert!(task.contains("sweep_continuation("));
        // Every stop in the task goes through `stop_sweep` (latest-only,
        // capped re-arm); nothing in it writes the guard or the marker
        // directly. The task's end re-arms on an attempt change too.
        assert!(task.contains("SweepNext::Superseded => return,"));
        assert!(task.contains("stop_sweep(epoch, true);"));
        assert!(task.contains("stop_sweep(epoch, !load_attempt_is_current(attempt));"));
        assert!(body.contains("SweepStart::OverEarlier => take_sweep_rearm(),"));
        let task_end = task.find("\n    });").expect("task end");
        assert!(!task[..task_end].contains("LEGACY_MIGRATION_ATTEMPTED.store("));
        assert!(!task[..task_end].contains("SWEEP_RUNNING_FOR.store("));
    }

    /// A pacing sweep stops for a newer sweep (leaving the guard alone) or a
    /// new load attempt (clearing it), and a new attempt may start over a
    /// sweep still pacing for an earlier one, but not over its own.
    #[test]
    fn a_pacing_sweep_yields_to_newer_sweeps_and_attempts() {
        assert_eq!(sweep_continuation(true, true), SweepNext::Continue);
        assert_eq!(sweep_continuation(false, true), SweepNext::Superseded);
        assert_eq!(sweep_continuation(false, false), SweepNext::Superseded);
        assert_eq!(sweep_continuation(true, false), SweepNext::Rearm);

        assert_eq!(sweep_start(false, 0, 5), SweepStart::Fresh, "first sweep");
        assert_eq!(
            sweep_start(true, 0, 5),
            SweepStart::Refuse,
            "once per session"
        );
        assert_eq!(
            sweep_start(true, 6, 5),
            SweepStart::Refuse,
            "own sweep pacing"
        );
        assert_eq!(
            sweep_start(false, 6, 5),
            SweepStart::Refuse,
            "not even when a recovery or Retry cleared the guard"
        );
        assert_eq!(
            sweep_start(true, 5, 5),
            SweepStart::OverEarlier,
            "an earlier attempt's sweep is pacing: a re-sweep, from the budget"
        );

        // Stopping: only the latest sweep touches the shared state, and only
        // a re-arm of a guard still set tries to clear it.
        assert_eq!(sweep_stop_effects(false, true, true), (false, false));
        assert_eq!(sweep_stop_effects(true, false, true), (true, false));
        assert_eq!(sweep_stop_effects(true, true, true), (true, true));
        assert_eq!(
            sweep_stop_effects(true, true, false),
            (true, false),
            "a Retry already cleared it: no re-arm spent"
        );
    }

    /// Waves of overlapping sweeps are kept apart: an answer counts toward
    /// every wave expecting its key, and disarming one leaves the other.
    #[test]
    fn sweep_waves_are_kept_per_sweep() {
        let key = [42u8; 32];
        let a = arm_sweep_wave();
        let b = arm_sweep_wave();
        expect_sweep_answer(a, &key);
        expect_sweep_answer(b, &key);
        let mut done_a = seal_sweep_wave(a).unwrap();
        let mut done_b = seal_sweep_wave(b).unwrap();
        disarm_sweep_wave(a);
        note_sweep_answer(&key);
        assert!(
            done_a.try_recv().is_err(),
            "a disarmed wave's waiter is dropped"
        );
        assert!(matches!(done_b.try_recv(), Ok(Some(()))));
        disarm_sweep_wave(b);
        expect_sweep_answer(b, &key);
        assert!(seal_sweep_wave(b).is_none(), "a disarmed token is a no-op");
    }

    /// The plan: newest first, every generation exactly once, no wave larger
    /// than `SWEEP_WAVE_GENERATIONS`.
    #[test]
    fn the_sweep_plan_is_newest_first_bounded_and_complete() {
        for n in [0usize, 1, 3, 4, 5, 33, 64] {
            let plan = sweep_wave_plan(&(0..n).collect::<Vec<_>>());
            let flat: Vec<usize> = plan.iter().flatten().copied().collect();
            assert_eq!(flat, (0..n).rev().collect::<Vec<_>>(), "n = {n}");
            assert!(plan
                .iter()
                .all(|w| !w.is_empty() && w.len() <= SWEEP_WAVE_GENERATIONS));
        }
    }

    /// Only the sweep's own requests pace it: a per-room slot or `rooms_meta`
    /// reply from the same generation must not end its wave.
    #[test]
    fn only_sweep_replies_count_toward_a_wave() {
        let get = |k: &[u8]| ChatDelegateResponseMsg::GetResponse {
            key: ChatDelegateKey::new(k.to_vec()),
            value: None,
        };
        assert!(is_sweep_reply(&get(ROOMS_STORAGE_KEY)));
        assert!(is_sweep_reply(&get(OUTBOUND_DMS_STORAGE_KEY)));
        assert!(is_sweep_reply(&ChatDelegateResponseMsg::ListResponse {
            keys: vec![]
        }));
        assert!(!is_sweep_reply(&get(ROOMS_META_KEY)));
        assert!(!is_sweep_reply(&get(&room_storage_key(
            &SigningKey::from_bytes(&[3u8; 32]).verifying_key()
        ))));
    }

    /// The node's real error texts name the delegate in the form the wave
    /// matches: typed `Missing` as the synchronizer stringifies it.
    #[test]
    fn a_typed_missing_error_answers_its_sweep_request() {
        use freenet_stdlib::client_api::{ClientError, DelegateError, ErrorKind, RequestError};
        let key_bytes = [7u8; 32];
        let key = DelegateKey::new(key_bytes, CodeHash::new([8u8; 32]));
        let err: ClientError = ErrorKind::RequestError(RequestError::DelegateError(
            DelegateError::Missing(key.clone()),
        ))
        .into();
        let text =
            crate::components::app::freenet_api::error::SynchronizerError::from_api_error(&err)
                .to_string();
        let mut wave = SweepWave::default();
        wave.expect(&key_bytes);
        wave.expect(&key_bytes);
        let mut done = wave.seal().unwrap();
        wave.errored(&text);
        // The rate limiter's refusal of the next request to the same key, as
        // freenet-core words it (`client_events/websocket.rs`).
        let refused: ClientError =
            ErrorKind::RequestError(RequestError::DelegateError(DelegateError::ExecutionError(
                format!("delegate {key} is rate limited after repeated failures; retry in 80 ms")
                    .into(),
            )))
            .into();
        assert!(matches!(done.try_recv(), Ok(None)), "error text: {text}");
        wave.errored(
            &crate::components::app::freenet_api::error::SynchronizerError::from_api_error(
                &refused,
            )
            .to_string(),
        );
        assert!(matches!(done.try_recv(), Ok(Some(()))));
    }

    /// A sweep wave completes once every request it sent is answered, by a
    /// reply or by an error naming its delegate; an error naming no delegate
    /// (the node's queue refusal) answers nothing, so the wave falls back to
    /// its wait bound.
    #[test]
    fn a_sweep_wave_completes_when_every_request_is_answered() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        let mut wave = SweepWave::default();
        for _ in 0..3 {
            wave.expect(&a);
        }
        wave.expect(&b);
        let mut done = wave.seal().expect("requests are outstanding");
        wave.answered(&a);
        wave.errored(&format!(
            "missing delegate {}",
            bs58::encode(a).into_string()
        ));
        wave.errored("no response received from handler");
        wave.answered(&[9u8; 32]);
        assert!(
            matches!(done.try_recv(), Ok(None)),
            "a and b still outstanding"
        );
        wave.errored(&format!(
            "delegate {} is rate limited after repeated failures; retry in 80 ms",
            bs58::encode(a).into_string()
        ));
        assert!(matches!(done.try_recv(), Ok(None)), "b still outstanding");
        wave.answered(&b);
        assert!(matches!(done.try_recv(), Ok(Some(()))));

        let mut empty = SweepWave::default();
        assert!(empty.seal().is_none(), "nothing sent: nothing to wait for");
    }

    // ===== resolve_hidden_thread_hydration tests (#261 Codex P3) =====
    use freenet_scaffold::util::FastHash;

    fn sk(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
    }

    fn make_hidden_entry(
        room_vk: ed25519_dalek::VerifyingKey,
        peer: MemberId,
        ts: u64,
    ) -> HiddenDmThreadEntry {
        HiddenDmThreadEntry {
            room_owner_vk: room_vk.to_bytes(),
            peer,
            hidden_at_ts: ts,
        }
    }

    /// #768 round 3, N2: the top-up merges only DM entries the cache does not
    /// already hold at least as fresh.
    #[test]
    fn only_entries_the_cache_does_not_hold_are_topped_up() {
        use crate::components::direct_messages::OutboundDmsCache;
        let room = sk(5).verifying_key();
        let e = |tok: u8, ts: u64| OutboundDmEntry {
            room_owner_vk: room.to_bytes(),
            sender: MemberId(FastHash(1)),
            recipient: MemberId(FastHash(2)),
            purge_token: river_core::room_state::direct_messages::PurgeToken([tok; 16]),
            timestamp: ts,
            plaintext: "x".into(),
        };
        let mut cache = OutboundDmsCache::default();
        let held = e(1, 10);
        cache
            .by_token
            .insert((room, held.recipient, held.purge_token), held.clone());
        let fresh = entries_not_held(vec![held.clone(), e(1, 11), e(2, 5)], &cache);
        assert_eq!(fresh, vec![e(1, 11), e(2, 5)]);
        assert!(entries_not_held(vec![held], &cache).is_empty());
    }

    /// Baseline: with no current entries and no suppression, every
    /// incoming entry is inserted.
    #[test]
    fn resolve_hidden_thread_hydration_inserts_into_empty() {
        let room_vk = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let incoming = vec![make_hidden_entry(room_vk, peer, 1_000)];
        let current = HashMap::new();
        let suppressed = HashSet::new();

        let (to_insert, diagnostics) =
            resolve_hidden_thread_hydration(incoming, &current, &suppressed);
        assert_eq!(to_insert.len(), 1);
        assert!(diagnostics.is_empty());
        assert_eq!(to_insert[0].0, (room_vk, peer));
        assert_eq!(to_insert[0].1.hidden_at_ts, 1_000);
    }

    /// Conflict resolution: in-memory entry's `hidden_at_ts >=`
    /// incoming → keep in-memory (no insert returned).
    #[test]
    fn resolve_hidden_thread_hydration_keeps_fresher_in_memory_entry() {
        let room_vk = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let incoming = vec![make_hidden_entry(room_vk, peer, 500)];
        let mut current = HashMap::new();
        current.insert((room_vk, peer), make_hidden_entry(room_vk, peer, 1_000));
        let suppressed = HashSet::new();

        let (to_insert, _) = resolve_hidden_thread_hydration(incoming, &current, &suppressed);
        assert!(
            to_insert.is_empty(),
            "fresher in-memory entry must NOT be overwritten by older incoming"
        );
    }

    /// Conflict resolution: incoming `hidden_at_ts >` in-memory →
    /// overwrite. Pins the "most recent hide wins" semantics.
    #[test]
    fn resolve_hidden_thread_hydration_takes_fresher_incoming_entry() {
        let room_vk = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let incoming = vec![make_hidden_entry(room_vk, peer, 2_000)];
        let mut current = HashMap::new();
        current.insert((room_vk, peer), make_hidden_entry(room_vk, peer, 1_000));
        let suppressed = HashSet::new();

        let (to_insert, _) = resolve_hidden_thread_hydration(incoming, &current, &suppressed);
        assert_eq!(to_insert.len(), 1);
        assert_eq!(to_insert[0].1.hidden_at_ts, 2_000);
    }

    /// Codex P3 regression: a `(room, peer)` in the suppression set
    /// MUST drop the incoming hide, even if it would otherwise
    /// overwrite a stale in-memory entry. This is what closes the
    /// "unhide racing late-hydration" window.
    #[test]
    fn resolve_hidden_thread_hydration_suppresses_recently_unhidden() {
        let room_vk = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let incoming = vec![make_hidden_entry(room_vk, peer, 5_000)];
        let current = HashMap::new();
        let mut suppressed = HashSet::new();
        suppressed.insert((room_vk, peer));

        let (to_insert, diagnostics) =
            resolve_hidden_thread_hydration(incoming, &current, &suppressed);
        assert!(
            to_insert.is_empty(),
            "suppressed pair must not be re-inserted by hydration"
        );
        assert!(diagnostics.is_empty());
    }

    /// Suppression is scoped per `(room, peer)`: an entry for a
    /// DIFFERENT peer in the same room must still be applied.
    #[test]
    fn resolve_hidden_thread_hydration_suppression_does_not_leak_across_peers() {
        let room_vk = sk(1).verifying_key();
        let suppressed_peer = MemberId(FastHash(11));
        let other_peer = MemberId(FastHash(22));
        let incoming = vec![
            make_hidden_entry(room_vk, suppressed_peer, 5_000),
            make_hidden_entry(room_vk, other_peer, 5_000),
        ];
        let current = HashMap::new();
        let mut suppressed = HashSet::new();
        suppressed.insert((room_vk, suppressed_peer));

        let (to_insert, _) = resolve_hidden_thread_hydration(incoming, &current, &suppressed);
        assert_eq!(to_insert.len(), 1);
        assert_eq!(to_insert[0].0, (room_vk, other_peer));
    }

    // Note: a unit test for the "invalid room VK" defensive branch
    // was attempted but `ed25519_dalek::VerifyingKey::from_bytes` does
    // not validate canonical encoding at decode time (validation
    // happens only when a signature is verified against the key), so
    // there is no easy way to synthesize a `[u8; 32]` value the
    // decoder rejects. The branch is defensive code against
    // genuinely-corrupt delegate data; integration testing against a
    // truncated delegate blob would be the right coverage if this
    // path matters.

    /// Codex round-3 Low: duplicate `(room, peer)` entries in the same
    /// incoming `Vec` must resolve to the entry with the largest
    /// `hidden_at_ts`. Without internal dedup, a newer-then-older
    /// ordering would let the caller's eventual `HashMap::insert` loop
    /// overwrite the newer cutoff with the older one (because both
    /// would be emitted into `to_insert`).
    #[test]
    fn resolve_hidden_thread_hydration_dedupes_duplicate_incoming() {
        let room_vk = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        // Same pair appears three times with varying timestamps.
        let incoming = vec![
            make_hidden_entry(room_vk, peer, 500),
            make_hidden_entry(room_vk, peer, 2_000),
            make_hidden_entry(room_vk, peer, 1_000),
        ];
        let current = HashMap::new();
        let suppressed = HashSet::new();

        let (to_insert, _) = resolve_hidden_thread_hydration(incoming, &current, &suppressed);
        assert_eq!(
            to_insert.len(),
            1,
            "duplicate (room, peer) entries must collapse to one"
        );
        assert_eq!(
            to_insert[0].1.hidden_at_ts, 2_000,
            "the largest hidden_at_ts must win"
        );
    }

    /// Reverse ordering of the above: the largest cutoff arriving
    /// last must still win (and identical-cutoff entries must not
    /// produce a duplicate emit).
    #[test]
    fn resolve_hidden_thread_hydration_dedup_handles_reverse_and_ties() {
        let room_vk = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let incoming = vec![
            make_hidden_entry(room_vk, peer, 5_000),
            make_hidden_entry(room_vk, peer, 5_000), // tie
            make_hidden_entry(room_vk, peer, 100),   // older, must not overwrite
        ];
        let current = HashMap::new();
        let suppressed = HashSet::new();

        let (to_insert, _) = resolve_hidden_thread_hydration(incoming, &current, &suppressed);
        assert_eq!(to_insert.len(), 1);
        assert_eq!(to_insert[0].1.hidden_at_ts, 5_000);
    }

    // ===== should_unhide_for_inbound_dm (issue freenet/river#526) =====
    //
    // The inbound-sync paths in `room_synchronizer` used to call
    // `unhide_dm_thread` unconditionally for every DM that crossed the
    // merge dedupe. "Crossed the dedupe" means "was not in LOCAL state a
    // moment ago", which is a different question from "is new content":
    // `post_apply_cleanup`'s membership sweep removes DMs whose
    // counterparty is momentarily absent from `members`, peers re-offer
    // them, and they re-land. Every such re-landing destroyed the user's
    // archive — and `unhide_dm_thread` persists the removal, so the loss
    // survived a reload. These tests pin the replacement decision.

    /// A pair with no archive entry has nothing to revive. This is the
    /// load-bearing case for the full-state path: when `HIDDEN_DM_THREADS`
    /// has not hydrated from the delegate yet, EVERY pair looks like this,
    /// and the pre-merge DM snapshot is simultaneously empty (so every DM
    /// reads as newly landed). Returning false here is what stops a startup
    /// race from wiping every archive in the room.
    #[test]
    fn should_unhide_for_inbound_dm_is_false_when_not_archived() {
        assert!(!should_unhide_for_inbound_dm(None, 9_999, 1_000_000));
        assert!(!should_unhide_for_inbound_dm(None, 0, 1_000_000));
    }

    /// A DM strictly past the cutoff is a genuine revival.
    #[test]
    fn should_unhide_for_inbound_dm_is_true_past_cutoff() {
        assert!(should_unhide_for_inbound_dm(Some(1_000), 1_001, 1_000_000));
    }

    /// A DM at or below the cutoff is content the archive already covers.
    /// The `<=` half is the #526 fix: an old DM that was swept out of local
    /// state and re-offered by a peer arrives here with its ORIGINAL
    /// timestamp, which is at or below the cutoff `archive_row` recorded.
    #[test]
    fn should_unhide_for_inbound_dm_is_false_at_or_below_cutoff() {
        assert!(
            !should_unhide_for_inbound_dm(Some(1_000), 999, 1_000_000),
            "an older re-landed DM must not un-archive the thread"
        );
        assert!(
            !should_unhide_for_inbound_dm(Some(1_000), 1_000, 1_000_000),
            "a DM at exactly the cutoff is the newest INBOUND message that \
             existed when the user archived, so it must not revive the thread. \
             This is the accepted #267 residual: a genuinely new DM stamped in \
             the same second as the peer's previous one waits for the next \
             message."
        );
    }

    /// End-to-end shape of the #526 bug, driven through the same decision the
    /// sync path makes and applying its effect to a real map, so the "the
    /// archive survived" assertion can actually fail.
    ///
    /// Archive a thread holding DMs at ts=800 and ts=1000 (so the cutoff is
    /// 1000), then have the whole pair swept and re-offered — the sweep is
    /// all-or-nothing per pair, so BOTH re-land carrying original timestamps.
    #[test]
    fn relanded_old_dms_do_not_destroy_the_archive() {
        use crate::components::direct_messages::is_thread_hidden_for;
        let room = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let key = (room, peer);

        // `archive_row` records the thread's newest MESSAGE timestamp.
        let thread_ts = [800u64, 1_000u64];
        let cutoff = *thread_ts.iter().max().unwrap();

        let mut hidden: HashMap<(ed25519_dalek::VerifyingKey, MemberId), HiddenDmThreadEntry> =
            HashMap::new();
        hidden.insert(key, make_hidden_entry(room, peer, cutoff));

        // Replay the sync path's decision for each re-landed DM, applying the
        // real effect (entry removal) so a wrong decision is observable.
        for ts in thread_ts {
            if should_unhide_for_inbound_dm(hidden.get(&key).map(|e| e.hidden_at_ts), ts, 1_000_000)
            {
                hidden.remove(&key);
            }
        }

        assert!(
            hidden.contains_key(&key),
            "re-landed DMs must not drop the archive entry (#526) — this is \
             the assertion that fails if the gate is removed"
        );
        assert!(
            is_thread_hidden_for(&hidden, &room, peer, cutoff),
            "the thread must stay archived after the re-land (#526)"
        );

        // A genuinely new DM, sent after the archive click, still revives it.
        let new_dm_ts = cutoff + 1;
        if should_unhide_for_inbound_dm(
            hidden.get(&key).map(|e| e.hidden_at_ts),
            new_dm_ts,
            1_000_000,
        ) {
            hidden.remove(&key);
        }
        assert!(
            !hidden.contains_key(&key),
            "a genuinely new DM must still revive the thread (#267)"
        );
        assert!(!is_thread_hidden_for(&hidden, &room, peer, new_dm_ts));
    }

    /// Issue freenet/river#526 BLOCKING gap found in review: the wrapper's
    /// BODY is what both sync call sites actually invoke, so deleting the
    /// gate inside it re-opens #526 in full while every other test — which
    /// calls the pure helper directly — stays green.
    ///
    /// The wrapper reads a signal, so it cannot be unit-tested; this is a
    /// segment-bounded source pin over the production half of the file.
    #[test]
    fn gated_unhide_wrapper_consults_the_cutoff() {
        // NOTE: this file interleaves `#[cfg(test)]` modules with production
        // code (the first `mod tests {` is at ~line 640, the function under
        // test at ~4492), so the usual cut-at-`mod tests` trick would discard
        // the very thing being pinned. Instead the marker is assembled at
        // runtime — so it cannot match this test's own source — and the
        // segment is bounded at the next item, which keeps the assertion
        // literals below out of the searched region.
        let src: String = include_str!("chat_delegate.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let marker = format!("fn{}{}", "unhide_dm_thread_if_dm_is_newer", "(");
        let split_at = src
            .find(&marker)
            .expect("unhide_dm_thread_if_dm_is_newer must exist in this file");
        let rest = &src[split_at + marker.len()..];
        // Bound at the next item. NOT `"pubfn"`: the next item is
        // `pub async fn save_outbound_dms_to_delegate`, which strips to
        // `pubasyncfn` and would be skipped, silently widening the segment.
        let end = rest.find("///Coalescingstate").unwrap_or(rest.len());
        let seg = &rest[..end];

        assert!(
            seg.contains(&format!("if{}{}", "should_unhide_for_inbound_dm", "(")),
            "unhide_dm_thread_if_dm_is_newer must gate on \
             should_unhide_for_inbound_dm (#526). Without the gate both sync \
             paths unhide unconditionally again — including the full-state \
             path, where an empty pre-merge snapshot destroys every archive \
             in the room at once."
        );
        assert!(
            seg.contains("hidden.get(&(room_owner_vk,peer)).map(|e|e.hidden_at_ts)"),
            "the gate must be fed the pair's ACTUAL persisted cutoff (#526); \
             passing a freshly-read `now` would make every re-landed DM look \
             newer and silently re-regress."
        );
        assert!(
            seg.contains(&format!(
                "{}{}",
                "should_unhide_for_inbound_dm", "(cutoff,dm_timestamp,unix_now_secs())"
            )),
            "the gate must actually receive the read cutoff AND the DM's \
             timestamp. `should_unhide_for_inbound_dm(None, ts)` would satisfy \
             a looser pin while making the wrapper a permanent no-op."
        );
        assert!(
            seg.contains(&format!("{}{}", "unhide_dm_thread", "(room_owner_vk,peer)")),
            "the guarded branch must still CALL unhide_dm_thread - this is the \
             only reachable revival from either sync path, so deleting it kills \
             #267 revival entirely while the gate assertions above still pass."
        );
    }

    // ===== decide_hide_action + hide-unhide-rehide round-trip =====
    // Tests for the testing-reviewer's BLOCKING gap on PR #265: the
    // "click Hide again should re-hide, not no-op" path through
    // `hide_dm_thread` needs explicit regression coverage. We extract
    // the decision logic into `decide_hide_action` and test it
    // directly, then simulate the full hide → revive → re-hide
    // round-trip against a `HashMap` exactly the way `hide_dm_thread`
    // does at runtime.

    /// Baseline: no existing entry → `Insert` the incoming entry.
    #[test]
    fn decide_hide_action_no_existing_inserts() {
        let room = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let incoming = make_hidden_entry(room, peer, 1_000);
        match decide_hide_action(None, incoming.clone()) {
            HideAction::Insert(e) => assert_eq!(e, incoming),
            other => panic!("expected Insert, got {:?}", other),
        }
    }

    /// Existing entry's `hidden_at_ts == incoming` → `NoOp`. Avoids
    /// churning the delegate blob for an unchanged value.
    #[test]
    fn decide_hide_action_equal_existing_is_noop() {
        let room = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let existing = make_hidden_entry(room, peer, 1_000);
        let incoming = make_hidden_entry(room, peer, 1_000);
        assert_eq!(
            decide_hide_action(Some(&existing), incoming),
            HideAction::NoOp,
        );
    }

    /// Existing entry's `hidden_at_ts > incoming` → `NoOp`. The
    /// already-hidden state is at least as restrictive.
    #[test]
    fn decide_hide_action_newer_existing_is_noop() {
        let room = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let existing = make_hidden_entry(room, peer, 2_000);
        let incoming = make_hidden_entry(room, peer, 1_000);
        assert_eq!(
            decide_hide_action(Some(&existing), incoming),
            HideAction::NoOp,
        );
    }

    /// Existing entry's `hidden_at_ts < incoming` → `Insert` with the
    /// NEWER cutoff. This is the load-bearing branch the testing
    /// reviewer flagged: without it, a re-hide after a revive
    /// silently no-ops.
    #[test]
    fn decide_hide_action_older_existing_advances_cutoff() {
        let room = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let existing = make_hidden_entry(room, peer, 1_000);
        let incoming = make_hidden_entry(room, peer, 1_500);
        match decide_hide_action(Some(&existing), incoming.clone()) {
            HideAction::Insert(e) => assert_eq!(
                e.hidden_at_ts, 1_500,
                "re-hide must advance cutoff to incoming value"
            ),
            other => panic!("expected Insert, got {:?}", other),
        }
    }

    /// Round-trip test (testing-reviewer BLOCKING #2 on PR #265).
    ///
    /// Sequence the user-visible bug would manifest as:
    /// 1. User clicks Hide on a thread whose last message was at ts=1000.
    ///    `hide_dm_thread` writes entry { hidden_at_ts: 1000 }.
    /// 2. A new message arrives at ts=1500 → rail filter
    ///    (`filter_rail_entries`) sees `last_any_ts=1500 > 1000` and
    ///    revives the thread.
    /// 3. User clicks Hide AGAIN. `hide_dm_thread` is called with
    ///    `hidden_at_ts=1500`. The decision must `Insert(1500)` —
    ///    NOT `NoOp` — so the next render hides the thread.
    ///
    /// We simulate the HashMap mutation that `hide_dm_thread` does
    /// inside `HIDDEN_DM_THREADS.with_mut`, then call
    /// `filter_rail_entries` to confirm the rail-side observable
    /// state at each step.
    #[test]
    fn hide_unhide_rehide_round_trip() {
        use crate::components::direct_messages::is_thread_hidden_for;
        let room = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let key = (room, peer);

        // Step 1: hide at ts=1000.
        let mut hidden: HashMap<(ed25519_dalek::VerifyingKey, MemberId), HiddenDmThreadEntry> =
            HashMap::new();
        let incoming_1 = make_hidden_entry(room, peer, 1_000);
        let action_1 = decide_hide_action(hidden.get(&key), incoming_1.clone());
        match action_1 {
            HideAction::Insert(e) => {
                hidden.insert(key, e);
            }
            other => panic!("step 1 expected Insert, got {:?}", other),
        }
        // Confirm the thread is hidden when last_any_ts == cutoff.
        assert!(
            is_thread_hidden_for(&hidden, &room, peer, 1_000),
            "after step 1, thread at ts=1000 must be hidden"
        );

        // Step 2: message arrives at ts=1500. Filter view revives —
        // the map is unchanged, but the rail observable flips.
        assert!(
            !is_thread_hidden_for(&hidden, &room, peer, 1_500),
            "after step 2, thread at ts=1500 must revive (strict `>`)"
        );

        // Step 3: user clicks Hide AGAIN with the now-latest ts=1500.
        // This is the regression-pin: decide_hide_action MUST return
        // Insert (not NoOp), because existing.hidden_at_ts (1000) is
        // strictly less than incoming.hidden_at_ts (1500).
        let incoming_2 = make_hidden_entry(room, peer, 1_500);
        let action_2 = decide_hide_action(hidden.get(&key), incoming_2.clone());
        match action_2 {
            HideAction::Insert(e) => {
                assert_eq!(
                    e.hidden_at_ts, 1_500,
                    "re-hide must advance the cutoff to 1500"
                );
                hidden.insert(key, e);
            }
            HideAction::NoOp => panic!(
                "REGRESSION: re-hide after revival no-op'd — cutoff stuck at 1000, \
                 next render would surface the thread again"
            ),
        }

        // Final: thread must be hidden at ts=1500 (the new cutoff).
        assert!(
            is_thread_hidden_for(&hidden, &room, peer, 1_500),
            "after step 3, thread at ts=1500 must be hidden under new cutoff"
        );
    }

    /// freenet/river#414 (Codex round-6 P2-3; IDENTITY-based since round-9 P2):
    /// an identity overwrite records a per-room DM-prune tombstone keyed to the
    /// NEW identity's `MemberId`. A late DM-load response drops any entry whose
    /// `sender` is NOT the new identity — independent of the entry's timestamp, so
    /// a device clock skew / FUTURE-DATED old-identity entry can no longer slip
    /// through (the round-8 wall-clock cutoff bug). Hidden (archive) entries carry
    /// no identity, so they are dropped at the room level.
    #[test]
    fn dm_prune_tombstone_suppresses_replaced_identity_regardless_of_timestamp() {
        reset_dm_prune_tombstones();
        let room = sk(41).verifying_key();
        let other_room = sk(42).verifying_key();
        let new_id = MemberId(FastHash(1));
        let old_id = MemberId(FastHash(2));

        // No tombstone → nothing suppressed (outbound or hidden).
        assert!(dm_prune_tombstone_for(&room).is_none());
        assert!(!dm_prune_suppresses_outbound(
            dm_prune_tombstone_for(&room),
            old_id
        ));
        assert!(!dm_prune_suppresses_hidden(dm_prune_tombstone_for(&room)));

        // Overwrite to `new_id`.
        record_dm_prune_tombstone(room, new_id);
        assert_eq!(dm_prune_tombstone_for(&room), Some(new_id));

        // An OLD-identity outbound entry is dropped; the NEW identity's is kept —
        // regardless of timestamp (the future-dated old-identity case the
        // wall-clock cutoff missed).
        assert!(dm_prune_suppresses_outbound(
            dm_prune_tombstone_for(&room),
            old_id
        ));
        assert!(!dm_prune_suppresses_outbound(
            dm_prune_tombstone_for(&room),
            new_id
        ));

        // Hidden entries (no identity) are dropped at the room level for a pruned
        // room, and kept for an un-pruned one.
        assert!(dm_prune_suppresses_hidden(dm_prune_tombstone_for(&room)));
        assert!(!dm_prune_suppresses_hidden(dm_prune_tombstone_for(
            &other_room
        )));
        assert!(!dm_prune_suppresses_outbound(
            dm_prune_tombstone_for(&other_room),
            old_id
        ));

        // A second overwrite updates the tombstone to the newest identity.
        let newest_id = MemberId(FastHash(3));
        record_dm_prune_tombstone(room, newest_id);
        assert_eq!(dm_prune_tombstone_for(&room), Some(newest_id));
        assert!(dm_prune_suppresses_outbound(
            dm_prune_tombstone_for(&room),
            new_id
        ));
        assert!(!dm_prune_suppresses_outbound(
            dm_prune_tombstone_for(&room),
            newest_id
        ));

        reset_dm_prune_tombstones();
    }

    /// freenet/river#414 (Codex round-11 P2): the OUTBOUND prune is DURABLE across
    /// reload. Simulates a reload: the in-memory tombstone is EMPTY, but the room's
    /// persisted current identity (from `ROOMS`, modelled here as the resolver's
    /// second argument) still drives suppression. `resolve_dm_keep_identity`
    /// prefers the in-session tombstone, else falls back to the durable identity —
    /// so the replaced identity's cached plaintext is dropped next session even
    /// though nothing sanitized the store in the overwrite session.
    #[test]
    fn outbound_prune_is_durable_via_room_identity() {
        let new_id = MemberId(FastHash(10));
        let old_id = MemberId(FastHash(11));
        assert_ne!(new_id, old_id);

        // Fresh session after overwrite+reload: no in-memory tombstone, but ROOMS
        // holds the NEW identity as the room's current `self_sk`.
        let keep = resolve_dm_keep_identity(None, Some(new_id));
        assert_eq!(
            keep,
            Some(new_id),
            "durable identity is used when no tombstone"
        );
        // The replaced identity's cached entry is STILL dropped after reload…
        assert!(dm_prune_suppresses_outbound(keep, old_id));
        // …and the new identity's entries survive.
        assert!(!dm_prune_suppresses_outbound(keep, new_id));

        // The in-session tombstone takes precedence over the durable identity.
        let session_id = MemberId(FastHash(12));
        assert_eq!(
            resolve_dm_keep_identity(Some(session_id), Some(new_id)),
            Some(session_id)
        );

        // A normal (never-loaded, no-identity) room suppresses nothing.
        assert!(!dm_prune_suppresses_outbound(
            resolve_dm_keep_identity(None, None),
            old_id
        ));
    }

    /// freenet/river#1219: the interrupted-migration recovery re-run does not
    /// announce `Migrating` for its own attempt, and the mark stays with that
    /// attempt: the next one (a reconnect or Retry, which may run a real
    /// first-load migration) announces it again.
    #[test]
    fn recovery_sweep_does_not_announce_migrating() {
        // No recovery yet this session: every attempt may announce.
        assert!(migration_may_announce_migrating_core(0, 0));
        assert!(migration_may_announce_migrating_core(0, 5));
        // Attempt 5 is the recovery re-run.
        let latch = 6u64;
        assert!(!migration_may_announce_migrating_core(latch, 5));
        assert!(migration_may_announce_migrating_core(latch, 6));
        assert!(migration_may_announce_migrating_core(latch, 4));
        // The latch is wider than the attempt, so the last attempt number does
        // not alias "no recovery".
        assert!(migration_may_announce_migrating_core(0, u32::MAX));
        assert!(!migration_may_announce_migrating_core(
            u64::from(u32::MAX) + 1,
            u32::MAX
        ));

        // Through the real latch. Attempt numbers far from the ones other
        // tests' load attempts reach, since the statics are process-wide.
        mark_recovery_sweep(0x7000_0001);
        assert!(!migration_may_announce_migrating(0x7000_0001));
        assert!(migration_may_announce_migrating(0x7000_0002));
    }

    /// freenet/river#414 (Codex round-9 P1), #763: the identity-import gate
    /// treats an in-flight load worker (`PENDING_LOADS != 0`) AND a migration
    /// journal that is not open as "recovery in progress", so an import can't
    /// be decided while a recovery may still be restoring rooms.
    #[test]
    fn rooms_recovery_in_progress_tracks_pending_loads_and_the_journal() {
        use crate::components::app::freenet_api::migration_journal::ImportGate;
        assert!(!recovery_in_progress(ImportGate::Open, 0));
        assert!(
            recovery_in_progress(ImportGate::Open, 1),
            "an in-flight load worker must gate imports (recovery/load pending)"
        );
        assert!(
            recovery_in_progress(ImportGate::Pending, 0),
            "a journal not read yet, or a walk running, must gate imports"
        );
        assert!(
            recovery_in_progress(ImportGate::Blocked, 0),
            "an interrupted import must gate imports"
        );
    }

    /// freenet/river#414 (Codex round-8 P1): when a late DM-load response is
    /// filtered by the prune tombstone, the sanitized store must be PERSISTED
    /// back to the delegate — otherwise the in-memory filter is undone on the
    /// next reload (the tombstone is session-only). Source-grep pin that both
    /// hydration paths persist on suppression (the delegate save needs a runtime,
    /// so the behaviour itself isn't unit-testable here).
    #[test]
    fn late_dm_hydration_persists_sanitized_store() {
        // The needle is assembled at runtime so this test's own source does NOT
        // contain the contiguous call string (else it would self-match). Count
        // the CALL form (name + `();`); the fn def uses `() {`, so it isn't
        // counted. Two calls = one in hydrate_outbound_dms_cache, one in
        // hydrate_hidden_dm_threads.
        let src = include_str!("chat_delegate.rs");
        let needle = format!(
            "{}{}",
            "persist_sanitized_dm_store_after_tombstone_filter", "();"
        );
        assert_eq!(
            src.matches(&needle).count(),
            2,
            "both hydrate_outbound_dms_cache and hydrate_hidden_dm_threads must \
             persist the sanitized store when a tombstone filters a late entry"
        );
    }

    // ===== A save before hydration must not truncate the delegate blob
    // (freenet/river#530) =====
    //
    // `do_save_outbound_dms_to_delegate` snapshots and fully overwrites the
    // `OutboundDmStore` blob. Before the CURRENT delegate's
    // `OUTBOUND_DMS_STORAGE_KEY` `GetResponse` lands, `OUTBOUND_DMS` /
    // `HIDDEN_DM_THREADS` haven't merged whatever is already on disk, so a
    // save that races ahead of hydration would persist a truncated view and
    // permanently destroy every entry the in-memory signals don't know about
    // yet. `save_outbound_dms_to_delegate` now WAITS for
    // `OUTBOUND_DMS_HYDRATED` (bounded, so a lost `GetResponse` can't hang
    // forever) before reading the signals, so `Ok(())` always means the
    // write was actually attempted — never a silent, unwritten success. That
    // matters beyond user-triggered saves: `LiveImportSeam::flush` (in
    // `freenet_api/delegate_migration.rs`) treats `Ok` from this function as
    // proof of durability before sealing a predecessor as migrated (code-first
    // review on PR #670) — an early no-op `Ok` there would have reproduced
    // exactly the "sealed Done over data never saved" bug that file's own
    // `merge_outbound_dms` comment (lines ~816-837) was written to prevent.

    /// Serializes the tests below that mutate the process-global
    /// `OUTBOUND_DMS_HYDRATED` static, mirroring `DEDUP_TEST_LOCK`'s
    /// rationale.
    static OUTBOUND_DMS_HYDRATION_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Already-set fast path: returns hydrated without waiting for a poll.
    #[test]
    fn await_flag_with_bound_returns_immediately_when_already_set() {
        static FLAG: AtomicBool = AtomicBool::new(true);
        static REQUEST: AtomicU32 = AtomicU32::new(1);
        let (mut pool, done, _tick) = drive_hydration_wait(&FLAG, &REQUEST, 1);
        pool.run_until_stalled();
        assert_eq!(
            done.get(),
            Some(true),
            "an already-set flag must not wait a single poll"
        );
    }

    /// If the flag flips mid-wait, the wait returns on the next poll rather
    /// than sitting out the rest of its budget.
    #[test]
    fn await_flag_with_bound_returns_once_flag_set_mid_wait() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        static REQUEST: AtomicU32 = AtomicU32::new(1);
        let (mut pool, done, tick) = drive_hydration_wait(&FLAG, &REQUEST, 100);
        tick(2);
        pool.run_until_stalled();
        assert_eq!(done.get(), None);
        FLAG.store(true, Ordering::SeqCst);
        tick(1);
        pool.run_until_stalled();
        assert_eq!(
            done.get(),
            Some(true),
            "must return on the first poll after the flag flips"
        );
    }

    /// A flag that never flips must still return, reporting not hydrated, once
    /// `max_polls` is exhausted: the whole point of bounding the wait.
    #[test]
    fn await_flag_with_bound_gives_up_after_max_polls_when_never_set() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        static REQUEST: AtomicU32 = AtomicU32::new(1);
        let (mut pool, done, tick) = drive_hydration_wait(&FLAG, &REQUEST, 3);
        tick(2);
        pool.run_until_stalled();
        assert_eq!(done.get(), None);
        tick(1);
        pool.run_until_stalled();
        assert_eq!(done.get(), Some(false));
    }

    /// Round-2 review of #710: a save that gave up on hydration wrote a store
    /// lacking what is on disk; when the late `GetResponse` merges the full
    /// data, exactly one catch-up save must follow.
    #[test]
    fn hydration_after_a_timed_out_save_schedules_one_catch_up_save() {
        let saved_before = AtomicBool::new(false);

        record_hydration_wait_outcome(true, &saved_before);
        assert!(
            !take_catch_up_save(&saved_before),
            "a hydrated save needs no catch-up"
        );

        record_hydration_wait_outcome(false, &saved_before);
        record_hydration_wait_outcome(false, &saved_before);
        assert!(take_catch_up_save(&saved_before));
        assert!(
            !take_catch_up_save(&saved_before),
            "one catch-up per episode"
        );

        // Wiring: the save's wait records the outcome, and hydration runs the
        // catch-up save.
        let production = chat_delegate_production();
        let wait = fn_body(&production, "async fn await_outbound_dms_hydration() {");
        assert!(wait.contains(
            "record_hydration_wait_outcome(hydrated, &OUTBOUND_DMS_SAVED_BEFORE_HYDRATION);"
        ));
        let mark = fn_body(&production, "pub(crate) fn mark_outbound_dms_hydrated() {");
        let take = mark
            .find("if take_catch_up_save(&OUTBOUND_DMS_SAVED_BEFORE_HYDRATION) {")
            .expect("hydration must check for a pending catch-up save");
        assert!(
            mark.get(take..)
                .unwrap()
                .contains("save_outbound_dms_to_delegate().await"),
            "the catch-up must actually save"
        );
        let latch = mark
            .find("OUTBOUND_DMS_HYDRATED.store(true")
            .expect("the latch must be set");
        assert!(
            latch < take,
            "set the latch first, so the catch-up save does not wait"
        );
    }

    /// freenet/river#709 review: the bound must not run down before the DM
    /// `GetRequest` is sent. Since #709 that request waits for the register
    /// reply, so a bound counted from save time could expire first and let the
    /// save overwrite the stored blob with a truncated one.
    #[test]
    fn await_flag_with_bound_does_not_expire_before_the_request_is_sent() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        static REQUEST: AtomicU32 = AtomicU32::new(0);
        let (mut pool, done, tick) = drive_hydration_wait(&FLAG, &REQUEST, 3);

        tick(50);
        pool.run_until_stalled();
        assert!(
            done.get().is_none(),
            "the wait gave up before the hydration request was sent"
        );

        REQUEST.store(1, Ordering::SeqCst);
        tick(3);
        pool.run_until_stalled();
        assert!(
            done.get() == Some(false),
            "once requested, the bound applies"
        );
        assert!(!FLAG.load(Ordering::SeqCst));
    }

    /// Runs `await_flag_with_polls` on a `LocalPool`, with each poll waiting
    /// for one tick from the returned sender, so the tests count polls rather
    /// than milliseconds.
    fn drive_hydration_wait(
        flag: &'static AtomicBool,
        request: &'static AtomicU32,
        max_polls: u32,
    ) -> (
        futures::executor::LocalPool,
        std::rc::Rc<std::cell::Cell<Option<bool>>>,
        impl Fn(usize),
    ) {
        use futures::task::LocalSpawnExt;
        use futures::StreamExt;
        let (tx, rx) = futures::channel::mpsc::unbounded::<()>();
        let rx = std::rc::Rc::new(std::cell::RefCell::new(rx));
        let done = std::rc::Rc::new(std::cell::Cell::new(None));
        let pool = futures::executor::LocalPool::new();
        let done_in_task = done.clone();
        pool.spawner()
            .spawn_local(async move {
                let hydrated = await_flag_with_polls(flag, request, max_polls, || {
                    let rx = rx.clone();
                    async move {
                        futures::future::poll_fn(|cx| rx.borrow_mut().poll_next_unpin(cx)).await;
                    }
                })
                .await;
                done_in_task.set(Some(hydrated));
            })
            .unwrap();
        let tick = move |n: usize| {
            for _ in 0..n {
                tx.unbounded_send(()).unwrap();
            }
        };
        (pool, done, tick)
    }

    /// A request sent on a connection that then dropped must not use up the
    /// bound while the next setup pass waits for its register reply: the pass
    /// resets the request to 0, and a new request restarts the count.
    #[test]
    fn await_flag_with_bound_restarts_for_a_new_request() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        static REQUEST: AtomicU32 = AtomicU32::new(1);
        let (mut pool, done, tick) = drive_hydration_wait(&FLAG, &REQUEST, 12);

        // Request 1 uses most of its budget.
        tick(8);
        pool.run_until_stalled();
        assert!(done.get().is_none());

        // A reconnect's setup pass resets it: no bound runs.
        REQUEST.store(0, Ordering::SeqCst);
        tick(50);
        pool.run_until_stalled();
        assert!(
            done.get().is_none(),
            "no bound may run while no request is out"
        );

        // Request 2 gets the full 12 polls, not the 4 request 1 left.
        REQUEST.store(2, Ordering::SeqCst);
        tick(11);
        pool.run_until_stalled();
        assert!(
            done.get().is_none(),
            "request 2 must get the full budget, not what request 1 left"
        );
        tick(1);
        pool.run_until_stalled();
        assert!(
            done.get() == Some(false),
            "request 2's budget still bounds the wait"
        );
    }

    /// The DM `GetRequest` sender is what starts the bound.
    #[test]
    fn outbound_dms_request_send_starts_the_hydration_bound() {
        let production = chat_delegate_production();
        let body = fn_body(
            &production,
            "async fn fire_load_outbound_dms_request(attempt: u32) {",
        );
        let ok_arm = body
            .find("Ok(_) => {")
            .expect("the send's Ok arm must exist");
        let err_arm = body
            .find("Err(e) =>")
            .expect("the send's Err arm must exist");
        assert!(
            body.get(ok_arm..err_arm)
                .unwrap()
                .contains("note_outbound_dms_hydration_requested();"),
            "a sent DM GetRequest must start the hydration bound"
        );
        assert!(
            !body.contains("LOAD_ATTEMPT_GEN"),
            "the attempt must come from the waiter's gated pass, not be re-read here"
        );
        let ok_text = body.get(ok_arm..err_arm).unwrap();
        assert!(
            ok_text
                .find("if load_attempt_is_current(attempt) {")
                .unwrap()
                < ok_text
                    .find("note_outbound_dms_hydration_requested();")
                    .unwrap(),
            "a pass superseded during the send must not start the new pass's bound"
        );
        assert!(
            fn_body(&production, "async fn await_outbound_dms_hydration() {")
                .contains("&OUTBOUND_DMS_HYDRATION_REQUEST,"),
            "the save's hydration wait must count its bound from the request"
        );
        let setup = fn_body(&production, "async fn set_up_chat_delegate_with(");
        let reset = setup
            .find("reset_outbound_dms_hydration_request();")
            .expect("each setup pass must reset the DM request timing");
        assert!(
            reset < setup.find("register_then_load(").unwrap()
                && reset < setup.find("fire_list_rooms_request(").unwrap(),
            "each setup pass must stop timing an earlier pass's DM request"
        );
    }

    /// `mark_outbound_dms_hydrated` sets the latch.
    #[test]
    fn mark_outbound_dms_hydrated_sets_the_latch() {
        let _guard = OUTBOUND_DMS_HYDRATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_outbound_dms_hydration_state_for_test();

        mark_outbound_dms_hydrated();
        assert!(OUTBOUND_DMS_HYDRATED.load(Ordering::SeqCst));

        reset_outbound_dms_hydration_state_for_test();
    }

    /// Source-order pin: `save_outbound_dms_to_delegate` must (a) have NO
    /// early-return shortcut — `Ok(())` must always mean the write was
    /// attempted, never a silent no-op — and (b) await hydration BEFORE
    /// calling `coalesce_save`, the real write path. (The end-to-end
    /// behavior isn't unit-testable off-WASM: `do_save_outbound_dms_to_delegate`
    /// reads `OUTBOUND_DMS`/`HIDDEN_DM_THREADS` `GlobalSignal`s, which panic
    /// with "Must be called from inside a Dioxus runtime" outside one — see
    /// the `WEB_API` unit-testability note elsewhere in this file for the
    /// same limitation on the network side.)
    #[test]
    fn outbound_dms_save_awaits_hydration_unconditionally_before_coalescing() {
        let src = include_str!("chat_delegate.rs");
        // The needle is assembled at runtime so this test's own source does
        // NOT contain the contiguous signature string (else `find` would
        // match this test's own needle literal, being earlier in the file,
        // instead of the real function — see `late_dm_hydration_persists_sanitized_store`
        // for the same pattern).
        let signature = format!(
            "pub async fn {}() -> Result<(), String> {{",
            "save_outbound_dms_to_delegate"
        );
        let fn_start = src
            .find(&signature)
            .expect("save_outbound_dms_to_delegate must exist");
        let after = &src[fn_start..];
        // The function body is short; its closing brace is the first
        // column-0 `}` after the opening one.
        let fn_end = after
            .find("\n}\n")
            .map(|i| i + "\n}\n".len())
            .expect("function must have a closing brace");
        let body = &after[..fn_end];
        // A blacklist approach (banning `return Ok`, then `if `) was tried
        // across rounds 1-2 and each version was defeated by a shape it
        // didn't anticipate — round 2's `!body.contains("if ")` still lets a
        // `match` arm skip the real write with no `if` and no `return`
        // anywhere (testing-review, round 3):
        //
        //   match cond {
        //       true => Ok(()),
        //       false => coalesce_save(&OUTBOUND_DMS_SAVE_STATE, "Outbound-Dms", do_save_outbound_dms_to_delegate).await,
        //   }
        //
        // Blacklisting keywords is an open-ended arms race. Whitelist
        // instead: normalize whitespace and require the body be BYTE-EQUAL
        // to the one known-correct unconditional shape. Any control-flow
        // construct at all — `if`, `match`, `?`, a second `return` — changes
        // the normalized text and fails the comparison, regardless of what
        // form it takes.
        let normalized_body: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let expected_body = format!(
            "{} {{ {}().await; coalesce_save( &OUTBOUND_DMS_SAVE_STATE, \"Outbound-DMs\", {}, ) .await }}",
            signature.trim_end_matches(" {"),
            "await_outbound_dms_hydration",
            "do_save_outbound_dms_to_delegate",
        );
        assert_eq!(
            normalized_body, expected_body,
            "save_outbound_dms_to_delegate must be EXACTLY the two-statement \
             unconditional sequence \"await hydration, then always save\" — \
             any other shape (a conditional, an early return, a `?`, a \
             `match`) can skip the real write on some path, reintroducing \
             the LiveImportSeam::flush durability bug this PR's redesign \
             closes (freenet/river#530). If this function's SHAPE \
             legitimately needs to change, update `expected_body` here \
             deliberately — don't just relax the check."
        );
    }

    // ===== Outbound DM revives hidden thread (Codex P1 fix) =====
    // The testing-reviewer's BLOCKING #3 on PR #265. The "explicit
    // unhide on outbound" path lives in `dm_thread_modal::do_send` /
    // `unhide_dm_thread`. Its pure-function effect is "remove the
    // entry from the map." We expose that effect through a tiny pure
    // helper so the user-visible invariant — *after a successful
    // outbound send, the (room, peer) pair must NOT remain in
    // HIDDEN_DM_THREADS* — has a regression-pin.

    /// Simulate the in-memory effect of [`unhide_dm_thread`] (the
    /// `HIDDEN_DM_THREADS.with_mut(|h| h.remove(...))` line). Returns
    /// the map after the removal. Exists purely for unit-testing the
    /// Codex P1 invariant on PR #265.
    fn process_outbound_send_for_hidden(
        mut hidden: HashMap<(ed25519_dalek::VerifyingKey, MemberId), HiddenDmThreadEntry>,
        room: ed25519_dalek::VerifyingKey,
        peer: MemberId,
    ) -> HashMap<(ed25519_dalek::VerifyingKey, MemberId), HiddenDmThreadEntry> {
        hidden.remove(&(room, peer));
        hidden
    }

    /// Codex P1 invariant: starting from a hidden entry for
    /// `(room, peer)`, after the outbound-send code path runs, the
    /// entry MUST be gone. Closes the "both `unix_now()` calls land
    /// in the same second → re-hides the thread right after the user
    /// sent a message" race.
    #[test]
    fn outbound_send_clears_hidden_entry_for_pair() {
        let room = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        let mut hidden = HashMap::new();
        hidden.insert((room, peer), make_hidden_entry(room, peer, 1_000));
        assert_eq!(hidden.len(), 1, "precondition: (room, peer) is hidden");

        let after = process_outbound_send_for_hidden(hidden, room, peer);
        assert!(
            after.is_empty(),
            "after outbound send, (room, peer) must be unhidden"
        );
        assert!(
            !after.contains_key(&(room, peer)),
            "explicit (room, peer) key must be absent post-send"
        );
    }

    /// Scope check on the outbound-revive path: an outbound send to
    /// peer X MUST NOT unhide a different peer Y in the same room
    /// (nor the same peer X in a different room — same-shape lookup
    /// tuple as `filter_rail_entries`'s scope test).
    #[test]
    fn outbound_send_unhide_is_scoped_per_room_and_peer() {
        let room_a = sk(1).verifying_key();
        let room_b = sk(2).verifying_key();
        let peer_x = MemberId(FastHash(11));
        let peer_y = MemberId(FastHash(22));

        let mut hidden = HashMap::new();
        hidden.insert((room_a, peer_x), make_hidden_entry(room_a, peer_x, 1_000));
        hidden.insert((room_a, peer_y), make_hidden_entry(room_a, peer_y, 1_000));
        hidden.insert((room_b, peer_x), make_hidden_entry(room_b, peer_x, 1_000));

        // User sends an outbound DM to peer_x in room_a.
        let after = process_outbound_send_for_hidden(hidden, room_a, peer_x);

        assert!(
            !after.contains_key(&(room_a, peer_x)),
            "outbound to (room_a, peer_x) must unhide that pair"
        );
        assert!(
            after.contains_key(&(room_a, peer_y)),
            "outbound to peer_x must NOT affect peer_y in same room"
        );
        assert!(
            after.contains_key(&(room_b, peer_x)),
            "outbound to peer_x in room_a must NOT affect peer_x in room_b"
        );
    }

    /// Idempotency: calling the outbound-unhide on a pair that was
    /// not hidden is a no-op (matches `unhide_dm_thread`'s
    /// "idempotent: no-op when no entry exists" contract). Pins that
    /// `do_send`'s unconditional `unhide_dm_thread` call is safe
    /// regardless of whether the user previously hid the thread.
    #[test]
    fn outbound_send_unhide_is_idempotent() {
        let room = sk(1).verifying_key();
        let peer = MemberId(FastHash(11));
        // Hidden map containing only an unrelated entry.
        let other_peer = MemberId(FastHash(22));
        let mut hidden = HashMap::new();
        hidden.insert(
            (room, other_peer),
            make_hidden_entry(room, other_peer, 1_000),
        );

        let after = process_outbound_send_for_hidden(hidden.clone(), room, peer);
        assert_eq!(
            after, hidden,
            "outbound unhide on a not-hidden pair must be a no-op"
        );
    }

    // ===== ENSURE_SUBSCRIPTION_SENT dedup-on-failure tests (Bug #6) =====
    //
    // Serializes the tests below that mutate the process-global
    // `ENSURE_SUBSCRIPTION_SENT` static. Each starts with
    // `reset_ensure_subscription_dedup()`, which clears the WHOLE set — so
    // without serialization a parallel test's reset wipes another test's
    // entries mid-run, a shared-mutable-state flake. `into_inner()` recovers
    // a poisoned lock so one failing test doesn't cascade-fail the rest.
    static DEDUP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    //
    // These tests pin the contract that the per-session dedup must NOT
    // hold across a failed `EnsureRoomSubscription`. Before the Bug #6
    // fix, the dedup map was populated up-front and never cleared, so a
    // single transient failure (transport error, signing-key-not-on-file
    // race after a delegate-WASM migration) permanently disabled
    // delegate-side rotation for the affected room until the user
    // refreshed.
    //
    // The tests exercise `clear_ensure_subscription_sent` against the
    // module's `ENSURE_SUBSCRIPTION_SENT` static directly rather than
    // calling `ensure_room_subscription_once` end-to-end — the latter
    // depends on `WEB_API`, which requires WASM/browser plumbing to
    // instantiate. The dedup logic is the only piece that needed
    // changing for Bug #6 and is fully exercised here.

    /// Mirror `ensure_room_subscription_once`'s dedup-claim: claim the slot
    /// for `vk` under `request_id`, returning `true` iff it was newly claimed
    /// (vacant before). A second claim for an occupied slot returns `false`
    /// (the `Ok(false)` dedup hit). Kept in lockstep with the production
    /// `contains_key` + `insert` sequence so the tests model real behaviour.
    fn try_claim_dedup(vk: RoomKey, request_id: RequestId) -> bool {
        let mut sent = ENSURE_SUBSCRIPTION_SENT.lock().unwrap();
        if sent.contains_key(&vk) {
            return false;
        }
        sent.insert(vk, request_id);
        true
    }

    /// Baseline: claiming a new VK returns true, and a second claim of
    /// the same VK in the same "session" returns false (dedup hit). This
    /// is the property `ensure_room_subscription_once` relies on for its
    /// `Ok(false)` no-op return.
    #[test]
    fn ensure_subscription_dedup_blocks_second_call() {
        let _dedup_guard = DEDUP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_ensure_subscription_dedup();
        let vk = sk(7).verifying_key().to_bytes();

        let inserted_first = try_claim_dedup(vk, 1);
        let inserted_second = try_claim_dedup(vk, 2);
        assert!(inserted_first, "first claim must succeed");
        assert!(!inserted_second, "second claim must be a dedup hit");
    }

    /// Bug #6 regression: after `clear_ensure_subscription_sent` runs,
    /// a subsequent claim MUST succeed. Without this property the
    /// owner's delegate stayed permanently unsubscribed on every cold
    /// load that lost the signing-key/EnsureRoomSubscription race.
    #[test]
    fn ensure_subscription_dedup_cleared_after_failure_allows_retry() {
        let _dedup_guard = DEDUP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_ensure_subscription_dedup();
        let vk = sk(8).verifying_key().to_bytes();

        // First "send" — claims the dedup slot under request_id 1.
        assert!(try_claim_dedup(vk, 1), "first claim must succeed");

        // Simulate the failure path in `ensure_room_subscription_once`:
        // delegate rejected (or transport failed) → clear the dedup so a
        // future call can retry. The clearer owns the slot (request_id 1).
        clear_ensure_subscription_sent(&vk, 1);

        // Retry — must be allowed.
        assert!(
            try_claim_dedup(vk, 2),
            "after clear_ensure_subscription_sent the same VK must be claimable again \
             (Bug #6 regression — the owner's delegate stayed unsubscribed on \
             EnsureRoomSubscription failure because the dedup was never cleared)"
        );
    }

    /// Clearing dedup is scoped to the supplied VK — unrelated entries
    /// must NOT be cleared. Pins that a single room's retry doesn't
    /// silently re-enable retries for every other room in the session.
    #[test]
    fn clear_ensure_subscription_sent_is_scoped_to_supplied_vk() {
        let _dedup_guard = DEDUP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_ensure_subscription_dedup();
        let vk_a = sk(9).verifying_key().to_bytes();
        let vk_b = sk(10).verifying_key().to_bytes();

        assert!(try_claim_dedup(vk_a, 1));
        assert!(try_claim_dedup(vk_b, 2));

        clear_ensure_subscription_sent(&vk_a, 1);

        // vk_b must still be marked as sent — clear was scoped to vk_a.
        assert!(
            !try_claim_dedup(vk_b, 3),
            "clearing one VK must not clear an unrelated VK's dedup entry"
        );

        // And vk_a must now be claimable again.
        assert!(try_claim_dedup(vk_a, 4), "cleared VK must be re-claimable");
    }

    /// codex PR #364 finding: the failure-path clear is epoch-aware — a slow
    /// in-flight call that loses the slot to a newer call (after a reconnect
    /// dedup-reset re-armed it) must NOT erase the newer call's success
    /// marker when it finally times out. Models the exact ordering:
    /// claim(req 1) → reset (reconnect) → claim(req 2, the new successful
    /// call) → req 1's late failure clear must be a no-op, leaving req 2's
    /// marker intact so later reloads stay deduped.
    #[test]
    fn clear_ensure_subscription_sent_is_epoch_scoped() {
        let _dedup_guard = DEDUP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_ensure_subscription_dedup();
        let vk = sk(14).verifying_key().to_bytes();

        // Call A claims the slot under request_id 1, then a reconnect resets
        // the whole map, and call B re-claims under request_id 2 and succeeds.
        assert!(try_claim_dedup(vk, 1), "call A claims the slot");
        reset_ensure_subscription_dedup();
        assert!(
            try_claim_dedup(vk, 2),
            "call B re-claims after reconnect reset"
        );

        // Call A's stale failure path now fires — it must NOT remove call B's
        // marker, because A no longer owns the slot.
        clear_ensure_subscription_sent(&vk, 1);

        assert!(
            !try_claim_dedup(vk, 3),
            "a stale loser's clear must not erase the newer call's success marker — \
             otherwise later reloads reissue redundant EnsureRoomSubscription calls"
        );
    }

    /// freenet/river#277 regression: the reconnect path clears the WHOLE dedup
    /// set (via `reset_ensure_subscription_dedup` in the `Connect` handler),
    /// so on reconnect the load-rooms pass re-fires `ensure_room_subscription_once`
    /// for an already-subscribed room. Models the bug exactly: a room marked
    /// "sent" before a transport blip would otherwise stay a dedup hit forever
    /// and the delegate would never re-subscribe after the underlying node-level
    /// subscription died with the WebSocket.
    ///
    /// The two halves are the heart of the fix:
    ///  - WITHOUT the reconnect clear, the key stays a dedup hit on reconnect →
    ///    `ensure_room_subscription_once` returns `Ok(false)` → the delegate is
    ///    never re-subscribed (the #277 symptom).
    ///  - WITH the clear, the same key is re-insertable → the reconnect's pass
    ///    re-fires the subscription.
    #[test]
    fn ensure_subscription_dedup_reset_on_reconnect_allows_resubscribe() {
        let _dedup_guard = DEDUP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_ensure_subscription_dedup();
        let vk = sk(13).verifying_key().to_bytes();

        // First connection: the room subscribed successfully, so the key is
        // recorded in the per-session dedup map and stays there.
        assert!(
            try_claim_dedup(vk, 1),
            "first subscribe claims the dedup slot"
        );

        // Control: a reconnect WITHOUT the clear sees the key still present →
        // dedup hit → no re-subscribe (this is the #277 bug).
        assert!(
            !try_claim_dedup(vk, 2),
            "without the reconnect clear the key stays a dedup hit — the \
             delegate would never re-subscribe after a transport blip (#277)"
        );

        // The Connect handler clears the whole map before the load-rooms pass...
        reset_ensure_subscription_dedup();

        // ...so the reconnect's load-rooms pass re-fires the subscription.
        assert!(
            try_claim_dedup(vk, 3),
            "after reset_ensure_subscription_dedup (on reconnect) the room \
             must be re-subscribable"
        );
    }

    /// Pins the wiring on BOTH reconnect/wake entry points that re-subscribe
    /// (freenet/river#277). The two distinct paths a wake/reconnect can take:
    ///  - `Connect` (real transport drop, or PageBecameVisible finding the
    ///    connection dead) — re-arms then loads rooms.
    ///  - `RefreshAllRooms` (PageBecameVisible with an apparently-live
    ///    connection) — does NOT route through Connect, so it re-arms + loads
    ///    rooms itself; the node-side subscription may have died while
    ///    suspended even though SYNC_STATUS still says Connected.
    ///
    /// Each arm MUST call `reset_ensure_subscription_dedup()` BEFORE
    /// `set_up_chat_delegate()` (the load-rooms pass) — a clear that ran AFTER
    /// would re-arm too late to affect that pass, re-introducing the bug. If a
    /// future refactor drops either call or reorders it, the #277 fix silently
    /// regresses with no behavioural unit test failing — so we assert the
    /// source links directly, the same shape as `rejoin_flag_wiring_pinned`.
    #[test]
    fn reconnect_resets_ensure_subscription_dedup_before_load_rooms_wiring_pinned() {
        let synchronizer = include_str!("freenet_api/freenet_synchronizer.rs");

        // Returns the body of a `SynchronizerMessage::<variant> =>` match arm,
        // bounded by the NEXT arm header so unrelated calls elsewhere can't
        // satisfy the assertions. Arm headers sit at a fixed 20-space indent;
        // we split on that exact marker so an inner
        // `unbounded_send(SynchronizerMessage::Connect)` (mid-line, not an arm
        // header) does NOT prematurely truncate the body — the RefreshAllRooms
        // arm contains exactly such a send before the lines we assert on.
        const ARM_HEADER: &str = "\n                    SynchronizerMessage::";
        let arm_body = |variant: &str| -> String {
            let header = format!("{ARM_HEADER}{variant} =>");
            let after = synchronizer
                .split(&header)
                .nth(1)
                .unwrap_or_else(|| panic!("{variant} arm must exist in freenet_synchronizer.rs"));
            // Stop at the next arm header (same 20-space-indent marker).
            after.split(ARM_HEADER).next().unwrap_or(after).to_string()
        };

        for variant in ["Connect", "RefreshAllRooms"] {
            let body = arm_body(variant);
            let reset_at = body
                .find("reset_ensure_subscription_dedup(")
                .unwrap_or_else(|| {
                    panic!(
                        "the {variant} handler must clear the ensure-subscription dedup so \
                     rooms re-subscribe on reconnect/wake (freenet/river#277)"
                    )
                });
            let setup_at = body.find("set_up_chat_delegate(").unwrap_or_else(|| {
                panic!("the {variant} handler must call set_up_chat_delegate to load rooms")
            });
            assert!(
                reset_at < setup_at,
                "in the {variant} handler reset_ensure_subscription_dedup() must run \
                 BEFORE set_up_chat_delegate() — clearing after the load-rooms pass would \
                 re-arm the dedup too late to re-subscribe (freenet/river#277)"
            );
        }
    }

    /// `complete_pending_room_subscription_request` must use the same
    /// `ROOM_SUBSCRIPTION_PREFIX + room_owner_vk + request_id.to_le_bytes()`
    /// that `get_request_key` builds, otherwise the response handler will
    /// never resolve the awaiting future and `ensure_room_subscription_once`
    /// will hang forever. Pins the key-bytes contract on both sides so a
    /// future rename can't silently re-introduce the Bug #6 hang.
    ///
    /// The `request_id` mix-in is what protects against the cross-epoch
    /// race described in PR #276 review feedback: without it, a 10s timeout
    /// on call A could free the slot, call C would install its sender at
    /// the same `room_owner_vk`-keyed slot, and a late response for call A
    /// would resolve call C with the wrong ACK. Including `request_id` in
    /// the key bytes makes each call's slot unique.
    #[test]
    fn room_subscription_pending_key_round_trips() {
        let vk = sk(11).verifying_key().to_bytes();
        let request_id: RequestId = 0x1234_5678_9abc_def0;
        let req = ChatDelegateRequestMsg::EnsureRoomSubscription {
            room_owner_vk: vk,
            request_id,
            contract_id: [0u8; 32],
        };
        let from_request = get_request_key(&req);

        let mut from_response = ROOM_SUBSCRIPTION_PREFIX.to_vec();
        from_response.extend_from_slice(&vk);
        from_response.extend_from_slice(&request_id.to_le_bytes());

        assert_eq!(
            from_request, from_response,
            "request-side and response-side lookup keys must agree, including request_id"
        );
    }

    /// Two concurrent `EnsureRoomSubscription` calls for the same
    /// `room_owner_vk` MUST produce distinct pending-request keys —
    /// otherwise the second caller would clobber the first's sender slot,
    /// and a late-arriving response for either call would be routed to
    /// the wrong awaiting future. This was the BLOCKING race documented
    /// in PR #276 review feedback.
    #[test]
    fn room_subscription_pending_keys_diverge_per_request_id() {
        let vk = sk(12).verifying_key().to_bytes();
        let req_a = ChatDelegateRequestMsg::EnsureRoomSubscription {
            room_owner_vk: vk,
            request_id: 1,
            contract_id: [0u8; 32],
        };
        let req_b = ChatDelegateRequestMsg::EnsureRoomSubscription {
            room_owner_vk: vk,
            request_id: 2,
            contract_id: [0u8; 32],
        };
        assert_ne!(
            get_request_key(&req_a),
            get_request_key(&req_b),
            "distinct request_ids for the same room_owner_vk must produce \
             distinct registry keys — otherwise a stale response could resolve \
             the wrong awaiting caller"
        );
    }

    /// The coalescing primitive must drain a dirty re-entry into exactly
    /// one extra save — modelling "another caller landed mid-save" by
    /// having the inner save flip the dirty flag back on its first
    /// iteration. This pins the open-time mitigation for freenet/river#246:
    /// without the coalesce, every `spawn_local(save_rooms_to_delegate())`
    /// re-runs the full-map clone/serialize and bursts memory at
    /// MB-per-ms during cold open.
    ///
    /// Function-local statics are used so the coalesce-state lifetimes are
    /// `'static` (matching production use) and so each `#[test]` owns
    /// fresh state.
    #[test]
    fn coalesce_save_drains_dirty_re_entry_into_one_extra_save() {
        use std::sync::atomic::AtomicUsize;

        static STATE: CoalesceState = CoalesceState::new();
        static COUNT: AtomicUsize = AtomicUsize::new(0);

        COUNT.store(0, Ordering::SeqCst);
        STATE.dirty.store(true, Ordering::SeqCst);
        *STATE.last_result.lock().unwrap() = Ok(());

        async fn save() -> Result<(), String> {
            let n = COUNT.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Model a concurrent caller marking dirty mid-save.
                STATE.dirty.store(true, Ordering::Release);
            }
            Ok(())
        }

        let result = futures::executor::block_on(coalesce_save(&STATE, "Test", save));
        assert!(
            result.is_ok(),
            "coalesce_save propagated an error: {:?}",
            result
        );
        assert_eq!(
            COUNT.load(Ordering::SeqCst),
            2,
            "coalesce_save must run exactly twice when one re-entry lands mid-save"
        );
    }

    /// If the dirty flag is never re-set during the save, exactly one
    /// save runs. Pairs with the previous test to pin both bounds of the
    /// coalesce loop.
    #[test]
    fn coalesce_save_runs_once_when_no_re_entry() {
        use std::sync::atomic::AtomicUsize;

        static STATE: CoalesceState = CoalesceState::new();
        static COUNT: AtomicUsize = AtomicUsize::new(0);

        COUNT.store(0, Ordering::SeqCst);
        STATE.dirty.store(true, Ordering::SeqCst);
        *STATE.last_result.lock().unwrap() = Ok(());

        async fn save() -> Result<(), String> {
            COUNT.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        let result = futures::executor::block_on(coalesce_save(&STATE, "Test", save));
        assert!(result.is_ok());
        assert_eq!(COUNT.load(Ordering::SeqCst), 1);
    }

    /// When the last iteration's save errs, the helper must propagate
    /// that error (not the prior Ok). Pins the `last_result` contract
    /// for callers that gate on a save's success (the migration walk's flush).
    #[test]
    fn coalesce_save_returns_err_from_last_iteration() {
        use std::sync::atomic::AtomicUsize;

        static STATE: CoalesceState = CoalesceState::new();
        static COUNT: AtomicUsize = AtomicUsize::new(0);

        COUNT.store(0, Ordering::SeqCst);
        STATE.dirty.store(true, Ordering::SeqCst);
        *STATE.last_result.lock().unwrap() = Ok(());

        async fn save() -> Result<(), String> {
            let n = COUNT.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                STATE.dirty.store(true, Ordering::Release);
                Ok(())
            } else {
                Err("catch-up failed".to_string())
            }
        }

        let result = futures::executor::block_on(coalesce_save(&STATE, "Test", save));
        assert!(
            matches!(&result, Err(e) if e == "catch-up failed"),
            "expected Err from last iteration, got {:?}",
            result
        );
        assert_eq!(COUNT.load(Ordering::SeqCst), 2);
        // The store must also reflect the final outcome so a queued
        // caller landing now would see the error.
        assert!(
            matches!(STATE.last_result.lock().unwrap().clone(), Err(e) if e == "catch-up failed")
        );
    }

    /// When two callers race and the second is "covered" by the first's
    /// catch-up save (its loop sees dirty=false on entry), the second
    /// caller must see the actual save's result rather than synthetic
    /// `Ok(())`. This is the convergent-finding bug from Codex + the
    /// skeptical-reviewer pass on PR #311: without `state.last_result`,
    /// a migration "done" decision (then the legacy seal, now the walk's
    /// `Done` marker after its flush) could fire on a queued caller's
    /// false-`Ok` while the catch-up save that covered the migration's
    /// snapshot had actually failed, silently losing the migrated data.
    ///
    /// **Test-design note** (round-2 reviewers caught this empirically):
    /// the `save()` closure MUST yield via `futures::pending!()` after
    /// recording its call. Without that yield, `block_on(join(f1, f2))`
    /// polls f1 to completion before f2 even starts — nothing in f1's
    /// `await` chain returns `Pending` (an uncontended
    /// `futures::lock::Mutex::lock()` is `Ready` immediately), so f2
    /// runs its own iteration and the zero-iteration branch is never
    /// reached. The round-1 (buggy) code passed the test without the
    /// yield, which means the test wasn't pinning the bug. With the
    /// yield, the executor must interleave the two futures so f2's
    /// `dirty.store(true)` lands before f1's last `swap` drains it;
    /// f2 then takes the zero-iteration branch and reads
    /// `state.last_result`.
    ///
    /// **Assertion that f2 actually took the zero-iteration branch**:
    /// `COUNT == 2`. f1 runs exactly two iterations (its own + the
    /// catch-up that covers f2's mutation); if f2 ran its own
    /// iteration too, `COUNT` would be 3. If a future refactor removed
    /// the `state.last_result` propagation, either the `Err` assertion
    /// would fail (synthetic `Ok(())`) or f2 would run its own save
    /// (`COUNT == 3`) — both failure modes distinguishable.
    #[test]
    fn coalesce_save_queued_caller_sees_real_failure_not_synthetic_ok() {
        use std::sync::atomic::AtomicUsize;

        static STATE: CoalesceState = CoalesceState::new();
        static COUNT: AtomicUsize = AtomicUsize::new(0);

        COUNT.store(0, Ordering::SeqCst);
        STATE.dirty.store(false, Ordering::SeqCst);
        *STATE.last_result.lock().unwrap() = Ok(());

        // Yield exactly once on first poll, then complete. Crucially
        // calls `wake_by_ref` so `block_on`'s executor schedules us
        // again — `futures::pending!()` does NOT do this (it returns
        // `Pending` without arming a waker, which deadlocks the
        // executor on a single-threaded `block_on`).
        struct YieldOnce(bool);
        impl std::future::Future for YieldOnce {
            type Output = ();
            fn poll(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<()> {
                if self.0 {
                    std::task::Poll::Ready(())
                } else {
                    self.0 = true;
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            }
        }

        async fn save() -> Result<(), String> {
            COUNT.fetch_add(1, Ordering::SeqCst);
            // Yield once so a concurrently-polled coalesce_save
            // instance can run its `dirty.store(true)` before our
            // loop's `swap`, forcing it onto the zero-iteration path.
            // Without this yield the regression test passes for the
            // wrong reason — see the test-design note above.
            YieldOnce(false).await;
            Err("save_failure".to_string())
        }

        let f1 = coalesce_save(&STATE, "Test", save);
        let f2 = coalesce_save(&STATE, "Test", save);
        let (r1, r2) = futures::executor::block_on(futures::future::join(f1, f2));

        // Both must surface the failure. f2 specifically takes the
        // zero-iteration branch (proven by COUNT == 2) and returns
        // the value read from `state.last_result` — that's the
        // regression-pin for the convergent-finding bug.
        assert!(
            matches!(&r1, Err(e) if e == "save_failure"),
            "first caller: expected Err, got {:?}",
            r1
        );
        assert!(
            matches!(&r2, Err(e) if e == "save_failure"),
            "queued caller: expected Err propagated from state.last_result, got {:?}",
            r2
        );

        assert_eq!(
            COUNT.load(Ordering::SeqCst),
            2,
            "expected exactly 2 saves (f1 own + f1 catch-up); f2 must take \
             the zero-iteration branch"
        );
    }

    /// A caller that runs at least one iteration must return its OWN
    /// iteration's result, never inherit a stale `state.last_result`
    /// from an earlier unrelated call. Pins that `ran_any` actually
    /// gates the return value — without that gate, a stale `Err` from
    /// a prior failure would silently mask every subsequent caller's
    /// success.
    #[test]
    fn coalesce_save_running_caller_does_not_inherit_stale_last_result() {
        static STATE: CoalesceState = CoalesceState::new();

        STATE.dirty.store(true, Ordering::SeqCst);
        // Seed with a stale Err as if a prior unrelated call had failed.
        *STATE.last_result.lock().unwrap() = Err("stale_prior_error".to_string());

        async fn save() -> Result<(), String> {
            Ok(())
        }

        let result = futures::executor::block_on(coalesce_save(&STATE, "Test", save));
        assert!(
            result.is_ok(),
            "running caller must return its OWN iteration's Ok, not the stale store; got {:?}",
            result
        );
        // And the store should reflect the fresh success after our run.
        assert!(STATE.last_result.lock().unwrap().is_ok());
    }

    /// The cached `CHAT_DELEGATE_KEY` must equal what the previous
    /// per-call construction would produce. A drift here (parameters
    /// changed, WASM include path changed, BLAKE3 implementation
    /// changed) would silently misroute every delegate request to a
    /// non-existent delegate key — the same failure class as the
    /// "riverctl v0.1.34 used stale WASM" incident.
    #[test]
    fn cached_chat_delegate_key_matches_uncached_construction() {
        let bytes = include_bytes!("../../../public/contracts/chat_delegate.wasm");
        let uncached_code = DelegateCode::from(bytes.to_vec());
        let params = Parameters::from(Vec::<u8>::new());
        let uncached_delegate = Delegate::from((&uncached_code, &params));
        let uncached_key = uncached_delegate.key().clone();
        assert_eq!(
            *CHAT_DELEGATE_KEY, uncached_key,
            "cached CHAT_DELEGATE_KEY drifted from per-call construction"
        );
    }

    /// The freenet-migrate adoption (freenet/river#398 phase 3) is UI-side
    /// ONLY: the committed delegate WASM must be byte-identical to the one
    /// shipping before it. A changed delegate WASM re-keys the delegate —
    /// creating exactly the data-loss event `delegate_migration.rs` exists to
    /// prevent — and requires the full migration ritual
    /// (`.claude/rules/delegate-migration.md`) INCLUDING a new
    /// `legacy_delegates.toml` entry, at which point this hash must be updated
    /// alongside that entry, never alone.
    ///
    /// Updated for V33 (freenet/river#757 + #763): the byte-string encoding of
    /// the delegate's message byte fields, the freenet/river#592 key-index
    /// fixes and the crash-safe key-value writes change the delegate WASM;
    /// V33 (the river-core 0.1.22 delegate from freenet/river#772) is the
    /// outgoing generation.
    ///
    /// Updated for V34 (the freenet/river#423 ban resolution, PR #702): the
    /// delegate links the room-state code that change rewrites, and the
    /// mandatory `river-core` 0.1.22 -> 0.2.0 bump would move it regardless.
    /// V34 (`cea989c8…`, from freenet/river#768) is the outgoing generation.
    ///
    /// Updated for V35 (freenet/river#796, PR #797): the delegate links the
    /// room-state code that change touches, and the river-core 0.2.0 -> 0.2.1
    /// bump moves it regardless. V35 (`49a3122b…`, from PR #702) is the
    /// outgoing generation.
    ///
    /// Updated for V36 (the freenet/river#703 merge-law fixes): the delegate
    /// links the room-state code they change, and the river-core 0.2.1 ->
    /// 0.3.0 bump would move it regardless. V36 (`eca06ace…`, from PR #797)
    /// is the outgoing generation.
    ///
    /// Updated for V37 (the cleanup merge-law change: the ban cap's order,
    /// caps decided after removals): the delegate links the room-state code
    /// it changes, and the river-core 0.3.0 -> 0.3.1 bump moves it
    /// regardless. V37 (`0fc3625e…`) is the outgoing generation.
    ///
    /// Updated for V38 (freenet-stdlib 0.8.5 -> 0.12.1, river-core 0.3.1 ->
    /// 0.4.0): the delegate is rebuilt against the new stdlib. V38
    /// (`da47cbd9…`) is the outgoing generation. The same release adds the
    /// room contract's whole-state check (`validate_whole_state`) to
    /// river-core, which the delegate also links.
    ///
    /// Updated for V39 (open admission to public rooms, freenet/river#974,
    /// river-core 0.4.0 -> 0.5.0): the delegate links the room-state code that
    /// change adds to, and a delta literal gained `provisional: None`. V39
    /// (`264a9301…`) is the outgoing generation.
    ///
    /// Updated for V40 (the room subscription record requires the room
    /// owner's signing key): a check in `subscription.rs`. V40 (`4fbc0f3a…`)
    /// is the outgoing generation.
    ///
    /// Updated for V41 (the signature crates built optimised, which the
    /// delegate links): V41 (`110b4dff…`) is the outgoing generation.
    ///
    /// Updated for V42 (post-quantum room secrets, freenet/river#43, and
    /// byte-string signatures, #575): the delegate now builds hybrid-KEM
    /// secret records and links ML-KEM. V42 (`3c8b153c…`) is the outgoing
    /// generation.
    ///
    /// Updated for V43 (join events get their own window, river-core 0.7.0 ->
    /// 0.8.0): the delegate links the room-state code that change edits. V43
    /// (`d9f64f34…`) is the outgoing generation.
    ///
    /// Updated for V44 (the delegate gives River's next web address the storage
    /// of its first, freenet/freenet-core#6568). V44 (`c104ed88…`) is the
    /// outgoing generation.
    ///
    /// Updated for V45 (room merge fixes, river-core 0.8.0 -> 0.8.1). V45
    /// (`0077cdfe…`) is the outgoing generation.
    #[test]
    fn chat_delegate_wasm_is_byte_identical() {
        let bytes = include_bytes!("../../../public/contracts/chat_delegate.wasm");
        assert_eq!(
            blake3::hash(bytes).to_hex().as_str(),
            "db04db63f24c4dce22b89d0c742997980fb3a2c1f7e2df3c35515685f0698ef3",
            "chat_delegate.wasm changed, which re-keys the delegate; if the change is \
             intentional, follow .claude/rules/delegate-migration.md \
             (cargo make add-migration) and update this pin in the same commit"
        );
    }

    // =====================================================================
    // Two drivers, one delegate, over the REAL `PENDING_REQUESTS` registry
    // =====================================================================
    //
    // River runs TWO delegate-migration drivers concurrently against one
    // delegate: the hand-rolled sweep (`fire_legacy_migration_request` ->
    // `migrate_legacy_per_room`, reading through `send_delegate_request_to`)
    // and the `freenet-migrate` crate walk (`delegate_migration::walk_with`,
    // reading through `enqueue_delegate_request{,_to}`). Nothing ran both
    // against one delegate at the same time, and that is exactly the layer
    // the worst bug of the adoption PR (freenet/river#617) lived in: the
    // legacy `ListRequest` registered its waiter under a delegate-SCOPED
    // correlation key while the response side completed under the BARE key.
    // Completion is an exact-key removal, so the waiter never fired, every
    // predecessor classified `Unresponsive`, and a stray response could route
    // into a second concurrent migration that displaced the walk's own reads.
    //
    // `delegate_migration`'s own `MockChannel` cannot express that class of
    // bug at all: it models per-delegate key-value stores and has NO
    // correlation map, no single-waiter slot, and no displacement. A double
    // that cannot displace can never fail this way, which is why the bug
    // lived below it. These tests therefore drive the real registry:
    //
    //  * waiters go into the real `PENDING_REQUESTS` under keys derived by
    //    the real `get_request_key` + `legacy_scoped_correlation`
    //    (`register_waiter`, mirroring `enqueue_delegate_request{,_to}` and
    //    `send_delegate_request{,_to}` — pinned by
    //    `the_harness_mirrors_the_production_correlation_sites`);
    //  * replies are routed by the real `response_correlation_base` +
    //    `legacy_scoped_correlation` + `complete_pending_request`
    //    (`route_response`, mirroring the single scoping site in
    //    `response_handler.rs`);
    //  * the walk is the real `walk_with` over a lineage built from the real
    //    `LEGACY_DELEGATES` registry, so `is_legacy_delegate_key` and
    //    `is_current_delegate_key` make the SAME routing decisions production
    //    makes rather than test-controlled ones;
    //  * displacement is the real `HashMap::insert` dropping the previous
    //    `oneshot::Sender`, surfacing as the real `DelegateAwaitOutcome`.
    //
    // Only the WebSocket is stubbed, and it has to be: `WEB_API` is `None` in
    // a native test and `WebApi` is wasm-only, so `enqueue_delegate_request_inner`
    // cannot be reached natively — it would fail its `api.send()` and evict
    // the waiter it had just registered. Everything from the correlation key
    // inwards is production code.
    mod two_driver_interleaving {
        use super::*;
        use crate::components::app::freenet_api::delegate_migration::{
            pred_done_marker_key, river_delegate_lineage, walk_with, RawKeyIndex,
            RiverDelegateChannel, RiverImportSeam, KEY_INDEX_STORAGE_KEY,
        };
        use crate::room_data::Rooms;
        use futures::executor::block_on;
        use std::cell::{Cell, RefCell};
        use std::collections::{BTreeMap, VecDeque};
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll};

        /// `PENDING_REQUESTS` is a process-global and these tests drive it
        /// with the REAL correlation keys, which are byte-identical from run
        /// to run. Two of them on parallel test threads would displace each
        /// other's waiters and manufacture the very `Cancelled` outcome under
        /// test, so they run one at a time. Poison is deliberately ignored:
        /// a panicking test has already reported its own failure, and
        /// poisoning the rest would replace their results with noise.
        static REGISTRY_TESTS: Mutex<()> = Mutex::new(());

        fn registry_guard() -> std::sync::MutexGuard<'static, ()> {
            REGISTRY_TESTS.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// Yield to the executor, waking immediately, so the joined drivers
        /// and the node pump genuinely interleave under `block_on`.
        struct YieldNow(bool);

        impl Future for YieldNow {
            type Output = ();
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                if self.0 {
                    Poll::Ready(())
                } else {
                    self.0 = true;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            }
        }

        fn yield_now() -> YieldNow {
            YieldNow(false)
        }

        // ---------------- the production seam, mirrored ----------------

        /// Register a response waiter in the REAL registry under the REAL
        /// correlation key, exactly as `enqueue_delegate_request{,_to}` (and
        /// `send_delegate_request{,_to}`) do, minus the WebSocket send that a
        /// native test cannot perform.
        ///
        /// The current/legacy branch mirrors `NodeDelegateChannel`'s. Both
        /// halves are pinned by
        /// `the_harness_mirrors_the_production_correlation_sites`.
        fn register_waiter(
            target: &DelegateKey,
            request: &ChatDelegateRequestMsg,
        ) -> PendingDelegateRequest {
            let key_bytes = if is_current_delegate_key(target) {
                get_request_key(request)
            } else {
                legacy_scoped_correlation(target, &get_request_key(request))
            };
            let (sender, receiver) = oneshot::channel();
            PENDING_REQUESTS
                .lock()
                .expect("pending requests lock")
                .insert(key_bytes.clone(), sender);
            PendingDelegateRequest {
                receiver,
                key_bytes,
            }
        }

        /// Route a storage response the way the single scoping site in
        /// `response_handler.rs` does: one shared correlation base, scoped by
        /// the RESPONDING delegate when that delegate is a legacy one.
        /// Returns whether it completed a waiter (`completed` in production,
        /// the flag that gates the sweep's duplicate-migration spawn).
        fn route_response(responding: &DelegateKey, response: ChatDelegateResponseMsg) -> bool {
            let Some(base) = response_correlation_base(&response) else {
                return false;
            };
            let key = if is_legacy_delegate_key(responding.bytes()) {
                legacy_scoped_correlation(responding, &base)
            } else {
                base
            };
            complete_pending_request(&ChatDelegateKey::new(key), response)
        }

        // ---------------- the scripted node ----------------

        type Store = BTreeMap<Vec<u8>, Vec<u8>>;
        /// `(delegate key bytes, storage key)` -> CAS generation.
        type Generations = HashMap<(Vec<u8>, Vec<u8>), u64>;

        /// A request whose waiter is registered and which the node has not
        /// yet answered — i.e. genuinely in flight.
        struct Sent {
            target: DelegateKey,
            request: ChatDelegateRequestMsg,
        }

        /// What the node answered, and whether that answer found a waiter.
        struct Delivery {
            delegate: Vec<u8>,
            storage_key: Option<Vec<u8>>,
            completed: bool,
        }

        /// Hold requests to one `(delegate, storage key)` unanswered until
        /// either a request to `until` has been answered or `release()` is
        /// called. This is what makes the two drivers' reads genuinely
        /// SIMULTANEOUS — both waiters registered and both requests
        /// unanswered at the same instant — rather than merely adjacent.
        struct Hold {
            hold: (Vec<u8>, Vec<u8>),
            until: Option<(Vec<u8>, Vec<u8>)>,
            released: bool,
            parked: Vec<Sent>,
        }

        #[derive(Default)]
        struct TestNode {
            stores: RefCell<HashMap<Vec<u8>, Store>>,
            /// Per-(delegate, key) CAS generation, as the delegate's versioning
            /// envelope keeps it.
            generations: RefCell<Generations>,
            inbox: RefCell<VecDeque<Sent>>,
            hold: RefCell<Option<Hold>>,
            delivered: RefCell<Vec<Delivery>>,
        }

        fn request_storage_key(request: &ChatDelegateRequestMsg) -> Option<Vec<u8>> {
            match request {
                ChatDelegateRequestMsg::GetRequest { key }
                | ChatDelegateRequestMsg::StoreRequest { key, .. }
                | ChatDelegateRequestMsg::GetVersionedRequest { key }
                | ChatDelegateRequestMsg::CasStoreRequest { key, .. } => {
                    Some(key.as_bytes().to_vec())
                }
                _ => None,
            }
        }

        fn is_for(sent: &Sent, delegate: &[u8], storage_key: &[u8]) -> bool {
            sent.target.bytes() == delegate
                && request_storage_key(&sent.request).as_deref() == Some(storage_key)
        }

        impl TestNode {
            fn put(&self, delegate: &DelegateKey, key: &[u8], value: Vec<u8>) {
                self.stores
                    .borrow_mut()
                    .entry(delegate.bytes().to_vec())
                    .or_default()
                    .insert(key.to_vec(), value);
            }

            fn stored(&self, delegate: &DelegateKey, key: &[u8]) -> Option<Vec<u8>> {
                self.stores
                    .borrow()
                    .get(delegate.bytes())
                    .and_then(|s| s.get(key).cloned())
            }

            fn hold_until(
                &self,
                hold: (&DelegateKey, &[u8]),
                until: Option<(&DelegateKey, &[u8])>,
            ) {
                *self.hold.borrow_mut() = Some(Hold {
                    hold: (hold.0.bytes().to_vec(), hold.1.to_vec()),
                    until: until.map(|(d, k)| (d.bytes().to_vec(), k.to_vec())),
                    released: false,
                    parked: Vec::new(),
                });
            }

            fn release(&self) {
                if let Some(hold) = self.hold.borrow_mut().as_mut() {
                    hold.released = true;
                }
            }

            /// Is a request for `(delegate, storage_key)` currently parked —
            /// waiter registered, answer withheld?
            fn holding(&self, delegate: &DelegateKey, storage_key: &[u8]) -> bool {
                self.hold.borrow().as_ref().is_some_and(|h| {
                    h.parked
                        .iter()
                        .any(|s| is_for(s, delegate.bytes(), storage_key))
                })
            }

            fn send(&self, target: DelegateKey, request: ChatDelegateRequestMsg) {
                self.inbox.borrow_mut().push_back(Sent { target, request });
            }

            fn reply_for(
                &self,
                target: &DelegateKey,
                request: &ChatDelegateRequestMsg,
            ) -> ChatDelegateResponseMsg {
                let mut stores = self.stores.borrow_mut();
                let store = stores.entry(target.bytes().to_vec()).or_default();
                let mut generations = self.generations.borrow_mut();
                let slot =
                    |key: &ChatDelegateKey| (target.bytes().to_vec(), key.as_bytes().to_vec());
                match request {
                    ChatDelegateRequestMsg::ListRequest => ChatDelegateResponseMsg::ListResponse {
                        keys: store.keys().cloned().map(ChatDelegateKey::new).collect(),
                    },
                    // The raw key index, as every delegate generation stores it:
                    // the listed keys, or none when nothing is stored.
                    ChatDelegateRequestMsg::GetRequest { key }
                        if key.as_bytes() == KEY_INDEX_STORAGE_KEY =>
                    {
                        let value = (!store.is_empty()).then(|| {
                            let mut out = Vec::new();
                            ciborium::ser::into_writer(
                                &RawKeyIndex {
                                    keys: store.keys().cloned().map(ChatDelegateKey::new).collect(),
                                },
                                &mut out,
                            )
                            .expect("encode index");
                            out
                        });
                        ChatDelegateResponseMsg::GetResponse {
                            key: key.clone(),
                            value,
                        }
                    }
                    ChatDelegateRequestMsg::GetRequest { key } => {
                        ChatDelegateResponseMsg::GetResponse {
                            key: key.clone(),
                            value: store.get(key.as_bytes()).cloned(),
                        }
                    }
                    ChatDelegateRequestMsg::StoreRequest { key, value } => {
                        store.insert(key.as_bytes().to_vec(), value.clone());
                        *generations.entry(slot(key)).or_default() += 1;
                        ChatDelegateResponseMsg::StoreResponse {
                            key: key.clone(),
                            value_size: value.len(),
                            result: Ok(()),
                        }
                    }
                    ChatDelegateRequestMsg::GetVersionedRequest { key } => {
                        ChatDelegateResponseMsg::GetVersionedResponse {
                            key: key.clone(),
                            value: store.get(key.as_bytes()).cloned(),
                            generation: generations.get(&slot(key)).copied().unwrap_or(0),
                        }
                    }
                    ChatDelegateRequestMsg::CasStoreRequest {
                        key,
                        value,
                        expected_generation,
                    } => {
                        let current = generations.get(&slot(key)).copied().unwrap_or(0);
                        let result = if current == *expected_generation {
                            store.insert(key.as_bytes().to_vec(), value.clone());
                            generations.insert(slot(key), current + 1);
                            CasStoreResult::Stored {
                                generation: current + 1,
                            }
                        } else {
                            CasStoreResult::Conflict {
                                current_generation: current,
                                current_value: store.get(key.as_bytes()).cloned(),
                            }
                        };
                        ChatDelegateResponseMsg::CasStoreResponse {
                            key: key.clone(),
                            result,
                        }
                    }
                    other => panic!(
                        "test node: unsupported request {}",
                        crate::components::app::freenet_api::response_handler::describe_delegate_request(other)
                    ),
                }
            }

            fn answer(&self, sent: Sent) {
                let response = self.reply_for(&sent.target, &sent.request);
                let completed = route_response(&sent.target, response);
                self.delivered.borrow_mut().push(Delivery {
                    delegate: sent.target.bytes().to_vec(),
                    storage_key: request_storage_key(&sent.request),
                    completed,
                });
            }

            /// One unit of node work. `false` means "nothing to do right now".
            fn step(&self) -> bool {
                let next = self.inbox.borrow_mut().pop_front();
                let Some(sent) = next else {
                    let ready = {
                        let mut hold = self.hold.borrow_mut();
                        match hold.as_mut() {
                            Some(h) if h.released => std::mem::take(&mut h.parked),
                            _ => Vec::new(),
                        }
                    };
                    if ready.is_empty() {
                        return false;
                    }
                    for sent in ready {
                        self.answer(sent);
                    }
                    return true;
                };

                let park = {
                    let hold = self.hold.borrow();
                    hold.as_ref()
                        .is_some_and(|h| !h.released && is_for(&sent, &h.hold.0, &h.hold.1))
                };
                if park {
                    if let Some(h) = self.hold.borrow_mut().as_mut() {
                        h.parked.push(sent);
                    }
                    return true;
                }

                let releases = {
                    let hold = self.hold.borrow();
                    hold.as_ref()
                        .is_some_and(|h| h.until.as_ref().is_some_and(|(d, k)| is_for(&sent, d, k)))
                };
                self.answer(sent);
                if releases {
                    self.release();
                }
                true
            }

            fn completed_for(&self, delegate: &DelegateKey, storage_key: &[u8]) -> Vec<bool> {
                self.delivered
                    .borrow()
                    .iter()
                    .filter(|d| {
                        d.delegate == delegate.bytes()
                            && d.storage_key.as_deref() == Some(storage_key)
                    })
                    .map(|d| d.completed)
                    .collect()
            }
        }

        /// The transport under test: the walk's own requests, but registered
        /// in and completed through the real registry.
        struct RegistryChannel<'a> {
            node: &'a TestNode,
        }

        impl RegistryChannel<'_> {
            fn outcome(
                pending: PendingDelegateRequest,
            ) -> impl Future<Output = Result<Option<ChatDelegateResponseMsg>, String>> {
                async move {
                    // The SAME mapping `NodeDelegateChannel` applies, including
                    // "cancelled is a displaced waiter, never an answer".
                    match await_delegate_response_outcome(pending).await {
                        DelegateAwaitOutcome::Response(resp) => Ok(Some(resp)),
                        DelegateAwaitOutcome::TimedOut => Ok(None),
                        DelegateAwaitOutcome::Cancelled => Err(
                            "delegate response waiter was displaced by a concurrent request"
                                .to_string(),
                        ),
                    }
                }
            }
        }

        impl RiverDelegateChannel for RegistryChannel<'_> {
            async fn request(
                &self,
                target: &DelegateKey,
                request: ChatDelegateRequestMsg,
            ) -> Result<Option<ChatDelegateResponseMsg>, String> {
                let pending = register_waiter(target, &request);
                self.node.send(target.clone(), request);
                Self::outcome(pending).await
            }

            async fn request_all(
                &self,
                requests: Vec<(DelegateKey, ChatDelegateRequestMsg)>,
            ) -> Vec<Result<Option<ChatDelegateResponseMsg>, String>> {
                // Register + send every request before awaiting any, the same
                // shape `NodeDelegateChannel::request_all` uses.
                let mut pending = Vec::with_capacity(requests.len());
                for (target, request) in requests {
                    pending.push(register_waiter(&target, &request));
                    self.node.send(target, request);
                }
                futures::future::join_all(pending.into_iter().map(Self::outcome)).await
            }
        }

        /// Records what the walk imported, without touching Dioxus signals.
        #[derive(Default)]
        struct RecordingSeam {
            room_merges: Vec<u32>,
            dm_merges: usize,
            flushes: usize,
        }

        impl RiverImportSeam for RecordingSeam {
            fn merge_mentions(&mut self, _log: crate::mentions_log::MentionsLog) {}

            async fn carry_archived_record(
                &mut self,
                _from: [u8; 32],
                _record: crate::components::app::freenet_api::archived_recovery::Record,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn merge_rooms(&mut self, _rooms: Rooms, source_rank: u32) -> Result<(), String> {
                self.room_merges.push(source_rank);
                Ok(())
            }
            async fn merge_outbound_dms(
                &mut self,
                _store: OutboundDmStore,
                _archive_rank: Option<u32>,
            ) -> Result<(), String> {
                self.dm_merges += 1;
                Ok(())
            }
            async fn flush(&mut self) -> Result<(), String> {
                self.flushes += 1;
                Ok(())
            }
        }

        /// Drive the node until every driver has finished. Bounded so a
        /// regression fails the test instead of hanging it (or burning the
        /// real 10 s response timeout per outstanding request).
        async fn pump(node: &TestNode, live: &Cell<usize>) {
            let mut idle = 0usize;
            loop {
                if node.step() {
                    idle = 0;
                    continue;
                }
                if live.get() == 0 {
                    return;
                }
                idle += 1;
                assert!(
                    idle < 20_000,
                    "test node made no progress with {} driver(s) still live",
                    live.get()
                );
                if idle == 10_000 {
                    // Nothing left to answer but a driver is still waiting:
                    // let anything parked through so the test reports a real
                    // assertion failure rather than a timeout.
                    node.release();
                }
                yield_now().await;
            }
        }

        /// Up to the first two entries of the REAL legacy registry. Real keys
        /// are what make `is_legacy_delegate_key` (and therefore the
        /// response-side scoping decision) behave as it does in production.
        fn real_lineage() -> Vec<freenet_migrate::DelegateLineageEntry> {
            let pairs = legacy_delegate_pairs();
            assert!(
                !pairs.is_empty(),
                "these tests need at least one real legacy delegate generation"
            );
            river_delegate_lineage(&pairs[..pairs.len().min(2)])
        }

        fn lineage_key(entry: &freenet_migrate::DelegateLineageEntry) -> DelegateKey {
            DelegateKey::new(entry.delegate_key, CodeHash::new(entry.code_hash))
        }

        fn room_slot_bytes(owner: VerifyingKey, sk_seed: u8) -> Vec<u8> {
            let mut room = crate::room_data::test_minimal_room_data(owner);
            room.self_sk = Some(ed25519_dalek::SigningKey::from_bytes(&[sk_seed; 32]));
            let mut out = Vec::new();
            ciborium::ser::into_writer(&RoomSlot::Present(Box::new(room)), &mut out)
                .expect("serialize room slot");
            out
        }

        // ---------------- the tests ----------------

        /// The session's avatar-seed read and the migration walk's seed import
        /// ask the CURRENT delegate for the same key, so they share one slot in
        /// the single-waiter registry. Run together without serialising, the
        /// second registration displaces the first (`Cancelled`) or their
        /// replies cross. `avatar_salt`'s one seed mutex makes them take turns:
        /// both complete, and the earlier seed is what the delegate ends with.
        ///
        /// Deterministic: the seed test guard keeps every other `SEED_IO` user
        /// out, so the turns follow poll order (the session's read is polled
        /// first and takes the lock first), and the two are driven to
        /// completion, failing only when nothing can make progress (not after a
        /// count of idle yields).
        #[test]
        fn the_seed_read_and_the_seed_import_take_turns_in_the_registry() {
            use crate::avatar_salt::{
                import_seed, load_or_create_seed, seed_io_test_guard, AvatarSeedRecord, SeedImport,
                AVATAR_SEED_STORAGE_KEY,
            };
            let _seed_io = seed_io_test_guard();
            let _guard = registry_guard();
            let current = current_delegate_key();
            let node = TestNode::default();
            let channel = RegistryChannel { node: &node };
            let live = Cell::new(2usize);
            let later = AvatarSeedRecord {
                created_at_ms: 9,
                seed: [2; 32],
            };
            let earlier = AvatarSeedRecord {
                created_at_ms: 5,
                seed: [1; 32],
            };

            let session = async {
                let out = load_or_create_seed(&channel, &current, later).await;
                live.set(live.get() - 1);
                out
            };
            let walk = async {
                let out = import_seed(&channel, &current, earlier).await;
                live.set(live.get() - 1);
                out
            };
            // Answer the node until both are done. A round in which the node
            // had nothing to answer and neither finished is only a stall if
            // the NEXT round makes no progress either: a lock released in one
            // round wakes its waiter for the following one.
            let drive = async {
                let mut quiet_rounds = 0;
                let mut last_live = live.get();
                loop {
                    if node.step() {
                        quiet_rounds = 0;
                        continue;
                    }
                    if live.get() == 0 {
                        return;
                    }
                    if live.get() != last_live {
                        last_live = live.get();
                        quiet_rounds = 0;
                    }
                    quiet_rounds += 1;
                    assert!(
                        quiet_rounds <= 2,
                        "stalled: {} seed operation(s) waiting on nothing the node can answer",
                        live.get()
                    );
                    yield_now().await;
                }
            };
            let (read, import, ()) = block_on(futures::future::join3(session, walk, drive));

            let read = read.expect("the session's read must not be displaced");
            let import = import.expect("the walk's import must not be displaced");
            // The session went first and stored its (later) seed; the import
            // replaced it with the earlier one.
            assert_eq!(read, later);
            assert_eq!(import, SeedImport::Replaced);
            let stored = node
                .stored(&current, AVATAR_SEED_STORAGE_KEY)
                .and_then(|v| AvatarSeedRecord::decode(&v));
            assert_eq!(stored, Some(earlier));
            assert!(
                node.completed_for(&current, AVATAR_SEED_STORAGE_KEY)
                    .iter()
                    .all(|c| *c),
                "every seed reply reached a waiter"
            );
        }

        /// **The property B1 broke.** A legacy delegate's reply must complete
        /// the waiter the legacy read registered, and must NOT complete a
        /// concurrently-outstanding CURRENT-delegate waiter for the same
        /// storage key.
        ///
        /// Both drivers are in flight against `room:<vk>` at once: the crate
        /// walk reads it from a real legacy delegate (delegate-scoped
        /// correlation) while a sweep-shaped reader reads the same storage
        /// key from the current delegate (bare correlation). The node holds
        /// the current-delegate answer until it has already answered the
        /// legacy one, so at that instant both waiters are registered and
        /// both requests unanswered.
        ///
        /// Collapse the scoping — `legacy_scoped_correlation` returning the
        /// bare base, or the response side completing under the bare base —
        /// and the two collide on one single-waiter slot: the walk's
        /// registration displaces the sweep's waiter (`Cancelled`), the
        /// legacy bytes are delivered to the bare key, and the
        /// current-delegate reply finds no waiter at all.
        #[test]
        fn a_legacy_reply_reaches_the_legacy_reader_not_the_current_delegate_reader() {
            let _guard = registry_guard();

            let lineage = real_lineage();
            let legacy = lineage_key(&lineage[0]);
            let current = current_delegate_key();
            // A room key no other test uses: the registry is process-global.
            let owner = SigningKey::from_bytes(&[0xC1u8; 32]).verifying_key();
            let storage_key = room_storage_key(&owner);

            let node = TestNode::default();
            node.put(&legacy, &storage_key, room_slot_bytes(owner, 0xC2));
            node.put(&current, &storage_key, b"CURRENT-DELEGATE-COPY".to_vec());
            // Withhold the current-delegate answer until the legacy one has
            // been routed, so the two reads genuinely overlap.
            node.hold_until((&current, &storage_key), Some((&legacy, &storage_key)));

            let channel = RegistryChannel { node: &node };
            let live = Cell::new(2usize);

            let sweep = async {
                let request = ChatDelegateRequestMsg::GetRequest {
                    key: ChatDelegateKey::new(storage_key.clone()),
                };
                let pending = register_waiter(&current, &request);
                node.send(current.clone(), request);
                let outcome = await_delegate_response_outcome(pending).await;
                live.set(live.get() - 1);
                outcome
            };
            let walk = async {
                let out = walk_with(
                    &channel,
                    RecordingSeam::default(),
                    current.clone(),
                    &lineage,
                )
                .await;
                live.set(live.get() - 1);
                (out.0, out.1)
            };

            let (sweep_outcome, (report, seam), ()) =
                block_on(futures::future::join3(sweep, walk, pump(&node, &live)));

            // 1. The sweep's read was satisfied by the CURRENT delegate's own
            //    bytes — not displaced, and not handed the legacy copy.
            match sweep_outcome {
                DelegateAwaitOutcome::Response(ChatDelegateResponseMsg::GetResponse {
                    key,
                    value,
                }) => {
                    assert_eq!(key.as_bytes(), storage_key.as_slice());
                    assert_eq!(
                        value.as_deref(),
                        Some(b"CURRENT-DELEGATE-COPY".as_slice()),
                        "the current-delegate reader must receive the CURRENT delegate's \
                         value; receiving the legacy copy means a legacy reply completed \
                         a bare-key waiter"
                    );
                }
                DelegateAwaitOutcome::Cancelled => panic!(
                    "the current-delegate reader's waiter was DISPLACED by the walk's \
                     legacy read — the two share one single-waiter slot, which is B1"
                ),
                DelegateAwaitOutcome::TimedOut => panic!(
                    "the current-delegate reader's waiter was never completed — its reply \
                     was routed to some other correlation key"
                ),
                DelegateAwaitOutcome::Response(other) => {
                    panic!("expected the current delegate's GetResponse, got {other:?}")
                }
            }

            // 2. Each reply found its own driver's waiter.
            assert_eq!(
                node.completed_for(&legacy, &storage_key),
                vec![true],
                "the legacy reply must complete the walk's delegate-scoped waiter"
            );
            assert_eq!(
                node.completed_for(&current, &storage_key),
                vec![true],
                "the current-delegate reply must complete the sweep's bare waiter"
            );

            // 3. The walk imported the LEGACY copy and sealed its marker.
            assert!(
                !report.report.any_unresponsive(),
                "no predecessor should be unresponsive here: {report:?}"
            );
            assert!(
                seam.room_merges.contains(&0),
                "the walk must have imported generation 0's room, got {:?}",
                seam.room_merges
            );
            assert!(
                node.stored(&current, &pred_done_marker_key(&legacy))
                    .is_some(),
                "a completed predecessor seals its durable done marker"
            );
        }

        /// The registry really is single-waiter, and this harness can observe
        /// it. Two reads of the SAME storage key on the SAME delegate derive
        /// the SAME correlation key, so the second registration drops the
        /// first's sender and the first resolves `Cancelled`.
        ///
        /// This is the documented residual the sweep's `!completed` gate
        /// exists for — scoping separates DELEGATES, never two drivers on one
        /// delegate — and it is what makes the assertions above trustworthy:
        /// a harness in which displacement were impossible could not fail
        /// them however the scoping was mutated.
        #[test]
        fn the_registry_displaces_a_second_waiter_for_the_same_correlation_key() {
            let _guard = registry_guard();

            let legacy = lineage_key(&real_lineage()[0]);
            let owner = SigningKey::from_bytes(&[0xD1u8; 32]).verifying_key();
            let storage_key = room_storage_key(&owner);
            let request = ChatDelegateRequestMsg::GetRequest {
                key: ChatDelegateKey::new(storage_key.clone()),
            };

            let first = register_waiter(&legacy, &request);
            let second = register_waiter(&legacy, &request);

            assert!(
                route_response(
                    &legacy,
                    ChatDelegateResponseMsg::GetResponse {
                        key: ChatDelegateKey::new(storage_key.clone()),
                        value: Some(b"LEGACY".to_vec()),
                    },
                ),
                "the reply must complete the surviving waiter"
            );

            assert!(
                matches!(
                    block_on(await_delegate_response_outcome(first)),
                    DelegateAwaitOutcome::Cancelled
                ),
                "the displaced waiter must resolve Cancelled, never an answer"
            );
            assert!(
                matches!(
                    block_on(await_delegate_response_outcome(second)),
                    DelegateAwaitOutcome::Response(ChatDelegateResponseMsg::GetResponse { .. })
                ),
                "the surviving waiter receives the reply"
            );
        }

        /// **Neither driver's completion marker attests to the other's
        /// import.** The sweep and the walk read the same key from the same
        /// legacy delegate; they share one correlation slot, the sweep's
        /// registration displaces the walk's, and the sweep gets the data.
        /// The walk must then record the predecessor `Unresponsive` and write
        /// NO done marker — a marker here would claim, durably and for every
        /// future page load, that the walk imported bytes it never saw.
        #[test]
        fn a_displaced_walk_read_seals_no_marker_though_the_other_driver_got_the_data() {
            let _guard = registry_guard();

            let lineage = real_lineage();
            let legacy = lineage_key(&lineage[0]);
            let current = current_delegate_key();
            let owner = SigningKey::from_bytes(&[0xE1u8; 32]).verifying_key();
            let storage_key = room_storage_key(&owner);

            let node = TestNode::default();
            node.put(&legacy, &storage_key, room_slot_bytes(owner, 0xE2));
            // Hold the walk's own read of this key until the sweep has taken
            // the slot from under it.
            node.hold_until((&legacy, &storage_key), None);

            let channel = RegistryChannel { node: &node };
            let live = Cell::new(2usize);

            let sweep = async {
                // Wait until the walk's read for this exact (delegate, key) is
                // in flight — registered and unanswered.
                while !node.holding(&legacy, &storage_key) {
                    yield_now().await;
                }
                let request = ChatDelegateRequestMsg::GetRequest {
                    key: ChatDelegateKey::new(storage_key.clone()),
                };
                // Same delegate, same storage key: the SAME correlation key
                // the walk registered. This drops the walk's sender.
                let pending = register_waiter(&legacy, &request);
                node.send(legacy.clone(), request);
                node.release();
                let outcome = await_delegate_response_outcome(pending).await;
                live.set(live.get() - 1);
                outcome
            };
            let walk = async {
                let out = walk_with(
                    &channel,
                    RecordingSeam::default(),
                    current.clone(),
                    &lineage,
                )
                .await;
                live.set(live.get() - 1);
                (out.0, out.1)
            };

            let (sweep_outcome, (report, seam), ()) =
                block_on(futures::future::join3(sweep, walk, pump(&node, &live)));

            // The other driver really did read the data.
            match sweep_outcome {
                DelegateAwaitOutcome::Response(ChatDelegateResponseMsg::GetResponse {
                    value,
                    ..
                }) => assert!(
                    value.is_some(),
                    "the sweep-shaped reader must have received the legacy room"
                ),
                other => panic!(
                    "the surviving waiter must receive the reply, got {}",
                    outcome_name(&other)
                ),
            }

            // The walk saw none of it, and says so.
            assert!(
                seam.room_merges.is_empty(),
                "a displaced read is not an import: {:?}",
                seam.room_merges
            );
            assert!(
                report.report.any_unresponsive(),
                "a displaced read must classify the predecessor Unresponsive: {report:?}"
            );
            assert_eq!(
                node.stored(&current, &pred_done_marker_key(&legacy)),
                None,
                "no done marker may be sealed for a predecessor the walk could not read \
                 — the other driver's success is not the walk's, and the marker is what \
                 every future page load trusts"
            );
        }

        fn outcome_name(outcome: &DelegateAwaitOutcome) -> &'static str {
            match outcome {
                DelegateAwaitOutcome::Response(_) => "Response",
                DelegateAwaitOutcome::TimedOut => "TimedOut",
                DelegateAwaitOutcome::Cancelled => "Cancelled",
            }
        }

        /// The harness above re-derives correlation keys rather than calling
        /// the production send paths, because those paths cannot run natively
        /// (`WEB_API` is `None`, `WebApi` is wasm-only). That re-derivation is
        /// only trustworthy while it still matches production, so pin both
        /// production sites textually. If a send path stops scoping by target
        /// delegate — or `NodeDelegateChannel` stops choosing bare vs. scoped
        /// by `is_current_delegate_key` — this fails rather than letting the
        /// tests above quietly measure a shape production no longer has.
        #[test]
        fn the_harness_mirrors_the_production_correlation_sites() {
            fn squeeze(s: &str) -> String {
                s.chars().filter(|c| !c.is_whitespace()).collect()
            }

            // `chat_delegate.rs`'s own `mod tests` sits MID-FILE, with the
            // send paths BELOW it, so there is no "production prefix" to split
            // on here — the whole file is scraped. The needles are therefore
            // assembled at runtime so this test's own source cannot match them
            // (a literal needle would count itself, and the count would then
            // stay right while production went wrong).
            let derive = "get_request_key";
            let bare = format!("letkey_bytes={derive}(&request);");
            let scoped = format!(
                "letkey_bytes=legacy_scoped_correlation(&delegate_key,&{derive}(&request));"
            );

            let chat_delegate = squeeze(include_str!("chat_delegate.rs"));
            assert_eq!(
                chat_delegate.matches(&bare).count(),
                2,
                "send_delegate_request and enqueue_delegate_request must register the \
                 CURRENT delegate's waiters under the bare correlation key"
            );
            assert_eq!(
                chat_delegate.matches(&scoped).count(),
                2,
                "send_delegate_request_to and enqueue_delegate_request_to must scope a \
                 non-current delegate's waiters by the target delegate"
            );

            let migration = squeeze(
                include_str!("freenet_api/delegate_migration.rs")
                    .split("mod tests {")
                    .next()
                    .expect("production code before `mod tests`"),
            );
            assert_eq!(
                migration
                    .matches("chat_delegate::is_current_delegate_key(")
                    .count(),
                2,
                "NodeDelegateChannel's request and request_all must each choose bare vs. \
                 delegate-scoped correlation from is_current_delegate_key"
            );

            // The response half of the mirror. `route_response` above cannot
            // call the production site: the scoping decision lives inside
            // `handle_api_response`, which needs a `RoomSynchronizer` and the
            // Dioxus signals, so nothing native can drive it. Pin its shape
            // instead, or reverting the B1 fix — completing under the BARE
            // base — would leave `route_response` mirroring a production path
            // that no longer exists, and the tests above would keep passing
            // while production was broken. (`response_handler_derives_correlation_keys_from_one_place`
            // pins the same site more thoroughly; this deliberately overlaps
            // so the harness's own faithfulness is checked where the harness
            // is, not only somewhere else.)
            let response_handler = squeeze(
                include_str!("freenet_api/response_handler.rs")
                    .split("mod tests {")
                    .next()
                    .expect("production code before `mod tests`"),
            );
            assert!(
                response_handler.contains("complete_pending_request(&scoped(base)"),
                "the storage-response completion must scope the shared correlation base \
                 by the RESPONDING delegate; completing under the bare base is B1, and \
                 route_response would then no longer mirror production"
            );
        }
    }

    /// Byte offsets of `name(` calls in the code of `src`, outside comments
    /// and literals. Skips the `fn name(` definition.
    fn code_calls(src: &str, name: &str) -> Vec<usize> {
        use crate::util::{lex, Lexeme};
        let kinds = lex(src);
        let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        src.match_indices(&format!("{name}("))
            .map(|(at, _)| at)
            .filter(|&at| kinds[at] == Lexeme::Code)
            .filter(|&at| at == 0 || !is_ident(src.as_bytes()[at - 1]))
            .filter(|&at| {
                let before = src[..at].trim_end();
                let is_def = before.ends_with("fn")
                    && before.len() > 2
                    && !is_ident(before.as_bytes()[before.len() - 3]);
                !is_def
            })
            .collect()
    }

    /// The [`code_calls`] of `name` that are not inside a `defer(move ||`
    /// closure.
    fn calls_outside_defer(src: &str, name: &str) -> Vec<usize> {
        use crate::util::{lex, Lexeme};
        let kinds = lex(src);
        // Each closure spans `defer(` to its matching `)`, counting only
        // delimiters in code. Matching the call's parens rather than finding
        // the first `});` keeps a nested `ROOMS.with_mut(|r| { … });` from
        // ending the span early.
        let spans: Vec<(usize, usize)> = src
            .match_indices("defer(move ||")
            .filter(|&(at, _)| kinds[at] == Lexeme::Code)
            .filter_map(|(at, _)| {
                let open = at + "defer".len();
                let mut depth = 0i32;
                for (i, c) in src.bytes().enumerate().skip(open) {
                    if kinds[i] != Lexeme::Code {
                        continue;
                    }
                    match c {
                        b'(' | b'{' | b'[' => depth += 1,
                        b')' | b'}' | b']' => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        return Some((open, i));
                    }
                }
                None
            })
            .collect();
        code_calls(src, name)
            .into_iter()
            .filter(|&at| !spans.iter().any(|&(s, e)| s < at && at < e))
            .collect()
    }

    /// The common shape: the writer runs inside the sender's `defer`.
    #[test]
    fn calls_outside_defer_accepts_a_call_inside_the_closure() {
        let src = "fn send() {\n    crate::util::defer(move || {\n        mark_needs_sync(room);\n        save_outbound_dm_now(room, plaintext);\n    });\n}\n";
        assert!(calls_outside_defer(src, "save_outbound_dm_now").is_empty());
    }

    /// A call after the closure ends runs synchronously in the caller.
    #[test]
    fn calls_outside_defer_flags_a_call_after_the_closure() {
        let src = "fn send() {\n    crate::util::defer(move || {\n        mark_needs_sync(room);\n    });\n    save_outbound_dm_now(room, plaintext);\n}\n";
        let at = src.find("save_outbound_dm_now(").unwrap();
        assert_eq!(calls_outside_defer(src, "save_outbound_dm_now"), vec![at]);
    }

    /// A nested closure's `});` inside the `defer` must not end its span.
    /// Both real senders have this shape (`ROOMS.with_mut(|rooms| { … });`
    /// before the cache write).
    #[test]
    fn calls_outside_defer_accepts_a_call_after_a_nested_closure() {
        let src = "fn send() {\n    crate::util::defer(move || {\n        let ok = ROOMS.with_mut(|r| {\n            r.insert(dm);\n            true\n        });\n        if ok {\n            save_outbound_dm_now(room, plaintext);\n        }\n    });\n}\n";
        assert!(calls_outside_defer(src, "save_outbound_dm_now").is_empty());
    }

    /// The definition is not a call.
    #[test]
    fn calls_outside_defer_skips_the_definition() {
        let src = "pub fn save_outbound_dm_now(\n    room: VerifyingKey,\n) {\n    OUTBOUND_DMS.with_mut(|c| c.insert(room));\n}\n";
        assert!(calls_outside_defer(src, "save_outbound_dm_now").is_empty());
    }

    /// Mutation check on a real sender: `send_structured_dm`'s cache write,
    /// moved from inside its `defer` to just after the closure, is caught.
    #[test]
    fn calls_outside_defer_flags_send_structured_dm_with_the_write_moved_out() {
        let prod = crate::util::source_scan::production_only(include_str!("../direct_messages.rs"));
        assert!(calls_outside_defer(&prod, "save_outbound_dm_now").is_empty());

        let call = "save_outbound_dm_now(\n                room,\n                self_id,\n                peer,\n                purge_token,\n                dm_timestamp,\n                plaintext_for_cache,\n            );\n";
        let at = prod.find(call).expect("send_structured_dm's cache write");
        // The `defer` statement's terminator, at its own indentation.
        let terminator = "\n    });\n";
        let end = at + prod[at..].find(terminator).unwrap() + terminator.len();
        let moved = format!(
            "{}{}{call}{}",
            &prod[..at],
            &prod[at + call.len()..end],
            &prod[end..]
        );
        assert_eq!(
            calls_outside_defer(&moved, "save_outbound_dm_now"),
            vec![end - call.len()]
        );
    }

    /// These writers touch a GlobalSignal without deferring, so each caller
    /// must run them inside a `defer` closure (dioxus-signal-safety.md).
    /// `save_outbound_dm_now` must not defer internally: it has to land in
    /// the macrotask that adds the DM to `ROOMS` (direct-messages.md, Save
    /// path). Whole files are scanned, not `production_only`, which would cut
    /// this file at its `mod tests` and miss the `hydrate_*` wrappers below
    /// it; no test calls these writers outside a string literal.
    #[test]
    fn defer_only_writers_are_called_inside_defer() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let files: Vec<_> = crate::util::source_scan::rust_files(&root)
            .into_iter()
            .map(|path| {
                let src = std::fs::read_to_string(&path).expect("readable source file");
                (path, src)
            })
            .collect();
        for name in [
            "save_outbound_dm_now",
            "hydrate_outbound_dms_cache_now",
            "hydrate_hidden_dm_threads_now",
        ] {
            let mut calls = 0;
            for (path, src) in &files {
                calls += code_calls(src, name).len();
                assert!(
                    calls_outside_defer(src, name).is_empty(),
                    "{}: {name} called outside a defer closure; it writes a \
                     GlobalSignal synchronously (dioxus-signal-safety.md)",
                    path.display()
                );
            }
            assert!(calls > 0, "no call of {name} found; the pin is vacuous");
        }
    }
}

/// Remove a `room_owner_vk` from the per-session ensure-subscription dedup
/// map so a future caller can retry. Used when the previous attempt failed
/// (transport error or delegate-side rejection) — without this, a single
/// transient failure poisoned the in-memory map for the rest of the
/// session and the owner's delegate stayed unsubscribed, which was the
/// owner-side root cause of Bug #6.
///
/// The clear is EPOCH-AWARE: it only removes the entry when the slot is
/// still owned by `owner_request_id`, i.e. the call doing the clearing is
/// the one that last claimed the slot. If a newer call (e.g. one armed by
/// the reconnect dedup-reset, freenet/river#277) has since re-claimed and
/// succeeded, this slow loser's clear is a no-op and the newer success
/// marker survives — preventing the redundant repeat `EnsureRoomSubscription`
/// calls codex flagged on PR #364.
fn clear_ensure_subscription_sent(room_owner_vk: &RoomKey, owner_request_id: RequestId) {
    if let Ok(mut sent) = ENSURE_SUBSCRIPTION_SENT.lock() {
        if sent.get(room_owner_vk) == Some(&owner_request_id) {
            sent.remove(room_owner_vk);
        }
    }
}

/// Idempotent helper: ask the chat delegate to subscribe to a room
/// contract, but only if we haven't already done so this session.
///
/// Returns `Ok(true)` if the delegate ACKed a fresh subscription, `Ok(false)`
/// if it was a no-op because the subscription already succeeded this session.
/// On any failure the per-session dedup entry is cleared so a follow-up call
/// (e.g. after a subsequent `StoreSigningKey`) can retry. This matters
/// because the delegate refuses `EnsureRoomSubscription` if the owner
/// signing key is not on file, and the load-rooms path can race
/// `StoreSigningKey` against `EnsureRoomSubscription` (Bug #6).
pub(crate) async fn ensure_room_subscription_once(
    room_owner_vk: RoomKey,
    contract_id: [u8; 32],
) -> Result<bool, String> {
    // Fresh per-call request_id, generated BEFORE claiming the slot so it can
    // be recorded as the slot's owner. It serves two purposes: (1) the
    // pending-request registry doesn't collide if the dedup gets cleared
    // mid-flight (a previous call timed out, the slot was reclaimed, and a
    // late-arriving response for the previous epoch would otherwise resolve
    // the new call with stale bytes — PR #276 review feedback); (2) it makes
    // the failure-path clear epoch-aware so a slow loser can't erase a newer
    // call's success marker (codex review on PR #364).
    let request_id = generate_request_id();
    {
        let mut sent = ENSURE_SUBSCRIPTION_SENT
            .lock()
            .map_err(|e| format!("Failed to lock ensure-subscription dedup set: {e}"))?;
        if sent.contains_key(&room_owner_vk) {
            return Ok(false);
        }
        sent.insert(room_owner_vk, request_id);
    }

    let req = ChatDelegateRequestMsg::EnsureRoomSubscription {
        room_owner_vk,
        request_id,
        contract_id,
    };

    // Await the delegate's response so a delegate-side rejection (e.g.
    // "no signing key on file") clears the dedup entry and lets a retry
    // happen later in this session.
    let response = match send_delegate_request(req).await {
        Ok(resp) => resp,
        Err(e) => {
            clear_ensure_subscription_sent(&room_owner_vk, request_id);
            return Err(e);
        }
    };

    match response {
        ChatDelegateResponseMsg::EnsureRoomSubscriptionResponse { result, .. } => match result {
            Ok(()) => Ok(true),
            Err(e) => {
                clear_ensure_subscription_sent(&room_owner_vk, request_id);
                Err(format!("Delegate refused EnsureRoomSubscription: {e}"))
            }
        },
        other => {
            clear_ensure_subscription_sent(&room_owner_vk, request_id);
            Err(format!(
                "Unexpected response for EnsureRoomSubscription: {}",
                crate::components::app::freenet_api::response_handler::describe_delegate_response(
                    &other
                )
            ))
        }
    }
}

/// Fire a `ListRequest` to enumerate the current delegate's stored keys
/// without waiting for the response. The `ListResponse` is handled in
/// `response_handler.rs`, which spawns the per-room load orchestration
/// (freenet/river#345 / #65). Firing rather than awaiting avoids the deadlock
/// described in `set_up_chat_delegate`: the response arrives through the same
/// message loop that called us.
///
/// Replaces the old single-blob `GetRequest{rooms_data}` load: rooms are now
/// stored as independent `room:<vk>` keys (+ `rooms_meta`), so the load path
/// must first discover which keys exist before fetching them.
async fn fire_list_rooms_request() {
    info!("Firing ListRequest to enumerate delegate keys for room load");

    // freenet/river#397 review 11: this runs in `set_up_chat_delegate`'s
    // continuation, ACROSS an awaited send. Capture the attempt so its failure
    // writes (below) gate on still-current — a reconnect that fires
    // `begin_load_attempt` mid-send must not get a stale LoadFailed.
    let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);

    let request = ChatDelegateRequestMsg::ListRequest;

    // Serialize and send the request without waiting for response
    let mut payload = Vec::new();
    if let Err(e) = ciborium::ser::into_writer(&request, &mut payload) {
        error!("Failed to serialize list-rooms request: {}", e);
        // The list never leaves, so no ListResponse starts a worker. Record
        // the failure and settle LoadFailed now, cached rooms included:
        // leaving `Loading` holds the pill until the hard-max.
        mark_fetch_failure_if_current(attempt);
        set_load_state_if_current(attempt, RoomsLoadState::LoadFailed);
        return;
    }

    // Reuse the session-cached delegate key (freenet/river#246) — re-hashing
    // the 710 KB delegate WASM here on every call was a per-request fixed
    // cost that, multiplied across the cold-open burst, contributed
    // measurably to the memory peak. The delegate code is invariant for
    // the session, so the key only needs to be computed once.
    let delegate_key = CHAT_DELEGATE_KEY.clone();

    let app_msg = freenet_stdlib::prelude::ApplicationMessage::new(payload);

    note_delegate_send();
    let delegate_request = DelegateOp(DelegateRequest::ApplicationMessages {
        key: delegate_key,
        params: Parameters::from(Vec::<u8>::new()),
        inbound: vec![freenet_stdlib::prelude::InboundDelegateMsg::ApplicationMessage(app_msg)],
    });

    // Send without waiting for response
    LIST_OUTSTANDING.store(attempt.wrapping_add(1), Ordering::Relaxed);
    let api_result = {
        let mut web_api = WEB_API.write();
        if let Some(api) = web_api.as_mut() {
            api.send(delegate_request).await
        } else {
            Err(freenet_stdlib::client_api::Error::ConnectionClosed)
        }
    };

    if let Err(e) = api_result {
        let _ = claim_outstanding_list(&LIST_OUTSTANDING, attempt);
        error!("Failed to send list-rooms request: {}", e);
        // The send itself failed, so no response will start a worker. Record
        // the failure and settle LoadFailed now, cached rooms included.
        mark_fetch_failure_if_current(attempt);
        set_load_state_if_current(attempt, RoomsLoadState::LoadFailed);
    } else {
        info!("List-rooms request sent, response will be handled by message loop");
    }
}

/// Load rooms from the delegate storage (with response waiting - use outside message loop only)
#[allow(dead_code)]
pub async fn load_rooms_from_delegate() -> Result<(), String> {
    info!("Loading rooms from delegate storage");

    // Create a get request for the rooms data
    let request = ChatDelegateRequestMsg::GetRequest {
        key: ChatDelegateKey::new(ROOMS_STORAGE_KEY.to_vec()),
    };

    // Send the request to the delegate
    match send_delegate_request(request).await {
        Ok(_) => {
            info!("Sent request to load rooms from delegate");
            Ok(())
        }
        Err(e) => {
            warn!("Failed to load rooms from delegate: {}", e);
            // Don't fail the app if we can't load rooms
            Ok(())
        }
    }
}

/// Coalescing state for `save_rooms_to_delegate`. The whole point is
/// to keep cold-start bursts (many rooms' GET responses + catch-up
/// deltas each firing their own `spawn_local(save_rooms_to_delegate())`)
/// from each re-cloning the entire `ROOMS` map and re-serializing it
/// — freenet/river#246. See [`CoalesceState`] and [`coalesce_save`]
/// for the shared pattern (also used by [`save_outbound_dms_to_delegate`]).
static ROOMS_SAVE_STATE: CoalesceState = CoalesceState::new();

/// Maximum read-merge-write CAS attempts for a single rooms save. A retry
/// happens only when another writer advances the key between our read and our
/// store, so convergence normally takes 1–2 iterations even with several tabs
/// writing; the cap only guards against a pathological hot-loop of competing
/// writers.
const ROOMS_CAS_MAX_ATTEMPTS: u32 = 8;

/// Save rooms to the delegate storage.
///
/// Coalesced via [`coalesce_save`]: a chain of N rapid callers (e.g.
/// every per-room state notification on cold open) produces at most 2
/// actual saves. The expensive `ROOMS.read().clone()` +
/// `ciborium::ser::into_writer` happens inside
/// [`do_save_rooms_to_delegate`] and therefore only runs when a save
/// actually executes, not once per queued caller.
///
/// Callers must have mutated `ROOMS` (and/or `CURRENT_ROOM`) before
/// invoking; `Ok(())` guarantees the post-mutation snapshot was
/// persisted (either by this call's loop or by a concurrent caller's
/// catch-up that covered our snapshot — see `coalesce_save` for the
/// queued-caller propagation invariant).
pub async fn save_rooms_to_delegate() -> Result<(), String> {
    coalesce_save(&ROOMS_SAVE_STATE, "Rooms", || {
        do_save_rooms_to_delegate(false)
    })
    .await
}

/// Save rooms, bypassing the room-state snapshot debounce
/// (freenet/river#533).
///
/// Ordinary saves defer a cache-only change for up to
/// [`ROOM_SNAPSHOT_MIN_INTERVAL_MS`]. If the tab goes away while a change is
/// deferred, that snapshot would otherwise sit unwritten until the room next
/// changes — which for a quiet room could be never, leaving a stale cache and a
/// stale unread badge. Call this when the tab is being hidden or torn down so
/// the deferred snapshot lands.
///
/// This never affects correctness of key material: critical fields are written
/// immediately by the normal path and never wait for a flush.
pub async fn flush_rooms_to_delegate() -> Result<(), String> {
    coalesce_save(&ROOMS_SAVE_STATE, "Rooms(flush)", || {
        do_save_rooms_to_delegate(true)
    })
    .await
}

/// Minimum interval between writes that carry ONLY room-state cache changes
/// (freenet/river#533). A new chat message mutates `room_state`, which changes
/// the whole serialized `RoomData` and used to force a full re-encrypt +
/// rewrite of that room's delegate blob for EVERY member. Measured on
/// try.freenet.org: ~373 KiB rewritten per member per message, ~306 MiB/hour of
/// node disk writes.
///
/// Safe to delay because `room_state` is a CACHE — the room contract is the
/// authoritative replica, so a snapshot up to this stale only costs a slightly
/// colder start. Critical fields bypass this entirely; see [`critical_hash`].
const ROOM_SNAPSHOT_MIN_INTERVAL_MS: f64 = 5.0 * 60.0 * 1000.0;

fn now_ms() -> f64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as f64)
            .unwrap_or(0.0)
    }
}

/// Whether a cache-only change may be deferred, given how long ago this room
/// was last written (freenet/river#533).
///
/// Split out as a pure function so the boundary and clock-skew behaviour is
/// unit-testable without a time source.
///
/// `elapsed_ms` comes from `now_ms()`, which is a WALL clock
/// (`js_sys::Date::now()`), not a monotonic one — it can jump backwards on an
/// NTP correction or after the machine sleeps. A negative (or NaN) elapsed must
/// therefore fail SAFE toward writing: treating it as "the interval hasn't
/// passed yet" would strand the snapshot until the clock caught back up, which
/// could be arbitrarily long. Writing early is always correct and only costs
/// I/O, so every non-finite or negative case resolves to "write now".
fn should_defer_cache_only_save(elapsed_ms: f64) -> bool {
    elapsed_ms.is_finite() && (0.0..ROOM_SNAPSHOT_MIN_INTERVAL_MS).contains(&elapsed_ms)
}

/// Hash of the room's UNRECOVERABLE fields — everything persisted EXCEPT the
/// reconstructible cache (`room_state`, `last_read_message_id`).
///
/// Computed structurally, by blanking the two cache fields on a clone and
/// hashing the rest, rather than by listing the critical fields. That direction
/// is deliberate and load-bearing: a field added to `RoomData` later is
/// automatically treated as CRITICAL (written immediately) instead of silently
/// inheriting the 5-minute debounce. Getting that backwards could delay
/// persisting key material, and `self_sk` cannot be re-derived from the network
/// — losing it loses the user's identity in that room.
pub(crate) fn critical_hash(room_data: &RoomData) -> Option<u64> {
    let mut probe = room_data.clone();
    probe.room_state = Default::default();
    probe.last_read_message_id = None;
    let mut buf = Vec::new();
    ciborium::ser::into_writer(&probe, &mut buf).ok()?;
    Some(content_hash(&buf))
}

/// What we last persisted for a room key, so a save only writes the rooms that
/// actually changed. Per-room isolation: a change to room X never rewrites room
/// R's key, so it can't resurrect R's tombstone (freenet/river#345 round-9).
#[derive(Clone, Copy, PartialEq, Debug)]
enum SavedSlot {
    /// Last-saved content hash of the room's serialized `RoomData`, plus the
    /// hash of just its critical fields and when we last wrote it, so a
    /// cache-only change can be deferred (freenet/river#533).
    Present {
        /// Hash of the FULL serialized `RoomData`.
        content: u64,
        /// Hash of the unrecoverable subset. `None` if the critical projection
        /// failed to serialize, which forces the write (fail-safe).
        critical: Option<u64>,
        /// `now_ms()` at the last write of this room's key that actually
        /// persisted NEW bytes this session, or `None` if no such write has
        /// happened yet — in which case there is nothing to defer against and
        /// the next cache-only change must be written immediately
        /// (freenet/river#629).
        written_at_ms: Option<f64>,
    },
    /// We've persisted this room as a tombstone (the user left it).
    Tombstone,
    /// The per-room load read this content from the delegate and this tab has
    /// written nothing for the room yet (freenet/river#757). Distinct from
    /// `Present` so the first write after it still counts as the session's
    /// first ([`slot_after_write`]), which must not arm the debounce
    /// (freenet/river#629).
    Loaded {
        /// Hash of the loaded `RoomData`, serialized as the save serializes it.
        content: u64,
    },
}

thread_local! {
    /// Last-persisted state per per-room key, keyed by owner VK. Diffed each
    /// save so only changed rooms are written. Per-session; starts empty and
    /// is seeded by the per-room load from what it read
    /// ([`seed_saved_slots_from_load`], freenet/river#757). The seed is the
    /// hash of each loaded `RoomData` as the save would serialize it, NOT of the
    /// raw stored bytes, so a room whose serialized form hydration changed
    /// (e.g. `regenerate_contract_key`, `remove_unverifiable_messages`) still
    /// differs from its baseline and is written. Before the seed, the first
    /// save after a load re-read every room's full value just to find it
    /// unchanged.
    ///
    /// Neither the seed nor the first write of a session may arm the snapshot
    /// debounce: between freenet/river#534 and #629 the redundant load-time
    /// write stamped `written_at_ms`, so the state arriving from the network
    /// moments later was deferred and usually never written. The seed is a
    /// [`SavedSlot::Loaded`], which carries no write time and keeps the next
    /// write the session's first ([`is_first_write_of_session`]), and
    /// [`slot_after_write`] refuses to arm the window on a session's first
    /// write. Do not weaken either without re-reading #629.
    static ROOM_SLOT_STATE: std::cell::RefCell<HashMap<VerifyingKey, SavedSlot>> =
        std::cell::RefCell::new(HashMap::new());
    /// Last-persisted content hash of the `rooms_meta` value.
    static META_SLOT_HASH: std::cell::RefCell<Option<u64>> = const { std::cell::RefCell::new(None) };
    /// Rooms the user EXPLICITLY rejoined this session (cleared the tombstone +
    /// re-added). Only an explicit rejoin may overwrite a remote `Tombstone`
    /// slot with `Present`; a background content update to a remotely-left room
    /// adopts the leave rather than resurrecting it (freenet/river#345 round-9).
    ///
    /// **freenet/river#590 widens this deliberately, and narrows round-9's
    /// guarantee.** A ranked MERGE resurrection now also marks the room rejoined
    /// (see `MergeRanks::resurrected`), because the ranked model cannot cross the
    /// session boundary — `MergeRanks` is never persisted and `RoomSlot::Tombstone`
    /// carries no rank — so without it the save path answers `AbortAdoptLeave`
    /// and the room, correctly restored in memory, stays tombstoned on the
    /// delegate for good.
    ///
    /// The cost, stated rather than inherited silently: a leave performed in
    /// ANOTHER TAB during the legacy fan-out can now be overwritten by a legacy
    /// generation's `Present`, which is precisely the case round-9 bought
    /// `AbortAdoptLeave` to prevent. It is the right trade under this change's
    /// own asymmetry — a resurrected room can be left again, a deleted `self_sk`
    /// cannot be recovered — but it IS a narrowing, and a future change that
    /// widens the marking further should re-argue it here.
    static REJOINED_THIS_SESSION: std::cell::RefCell<HashSet<VerifyingKey>> =
        std::cell::RefCell::new(HashSet::new());
}

/// Record what the per-room load just read from the CURRENT delegate as this
/// session's saved baseline, so the save that follows the load skips every
/// room hydration left unchanged (freenet/river#757).
///
/// Without this the first save re-read every room's full value with a
/// `GetVersionedRequest` (up to 2.3 MB per room, ~3.3 MB for a 4-room
/// account) only to find the bytes it was about to store already there. A
/// plain `GetRequest` returns no generation, so the load cannot hand the save
/// a CAS generation to reuse; recording "the delegate holds exactly this"
/// removes the read instead.
///
/// The baseline is the content hash of each loaded `RoomData` serialized
/// exactly as the save serializes it, so a room that hydration DID change
/// (`regenerate_contract_key`, `remove_unverifiable_messages`, a merge with a
/// copy already in memory) hashes differently and is still written, through
/// the usual read-merge-write CAS. That is the case `ROOM_SLOT_STATE`'s doc
/// warns about, and why only the hydrated result is compared, never the raw
/// stored bytes.
///
/// The seed is [`SavedSlot::Loaded`], which keeps freenet/river#629 intact:
/// the first write after it is persisted immediately and, being the session's
/// first write for the room, does not arm the debounce, exactly as when there
/// was no entry. A room whose blob still lacks `self_vk` is not seeded, so the
/// save's `self_vk` backfill still reaches it. Existing entries are left alone: on a
/// reconnect's re-load they describe what this tab itself last wrote, and
/// their write time is what the #534 debounce runs on.
pub(crate) fn seed_saved_slots_from_load(
    slots: &[(VerifyingKey, RoomSlot)],
    meta: Option<&RoomsMeta>,
) {
    ROOM_SLOT_STATE.with(|c| {
        let mut saved = c.borrow_mut();
        for (vk, slot) in slots {
            let entry = match slot {
                RoomSlot::Present(room_data) => {
                    // The save chokepoint backfills `self_vk` into a blob that
                    // predates it (`reconcile_room_present`). Leave such a room
                    // unseeded so the save still writes it once and the
                    // backfill progresses as before.
                    if room_data.self_vk.is_none() && room_data.signing_key().is_some() {
                        continue;
                    }
                    let mut buf = Vec::new();
                    if ciborium::ser::into_writer(room_data.as_ref(), &mut buf).is_err() {
                        // No baseline: the save then writes it, as before.
                        continue;
                    }
                    SavedSlot::Loaded {
                        content: content_hash(&buf),
                    }
                }
                RoomSlot::Tombstone => SavedSlot::Tombstone,
            };
            saved.entry(*vk).or_insert(entry);
        }
    });
    if let Some(meta) = meta {
        let mut buf = Vec::new();
        if ciborium::ser::into_writer(meta, &mut buf).is_ok() {
            META_SLOT_HASH.with(|c| {
                c.borrow_mut().get_or_insert(content_hash(&buf));
            });
        }
    }
}

/// Record that the user explicitly rejoined `owner_vk` this session. Called
/// from the invitation-accept and identity-import rejoin paths (the sites that
/// clear the room's tombstone). See [`REJOINED_THIS_SESSION`].
///
/// Also drops any `ROOM_SLOT_STATE` content-hash entry for the room so the next
/// save re-evaluates it unconditionally — without this, a content-hash that
/// happens to match a previously-skipped/aborted save could `continue` past the
/// room and never overwrite a remote `Tombstone` with the rejoin (code-first
/// review).
pub fn mark_room_rejoined(owner_vk: VerifyingKey) {
    REJOINED_THIS_SESSION.with(|s| {
        s.borrow_mut().insert(owner_vk);
    });
    ROOM_SLOT_STATE.with(|c| {
        c.borrow_mut().remove(&owner_vk);
    });
    // freenet/river#590: drop any tombstone rank the room carried. `removed_rooms`
    // has two clearers outside the merge (the explicit-rejoin paths in
    // `get_response.rs` and `members.rs`, which both call this), and a rank left
    // behind would suppress a later legitimate `Present` if the room is evicted
    // again. Both halves of the tombstone record must be cleared together.
    with_identity_source_ranks(|ranks| {
        ranks.tombstone.remove(&owner_vk.to_bytes());
    });
}

/// Forget that `owner_vk` was rejoined this session. Called when the user leaves
/// the room, so a later background content update doesn't resurrect a room left
/// elsewhere on the strength of a stale rejoin flag (skeptical/big-picture
/// review: `REJOINED_THIS_SESSION` must mean "rejoined more recently than the
/// last leave", not "rejoined at some point this session"). The save loop also
/// clears the flag once the rejoin has actually been persisted as `Present`.
pub fn clear_room_rejoined(owner_vk: &VerifyingKey) {
    REJOINED_THIS_SESSION.with(|s| {
        s.borrow_mut().remove(owner_vk);
    });
    // freenet/river#590: an in-session leave is AUTHORITATIVE, and saying so
    // explicitly is what makes `presence_survives_tombstone`'s
    // `unwrap_or(SOURCE_RANK_AUTHORITATIVE)` a defensive default rather than the
    // load-bearing mechanism. Without this, a legacy generation's tombstone for
    // the same room — a source that AGREES with the leave — records ITS rank
    // over the unranked entry, and a higher-ranked `Present` then resurrects the
    // room and the re-save persists it. Paired with the leave site the same way
    // `mark_identity_source_authoritative` is.
    with_identity_source_ranks(|ranks| {
        ranks.tombstone.insert(
            owner_vk.to_bytes(),
            crate::room_data::SOURCE_RANK_AUTHORITATIVE,
        );
    });
}

fn content_hash(bytes: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write(bytes);
    h.finish()
}

/// What a CAS write actually did.
///
/// `Unchanged` is deliberately NOT folded into `Stored`: it means the delegate
/// already held byte-for-byte what we reconciled, so no new state was
/// persisted. The distinction buys two separate things — it lets the caller
/// skip a pointless ~373 KiB rewrite (freenet/river#533), and it records a
/// slot that carries no write timestamp. It is NOT what fixes
/// freenet/river#629 on its own; see [`slot_after_write`], which refuses to
/// arm the debounce on the first write of a session whether or not the bytes
/// compared equal.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CasWriteOutcome {
    /// New bytes were persisted.
    Stored,
    /// The delegate already held these exact bytes; no store was issued.
    Unchanged,
    /// The reconcile declined to write (e.g. adopting a remote tombstone).
    Aborted,
}

/// What to record in [`ROOM_SLOT_STATE`] after a per-room CAS write.
///
/// Pulled out as a pure function on purpose: this mapping IS the
/// freenet/river#629 fix, and inlined at the call site it sat behind a
/// websocket and two Dioxus signals, so no test could have failed if it
/// regressed. Keep it testable.
///
/// `first_write_of_session` is `true` when this room had no
/// [`ROOM_SLOT_STATE`] entry before this save, or only the load's
/// [`SavedSlot::Loaded`] seed (freenet/river#757). Because that map is a
/// `thread_local` starting empty on every page load, the case that matters is
/// the load-time echo of the snapshot we just HYDRATED: a write carrying no
/// room state we did not already have. Arming the window on it is
/// freenet/river#629, where the genuinely fresh state landing seconds later
/// was deferred and, for any session shorter than
/// [`ROOM_SNAPSHOT_MIN_INTERVAL_MS`], never written at all.
///
/// It is deliberately not ONLY the hydration echo, and the flag is not a
/// claim that it is (skeptical review). Two other writes have no prior slot:
/// a room created this session, and an explicit rejoin, which
/// [`mark_room_rejoined`] clears the slot for on purpose so the next save
/// re-evaluates. Both are then allowed one un-debounced cache-only write
/// before the window re-arms. That is bounded at one extra write per event
/// and errs toward writing, so it cannot resurrect freenet/river#534's
/// unbounded write amplification; erring the other way would resurrect #629.
///
/// This deliberately does NOT depend on the bytes being equal. An earlier cut
/// of the fix armed the clock unless the CAS proved the stored bytes identical,
/// which quietly failed for the one persisted field with a nondeterministic
/// encoding (`RoomData::invitation_secrets`, a `HashMap`): its CBOR key order
/// follows each `HashMap`'s own random seed, so a re-serialized hydrate does
/// not reproduce the on-disk byte order and the room silently kept the bug.
/// That field is now a `BTreeMap` so the encoding is canonical, but the
/// arming rule must not rest on that — serialization determinism is an easy
/// property to lose again, and losing it here would fail silently.
fn slot_after_write(
    outcome: CasWriteOutcome,
    first_write_of_session: bool,
    content: u64,
    critical: Option<u64>,
    now_ms: f64,
) -> SavedSlot {
    match outcome {
        // The delegate already held these exact bytes: nothing was persisted,
        // so there is nothing to defer against.
        CasWriteOutcome::Unchanged => SavedSlot::Present {
            content,
            critical,
            written_at_ms: None,
        },
        // The load-time echo of the hydrated snapshot. It carries no room
        // state we did not already have, so it must not start the window.
        CasWriteOutcome::Stored if first_write_of_session => SavedSlot::Present {
            content,
            critical,
            written_at_ms: None,
        },
        // A real write driven by new state: arm the window, which is what
        // keeps freenet/river#534's write-amplification fix in force.
        CasWriteOutcome::Stored => SavedSlot::Present {
            content,
            critical,
            written_at_ms: Some(now_ms),
        },
        // The reconcile adopted a remote tombstone (freenet/river#345
        // round-9): record what the delegate actually holds, not a phantom
        // Present that could later content-hash-skip a genuine rejoin.
        CasWriteOutcome::Aborted => SavedSlot::Tombstone,
    }
}

/// What a save does with one present room, given what was last persisted for
/// it (`prev`) and the room's current content and critical hashes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PresentSaveDecision {
    /// The delegate already holds this content — no read, no write. Also what
    /// a room the load seeded and hydration left alone gets (freenet/river#757).
    Unchanged,
    /// A cache-only change inside the snapshot interval (freenet/river#533).
    Defer,
    /// Read-merge-write it now.
    Write,
}

/// Whether a write for a room whose last-persisted slot was `prev` is this
/// session's first for it: nothing recorded, or only the load's seed
/// (freenet/river#757). See [`slot_after_write`] for why that matters (#629).
fn is_first_write_of_session(prev: Option<SavedSlot>) -> bool {
    matches!(prev, None | Some(SavedSlot::Loaded { .. }))
}

/// Pure form of the per-room save decision, so the dedupe, the #533 debounce
/// and the #757 load seed can be tested without a websocket.
fn present_save_decision(
    prev: Option<SavedSlot>,
    content: u64,
    critical: Option<u64>,
    force_flush: bool,
    now_ms: f64,
) -> PresentSaveDecision {
    // Unchanged since the last write (or since the load read it) — nothing to
    // do.
    if let Some(SavedSlot::Present { content: saved, .. } | SavedSlot::Loaded { content: saved }) =
        prev
    {
        if saved == content {
            return PresentSaveDecision::Unchanged;
        }
    }

    // Something changed. Decide whether it must be written NOW or can ride
    // the snapshot cadence (freenet/river#533).
    //
    // Write immediately when the UNRECOVERABLE fields changed, when this is
    // a room we haven't written this session, when the previous slot was a
    // tombstone (a rejoin), when the caller asked for a flush, or when the
    // critical projection failed to serialize. Only a pure `room_state` /
    // `last_read_message_id` change on an already-persisted room is
    // deferred, and only until the interval elapses.
    //
    // Deferring is safe ONLY for the cache: `room_state` is replicated in
    // the room contract, so a stale snapshot costs a colder start and never
    // loses data. `self_sk` cannot be re-derived from the network, which is
    // why it must never fall into this branch.
    if !force_flush {
        if let Some(SavedSlot::Present {
            critical: saved_critical,
            written_at_ms: Some(written_at_ms),
            ..
        }) = prev
        {
            let cache_only_change = critical.is_some() && saved_critical == critical;
            if cache_only_change && should_defer_cache_only_save(now_ms - written_at_ms) {
                return PresentSaveDecision::Defer;
            }
        }
    }
    PresentSaveDecision::Write
}

/// Generic read-merge-write CAS for a single delegate key (freenet/river#345).
///
/// `reconcile(current)` receives the delegate's current value (`None` if
/// absent) and returns `Ok(Some(bytes))` to store, `Ok(None)` to abort the
/// write as a no-op (e.g. adopt a remote tombstone), or `Err` to fail. On a CAS
/// `Conflict` (another writer advanced the key between our read and store) it
/// re-reads and re-reconciles. `get_versioned`/`cas_store` are injected so the
/// loop is unit-testable without the websocket.
///
/// Reports what actually happened as a [`CasWriteOutcome`]. The caller needs
/// the distinction to avoid recording a "we persisted Present" cache entry for
/// a key the delegate still holds as a `Tombstone` (code-first review: abort
/// poisoned `ROOM_SLOT_STATE` and could later skip a needed rejoin write).
async fn cas_write_key<R, G, GFut, S, SFut>(
    mut reconcile: R,
    get_versioned: G,
    mut cas_store: S,
) -> Result<CasWriteOutcome, String>
where
    R: FnMut(Option<&[u8]>) -> Result<Option<Vec<u8>>, String>,
    G: Fn() -> GFut,
    GFut: std::future::Future<Output = Result<(Option<Vec<u8>>, u64), String>>,
    S: FnMut(Vec<u8>, u64) -> SFut,
    SFut: std::future::Future<Output = Result<CasStoreResult, String>>,
{
    for _ in 0..ROOMS_CAS_MAX_ATTEMPTS {
        let (current, generation) = get_versioned().await?;
        let to_store = match reconcile(current.as_deref())? {
            Some(bytes) => bytes,
            None => return Ok(CasWriteOutcome::Aborted),
        };
        // Storing X over X is a no-op that is not free: it rewrites the whole
        // per-room blob (~373 KiB per member, freenet/river#533). Both sides
        // are in hand right here, which is the only place that can tell them
        // apart. This is purely that write-amplification saving — it does NOT
        // decide whether the snapshot debounce is armed, because a byte
        // comparison cannot be trusted to fire (see `slot_after_write`).
        if current.as_deref() == Some(to_store.as_slice()) {
            return Ok(CasWriteOutcome::Unchanged);
        }
        match cas_store(to_store, generation).await? {
            CasStoreResult::Stored { .. } => return Ok(CasWriteOutcome::Stored),
            CasStoreResult::Conflict { .. } => continue,
            CasStoreResult::Failed(e) => return Err(e),
        }
    }
    Err(format!(
        "CAS exceeded {ROOMS_CAS_MAX_ATTEMPTS} attempts under concurrent writers"
    ))
}

/// [`cas_write_key`] bound to a real delegate key over the websocket. See
/// [`CasWriteOutcome`] for what the three results mean.
pub(crate) async fn cas_write_delegate_key<R>(
    key: Vec<u8>,
    reconcile: R,
) -> Result<CasWriteOutcome, String>
where
    R: FnMut(Option<&[u8]>) -> Result<Option<Vec<u8>>, String>,
{
    let get_key = key.clone();
    cas_write_key(
        reconcile,
        move || {
            let key = get_key.clone();
            async move {
                let request = ChatDelegateRequestMsg::GetVersionedRequest {
                    key: ChatDelegateKey::new(key),
                };
                match send_delegate_request(request).await {
                    Ok(ChatDelegateResponseMsg::GetVersionedResponse {
                        value, generation, ..
                    }) => Ok((value, generation)),
                    Ok(other) => Err(format!(
                        "Unexpected response to GetVersioned: {}",
                        crate::components::app::freenet_api::response_handler::describe_delegate_response(&other)
                    )),
                    Err(e) => Err(e),
                }
            }
        },
        move |value, expected| {
            let key = key.clone();
            async move {
                let request = ChatDelegateRequestMsg::CasStoreRequest {
                    key: ChatDelegateKey::new(key),
                    value,
                    expected_generation: expected,
                };
                match send_delegate_request(request).await {
                    Ok(ChatDelegateResponseMsg::CasStoreResponse { result, .. }) => Ok(result),
                    Ok(other) => Err(format!(
                        "Unexpected response to CasStore: {}",
                        crate::components::app::freenet_api::response_handler::describe_delegate_response(&other)
                    )),
                    Err(e) => Err(e),
                }
            }
        },
    )
    .await
}

/// The delegate's current per-room slot, classified for the reconcile decision.
#[derive(Clone, Copy, PartialEq, Debug)]
enum SlotKind {
    Absent,
    Present,
    Tombstone,
}

/// What a `Present` save should do given the delegate's current slot and
/// whether the user explicitly rejoined this room this session. This is the
/// round-9 decision in pure form (unit-testable without a `RoomData`):
/// absent → store; present → CRDT-merge; tombstone + explicit rejoin → store
/// (overwrite the leave); tombstone + background update → abort (adopt the
/// leave, never resurrect a room left elsewhere).
#[derive(Clone, Copy, PartialEq, Debug)]
enum PresentAction {
    StoreFresh,
    MergeState,
    AbortAdoptLeave,
}

fn present_action(kind: SlotKind, explicitly_rejoined: bool) -> PresentAction {
    match kind {
        SlotKind::Absent => PresentAction::StoreFresh,
        SlotKind::Present => PresentAction::MergeState,
        SlotKind::Tombstone if explicitly_rejoined => PresentAction::StoreFresh,
        SlotKind::Tombstone => PresentAction::AbortAdoptLeave,
    }
}

/// Do two copies of the same room disagree about WHO the local user is?
///
/// Only `true` when both copies name an identity and the two names differ.
/// A copy that carries no identity at all (`self_sk` absent and `self_vk`
/// absent — possible once a future River stores the key elsewhere) is not a
/// disagreement, it is a copy with nothing to say, and the callers' "diverged"
/// branches are all lossy (they drop the other copy's state), so silence must
/// not trigger them.
///
/// THE RULE, shared with the identity-conflict guard in `Rooms::merge`:
/// a CONFLICT test treats an unknown identity as no-conflict. `members::
/// swap_room_identity_in_place` deliberately takes the opposite view because it
/// asks a different question — "is this import a CHANGE?" — to which an unknown
/// identity is correctly "yes", since an import always supplies one. Conflict
/// tests treat unknown as no-conflict; change tests treat unknown as changed.
fn identities_diverged(a: &RoomData, b: &RoomData) -> bool {
    match (a.self_verifying_key(), b.self_verifying_key()) {
        (Some(x), Some(y)) => x != y,
        _ => false,
    }
}

/// Reconcile a `Present` save for room `owner_vk` against the delegate's
/// current slot. Returns the `RoomSlot` bytes to store, or `None` to abort
/// (adopt a remote leave on a background update — the round-9 fix).
///
/// THIS IS THE ONLY WRITER OF A POPULATED `room:<b58 owner_vk>` SLOT — the
/// sibling `reconcile_room_tombstone` writes the only other variant, and that
/// one carries no room data at all. So this function is the only thing that
/// puts a room's private identity key (`RoomData::self_sk`) somewhere a
/// delegate re-key can carry it forward. Whatever it omits from the blob does
/// not survive the next delegate WASM bump — silently, with no error on any
/// path. See freenet/river#612, and the pair of tests
/// `self_sk_survives_a_legacy_delegate_migration` /
/// `a_relocated_self_sk_would_not_survive_a_legacy_delegate_migration` in
/// `freenet_api::response_handler`, which drive this function's output through
/// the real migration reader.
///
/// `pub(crate)` solely so those migration tests can use the real writer rather
/// than hand-rolling the blob; nothing outside this module calls it.
pub(crate) fn reconcile_room_present(
    current: Option<&[u8]>,
    owner_vk: &VerifyingKey,
    local: &RoomData,
    explicitly_rejoined: bool,
) -> Result<Option<Vec<u8>>, String> {
    let (kind, remote): (SlotKind, Option<Box<RoomData>>) = match current {
        None => (SlotKind::Absent, None),
        Some(bytes) => match ciborium::from_reader::<RoomSlot, _>(bytes) {
            Ok(RoomSlot::Present(remote)) => (SlotKind::Present, Some(remote)),
            Ok(RoomSlot::Tombstone) => (SlotKind::Tombstone, None),
            Err(e) => return Err(format!("unparseable room slot for {owner_vk:?}: {e}")),
        },
    };

    // The identity the delegate already has recorded for this room, captured
    // before `remote` is consumed by the merge below. Used to stop a save from
    // ERASING it — see the `self_vk` restore after the match.
    let stored_self_vk: Option<VerifyingKey> = remote.as_ref().and_then(|r| r.self_verifying_key());

    let merged: RoomData = match present_action(kind, explicitly_rejoined) {
        PresentAction::AbortAdoptLeave => return Ok(None),
        PresentAction::StoreFresh => local.clone(),
        PresentAction::MergeState => {
            let remote = remote.expect("MergeState implies a Present remote slot");
            // Compared by IDENTITY, not by the raw `Option<SigningKey>`. A
            // stored copy that merely lacks the private key (a blob written by
            // a future River that keeps it elsewhere) is not a DIFFERENT
            // identity, and treating it as one would throw away the remote's
            // state on every save. Unknown on either side therefore means
            // "same identity, merge normally" — the conservative choice, since
            // the alternative discards a concurrent tab's messages.
            if identities_diverged(local, &remote) {
                // Diverged identity for the same room — keep local's
                // (local-authoritative), don't merge the other identity's
                // state, and don't fail the whole save (M1 fix: scoped to this
                // one room rather than wedging all persistence).
                //
                // KNOWN LIMITATION — multi-tab identity-overwrite reversal
                // (freenet/river#420). This branch is last-writer-wins: it keeps
                // whichever identity the SAVING session holds, with no way to
                // tell which of the two identities is NEWER. So after a user
                // replaces a room identity (freenet/river#414,
                // `members.rs::complete_identity_import`), a second tab/device
                // still holding the OLD identity will write it back here as its
                // local copy on its next save, and on the next cold load the
                // stale identity can win — silently undoing the replacement. The
                // proper fix is a persisted, monotonically-increasing
                // identity-generation counter on the per-room slot so this
                // branch can adopt the higher generation instead of the last
                // writer; that is a delegate/persisted-state change tracked in
                // #420 and out of scope for the #414 escape hatch. Until then the
                // overwrite-confirm dialog tells the user to close other sessions
                // for the room first.
                //
                // `self_vk` rides along with this. The save chokepoint derives
                // it from whichever `self_sk` this branch keeps, so a stale tab
                // stamps its stale VERIFYING key too. No change in effect today
                // — the stale private key was already being written beside it,
                // and reads prefer the private key — but it matters for the
                // relocation: after `self_sk` leaves the blob, `self_vk` is the
                // only identity record, so this reversal stops being invisible
                // and becomes the thing that decides who the user is. Deriving
                // the pair together is what keeps them consistent through the
                // reversal; #420's fix (an identity-generation counter) is what
                // stops the reversal itself.
                local.clone()
            } else {
                let mut m = local.clone();
                // Converges when the room's merge refuses the stored copy
                // once (its configuration does not outrank the local one's),
                // as the other local merges do, so the save still stores.
                crate::room_data::merge_converging(
                    &mut m.room_state,
                    &river_core::room_state::ChatRoomParametersV1 { owner: *owner_vk },
                    &remote.room_state,
                )
                .map_err(|e| format!("room_state merge failed: {e}"))?;
                // Union the invitation-carried secrets: a concurrent tab may hold
                // a version this tab lacks, and these are persisted-only recovery
                // state for a private-room invitee before the owner's contract
                // back-fill arrives — local-wins would silently drop the remote's
                // copy (skeptical review). The owner-signed contract blob remains
                // authoritative and supersedes either on next state ingestion.
                for (version, secret) in remote.invitation_secrets {
                    m.invitation_secrets.entry(version).or_insert(secret);
                }
                // The DM purges each tab signed: unioned, so a purge another
                // tab recorded can still be re-published.
                m.own_purges.union(&remote.own_purges);
                // The read marker furthest along in the merged buffer wins, so
                // a tab holding an older marker (a stale legacy copy won its
                // merge, or another tab read further) never rolls the stored
                // one back (freenet/river#801).
                m.last_read_message_id = crate::room_data::furthest_read_marker(
                    &m.room_state.recent_messages.messages,
                    m.last_read_message_id.take(),
                    remote.last_read_message_id,
                );
                m
            }
        }
    };

    // The single chokepoint every per-room save passes through, so this is
    // where `self_vk` is guaranteed to reach storage regardless of which of the
    // many `RoomData` construction sites produced the in-memory copy. Blobs
    // written before the field existed gain it on their next save; nothing else
    // about the blob changes.
    let mut merged = merged;
    merged.backfill_self_vk();

    // Identity must never REGRESS to unknown.
    //
    // Every branch above builds `merged` from `local.clone()`, and
    // `backfill_self_vk` can only derive `self_vk` from a held `self_sk`. So a
    // local copy carrying neither half would serialize `self_vk: None` over the
    // delegate's stored `Some` and erase the only record of who the user is in
    // this room — orphaning it, with nothing left to recover the identity from.
    //
    // Unreachable while every writer stores `self_sk`, which is why this is
    // cheap now. It becomes live exactly when the relocation lands and
    // `self_vk` is the only identity record there is, so the guard goes in
    // before the change that needs it rather than after. Pinned by
    // `a_save_never_erases_a_stored_self_vk`.
    if merged.self_vk.is_none() {
        if let Some(stored) = stored_self_vk {
            merged.self_vk = Some(stored);
        }
    }

    let mut out = Vec::new();
    ciborium::ser::into_writer(&RoomSlot::Present(Box::new(merged)), &mut out)
        .map_err(|e| format!("serialize room slot: {e}"))?;
    Ok(Some(out))
}

/// Reconcile a `Tombstone` (leave) save: write a tombstone unless already one.
fn reconcile_room_tombstone(current: Option<&[u8]>) -> Result<Option<Vec<u8>>, String> {
    if let Some(bytes) = current {
        if matches!(
            ciborium::from_reader::<RoomSlot, _>(bytes),
            Ok(RoomSlot::Tombstone)
        ) {
            return Ok(None);
        }
    }
    let mut out = Vec::new();
    ciborium::ser::into_writer(&RoomSlot::Tombstone, &mut out)
        .map_err(|e| format!("serialize tombstone: {e}"))?;
    Ok(Some(out))
}

/// Reconcile the `rooms_meta` save: this tab's view-prefs are authoritative;
/// absorb notification prefs the delegate has for rooms we don't track so a
/// concurrent tab's setting isn't lost, and the stored order's entries for
/// rooms this tab does not place (except rooms it `left`), at their stored
/// position (freenet/river#802).
///
/// Identity sources (#768 review B3) likewise: this tab speaks for the rooms
/// it `represents` (present or tombstoned in its own `Rooms`); for any other
/// room the stored entry is kept, so a concurrent tab that just migrated a room
/// this tab never loaded does not lose that room's identity provenance
/// (#768 round 2 item 3).
fn reconcile_meta(
    current: Option<&[u8]>,
    local: &RoomsMeta,
    represents: &std::collections::HashSet<VerifyingKey>,
    left: &std::collections::HashSet<VerifyingKey>,
) -> Result<Option<Vec<u8>>, String> {
    let mut merged = local.clone();
    if let Some(bytes) = current {
        if let Ok(remote) = ciborium::from_reader::<RoomsMeta, _>(bytes) {
            // Room order (freenet/river#802): this tab's order wins for the
            // rooms it holds (`represents`), but it must not erase the stored
            // position of a room it does not hold: an empty order from a tab
            // that has not loaded yet, or one whose room set is incomplete (a
            // migration still restoring, a slot that failed to read). Those
            // keep their stored neighbours, and so does an entry this tab only
            // carries for a room it never loaded, so another tab's move of that
            // room is not undone. Then this tab's own such entries fill in
            // whatever the store lacks (including a room another tab left that
            // this tab has not seen the tombstone for: unrendered, and dropped
            // by `apply_meta` once the tombstone loads). Only rooms this tab
            // left go. A room
            // this tab holds but never positioned takes its stored position,
            // so the persisted order can differ from what this tab renders
            // (key-byte tail) until it reloads: adopting a placement this
            // device lacked, the same local-wins rule as `Rooms::merge`.
            let local_order = std::mem::take(&mut merged.room_order);
            merged.room_order = local_order
                .iter()
                .filter(|vk| represents.contains(vk))
                .copied()
                .collect();
            crate::room_data::merge_room_order(&mut merged.room_order, &remote.room_order, |vk| {
                left.contains(vk)
            });
            crate::room_data::merge_room_order(&mut merged.room_order, &local_order, |vk| {
                left.contains(vk)
            });
            for (vk, mode) in remote.notification_modes {
                merged.notification_modes.entry(vk).or_insert(mode);
            }
            for (vk, source) in remote.identity_sources {
                if !represents.contains(&vk)
                    && !merged.identity_sources.iter().any(|(v, _)| *v == vk)
                {
                    merged.identity_sources.push((vk, source));
                }
            }
            merged.identity_sources.sort_by_key(|(vk, _)| vk.to_bytes());
        }
    }
    let mut out = Vec::new();
    ciborium::ser::into_writer(&merged, &mut out).map_err(|e| format!("serialize meta: {e}"))?;
    Ok(Some(out))
}

/// `force_flush` bypasses the room-state snapshot debounce (freenet/river#533);
/// see [`flush_rooms_to_delegate`].
async fn do_save_rooms_to_delegate(force_flush: bool) -> Result<(), String> {
    info!("Saving rooms to delegate storage (per-room CAS, force_flush={force_flush})");

    // Snapshot this tab's explicit state once. We never mutate the ROOMS signal
    // here; each per-room save reads that one room's delegate key and reconciles
    // (read-merge-write CAS), so a concurrent tab's rooms are preserved rather
    // than clobbered. Merged remote state is not written back into the ROOMS
    // signal (a delegate-deserialized room lacks rehydrated `#[serde(skip)]`
    // runtime state and isn't subscribed) — it reappears fully hydrated via the
    // load path on reload; live cross-tab surfacing is future work.
    let (rooms, meta) = {
        let mut rooms = ROOMS.read().clone();
        rooms.current_room_key = CURRENT_ROOM.read().owner_key;
        let mut meta = rooms.to_meta();
        // Persist which legacy generation supplied each migrated identity, so
        // a newer generation answering on a later load still outranks it
        // (freenet/river#768 review B3).
        meta.identity_sources = with_identity_source_ranks(|ranks| {
            crate::room_data::persisted_identity_sources(
                &rooms,
                &ranks.identity,
                LEGACY_DELEGATES,
                current_delegate_source_rank(),
            )
        });
        (rooms, meta)
    };

    // Per-room isolation extends to failures: one room's CAS exhaustion must not
    // skip persisting the others (skeptical review). Accumulate per-key errors
    // and keep going; surface an aggregate at the end so the coalesce caller
    // still sees the failure.
    let mut errors: Vec<String> = Vec::new();

    // 1. Present rooms — write only those whose serialized RoomData changed
    //    since the last save. Per-room isolation: an unchanged room is never
    //    rewritten, so a save can't touch (and thus can't resurrect) another
    //    room's tombstone (freenet/river#345 round-9).
    for (vk, room_data) in rooms.map.iter() {
        let mut buf = Vec::new();
        if let Err(e) = ciborium::ser::into_writer(room_data, &mut buf) {
            errors.push(format!("serialize room {vk:?}: {e}"));
            continue;
        }
        let h = content_hash(&buf);
        let crit = critical_hash(room_data);
        let prev = ROOM_SLOT_STATE.with(|c| c.borrow().get(vk).copied());

        match present_save_decision(prev, h, crit, force_flush, now_ms()) {
            PresentSaveDecision::Unchanged => continue,
            PresentSaveDecision::Defer => {
                debug!("room {vk:?}: deferring cache-only save");
                continue;
            }
            PresentSaveDecision::Write => {}
        }

        let rejoined = REJOINED_THIS_SESSION.with(|s| s.borrow().contains(vk));
        let rd = room_data.clone();
        let owner = *vk;
        match cas_write_delegate_key(room_storage_key(vk), move |current| {
            reconcile_room_present(current, &owner, &rd, rejoined)
        })
        .await
        {
            Ok(outcome) => {
                // `Aborted` means the reconcile adopted a remote Tombstone
                // (round-9). The delegate then still holds a Tombstone, so
                // record THAT — recording `Present(h)` would be a lie that
                // could later content-hash-skip a genuine rejoin write
                // (code-first review).
                //
                // `Unchanged` records `Present` (the delegate does hold these
                // bytes) but with NO write timestamp: nothing new was
                // persisted, so it must not start the debounce window
                // (freenet/river#629).
                ROOM_SLOT_STATE.with(|c| {
                    c.borrow_mut().insert(
                        *vk,
                        slot_after_write(
                            outcome,
                            is_first_write_of_session(prev),
                            h,
                            crit,
                            now_ms(),
                        ),
                    );
                });
                // Once a rejoin is persisted as Present, consume the rejoin
                // intent: a LATER cross-tab leave + background update must then
                // adopt the leave, not resurrect on a stale flag
                // (skeptical/big-picture review). `Unchanged` counts — the
                // delegate holds our Present bytes either way.
                if matches!(
                    outcome,
                    CasWriteOutcome::Stored | CasWriteOutcome::Unchanged
                ) {
                    REJOINED_THIS_SESSION.with(|s| {
                        s.borrow_mut().remove(vk);
                    });
                }
            }
            Err(e) => errors.push(format!("save room {vk:?}: {e}")),
        }
    }

    // 2. Tombstones — rooms the user has left.
    for vk in rooms.removed_rooms.iter() {
        if ROOM_SLOT_STATE.with(|c| c.borrow().get(vk) == Some(&SavedSlot::Tombstone)) {
            continue;
        }
        match cas_write_delegate_key(room_storage_key(vk), reconcile_room_tombstone).await {
            Ok(_) => {
                ROOM_SLOT_STATE.with(|c| {
                    c.borrow_mut().insert(*vk, SavedSlot::Tombstone);
                });
            }
            Err(e) => errors.push(format!("tombstone room {vk:?}: {e}")),
        }
    }

    // 3. List-level view preferences (current room, notification modes, order).
    let mut meta_buf = Vec::new();
    match ciborium::ser::into_writer(&meta, &mut meta_buf) {
        Ok(()) => {
            let mh = content_hash(&meta_buf);
            if META_SLOT_HASH.with(|c| *c.borrow()) != Some(mh) {
                let represents: std::collections::HashSet<VerifyingKey> = rooms
                    .map
                    .keys()
                    .chain(rooms.removed_rooms.iter())
                    .copied()
                    .collect();
                let left = rooms.removed_rooms.clone();
                match cas_write_delegate_key(ROOMS_META_KEY.to_vec(), move |current| {
                    reconcile_meta(current, &meta, &represents, &left)
                })
                .await
                {
                    Ok(_) => {
                        META_SLOT_HASH.with(|c| {
                            *c.borrow_mut() = Some(mh);
                        });
                    }
                    Err(e) => errors.push(format!("save rooms_meta: {e}")),
                }
            }
        }
        Err(e) => errors.push(format!("serialize meta: {e}")),
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} per-room save error(s); first: {}",
            errors.len(),
            errors[0]
        ))
    }
}

// =============================================================================
// OUTBOUND DM PLAINTEXT CACHE (issue freenet/river#256)
//
// The room contract carries DM bodies as ECIES ciphertext only the recipient
// can decrypt, so without a side-channel the sender's own UI/`riverctl` would
// render their own sent DMs as "sent — ciphertext only". We persist the
// sender's plaintext in the chat delegate (same backing store as room
// secrets / signing keys) so reloads and second devices recover it.
// =============================================================================

/// Fire a GetRequest for the outbound-DM cache without awaiting the
/// response. Mirrors [`fire_list_rooms_request`] — the response is
/// processed in `freenet_api::response_handler` and hydrates the
/// in-memory [`OUTBOUND_DMS`] signal.
/// `attempt` is the load attempt of the setup pass sending it; the request
/// starts the hydration bound only if that pass is still current once the
/// send returns.
async fn fire_load_outbound_dms_request(attempt: u32) {
    info!("Firing request to load outbound DMs from delegate storage");
    // Once per load attempt (list answered, registered, or the 30 s fallback):
    // an avatar seed read that gave up may try again.
    crate::avatar_salt::current_delegate_present();
    // And the Mentions & Replies log is read, by its first merge-and-save.
    crate::mentions_log::current_delegate_present();
    // And the message history may be saved.
    crate::message_history::current_delegate_present();

    let request = ChatDelegateRequestMsg::GetRequest {
        key: ChatDelegateKey::new(OUTBOUND_DMS_STORAGE_KEY.to_vec()),
    };

    let mut payload = Vec::new();
    if let Err(e) = ciborium::ser::into_writer(&request, &mut payload) {
        error!("Failed to serialize load outbound-DMs request: {}", e);
        return;
    }

    // Reuse the session-cached delegate key (freenet/river#246) — re-hashing
    // the 710 KB delegate WASM here on every call was a per-request fixed
    // cost that, multiplied across the cold-open burst, contributed
    // measurably to the memory peak. The delegate code is invariant for
    // the session, so the key only needs to be computed once.
    let delegate_key = CHAT_DELEGATE_KEY.clone();

    let app_msg = freenet_stdlib::prelude::ApplicationMessage::new(payload);
    note_delegate_send();
    let delegate_request = DelegateOp(DelegateRequest::ApplicationMessages {
        key: delegate_key,
        params: Parameters::from(Vec::<u8>::new()),
        inbound: vec![freenet_stdlib::prelude::InboundDelegateMsg::ApplicationMessage(app_msg)],
    });

    let api_result = {
        let mut web_api = WEB_API.write();
        if let Some(api) = web_api.as_mut() {
            api.send(delegate_request).await
        } else {
            Err(freenet_stdlib::client_api::Error::ConnectionClosed)
        }
    };

    match api_result {
        Ok(_) => {
            // A pass that began while this send was in flight has reset the
            // request; it will time its own.
            if load_attempt_is_current(attempt) {
                note_outbound_dms_hydration_requested();
            }
            info!("Outbound-DMs load request sent")
        }
        Err(e) => error!("Failed to send outbound-DMs load request: {}", e),
    }
}

/// Hydrate the [`OUTBOUND_DMS`] cache from a `Vec<OutboundDmEntry>`
/// loaded from a delegate. Per-pair caps are NOT re-applied here — we
/// trust the writer (us, on save). Returns the number of entries
/// loaded.
///
/// **Conflict resolution.** If an entry for the same `(room,
/// recipient, purge_token)` is ALREADY in the cache, keep whichever
/// has the larger `timestamp` (skeptical-review IMPORTANT: legacy
/// responses can arrive after the current delegate's response and
/// would otherwise overwrite the fresher current entries). Both
/// senders signed equivalently-derived tokens, so the timestamp is the
/// only authoritative recency signal.
/// Per-room DM-prune tombstones (freenet/river#414, Codex round-6 P2-3;
/// identity-based since round-9 P2).
///
/// Maps a room `owner_vk` → the CURRENT (post-overwrite) local identity's
/// `MemberId`. The outbound-DM store loads via a SEPARATE fire-and-forget
/// request, so hydration can finish (and permit the overwrite) before the DM
/// response arrives; the prune then finds empty signals and records nothing, and
/// the late DM response would re-hydrate the OLD identity's plaintext +
/// hidden-thread entries. This tombstone is consulted by
/// [`hydrate_outbound_dms_cache`] / [`hydrate_hidden_dm_threads`] to DROP those
/// late entries.
///
/// IDENTITY-based, NOT wall-clock (Codex round-9 P2): the earlier design dropped
/// entries whose `timestamp <= prune_cutoff`, but a device clock correction — or
/// an already-future-dated cached entry — let an OLD-identity entry (timestamp >
/// cutoff) slip through and leak the replaced identity's DM data. An outbound
/// entry carries its `sender` `MemberId`, so we drop any whose sender is NOT the
/// current identity, independent of timestamp.
///
/// This in-memory map is SESSION-scoped, but the OUTBOUND filter is DURABLE across
/// reload (Codex round-11 P2): when the tombstone is absent (a fresh session after
/// an overwrite-then-reload), [`hydrate_outbound_dms_cache`] falls back to the
/// room's persisted current identity in `ROOMS` (`current_room_identity_member_id`).
/// So even if the DM store was never sanitized in the overwrite session (the prune
/// ran with empty signals) the replaced identity's plaintext is still dropped next
/// session. Hidden (archive) entries have no identity field, so they remain
/// session-scoped (the reload case is self-healing — the new identity's later
/// messages un-hide the thread, and no plaintext is involved).
static DM_PRUNE_TOMBSTONES: std::sync::LazyLock<Mutex<HashMap<VerifyingKey, MemberId>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Record that room `owner_vk`'s DM state was pruned by an overwrite to
/// `current_member_id` (the NEW identity). Any hydrated entry for this room NOT
/// authored by `current_member_id` belongs to a replaced identity and is dropped.
pub(crate) fn record_dm_prune_tombstone(owner_vk: VerifyingKey, current_member_id: MemberId) {
    if let Ok(mut m) = DM_PRUNE_TOMBSTONES.lock() {
        m.insert(owner_vk, current_member_id);
    }
}

/// The room's current identity `MemberId` if it was pruned by an overwrite.
fn dm_prune_tombstone_for(owner_vk: &VerifyingKey) -> Option<MemberId> {
    DM_PRUNE_TOMBSTONES
        .lock()
        .ok()
        .and_then(|m| m.get(owner_vk).copied())
}

/// Whether an arriving OUTBOUND-DM entry from `entry_sender` is suppressed by the
/// room's prune tombstone: dropped iff the room was pruned AND the sender is NOT
/// the current identity (i.e. it belongs to a replaced identity). Independent of
/// the entry's timestamp (Codex round-9 P2). Pure so it is unit-testable.
fn dm_prune_suppresses_outbound(current: Option<MemberId>, entry_sender: MemberId) -> bool {
    matches!(current, Some(c) if entry_sender != c)
}

/// The room's CURRENT local identity `MemberId` from `ROOMS` (the DURABLE source
/// of truth — the per-room slot persists the current `self_sk`), or `None` if the
/// room isn't loaded / `ROOMS` is mid-write.
///
/// This is what makes the outbound-DM prune DURABLE across reload (Codex round-11
/// P2): the in-memory `DM_PRUNE_TOMBSTONES` is session-scoped, so after an
/// overwrite-then-reload the tombstone is gone — but `ROOMS[room].self_sk` still
/// reflects the NEW identity (persisted at overwrite via the per-room save). An
/// outbound entry whose `sender` is not the room's current identity belongs to a
/// replaced identity and is dropped, timestamp-independent. Safe universally: the
/// outbound cache is per-node (single identity per room), so a normal room's
/// cached entries all carry the current identity and are never dropped. Startup
/// fires the room-list request BEFORE the DM load, so on the common reload path
/// `ROOMS` is populated by the time the DM response hydrates.
fn current_room_identity_member_id(owner_vk: &VerifyingKey) -> Option<MemberId> {
    use dioxus::prelude::ReadableExt;
    let rooms = ROOMS.try_read().ok()?;
    rooms.map.get(owner_vk).and_then(|rd| rd.self_member_id())
}

/// The identity a room's cached outbound DMs must match: the in-memory prune
/// tombstone (in-session fast path) if present, else the durable current identity
/// from `ROOMS`. Pure so the tombstone-vs-durable precedence is unit-testable.
fn resolve_dm_keep_identity(
    tombstone: Option<MemberId>,
    room_identity: Option<MemberId>,
) -> Option<MemberId> {
    tombstone.or(room_identity)
}

/// Whether an arriving HIDDEN-thread (archive) entry is suppressed: dropped iff
/// the room was pruned. Hidden entries carry no local-identity field, so they are
/// dropped at the room level. Safe because the tombstone is session-scoped and
/// the NEW identity's archives go through the save path (not hydration), so a
/// same-session hydration only replays the replaced identity's pre-overwrite
/// entries; a reload starts with an empty tombstone and the already-sanitized
/// persisted store.
fn dm_prune_suppresses_hidden(current: Option<MemberId>) -> bool {
    current.is_some()
}

/// Reset the DM-prune tombstones. For tests only; production never calls this.
#[cfg(test)]
pub(crate) fn reset_dm_prune_tombstones() {
    if let Ok(mut m) = DM_PRUNE_TOMBSTONES.lock() {
        m.clear();
    }
}

pub fn hydrate_outbound_dms_cache(entries: Vec<OutboundDmEntry>) -> usize {
    let count = entries.len();
    crate::util::defer(move || {
        hydrate_outbound_dms_cache_now(entries);
    });
    count
}

/// The body of [`hydrate_outbound_dms_cache`] WITHOUT the `defer` wrapper.
/// See [`hydrate_hidden_dm_threads_now`] for why a caller would want this.
/// Call it only inside a `defer` closure;
/// `defer_only_writers_are_called_inside_defer` enforces this.
pub(crate) fn hydrate_outbound_dms_cache_now(entries: Vec<OutboundDmEntry>) {
    use crate::components::direct_messages::OUTBOUND_DMS;
    // Symmetric with `hydrate_hidden_dm_threads_now`: skip the GlobalSignal
    // write entirely when there is nothing to merge.
    if entries.is_empty() {
        return;
    }
    {
        let mut suppressed_any = false;
        OUTBOUND_DMS.with_mut(|cache| {
            for entry in entries {
                let room_vk = match ed25519_dalek::VerifyingKey::from_bytes(&entry.room_owner_vk) {
                    Ok(vk) => vk,
                    Err(e) => {
                        warn!("Skipping outbound-DM entry with invalid room VK: {}", e);
                        continue;
                    }
                };
                // Drop an entry authored by a REPLACED identity for a room whose
                // identity was overwritten (freenet/river#414 P2-3, identity-based
                // since round-9): the entry's `sender` is not the room's current
                // identity. Independent of timestamp — a device clock skew /
                // future-dated entry can no longer slip through. The "keep"
                // identity comes from the in-memory tombstone (in-session) OR,
                // DURABLY across reload (round-11 P2), the room's persisted
                // `self_sk` in `ROOMS`.
                let keep_identity = resolve_dm_keep_identity(
                    dm_prune_tombstone_for(&room_vk),
                    current_room_identity_member_id(&room_vk),
                );
                if dm_prune_suppresses_outbound(keep_identity, entry.sender) {
                    suppressed_any = true;
                    continue;
                }
                let key = (room_vk, entry.recipient, entry.purge_token);
                match cache.by_token.get(&key) {
                    Some(existing) if existing.timestamp >= entry.timestamp => {
                        // Existing entry is at least as fresh — keep it.
                    }
                    _ => {
                        cache.by_token.insert(key, entry);
                    }
                }
            }
        });
        // The delegate's persisted store still contains the entries we just
        // dropped in memory (the response came FROM it). Persist the sanitized
        // snapshot so the replaced identity's plaintext is actually removed from
        // storage, not just this session's memory — otherwise the next reload
        // re-hydrates it (the tombstone is session-only). freenet/river#414 P1
        // (Codex round-8). Reuses the coalesced save path.
        if suppressed_any {
            persist_sanitized_dm_store_after_tombstone_filter();
        }
    }
}

/// Persist the sanitized outbound-DM store after a tombstone filter dropped a
/// late-hydration entry, so the replaced identity's plaintext / archive state is
/// removed from the delegate store (not just in-memory). Reuses the coalesced
/// `save_outbound_dms_to_delegate` path; failures warn (best-effort, the
/// in-memory state is already sanitized). freenet/river#414 P1 (Codex round-8).
fn persist_sanitized_dm_store_after_tombstone_filter() {
    crate::util::safe_spawn_local(async {
        if let Err(e) = save_outbound_dms_to_delegate().await {
            warn!(
                "Failed to persist sanitized DM store after tombstone filter: {}",
                e
            );
        }
    });
}

/// The entries of `entries` the outbound-DM cache does not already hold at
/// least as fresh (#768 round 3, N2). A read, not a write: no `defer` needed.
/// Unreadable: all of them (the merge itself keeps the fresher copy).
pub(crate) fn outbound_entries_not_held(entries: Vec<OutboundDmEntry>) -> Vec<OutboundDmEntry> {
    use crate::components::direct_messages::OUTBOUND_DMS;
    let Ok(cache) = OUTBOUND_DMS.try_read() else {
        return entries;
    };
    entries_not_held(entries, &cache)
}

/// The pure half of [`outbound_entries_not_held`].
pub(crate) fn entries_not_held(
    entries: Vec<OutboundDmEntry>,
    cache: &crate::components::direct_messages::OutboundDmsCache,
) -> Vec<OutboundDmEntry> {
    entries
        .into_iter()
        .filter(|e| {
            let Ok(room) = ed25519_dalek::VerifyingKey::from_bytes(&e.room_owner_vk) else {
                return true;
            };
            cache
                .by_token
                .get(&(room, e.recipient, e.purge_token))
                .is_none_or(|held| held.timestamp < e.timestamp)
        })
        .collect()
}

/// Session-scoped tombstone set for `(room, peer)` pairs the local
/// user has explicitly un-hidden in this session. Consulted by
/// [`hydrate_hidden_dm_threads`] to suppress any late-arriving
/// delegate response that would otherwise resurrect the just-removed
/// hide entry (Codex P3 finding on #261, second review pass).
///
/// Scenario the tombstone closes: user clicks Hide, then Send. The
/// send's `Applied` arm calls `unhide_dm_thread` and the
/// `save_outbound_dms_to_delegate` writes the now-empty hidden list.
/// But if the delegate's GET response (or a legacy delegate's GET
/// response) is still in-flight when the user did all that, it will
/// arrive AFTER the unhide and re-insert the entry with its original
/// `hidden_at_ts`. The strict `<=` filter would then re-hide the
/// thread when the outbound DM's `unix_now()` happened to land in
/// the same second.
///
/// Without persistence: the tombstone is in-memory only, scoped to
/// the current session. That's deliberate — the persistent store
/// (`OutboundDmStore.hidden_threads`) is itself the source of truth
/// across sessions; the tombstone is a transient guard against
/// hydrate-vs-unhide races within a session. A new session starts
/// from the delegate's current `hidden_threads` snapshot (which by
/// construction has the post-unhide state because
/// `save_outbound_dms_to_delegate` was queued by `unhide_dm_thread`).
static RECENTLY_UNHIDDEN: std::sync::LazyLock<
    Mutex<HashSet<(ed25519_dalek::VerifyingKey, MemberId)>>,
> = std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// Reset the recently-unhidden tombstone set. For tests only;
/// production never calls this.
#[cfg(test)]
pub(crate) fn reset_recently_unhidden() {
    if let Ok(mut s) = RECENTLY_UNHIDDEN.lock() {
        s.clear();
    }
}

/// Hydrate the [`HIDDEN_DM_THREADS`] signal from a `Vec<HiddenDmThreadEntry>`
/// loaded from a delegate (issue freenet/river#261).
///
/// **Conflict resolution.** If an entry for the same `(room, peer)` is
/// already in the signal (e.g. the current delegate's response landed
/// first, then a legacy delegate response arrives), keep whichever has
/// the larger `hidden_at_ts` — the user's most-recent hide intent
/// wins. A legacy response with an older cutoff must NOT clobber a
/// newer hide.
///
/// **Recently-unhidden suppression (Codex P3).** Entries whose
/// `(room, peer)` appears in [`RECENTLY_UNHIDDEN`] are dropped — see
/// that static's doc-comment for the exact race. Without this guard,
/// a delegate response in-flight at the moment of `unhide_dm_thread`
/// would re-insert the just-removed entry, defeating the "outbound
/// always revives" guarantee from the Codex P1 fix.
///
/// Returns the number of entries observed (NOT the number actually
/// inserted, so callers can still gate "is_legacy_delegate && count > 0"
/// on the wire-side presence rather than on post-filter retention).
/// Pure helper: decide which incoming hydration entries to apply to a
/// hidden-threads map, given the current map state and the set of
/// recently-unhidden `(room, peer)` pairs.
///
/// Rules:
/// - Entries with an invalid `room_owner_vk` are dropped (caller logs).
/// - Entries whose `(room, peer)` is in `suppressed` are dropped — the
///   user explicitly un-hid this thread in the current session, so a
///   late-arriving delegate response must not resurrect the hide
///   (Codex P3 on #261 v2).
/// - Otherwise, take whichever entry has the larger `hidden_at_ts`:
///   the incoming entry overwrites the in-memory one when it is at
///   least as fresh; otherwise the in-memory entry is preserved.
///
/// Returns the `(key, entry)` pairs that should be `insert`-ed into
/// the in-memory `HashMap`. Errors-by-malformed-VK are returned
/// separately as a `Vec<String>` of human-readable diagnostics so the
/// caller can emit `warn!` log lines.
pub(crate) fn resolve_hidden_thread_hydration(
    incoming: Vec<HiddenDmThreadEntry>,
    current: &HashMap<(ed25519_dalek::VerifyingKey, MemberId), HiddenDmThreadEntry>,
    suppressed: &HashSet<(ed25519_dalek::VerifyingKey, MemberId)>,
) -> (
    Vec<((ed25519_dalek::VerifyingKey, MemberId), HiddenDmThreadEntry)>,
    Vec<String>,
) {
    // Fold incoming entries through a temporary map so duplicate
    // `(room, peer)` keys in the same `Vec` resolve to the entry with
    // the largest `hidden_at_ts` — without this, a malformed legacy
    // blob that contains the same pair twice (newer-then-older order)
    // would let the older cutoff overwrite the newer one when the
    // caller does `for (k,e) in to_insert { hidden.insert(k,e); }`
    // (Codex round-3 Low finding on #261).
    //
    // The normal UI write path goes through a `HashMap` snapshot so it
    // can't produce duplicates; this guard is for legacy / corrupted
    // delegate blobs from other writers (or pre-#261 vintages that
    // accidentally accumulated duplicates).
    let mut merged: HashMap<(ed25519_dalek::VerifyingKey, MemberId), HiddenDmThreadEntry> =
        HashMap::new();
    let mut diagnostics = Vec::new();
    for entry in incoming {
        let room_vk = match ed25519_dalek::VerifyingKey::from_bytes(&entry.room_owner_vk) {
            Ok(vk) => vk,
            Err(e) => {
                diagnostics.push(format!(
                    "Skipping hidden-DM-thread entry with invalid room VK: {e}"
                ));
                continue;
            }
        };
        let key = (room_vk, entry.peer);
        if suppressed.contains(&key) {
            continue;
        }
        // Compare against in-flight merged entries first, then against
        // the pre-existing `current` map. Keep whichever cutoff is
        // largest.
        let existing_ts = merged
            .get(&key)
            .map(|e| e.hidden_at_ts)
            .or_else(|| current.get(&key).map(|e| e.hidden_at_ts));
        match existing_ts {
            Some(ts) if ts >= entry.hidden_at_ts => {
                // Existing entry is at least as fresh — keep it.
            }
            _ => {
                merged.insert(key, entry);
            }
        }
    }
    let to_insert = merged.into_iter().collect();
    (to_insert, diagnostics)
}

pub fn hydrate_hidden_dm_threads(entries: Vec<HiddenDmThreadEntry>) -> usize {
    let count = entries.len();
    if count == 0 {
        return 0;
    }
    crate::util::defer(move || {
        hydrate_hidden_dm_threads_now(entries);
    });
    count
}

/// The body of [`hydrate_hidden_dm_threads`] WITHOUT the `defer` wrapper, for a
/// caller that must know when the write has actually landed.
///
/// The deferring wrapper is the right default for UI call sites (see the
/// `defer()` rule in `.claude/rules/dioxus-signal-safety.md`), but it makes the
/// write a MACROTASK: the caller returns before the signal is touched. A
/// migration seam that merges and then flushes runs on microtasks, which drain
/// first, so through the wrapper it would serialise the PRE-merge cache and
/// then seal the predecessor as imported. Callers that need the write to have
/// happened run this inside their own single `defer` and signal from there.
/// `defer_only_writers_are_called_inside_defer` enforces this.
pub(crate) fn hydrate_hidden_dm_threads_now(entries: Vec<HiddenDmThreadEntry>) {
    use crate::components::direct_messages::HIDDEN_DM_THREADS;
    // Shared with the wrapper rather than left there: `merge_outbound_dms`
    // calls this directly, and `hidden_threads` is `#[serde(default)]`, so
    // every predecessor whose store predates the archive feature would
    // otherwise perform a no-op WRITE to a GlobalSignal — marking it dirty and
    // notifying subscribers once per predecessor during migration. Given the
    // #499/#555 contention family, gratuitous global-signal writes are not free.
    if entries.is_empty() {
        return;
    }
    {
        // Drop hidden-thread (archive) entries for a room that was overwritten
        // (freenet/river#414 P2-3, identity-based since round-9): they belong to
        // the replaced identity. Hidden entries carry no local-identity field, so
        // they are dropped at the ROOM level, independent of timestamp (a clock
        // skew can no longer let a future-dated archive slip through). Safe: the
        // tombstone is session-scoped and the NEW identity's archives arrive via
        // the save path, not hydration (see `dm_prune_suppresses_hidden`).
        let before_filter = entries.len();
        let entries: Vec<HiddenDmThreadEntry> = entries
            .into_iter()
            .filter(|entry| {
                match ed25519_dalek::VerifyingKey::from_bytes(&entry.room_owner_vk) {
                    Ok(room_vk) => !dm_prune_suppresses_hidden(dm_prune_tombstone_for(&room_vk)),
                    Err(_) => true, // invalid VK is handled downstream
                }
            })
            .collect();
        let suppressed_any = entries.len() < before_filter;
        // Snapshot the tombstone set under its own lock so we don't
        // hold it across the signal write (the with_mut closure may
        // run subscriber notifications synchronously on Drop).
        let suppressed: HashSet<(ed25519_dalek::VerifyingKey, MemberId)> =
            match RECENTLY_UNHIDDEN.lock() {
                Ok(g) => g.clone(),
                Err(e) => {
                    warn!("RECENTLY_UNHIDDEN lock poisoned: {}", e);
                    HashSet::new()
                }
            };
        HIDDEN_DM_THREADS.with_mut(|hidden| {
            let (to_insert, diagnostics) =
                resolve_hidden_thread_hydration(entries, hidden, &suppressed);
            for diag in diagnostics {
                warn!("{}", diag);
            }
            for (key, entry) in to_insert {
                hidden.insert(key, entry);
            }
        });
        // Persist the sanitized store when a tombstone dropped a late archive
        // entry, so the replaced identity's archive state is removed from the
        // delegate (not just memory). freenet/river#414 P1 (Codex round-8).
        if suppressed_any {
            persist_sanitized_dm_store_after_tombstone_filter();
        }
    }
}

/// Outcome of [`decide_hide_action`]: should the caller (un)write the
/// hide entry, or treat the click as a no-op?
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HideAction {
    /// The incoming `hidden_at_ts` is strictly newer than what's
    /// already recorded (or no entry exists). The caller must insert
    /// the new entry AND queue a delegate save. This is the "re-hide
    /// after revival" path: see the round-trip test
    /// `hide_unhide_rehide_round_trip` for the canonical example.
    Insert(HiddenDmThreadEntry),
    /// The existing entry's `hidden_at_ts` is already at or above the
    /// incoming value. No state change; no delegate save needed.
    NoOp,
}

/// Pure helper: decide whether a `hide_dm_thread` click should write a
/// new entry into the hidden-threads map.
///
/// Rules (issue freenet/river#261):
/// - No existing entry → `Insert`.
/// - Existing `hidden_at_ts` strictly less than incoming → `Insert`
///   with the *new* cutoff. This is the load-bearing "re-hide after
///   revival" branch: a thread that was hidden at ts=1000, revived by
///   a message at ts=1500, and then hidden again must end up with
///   cutoff = 1500. Without this branch the second click would no-op,
///   leaving the cutoff at 1000 — and the very next render would
///   still see the message at 1500 cross the threshold and surface
///   the thread again.
/// - Existing `hidden_at_ts >= incoming` → `NoOp` (don't churn the
///   delegate blob for an unchanged value).
///
/// Pinned by `decide_hide_action_*` and `hide_unhide_rehide_round_trip`
/// in this module's `tests`.
pub(crate) fn decide_hide_action(
    existing: Option<&HiddenDmThreadEntry>,
    incoming: HiddenDmThreadEntry,
) -> HideAction {
    match existing {
        Some(e) if e.hidden_at_ts >= incoming.hidden_at_ts => HideAction::NoOp,
        _ => HideAction::Insert(incoming),
    }
}

/// Hide the DM thread for `(room, peer)` from the left rail (issue
/// freenet/river#261).
///
/// `hidden_at_ts` is the most-recent MESSAGE timestamp in the thread at the
/// moment the user clicked Archive (wall-clock seconds only when the thread
/// is empty); the filter rule uses `<=` so any message strictly later revives
/// the thread.
///
/// That it is a message timestamp and not wall-clock `now` is load-bearing
/// for issue freenet/river#526 — see `dm_rail_section::archive_row`, which is
/// this function's only caller, for why, and
/// [`should_unhide_for_inbound_dm`] for the gate that depends on it.
///
/// Delegates to the pure helper [`decide_hide_action`] so the
/// "advance vs no-op" decision can be unit-tested without the Dioxus
/// runtime.
pub fn hide_dm_thread(
    room_owner_vk: ed25519_dalek::VerifyingKey,
    peer: MemberId,
    hidden_at_ts: u64,
) {
    use crate::components::direct_messages::HIDDEN_DM_THREADS;

    let entry = HiddenDmThreadEntry {
        room_owner_vk: room_owner_vk.to_bytes(),
        peer,
        hidden_at_ts,
    };
    crate::util::defer(move || {
        let mut changed = false;
        HIDDEN_DM_THREADS.with_mut(|hidden| {
            let key = (room_owner_vk, peer);
            match decide_hide_action(hidden.get(&key), entry) {
                HideAction::Insert(new_entry) => {
                    hidden.insert(key, new_entry);
                    changed = true;
                }
                HideAction::NoOp => {}
            }
        });
        if changed {
            crate::util::safe_spawn_local(async {
                if let Err(e) = save_outbound_dms_to_delegate().await {
                    warn!("Failed to persist hide-DM-thread update: {}", e);
                }
            });
        }
    });
}

/// Un-hide the DM thread for `(room, peer)` — drops the local hide
/// entry. Called by [`crate::components::direct_messages::dm_thread_modal`]
/// after a successful outbound DM to guarantee revival even when the
/// outbound message's `unix_now()` second matches the hide cutoff
/// (Codex P1 finding on #261). Idempotent: a no-op when no entry
/// exists for the pair. Also the API a future "Hidden conversations"
/// admin path would use.
pub fn unhide_dm_thread(room_owner_vk: ed25519_dalek::VerifyingKey, peer: MemberId) {
    use crate::components::direct_messages::HIDDEN_DM_THREADS;

    // Record the tombstone BEFORE deferring the signal mutation, so a
    // delegate GetResponse landing between this call and the deferred
    // signal write still sees the suppression (Codex P3 #261).
    // Unconditional insert: even if the in-memory signal has no entry
    // right now (because hydration hasn't completed yet), we want
    // future hydrations to skip any matching entry.
    if let Ok(mut s) = RECENTLY_UNHIDDEN.lock() {
        s.insert((room_owner_vk, peer));
    }

    crate::util::defer(move || {
        HIDDEN_DM_THREADS.with_mut(|hidden| {
            hidden.remove(&(room_owner_vk, peer));
        });
        // Always queue a save (even if no in-memory entry existed at
        // the moment of removal): the recently-unhidden tombstone has
        // been set, and persisting the now-current `hidden_threads`
        // slice (without this pair) is what makes the unhide survive
        // a session restart. Without an unconditional save, a hidden
        // entry still sitting in the delegate from a prior session
        // would resurrect on the next reload — the in-memory
        // tombstone is session-only by design.
        crate::util::safe_spawn_local(async {
            if let Err(e) = save_outbound_dms_to_delegate().await {
                warn!("Failed to persist unhide-DM-thread update: {}", e);
            }
        });
    });
}

/// Current unix time in SECONDS, matching `DirectMessage::timestamp`'s unit.
fn unix_now_secs() -> u64 {
    crate::util::get_current_system_time()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Decide whether an inbound DM that just landed should drop the pair's
/// archive entry.
///
/// `cutoff` is the pair's current `hidden_at_ts`, or `None` when the pair
/// is not archived (which includes "the archive list hasn't hydrated from
/// the delegate yet" — see [`unhide_dm_thread_if_dm_is_newer`] for why the
/// two must be treated identically).
///
/// Strictly-greater is the load-bearing comparison (issue
/// freenet/river#526), and it is safe because of what `archive_row` writes:
/// the cutoff is the newest timestamp the PEER sent us, recomputed from live
/// room state at click time. It is deliberately NOT clamped — see below.
///
/// `post_apply_cleanup`'s membership sweep retains DMs on
/// `alive(sender) && alive(recipient)`, and every DM in a pair shares the
/// same sender/recipient set, so the sweep is all-or-nothing per pair — it
/// cannot leave a thread partially swept. Combined with the live recompute
/// (which covers the case where the rendered row lags a DM already in
/// `ROOMS`), the cutoff is the pair's true inbound maximum in the steady
/// state, and every inbound DM that already exists satisfies `ts <= cutoff`.
///
/// That is a steady-state property, not an absolute one. It assumes local
/// state holds the pair's complete set at click time. The sweep is atomic per
/// pair, but the RE-LAND is not: if a peer re-offers only part of a swept pair
/// and the rail memo refreshes cleanly in between, the row and the live read
/// agree on a value BELOW the pair's true max, and a later re-offer of the
/// rest fires the gate and destroys that archive. `max(row, live)` covers a
/// row that is stale from BEFORE the sweep; it cannot cover a cutoff taken
/// inside the partial window. Narrow (only an archive clicked inside that
/// window is lost) but real, and listed as a residual rather than claimed
/// closed. A DM that left local state and was re-offered therefore
/// re-lands at or below the cutoff and is inert here, which is the #526 fix.
/// Only a timestamp strictly past the cutoff is content the user had not
/// archived.
///
/// Accepted residuals, both bounded and neither silent-and-permanent:
///
/// * A genuinely new inbound DM stamped in the same unix second as the
///   peer's previous one waits for their next message. This is the remainder
///   of issue #267, which bought that second at the price of #526's silent,
///   permanent archive destruction.
/// * A peer whose clock moves BACKWARD relative to their own previous
///   message is likewise deferred.
/// * A peer who stamps a DM far in the FUTURE sets a correspondingly
///   far-future cutoff when the user archives, so their later genuine DMs stay
///   archived until real time passes it. This function clamps the INCOMING
///   timestamp at `now + MAX_DM_FUTURE_SKEW_SECS` so such a DM can never
///   trigger an unhide and destroy the archive; the cutoff itself is
///   deliberately NOT clamped, because clamping one side of the comparison
///   breaks `every existing inbound DM is <= cutoff` and both re-opens #526
///   and turns Archive into a no-op (see `dm_rail_section::archive_cutoff`).
///
/// * If OUR clock runs more than `MAX_DM_FUTURE_SKEW_SECS` behind real time,
///   every honest inbound DM clamps to `now + MAX`, below any cutoff derived
///   from real-clock peer timestamps, so the gate never fires. The rail filter
///   compares the UNCLAMPED clock, so the thread still shows; only the entry
///   cleanup is skipped.
///
/// These defer messages from one peer the user already chose to archive, and
/// none destroys state. Two narrow cases CAN still cost an archive entry: a
/// cutoff taken inside a partial re-land window (above), and a DM that the
/// live read missed because `ROOMS` was contended AND the rendered row lagged.
/// Both require an archive clicked inside a specific race; neither is the
/// systematic churn #526 is about. Irreducible under timestamp gating; the
/// real remedy for a hostile peer is a block/ignore list, freenet/river#461.
///
/// Pinned by the `should_unhide_for_inbound_dm_*` tests, and its use by
/// [`unhide_dm_thread_if_dm_is_newer`] by
/// `gated_unhide_wrapper_consults_the_cutoff`.
pub(crate) fn should_unhide_for_inbound_dm(
    cutoff: Option<u64>,
    dm_timestamp: u64,
    now_secs: u64,
) -> bool {
    // Bound the incoming timestamp at `now + MAX_DM_FUTURE_SKEW_SECS`.
    //
    // The CUTOFF is deliberately unclamped (`dm_rail_section::archive_cutoff`),
    // because clamping the side the rail filter does not clamp breaks
    // `every existing inbound DM is <= cutoff`. Bounding this side instead is
    // safe in the only direction that matters: `effective <= dm_timestamp`
    // always, so this can only make the gate MORE conservative and can never
    // destroy state the unclamped comparison would have kept.
    //
    // What it actually buys is narrow, and worth stating precisely: it binds
    // only when `cutoff >= now + MAX`, i.e. against a peer who has ALREADY
    // forged a far-future timestamp and inflated the cutoff. It stops them
    // escalating to a larger forgery to drop the archive. It does NOT stop a
    // first forgery from reviving a normally-archived thread, because an
    // ordinary cutoff sits below `now + MAX`. An honest DM is never affected.
    let effective = dm_timestamp.min(
        now_secs.saturating_add(river_core::room_state::direct_messages::MAX_DM_FUTURE_SKEW_SECS),
    );
    matches!(cutoff, Some(c) if effective > c)
}

/// Drop the archive entry for `(room, peer)` **only if** `dm_timestamp` is
/// strictly past the pair's archive cutoff — the inbound-sync counterpart
/// of [`unhide_dm_thread`] (issue freenet/river#526).
///
/// The four explicit-user-action call sites — the Undo toast, the Archived
/// panel's Un-archive, and the outbound sends in `dm_thread_modal::do_send`
/// and `direct_messages::send_structured_dm` (invite-via-DM) — keep calling
/// the unconditional [`unhide_dm_thread`]. Routing any of them through this
/// gated form would make it a silent no-op: at that moment the thread's
/// inbound clock is by construction at or below the cutoff.
///
/// Scope caveat: that mechanism is per-device. `unhide_dm_thread` removes the
/// entry locally and saves the blob, but `resolve_hidden_thread_hydration`
/// only ever INSERTS, so nothing propagates a removal to another device — and
/// `riverctl dm send` never calls it at all. Archiving on a laptop and then
/// replying from a phone (or riverctl) therefore leaves the laptop's copy
/// archived until the peer writes again. Bounded, and strictly better than
/// #526's permanent destruction, but "our own sends revive the thread" is
/// true of the SENDING device only. The two
/// inbound-sync call sites in `room_synchronizer` must NOT, because their
/// "newly landed" predicate is a diff against **local state**, not against
/// the archive cutoff:
///
/// * `post_apply_cleanup` sweeps every DM whose counterparty is momentarily
///   absent from `members` (`room_state.rs` ->
///   `direct_messages::sweep_after_membership_change`). Peers re-offer the
///   swept DMs and they re-land, which the diff cannot distinguish from a
///   genuinely new message. Unconditionally unhiding there destroyed the
///   archive on ordinary sync churn.
/// * On the full-state path a pre-merge snapshot taken before the room blob
///   has hydrated is EMPTY, so every DM in the incoming state reads as newly
///   landed and every archive in the room was destroyed at once.
///
/// Both are neutralised here: a pair with no archive entry — whether it was
/// never archived or `HIDDEN_DM_THREADS` simply hasn't hydrated yet — has
/// nothing to revive, so we return without touching the signal and, crucially,
/// **without writing a `RECENTLY_UNHIDDEN` tombstone**. Writing one would
/// suppress the archive entry when it does hydrate a moment later, turning a
/// startup race into permanent data loss.
///
/// A contended `try_read` skips the unhide. That is safe to lose *visually*:
/// the rail filter already reveals a thread whose newest DM is past the
/// cutoff (`is_thread_hidden_for` is `max_message_ts <= hidden_at_ts`), so
/// the thread still shows. Dropping the entry is durability housekeeping — it
/// stops a later membership sweep, which drives `last_any_ts` to 0 (and
/// `0 <= hidden_at_ts` always holds), from re-hiding an already-revived
/// thread. The same applies to the `cutoff == None` branch when
/// `HIDDEN_DM_THREADS` has not hydrated yet.
///
/// Recovery is by the next inbound or re-offered DM past the cutoff, NOT by a
/// reload: no save is queued on either skip, so the delegate blob still holds
/// the entry and a reload re-hydrates it verbatim.
pub fn unhide_dm_thread_if_dm_is_newer(
    room_owner_vk: ed25519_dalek::VerifyingKey,
    peer: MemberId,
    dm_timestamp: u64,
) {
    use crate::components::direct_messages::HIDDEN_DM_THREADS;

    let Ok(hidden) = HIDDEN_DM_THREADS.try_read() else {
        return;
    };
    let cutoff = hidden.get(&(room_owner_vk, peer)).map(|e| e.hidden_at_ts);
    // Release the read borrow before `unhide_dm_thread` touches the same
    // signal. This is load-bearing, not belt-and-braces: on non-wasm targets
    // `crate::util::defer` runs its closure SYNCHRONOUSLY (`util.rs`), which
    // is how the native test suite executes, so without this drop the
    // `with_mut` inside `unhide_dm_thread` takes a write borrow while this
    // read guard is still alive - a re-entrant RefCell panic. On wasm the
    // setTimeout(0) defer would cover it, which is exactly why a future
    // reader might think the drop is deletable. It is not.
    drop(hidden);

    if should_unhide_for_inbound_dm(cutoff, dm_timestamp, unix_now_secs()) {
        unhide_dm_thread(room_owner_vk, peer);
    }
}

/// Coalescing state for [`save_outbound_dms_to_delegate`]. Single-flight
/// gate: without serialization, two `safe_spawn_local(save…)` calls
/// would race and whichever's StoreRequest landed at the delegate LAST
/// would silently overwrite earlier snapshots (skeptical-review
/// IMPORTANT lost-update finding on PR #259). The TOCTOU rationale
/// that drove the move from `IN_FLIGHT`/`DIRTY` atomics to this shape
/// lives on [`CoalesceState::mutex`]. Paired with [`ROOMS_SAVE_STATE`]
/// (freenet/river#246 extracted the shared primitive).
static OUTBOUND_DMS_SAVE_STATE: CoalesceState = CoalesceState::new();

/// Set once the CURRENT (non-legacy) chat delegate's `OUTBOUND_DMS_STORAGE_KEY`
/// `GetResponse` has been processed — see [`mark_outbound_dms_hydrated`] and
/// freenet/river#530. Before this point, `OUTBOUND_DMS`/`HIDDEN_DM_THREADS`
/// have not yet merged whatever is already on disk, so a save would
/// overwrite the persisted blob with a truncated view (permanently losing
/// every archive/plaintext entry the in-memory signals don't know about yet).
static OUTBOUND_DMS_HYDRATED: AtomicBool = AtomicBool::new(false);

/// Which outbound-DM `GetRequest` to the CURRENT delegate the hydration wait
/// is timing: 0 while none has been sent in the current setup pass, otherwise a
/// number that changes with every send. The hydration wait's bound only runs
/// while this is non-zero, and restarts whenever it changes (see
/// [`await_flag_with_bound`]).
///
/// The request is not sent at setup time (since freenet/river#709 it waited
/// for the register reply; since #757 it waits for the room list's answer or a
/// registration), so a bound that started at save time could
/// expire before the request was even sent, and the save would then overwrite
/// the stored blob with a truncated one. For the same reason a setup pass that
/// starts before hydration resets this to 0: a request sent on an earlier,
/// dropped connection may never be answered, and its bound must not run down
/// while the new pass waits for its register reply.
static OUTBOUND_DMS_HYDRATION_REQUEST: AtomicU32 = AtomicU32::new(0);
static OUTBOUND_DMS_HYDRATION_REQUEST_COUNTER: AtomicU32 = AtomicU32::new(0);

/// A setup pass is starting: stop timing any earlier pass's DM request.
fn reset_outbound_dms_hydration_request() {
    if !OUTBOUND_DMS_HYDRATED.load(Ordering::Acquire) {
        OUTBOUND_DMS_HYDRATION_REQUEST.store(0, Ordering::Release);
    }
}

/// The DM `GetRequest` was sent: start (or restart) the hydration bound.
fn note_outbound_dms_hydration_requested() {
    let mut id = OUTBOUND_DMS_HYDRATION_REQUEST_COUNTER
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1);
    if id == 0 {
        id = 1;
    }
    OUTBOUND_DMS_HYDRATION_REQUEST.store(id, Ordering::Release);
}

/// Mark the outbound-DM store hydrated from the CURRENT delegate
/// (freenet/river#530).
///
/// Call exactly once per session, from the CURRENT (non-legacy) delegate's
/// `OUTBOUND_DMS_STORAGE_KEY` `GetResponse` — regardless of whether a blob was
/// present, since "no blob" is itself the authoritative disk baseline for a
/// new user. A LEGACY delegate's response must NOT call this: its data still
/// needs merging into the current-delegate baseline, and marking hydrated
/// early would let a save land before that baseline is known.
///
/// **Always call this via `crate::util::defer`, never bare/synchronously**
/// (round-2 skeptical review on PR #670). `handle_outbound_dms_get_response`
/// registers this AFTER `hydrate_hidden_dm_threads` / `hydrate_outbound_dms_cache`,
/// whose own signal writes are themselves scheduled via `defer`. Deferring
/// this call too means it can only run — and the latch can only become
/// `true` — once those macrotasks have already executed (`setTimeout(0)`
/// tasks run FIFO). Calling it bare would flip the latch synchronously,
/// before the merge it depends on has actually landed; a caller resumed via
/// a MICROTASK (not gated by macrotask FIFO at all) could then observe
/// `true` and read the signals early, reproducing the #530 truncation bug in
/// a rarer, timing-dependent form.
pub(crate) fn mark_outbound_dms_hydrated() {
    OUTBOUND_DMS_HYDRATED.store(true, Ordering::Release);
    if take_catch_up_save(&OUTBOUND_DMS_SAVED_BEFORE_HYDRATION) {
        info!("Outbound-DMs hydrated after a save gave up waiting; saving the merged store");
        crate::util::safe_spawn_local(async {
            if let Err(e) = save_outbound_dms_to_delegate().await {
                warn!("Outbound-DMs catch-up save failed: {}", e);
            }
        });
    }
}

/// Reset the hydration latch. For tests only; production sets it exactly
/// once per session via [`mark_outbound_dms_hydrated`].
#[cfg(test)]
pub(crate) fn reset_outbound_dms_hydration_state_for_test() {
    OUTBOUND_DMS_HYDRATED.store(false, Ordering::SeqCst);
    OUTBOUND_DMS_HYDRATION_REQUEST.store(0, Ordering::SeqCst);
    OUTBOUND_DMS_SAVED_BEFORE_HYDRATION.store(false, Ordering::SeqCst);
}

/// Interval between hydration-latch polls in [`await_flag_with_bound`].
const OUTBOUND_DMS_HYDRATION_POLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(50);

/// How many times [`save_outbound_dms_to_delegate`] polls for hydration before
/// giving up and proceeding anyway (freenet/river#530). `50ms * 300 == 15s`:
/// the delegate is local (the room-load round-trip caps itself at 10s in
/// [`await_delegate_response_outcome`]), so this is a generous margin for the
/// rare case where the initial `GetResponse` is lost or badly delayed. The
/// polls are counted from when the `GetRequest` was sent
/// ([`OUTBOUND_DMS_HYDRATION_REQUEST`]), not from when the save started.
/// Bounding it is what stops a lost response from turning into permanent
/// silent data loss for the rest of the session (skeptical review on PR
/// #670): without a bound, every subsequent archive/DM-send would await
/// forever instead of eventually completing (with a logged warning).
///
/// **Accepted residual (skeptical review, round 2):** if the wait genuinely
/// times out — the `GetResponse` never arrives at all within 15s — the save
/// that follows IS the original #530 truncation bug, just gated behind a
/// much rarer trigger (total silence from the delegate for 15s, vs. any
/// user action landing in a normally-sub-second window). This is a
/// deliberate trade-off, not an oversight: the alternative (waiting forever)
/// converts a rare truncation into a certain, permanent, silent no-op for
/// the rest of the session, which is worse. Closing this residual fully
/// would mean re-firing `fire_load_outbound_dms_request` on timeout rather
/// than giving up — out of scope for this fix; tracked as a follow-up
/// consideration, not a blocking gap.
const OUTBOUND_DMS_HYDRATION_MAX_POLLS: u32 = 300;

/// Poll `flag` every `interval` (yielding via [`crate::util::sleep`] between
/// checks) until it is `true`, or until `max_polls` checks have elapsed since
/// `request` last changed to a non-zero value, whichever comes first.
///
/// Polls taken while `request` is 0 do not count, and a new request restarts
/// the count: the bound exists for a response that was asked for and lost, and
/// must not expire while the current request has not been sent yet
/// (freenet/river#709 moved that send behind the register reply). Waiting
/// longer only delays the save; giving up early would overwrite the stored blob
/// with a truncated one. The wait before a request has no bound of its own: a
/// setup pass sends the request once the delegate is known present (its room
/// list answered, or its registration acked, freenet/river#757) or, failing
/// both, after [`DM_LOAD_FALLBACK_MS`]; if the send fails or the pass is
/// superseded, the next pass (reconnect, wake or Retry) sends it. Until then every waiting save is parked, including
/// `LiveImportSeam::flush` in the crate-migration walk, which therefore stalls
/// (without sealing anything) until a pass sends the request.
///
/// Extracted as a pure/generic helper (rather than inlined into
/// [`save_outbound_dms_to_delegate`]) so it's unit-testable with small,
/// fast intervals instead of the real 15s production bound.
async fn await_flag_with_bound(
    flag: &AtomicBool,
    request: &AtomicU32,
    interval: std::time::Duration,
    max_polls: u32,
) -> bool {
    await_flag_with_polls(flag, request, max_polls, || crate::util::sleep(interval)).await
}

/// [`await_flag_with_bound`] with the wait between polls supplied by the
/// caller, so tests can drive the polls one at a time.
async fn await_flag_with_polls<S, F>(
    flag: &AtomicBool,
    request: &AtomicU32,
    max_polls: u32,
    mut between_polls: S,
) -> bool
where
    S: FnMut() -> F,
    F: std::future::Future<Output = ()>,
{
    if flag.load(Ordering::Acquire) {
        return true;
    }
    let mut timed_request = 0;
    let mut polls_since_request = 0;
    while polls_since_request < max_polls {
        between_polls().await;
        if flag.load(Ordering::Acquire) {
            return true;
        }
        let current = request.load(Ordering::Acquire);
        if current != timed_request {
            timed_request = current;
            polls_since_request = 0;
        }
        if current != 0 {
            polls_since_request += 1;
        }
    }
    warn!(
        "Outbound-DMs hydration wait timed out after {} polls — proceeding with the save \
         anyway using whatever state is currently in memory (freenet/river#530)",
        max_polls
    );
    false
}

/// Wait for [`OUTBOUND_DMS_HYDRATED`], bounded by
/// [`OUTBOUND_DMS_HYDRATION_MAX_POLLS`] once the DM request is out, so a lost
/// `GetResponse` can't hang forever. See [`await_flag_with_bound`].
///
/// A save that gives up here writes a store that lacks whatever is on disk.
/// If the `GetResponse` then arrives, it merges the full data into memory, and
/// [`mark_outbound_dms_hydrated`] runs one catch-up save so the merged store
/// replaces the partial one.
async fn await_outbound_dms_hydration() {
    let hydrated = await_flag_with_bound(
        &OUTBOUND_DMS_HYDRATED,
        &OUTBOUND_DMS_HYDRATION_REQUEST,
        OUTBOUND_DMS_HYDRATION_POLL_INTERVAL,
        OUTBOUND_DMS_HYDRATION_MAX_POLLS,
    )
    .await;
    record_hydration_wait_outcome(hydrated, &OUTBOUND_DMS_SAVED_BEFORE_HYDRATION);
}

/// Set when a DM save gave up waiting for hydration; consumed by
/// [`mark_outbound_dms_hydrated`], which then runs one catch-up save.
static OUTBOUND_DMS_SAVED_BEFORE_HYDRATION: AtomicBool = AtomicBool::new(false);

fn record_hydration_wait_outcome(hydrated: bool, saved_before_hydration: &AtomicBool) {
    if !hydrated {
        saved_before_hydration.store(true, Ordering::Release);
    }
}

/// Whether hydration landing now needs a catch-up save. At most once per
/// timed-out save episode.
fn take_catch_up_save(saved_before_hydration: &AtomicBool) -> bool {
    saved_before_hydration.swap(false, Ordering::AcqRel)
}

/// Serialize the current [`OUTBOUND_DMS`] cache and persist it via the
/// chat delegate. Caller is responsible for having already mutated the
/// cache before invoking this. Fire-and-forget at most call sites —
/// the StoreResponse comes back through the normal message loop and is
/// logged but not awaited on the hot path.
///
/// **Waits for hydration to complete first (freenet/river#530).** Before the
/// CURRENT delegate's `OUTBOUND_DMS_STORAGE_KEY` `GetResponse` has been
/// processed, `OUTBOUND_DMS`/`HIDDEN_DM_THREADS` may not yet reflect
/// whatever is already persisted. Writing now would publish a truncated
/// snapshot that permanently overwrites the disk copy — the mechanism
/// behind the #530 archive/plaintext loss. `Ok(())` from this function always
/// means the delegate write was actually attempted (and, barring a
/// transport error, completed) — callers that depend on that durability
/// contract (e.g. the crate-migration walk's `LiveImportSeam::flush`, which
/// seals a predecessor as migrated on `Ok`) are not lied to by an early,
/// unwritten return.
///
/// Coalesced via [`coalesce_save`] (was a hand-rolled copy of the same
/// pattern until freenet/river#246 extracted the primitive): a chain
/// of N rapid mutations produces at most 2 delegate writes, and a
/// queued caller whose own loop runs zero iterations still returns the
/// authoritative result of the catch-up save that covered its
/// mutation.
pub async fn save_outbound_dms_to_delegate() -> Result<(), String> {
    await_outbound_dms_hydration().await;
    coalesce_save(
        &OUTBOUND_DMS_SAVE_STATE,
        "Outbound-DMs",
        do_save_outbound_dms_to_delegate,
    )
    .await
}

/// Keep this session's outbound-DM saves waiting until the guard is dropped,
/// after any in flight has finished. For code that changes the stored value
/// itself: a save snapshots memory first, so one in flight could undo it.
pub(crate) async fn hold_outbound_dm_saves() -> futures::lock::MutexGuard<'static, ()> {
    OUTBOUND_DMS_SAVE_STATE.mutex.lock().await
}

async fn do_save_outbound_dms_to_delegate() -> Result<(), String> {
    use crate::components::direct_messages::{HIDDEN_DM_THREADS, OUTBOUND_DMS};

    let store = {
        let cache = OUTBOUND_DMS.read();
        let mut entries: Vec<OutboundDmEntry> = cache.by_token.values().cloned().collect();
        // Stable order keeps the saved blob byte-identical across runs
        // when no entries changed, so a save that's a no-op on disk
        // doesn't churn the delegate's "modified" bookkeeping.
        entries.sort_by(|a, b| {
            a.room_owner_vk
                .cmp(&b.room_owner_vk)
                .then_with(|| a.recipient.cmp(&b.recipient))
                .then_with(|| a.purge_token.0.cmp(&b.purge_token.0))
        });
        drop(cache);

        // Snapshot the hide-list (#261) under its own guard, then sort
        // for the same byte-identity rationale.
        let mut hidden_threads = {
            let hidden = HIDDEN_DM_THREADS.read();
            hidden.values().cloned().collect::<Vec<_>>()
        };
        hidden_threads.sort_by(|a, b| {
            a.room_owner_vk
                .cmp(&b.room_owner_vk)
                .then_with(|| a.peer.cmp(&b.peer))
        });

        OutboundDmStore {
            entries,
            hidden_threads,
        }
    };

    let mut buffer = Vec::new();
    ciborium::ser::into_writer(&store, &mut buffer)
        .map_err(|e| format!("Failed to serialize outbound DMs: {}", e))?;

    let request = ChatDelegateRequestMsg::StoreRequest {
        key: ChatDelegateKey::new(OUTBOUND_DMS_STORAGE_KEY.to_vec()),
        value: buffer,
    };

    match send_delegate_request(request).await {
        Ok(ChatDelegateResponseMsg::StoreResponse { result, .. }) => result?,
        Ok(other) => {
            return Err(format!(
                "Unexpected response: {}",
                crate::components::app::freenet_api::response_handler::describe_delegate_response(
                    &other
                )
            ))
        }
        Err(e) => return Err(e),
    }

    crate::components::app::moved_dms::after_save(&store.entries).await;
    Ok(())
}

/// Insert a freshly-sent outbound DM into the in-memory cache and
/// queue a delegate write. Enforces the same per-pair cap the contract
/// applies: if `(room, recipient)` already has
/// `MAX_DM_MESSAGES_PER_PAIR` entries cached, the oldest is evicted so
/// the cache stays bounded.
///
/// Writes `OUTBOUND_DMS` directly, so call it only from inside a
/// [`crate::util::defer`] closure (the WASM signal-safety rules). Both
/// senders do, in the same closure that adds the DM to `ROOMS`, so the sent
/// bubble renders with its plaintext from its first frame, and an open
/// thread's jump to it lands on its final height.
/// `defer_only_writers_are_called_inside_defer` enforces this.
pub fn save_outbound_dm_now(
    room_owner_vk: ed25519_dalek::VerifyingKey,
    sender: MemberId,
    recipient: MemberId,
    purge_token: PurgeToken,
    timestamp: u64,
    plaintext: String,
) {
    use crate::components::direct_messages::OUTBOUND_DMS;

    let entry = OutboundDmEntry {
        room_owner_vk: room_owner_vk.to_bytes(),
        sender,
        recipient,
        purge_token,
        timestamp,
        plaintext,
    };

    OUTBOUND_DMS.with_mut(|cache| {
        cache.by_token.insert(
            (room_owner_vk, entry.recipient, entry.purge_token),
            entry.clone(),
        );

        // Per-pair cap eviction: drop the oldest entries for this
        // (room, sender, recipient) tuple until we are back under
        // the contract's cap.
        let room_bytes = room_owner_vk.to_bytes();
        let mut pair_entries: Vec<_> = cache
            .by_token
            .iter()
            .filter(|(_, e)| {
                e.room_owner_vk == room_bytes
                    && e.sender == entry.sender
                    && e.recipient == entry.recipient
            })
            .map(|(k, e)| (*k, e.timestamp))
            .collect();
        if pair_entries.len() > MAX_DM_MESSAGES_PER_PAIR {
            pair_entries.sort_by_key(|(_, ts)| *ts);
            let drop_count = pair_entries.len() - MAX_DM_MESSAGES_PER_PAIR;
            for (key, _) in pair_entries.into_iter().take(drop_count) {
                cache.by_token.remove(&key);
            }
        }
    });

    crate::util::safe_spawn_local(async {
        if let Err(e) = save_outbound_dms_to_delegate().await {
            warn!("Failed to persist outbound DM cache: {}", e);
        }
    });
}

/// The `(recipient, token)` of every direct message in `room` that its recipient
/// purged. No plaintext copy of these may be shown or kept.
pub(crate) fn purged_dms(room: &RoomData) -> impl Iterator<Item = (MemberId, PurgeToken)> + '_ {
    room.room_state
        .direct_messages
        .purges
        .iter()
        .flat_map(|envelope| {
            envelope
                .state
                .purged
                .iter()
                .map(|token| (envelope.recipient_id, *token))
        })
}

/// Drop cached outbound-DM entries whose token appears in some
/// recipient's purge envelope on a loaded room. This is the explicit
/// tombstone signal — the recipient signed an `AuthorizedRecipientPurges`
/// listing this token, so the contract has already dropped the
/// matching ciphertext via `post_apply_cleanup` and we should drop the
/// matching plaintext in lockstep.
///
/// Called from a `use_effect` in `App()` that subscribes to ROOMS, so
/// it fires after every room-state mutation. Persists the trimmed
/// cache if anything was actually removed.
///
/// **Why we ONLY act on purge envelopes (not on "ciphertext missing
/// from `direct_messages.messages`")** — original PR-review BLOCKING
/// finding: prune-clobbers-cache on cold start. If we pruned on the
/// negative "no longer in `messages`" signal, then a cold-start
/// sequence where `OUTBOUND_DMS` hydrates BEFORE the room contract
/// state finishes loading (which can happen any time `rooms_data` and
/// `outbound_dms` were last saved in different orders, or when the
/// network-backed `direct_messages` state lags behind the delegate's
/// `outbound_dms` blob) would wipe every cached entry and persist the
/// empty result — destroying the user's outbound plaintext history.
///
/// Purge envelopes don't have that race: a recipient envelope is
/// monotonically versioned and never disappears, so its presence is
/// always a true tombstone signal regardless of how fresh the rest of
/// the room state is.
pub fn prune_outbound_dms_for_purges() {
    use crate::components::direct_messages::OUTBOUND_DMS;

    // Collect the tombstoned `(room, recipient, token)` triples from
    // every loaded room's purge envelopes. `try_read` so we cooperate
    // with any in-flight write.
    let purged_keys: std::collections::HashSet<(
        ed25519_dalek::VerifyingKey,
        MemberId,
        PurgeToken,
    )> = {
        let Ok(rooms) = ROOMS.try_read() else {
            return;
        };
        let mut keys = std::collections::HashSet::new();
        for (owner_vk, room_data) in &rooms.map {
            keys.extend(purged_dms(room_data).map(|(to, token)| (*owner_vk, to, token)));
        }
        keys
    };
    if purged_keys.is_empty() {
        return;
    }

    // Compute the intersection via a read-only borrow so we can skip
    // the entire defer/with_mut path when nothing needs removal.
    // Skipping the `with_mut` is required for the App() use_effect
    // not to loop on its own writes — see fn doc.
    let to_remove: Vec<(ed25519_dalek::VerifyingKey, MemberId, PurgeToken)> = {
        let Ok(cache) = OUTBOUND_DMS.try_read() else {
            return;
        };
        cache
            .by_token
            .keys()
            .filter(|k| purged_keys.contains(k))
            .copied()
            .collect()
    };
    if to_remove.is_empty() {
        return;
    }

    let removed = to_remove.len();
    crate::util::defer(move || {
        OUTBOUND_DMS.with_mut(|cache| {
            for key in &to_remove {
                cache.by_token.remove(key);
            }
        });
        info!(
            "Pruned {} outbound-DM cache entries against purge envelopes",
            removed
        );
        crate::util::safe_spawn_local(async {
            if let Err(e) = save_outbound_dms_to_delegate().await {
                warn!("Failed to persist pruned outbound DM cache: {}", e);
            }
        });
    });
}

/// Drop every cached outbound-DM plaintext entry and archived-thread entry for
/// `owner_vk`'s room from the in-memory `OUTBOUND_DMS` / `HIDDEN_DM_THREADS`
/// signals and persist the trimmed store.
///
/// The UI counterpart of the CLI `identity import --force` prune
/// (freenet/river#414): when an identity overwrite swaps `self_sk` for a room,
/// the OLD identity's outbound-DM plaintext and archive state must not leak into
/// (or wrongly hide threads for) the NEW identity. Call ONLY when the key
/// actually changed.
///
/// `new_member_id` is the CURRENT (post-overwrite) identity's `MemberId`; the
/// tombstone drops any hydrated entry NOT authored by it.
///
/// Signal-safe: all mutation runs inside `crate::util::defer()`; the delegate
/// persist is a coalesced `safe_spawn_local`. No-op (skips the whole
/// defer/with_mut) when nothing is cached for the room.
pub fn prune_dm_state_for_room(owner_vk: ed25519_dalek::VerifyingKey, new_member_id: MemberId) {
    use crate::components::direct_messages::{HIDDEN_DM_THREADS, OUTBOUND_DMS};

    // Record the prune tombstone UNCONDITIONALLY and FIRST (freenet/river#414
    // P2-3): the outbound-DM store loads via a separate fire-and-forget request,
    // so the signals may still be empty here while the OLD identity's entries are
    // in flight. The tombstone (keyed to the NEW identity) makes
    // `hydrate_outbound_dms_cache` / `hydrate_hidden_dm_threads` drop those
    // entries when they arrive, instead of resurrecting the replaced identity's
    // DM state. Must run before the has-nothing-cached early return below.
    record_dm_prune_tombstone(owner_vk, new_member_id);

    // Re-seed `DM_LAST_SEEN` for the NEW identity (freenet/river#414 round-10 P2):
    // that map is keyed only by `(room, peer)`, so the OLD identity's last-seen
    // cutoffs would otherwise carry over and wrongly suppress unread badges for
    // messages the new identity has never seen. Runs before the early return —
    // it does not depend on the outbound-DM cache being populated.
    crate::components::direct_messages::reseed_dm_last_seen_for_room(owner_vk);

    // `try_read` so we cooperate with any in-flight write; skip the whole
    // defer path when there is nothing cached for this room.
    let has_entries = {
        let Ok(cache) = OUTBOUND_DMS.try_read() else {
            return;
        };
        cache.by_token.keys().any(|(room, _, _)| *room == owner_vk)
    };
    let has_hidden = {
        let Ok(hidden) = HIDDEN_DM_THREADS.try_read() else {
            return;
        };
        hidden.keys().any(|(room, _)| *room == owner_vk)
    };
    if !has_entries && !has_hidden {
        return;
    }

    crate::util::defer(move || {
        OUTBOUND_DMS.with_mut(|cache| {
            cache.by_token.retain(|(room, _, _), _| *room != owner_vk);
        });
        HIDDEN_DM_THREADS.with_mut(|hidden| {
            hidden.retain(|(room, _), _| *room != owner_vk);
        });
        info!("Pruned outbound-DM cache + archive state for a replaced room identity");
        crate::util::safe_spawn_local(async {
            if let Err(e) = save_outbound_dms_to_delegate().await {
                warn!(
                    "Failed to persist pruned DM state after identity replace: {}",
                    e
                );
            }
        });
    });
}

/// The direct messages the user's identity in room `owner_vk` sent, with its
/// archive list: the only readable copy of them, which [`prune_dm_state_for_room`]
/// deletes. `Err` while the stored ones have not been read.
pub(crate) async fn sent_dms_of_room(owner_vk: VerifyingKey) -> Result<OutboundDmStore, String> {
    use crate::components::direct_messages::{HIDDEN_DM_THREADS, OUTBOUND_DMS};
    await_outbound_dms_hydration().await;
    if !OUTBOUND_DMS_HYDRATED.load(Ordering::Acquire) {
        return Err("your sent direct messages have not loaded yet".into());
    }
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::util::defer(move || {
        let _ = tx.send(OutboundDmStore {
            entries: OUTBOUND_DMS
                .peek()
                .by_token
                .iter()
                .filter(|((room, _, _), _)| *room == owner_vk)
                .map(|(_, entry)| entry.clone())
                .collect(),
            hidden_threads: HIDDEN_DM_THREADS
                .peek()
                .iter()
                .filter(|((room, _), _)| *room == owner_vk)
                .map(|(_, entry)| entry.clone())
                .collect(),
        });
    });
    rx.await
        .map_err(|_| "your sent direct messages could not be read".into())
}

/// Put back what [`sent_dms_of_room`] gave, after the switch to the identity
/// that sent it, and store it.
pub(crate) async fn restore_sent_dms(sent: OutboundDmStore) -> Result<(), String> {
    use crate::components::direct_messages::HIDDEN_DM_THREADS;
    if sent.entries.is_empty() && sent.hidden_threads.is_empty() {
        return Ok(());
    }
    let (tx, rx) = futures::channel::oneshot::channel();
    // `defer` is FIFO: this runs after the prune the switch queued.
    crate::util::defer(move || {
        hydrate_outbound_dms_cache_now(sent.entries);
        HIDDEN_DM_THREADS.with_mut(|hidden| {
            for entry in sent.hidden_threads {
                if let Ok(room) = VerifyingKey::from_bytes(&entry.room_owner_vk) {
                    hidden.entry((room, entry.peer)).or_insert(entry);
                }
            }
        });
        let _ = tx.send(());
    });
    rx.await.map_err(|_| "interrupted".to_owned())?;
    save_outbound_dms_to_delegate().await
}

fn create_chat_delegate_container() -> DelegateContainer {
    let delegate_bytes = include_bytes!("../../../public/contracts/chat_delegate.wasm");
    let delegate_code = DelegateCode::from(delegate_bytes.to_vec());
    let params = Parameters::from(Vec::<u8>::new());
    let delegate = Delegate::from((&delegate_code, &params));
    DelegateContainer::Wasm(DelegateWasmAPIVersion::V1(delegate))
}

/// Extract the key from a request message for tracking purposes.
/// Pending-request correlation keys for the compare-and-swap storage ops
/// (freenet/river#345). These deliberately differ from the plain storage-key
/// bytes so an in-flight CAS save's response slot cannot be stolen by a
/// concurrent plain `GetResponse`/`StoreResponse` for the SAME storage key —
/// e.g. the cold-start rooms load (a fire-and-forget `GetRequest{rooms_data}`)
/// landing while a CAS save for `rooms_data` is awaiting. The delegate echoes
/// the original `key` in its response, so the response handler rebuilds the
/// same correlation key via these helpers.
pub(crate) fn cas_store_correlation_key(key: &ChatDelegateKey) -> Vec<u8> {
    let mut k = b"__cas_store__:".to_vec();
    k.extend_from_slice(key.as_bytes());
    k
}

pub(crate) fn get_versioned_correlation_key(key: &ChatDelegateKey) -> Vec<u8> {
    let mut k = b"__get_versioned__:".to_vec();
    k.extend_from_slice(key.as_bytes());
    k
}

/// The correlation base for `ListRequest`/`ListResponse`.
///
/// `ListRequest` carries no key, so unlike every other KV op there is nothing in
/// the response to rebuild a correlation key FROM — both sides must construct it
/// from the same literal. When that literal was written out by hand at each side
/// they drifted: the request side scoped it by target delegate
/// (`legacy_scoped_correlation`) while the response side rebuilt it bare, so a
/// legacy `ListRequest`'s waiter could never be completed. Both sides now call
/// this, so the base cannot drift again. The delegate-scoping half — the half
/// B1 actually broke — is pinned by
/// `request_and_response_correlation_keys_round_trip`, which round-trips
/// through the real `PENDING_REQUESTS` registry.
pub(crate) fn list_request_correlation_key() -> Vec<u8> {
    b"__list_request__".to_vec()
}

/// The response-side mirror of [`get_request_key`] for the storage ops that
/// correlate through `PENDING_REQUESTS`.
///
/// `Some(base)` is the UNSCOPED correlation base; the caller applies
/// `legacy_scoped_correlation` when the responding delegate is a legacy one,
/// in exactly ONE place, so no individual variant of the STORAGE family can be
/// left unscoped. (The four non-storage responses are not scoped at all; see
/// the note on `None` below.)
/// `None` means the response is correlated by one of the `complete_pending_*`
/// helpers instead (signing-key, public-key, sign, room-subscription). Those
/// use the SAME `PENDING_REQUESTS` map under their own prefixed keys — there
/// is only one map. That matters: the request side scopes EVERY variant for a
/// legacy target, while the response side scopes only the storage family, so
/// if one of those four were ever sent to a legacy delegate it would be B1
/// again, one layer over. Today none is (only `GetRequest` and `ListRequest`
/// go to legacy delegates), which is what makes this safe.
///
/// This exists because the two sides of the seam were previously written out
/// by hand, per variant, at two call sites — and drifted. `ListResponse` was
/// rebuilt bare while its request had registered under a delegate-scoped key,
/// so every legacy `ListRequest` waiter was uncompletable and the crate walk
/// timed out on all 27 generations. Keeping the derivation here, paired with
/// `get_request_key`, is what makes
/// `request_and_response_correlation_keys_round_trip` able to check BOTH sides
/// of the seam instead of one.
pub(crate) fn response_correlation_base(response: &ChatDelegateResponseMsg) -> Option<Vec<u8>> {
    match response {
        ChatDelegateResponseMsg::GetResponse { key, .. }
        | ChatDelegateResponseMsg::StoreResponse { key, .. }
        | ChatDelegateResponseMsg::DeleteResponse { key, .. } => Some(key.as_bytes().to_vec()),
        // CAS storage responses (freenet/river#345) correlate on DISTINCT keys
        // (prefix + storage key) so they can't be confused with a concurrent
        // plain Get/Store for the same storage key.
        ChatDelegateResponseMsg::GetVersionedResponse { key, .. } => {
            Some(get_versioned_correlation_key(key))
        }
        ChatDelegateResponseMsg::CasStoreResponse { key, .. } => {
            Some(cas_store_correlation_key(key))
        }
        // `ListResponse` carries no key: the base is the shared literal.
        ChatDelegateResponseMsg::ListResponse { .. } => Some(list_request_correlation_key()),
        // Enumerated, NOT a `_ =>` catch-all, deliberately. This function
        // exists to stop per-variant correlation drift, and a catch-all would
        // re-open exactly the class of bug B1 was: a newly added storage
        // variant would silently correlate to nothing (`completed` stays
        // false, the waiter never fires) instead of failing to compile. These
        // four correlate through their own registries and never touch
        // `PENDING_REQUESTS`.
        ChatDelegateResponseMsg::StoreSigningKeyResponse { .. }
        | ChatDelegateResponseMsg::GetPublicKeyResponse { .. }
        | ChatDelegateResponseMsg::SignResponse { .. }
        | ChatDelegateResponseMsg::EnsureRoomSubscriptionResponse { .. } => None,
    }
}

fn get_request_key(request: &ChatDelegateRequestMsg) -> Vec<u8> {
    match request {
        // Key-value storage operations
        ChatDelegateRequestMsg::StoreRequest { key, .. } => key.as_bytes().to_vec(),
        ChatDelegateRequestMsg::GetRequest { key } => key.as_bytes().to_vec(),
        ChatDelegateRequestMsg::DeleteRequest { key } => key.as_bytes().to_vec(),
        ChatDelegateRequestMsg::ListRequest => list_request_correlation_key(),
        // CAS storage ops use DISTINCT correlation keys (freenet/river#345)
        // so a concurrent plain Get/Store response for the same storage key
        // can't steal the awaiting save's slot. See the helper doc-comments.
        ChatDelegateRequestMsg::GetVersionedRequest { key } => get_versioned_correlation_key(key),
        ChatDelegateRequestMsg::CasStoreRequest { key, .. } => cas_store_correlation_key(key),

        // Signing key management
        ChatDelegateRequestMsg::StoreSigningKey { room_key, .. } => {
            let mut key = SIGNING_KEY_PREFIX.to_vec();
            key.extend_from_slice(room_key);
            key
        }
        ChatDelegateRequestMsg::GetPublicKey { room_key } => {
            let mut key = PUBLIC_KEY_PREFIX.to_vec();
            key.extend_from_slice(room_key);
            key
        }

        // Signing operations - use prefix + room_key + request_id for uniqueness
        ChatDelegateRequestMsg::SignMessage {
            room_key,
            request_id,
            ..
        }
        | ChatDelegateRequestMsg::SignMember {
            room_key,
            request_id,
            ..
        }
        | ChatDelegateRequestMsg::SignBan {
            room_key,
            request_id,
            ..
        }
        | ChatDelegateRequestMsg::SignConfig {
            room_key,
            request_id,
            ..
        }
        | ChatDelegateRequestMsg::SignMemberInfo {
            room_key,
            request_id,
            ..
        }
        | ChatDelegateRequestMsg::SignSecretVersion {
            room_key,
            request_id,
            ..
        }
        | ChatDelegateRequestMsg::SignEncryptedSecret {
            room_key,
            request_id,
            ..
        }
        | ChatDelegateRequestMsg::SignUpgrade {
            room_key,
            request_id,
            ..
        } => {
            let mut key = SIGN_PREFIX.to_vec();
            key.extend_from_slice(room_key);
            key.extend_from_slice(&request_id.to_le_bytes());
            key
        }

        // EnsureRoomSubscription: callers now `await` the response so the
        // delegate can refuse with "no signing key on file" and the UI can
        // clear its per-session dedup for a retry. The response is routed via
        // `complete_pending_room_subscription_request` from the response
        // handler. The key includes `request_id` so concurrent or sequential
        // calls for the same `room_owner_vk` can't collide on the same
        // pending-request slot (PR #276 review feedback).
        ChatDelegateRequestMsg::EnsureRoomSubscription {
            room_owner_vk,
            request_id,
            ..
        } => {
            let mut key = ROOM_SUBSCRIPTION_PREFIX.to_vec();
            key.extend_from_slice(room_owner_vk);
            key.extend_from_slice(&request_id.to_le_bytes());
            key
        }
    }
}

/// Build the pending-request correlation key for a request sent to a NON-current
/// (legacy) delegate: the bare storage correlation prefixed with the target
/// delegate's bytes. Without this, a legacy read of `room:A` and a current (or
/// other-legacy) read of `room:A` register under the SAME bare key in the
/// single-waiter `PENDING_REQUESTS` map, so one overwrites the other and a
/// response is delivered to the wrong waiter — migrating stale per-room data
/// across delegate generations (codex/skeptical re-review). The response side
/// rebuilds this same key from the responding delegate (`is_legacy_delegate`).
pub(crate) fn legacy_scoped_correlation(delegate_key: &DelegateKey, base: &[u8]) -> Vec<u8> {
    let mut k = b"__delegate__:".to_vec();
    k.extend_from_slice(delegate_key.bytes());
    k.push(b':');
    k.extend_from_slice(base);
    k
}

/// Counts one request handed to the chat delegate, for the test hook
/// `delegateRequestsSent`. Called at every site that builds a `DelegateOp`.
#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
fn note_delegate_send() {
    crate::test_hooks::note_delegate_request();
}

#[cfg(not(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync")))]
fn note_delegate_send() {}

/// Send a request to the current delegate. If it is full, message history gives
/// way to what the request stores.
pub async fn send_delegate_request(
    request: ChatDelegateRequestMsg,
) -> Result<ChatDelegateResponseMsg, String> {
    use crate::message_history::{make_room, send_before_history};
    send_before_history(
        request,
        send_to_current_delegate,
        |answer| answer.as_ref().ok(),
        make_room,
    )
    .await
}

/// [`send_delegate_request`] for the message history itself.
pub(crate) async fn send_to_current_delegate(
    request: ChatDelegateRequestMsg,
) -> Result<ChatDelegateResponseMsg, String> {
    // Current delegate: bare correlation (unchanged — keeps the proven path,
    // including signing ops, exactly as-is). Reuse the session-cached delegate
    // key (freenet/river#246).
    let key_bytes = get_request_key(&request);
    send_delegate_request_inner(CHAT_DELEGATE_KEY.clone(), request, key_bytes).await
}

/// Like [`send_delegate_request`] but targets a SPECIFIC delegate key — used by
/// the legacy-migration probe to read per-room keys from an old (legacy)
/// delegate generation (freenet/river#345 / #65). The correlation is scoped by
/// the target delegate (see [`legacy_scoped_correlation`]) so concurrent reads
/// of the same storage key against different delegates can't collide.
pub async fn send_delegate_request_to(
    delegate_key: DelegateKey,
    request: ChatDelegateRequestMsg,
) -> Result<ChatDelegateResponseMsg, String> {
    let key_bytes = legacy_scoped_correlation(&delegate_key, &get_request_key(&request));
    send_delegate_request_inner(delegate_key, request, key_bytes).await
}

/// A delegate request that has been SENT and is awaiting its response.
///
/// Splitting "send" from "await response" (vs. the combined
/// [`send_delegate_request`]) lets a caller fire many requests and then await
/// them concurrently. This is what collapses the startup room load's N serial
/// round-trips into ~1 (freenet/river#417): the per-room `GetRequest`s are
/// ENQUEUED sequentially — each enqueue does only the synchronous WS send, so
/// the `WEB_API` borrow never overlaps another (a concurrent second borrow
/// would be a `RefCell` double-borrow panic in single-threaded WASM) — and then
/// their responses are awaited together via `join_all`.
pub(crate) struct PendingDelegateRequest {
    receiver: oneshot::Receiver<ChatDelegateResponseMsg>,
    /// The `PENDING_REQUESTS` correlation key, needed to evict the waiter on a
    /// timeout.
    key_bytes: Vec<u8>,
}

/// Enqueue a request to the CURRENT delegate (bare correlation), returning a
/// [`PendingDelegateRequest`] to await. The send/await split of
/// [`send_delegate_request`], for concurrent fan-out (freenet/river#417).
pub(crate) async fn enqueue_delegate_request(
    request: ChatDelegateRequestMsg,
) -> Result<PendingDelegateRequest, String> {
    let key_bytes = get_request_key(&request);
    enqueue_delegate_request_inner(CHAT_DELEGATE_KEY.clone(), request, key_bytes).await
}

/// Enqueue a request to a SPECIFIC (legacy) delegate, correlation scoped by the
/// target delegate (see [`legacy_scoped_correlation`]) — the send/await split of
/// [`send_delegate_request_to`]. Used by the crate-migration walk's pre-warm,
/// which fires many probes concurrently; the per-delegate scoping is what makes
/// that safe in the single-waiter `PENDING_REQUESTS` map.
pub(crate) async fn enqueue_delegate_request_to(
    delegate_key: DelegateKey,
    request: ChatDelegateRequestMsg,
) -> Result<PendingDelegateRequest, String> {
    let key_bytes = legacy_scoped_correlation(&delegate_key, &get_request_key(&request));
    enqueue_delegate_request_inner(delegate_key, request, key_bytes).await
}

/// Register the response waiter and SEND the request, WITHOUT awaiting the
/// response. Returns a [`PendingDelegateRequest`] the caller awaits (once, or
/// many concurrently via [`await_delegate_response`]).
///
/// The `WEB_API` write borrow is confined to the synchronous `api.send()` here.
/// `WebApi::send` does not yield for sub-`CHUNK_THRESHOLD` payloads (all delegate
/// request payloads are small keys), so awaiting each enqueue sequentially keeps
/// the borrows strictly non-overlapping — the concurrency happens only in the
/// subsequent `await_delegate_response` phase, which holds no `WEB_API` borrow.
async fn enqueue_delegate_request_inner(
    delegate_key: DelegateKey,
    request: ChatDelegateRequestMsg,
    key_bytes: Vec<u8>,
) -> Result<PendingDelegateRequest, String> {
    note_delegate_send();
    debug!(
        "Sending delegate request: {}",
        crate::components::app::freenet_api::response_handler::describe_delegate_request(&request)
    );

    // Create a oneshot channel to receive the response
    let (sender, receiver) = oneshot::channel();

    // Register the pending request
    {
        let mut pending = PENDING_REQUESTS
            .lock()
            .map_err(|e| format!("Failed to lock pending requests: {}", e))?;
        pending.insert(key_bytes.clone(), sender);
    }

    // Serialize the request
    let mut payload = Vec::new();
    ciborium::ser::into_writer(&request, &mut payload)
        .map_err(|e| format!("Failed to serialize request: {}", e))?;

    info!("Serialized request payload size: {} bytes", payload.len());

    let app_msg = freenet_stdlib::prelude::ApplicationMessage::new(payload);

    // Prepare the delegate request, targeting the delegate using its key
    let delegate_request = DelegateOp(DelegateRequest::ApplicationMessages {
        key: delegate_key, // Target the delegate instance
        params: Parameters::from(Vec::<u8>::new()),
        inbound: vec![freenet_stdlib::prelude::InboundDelegateMsg::ApplicationMessage(app_msg)],
    });

    // Get the API and send the request, releasing the lock before returning.
    // The borrow is confined to this synchronous send (no yield for small
    // payloads), so sequential enqueue calls never overlap the borrow.
    let api_result = {
        let mut web_api = WEB_API.write();
        if let Some(api) = web_api.as_mut() {
            // Send the request while holding the lock
            api.send(delegate_request).await
        } else {
            Err(freenet_stdlib::client_api::Error::ConnectionClosed)
        }
    };

    // Handle send errors - remove the pending request if send failed
    if let Err(e) = api_result {
        if let Ok(mut pending) = PENDING_REQUESTS.lock() {
            pending.remove(&key_bytes);
        }
        return Err(format!("Failed to send delegate request: {}", e));
    }

    info!("Request sent, waiting for response...");
    Ok(PendingDelegateRequest {
        receiver,
        key_bytes,
    })
}

/// The typed outcome of awaiting a delegate response. The crate-migration
/// walk needs the three cases kept apart: a timeout is SILENCE (never
/// "absent"), and a cancellation is a displaced waiter (never an answer at
/// all). String-matching the legacy error messages would make that mapping
/// rot silently, hence the enum.
pub(crate) enum DelegateAwaitOutcome {
    /// The delegate executed and replied.
    Response(ChatDelegateResponseMsg),
    /// No response within the 10 s bound; the waiter was evicted.
    TimedOut,
    /// The waiter's sender was dropped without a response — another request
    /// re-registered the same correlation key in the single-waiter
    /// `PENDING_REQUESTS` map.
    Cancelled,
}

/// Await the response for a request already sent via `enqueue_delegate_request*`.
/// Many of these can be awaited concurrently (e.g. `join_all`) because each holds
/// no `WEB_API` borrow — only its own oneshot receiver and timeout.
pub(crate) async fn await_delegate_response(
    pending: PendingDelegateRequest,
) -> Result<ChatDelegateResponseMsg, String> {
    match await_delegate_response_outcome(pending).await {
        DelegateAwaitOutcome::Response(resp) => Ok(resp),
        DelegateAwaitOutcome::Cancelled => Err("Response channel was cancelled".to_string()),
        DelegateAwaitOutcome::TimedOut => Err("Timeout waiting for delegate response".to_string()),
    }
}

/// [`await_delegate_response`] with the outcome kept as a typed
/// [`DelegateAwaitOutcome`] instead of stringified errors.
pub(crate) async fn await_delegate_response_outcome(
    pending: PendingDelegateRequest,
) -> DelegateAwaitOutcome {
    let PendingDelegateRequest {
        receiver,
        key_bytes,
    } = pending;

    // Wait for the response with a timeout
    // Use WASM-compatible sleep from util module
    // Delegate runs locally on the same node, so responses should be near-instant.
    // However, first-time WASM compilation on slow mobile devices can take several
    // seconds. 10s balances responsiveness with device compatibility.
    let timeout = Box::pin(crate::util::sleep(std::time::Duration::from_secs(10)));

    match select(receiver, timeout).await {
        Either::Left((response, _)) => match response {
            Ok(resp) => {
                debug!(
                    "Received delegate response: {}",
                    crate::components::app::freenet_api::response_handler::describe_delegate_response(&resp)
                );
                DelegateAwaitOutcome::Response(resp)
            }
            Err(_) => DelegateAwaitOutcome::Cancelled,
        },
        Either::Right((_, _)) => {
            // Timeout occurred - remove the pending request
            if let Ok(mut pending) = PENDING_REQUESTS.lock() {
                pending.remove(&key_bytes);
            }
            DelegateAwaitOutcome::TimedOut
        }
    }
}

async fn send_delegate_request_inner(
    delegate_key: DelegateKey,
    request: ChatDelegateRequestMsg,
    key_bytes: Vec<u8>,
) -> Result<ChatDelegateResponseMsg, String> {
    let pending = enqueue_delegate_request_inner(delegate_key, request, key_bytes).await?;
    await_delegate_response(pending).await
}

// =============================================================================
// LEGACY DELEGATE MIGRATION IMPLEMENTATION
// =============================================================================

/// The action to take after the **current** delegate's `GetResponse` for
/// `rooms_data` has been observed. See `decide_legacy_migration_action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegacyMigrationAction {
    /// Current delegate has authoritative state (rooms or tombstones): do not
    /// fire the legacy fan-out (freenet/river#253). (There is no persistent
    /// "done" seal any more: the migration journal decides whether the walk
    /// runs, freenet/river#763.)
    MarkDone,
    /// Current delegate is empty (no record, or a placeholder serialization
    /// with no rooms and no tombstones). Fire the legacy probes — there is
    /// nothing in current to clobber.
    FireMigration,
}

/// Decide what to do with legacy migration based on the **current** delegate's
/// `GetResponse` for `rooms_data`.
///
/// This encodes the gating invariant from freenet/river#253:
/// - If the current delegate holds rooms or tombstones, it is the source of
///   truth and legacy migration must be blocked permanently — a stale legacy
///   snapshot would otherwise overwrite this newer state.
/// - If the current delegate is empty (no record, or just a placeholder
///   serialization with no rooms and no tombstones), legacy migration is
///   safe to fire because there is nothing to clobber.
///
/// `current_has_rooms` is `true` if the current delegate returned at least
/// one entry in `Rooms::map`. `current_has_tombstones` is `true` if at least
/// one entry exists in `Rooms::removed_rooms`. `value_present` is `true` if
/// the `GetResponse` carried `Some(_)` (regardless of whether the bytes
/// deserialize to a non-empty `Rooms`).
pub(crate) fn decide_legacy_migration_action(
    value_present: bool,
    current_has_rooms: bool,
    current_has_tombstones: bool,
) -> LegacyMigrationAction {
    if value_present && (current_has_rooms || current_has_tombstones) {
        LegacyMigrationAction::MarkDone
    } else {
        LegacyMigrationAction::FireMigration
    }
}

/// What a current-delegate `LoadPlan::PerRoom` load should do (freenet/river#345
/// follow-up). Extracted as a pure value so the gating logic is unit-testable
/// off-WASM — the load path itself is too coupled to the Dioxus/WebSocket
/// runtime to drive in a test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PerRoomLoadAction {
    /// Re-run the hand-rolled sweep to recover, with its full hydrate
    /// orchestration, any room a prior interrupted migration failed to write.
    pub recover: bool,
}

/// Decide what a current-delegate per-room load should do, given whether the
/// migration journal reports an interrupted import (freenet/river#763: the
/// status `begin` returned, `interrupted_import()`).
///
/// - **Not interrupted** → the per-room set is the user's data: do not re-run
///   the sweep. (The journaled walk still runs while the journal is incomplete;
///   it is what resolves predecessors, not this.)
/// - **Interrupted** → the set may be missing rooms a partial migration never
///   wrote (freenet/river#760): `recover` (re-run the sweep). Every merge it
///   makes is journal-gated, ranked and tombstone-safe, and its re-save is a
///   per-room CAS read-merge-write, so a room already present merges rather
///   than being overwritten (the freenet/river#253 guarantee).
///
/// There is no "done" seal any more: the journal is the only authority on
/// whether a migration finished. The `localStorage` seal and in-progress flag
/// this replaced never persisted in the gateway's sandboxed iframe.
pub(crate) fn decide_per_room_load_action(migration_interrupted: bool) -> PerRoomLoadAction {
    PerRoomLoadAction {
        recover: migration_interrupted,
    }
}

/// Whether the room set is still being RECOVERED and is therefore NOT yet
/// authoritative for an identity import (freenet/river#414, #763).
///
/// Distinct from `ROOMS_LOAD_STATE == Loaded`: during an interrupted-migration
/// RECOVERY the per-room loader sets `Loaded` (so the partial room list renders
/// instead of a spinner) BEFORE the recovery restores rooms missing from the
/// partial per-room index — and `SAW_FETCH_FAILURE` stays false. Importing an
/// identity for one of those still-missing rooms in that window would
/// misclassify it as new and overwrite its recovered persisted slot with empty
/// state (DATA LOSS). The identity-import gate ANDs
/// `!rooms_recovery_in_progress()` on top of `Loaded && !saw_fetch_failure`.
///
/// True while the migration journal's gate is not open
/// (`migration_journal::current_import_gate`: an import interrupted, a walk
/// running, the journal not read yet or unreadable, rejected items, or a
/// predecessor that may hold rooms not answered yet — the user may override
/// all but the transient ones) OR any awaited load worker is still in
/// flight (`PENDING_LOADS != 0`).
pub(crate) fn rooms_recovery_in_progress() -> bool {
    recovery_in_progress(
        super::freenet_api::migration_journal::current_import_gate(),
        PENDING_LOADS.load(Ordering::Relaxed),
    )
}

/// The pure core of [`rooms_recovery_in_progress`].
pub(crate) fn recovery_in_progress(
    journal_gate: super::freenet_api::migration_journal::ImportGate,
    pending_loads: u32,
) -> bool {
    journal_gate != super::freenet_api::migration_journal::ImportGate::Open || pending_loads != 0
}

// =============================================================================
// ROOM-LIST LOAD STATE (freenet/river#397)
// Drives the rooms rail's non-room display so an empty `ROOMS` map during
// startup / migration doesn't render a blank list that reads as data loss.
// =============================================================================

/// Coarse state of the initial room-list load, consumed by `RoomList` to decide
/// what to show while `ROOMS` is still empty (spinner vs. migrating vs. a calm
/// "no rooms yet"). Deliberately coarse: the room COUNT (from `ROOMS`) decides
/// list-vs-none; this only disambiguates the three non-room states.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RoomsLoadState {
    /// The initial startup load has not resolved yet — the current delegate's
    /// `ListResponse` isn't classified, or a fire-and-forget legacy probe is
    /// outstanding and no migration has started. The honest "we don't know yet".
    Loading,
    /// A delegate/room migration is actively recovering rooms (the case Ivvor
    /// hit after a delegate-WASM upgrade). Shown so a migrating user never reads
    /// the empty rail as "my rooms are gone".
    Migrating,
    /// The load resolved: either rooms are present (the list renders them) or the
    /// user genuinely has none (the calm empty state). Reached ONLY at a real
    /// completion point or the timeout backstop — never speculatively, so an
    /// existing user mid-migration can't flash "no rooms yet".
    Loaded,
    /// A load that we know involved rooms FAILED or stalled — a LISTED
    /// `room:<vk>` key's fetch didn't materialize (transport/parse error), or the
    /// backstop fired while a known-rooms fetch had failed. Renders a distinct
    /// error + Retry block rather than a false "no rooms yet" (freenet/river#397
    /// Codex review 4). Distinguished from a genuine empty by `SAW_FETCH_FAILURE`.
    LoadFailed,
}

/// Reactive room-list load state. Starts `Loading`; advanced to `Loaded` at the
/// real completion points (see `set_rooms_load_state` call sites) and to
/// `Migrating` when a legacy migration re-save starts. A reactive signal because
/// the render must re-run when the state transitions, and a migration's start
/// does not otherwise touch a signal `RoomList` subscribes to.
pub static ROOMS_LOAD_STATE: GlobalSignal<RoomsLoadState> = Global::new(|| RoomsLoadState::Loading);

/// Set the room-list load state, deferred per the Dioxus signal-safety rules
/// (all callers run inside spawned load/migration tasks that may hold a signal
/// borrow). The `peek` guard avoids spurious writes / re-renders when the state
/// is unchanged.
pub(crate) fn set_rooms_load_state(state: RoomsLoadState) {
    crate::util::defer(move || {
        if *ROOMS_LOAD_STATE.peek() != state {
            *ROOMS_LOAD_STATE.write() = state;
        }
    });
}

/// After the current delegate's `ListResponse` is classified as `ProbeLegacy`,
/// pick the load state. A pure decision so the "new user never gets stuck
/// loading" invariant is unit-testable.
///
/// - `fired_legacy_probes == false` — the probe was skipped (already migrated,
///   or already attempted this session), so nothing more is coming: the load is
///   resolved (`Loaded`). This is the fast path for a returning empty user.
/// - `fired_legacy_probes == true` — probes were dispatched fire-and-forget. A
///   migration MIGHT still arrive (existing user with legacy-only data) OR
///   nothing will (brand-new user whose node has no legacy delegates). We cannot
///   tell synchronously, so we stay `Loading`: the migration path flips us to
///   `Migrating`/`Loaded` if data arrives, and the timeout backstop
///   (`backstop_resolve`) flips us to `Loaded` if it doesn't. Staying `Loading`
///   (never optimistic `Loaded`) is what stops an existing user from flashing
///   "no rooms yet" before their migration starts.
pub(crate) fn load_state_after_probe_legacy(fired_legacy_probes: bool) -> RoomsLoadState {
    if fired_legacy_probes {
        RoomsLoadState::Loading
    } else {
        RoomsLoadState::Loaded
    }
}

/// Set `true` whenever a LISTED `room:<vk>` key's GET fails to materialize (a
/// transport `Err`, an unexpected `Ok(other)`, or an unparseable slot) in EITHER
/// the current-delegate per-room load OR a legacy per-room probe. It is NOT set
/// for a definitive `value: None` (a legitimate skip) or a `Tombstone` (a genuine
/// "left room"). This is the signal that distinguishes a genuinely-empty load
/// (new user → Empty) from a failed load of a user who HAS rooms (→ LoadFailed).
/// Reset at the start of a load (`set_up_chat_delegate`) and on Retry
/// (`retry_rooms_load`). freenet/river#397 Codex review 4.
pub(crate) static SAW_FETCH_FAILURE: AtomicBool = AtomicBool::new(false);

/// Record that a listed room's fetch failed to materialize.
pub(crate) fn mark_fetch_failure() {
    SAW_FETCH_FAILURE.store(true, Ordering::Relaxed);
}

/// Whether any LISTED room's fetch failed to materialize during the current
/// load attempt (`SAW_FETCH_FAILURE`).
///
/// This is the COMPLETENESS signal the identity-import gate needs
/// (freenet/river#414, Codex round-6 P1-1): `per_room_terminal` resolves the
/// rail to `Loaded` as soon as ≥1 room materialized, IGNORING whether other
/// listed rooms failed — so `Loaded` alone does NOT mean "every room loaded".
/// A room that failed to hydrate is absent from `ROOMS`, so importing its token
/// would misclassify it as a brand-new room and build-empty over its populated
/// persisted slot (DATA LOSS). The import decision therefore requires
/// `Loaded` AND `!saw_fetch_failure` (a COMPLETE load). Reset at load start and
/// on Retry, so a successful retry clears it.
pub(crate) fn saw_fetch_failure() -> bool {
    SAW_FETCH_FAILURE.load(Ordering::Relaxed)
}

/// The terminal state the backstop resolves a still-non-terminal load to,
/// given the CURRENT state and whether any known-rooms fetch failed. Pure, so
/// every branch is unit-testable. freenet/river#397 Codex review 4/5:
/// - `Migrating` → `LoadFailed`. We only ever set `Migrating` after a non-empty
///   index PROVED rooms exist, so a migration still running at the 60s deadline
///   is a stall of a known-non-empty load — an honest error+retry, NOT Empty.
///   It self-corrects to `List` if the migration later completes and hydrates
///   rooms (a non-empty `ROOMS` outranks the load state).
/// - `Loading` → `LoadFailed` if a known-rooms fetch failed, else `Loaded`
///   (a genuine empty / new user with nothing to load).
/// - `Loaded` / `LoadFailed` are already terminal → returned unchanged.
pub(crate) fn backstop_terminal(
    current: RoomsLoadState,
    saw_fetch_failure: bool,
) -> RoomsLoadState {
    match current {
        RoomsLoadState::Migrating => RoomsLoadState::LoadFailed,
        RoomsLoadState::Loading => {
            if saw_fetch_failure {
                RoomsLoadState::LoadFailed
            } else {
                RoomsLoadState::Loaded
            }
        }
        // Already terminal.
        other => other,
    }
}

/// Whether a backstop timer armed at generation `armed_gen` should still apply
/// its resolution, given the current attempt generation. Pure so the stale-timer
/// invalidation is unit-testable. A retry increments the generation, so a timer
/// from an earlier attempt (or any other late callback) is a no-op and cannot
/// resolve the retry's fresh `Loading`/`Migrating` prematurely. freenet/river#397
/// Codex review 5 (P2a).
pub(crate) fn backstop_should_apply(armed_gen: u32, current_gen: u32) -> bool {
    armed_gen == current_gen
}

/// The current-delegate per-room load terminal (authoritative, awaited — resolves
/// FAST, no waiting on the backstop). Pure decision:
/// - `map` non-empty → `Loaded` (rooms present → the list renders them);
/// - `map` empty AND rooms were listed AND a listed fetch failed → `LoadFailed`
///   (we KNOW rooms exist but couldn't load them — never "no rooms yet");
/// - `map` empty otherwise (nothing listed, or every listed slot was a clean
///   `value: None`/`Tombstone`) → `Loaded` (a genuine empty).
///
/// freenet/river#397 Codex review 4.
pub(crate) fn per_room_terminal(
    map_empty: bool,
    listed_count: usize,
    had_fetch_error: bool,
) -> RoomsLoadState {
    if !map_empty {
        RoomsLoadState::Loaded
    } else if listed_count > 0 && had_fetch_error {
        RoomsLoadState::LoadFailed
    } else {
        RoomsLoadState::Loaded
    }
}

// =============================================================================
// PROGRESS-TRACKED LOAD TERMINATION (freenet/river#397 Codex review 6)
// Termination is driven by the actual load WORK finishing, not a fixed
// wall-clock timer: a pending-worker counter + a debounced quiescence idle
// timer make the primary decision, and a generous hard-max is a last resort.
// =============================================================================

/// Number of ACTIVE awaited load workers (current-delegate load, blob
/// migration, each legacy per-room probe, each legacy single-blob hydrate).
/// While this is non-zero the load is still making progress, so nothing resolves
/// it. Each worker holds a [`LoadWorkerGuard`].
pub(crate) static PENDING_LOADS: AtomicU32 = AtomicU32::new(0);

/// A "progress pulse" bumped whenever a load worker STARTS. It invalidates any
/// armed idle-resolution: a new worker beginning means the load is still active,
/// so a previously-armed quiescence timer must not fire.
pub(crate) static LOAD_ACTIVITY_GEN: AtomicU32 = AtomicU32::new(0);

/// Quiescence window: once the last worker settles with an empty result and no
/// fetch failure, wait this long for a late (fire-and-forget legacy) response
/// before resolving to Empty. A new worker starting (activity-gen bump) cancels
/// it.
///
/// This bounds how long a GENUINELY-empty (new-user) load shows "Loading…"
/// before "No rooms yet" — measured as ~89% of a brand-new user's cold-load
/// time-to-settled on try.freenet.org (freenet/river#417 follow-up; the app
/// shell is already interactive at ~240 ms). It was 4_000 ms; recalibrated
/// toward the actual legacy-probe response burst (~72 fire-and-forget probes over
/// 24 delegate generations, measured ~130 ms spread, all in by ~490 ms on a fast
/// link). Since freenet/river#809 the sweep sends in waves and holds a load
/// worker while the later ones pace, so this timer arms only after the last.
///
/// The FLOOR is set by the one cohort that can flash: a returning user whose
/// CURRENT delegate is empty but a LEGACY delegate still has data (the first load
/// after a delegate-WASM key bump — the #397 case). Their data-bearing legacy
/// response spawns a migrate worker that cancels this timer, but only once the
/// response ARRIVES — so the anti-flash protection is timing-dependent, not
/// structural: if this window elapses first, the rail briefly shows "No rooms
/// yet" then self-corrects to the room list (cosmetic, no data loss). 1_500 ms
/// keeps a ~3x margin over the ~490 ms fast-link burst (covering ~1 s of extra
/// browser↔node RTT for a distant user) while still cutting the new-user
/// cold-load-to-settled from ~4.5 s to ~2 s. Brand-new users get no legacy
/// response at all, so they resolve Empty with zero flash risk regardless.
const LOAD_IDLE_MS: u64 = 1_500;

/// Absolute last-resort safety net (defense-in-depth for invariant 2). The
/// progress-tracked idle resolution terminates first in practice; this only
/// fires if the counter logic ever leaks a worker. Generous so it never
/// pre-empts a genuinely-progressing load.
const LOAD_HARD_MAX_MS: u64 = 60_000;

/// RAII guard marking an active AWAITED load worker (freenet/river#397 review
/// 6/7). `new` captures the current [`LOAD_ATTEMPT_GEN`], increments
/// [`PENDING_LOADS`], and bumps [`LOAD_ACTIVITY_GEN`] (a progress pulse that
/// cancels any armed idle resolution).
///
/// ATTEMPT-SCOPED (review 7): a Retry bumps `LOAD_ATTEMPT_GEN` and zeroes
/// `PENDING_LOADS`, so a worker still in flight from the OLD attempt must not
/// touch the new attempt's state. `Drop` therefore no-ops entirely when the
/// guard's attempt is stale (no decrement, no settle — the count was already
/// zeroed), and its `mark_fetch_failure` / `set_load_state` write helpers (which
/// route through the attempt-gated `mark_fetch_failure_if_current` /
/// `set_load_state_if_current`) gate every global write on still-current, so a
/// stale worker can neither pollute the retry's `SAW_FETCH_FAILURE` nor write its
/// display state.
pub(crate) struct LoadWorkerGuard {
    attempt: u32,
}

impl LoadWorkerGuard {
    pub(crate) fn new() -> Self {
        let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
        PENDING_LOADS.fetch_add(1, Ordering::Relaxed);
        LOAD_ACTIVITY_GEN.fetch_add(1, Ordering::Relaxed);
        // Re-render what reads `pending_load_workers` (freenet/river#802).
        // Deferred: workers start inside tasks. Only in the browser: natively
        // `defer` runs at once with no Dioxus runtime.
        #[cfg(target_arch = "wasm32")]
        crate::util::defer(|| {
            *LOAD_WORKERS_CHANGED.write() += 1;
        });
        LoadWorkerGuard { attempt }
    }

    /// The attempt this worker belongs to — threaded into SPAWNED closures /
    /// helper fns (`hydrate_loaded_rooms`, the blob save closure) that outlive the
    /// guard's sync body, so their late writes gate on the same attempt (review 11).
    /// `load_attempt_is_current(worker.attempt())` is the "am I current" query.
    pub(crate) fn attempt(&self) -> u32 {
        self.attempt
    }

    /// `mark_fetch_failure`, ONLY for the current attempt (review 7/11). Routes
    /// through the uniform helper.
    pub(crate) fn mark_fetch_failure(&self) {
        mark_fetch_failure_if_current(self.attempt);
    }

    /// `set_rooms_load_state`, ONLY for the current attempt (review 7/11). Routes
    /// through the uniform helper (checks the attempt at the deferred write).
    pub(crate) fn set_load_state(&self, state: RoomsLoadState) {
        set_load_state_if_current(self.attempt, state);
    }
}

impl Drop for LoadWorkerGuard {
    fn drop(&mut self) {
        // A worker from a SUPERSEDED attempt (a Retry bumped LOAD_ATTEMPT_GEN and
        // zeroed PENDING_LOADS) must NOT decrement the new attempt's count or
        // settle it — its Drop is a complete no-op (review 7 P2#1).
        if !guard_drop_applies(self.attempt, LOAD_ATTEMPT_GEN.load(Ordering::Relaxed)) {
            return;
        }
        let _ = PENDING_LOADS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            Some(v.saturating_sub(1))
        });
        on_load_worker_settled();
    }
}

/// Whether a load worker's Drop (or write) still applies, given the attempt it
/// was created under vs. the current attempt. Pure. A Retry advances the current
/// attempt, so a superseded worker's Drop and writes are no-ops. review 7 P2#1.
pub(crate) fn guard_drop_applies(guard_attempt: u32, current_attempt: u32) -> bool {
    guard_attempt == current_attempt
}

/// Whether a captured load-attempt is still the current one. For code that
/// isn't inside a [`LoadWorkerGuard`] (e.g. `fire_legacy_migration_request`,
/// which runs across an awaited send sequence) but must still gate its global
/// writes so a reconnect's `begin_load_attempt` doesn't get polluted by a stale
/// probe's late failure (review 10 P2#1). Reuses the `guard_drop_applies` rule.
pub(crate) fn load_attempt_is_current(captured_attempt: u32) -> bool {
    guard_drop_applies(captured_attempt, LOAD_ATTEMPT_GEN.load(Ordering::Relaxed))
}

/// The DEFINITIVE completion decision once every load worker has settled. Pure.
/// - `!room_count_zero` → `None`: rooms are present, the List renders — leave the
///   load state alone.
/// - `room_count_zero && saw_fetch_failure` → `Some(LoadFailed)`: empty, and a
///   known-rooms fetch failed → error+retry, never a false Empty.
/// - `room_count_zero && !saw_fetch_failure` → `None`: empty with no failure — the
///   caller arms the debounced idle timer (a late legacy response may still bring
///   rooms; if none does, quiescence resolves to Empty).
///
/// freenet/river#397 Codex review 6.
pub(crate) fn settle_terminal(
    room_count_zero: bool,
    saw_fetch_failure: bool,
) -> Option<RoomsLoadState> {
    if !room_count_zero {
        None
    } else if saw_fetch_failure {
        Some(RoomsLoadState::LoadFailed)
    } else {
        None
    }
}

/// Whether an armed idle-resolution should still apply. Cancelled by any new
/// worker (activity-gen bump), a retry (attempt-gen bump), or a worker becoming
/// active again (`pending != 0`). Pure. freenet/river#397 Codex review 6.
pub(crate) fn idle_should_apply(
    armed_gen: u32,
    current_gen: u32,
    armed_attempt: u32,
    current_attempt: u32,
    pending: u32,
) -> bool {
    armed_gen == current_gen && armed_attempt == current_attempt && pending == 0
}

/// Read whether the in-memory rooms map is empty. Only called from within a
/// `defer` (Dioxus runtime present); `peek` avoids registering a subscription.
fn rooms_map_is_empty() -> bool {
    ROOMS.peek().map.is_empty()
}

/// Write the load state directly. Only called from within a `defer`/runtime
/// context (the settled + idle handlers run in one); the `peek` guard avoids a
/// spurious write / re-render when unchanged.
fn write_load_state_now(state: RoomsLoadState) {
    if *ROOMS_LOAD_STATE.peek() != state {
        *ROOMS_LOAD_STATE.write() = state;
    }
}

/// UNIFORM attempt-gated load-state write (freenet/river#397 Codex review 11).
/// EVERY write to `ROOMS_LOAD_STATE` that runs in or after an `.await` MUST route
/// through this (or the `LoadWorkerGuard` helpers, which delegate to it, or
/// `settle_register_send_failure`, which also re-checks whether the list was
/// already answered) with the attempt captured at its async context's START.
/// Deferred, and the attempt is re-checked INSIDE the defer (at the write
/// moment), so a superseded attempt's late write is a no-op — closing the
/// "stale async write lands on the new attempt" class by construction.
pub(crate) fn set_load_state_if_current(attempt: u32, state: RoomsLoadState) {
    crate::util::defer(move || {
        if load_attempt_is_current(attempt) {
            write_load_state_now(state);
        }
    });
}

/// UNIFORM attempt-gated `mark_fetch_failure` (review 11). `SAW_FETCH_FAILURE` is
/// a lock-free atomic, so the check is synchronous at the write point. Route
/// every post-await mark through this with the captured attempt. `begin_load_attempt`
/// advances `LOAD_ATTEMPT_GEN` BEFORE it clears `SAW_FETCH_FAILURE`, so a stale
/// mark that races the reset sees the advanced gen and no-ops.
pub(crate) fn mark_fetch_failure_if_current(attempt: u32) {
    if load_attempt_is_current(attempt) {
        mark_fetch_failure();
    }
}

/// Called when a load worker drops (and by the fire-and-forget legacy-probe path
/// once it's quiescent). If work is still active, no-op. Otherwise makes the
/// definitive completion decision ([`settle_terminal`]): resolve `LoadFailed` on
/// a known-rooms failure, leave the state when rooms render (List), or arm the
/// debounced idle timer for the empty+no-failure case. freenet/river#397 review 6.
pub(crate) fn on_load_worker_settled() {
    if PENDING_LOADS.load(Ordering::Relaxed) != 0 {
        return;
    }
    let armed_gen = LOAD_ACTIVITY_GEN.load(Ordering::Relaxed);
    let armed_attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
    crate::util::defer(move || {
        // A worker may have STARTED between the drop and this deferred decision.
        if PENDING_LOADS.load(Ordering::Relaxed) != 0 {
            return;
        }
        // A Retry/reconnect may have advanced the attempt between the (current)
        // worker's Drop and this deferred settle → this settlement belongs to a
        // superseded attempt, so it must not write the new attempt's state
        // (review 11). The Drop itself is gated (guard_drop_applies), but the
        // defer runs later.
        if !load_attempt_is_current(armed_attempt) {
            return;
        }
        // Only in the browser: natively `defer` runs at once with no Dioxus
        // runtime, where a GlobalSignal write panics; nothing renders there.
        #[cfg(target_arch = "wasm32")]
        {
            *LOAD_WORKERS_CHANGED.write() += 1;
        }
        let room_count_zero = rooms_map_is_empty();
        let saw = SAW_FETCH_FAILURE.load(Ordering::Relaxed);
        match settle_terminal(room_count_zero, saw) {
            Some(state) => write_load_state_now(state),
            None if room_count_zero => schedule_idle_resolution(armed_gen, armed_attempt),
            None => {} // rooms present → List renders, leave the state
        }
    });
}

/// Arm the debounced quiescence timer. After [`LOAD_IDLE_MS`] with no new
/// activity (same gens, no pending worker), the empty+no-failure load resolves to
/// `Loaded` (genuine Empty) — or `LoadFailed` if a fetch failure arrived in the
/// meantime.
fn schedule_idle_resolution(armed_gen: u32, armed_attempt: u32) {
    crate::util::safe_spawn_local(async move {
        crate::util::sleep(std::time::Duration::from_millis(LOAD_IDLE_MS)).await;
        crate::util::defer(move || {
            let cur_gen = LOAD_ACTIVITY_GEN.load(Ordering::Relaxed);
            let cur_attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
            let pending = PENDING_LOADS.load(Ordering::Relaxed);
            if !idle_should_apply(armed_gen, cur_gen, armed_attempt, cur_attempt, pending) {
                return; // superseded by new activity / retry / an active worker
            }
            if !rooms_map_is_empty() {
                return; // rooms arrived → List renders
            }
            let resolved = if SAW_FETCH_FAILURE.load(Ordering::Relaxed) {
                RoomsLoadState::LoadFailed
            } else {
                // Genuine Empty after quiescence. If the legacy sweep that ran
                // proved every generation empty, remember it so later loads
                // skip the sweep (freenet/river#972).
                super::legacy_sweep_marker::write_marker_if_sweep_proved_empty(
                    SWEEP_EPOCH.load(Ordering::Relaxed),
                    cur_attempt,
                    SAW_FETCH_FAILURE.load(Ordering::Relaxed),
                    rooms_map_is_empty(),
                );
                RoomsLoadState::Loaded
            };
            write_load_state_now(resolved);
        });
    });
}

/// Monotonic load-attempt generation (freenet/river#397 Codex review 5/8).
/// Advanced by [`begin_load_attempt`] — i.e. by EVERY load entry point
/// (`set_up_chat_delegate`'s initial + reconnect/wake passes, and
/// `retry_rooms_load`). Every attempt-scoped worker and every hard-max timer
/// captures the generation at start and only acts while it is unchanged
/// (`guard_drop_applies` / `backstop_should_apply`), so a worker or timer from a
/// superseded attempt is a complete no-op.
static LOAD_ATTEMPT_GEN: AtomicU32 = AtomicU32::new(0);

/// The current load attempt (see [`LOAD_ATTEMPT_GEN`]).
pub(crate) fn current_load_attempt() -> u32 {
    LOAD_ATTEMPT_GEN.load(Ordering::Relaxed)
}

/// `attempt + 1` once that load attempt has read the CURRENT delegate's whole
/// room set: every listed slot and `rooms_meta` answered with a value that
/// decoded, or there was nothing to read. `0`: no attempt has. (The `+ 1`
/// keeps a fresh latch from vouching for attempt 0, the page load's first.)
static ROOM_SET_COMPLETE: AtomicU32 = AtomicU32::new(0);

/// Record that load attempt `attempt` read the current delegate's whole room
/// set (freenet/river#763 review A1). A superseded attempt records nothing.
pub(crate) fn mark_room_set_complete(attempt: u32) {
    if load_attempt_is_current(attempt) {
        ROOM_SET_COMPLETE.store(attempt.wrapping_add(1), Ordering::Relaxed);
    }
}

/// Whether migrated data may be merged and saved now on behalf of load
/// attempt `attempt`: it is still the current attempt, and it read the whole
/// CURRENT delegate's room set (the latch is set only by a clean read of the
/// current delegate, after its hydration landed). A LEGACY probe's failure
/// (the attempt-wide `SAW_FETCH_FAILURE`, which also drives the Retry UI) does
/// not gate it: the walk must still import what the sweep could not
/// (#768 round 2 item 1). Merging older copies into a
/// set this load could not fully read, then saving, lets the save keep the
/// in-memory identity of a room whose stored slot failed to load and overwrite
/// it (freenet/river#595's chain). The journaled walk checks it before it runs
/// and again before every merge and its flush.
pub(crate) fn room_set_complete(attempt: u32) -> bool {
    room_set_complete_core(
        ROOM_SET_COMPLETE.load(Ordering::Relaxed),
        attempt,
        LOAD_ATTEMPT_GEN.load(Ordering::Relaxed),
    )
}

/// The pure core of [`room_set_complete`].
pub(crate) fn room_set_complete_core(latch: u32, attempt: u32, current_attempt: u32) -> bool {
    attempt == current_attempt && latch == attempt.wrapping_add(1)
}

/// Begin a FRESH load attempt (freenet/river#397 Codex review 8). Called at the
/// TOP of every load entry point — `set_up_chat_delegate` (initial AND every
/// reconnect/wake) and `retry_rooms_load`. Advancing `LOAD_ATTEMPT_GEN` makes
/// every worker and timer from the previous pass stale/inert (attempt-scoped
/// guard), so overlapping passes are harmless. It also zeroes the pending-worker
/// count, clears `SAW_FETCH_FAILURE`, returns the rail to `Loading`, and arms a
/// fresh gen-guarded hard-max backstop. Does NOT touch `LEGACY_MIGRATION_ATTEMPTED`
/// — a plain reconnect must not force a legacy re-probe (re-probe spam). The
/// guard only limits repeat probes; #253 is enforced by the callers, which
/// fire only over an empty current delegate, except the interrupted-migration
/// recovery (#352), which fires only after a per-room load read every slot,
/// and saves room by room through a CAS read-merge-write. Besides
/// `retry_rooms_load` and that recovery, a sweep that a reconnect interrupts
/// mid-pacing re-enables it, or the new attempt starts over it; the two
/// share `MAX_SWEEP_REARMS` per session (freenet/river#809).
pub(crate) fn begin_load_attempt() {
    LOAD_ATTEMPT_GEN.fetch_add(1, Ordering::Relaxed);
    PENDING_LOADS.store(0, Ordering::Relaxed);
    SAW_FETCH_FAILURE.store(false, Ordering::Relaxed);
    LOAD_ACTIVITY_GEN.fetch_add(1, Ordering::Relaxed);
    set_rooms_load_state(RoomsLoadState::Loading);
    schedule_rooms_load_backstop();
}

/// Arm a fresh gen-guarded HARD-MAX backstop for the current attempt
/// (freenet/river#397 review 6/8). Armed once per attempt by [`begin_load_attempt`]
/// (which bumps `LOAD_ATTEMPT_GEN` first), so every prior attempt's timer is a
/// stale no-op via [`backstop_should_apply`] — correct across reconnects with no
/// once-per-session guard. Last-resort safety net: the progress-tracked idle
/// resolution ([`on_load_worker_settled`]) terminates the load first in practice;
/// this only fires if the worker counter ever leaks. See [`backstop_terminal`].
fn schedule_rooms_load_backstop() {
    // Capture the attempt generation this timer belongs to.
    let armed_gen = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
    crate::util::safe_spawn_local(async move {
        crate::util::sleep(std::time::Duration::from_millis(LOAD_HARD_MAX_MS)).await;
        crate::util::defer(move || {
            // A newer attempt superseded this timer → no-op, so a stale timer
            // can't resolve a fresh attempt's Loading/Migrating.
            if !backstop_should_apply(armed_gen, LOAD_ATTEMPT_GEN.load(Ordering::Relaxed)) {
                return;
            }
            let saw_failure = SAW_FETCH_FAILURE.load(Ordering::Relaxed);
            let resolved = backstop_terminal(*ROOMS_LOAD_STATE.peek(), saw_failure);
            write_load_state_now(resolved);
        });
    });
}

/// Retry a failed room-list load (freenet/river#397 Codex review 4/5/8/9). Wired
/// to the `LoadFailed` block's Retry button. Signal-safe: `set_rooms_load_state`
/// and `safe_spawn_local` both defer, and the atomics are lock-free, so this is
/// safe to call directly from an `onclick` handler.
///
/// Re-runs the FULL setup path — `set_up_chat_delegate()` re-registers the
/// delegate AND loads — so a `LoadFailed` produced by a `RegisterDelegate`
/// failure (first use / delegate not installed) can actually be repaired; a bare
/// `fire_list_rooms_request()` to an unregistered delegate never could (review 9,
/// P2). `set_up_chat_delegate` calls `begin_load_attempt()` at its top, so we do
/// NOT call it here (avoid a double attempt bump) — the re-setup owns the fresh
/// attempt. Retry-only: re-enable the legacy probe so a legacy source that FAILED
/// this session is re-probed. If the
/// delegate genuinely has no rooms this time the fast ProbeLegacy/PerRoom terminal
/// resolves to `Loaded` (→ Empty); if it succeeds it renders the list; if setup or
/// load fails again it returns to `LoadFailed`.
pub(crate) fn retry_rooms_load() {
    // Retry-only (deliberately NOT in `begin_load_attempt`): re-enable the legacy
    // probe so a legacy source that failed THIS session is retried (P1b). A plain
    // reconnect must not force this (re-probe spam on every reconnect), except
    // one that interrupts a pacing sweep (`stop_sweep`, or a new attempt
    // starting over it; both capped by `MAX_SWEEP_REARMS`). Set
    // BEFORE the re-setup so `fire_legacy_migration_request` sees it cleared.
    LEGACY_MIGRATION_ATTEMPTED.store(false, Ordering::Relaxed);
    // A user retrying wants a real sweep, whatever an earlier one concluded.
    super::legacy_sweep_marker::request_fresh_sweep();
    crate::util::safe_spawn_local(async {
        // set_up_chat_delegate_registering begins the fresh attempt AND
        // re-registers up front (freenet/river#757: a normal setup lists first
        // and registers only when the node reports the delegate missing); its Err
        // path resolves LoadFailed, so a persistent registration failure re-shows
        // Retry rather than getting stuck.
        if let Err(e) = set_up_chat_delegate_registering().await {
            error!("Retry: chat delegate setup failed: {}", e);
        }
    });
}

/// Guard to prevent repeated legacy migration attempts within the same session.
/// The migration is fire-and-forget: if the legacy delegates don't exist on the node,
/// the node returns "delegate not found" errors that never reach the response handler's
/// success path. Without this guard, every WebSocket reconnect would re-fire every
/// legacy delegate request, creating a tight error spam loop.
static LEGACY_MIGRATION_ATTEMPTED: AtomicBool = AtomicBool::new(false);

/// Legacy generations the startup sweep asks at once (freenet/river#809).
///
/// Every delegate request on a node, from every client and for every
/// delegate, waits in ONE admission queue per priority tier, capped at 100
/// (`MAX_QUEUED_PER_CONTRACT`, freenet-core `fair_queue.rs`), and one past the
/// cap is refused with an error that names no delegate, so its waiter sits
/// out its whole timeout. The sweep sends three requests per generation, so
/// all 33 at once is 99: in the rehearsal that alone, plus the load's other
/// requests, got the newest generation's room reads refused and held the room
/// list for 26 s. Four generations is 12 requests a wave.
pub(crate) const SWEEP_WAVE_GENERATIONS: usize = 4;
const _: () = assert!(SWEEP_WAVE_GENERATIONS > 0);

/// The longest a sweep wave waits for its answers before the next one goes
/// out. A warm node answers a wave in one round trip; a cold one loads each
/// delegate module first (about 0.4 s each in the rehearsal).
const SWEEP_WAVE_WAIT_MS: u64 = 2_000;

/// The requests of the sweep wave in flight that have no answer yet: per
/// legacy delegate, how many were sent and not answered, with the key's
/// base58 form (what the node's error texts name). The wave is complete once
/// sealed with nothing outstanding.
#[derive(Default)]
pub(crate) struct SweepWave {
    outstanding: HashMap<[u8; 32], (u32, String)>,
    sealed: bool,
    done: Option<oneshot::Sender<()>>,
}

impl SweepWave {
    pub(crate) fn expect(&mut self, key: &[u8; 32]) {
        self.outstanding
            .entry(*key)
            .or_insert_with(|| (0, bs58::encode(key).into_string()))
            .0 += 1;
    }

    /// One request to `key` was answered: a reply, or an error naming it. A
    /// key outside the wave (a late answer to an earlier wave, or another
    /// path's request to the same generation) is ignored; one counted early
    /// only lets the next wave go out sooner.
    pub(crate) fn answered(&mut self, key: &[u8]) {
        if let Ok(key) = <[u8; 32]>::try_from(key) {
            if let Some((n, _)) = self.outstanding.get_mut(&key) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    self.outstanding.remove(&key);
                }
            }
        }
        self.finish_if_complete();
    }

    /// An error from the node: it answers the request to the wave key its
    /// text names (typed `Missing`, the rate limiter's refusal, core's "not
    /// found in store"). An error naming no key answers nothing.
    pub(crate) fn errored(&mut self, text: &str) {
        let named = self
            .outstanding
            .iter()
            .find(|(_, (_, b58))| text.contains(b58.as_str()))
            .map(|(k, _)| *k);
        if let Some(key) = named {
            self.answered(&key);
        }
    }

    /// Every request is sent: from now on the wave completes when nothing is
    /// outstanding. `None` when it already is.
    pub(crate) fn seal(&mut self) -> Option<oneshot::Receiver<()>> {
        self.sealed = true;
        if self.outstanding.is_empty() {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        self.done = Some(tx);
        Some(rx)
    }

    fn finish_if_complete(&mut self) {
        if self.sealed && self.outstanding.is_empty() {
            if let Some(done) = self.done.take() {
                let _ = done.send(());
            }
        }
    }
}

/// The sweep waves in flight, by token. Usually one; two when a recovery or a
/// Retry starts a sweep while an earlier one is still pacing, and each then
/// keeps its own wave. An answer counts toward every wave expecting its key.
static SWEEP_WAVES: LazyLock<Mutex<HashMap<u64, SweepWave>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_SWEEP_WAVE: AtomicU64 = AtomicU64::new(0);

fn arm_sweep_wave() -> u64 {
    let wave = NEXT_SWEEP_WAVE.fetch_add(1, Ordering::Relaxed);
    SWEEP_WAVES
        .lock()
        .unwrap()
        .insert(wave, SweepWave::default());
    wave
}

fn expect_sweep_answer(wave: u64, key: &[u8; 32]) {
    if let Some(w) = SWEEP_WAVES.lock().unwrap().get_mut(&wave) {
        w.expect(key);
    }
}

fn seal_sweep_wave(wave: u64) -> Option<oneshot::Receiver<()>> {
    SWEEP_WAVES
        .lock()
        .unwrap()
        .get_mut(&wave)
        .and_then(SweepWave::seal)
}

fn disarm_sweep_wave(wave: u64) {
    SWEEP_WAVES.lock().unwrap().remove(&wave);
}

/// Whether a legacy delegate's reply answers a sweep request: the
/// `rooms_data` or `outbound_dms` GET, or the `ListRequest`. A per-room slot
/// or `rooms_meta` reply (the migration that follows a listing) is not one,
/// and counting it would end a wave while its own requests are still queued.
pub(crate) fn is_sweep_reply(response: &ChatDelegateResponseMsg) -> bool {
    match response {
        ChatDelegateResponseMsg::ListResponse { .. } => true,
        ChatDelegateResponseMsg::GetResponse { key, .. } => {
            key.as_bytes() == ROOMS_STORAGE_KEY || key.as_bytes() == OUTBOUND_DMS_STORAGE_KEY
        }
        _ => false,
    }
}

/// A legacy delegate answered a sweep request (see [`is_sweep_reply`]), or
/// replied with nothing at all (core 0.2.136 and earlier, for a delegate it
/// does not have).
pub(crate) fn note_sweep_answer(key: &[u8]) {
    for wave in SWEEP_WAVES.lock().unwrap().values_mut() {
        wave.answered(key);
    }
}

/// The node answered some request with an error (called for every one).
pub(crate) fn note_sweep_error(text: &str) {
    for wave in SWEEP_WAVES.lock().unwrap().values_mut() {
        wave.errored(text);
    }
}

/// Per-session guard so interrupted-migration recovery re-fires the legacy
/// probe at most ONCE per session. Without it, every WebSocket reconnect that
/// re-runs the per-room load would reset [`LEGACY_MIGRATION_ATTEMPTED`] and
/// re-probe, reintroducing the very error-spam that guard prevents.
static RECOVERY_REFIRE_DONE: AtomicBool = AtomicBool::new(false);

/// Arm one interrupted-migration recovery probe for this session
/// (freenet/river#345 follow-up; codex review of #352).
///
/// Returns `true` the FIRST time it is called in a session — and, as a side
/// effect, clears the per-session [`LEGACY_MIGRATION_ATTEMPTED`] guard so the
/// recovery's `fire_legacy_migration_request` actually fires. Returns `false`
/// on every subsequent call. This is needed because the initial migration this
/// session may already have set `LEGACY_MIGRATION_ATTEMPTED`; without clearing
/// it, a same-session reconnect's recovery probe would be a silent no-op and
/// stranded rooms wouldn't be recovered until a full page reload. The
/// once-per-session bound means at most one extra legacy probe, only for users
/// whose migration was interrupted — never reconnect spam.
pub(crate) fn arm_legacy_migration_recovery() -> bool {
    if RECOVERY_REFIRE_DONE.swap(true, Ordering::Relaxed) {
        return false;
    }
    LEGACY_MIGRATION_ATTEMPTED.store(false, Ordering::Relaxed);
    // An interrupted migration means data exists: the marker is wrong.
    super::legacy_sweep_marker::request_fresh_sweep();
    true
}

/// `attempt + 1` (widened, so it cannot wrap to 0) of the load attempt whose
/// legacy sweep is the interrupted-migration recovery re-run; 0 when none is
/// (freenet/river#1219).
static RECOVERY_SWEEP_FOR_ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Record that load attempt `attempt`'s legacy sweep is the recovery re-run,
/// started after the per-room load already resolved the load state. Called
/// before the re-run fires, so every legacy answer it brings sees the mark.
pub(crate) fn mark_recovery_sweep(attempt: u32) {
    RECOVERY_SWEEP_FOR_ATTEMPT.store(u64::from(attempt) + 1, Ordering::Relaxed);
}

/// Whether a legacy migration on behalf of load attempt `attempt` may announce
/// `Migrating`. Not during the recovery re-run (freenet/river#1219): that
/// re-run starts after the per-room load resolved the state, and `Migrating`
/// returns to `Loaded` only when the re-run merges a live room. One that
/// merges none (every listed legacy slot empty, or every room tombstoned)
/// would leave `Migrating` up, or the backstop would turn it into a
/// `LoadFailed` with no recorded failure, and either keeps the identity-import
/// dialog on "Loading your rooms" for the rest of the session.
/// `migrate_current_blob_to_per_room(true)` already stays off the load state
/// for the same reason; this covers the legacy answers the re-run triggers.
pub(crate) fn migration_may_announce_migrating(attempt: u32) -> bool {
    migration_may_announce_migrating_core(
        RECOVERY_SWEEP_FOR_ATTEMPT.load(Ordering::Relaxed),
        attempt,
    )
}

/// The pure core of [`migration_may_announce_migrating`].
pub(crate) fn migration_may_announce_migrating_core(recovery_latch: u64, attempt: u32) -> bool {
    recovery_latch != u64::from(attempt) + 1
}

/// Sweep the older generations over rooms already loaded, whatever this session
/// or a stored marker concluded about them. Call after [`mark_recovery_sweep`],
/// so the answers stay off the load state.
pub(crate) async fn sweep_older_generations_again() {
    LEGACY_MIGRATION_ATTEMPTED.store(false, Ordering::Relaxed);
    super::legacy_sweep_marker::request_fresh_sweep();
    fire_legacy_migration_request().await;
}

/// Fire requests to load rooms from all known legacy delegates, newest
/// generation first, in waves (freenet/river#809). Only the first wave is sent
/// before this returns; the rest follow from a background task, each once the
/// one before is answered. The requests are fire-and-forget: if any legacy
/// delegate has room data, the response handler will migrate it.
///
/// **Must only be called once the current delegate has confirmed it has no
/// rooms_data** (see freenet/river#253). Firing this while the current delegate
/// may have data is unsafe because a legacy response can trigger a save that
/// overwrites the current delegate's storage before its GET response arrives,
/// destroying rooms the user created after the last legacy snapshot. The one
/// other caller is [`sweep_older_generations_again`], after a per-room load has
/// settled: the rooms are in memory by then, and each answer merges into them.
///
/// Returns `true` if it actually dispatched legacy probes, `false` if it skipped
/// (already attempted this session). The journaled walk is driven separately,
/// on every load while the journal is incomplete (`migration_journal`). The room-list
/// load path (freenet/river#397) uses this to decide whether to stay `Loading`
/// (probes fired — a migration might still arrive) or resolve to `Loaded`
/// (nothing more is coming) — see [`load_state_after_probe_legacy`].
pub(crate) async fn fire_legacy_migration_request() -> bool {
    // At River's new address no generation may be able to answer yet: nothing
    // goes out, and nothing is concluded or recorded about them.
    if super::app_move::here() == super::app_move::Address::Next
        && super::freenet_api::archived_recovery::asked_generations().is_empty()
    {
        return false;
    }
    // A previous sweep with this delegate and generation set proved every
    // generation empty (freenet/river#972): nothing to find, so resolve as a
    // sweep that found nothing. The read comes FIRST, before the session guard
    // and `sweep_start`, so a call that gives up here has changed nothing for
    // a newer attempt. Any failure or timeout reads as "no marker".
    //
    // The read awaits, so a Retry or reconnect can begin a new load attempt
    // meanwhile. That attempt does its own read and its own sweep; this call
    // must not start, supersede or refuse anything.
    let attempt_at_read = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
    // Which archived generations this node holds. Unread: the sweep asks only
    // the startup ones, so it must not conclude anything. The load ends as
    // failed (Retry), not as "No rooms yet", and no marker is read or written.
    let record_read = super::freenet_api::archived_recovery::ensure_loaded().await;
    if record_read.is_err() {
        mark_fetch_failure_if_current(attempt_at_read);
    }
    if !super::legacy_sweep_marker::take_fresh_sweep_request()
        && record_read.is_ok()
        && super::legacy_sweep_marker::marker_matches_now().await
    {
        info!("Legacy sweep already found nothing for this delegate set, skipping");
        return false;
    }
    if !load_attempt_is_current(attempt_at_read) {
        info!("Load attempt changed during the legacy marker read, leaving the sweep to it");
        return false;
    }
    // Only attempt migration once per session to avoid error spam on reconnect.
    // If the legacy delegates aren't installed, retrying won't help. The one
    // exception: a sweep still pacing its waves for an EARLIER load attempt
    // (freenet/river#809). It stops at its next wave, so this attempt starts a
    // full sweep of its own rather than skip the generations it had not asked.
    let already = LEGACY_MIGRATION_ATTEMPTED.swap(true, Ordering::Relaxed);
    let start = match sweep_start(
        already,
        SWEEP_RUNNING_FOR.load(Ordering::Relaxed),
        LOAD_ATTEMPT_GEN.load(Ordering::Relaxed),
    ) {
        // Over an earlier attempt's pacing sweep: a re-sweep, from the same
        // per-session budget as a stopped sweep's re-arm.
        SweepStart::OverEarlier => take_sweep_rearm(),
        SweepStart::Fresh => true,
        SweepStart::Refuse => false,
    };
    if !start {
        info!("Legacy migration already attempted this session, skipping");
        return false;
    }
    let epoch = SWEEP_EPOCH.fetch_add(1, Ordering::Relaxed) + 1;
    let attempt = LOAD_ATTEMPT_GEN.load(Ordering::Relaxed);
    // Marked before the first send, so an attempt that begins meanwhile sees
    // this sweep as an earlier attempt's and starts its own.
    SWEEP_RUNNING_FOR.store(attempt.wrapping_add(1), Ordering::Relaxed);
    super::legacy_sweep_marker::begin_sweep(epoch, attempt);
    // Registry indexes, oldest first: archived generations only once they were
    // found on this node (`freenet_api::archived_recovery`).
    let asked = super::freenet_api::archived_recovery::asked_generations();

    info!(
        "Attempting to migrate data from {} legacy delegate(s)",
        asked.len()
    );

    // freenet/river#397 Codex review 9 (P1): distinguish a TRANSPORT failure (a
    // send that returns Err — connection closed) from the genuine new-user case
    // (a send that SUCCEEDS but the legacy delegate isn't present, so the node
    // silently drops the response). A send returning Err → mark_fetch_failure so
    // the load resolves to LoadFailed (Retry), NOT a false Empty. `any_dispatched`
    // tracks whether ANY probe actually went out; if none did (connection down),
    // we reset the once-per-session guard below so a reconnect re-probes — the
    // probe never left, so don't burn the guard on a transport failure.
    //
    // Review 10 (P2#1): this probe awaits a whole send sequence, so a reconnect's
    // `begin_load_attempt` can advance the attempt mid-flight. Capture the attempt
    // and gate the global writes (`mark_fetch_failure`, the guard reset) on
    // still-current, so a STALE probe's late send-failure can't pollute the new
    // attempt's `SAW_FETCH_FAILURE` into a false LoadFailed. (`attempt` is
    // captured above, with the running marker.)
    // Newest generation first, in waves (freenet/river#809). The node runs
    // delegate requests one at a time, in arrival order, so oldest-first put
    // the generation most likely to hold the user's rooms behind every older
    // one. And all of them at once (three requests each, 99 for 33
    // generations) nearly fills the ONE admission queue every delegate request
    // on the node shares (see `SWEEP_WAVE_GENERATIONS`); a request the node
    // turns away there comes back with no key, so its waiter sits out its
    // whole timeout. Arrival order decides nothing else: every merge is ranked
    // by source generation, never by arrival (freenet/river#527).
    //
    // Only the first wave is sent before returning, as the whole sweep used to
    // be, so the caller's load-state write still lands before any reply. The
    // rest go out from a background task holding a load worker, so the load
    // stays `Loading` (not "No rooms yet") while older generations may still
    // answer.
    let mut waves = sweep_wave_plan(&asked).into_iter();
    let Some(first) = waves.next() else {
        stop_sweep(epoch, false);
        return true;
    };
    let wave = arm_sweep_wave();
    let mut any_dispatched = false;
    for &i in &first {
        if send_sweep_generation(i, attempt, wave).await.dispatched {
            any_dispatched = true;
        }
    }

    // freenet/river#397 Codex review 9 (P1): if NO probe was actually dispatched
    // (every send failed — connection down), the once-per-session guard was set
    // for a probe that never left. Reset it so a reconnect re-probes. Keep it set
    // when at least one probe dispatched (a genuine new user whose node has no
    // legacy delegate simply gets no response — do NOT re-probe-spam that case).
    // A stale probe must not reopen the guard for a new attempt whose own probe
    // already ran (P2#1): the reset is gated on this being the latest sweep,
    // since a new attempt's probe starts a newer one (freenet/river#809). It
    // costs no re-arm: the probe never went out, so this is not a re-probe.
    if !any_dispatched {
        if SWEEP_EPOCH.load(Ordering::Relaxed) == epoch {
            LEGACY_MIGRATION_ATTEMPTED.store(false, Ordering::Relaxed);
            SWEEP_RUNNING_FOR.store(0, Ordering::Relaxed);
        }
        disarm_sweep_wave(wave);
        return true;
    }

    let rest: Vec<Vec<usize>> = waves.collect();
    if rest.is_empty() && load_attempt_is_current(attempt) {
        super::legacy_sweep_marker::note_all_waves_sent(epoch);
    }
    if rest.is_empty() || !load_attempt_is_current(attempt) {
        // Done; or a reconnect began a new attempt during the first wave, so
        // that attempt sweeps instead (no task: its worker would hold the NEW
        // attempt's load open).
        disarm_sweep_wave(wave);
        stop_sweep(epoch, !load_attempt_is_current(attempt));
        return true;
    }
    // Taken here, before returning, so the load's idle timer cannot arm
    // between this return and the task's first poll.
    let worker = LoadWorkerGuard::new();
    crate::util::safe_spawn_local(async move {
        let _worker = worker;
        let mut wave = wave;
        // Set when this sweep stops sending before its last wave is out.
        let mut cut_short = false;
        for generations in rest {
            await_sweep_wave(wave).await;
            disarm_sweep_wave(wave);
            match sweep_continuation(
                SWEEP_EPOCH.load(Ordering::Relaxed) == epoch,
                load_attempt_is_current(attempt),
            ) {
                SweepNext::Continue => {}
                SweepNext::Superseded => return,
                SweepNext::Rearm => {
                    // A reconnect or Retry began a new load attempt. Its
                    // requests go out on a new connection, and this sweep's
                    // last wave may have gone down with the old one, so the
                    // new attempt may sweep again if its load reaches the
                    // sweep (the journaled walk asks the generations too).
                    stop_sweep(epoch, true);
                    return;
                }
            }
            wave = arm_sweep_wave();
            let mut failed = false;
            for &i in &generations {
                if sweep_continuation(
                    SWEEP_EPOCH.load(Ordering::Relaxed) == epoch,
                    load_attempt_is_current(attempt),
                ) != SweepNext::Continue
                {
                    // Superseded, or the attempt changed, mid-wave: send no
                    // more of it (the stop after the loop or at the next
                    // wave decides the rest).
                    cut_short = true;
                    break;
                }
                failed |= send_sweep_generation(i, attempt, wave).await.failed;
            }
            if failed {
                // The connection dropped mid-sweep: let the next load attempt
                // sweep again rather than skip the generations not yet asked.
                disarm_sweep_wave(wave);
                stop_sweep(epoch, true);
                return;
            }
        }
        // The last wave has no next wave to notice an attempt change, so it
        // is awaited here too, and the end re-arms if the attempt changed
        // while it was out (its replies may have gone down with the socket).
        await_sweep_wave(wave).await;
        disarm_sweep_wave(wave);
        if !cut_short && load_attempt_is_current(attempt) {
            super::legacy_sweep_marker::note_all_waves_sent(epoch);
        }
        stop_sweep(epoch, !load_attempt_is_current(attempt));
    });

    // The `freenet-migrate` walk is no longer armed from here: it runs on EVERY
    // load while the migration journal is incomplete
    // (`migration_journal::start_journal_load`), whatever the load plan
    // (freenet/river#763). Every merge this sweep's responses make is gated by
    // the journal (`migration_journal::gate_sweep_import`).
    true
}

/// Whether a legacy sweep is still sending its waves (the legacy-copy
/// cleanup starts once it is not).
pub(crate) fn legacy_sweep_pacing() -> bool {
    SWEEP_RUNNING_FOR.load(Ordering::Relaxed) != 0
}

/// Bumped by every sweep that starts; a pacing sweep whose epoch is no longer
/// the latest stops at its next wave (freenet/river#809).
static SWEEP_EPOCH: AtomicU64 = AtomicU64::new(0);
/// `attempt + 1` of the load attempt whose sweep is still pacing its later
/// waves; 0 when none is.
static SWEEP_RUNNING_FOR: AtomicU32 = AtomicU32::new(0);

/// Whether a sweep may start now. `already`: the once-per-session guard was
/// set; `running_for`: [`SWEEP_RUNNING_FOR`]. A sweep still pacing for an
/// earlier attempt does not count as this session's sweep: it stops at its
/// next wave, and this attempt sweeps from the start. Pure.
pub(crate) fn sweep_start(already: bool, running_for: u32, attempt: u32) -> SweepStart {
    if running_for == attempt.wrapping_add(1) {
        // This attempt's own sweep is pacing: it asks every generation, even
        // if a recovery or Retry cleared the guard meanwhile.
        SweepStart::Refuse
    } else if !already {
        SweepStart::Fresh
    } else if running_for != 0 {
        SweepStart::OverEarlier
    } else {
        SweepStart::Refuse
    }
}

/// Whether a sweep may start, from [`sweep_start`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SweepStart {
    /// The guard was clear: the session's sweep, or one a Retry or recovery
    /// allowed.
    Fresh,
    /// An earlier attempt's sweep is still pacing: it stops at its next
    /// wave, and this one starts over, if a re-arm is left.
    OverEarlier,
    /// Already swept this session, or this attempt's own sweep is pacing.
    Refuse,
}

/// Take one of this session's [`MAX_SWEEP_REARMS`]; false when none is left.
fn take_sweep_rearm() -> bool {
    SWEEP_REARMS
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            (used < MAX_SWEEP_REARMS).then_some(used + 1)
        })
        .is_ok()
}

/// How many re-sweeps a session allows: a stopped sweep clearing the
/// once-per-session guard, or a new attempt starting over an earlier
/// attempt's pacing sweep, each take one. Bounds the re-probes a run of
/// reconnects during the sweep's pacing (or a socket the sweep keeps
/// dropping) could otherwise cause. A Retry and the interrupted-migration
/// recovery clear the guard themselves and take none.
const MAX_SWEEP_REARMS: u32 = 2;
static SWEEP_REARMS: AtomicU32 = AtomicU32::new(0);

/// What stopping a sweep does to the shared state: `(clear the running
/// marker, try to clear the once-per-session guard)`. Only the latest sweep
/// touches either, and only a re-arm of a guard that is still set tries
/// (a Retry may have cleared it already; that must not spend a re-arm). Pure.
pub(crate) fn sweep_stop_effects(latest: bool, rearm: bool, guard_set: bool) -> (bool, bool) {
    if !latest {
        return (false, false);
    }
    (true, rearm && guard_set)
}

/// Stop sweep `epoch`: apply [`sweep_stop_effects`], the guard clear only
/// while a re-arm is left.
fn stop_sweep(epoch: u64, rearm: bool) {
    let latest = SWEEP_EPOCH.load(Ordering::Relaxed) == epoch;
    let (clear_running, try_clear_guard) = sweep_stop_effects(
        latest,
        rearm,
        LEGACY_MIGRATION_ATTEMPTED.load(Ordering::Relaxed),
    );
    if clear_running {
        SWEEP_RUNNING_FOR.store(0, Ordering::Relaxed);
    }
    if try_clear_guard && take_sweep_rearm() {
        LEGACY_MIGRATION_ATTEMPTED.store(false, Ordering::Relaxed);
    }
}

/// What a pacing sweep does before its next wave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SweepNext {
    /// Send it.
    Continue,
    /// A newer sweep started, and it asks every generation: stop, and leave
    /// the once-per-session guard to it.
    Superseded,
    /// The load attempt changed and no newer sweep has started: stop, and
    /// clear the guard so the new attempt sweeps.
    Rearm,
}

/// Decide [`SweepNext`] from whether this sweep is still the latest and its
/// load attempt still current. Pure.
pub(crate) fn sweep_continuation(latest: bool, attempt_current: bool) -> SweepNext {
    match (latest, attempt_current) {
        (false, _) => SweepNext::Superseded,
        (true, false) => SweepNext::Rearm,
        (true, true) => SweepNext::Continue,
    }
}

/// The sweep's waves over `asked` (registry indexes, oldest first): newest
/// first, at most [`SWEEP_WAVE_GENERATIONS`] per wave, every one exactly once.
/// Pure.
pub(crate) fn sweep_wave_plan(asked: &[usize]) -> Vec<Vec<usize>> {
    let newest_first: Vec<usize> = asked.iter().rev().copied().collect();
    newest_first
        .chunks(SWEEP_WAVE_GENERATIONS)
        .map(<[usize]>::to_vec)
        .collect()
}

/// What sending one generation's sweep requests did.
#[derive(Default, Clone, Copy)]
struct SweepSent {
    /// At least one request went out.
    dispatched: bool,
    /// At least one send failed in transport (the connection is down).
    failed: bool,
}

/// Send legacy generation `i` its three sweep requests (the `rooms_data` and
/// `outbound_dms` GETs and the `ListRequest`), each expected by sweep wave
/// `wave`. Fire-and-forget: replies are routed by the response handler.
async fn send_sweep_generation(i: usize, attempt: u32, wave: u64) -> SweepSent {
    let mut sent = SweepSent::default();
    let (key_bytes, code_hash_bytes) = &LEGACY_DELEGATES[i];
    let legacy_code_hash = CodeHash::new(*code_hash_bytes);
    let legacy_delegate_key = DelegateKey::new(*key_bytes, legacy_code_hash);

    // Send a GetRequest for each storage key we want to migrate.
    // rooms_data is the original and gates the migration; outbound_dms
    // (#256) is mirrored so a delegate rebuild doesn't orphan the
    // sender's own DM plaintext.
    let storage_keys: [&[u8]; 2] = [ROOMS_STORAGE_KEY, OUTBOUND_DMS_STORAGE_KEY];
    for storage_key in storage_keys {
        let request = ChatDelegateRequestMsg::GetRequest {
            key: ChatDelegateKey::new(storage_key.to_vec()),
        };

        let mut payload = Vec::new();
        if let Err(e) = ciborium::ser::into_writer(&request, &mut payload) {
            error!(
                "Failed to serialize legacy migration request #{} for key {:?}: {}",
                i,
                String::from_utf8_lossy(storage_key),
                e
            );
            continue;
        }

        let app_msg = freenet_stdlib::prelude::ApplicationMessage::new(payload);

        note_delegate_send();
        let delegate_request = DelegateOp(DelegateRequest::ApplicationMessages {
            key: legacy_delegate_key.clone(),
            params: Parameters::from(Vec::<u8>::new()),
            inbound: vec![freenet_stdlib::prelude::InboundDelegateMsg::ApplicationMessage(app_msg)],
        });

        let api_result = {
            let mut web_api = WEB_API.write();
            if let Some(api) = web_api.as_mut() {
                api.send(delegate_request).await
            } else {
                Err(freenet_stdlib::client_api::Error::ConnectionClosed)
            }
        };

        match api_result {
            Ok(_) => {
                sent.dispatched = true;
                expect_sweep_answer(wave, key_bytes);
                info!(
                    "Legacy migration request #{} sent for key {:?}",
                    i,
                    String::from_utf8_lossy(storage_key)
                );
            }
            Err(e) => {
                // A send that RETURNS Err is a transport failure (connection
                // closed), NOT "delegate not present". Mark it (P1) — but only
                // for the current attempt (P2#1), so a stale probe can't
                // pollute a reconnect's fresh load.
                info!(
                    "Legacy migration request #{} for key {:?} failed to send \
                 (transport): {}",
                    i,
                    String::from_utf8_lossy(storage_key),
                    e
                );
                sent.failed = true;
                mark_fetch_failure_if_current(attempt);
            }
        }
    }

    // Per-room keys (room:<vk>, rooms_meta) are DYNAMIC, so the fixed
    // GetRequests above can't discover them. Probe the legacy delegate's key
    // index with a ListRequest; the ListResponse (is_legacy) is routed in
    // response_handler.rs to a per-room migration that reconstructs those
    // slots from THIS legacy delegate and re-saves them to the current one
    // (freenet/river#345 / #65). Without this, the NEXT delegate-WASM bump
    // after per-room storage ships would strand every room under the old key.
    // Fire-and-forget (no waiter): a ListResponse only arrives if the legacy
    // delegate is present, so an absent delegate costs nothing rather than a
    // 10s per-delegate timeout for fresh users. Its reply or error only paces
    // the next sweep wave.
    let list_request = ChatDelegateRequestMsg::ListRequest;
    let mut list_payload = Vec::new();
    if let Err(e) = ciborium::ser::into_writer(&list_request, &mut list_payload) {
        error!("Failed to serialize legacy ListRequest #{i}: {e}");
        return sent;
    }
    let list_app_msg = freenet_stdlib::prelude::ApplicationMessage::new(list_payload);
    note_delegate_send();
    let list_delegate_request = DelegateOp(DelegateRequest::ApplicationMessages {
        key: legacy_delegate_key.clone(),
        params: Parameters::from(Vec::<u8>::new()),
        inbound: vec![
            freenet_stdlib::prelude::InboundDelegateMsg::ApplicationMessage(list_app_msg),
        ],
    });
    let list_result = {
        let mut web_api = WEB_API.write();
        if let Some(api) = web_api.as_mut() {
            api.send(list_delegate_request).await
        } else {
            Err(freenet_stdlib::client_api::Error::ConnectionClosed)
        }
    };
    match list_result {
        Ok(_) => {
            sent.dispatched = true;
            expect_sweep_answer(wave, key_bytes);
            info!("Legacy ListRequest #{i} sent for per-room key discovery");
        }
        Err(e) => {
            // Transport failure on the ListRequest send → mark it (P1),
            // current-attempt only (P2#1) via the uniform helper (review 11).
            info!("Legacy ListRequest #{i} failed to send (transport): {e}");
            sent.failed = true;
            mark_fetch_failure_if_current(attempt);
        }
    }
    sent
}

/// Wait until sweep wave `wave` is answered, or [`SWEEP_WAVE_WAIT_MS`]. Silence
/// concludes nothing here: the sweep never treated a missing answer as
/// absence, and the journaled walk asks again.
async fn await_sweep_wave(wave: u64) {
    if let Some(answered) = seal_sweep_wave(wave) {
        let timeout = Box::pin(crate::util::sleep(std::time::Duration::from_millis(
            SWEEP_WAVE_WAIT_MS,
        )));
        let _ = select(answered, timeout).await;
    }
}
