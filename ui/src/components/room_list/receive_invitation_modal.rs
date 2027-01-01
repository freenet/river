use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage;
use crate::components::app::{PENDING_INVITES, ROOMS, SYNCHRONIZER};
use crate::components::members::Invitation;
use crate::invites::{PendingRoomJoin, PendingRoomStatus};
use crate::room_data::Rooms;
use crate::util::display_name::{contains_hidden_chars, EMOJI_REJECTION_MESSAGE};
#[cfg(target_arch = "wasm32")]
use dioxus::logger::tracing::warn;
use dioxus::logger::tracing::{error, info};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::member::{AuthorizedMember, MemberId};
use std::cell::RefCell;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsValue;

thread_local! {
    /// In-memory mirror of the processed-invitation list for read-after-write
    /// consistency within a single page load. The shell's `hash` handler uses
    /// `history.replaceState`, which by design does NOT fire `hashchange` or
    /// `popstate` (so the shell-bridge's own forwardHash listener doesn't
    /// loop). That means after we send a new hash, the iframe's own
    /// `window.location.hash` is NOT updated, and a subsequent
    /// `mark_invitation_processed` would re-read the stale, pre-update
    /// payload from `location.hash`, append a single fingerprint to the OLD
    /// list, and overwrite the parent's URL, losing the prior write. The
    /// cache breaks that lost-update race by serving as the in-process
    /// source of truth once we've initialised it from the URL hash.
    /// `None` until first read; populated lazily.
    static PROCESSED_CACHE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

const INVITATION_STORAGE_KEY: &str = "river_pending_invitation";
/// Sibling key to [`INVITATION_STORAGE_KEY`] holding the nickname the user
/// chose when they accepted the pending invitation. Persisting it lets a
/// reload mid-subscription auto-resume `accept_invitation` (re-populating the
/// in-memory `PENDING_INVITES` so the "Subscribing…" indicator returns)
/// instead of re-prompting for a nickname (#218). Only written once the user
/// has clicked Accept — a reload *before* Accept still shows the nickname
/// prompt, matching the fingerprint guard's "mark only on definitive action"
/// rule.
const INVITATION_NICKNAME_STORAGE_KEY: &str = "river_pending_invitation_nickname";
/// Fingerprint of the invitation the saved nickname belongs to. Without this
/// binding, a stale nickname from a previously-accepted invitation A could be
/// applied to a *different* invitation B that was opened (but not accepted)
/// and overwrote `INVITATION_STORAGE_KEY` before A's subscription cleared
/// storage — auto-accepting B with A's nickname (Codex review, PR #333). The
/// nickname is only returned when this fingerprint matches the recovered
/// invitation's fingerprint.
const INVITATION_NICKNAME_FP_STORAGE_KEY: &str = "river_pending_invitation_nickname_fp";
/// Prefix that identifies River's processed-invitation list inside the
/// top-level URL hash. Format: `#river-processed=fp1,fp2,fp3`.
///
/// We intentionally use the URL hash rather than localStorage because the
/// gateway iframe runs with `sandbox="allow-scripts allow-forms allow-popups"`
/// (no `allow-same-origin`). Opaque-origin documents cannot read or write
/// `localStorage`. `window.localStorage` throws `SecurityError`. The hash is
/// part of the top-level URL, persists across reload, and is propagated into
/// the iframe by the gateway shell on every load (see `SHELL_BRIDGE_JS` in
/// freenet-core's `path_handlers.rs`: `iframeSrc += location.hash`). The
/// iframe cannot rewrite the top-level URL itself, but the shell already
/// exposes a `{__freenet_shell__: true, type: 'hash', hash: '#...'}`
/// postMessage handler that does, so we use that to update the hash.
const PROCESSED_HASH_PREFIX: &str = "#river-processed=";
/// Cap on the number of remembered invitation fingerprints. With 16-byte
/// fingerprints (32 hex chars + 1 separator) this caps the hash payload at
/// roughly 1.1 KB, well under the 8 KiB shell-bridge slice and any
/// reasonable browser URL limit.
const MAX_PROCESSED_INVITATIONS: usize = 32;

/// Cross-component request to surface a [`ReceiveInvitationModal`] for an
/// invitation that did NOT arrive via the URL bar — currently used by the
/// in-app "Accept" button on a DM-delivered invite card (see
/// [`river_core::room_state::dm_body::DirectMessageBody::Invite`]). `App`
/// watches this signal via a `use_effect`, copies the invitation into its
/// local `receive_invitation` signal (the one wired into the modal's
/// `invitation` prop), and clears the global synchronously.
///
/// Why a separate signal rather than making the local `receive_invitation`
/// signal global: the local signal owns the "URL-bar invitation" lifecycle
/// (parse → localStorage save → modal display → user action → clear).
/// Splitting that lifecycle from the in-app trigger keeps the URL parse path
/// unchanged and avoids "two writers, one signal, fights over clear timing"
/// — the bridge effect in `App` is the only writer to the local signal.
pub static PRESENT_INVITATION_REQUEST: GlobalSignal<Option<Invitation>> = Global::new(|| None);

/// A join the room refused for its nickname (over the room's
/// `max_nickname_size`), by room: the invitation dialog shows the reason at
/// the nickname prompt and keeps Accept disabled for the refused nickname.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NicknameRefusal {
    pub(crate) reason: String,
    pub(crate) nickname: String,
}

pub(crate) static JOIN_NICKNAME_REFUSALS: GlobalSignal<
    std::collections::HashMap<VerifyingKey, NicknameRefusal>,
> = Global::new(std::collections::HashMap::new);

/// Whether the invitation dialog's Accept is disabled for `nickname`: empty,
/// holding emoji, over the ceiling every room holds nicknames to, or the
/// nickname the room refused.
pub(crate) fn invitation_accept_disabled(
    nickname: &str,
    refusal: Option<&NicknameRefusal>,
) -> bool {
    nickname.trim().is_empty()
        || contains_hidden_chars(nickname)
        || nickname.len() > river_core::room_state::member_info::NICKNAME_CEILING
        || nickname_was_refused(refusal, nickname)
}

/// Why the invitee may not join the room `state` as `name`, in full, as the
/// nickname prompt shows it: over the room's nickname limit, or a name another
/// current member uses (read with `secrets` in a private room).
pub(crate) fn join_nickname_refusal(
    state: &river_core::room_state::ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    secrets: &std::collections::HashMap<u32, [u8; 32]>,
    name: &str,
    member_id: MemberId,
) -> Option<String> {
    river_core::room_state::member_info::nickname_refusal(
        name.len(),
        &state.configuration.configuration,
    )
    .map(|why| format!("{why} Choose a shorter name and accept again."))
    .or_else(|| {
        crate::util::name_collision::join_refusal(state, owner_vk, secrets, name, member_id)
            .map(str::to_owned)
    })
}

/// Whether the refusal's reason still helps with `nickname` typed: the room's
/// limit does while a shorter name is typed, a taken name's only for that name.
fn refusal_still_applies(refusal: &NicknameRefusal, nickname: &str) -> bool {
    refusal.nickname == nickname
        || refusal.reason != crate::util::name_collision::NAME_TAKEN_REFUSAL
}

/// Whether `nickname` is the one the room refused (Accept stays disabled
/// for it; any other nickname may be tried).
pub(crate) fn nickname_was_refused(refusal: Option<&NicknameRefusal>, nickname: &str) -> bool {
    refusal.is_some_and(|r| r.nickname == nickname)
}

/// The state change for a join the room refused for its nickname: the join
/// is no longer pending, so the dialog returns to the nickname prompt (not
/// to Retry, which would resubmit the same nickname), and the reason is kept
/// for the prompt. Returns the join that was pending.
pub(crate) fn record_nickname_refusal(
    pending: &mut crate::invites::PendingInvites,
    refusals: &mut std::collections::HashMap<VerifyingKey, NicknameRefusal>,
    room: VerifyingKey,
    nickname: String,
    reason: String,
) -> Option<PendingRoomJoin> {
    refusals.insert(room, NicknameRefusal { reason, nickname });
    pending.map.remove(&room)
}

/// Apply [`record_nickname_refusal`] to the app's signals, and present the
/// invitation again, so the nickname prompt shows with the reason even when
/// the dialog was closed (or the join was resumed after a reload).
/// Presenting it stores the invitation and drops the saved nickname, so a
/// reload re-prompts rather than resuming the join with the refused one.
/// Call from a deferred context (it writes signals).
pub(crate) fn refuse_join_for_nickname(room: VerifyingKey, nickname: String, reason: String) {
    let join = PENDING_INVITES.with_mut(|pending| {
        JOIN_NICKNAME_REFUSALS
            .with_mut(|refusals| record_nickname_refusal(pending, refusals, room, nickname, reason))
    });
    clear_invitation_nickname_from_storage();
    if let Some(join) = join {
        present_invitation(Invitation {
            room,
            invitee_signing_key: join.invitee_signing_key,
            invitee: join.authorized_member,
            room_secrets: join.room_secrets,
        });
    }
}

/// Surface the `ReceiveInvitationModal` for `inv` from anywhere in the app
/// (currently called by the DM-thread "Accept" button — see
/// [`river_core::room_state::dm_body::DirectMessageBody::Invite`]).
///
/// Mirrors the URL-bar flow: stashes the invitation in localStorage so a
/// mid-flow reload restores the modal, then asks `App` to display it. We do
/// NOT check `is_invitation_processed` here — the caller (the Accept button)
/// already had the user click intentionally, and if the modal pops up
/// already-acted-upon we'd rather show the "already a member" branch than
/// silently no-op.
pub fn present_invitation(inv: Invitation) {
    save_invitation_to_storage(&inv);
    crate::util::defer(move || {
        *PRESENT_INVITATION_REQUEST.write() = Some(inv);
    });
}

/// Move keyboard focus to the dialog's room-details line. Used by "Try again",
/// whose button leaves the page as the lookup restarts, so focus would
/// otherwise fall out of the dialog. A no-op off-wasm (see the note below on
/// `web_sys::window()`).
fn focus_invitation_status() {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let element = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| {
                d.query_selector("[data-testid=\"receive-invitation-status\"]")
                    .ok()
                    .flatten()
            })
            .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok());
        if let Some(element) = element {
            let _ = element.focus();
        }
    }
}

// This module's single door to `localStorage`.
//
// `web_sys::window()` does not merely return `None` off-wasm — touching it
// panics ("cannot access imported statics on non-wasm targets"). Routing every
// access through these three functions means the module's invitation logic is
// exercisable under `cargo test`, backed by an in-process map, instead of
// being reachable only in a browser. Behaviour on wasm is unchanged: the same
// `window().local_storage()` call behind the same `Ok(Some(..))` gate.
//
// This is not a convenience: a purge that erased the nickname binding, and so
// silently turned the #218 auto-resume into a re-prompt, was invisible to a
// source-scrape test and only falsifiable by driving the real sequence. See
// `a_legacy_invite_with_its_nickname_still_auto_resumes`.
//
// REACHABILITY, so the coverage is not overstated: in the deployed gateway the
// iframe has an opaque origin, `localStorage` throws, and all three of these
// functions are no-ops. Every test that drives them therefore exercises a
// branch that CANNOT occur there — as does the legacy artifact they read, which
// no gateway user has. Real coverage is `dx serve` and non-sandboxed
// deployments (self-hosted, or any future non-iframe embedding). The logic is
// worth getting right for those, and worth having tested rather than scraped,
// but this is not coverage of the production path.
#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static FAKE_STORAGE: RefCell<std::collections::HashMap<String, String>> =
        RefCell::new(std::collections::HashMap::new());
}

fn storage_get(key: &str) -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        let window = web_sys::window()?;
        let storage = window.local_storage().ok()??;
        storage.get_item(key).ok()?
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        FAKE_STORAGE.with(|m| m.borrow().get(key).cloned())
    }
}

fn storage_set(key: &str, value: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(window) = web_sys::window() {
            if let Ok(Some(storage)) = window.local_storage() {
                if let Err(e) = storage.set_item(key, value) {
                    warn!("Failed to write {key} to localStorage: {e:?}");
                }
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        FAKE_STORAGE.with(|m| {
            m.borrow_mut().insert(key.to_string(), value.to_string());
        });
    }
}

fn storage_remove(key: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(window) = web_sys::window() {
            if let Ok(Some(storage)) = window.local_storage() {
                let _ = storage.remove_item(key);
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        FAKE_STORAGE.with(|m| {
            m.borrow_mut().remove(key);
        });
    }
}

thread_local! {
    /// The pending invitation, held in PROCESS MEMORY for the life of the page.
    ///
    /// It used to live in `localStorage[INVITATION_STORAGE_KEY]`, base58 of the
    /// whole CBOR artifact. An `Invitation` carries `invitee_signing_key`, a
    /// full ed25519 PRIVATE key, and `room_secrets`, the room's plaintext
    /// symmetric secrets. localStorage is durable and readable by any script in
    /// the origin, and — see `clear_invitation_from_storage` — the flow has no
    /// terminal state for an abandoned invite, so an invitation merely OPENED
    /// and never acted on parked that key material on disk indefinitely.
    ///
    /// A `thread_local!` is the right lifetime for it: the pending-invite window
    /// runs from "invitation seen" to "subscribed or dismissed", which is
    /// entirely within one page load. The same trade is already made for the
    /// delegate cipher material in `chat_delegate::chat_delegate_cipher_material`.
    ///
    /// Cost, stated plainly: a mid-flow RELOAD no longer recovers the
    /// invitation from storage. For the URL-bar entry path — the common one —
    /// nothing changes in practice, because the `?invitation=` query parameter
    /// survives the reload (the strip at `app.rs` is best-effort and fails in
    /// the sandboxed gateway iframe) and `App` re-parses it BEFORE the recovery
    /// block runs. For the DM-card, paste-a-code, and click-interceptor paths
    /// there is no URL copy, so a reload drops the pending invite and the user
    /// re-opens it. That is the deliberate trade: an invitation is a bearer
    /// credential, and not writing bearer credentials to durable storage is
    /// worth one re-click on a path that already fails this way in production
    /// (localStorage is unavailable to an opaque-origin iframe, so the
    /// reload-resume it backed has never worked in the deployed gateway —
    /// freenet/river#219).
    static PENDING_INVITATION: RefCell<Option<Invitation>> = const { RefCell::new(None) };
}

/// Hold the invitation for the pending-invite window.
///
/// Also clears any previously-saved nickname binding: this is the single
/// chokepoint every fresh-invitation save path (URL bar, click interceptor,
/// DM-card present, and `accept_invitation` itself) goes through, so a stale
/// nickname from a previously-accepted invitation can never linger to be
/// applied to a different invitation that replaces this one. The
/// fingerprint binding in `load_invitation_nickname_from_storage` is the
/// authoritative guard; this clear is defense-in-depth that keeps storage
/// honest. `accept_invitation` re-saves the nickname immediately after, so its
/// own binding survives. (Codex review, PR #333.)
///
/// The NICKNAME and its fingerprint stay in localStorage. Neither is a secret:
/// a nickname is published into the room, and the fingerprint is a BLAKE3 hash.
pub fn save_invitation_to_storage(invitation: &Invitation) {
    clear_invitation_nickname_from_storage();
    purge_persisted_invitation();
    PENDING_INVITATION.with(|cell| {
        *cell.borrow_mut() = Some(invitation.clone());
    });
}

/// Recover the pending invitation (after a re-render, not after a reload — see
/// [`PENDING_INVITATION`]).
pub fn load_invitation_from_storage() -> Option<Invitation> {
    PENDING_INVITATION.with(|cell| cell.borrow().clone())
}

/// Drop the pending invitation and any saved nickname + fingerprint binding.
pub fn clear_invitation_from_storage() {
    PENDING_INVITATION.with(|cell| {
        *cell.borrow_mut() = None;
    });
    purge_persisted_invitation();
    storage_remove(INVITATION_NICKNAME_STORAGE_KEY);
    storage_remove(INVITATION_NICKNAME_FP_STORAGE_KEY);
}

/// Erase an invitation left in localStorage by an older River.
///
/// Not merely tidiness: because the old flow had no terminal state for an
/// abandoned invite, an upgrading user can be carrying a private key and a set
/// of plaintext room secrets under [`INVITATION_STORAGE_KEY`] from an invite
/// they opened months ago. Removing the key is the only thing that actually
/// retires that exposure — ceasing to WRITE it does nothing for data already
/// written, and the users most exposed are exactly the ones who never touch an
/// invitation again. So this runs unconditionally at startup
/// ([`purge_legacy_persisted_invitation_once`]) as well as on the save and
/// clear paths.
pub(crate) fn purge_persisted_invitation() {
    // ONLY the artifact. The nickname binding must survive.
    //
    // An earlier version of this swept the nickname and its fingerprint too,
    // on the reasoning that once the artifact is gone the binding has nothing
    // to bind to. That reasoning was wrong, and the bug it caused was the
    // sharpest kind: the startup adopt hook calls this immediately after
    // reading the artifact into memory, so the nickname was destroyed while
    // the invitation it belonged to lived on. `decide_recovered_invitation`
    // returns `Resume` only on `Some(nickname)`, and `accept_invitation` never
    // marks the invite processed — so the user got the nickname prompt AGAIN
    // for a join already in flight, and could re-accept under a different
    // name. That is the exact freenet/river#218 symptom this hook exists to
    // preserve against.
    //
    // The binding is not orphaned by the move to in-memory holding: it is
    // fingerprint-bound to `Invitation::to_encoded_string()`, and that
    // invitation is now held in `PENDING_INVITATION`, so it still resolves.
    // The genuinely stale cases are already covered — `clear_invitation_from_storage`
    // drops it at terminal success/dismiss, `save_invitation_to_storage` drops
    // it when a different invitation replaces this one, and an unmatched
    // fingerprint makes any leftover inert.
    storage_remove(INVITATION_STORAGE_KEY);
}

/// Remove only the saved nickname binding, leaving the invitation artifact in
/// place. Called from `save_invitation_to_storage` so a stale nickname from a
/// previously accepted invitation can never auto-accept a different,
/// not-yet-accepted invitation that overwrote `INVITATION_STORAGE_KEY` (Codex
/// review, PR #333).
pub(crate) fn clear_invitation_nickname_from_storage() {
    storage_remove(INVITATION_NICKNAME_STORAGE_KEY);
    storage_remove(INVITATION_NICKNAME_FP_STORAGE_KEY);
}

/// Save the accepted nickname alongside the pending invitation so a reload
/// mid-subscription can auto-resume the join without re-prompting (#218).
/// `invitation_encoded` is the canonical `Invitation::to_encoded_string()`;
/// its fingerprint is stored too so the nickname is only ever applied back to
/// the same invitation it was chosen for.
/// The two writes are deliberately NOT guarded against a half-write, which the
/// pre-kv version was: it bailed before writing the fingerprint if the nickname
/// write failed. Losing that is benign, and the reason is worth recording
/// rather than restoring the code. `load_invitation_nickname_from_storage`
/// requires BOTH keys, so a nickname without a fingerprint reads as absent, and
/// the cross-invitation leak #333 guarded against additionally needs a stale
/// nickname that `save_invitation_to_storage` already clears at the single
/// chokepoint every fresh invitation passes through.
pub fn save_invitation_nickname_to_storage(invitation_encoded: &str, nickname: &str) {
    storage_set(INVITATION_NICKNAME_STORAGE_KEY, nickname);
    storage_set(
        INVITATION_NICKNAME_FP_STORAGE_KEY,
        &invitation_fingerprint(invitation_encoded),
    );
}

/// What the app should do with an invitation recovered from localStorage on
/// page load. Pure decision so the three-way branch is testable on the host
/// without a browser (the storage reads that feed it are wasm-only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveredInvitationAction {
    /// User had clicked Accept (a nickname was saved); re-run `accept_invitation`
    /// with this nickname to resume the in-flight subscription (#218).
    Resume { nickname: String },
    /// User already acted on this invitation in this browser and there is no
    /// in-flight join to resume; drop it and clear storage.
    Discard,
    /// User reloaded before deciding; re-open the modal at the nickname prompt.
    Prompt,
}

/// Decide what to do with a recovered invitation given the two persisted
/// signals: whether a nickname was saved alongside it (meaning the user had
/// clicked Accept), and whether the invitation's fingerprint is already in the
/// processed set.
///
/// A saved nickname takes precedence over the processed flag: a nickname is
/// only persisted once the user has clicked Accept, and the invitation +
/// nickname stay in storage until the room subscribes or the user dismisses
/// (both clear them together). So "invitation still in storage + nickname
/// present" is the authoritative "accepted but join not yet finished, resume
/// it" signal. Note the processed flag is NOT a reliable mid-flight signal:
/// `accept_invitation` does NOT mark the invitation processed (the mark now
/// happens only at terminal success, in `render_subscribed_state`, or on
/// dismiss), so a reload mid-subscription sees `already_processed == false`.
/// The `None if already_processed => Discard` arm therefore only fires for an
/// invitation that reached a terminal state in a prior session yet somehow
/// still has its artifact in storage — defense-in-depth, not the common path.
pub fn decide_recovered_invitation(
    saved_nickname: Option<String>,
    already_processed: bool,
) -> RecoveredInvitationAction {
    match saved_nickname {
        Some(nickname) => RecoveredInvitationAction::Resume { nickname },
        None if already_processed => RecoveredInvitationAction::Discard,
        None => RecoveredInvitationAction::Prompt,
    }
}

/// Whether a stored nickname-binding fingerprint belongs to `invitation_encoded`.
/// Extracted so the binding check is host-testable without a browser.
fn nickname_belongs_to_invitation(stored_fp: &str, invitation_encoded: &str) -> bool {
    stored_fp == invitation_fingerprint(invitation_encoded)
}

/// Check-and-set a one-shot flag: returns `true` exactly once (the first call),
/// `false` on every subsequent call. Used by the `App` body to fire the #218
/// auto-resume at most once per page load — the recovery block runs on every
/// re-render and the resume's side effects (re-send `AcceptInvitation`, reset
/// `PENDING_INVITES`) must NOT repeat, or they loop (Codex review, PR #333).
pub fn take_resume_once(fired: &std::cell::Cell<bool>) -> bool {
    if fired.get() {
        false
    } else {
        fired.set(true);
        true
    }
}

/// Load the saved nickname for `invitation_encoded`, if the user already
/// accepted (i.e. clicked Accept) *this* invitation before reloading. Returns
/// `None` — meaning "prompt for a nickname" — when no nickname is stored, the
/// stored nickname is blank, or the stored fingerprint does not match this
/// invitation (a stale nickname from a different invitation; Codex review,
/// PR #333).
pub fn load_invitation_nickname_from_storage(invitation_encoded: &str) -> Option<String> {
    let nickname = storage_get(INVITATION_NICKNAME_STORAGE_KEY)?;
    let stored_fp = storage_get(INVITATION_NICKNAME_FP_STORAGE_KEY)?;
    // The nickname must belong to THIS invitation. Without the match, a
    // nickname saved for invitation A would be applied to a different
    // invitation B that overwrote the invitation key before A's join cleared
    // storage.
    if !nickname_belongs_to_invitation(&stored_fp, invitation_encoded) {
        return None;
    }
    // Treat an empty/whitespace-only stored value as "no nickname" so we fall
    // back to the prompt rather than auto-resuming with a blank nickname.
    if nickname.trim().is_empty() {
        None
    } else {
        Some(nickname)
    }
}

/// Short, stable identifier for an invitation, suitable for storage in a set.
/// 16 bytes of BLAKE3 over the encoded form gives a 2^128 collision space.
fn invitation_fingerprint(encoded: &str) -> String {
    let hash = blake3::hash(encoded.as_bytes());
    let bytes = &hash.as_bytes()[..16];
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// Returns the current set of processed-invitation fingerprints, lazily
/// initialised from the iframe's URL hash on first call. See
/// `PROCESSED_CACHE` for why an in-memory mirror is required for
/// read-after-write consistency.
fn read_processed_list() -> Vec<String> {
    PROCESSED_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_none() {
            *cache = Some(read_processed_from_window_hash());
        }
        cache.as_ref().cloned().unwrap_or_default()
    })
}

/// Read the processed-invitation list straight from the browser. Used only
/// to seed `PROCESSED_CACHE` on first access. Returns an empty Vec if the
/// hash is missing, has the wrong prefix, or is malformed; never panics,
/// since the hash is user-influenced data.
#[cfg(target_arch = "wasm32")]
fn read_processed_from_window_hash() -> Vec<String> {
    let Some(window) = web_sys::window() else {
        return Vec::new();
    };
    let Ok(hash) = window.location().hash() else {
        return Vec::new();
    };
    parse_processed_hash(&hash)
}

/// Native fallback used by the host-runnable unit tests. `web_sys::window()`
/// panics on non-WASM targets (`cannot access imported statics`), so the
/// tests start from an empty seed and exercise the cache directly.
#[cfg(not(target_arch = "wasm32"))]
fn read_processed_from_window_hash() -> Vec<String> {
    Vec::new()
}

/// Pure helper for parsing the hash. Extracted so the hash format is
/// testable without a browser environment.
fn parse_processed_hash(hash: &str) -> Vec<String> {
    let Some(payload) = hash.strip_prefix(PROCESSED_HASH_PREFIX) else {
        return Vec::new();
    };
    payload
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// The fragment a self-reload should carry: the processed list as this page
/// knows it, which can be newer than the iframe's own `location.hash` (see
/// `PROCESSED_CACHE`). Empty when nothing has been processed. Used by
/// `generation_watch` (freenet/river#580).
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn processed_hash_for_reload() -> String {
    build_processed_hash(&read_processed_list())
}

/// Build the hash string for a list of fingerprints. Empty list collapses to
/// the empty string so callers can clear the hash entirely if desired.
fn build_processed_hash(list: &[String]) -> String {
    if list.is_empty() {
        String::new()
    } else {
        format!("{}{}", PROCESSED_HASH_PREFIX, list.join(","))
    }
}

/// Persist the processed-invitation list. Updates the in-memory cache
/// synchronously (so subsequent reads observe the write within the same
/// page load) and asks the gateway shell to update the top-level URL hash
/// via postMessage. The shell calls `history.replaceState` from its
/// same-origin context, which is the only way to influence the top-level
/// URL from inside the sandboxed iframe.
fn write_processed_list(list: &[String]) {
    PROCESSED_CACHE.with(|cache| {
        *cache.borrow_mut() = Some(list.to_vec());
    });
    persist_processed_list(list);
}

#[cfg(target_arch = "wasm32")]
fn persist_processed_list(list: &[String]) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let parent = match window.parent() {
        Ok(Some(parent)) => parent,
        _ => {
            // No parent window: probably running in a standalone dx-serve dev
            // server, not inside the gateway shell. Mutate our own hash
            // directly so behaviour is consistent across deployments.
            let _ = window.location().set_hash(&build_processed_hash(list));
            return;
        }
    };
    // `Window::eq` on web-sys delegates to `JsValue` referential equality,
    // which matches the JS `parent === window` test for the top-level
    // window. If parent === self we have no shell to talk to and fall back
    // to the dx-serve path.
    if parent == window {
        let _ = window.location().set_hash(&build_processed_hash(list));
        return;
    }

    let new_hash = build_processed_hash(list);
    // The shell's hash handler requires a leading '#'. When clearing, send
    // '#' rather than '' so the shell collapses the hash to empty rather
    // than rejecting the message.
    let hash_for_shell = if new_hash.is_empty() {
        "#".to_string()
    } else {
        new_hash
    };

    let msg = js_sys::Object::new();
    let _ = js_sys::Reflect::set(
        &msg,
        &JsValue::from_str("__freenet_shell__"),
        &JsValue::TRUE,
    );
    let _ = js_sys::Reflect::set(&msg, &JsValue::from_str("type"), &JsValue::from_str("hash"));
    let _ = js_sys::Reflect::set(
        &msg,
        &JsValue::from_str("hash"),
        &JsValue::from_str(&hash_for_shell),
    );
    // Wildcard target origin: a sandboxed iframe does not know the parent's
    // origin (it has its own opaque origin and the parent could be any
    // gateway). The shell-bridge filters by sender identity
    // (`event.source !== iframe.contentWindow`) rather than `event.origin`,
    // so `'*'` is correct here and not a security regression.
    if let Err(e) = parent.post_message(&msg, "*") {
        warn!("Failed to postMessage processed-invitation hash: {:?}", e);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn persist_processed_list(_list: &[String]) {
    // Host tests only exercise the in-memory cache; the browser-side
    // postMessage path is exercised by the manual Playwright suite documented
    // in the PR.
}

/// Append `fingerprint` to `list`, deduplicating and capping length.
/// Returns `Some(new_list)` if anything changed, `None` if already present.
fn append_fingerprint(
    mut list: Vec<String>,
    fingerprint: String,
    cap: usize,
) -> Option<Vec<String>> {
    if list.contains(&fingerprint) {
        return None;
    }
    list.push(fingerprint);
    if list.len() > cap {
        let drop = list.len() - cap;
        list.drain(0..drop);
    }
    Some(list)
}

/// Record that the user has acted (Accept or any dismiss) on an invitation
/// so a subsequent reload of the same `?invitation=...` URL does not
/// re-prompt for a nickname. The fingerprint is appended to River's slice of
/// the top-level URL hash via the gateway shell's postMessage bridge. See
/// the `PROCESSED_HASH_PREFIX` constant for why localStorage is unsuitable.
///
/// Called on definitive user actions only (Accept, Decline, Cancel, Close,
/// Dismiss-on-error). Recording on URL parse instead would mean a user who
/// reloads before deciding could never re-open the modal, which is a UX
/// regression compared to pre-PR behaviour.
pub fn mark_invitation_processed(encoded: &str) {
    let fingerprint = invitation_fingerprint(encoded);
    let list = read_processed_list();
    if let Some(new_list) = append_fingerprint(list, fingerprint, MAX_PROCESSED_INVITATIONS) {
        write_processed_list(&new_list);
    }
}

/// Returns true if `encoded` matches an invitation the user has previously
/// accepted or dismissed in this top-level page session. Used by the URL
/// parser to skip stale `?invitation=...` params that the iframe cannot
/// strip itself (because `history.replaceState` requires same-origin and the
/// iframe runs in an opaque origin).
pub fn is_invitation_processed(encoded: &str) -> bool {
    let fingerprint = invitation_fingerprint(encoded);
    read_processed_list().iter().any(|f| f == &fingerprint)
}

/// Dismiss the modal *persistently*: append the invitation's fingerprint to
/// the top-level URL hash (via the shell postMessage bridge), clear it from
/// `INVITATION_STORAGE_KEY`, and close the modal. Use this for every
/// user-initiated dismiss (Decline, Cancel, Close, Dismiss-on-error).
/// Without the fingerprint mark, a reload of the same `?invitation=...` URL
/// would re-surface the modal; the iframe cannot strip its own URL because
/// it runs in an opaque origin.
fn dismiss_invitation_persistently(inv: &Invitation, mut invitation: Signal<Option<Invitation>>) {
    mark_invitation_processed(&inv.to_encoded_string());
    clear_invitation_from_storage();
    if let Ok(mut slot) = invitation.try_write() {
        *slot = None;
    }
}

/// Shown when an `?invitation=` code does not decode, usually because the link
/// was cut short when it was copied or sent.
pub(crate) const DAMAGED_INVITATION_MESSAGE: &str = "This invitation link looks incomplete or \
     damaged. Ask the person who sent it for a new one.";

/// What an invitation code taken from a link (the address bar or a clicked
/// link) turned out to hold.
pub(crate) enum InvitationCode {
    Valid(Invitation),
    /// The code does not decode. The user must be told: ignoring it leaves
    /// them looking at an empty room list with no idea why.
    Damaged,
}

pub(crate) fn classify_invitation_code(code: &str) -> InvitationCode {
    match Invitation::from_encoded_string(code) {
        Ok(invitation) => InvitationCode::Valid(invitation),
        Err(e) => {
            warn!(
                "Invitation code does not decode: {} (len {})",
                e,
                code.len()
            );
            InvitationCode::Damaged
        }
    }
}

/// Tells the user an invitation link could not be read. Same layout and
/// error styling as the "Failed to retrieve room" state of
/// [`ReceiveInvitationModal`].
///
/// `code` holds the undecodable code while the message is open. Dismissing
/// records its fingerprint like a dismissed valid invitation, so the same
/// link does not bring the message back on a reload (the sandboxed iframe
/// cannot strip `?invitation=` from its own address).
#[component]
pub fn DamagedInvitationModal(code: Signal<Option<String>>) -> Element {
    // Before the early return, so the hook order never changes.
    let on_close_damaged = use_callback(move |_| {
        if let Some(current) = code.peek().clone() {
            crate::util::defer(move || {
                mark_invitation_processed(&current);
                crate::util::try_set(code, None);
            });
        }
    });
    let Some(current) = code.read().clone() else {
        return rsx! {};
    };
    // Deferred per the signal-safety rules for event handlers.
    let dismiss = move || {
        let current = current.clone();
        crate::util::defer(move || {
            // Shares the capped processed list with valid invitations. That is
            // acceptable: an entry here needs a distinct broken link opened
            // from the address bar and dismissed, and an evicted valid entry
            // only means that old link prompts again if it is reopened.
            mark_invitation_processed(&current);
            crate::util::try_set(code, None);
        });
    };
    let dismiss_on_backdrop = dismiss.clone();

    rsx! {
        div {
            class: "fixed inset-0 z-50 flex items-center justify-center",
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "damaged-invitation-modal".to_string(),
                on_close: Some(on_close_damaged),
            }
            // Nothing is lost by closing this one, so the backdrop dismisses.
            div {
                "data-testid": "damaged-invitation-backdrop",
                class: "absolute inset-0 bg-black/50",
                onclick: move |_| dismiss_on_backdrop(),
            }
            div {
                id: "damaged-invitation-modal",
                "data-testid": "damaged-invitation-modal",
                role: "alertdialog",
                "aria-modal": "true",
                "aria-labelledby": "damaged-invitation-title",
                "aria-describedby": "damaged-invitation-text",
                class: "relative z-10 w-full max-w-md mx-4 max-h-[90dvh] overflow-y-auto bg-panel rounded-xl shadow-xl border border-border outline-none",
                // Focusable, so a click on the text keeps focus in the dialog
                // and DialogA11yGuard handles Escape/Tab trapping and stack order.
                tabindex: "-1",
                div {
                    class: "p-6",
                    h1 {
                        id: "damaged-invitation-title",
                        class: "text-[16px] font-semibold text-text mb-4",
                        "Can't open this invitation"
                    }
                    div {
                        class: "bg-error-bg border-l-[3px] border-danger rounded-lg p-4",
                        p {
                            id: "damaged-invitation-text",
                            class: "mb-4 text-[15px] text-text",
                            "{DAMAGED_INVITATION_MESSAGE}"
                        }
                        button {
                            "data-testid": "damaged-invitation-dismiss-button",
                            class: "min-h-[44px] px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text font-medium rounded-lg transition-colors",
                            // Focus starts here so Escape and Enter work at once.
                            onmounted: move |cx| {
                                let element = cx.data();
                                crate::util::safe_spawn_local(async move {
                                    let _ = element.set_focus(true).await;
                                });
                            },
                            onclick: move |_| dismiss(),
                            "Dismiss"
                        }
                    }
                }
            }
        }
    }
}

/// The display name typed in the invitation dialog, and the invitation it was
/// typed for. The dialog stays mounted for the whole session, so a name kept
/// without its invitation would show up in the next one.
#[derive(Clone, PartialEq)]
struct TypedNickname {
    room: VerifyingKey,
    invitee: VerifyingKey,
    nickname: String,
}

impl TypedNickname {
    fn new(inv: &Invitation, nickname: String) -> Self {
        Self {
            room: inv.room,
            invitee: inv.invitee.member.member_vk,
            nickname,
        }
    }
}

/// The display name the dialog shows for `inv`: what the user typed for this
/// invitation, or else the default handle of its key (the same key always
/// yields the same handle).
fn nickname_for(typed: Option<&TypedNickname>, inv: &Invitation) -> String {
    let invitee = inv.invitee.member.member_vk;
    typed
        .filter(|t| t.room == inv.room && t.invitee == invitee)
        .map(|t| t.nickname.clone())
        .unwrap_or_else(|| crate::nickname::generate_default_nickname(&invitee))
}

/// Main component for the invitation modal
#[component]
pub fn ReceiveInvitationModal(invitation: Signal<Option<Invitation>>) -> Element {
    // No event listener needed — PENDING_INVITES is a GlobalSignal.
    // When get_response.rs sets status to Subscribed, this component
    // re-renders via render_invitation_content reading PENDING_INVITES.

    // Look the room up while the dialog is open, so it can name the room and
    // the inviter. Never gates Accept: see `crate::invite_preview`.
    use_effect(move || {
        crate::util::signal_guard::anchor();
        let connected = match crate::components::app::SYNC_STATUS.try_read() {
            Ok(s) => matches!(
                &*s,
                crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus::Connected
            ),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
        };
        let current = match invitation.try_read() {
            Ok(i) => i.clone(),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
        };
        match current {
            Some(inv) => {
                crate::invite_preview::ensure(&inv, connected || cfg!(feature = "no-sync"))
            }
            None => crate::invite_preview::end(),
        }
    });

    // Kept here, not in the nickname form, so that it outlives the form while a
    // join is tried: a room that refuses the name returns to the form.
    let typed_nickname = use_signal(|| None::<TypedNickname>);

    // Don't render anything if there's no invitation
    let inv_data = invitation.read().as_ref().cloned();
    if inv_data.is_none() {
        return rsx! {};
    }

    rsx! {
        // Modal backdrop - no click dismiss to prevent accidental invitation loss
        div {
            class: "fixed inset-0 z-50 flex items-center justify-center",
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "receive-invitation-modal".to_string(),
                on_close: None,
            }
            // Overlay (non-dismissable)
            div {
                class: "absolute inset-0 bg-black/50",
            }
            // Modal content
            div {
                id: "receive-invitation-modal",
                "data-testid": "receive-invitation-modal",
                role: "dialog",
                "aria-modal": "true",
                "aria-labelledby": "receive-invitation-modal-title",
                tabindex: "-1",
                class: "relative z-10 w-full max-w-md mx-4 max-h-[90dvh] overflow-y-auto bg-panel rounded-xl shadow-xl border border-border",
                div {
                    class: "p-6",
                    h1 {
                        id: "receive-invitation-modal-title",
                        class: "text-[16px] font-semibold text-text mb-4",
                        "Invitation Received"
                    }
                    {render_invitation_content(inv_data.unwrap(), invitation, typed_nickname)}
                }
            }
        }
    }
}

/// Renders the content of the invitation modal based on the invitation data
fn render_invitation_content(
    inv: Invitation,
    invitation: Signal<Option<Invitation>>,
    typed_nickname: Signal<Option<TypedNickname>>,
) -> Element {
    // Clone the status to release the read guard before any branch can mutate
    let status = {
        let pending_invites = PENDING_INVITES.read();
        pending_invites
            .map
            .get(&inv.room)
            .map(|join| join.status.clone())
    };

    match status {
        Some(PendingRoomStatus::PendingSubscription) => render_pending_subscription_state(),
        Some(PendingRoomStatus::Subscribing) => render_subscribing_state(),
        Some(PendingRoomStatus::Error(e)) => render_error_state(&e, &inv, invitation),
        Some(PendingRoomStatus::Subscribed) => {
            // Room subscribed and retrieved successfully, close modal
            render_subscribed_state(&inv, invitation)
        }
        None => render_invitation_options(inv, invitation, typed_nickname),
    }
}

/// Renders the state when waiting to subscribe to room data
fn render_pending_subscription_state() -> Element {
    rsx! {
        div {
            class: "text-center py-4",
            p { class: "mb-4 text-text", "Preparing to subscribe to room" }
            div { class: "w-full h-2 bg-surface rounded-full overflow-hidden",
                div { class: "h-full bg-[var(--color-link)] animate-pulse w-1/2" }
            }
        }
    }
}

/// Renders the loading state when subscribing to room data
fn render_subscribing_state() -> Element {
    rsx! {
        div {
            class: "text-center py-4",
            p { class: "mb-4 text-text", "Subscribing to room" }
            div { class: "w-full h-2 bg-surface rounded-full overflow-hidden",
                div { class: "h-full bg-[var(--color-link)] animate-pulse w-2/3" }
            }
        }
    }
}

/// Renders the error state when room retrieval fails
fn render_error_state(
    error: &str,
    inv: &Invitation,
    invitation: Signal<Option<Invitation>>,
) -> Element {
    let room_key = inv.room; // Copy type, avoid clone
    let inv_for_dismiss = inv.clone();

    rsx! {
        div {
            class: "bg-error-bg border-l-[3px] border-danger rounded-lg p-4",
            p { class: "mb-4 text-text", "Failed to retrieve room: {error}" }
            div {
                class: "flex gap-3",
                button {
                    class: "px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text font-medium rounded-lg transition-colors",
                    onmounted: move |cx| {
                        let element = cx.data();
                        wasm_bindgen_futures::spawn_local(async move {
                            let _ = element.set_focus(true).await;
                        });
                    },
                    // Signal mutation from an event handler must be deferred
                    // (dioxus-signal-safety: direct writes here are the Firefox
                    // mobile RefCell re-entrancy crash path).
                    onclick: move |_| {
                        crate::util::defer(move || {
                            // Re-queue with a fresh GET budget and request
                            // one synchronizer pass, which sends the GET.
                            let tx = crate::components::app::SYNCHRONIZER
                                .read()
                                .get_message_sender();
                            PENDING_INVITES
                                .with_mut(|pending| pending.retry_from_error(&room_key, &tx));
                        });
                    },
                    "Retry"
                }
                button {
                    class: "px-4 py-2 bg-surface hover:bg-surface-hover text-text rounded-lg transition-colors",
                    // Deferred — same signal-safety rule as the Retry handler
                    // above. BOTH statements go inside the defer so their
                    // relative order is preserved (code after a `defer()` runs
                    // BEFORE the deferred closure), and because
                    // `dismiss_invitation_persistently` itself writes a signal
                    // via `invitation.set(None)`. The clone is needed because
                    // an `onclick` is `FnMut`, so the non-`Copy` invitation
                    // cannot be moved out of the captured environment.
                    onclick: move |_| {
                        let inv = inv_for_dismiss.clone();
                        crate::util::defer(move || {
                            PENDING_INVITES.write().map.remove(&room_key);
                            dismiss_invitation_persistently(&inv, invitation);
                        });
                    },
                    "Dismiss"
                }
            }
        }
    }
}

/// Renders the state when room is successfully subscribed and retrieved.
/// Cleans up the invitation and returns empty to dismiss the modal.
fn render_subscribed_state(inv: &Invitation, invitation: Signal<Option<Invitation>>) -> Element {
    let room_key = inv.room;
    // Mark the invitation processed NOW — at terminal success — rather than up
    // front in `accept_invitation`. This is the gravestone fix: marking on
    // accept meant a join that never completed (e.g. the room-contract GET
    // failing intermittently, freenet-core #4345) was suppressed forever on
    // reload, with no way to retry inside the sandboxed gateway iframe where
    // the localStorage auto-resume (#218) is dead (`window.localStorage` throws
    // `SecurityError` in the opaque origin, #219). Marking here means:
    //   * a SUCCESSFUL join is suppressed on reload (the URL still carries
    //     `?invitation=...` because the iframe can't `replaceState`; the hash
    //     fingerprint stops it re-prompting — #215 / #216), and
    //   * an accepted-then-LEFT room stays suppressed too (this success mark
    //     was written before the user left, and leaving never clears it —
    //     #279), while
    //   * an accept whose join never finished is NEVER marked, so it
    //     re-surfaces on reload and the user can retry.
    // The mark goes straight onto the durable, iframe-safe top-level URL hash,
    // so it works synchronously on the next load with no dependency on the
    // chat-delegate ROOMS hydration finishing first.
    //
    // Idempotent across the several renders this state may produce before the
    // deferred `invitation.set(None)` below closes the modal:
    // `mark_invitation_processed` -> `append_fingerprint` dedups, so a repeat
    // mark is a no-op (no hash spam, no redundant postMessage).
    mark_invitation_processed(&inv.to_encoded_string());
    // Defer signal mutations to avoid RefCell panics during render.
    // The modal renders one empty frame before cleanup runs — acceptable
    // since we return rsx! {} immediately.
    clear_invitation_from_storage();
    crate::util::defer(move || {
        PENDING_INVITES.with_mut(|pending| {
            pending.map.remove(&room_key);
        });
        crate::util::try_set(invitation, None);
        info!(
            "Invitation accepted, closing modal for {:?}",
            MemberId::from(room_key)
        );
    });
    rsx! {}
}

/// Renders the invitation options based on the user's membership status
fn render_invitation_options(
    inv: Invitation,
    invitation: Signal<Option<Invitation>>,
    typed_nickname: Signal<Option<TypedNickname>>,
) -> Element {
    let Ok(rooms) = ROOMS.try_read() else {
        return rsx! {};
    };
    let (current_key_is_member, invited_member_exists) = check_membership_status(&inv, &rooms);
    drop(rooms);

    if current_key_is_member {
        render_already_member(inv, invitation)
    } else if invited_member_exists {
        render_restore_access_option(inv, invitation)
    } else {
        render_new_invitation(inv, invitation, typed_nickname)
    }
}

/// True if `vk` is the room owner or already present in `members`.
fn vk_is_room_member(
    owner_vk: &VerifyingKey,
    members: &[AuthorizedMember],
    vk: &VerifyingKey,
) -> bool {
    vk == owner_vk || members.iter().any(|m| &m.member.member_vk == vk)
}

/// Pure core of [`check_membership_status`], split out so it can be unit-tested
/// without constructing a full `RoomData` (whose `contract_key` needs the
/// room-contract WASM).
///
/// `current_key_is_member` is true when the user is ALREADY in this room —
/// either under the invitation's embedded key, OR (the case that matters for a
/// re-accept) under the per-room identity `self_vk` they already hold for this
/// room. Every accepted invitation carries a freshly generated
/// `invitee_signing_key`, so that key is never itself a member yet; checking
/// only it let a user re-accept an invite to a room they were already in and
/// join a SECOND time under a new key — orphaning their original membership and
/// making the original impossible to remove (freenet/river#365).
///
/// Note `current_key_is_member` takes precedence over `invited_member_exists`
/// in the dispatcher: a user who already holds a working `self_vk` membership
/// routes to "already a member" even if the invitation re-invites a DIFFERENT
/// existing member's key (the restore-access trigger). That is intentional — a
/// user with a working identity has no need to claim another member's slot. The
/// restore-access branch still fires for the case it is meant for: a lost
/// `self_vk` that is not itself a member (see
/// `restore_access_invitation_still_detected`).
///
/// `self_vk` is `None` when the stored room carries no locally-known identity
/// (a blob written by a River that keeps the key elsewhere). That drops only
/// the `self_vk` disjunct below: the invitation's own key is still checked, so
/// the routing degrades to "we cannot prove you are already a member", which is
/// the same answer as for a room that is not stored locally at all.
fn membership_status(
    owner_vk: &VerifyingKey,
    members: &[AuthorizedMember],
    self_vk: Option<&VerifyingKey>,
    invitation_key_vk: &VerifyingKey,
    invitation_invitee_vk: &VerifyingKey,
) -> (bool, bool) {
    let current_key_is_member = vk_is_room_member(owner_vk, members, invitation_key_vk)
        || self_vk.is_some_and(|vk| vk_is_room_member(owner_vk, members, vk));
    let invited_member_exists = members
        .iter()
        .any(|m| &m.member.member_vk == invitation_invitee_vk);
    (current_key_is_member, invited_member_exists)
}

/// Checks the membership status of the user in the room
fn check_membership_status(inv: &Invitation, current_rooms: &Rooms) -> (bool, bool) {
    if let Some(room_data) = current_rooms.map.get(&inv.room) {
        membership_status(
            &room_data.owner_vk,
            &room_data.room_state.members.members,
            room_data.self_verifying_key().as_ref(),
            &inv.invitee_signing_key.verifying_key(),
            &inv.invitee.member.member_vk,
        )
    } else {
        (false, false)
    }
}

/// Renders the UI when the user is already a member of the room.
/// Closing this modal must mark the invitation processed so a reload (with
/// the URL parameter still present) doesn't re-open it.
fn render_already_member(inv: Invitation, invitation: Signal<Option<Invitation>>) -> Element {
    rsx! {
        p { class: "text-text mb-4", "You are already a member of this room with your current key." }
        button {
            class: "px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text font-medium rounded-lg transition-colors",
            onmounted: move |cx| {
                let element = cx.data();
                wasm_bindgen_futures::spawn_local(async move {
                    let _ = element.set_focus(true).await;
                });
            },
            onclick: move |_| {
                let inv = inv.clone();
                crate::util::defer(move || {
                    dismiss_invitation_persistently(&inv, invitation);
                });
            },
            "Close"
        }
    }
}

/// Renders the UI for restoring access to an existing member
fn render_restore_access_option(
    inv: Invitation,
    invitation: Signal<Option<Invitation>>,
) -> Element {
    rsx! {
        p { class: "text-text mb-2", "This invitation is for a member that already exists in the room." }
        p { class: "text-text-muted mb-4", "If you lost access to your previous key, you can use this invitation to restore access with your current key." }
        div {
            class: "flex gap-3",
            button {
                class: "px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text font-medium rounded-lg transition-colors",
                onmounted: move |cx| {
                    let element = cx.data();
                    wasm_bindgen_futures::spawn_local(async move {
                        let _ = element.set_focus(true).await;
                    });
                },
                onclick: {
                    let room = inv.room;
                    let member_vk = inv.invitee.member.member_vk;
                    let inv_for_restore = inv.clone();
                    let inv_for_dismiss = inv.clone();

                    move |_| {
                        // Defer signal mutations to a clean execution context to
                        // prevent RefCell re-entrant borrow panics.
                        let inv_clone = inv_for_restore.invitee.clone();
                        let inv_dismiss = inv_for_dismiss.clone();
                        crate::util::defer(move || {
                            ROOMS.with_mut(|rooms| {
                                if let Some(room_data) = rooms.map.get_mut(&room) {
                                    room_data.restore_member_access(
                                        member_vk,
                                        inv_clone,
                                    );
                                }
                            });
                            crate::components::app::mark_needs_sync(room);
                            dismiss_invitation_persistently(&inv_dismiss, invitation);
                        });
                    }
                },
                "Restore Access"
            }
            button {
                class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                onclick: {
                    let inv_for_cancel = inv.clone();
                    move |_| {
                        let inv_cancel = inv_for_cancel.clone();
                        crate::util::defer(move || {
                            dismiss_invitation_persistently(&inv_cancel, invitation);
                        });
                    }
                },
                "Cancel"
            }
        }
    }
}

/// Renders the UI for a new invitation
///
/// A plain function that the always-mounted modal calls, so it must not call
/// hooks: their state would carry over to the next invitation.
fn render_new_invitation(
    inv: Invitation,
    invitation: Signal<Option<Invitation>>,
    mut typed_nickname: Signal<Option<TypedNickname>>,
) -> Element {
    // Clone the invitation for the closures
    let inv_for_accept = inv.clone();
    let inv_for_enter = inv.clone();
    let inv_for_input = inv.clone();

    let nickname = nickname_for(typed_nickname.read().as_ref(), &inv);

    // Input-time rejection (UX, not the security boundary — see
    // `crate::util::display_name`). Emoji would be stripped at render time
    // anyway; telling the user up front beats silently losing characters.
    let nickname_has_emoji = contains_hidden_chars(&nickname);
    // The room's own nickname limit is known only once its state arrives
    // (checked then, before signing; a refusal returns here with the reason);
    // the ceiling every room holds nicknames to is checked here.
    let ceiling = river_core::room_state::member_info::NICKNAME_CEILING;
    let nickname_too_long = nickname.len() > ceiling;
    let refusal = JOIN_NICKNAME_REFUSALS
        .try_read()
        .ok()
        .and_then(|r| r.get(&inv.room).cloned());
    let accept_disabled = invitation_accept_disabled(&nickname, refusal.as_ref());
    let nickname_invalid = nickname_has_emoji
        || nickname_too_long
        || nickname_was_refused(refusal.as_ref(), &nickname);

    rsx! {
        {
            let preview = crate::invite_preview::preview_for(&inv);
            let title = crate::invite_preview::title_text(&preview);
            let detail = crate::invite_preview::detail_text(&preview);
            let waiting = preview.is_waiting();
            let failed = preview == crate::invite_preview::Preview::Failed;
            let retry_inv = inv.clone();
            rsx! {
                // One grid cell holds the live text and an invisible copy of the
                // longest fallback, so the block is as tall as its tallest state
                // at any width and the buttons below never move.
                div { class: "grid mb-2",
                    // Each fallback line gets its own invisible copy in the same
                    // cell (with the spinner's indent where it has one), so the
                    // cell is as tall as the tallest of them at any width.
                    for (indent, text) in [
                        (true, crate::invite_preview::LOADING_TEXT.to_string()),
                        (true, crate::invite_preview::SLOW_TEXT.to_string()),
                        (
                            false,
                            format!(
                                "{} {}",
                                crate::invite_preview::FAILED_TEXT,
                                crate::invite_preview::RETRY_LABEL
                            ),
                        ),
                        (false, crate::invite_preview::UNAVAILABLE_TEXT.to_string()),
                    ] {
                        div {
                            "aria-hidden": "true",
                            class: "invisible col-start-1 row-start-1 pointer-events-none",
                            p { class: "text-[15px] leading-snug mb-1", "{crate::invite_preview::FALLBACK_TITLE}" }
                            p { class: if indent { "text-[13px] pl-5" } else { "text-[13px]" }, "{text}" }
                        }
                    }
                    div { class: "col-start-1 row-start-1",
                        p {
                            "data-testid": "receive-invitation-title",
                            "aria-live": "polite",
                            title: "{title}",
                            class: "text-[15px] text-text mb-1 leading-snug line-clamp-2 break-words",
                            "{title}"
                        }
                        div {
                            "data-testid": "receive-invitation-status",
                            class: "flex items-start gap-2 outline-none",
                            "aria-live": "polite",
                            tabindex: "-1",
                            if waiting {
                                span {
                                    "data-testid": "receive-invitation-spinner",
                                    "aria-hidden": "true",
                                    class: "mt-[3px] w-3 h-3 shrink-0 border-2 border-accent border-t-transparent rounded-full motion-safe:animate-spin",
                                }
                            }
                            p {
                                "data-testid": "receive-invitation-detail",
                                class: "text-[13px] text-text-muted",
                                "{detail}"
                                if failed {
                                    " "
                                    button {
                                        r#type: "button",
                                        "data-testid": "receive-invitation-retry-button",
                                        class: "text-accent underline hover:no-underline",
                                        onclick: move |_| {
                                            let inv = retry_inv.clone();
                                            crate::util::defer(move || {
                                                crate::invite_preview::retry(&inv);
                                            });
                                            // The button goes away with the
                                            // failure; keep keyboard focus in
                                            // the dialog, on the line that now
                                            // says it is fetching.
                                            focus_invitation_status();
                                        },
                                        "{crate::invite_preview::RETRY_LABEL}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        p {
            "data-testid": "receive-invitation-visibility-note",
            class: "text-[13px] font-medium text-text mb-3",
            "{crate::invite_preview::VISIBILITY_NOTE}"
        }
        // The short ID comes from the invitation's own room key, so it shows
        // while the lookup runs and when it fails. Anyone can name a room
        // "Freenet Official"; the ID tells two rooms of one name apart.
        p {
            "data-testid": "receive-invitation-room-id",
            class: "text-[13px] text-text-muted mb-3 break-all",
            "{crate::invite_preview::ROOM_ID_LABEL} "
            span {
                "data-testid": "receive-invitation-room-id-text",
                class: "font-mono text-[12px] text-text select-text",
                "{crate::short_resolve::room_id_text(&inv.room)}"
            }
        }
        p { class: "text-[13px] text-text-muted mb-4",
            "Choose "
            span { class: "text-text font-medium", "your own display name" }
            " (not the room's name). It's what other members will see when you send messages:"
        }

        div { class: "mb-4",
            label {
                r#for: "receive-invitation-nickname-input",
                class: "block text-sm font-medium text-text mb-1",
                "Your display name"
            }
            input {
                id: "receive-invitation-nickname-input",
                "data-testid": "receive-invitation-nickname-input",
                class: if nickname_invalid {
                    "w-full px-3 py-2 bg-surface border border-danger rounded-lg text-text placeholder-text-muted focus:outline-none focus:ring-2 focus:ring-danger focus:border-transparent"
                } else {
                    "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text placeholder-text-muted focus:outline-none focus:border-text-muted"
                },
                "aria-invalid": if nickname_invalid { "true" } else { "false" },
                r#type: "text",
                value: "{nickname}",
                onmounted: move |cx| {
                    let element = cx.data();
                    wasm_bindgen_futures::spawn_local(async move {
                        let _ = element.set_focus(true).await;
                    });
                },
                oninput: move |evt| {
                    typed_nickname.set(Some(TypedNickname::new(&inv_for_input, evt.value())));
                },
                onkeydown: move |evt: KeyboardEvent| {
                    if evt.key() == Key::Enter && !accept_disabled {
                        evt.prevent_default();
                        let nickname = nickname_for(typed_nickname.read().as_ref(), &inv_for_enter);
                        accept_invitation(inv_for_enter.clone(), nickname, true);
                    }
                },
                placeholder: "Your name (e.g. Alex)"
            }
            if nickname_has_emoji {
                p {
                    "data-testid": "receive-invitation-nickname-emoji-error",
                    class: "mt-1 text-xs text-danger",
                    role: "alert",
                    "{EMOJI_REJECTION_MESSAGE}"
                }
            }
            if nickname_too_long {
                p {
                    "data-testid": "receive-invitation-nickname-length-error",
                    class: "mt-1 text-xs text-danger",
                    role: "alert",
                    "A display name can be at most {ceiling} bytes."
                }
            }
            if let Some(refusal) = refusal.as_ref().filter(|r| refusal_still_applies(r, &nickname)) {
                p {
                    "data-testid": "receive-invitation-nickname-refused",
                    class: "mt-1 text-xs text-danger",
                    role: "alert",
                    "{refusal.reason}"
                }
            }
        }

        p { class: "text-[15px] text-text mb-4", "Would you like to accept the invitation?" }
        div {
            class: "flex gap-3",
            button {
                "data-testid": "receive-invitation-accept-button",
                class: "px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text font-medium rounded-lg transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                disabled: accept_disabled,
                onclick: move |_| {
                    let nickname = nickname_for(typed_nickname.read().as_ref(), &inv_for_accept);
                    accept_invitation(inv_for_accept.clone(), nickname, true);
                },
                "Accept"
            }
            button {
                "data-testid": "receive-invitation-decline-button",
                class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                onclick: {
                    let inv_for_decline = inv.clone();
                    move |_| {
                        let inv_decline = inv_for_decline.clone();
                        crate::util::defer(move || {
                            dismiss_invitation_persistently(&inv_decline, invitation);
                        });
                    }
                },
                "Decline"
            }
        }
    }
}

/// Handles the invitation acceptance process.
///
/// `pub(crate)` so the reload-recovery path in `app.rs` can auto-resume a
/// subscription that was in flight when the page was reloaded (#218), reusing
/// the exact same accept flow the Accept button uses.
///
/// `user_initiated` is `true` for a click on Accept and `false` for a resume.
/// Only a join the user asked for takes them away from what they are reading
/// (freenet/river#557).
pub(crate) fn accept_invitation(inv: Invitation, nickname: String, user_initiated: bool) {
    // Guard against re-accepting an invite to a room the user is ALREADY in.
    // Each invitation carries a freshly generated `invitee_signing_key`, so a
    // second accept would add another member entry (a new MemberId) for the
    // same human AND overwrite the user's existing per-room `self_sk` on the
    // GET response — orphaning the original membership, which the user could
    // then never remove (freenet/river#365). This guard covers BOTH the modal
    // Accept button and the #218 localStorage auto-resume, the two paths that
    // reach `accept_invitation`. It is best-effort by design — it only fires
    // when `ROOMS` is readable AND already holds this room; on a cold/locked
    // `ROOMS` it falls through to the normal join (reverting to the prior
    // behavior for that rare case — a deeper structural backstop in the
    // GET handler is tracked as freenet/river#367). The modal dispatcher
    // (`render_invitation_options` → `check_membership_status`) is a
    // complementary gate that routes an already-member to the "already a
    // member" branch whenever the modal is shown. A genuine rejoin after
    // leaving is unaffected: `leave_room` drops the room from `ROOMS`, so
    // `self_sk` is no longer a member and this guard does not fire.
    if let Ok(rooms) = ROOMS.try_read() {
        if let Some(room_data) = rooms.map.get(&inv.room) {
            // With no locally-known identity there is nothing to compare, so
            // the guard cannot fire. That is the same fall-through the
            // best-effort contract documented above already allows for an
            // unreadable/cold `ROOMS`.
            let already_member = room_data.self_verifying_key().is_some_and(|self_vk| {
                vk_is_room_member(
                    &room_data.owner_vk,
                    &room_data.room_state.members.members,
                    &self_vk,
                )
            });
            if already_member {
                drop(rooms);
                info!(
                    "Ignoring invitation accept for room {:?}: already a member under existing key",
                    MemberId::from(inv.room)
                );
                // Drop the stale pending invitation so the #218 auto-resume
                // doesn't keep re-firing a join that is moot (the user is
                // already in). We deliberately do NOT mark the invitation
                // processed here: that is the up-front gravestone the #356 fix
                // removed (and the `accept_invitation_does_not_mark_processed_up_front`
                // pin test forbids). The URL-driven modal still shows the
                // "already a member" branch and its dismiss is the terminal
                // path; clearing storage only stops the silent auto-resume.
                clear_invitation_from_storage();
                return;
            }
        }
    }

    // NOTE: we deliberately do NOT mark this invitation processed here.
    //
    // Marking on accept (the old behaviour) turned the processed-set into a
    // permanent gravestone: an accept whose room-contract GET never completed
    // (intermittently, e.g. freenet-core #4345's large multi-fragment GET) was
    // suppressed forever on reload, and the localStorage auto-resume (#218) is
    // dead inside the sandboxed gateway iframe (`window.localStorage` throws
    // `SecurityError` in the opaque origin, #219) — so the user was stuck
    // unless they hand-edited the top-level URL hash. Real users hit exactly
    // this on the official Freenet River room.
    //
    // The invitation is instead marked processed at TERMINAL SUCCESS, in
    // `render_subscribed_state` (and on any dismiss, via
    // `dismiss_invitation_persistently`). A join that never finishes is never
    // marked, so it re-surfaces on the next load and the user can retry. We
    // still persist the invitation + chosen nickname to localStorage below so
    // a mid-flight reload auto-resumes WHERE localStorage is available (#218,
    // dev mode); in the iframe that persistence is a no-op and the re-surfaced
    // modal (the URL still carries `?invitation=...`) is the retry path.
    let room_owner = inv.room;
    let authorized_member = inv.invitee.clone();
    let invitee_signing_key = inv.invitee_signing_key.clone();
    let room_secrets = inv.room_secrets.clone();

    // Use the user-provided nickname
    let nickname = if nickname.trim().is_empty() {
        // Fallback to generated handle if somehow empty
        crate::nickname::generate_default_nickname(&authorized_member.member.member_vk)
    } else {
        nickname
    };

    // Persist the chosen nickname alongside the pending invitation so a reload
    // before the room arrives auto-resumes the subscription with this nickname
    // instead of re-prompting (#218). `clear_invitation_from_storage` removes
    // all three keys together once the room is subscribed or the invitation is
    // dismissed. We keep the raw invitation in storage too — the resume path
    // needs both the invitation artifact and the nickname. The nickname is
    // fingerprint-bound to THIS invitation so it can't be applied to a
    // different one that later overwrites the invitation key.
    let encoded = inv.to_encoded_string();
    save_invitation_to_storage(&inv);
    save_invitation_nickname_to_storage(&encoded, &nickname);

    info!(
        "Adding room to pending invites: {:?}",
        MemberId::from(room_owner)
    );

    // A nickname refused earlier for this room is no longer the one asked
    // (deferred: a signal write from an event handler).
    crate::util::defer(move || {
        JOIN_NICKNAME_REFUSALS.with_mut(|refusals| {
            refusals.remove(&room_owner);
        });
    });

    // Add to pending invites
    PENDING_INVITES.with_mut(|pending_invites| {
        // `App` can run the resume on a later render of the page on which the
        // user clicked Accept. That replaces the join but keeps the click.
        let user_initiated = user_initiated
            || pending_invites
                .map
                .get(&room_owner)
                .is_some_and(|join| join.user_initiated);
        pending_invites.map.insert(
            room_owner,
            PendingRoomJoin {
                authorized_member: authorized_member.clone(),
                invitee_signing_key: invitee_signing_key.clone(),
                preferred_nickname: nickname.clone(),
                status: PendingRoomStatus::PendingSubscription,
                subscribing_since: None,
                retry_count: 0,
                room_secrets: room_secrets.clone(),
                get_budget: Default::default(),
                user_initiated,
            },
        );
    });

    info!("Requesting room state for invitation");

    // Send the AcceptInvitation message directly without spawn_local
    let result = SYNCHRONIZER
        .write()
        .get_message_sender()
        .unbounded_send(SynchronizerMessage::AcceptInvitation {
            owner_vk: room_owner,
            authorized_member: Box::new(authorized_member),
            invitee_signing_key: Box::new(invitee_signing_key),
            nickname,
        })
        .map_err(|e| format!("Failed to send message: {}", e));

    match result {
        Ok(_) => {
            info!("Successfully requested room state for invitation");
        }
        Err(e) => {
            // Log detailed error information
            error!("Failed to request room state for invitation: {}", e);
            error!(
                "Error details: invitation for room with owner key: {:?}",
                MemberId::from(room_owner)
            );
        }
    }
}

/// Startup hook: retire any invitation an older River left in localStorage.
///
/// Called from `App()`, which re-renders often, so the localStorage write is
/// done at most once per page load. Idempotent either way; the flag only keeps
/// it off the render hot path.
pub(crate) fn adopt_and_purge_legacy_persisted_invitation_once() {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if DONE.with(|d| d.replace(true)) {
        return;
    }

    // ADOPT BEFORE PURGING. Destroying the stored artifact unread would lose a
    // join that an older build had genuinely left in flight: the user clicks
    // Accept, `accept_invitation` PUTs the invitee member, the room only enters
    // `ROOMS` on the GET response, that stalls (see the auto-resume notes on
    // the recovery block in `App` — freenet-core#4345 is cited there as a real
    // occurrence), and the user reloads onto this build. The invitee private
    // key would then be gone from BOTH memory and disk while the member entry
    // may already exist in the room — the freenet/river#365 orphan shape, with
    // nobody holding the key. Reading it into memory first costs nothing and
    // gives up none of the security win, because the artifact still leaves
    // durable storage in the same breath.
    let recovered = storage_get(INVITATION_STORAGE_KEY)
        .and_then(|encoded| Invitation::from_encoded_string(&encoded).ok());

    if let Some(invitation) = recovered {
        info!("Adopting a pending invitation persisted by an older River, then erasing it");
        // Unconditional. This hook now runs BEFORE the URL-parse block (that
        // ordering is what stops the artifact being purged unread, and is
        // pinned), so the slot is always empty here on the path that matters.
        // An earlier version guarded with `if slot.is_none()` and justified it
        // as "the URL parse runs first" — true when the hook ran later, false
        // once it moved, and dead either way. A live invitation still wins:
        // the URL parse calls `save_invitation_to_storage` after this, which
        // overwrites the slot outright.
        PENDING_INVITATION.with(|cell| {
            *cell.borrow_mut() = Some(invitation);
        });
    }

    purge_persisted_invitation();
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    /// Accept is disabled for an empty nickname, one with emoji, one over
    /// the nickname ceiling and the refused one, and enabled otherwise.
    #[test]
    fn invitation_accept_is_disabled_for_a_nickname_the_room_cannot_take() {
        let ceiling = river_core::room_state::member_info::NICKNAME_CEILING;
        let refusal = NicknameRefusal {
            reason: "too long".into(),
            nickname: "refused".into(),
        };
        assert!(!invitation_accept_disabled("Alex", None));
        assert!(!invitation_accept_disabled(&"n".repeat(ceiling), None));
        assert!(invitation_accept_disabled(" ", None));
        assert!(invitation_accept_disabled("Alex \u{1F6E1}", None));
        assert!(invitation_accept_disabled(&"n".repeat(ceiling + 1), None));
        assert!(invitation_accept_disabled("refused", Some(&refusal)));
        assert!(!invitation_accept_disabled("other", Some(&refusal)));
    }

    /// A join refused for its nickname: the join is no longer pending, the
    /// reason is kept for the prompt, the saved nickname is dropped (a reload
    /// re-prompts instead of resuming with it), and the invitation is
    /// presented again, so the prompt shows even when the dialog was closed.
    #[test]
    fn a_refused_join_presents_the_invitation_again_at_the_prompt() {
        reset_storage();
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            let room_sk = SigningKey::from_bytes(&[44u8; 32]);
            let room = room_sk.verifying_key();
            let invitee_sk = SigningKey::from_bytes(&[45u8; 32]);
            let invitee = AuthorizedMember::new(
                river_core::room_state::member::Member {
                    owner_member_id: MemberId::from(room),
                    invited_by: MemberId::from(room),
                    member_vk: invitee_sk.verifying_key(),
                },
                &room_sk,
            );
            let inv = Invitation {
                room,
                invitee_signing_key: invitee_sk.clone(),
                invitee: invitee.clone(),
                room_secrets: vec![],
            };
            save_invitation_to_storage(&inv);
            save_invitation_nickname_to_storage(&inv.to_encoded_string(), "a very long name");
            PENDING_INVITES.with_mut(|p| {
                p.map.insert(
                    room,
                    PendingRoomJoin {
                        authorized_member: invitee,
                        invitee_signing_key: invitee_sk,
                        preferred_nickname: "a very long name".into(),
                        status: PendingRoomStatus::Subscribing,
                        subscribing_since: None,
                        retry_count: 0,
                        room_secrets: vec![],
                        get_budget: Default::default(),
                        user_initiated: true,
                    },
                )
            });
            refuse_join_for_nickname(room, "a very long name".into(), "too long".into());
            assert!(!PENDING_INVITES.read().map.contains_key(&room));
            assert_eq!(
                JOIN_NICKNAME_REFUSALS
                    .read()
                    .get(&room)
                    .map(|r| r.reason.clone()),
                Some("too long".to_string())
            );
            assert_eq!(
                load_invitation_nickname_from_storage(&inv.to_encoded_string()),
                None
            );
            assert_eq!(
                PRESENT_INVITATION_REQUEST.read().as_ref().map(|i| i.room),
                Some(room),
                "the invitation is presented again"
            );
        });
    }

    /// A name typed for one invitation is offered for that one only.
    #[test]
    fn a_typed_nickname_belongs_to_its_invitation() {
        let room_sk = SigningKey::from_bytes(&[46u8; 32]);
        let room = room_sk.verifying_key();
        let invitation = |seed: u8| {
            let invitee_sk = SigningKey::from_bytes(&[seed; 32]);
            let invitee = AuthorizedMember::new(
                river_core::room_state::member::Member {
                    owner_member_id: MemberId::from(room),
                    invited_by: MemberId::from(room),
                    member_vk: invitee_sk.verifying_key(),
                },
                &room_sk,
            );
            Invitation {
                room,
                invitee_signing_key: invitee_sk,
                invitee,
                room_secrets: vec![],
            }
        };
        let (first, second) = (invitation(47), invitation(48));
        let default_of = |inv: &Invitation| {
            crate::nickname::generate_default_nickname(&inv.invitee.member.member_vk)
        };
        assert_ne!(default_of(&first), default_of(&second));
        assert_eq!(nickname_for(None, &first), default_of(&first));

        let typed = TypedNickname::new(&first, "Alex".into());
        assert_eq!(nickname_for(Some(&typed), &first), "Alex");
        assert_eq!(nickname_for(Some(&typed), &second), default_of(&second));

        // A cleared field stays empty instead of refilling with the default.
        let cleared = TypedNickname::new(&first, String::new());
        assert_eq!(nickname_for(Some(&cleared), &first), "");
    }

    /// Accepting again clears an earlier refusal for the room.
    #[test]
    fn accepting_again_clears_the_refusal() {
        reset_storage();
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            let room_sk = SigningKey::from_bytes(&[46u8; 32]);
            let room = room_sk.verifying_key();
            let invitee_sk = SigningKey::from_bytes(&[47u8; 32]);
            let invitee = AuthorizedMember::new(
                river_core::room_state::member::Member {
                    owner_member_id: MemberId::from(room),
                    invited_by: MemberId::from(room),
                    member_vk: invitee_sk.verifying_key(),
                },
                &room_sk,
            );
            JOIN_NICKNAME_REFUSALS.with_mut(|r| {
                r.insert(
                    room,
                    NicknameRefusal {
                        reason: "too long".into(),
                        nickname: "a very long name".into(),
                    },
                )
            });
            accept_invitation(
                Invitation {
                    room,
                    invitee_signing_key: invitee_sk,
                    invitee,
                    room_secrets: vec![],
                },
                "short".into(),
                true,
            );
            assert!(JOIN_NICKNAME_REFUSALS.read().get(&room).is_none());
            assert_eq!(
                PENDING_INVITES
                    .read()
                    .map
                    .get(&room)
                    .map(|j| j.preferred_nickname.clone()),
                Some("short".to_string())
            );
        });
    }

    fn test_invitation(seed: u8) -> Invitation {
        let room_sk = SigningKey::from_bytes(&[seed; 32]);
        let room = room_sk.verifying_key();
        let invitee_sk = SigningKey::from_bytes(&[seed + 1; 32]);
        let invitee = AuthorizedMember::new(
            river_core::room_state::member::Member {
                owner_member_id: MemberId::from(room),
                invited_by: MemberId::from(room),
                member_vk: invitee_sk.verifying_key(),
            },
            &room_sk,
        );
        Invitation {
            room,
            invitee_signing_key: invitee_sk,
            invitee,
            room_secrets: vec![],
        }
    }

    /// freenet/river#557: a click is remembered on the join. `App` re-runs the
    /// resume on a later render of the same page load, while the clicked join
    /// is still in flight; that must not turn it into a background join, or
    /// the user who clicked Accept is never taken to the room.
    #[test]
    fn a_resume_of_a_clicked_join_keeps_the_click() {
        reset_storage();
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            let asked = |room: &VerifyingKey| PENDING_INVITES.read().map[room].user_initiated;

            let resumed = test_invitation(60);
            accept_invitation(resumed.clone(), "Alex".into(), false);
            assert!(!asked(&resumed.room), "a resume is not a click");
            accept_invitation(resumed.clone(), "Alex".into(), true);
            assert!(asked(&resumed.room), "a click after a resume counts");

            let clicked = test_invitation(62);
            accept_invitation(clicked.clone(), "Alex".into(), true);
            accept_invitation(clicked.clone(), "Alex".into(), false);
            assert!(asked(&clicked.room), "the resume must keep the click");
        });
    }

    /// The invitation GET path hands a nickname refusal to
    /// `refuse_join_for_nickname` from a deferred closure, before any member
    /// info is signed.
    #[test]
    fn the_join_path_returns_a_nickname_refusal_to_the_prompt() {
        let src: String = include_str!("../app/freenet_api/response_handler/get_response.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let refusal = src
            .find(&format!(
                "{}{}",
                "receive_invitation_modal::", "join_nickname_refusal("
            ))
            .expect("the join checks the nickname");
        let after = &src[refusal..];
        let deferred = after.find("crate::util::defer(move||{").expect("deferred");
        let handed = after
            .find(&format!(
                "{}{}",
                "receive_invitation_modal::", "refuse_join_for_nickname("
            ))
            .expect("handed to the prompt");
        let signed = after
            .find("AuthorizedMemberInfo::new_with_member_key(")
            .expect("signing");
        assert!(deferred < handed && handed < signed);
    }

    /// Each refusal says in full what to do about it, and the length is
    /// checked first. A taken name's reason goes once another is typed; the
    /// room's limit stays while a shorter one is.
    #[test]
    fn a_nickname_refusal_says_what_to_do() {
        use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
        let owner = SigningKey::from_bytes(&[42u8; 32]);
        let vk = owner.verifying_key();
        let mut state = river_core::room_state::ChatRoomStateV1::default();
        state.configuration.configuration.owner_member_id = MemberId::from(vk);
        state.configuration.configuration.max_nickname_size = 8;
        state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo::new_public(MemberId::from(vk), 1, "scottd".into()),
                &owner,
            ));
        let me = MemberId::from(SigningKey::from_bytes(&[43u8; 32]).verifying_key());
        let why = |name: &str| join_nickname_refusal(&state, &vk, &Default::default(), name, me);
        let refusal = |name: &str| NicknameRefusal {
            reason: why(name).expect(name),
            nickname: name.into(),
        };
        assert_eq!(why("Scott E"), None);

        let taken = refusal("Scott D");
        assert_eq!(
            taken.reason,
            crate::util::name_collision::NAME_TAKEN_REFUSAL
        );
        assert!(refusal_still_applies(&taken, "Scott D"));
        assert!(!refusal_still_applies(&taken, "Scott E"));

        let long = refusal("Scott Daniels");
        assert_eq!(
            long.reason,
            "Nickname is 13 bytes; this room allows at most 8. \
             Choose a shorter name and accept again."
        );
        assert!(refusal_still_applies(&long, "Scott Dan"));
    }

    /// A join the room refused for its nickname is no longer pending (so
    /// the dialog returns to the nickname prompt, not to Retry), the reason
    /// is kept for the prompt, and Accept stays disabled until the nickname
    /// differs from the refused one. Accepting again clears the reason.
    #[test]
    fn a_nickname_refusal_returns_the_join_to_the_prompt() {
        let room = SigningKey::from_bytes(&[42u8; 32]).verifying_key();
        let mut pending = crate::invites::PendingInvites::default();
        pending.map.insert(
            room,
            PendingRoomJoin {
                authorized_member: AuthorizedMember {
                    member: river_core::room_state::member::Member {
                        owner_member_id: MemberId::from(room),
                        invited_by: MemberId::from(room),
                        member_vk: room,
                    },
                    signature: ed25519_dalek::Signature::from_bytes(&[0; 64]),
                },
                invitee_signing_key: SigningKey::from_bytes(&[43u8; 32]),
                preferred_nickname: "a very long name".into(),
                status: PendingRoomStatus::Subscribing,
                subscribing_since: None,
                retry_count: 0,
                room_secrets: vec![],
                get_budget: Default::default(),
                user_initiated: true,
            },
        );
        let mut refusals = std::collections::HashMap::new();
        record_nickname_refusal(
            &mut pending,
            &mut refusals,
            room,
            "a very long name".into(),
            "too long".into(),
        );
        assert!(!pending.map.contains_key(&room), "no longer pending");
        let refusal = refusals.get(&room).cloned();
        assert_eq!(
            refusal.as_ref().map(|r| r.reason.as_str()),
            Some("too long")
        );
        assert!(nickname_was_refused(refusal.as_ref(), "a very long name"));
        assert!(!nickname_was_refused(refusal.as_ref(), "short"));
        assert!(!nickname_was_refused(None, "a very long name"));
    }
    use river_core::room_state::member::Member;

    /// The pending invitation must never be written to durable browser
    /// storage. It carries `invitee_signing_key` — a full ed25519 PRIVATE key —
    /// and `room_secrets`, the room's plaintext symmetric secrets, and the flow
    /// has no terminal state for an abandoned invite, so anything persisted can
    /// linger indefinitely where any script in the origin can read it.
    ///
    /// A source scrape rather than a behavioural test because the write would
    /// go through `web_sys`, which does not exist under `cargo test`: a
    /// behavioural test here would pass whether or not the write was
    /// reintroduced, i.e. it could not fail. This can.
    #[test]
    fn the_pending_invitation_is_never_persisted() {
        let full = include_str!("receive_invitation_modal.rs");
        let src = full
            .split("mod tests {")
            .next()
            .expect("production code precedes `mod tests`");

        // Assembled at runtime so this test's own text cannot satisfy the scan.
        let set_item = format!("{}{}", "set_i", "tem(");
        for (i, line) in src.lines().enumerate() {
            if line.contains(&set_item) && line.contains("INVITATION_STORAGE_KEY") {
                panic!(
                    "receive_invitation_modal.rs:{} writes the invitation artifact to \
                     browser storage. It holds a private key and the room's plaintext \
                     secrets; keep it in `PENDING_INVITATION` (process memory) for the \
                     pending-invite window instead.",
                    i + 1
                );
            }
        }

        // The nickname keys ARE still persisted, and deliberately so — neither a
        // nickname nor a BLAKE3 fingerprint is a secret. Assert that, so this
        // pin cannot be "satisfied" by deleting the storage code wholesale and
        // silently dropping the #333 nickname binding with it.
        assert!(
            src.contains("INVITATION_NICKNAME_STORAGE_KEY"),
            "the nickname binding must still be persisted (freenet/river#218/#333)"
        );
        // And the legacy artifact must still be actively REMOVED, since ceasing
        // to write it does nothing about copies already on users' disks.
        assert!(
            src.contains("fn purge_persisted_invitation")
                && src.contains("storage_remove(INVITATION_STORAGE_KEY)"),
            "the legacy persisted invitation must still be erased on upgrade"
        );
    }

    /// Reset the in-process storage fake so each test starts clean.
    fn reset_storage() {
        FAKE_STORAGE.with(|m| m.borrow_mut().clear());
        PENDING_INVITATION.with(|c| *c.borrow_mut() = None);
    }

    fn an_invitation(seed: u8) -> Invitation {
        let owner_sk = SigningKey::from_bytes(&[seed; 32]);
        let invitee_sk = SigningKey::from_bytes(&[seed.wrapping_add(1); 32]);
        Invitation {
            room: owner_sk.verifying_key(),
            invitee_signing_key: invitee_sk.clone(),
            invitee: owner_invited_member(&owner_sk, invitee_sk.verifying_key()),
            room_secrets: vec![(0u32, [9u8; 32])],
        }
    }

    /// A link whose `?invitation=` code does not decode must produce a
    /// user-visible "damaged link" outcome, never silence. The truncated case
    /// is the field report: a phone opened a link cut to 298 of 478
    /// characters, and the UI showed only an empty room list.
    #[test]
    fn a_damaged_invitation_code_is_reported_not_ignored() {
        let code = an_invitation(7).to_encoded_string();
        assert!(matches!(
            classify_invitation_code(&code),
            InvitationCode::Valid(_)
        ));

        let truncated = &code[..code.len() * 298 / 478];
        for damaged in [truncated, "not-an-invitation!", "0OIl", "", "   "] {
            assert!(
                matches!(classify_invitation_code(damaged), InvitationCode::Damaged),
                "code {damaged:?} must be reported as damaged"
            );
        }
    }

    /// Both entry points (the address bar and an in-app link click) must turn
    /// an undecodable code into the damaged-link message. Neither can run
    /// under a host unit test (they read `window`), so pin the wiring.
    #[test]
    fn both_invitation_entry_points_report_a_damaged_code() {
        let app = include_str!("../app.rs");
        assert!(
            app.matches("InvitationCode::Damaged").count() >= 2,
            "app.rs must handle InvitationCode::Damaged for both the URL and \
             the intercepted-click invitation paths"
        );
        assert!(
            app.contains("DamagedInvitationModal"),
            "app.rs must mount DamagedInvitationModal"
        );
    }

    /// THE property the startup adopt hook exists for, driven end to end.
    ///
    /// An older River left BOTH an invitation artifact and the nickname the
    /// user had already chosen when they clicked Accept. That pair is what
    /// makes the join resumable: `decide_recovered_invitation` returns `Resume`
    /// only on `Some(nickname)`, and `accept_invitation` deliberately does NOT
    /// mark the invitation processed, so a mid-flight reload sees
    /// `is_invitation_processed == false`. Adopt the artifact but drop the
    /// nickname and the user is re-prompted for a name on a join that is
    /// already in flight — free to answer differently — which is the exact
    /// freenet/river#218 symptom.
    ///
    /// This is the regression test for a real defect: the purge used to sweep
    /// the nickname binding alongside the artifact. The ordering pin below did
    /// NOT catch it, because the ordering was still correct — the hook read
    /// before it purged, and then purged the wrong thing. Ordering was only
    /// ever a proxy; this asserts the outcome.
    #[test]
    fn a_legacy_invite_with_its_nickname_still_auto_resumes() {
        reset_storage();
        let invitation = an_invitation(71);
        let encoded = invitation.to_encoded_string();

        // What an older River left behind: the artifact, plus the accepted
        // nickname bound to it by fingerprint.
        storage_set(INVITATION_STORAGE_KEY, &encoded);
        save_invitation_nickname_to_storage(&encoded, "Chosen Name");

        adopt_and_purge_legacy_persisted_invitation_once();

        // The artifact is adopted into memory and gone from durable storage.
        let recovered = load_invitation_from_storage().expect("artifact must be adopted");
        assert_eq!(recovered.to_encoded_string(), encoded);
        assert_eq!(
            storage_get(INVITATION_STORAGE_KEY),
            None,
            "and it must not remain on disk — that is the whole point"
        );

        // ...and the join is still RESUMABLE, which is the property that
        // survived-the-upgrade actually means.
        let action = decide_recovered_invitation(
            load_invitation_nickname_from_storage(&recovered.to_encoded_string()),
            false,
        );
        assert_eq!(
            action,
            RecoveredInvitationAction::Resume {
                nickname: "Chosen Name".to_string()
            },
            "adopting the artifact but dropping its nickname re-prompts the user \
             for a name on a join already in flight (freenet/river#218)"
        );
    }

    /// The purge must not take the nickname binding with it. Stated separately
    /// from the resume test so a failure says WHICH half broke.
    #[test]
    fn purging_the_legacy_artifact_keeps_the_nickname_binding() {
        reset_storage();
        let invitation = an_invitation(73);
        let encoded = invitation.to_encoded_string();
        storage_set(INVITATION_STORAGE_KEY, &encoded);
        save_invitation_nickname_to_storage(&encoded, "Keep Me");

        purge_persisted_invitation();

        assert_eq!(storage_get(INVITATION_STORAGE_KEY), None, "artifact erased");
        assert_eq!(
            load_invitation_nickname_from_storage(&encoded),
            Some("Keep Me".to_string()),
            "the nickname binding is still live — it is fingerprint-bound to an \
             invitation that now lives in memory, so it is not orphaned"
        );
    }

    /// The terminal paths DO still drop the binding, so this fix did not just
    /// leak the state the sweep was aiming at.
    #[test]
    fn terminal_and_replacement_paths_still_drop_the_nickname_binding() {
        reset_storage();
        let invitation = an_invitation(75);
        let encoded = invitation.to_encoded_string();

        save_invitation_nickname_to_storage(&encoded, "Gone Soon");
        clear_invitation_from_storage();
        assert_eq!(
            load_invitation_nickname_from_storage(&encoded),
            None,
            "dismiss / terminal success clears the binding"
        );

        save_invitation_nickname_to_storage(&encoded, "Also Gone");
        save_invitation_to_storage(&an_invitation(77));
        assert_eq!(
            load_invitation_nickname_from_storage(&encoded),
            None,
            "a replacing invitation clears the previous binding (#333)"
        );
    }

    /// The startup hook must actually be wired into `App`, and must ADOPT
    /// before it purges.
    ///
    /// A source scrape because the adopt/purge both go through `web_sys`,
    /// which does not exist under `cargo test` — a behavioural test could not
    /// fail here. What it guards is real: if the call were dropped from `App`,
    /// an older River's stored artifact would simply sit on disk forever, which
    /// is the exposure this change exists to retire; and if the purge ran
    /// before the read, an in-flight join left by the older build would be
    /// destroyed unread (the freenet/river#365 orphan shape, with nobody
    /// holding the invitee key).
    #[test]
    fn the_startup_purge_is_wired_in_and_adopts_before_erasing() {
        let app = include_str!("../app.rs");
        let adopt_at = app
            .find("adopt_and_purge_legacy_persisted_invitation_once()")
            .expect(
                "App must run the legacy-invitation adopt+purge at startup, or an \
                 older River's persisted private key is never erased",
            );

        // ACROSS call sites, not just inside the hook. `save_invitation_to_storage`
        // purges the legacy artifact itself, so if the URL-parse block ran first
        // the hook would find nothing to adopt and an in-flight join left by an
        // older build would be destroyed unread. The in-function ordering pin
        // below cannot see this; a property that depends on two calls a hundred
        // lines apart not being reordered needs a pin that spans both.
        let url_parse_at = app
            .find(r#"params.get("invitation")"#)
            .expect("App must still parse an invitation out of the URL query");
        assert!(
            adopt_at < url_parse_at,
            "the legacy adopt+purge must run BEFORE the URL-parse block, which \
             calls save_invitation_to_storage and so purges the legacy artifact \
             as a side effect"
        );
        // The click-interceptor's `save_invitation_to_storage` sits textually
        // earlier but runs inside a `use_effect`, i.e. after the render body,
        // so it is not a counterexample. Assert that specifically — that EVERY
        // save above the adopt call is inside an effect — rather than merely
        // that the string "use_effect" appears somewhere above, which is true
        // of almost any edit to this file and so proves nothing.
        let saves_above: Vec<usize> = app[..adopt_at]
            .match_indices("save_invitation_to_storage(&")
            .map(|(i, _)| i)
            .collect();
        for at in saves_above {
            let effect_at = app[..at]
                .rfind("use_effect(")
                .expect("a save above the adopt call must sit inside a use_effect");
            let closes = app[effect_at..at].matches("});").count();
            assert!(
                closes == 0,
                "app.rs has a save_invitation_to_storage at byte {at} that runs \
                 during the render body, BEFORE the legacy adopt hook. It would \
                 purge the legacy artifact before the hook can read it."
            );
        }

        let full = include_str!("receive_invitation_modal.rs");
        let src = full
            .split("mod tests {")
            .next()
            .expect("production code precedes `mod tests`");
        let body = src
            .split("fn adopt_and_purge_legacy_persisted_invitation_once")
            .nth(1)
            .expect("the startup hook must exist");
        let read_at = body
            .find("storage_get(INVITATION_STORAGE_KEY)")
            .expect("the hook must READ the legacy artifact before erasing it");
        let purge_at = body
            .find("purge_persisted_invitation()")
            .expect("the hook must erase the legacy artifact");
        assert!(
            read_at < purge_at,
            "the hook must adopt the stored invitation BEFORE purging it — \
             purging first destroys an in-flight join unread"
        );
    }

    /// The in-memory slot behaves like the storage it replaced for the only
    /// lifetime that now matters: within one page load.
    #[test]
    fn pending_invitation_round_trips_in_memory_and_clears() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitation = Invitation {
            room: owner_sk.verifying_key(),
            invitee_signing_key: invitee_sk.clone(),
            invitee: owner_invited_member(&owner_sk, invitee_sk.verifying_key()),
            room_secrets: vec![(0u32, [7u8; 32])],
        };

        clear_invitation_from_storage();
        assert!(
            load_invitation_from_storage().is_none(),
            "precondition: nothing held"
        );

        save_invitation_to_storage(&invitation);
        let recovered = load_invitation_from_storage().expect("held for the pending window");
        assert_eq!(
            recovered.invitee_signing_key.to_bytes(),
            invitee_sk.to_bytes(),
            "the full artifact is recoverable in-process — the accept path needs \
             the private key to complete the join"
        );
        assert_eq!(recovered.room_secrets, invitation.room_secrets);

        clear_invitation_from_storage();
        assert!(
            load_invitation_from_storage().is_none(),
            "dismiss/terminal-success drops the credential"
        );
    }

    /// Build an `AuthorizedMember` invited directly by the owner.
    fn owner_invited_member(owner_sk: &SigningKey, member_vk: VerifyingKey) -> AuthorizedMember {
        let owner_vk = owner_sk.verifying_key();
        let member = Member {
            owner_member_id: owner_vk.into(),
            invited_by: owner_vk.into(),
            member_vk,
        };
        AuthorizedMember::new(member, owner_sk)
    }

    #[test]
    fn vk_is_room_member_matches_owner_and_members() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let member_sk = SigningKey::generate(&mut rng);
        let stranger_sk = SigningKey::generate(&mut rng);
        let members = vec![owner_invited_member(&owner_sk, member_sk.verifying_key())];

        assert!(
            vk_is_room_member(&owner_vk, &members, &owner_vk),
            "owner counts as a member"
        );
        assert!(
            vk_is_room_member(&owner_vk, &members, &member_sk.verifying_key()),
            "listed member is a member"
        );
        assert!(
            !vk_is_room_member(&owner_vk, &members, &stranger_sk.verifying_key()),
            "unrelated key is not a member"
        );
    }

    #[test]
    fn reaccept_while_already_member_reports_already_member() {
        // The exact bug (freenet/river#365): the user is already in the room
        // under their existing per-room identity (`self_sk`). A NEW invitation
        // to the same room carries a freshly generated key that is not yet a
        // member. The old check looked only at the invitation key and so fell
        // through to a full second join. `membership_status` must instead see
        // the existing identity and report "already a member".
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        let self_sk = SigningKey::generate(&mut rng);
        let members = vec![owner_invited_member(&owner_sk, self_sk.verifying_key())];

        // Fresh invitation key — never yet a member.
        let fresh_invite_sk = SigningKey::generate(&mut rng);
        let invited_vk = fresh_invite_sk.verifying_key();

        let (current_key_is_member, invited_member_exists) = membership_status(
            &owner_vk,
            &members,
            Some(&self_sk.verifying_key()),
            &fresh_invite_sk.verifying_key(),
            &invited_vk,
        );

        assert!(
            current_key_is_member,
            "user already in the room (via self_sk) must be reported as already a member"
        );
        assert!(
            !invited_member_exists,
            "the fresh invitation key is not yet a member, so this is not a restore-access case"
        );
    }

    #[test]
    fn genuine_new_join_is_not_reported_as_member() {
        // The room exists locally but the user's existing identity is NOT a
        // member (e.g. a room they can see but have not joined). A fresh invite
        // must still flow to the normal new-join path.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        // Existing self_sk that is not in the (empty) member list.
        let self_sk = SigningKey::generate(&mut rng);
        let members: Vec<AuthorizedMember> = vec![];

        let fresh_invite_sk = SigningKey::generate(&mut rng);
        let invited_vk = fresh_invite_sk.verifying_key();

        let (current_key_is_member, invited_member_exists) = membership_status(
            &owner_vk,
            &members,
            Some(&self_sk.verifying_key()),
            &fresh_invite_sk.verifying_key(),
            &invited_vk,
        );

        assert!(
            !current_key_is_member,
            "a user who is not yet a member must not be treated as already joined"
        );
        assert!(!invited_member_exists);
    }

    #[test]
    fn restore_access_invitation_still_detected() {
        // An invitation whose invitee key already exists in the room (the user
        // lost their key and wants to restore access) must still report
        // `invited_member_exists`, and — because the local `self_sk` is some
        // unrelated/lost key not in the room — NOT `current_key_is_member`,
        // so the dispatcher routes to the restore-access branch.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        let existing_member_sk = SigningKey::generate(&mut rng);
        let members = vec![owner_invited_member(
            &owner_sk,
            existing_member_sk.verifying_key(),
        )];

        // The invitation re-invites that same existing member key, but the
        // user's currently-held key is a different (lost) one not in the room.
        let lost_self_sk = SigningKey::generate(&mut rng);
        let invitation_key_sk = SigningKey::generate(&mut rng);

        let (current_key_is_member, invited_member_exists) = membership_status(
            &owner_vk,
            &members,
            Some(&lost_self_sk.verifying_key()),
            &invitation_key_sk.verifying_key(),
            &existing_member_sk.verifying_key(),
        );

        assert!(
            !current_key_is_member,
            "the user's currently-held key is not in the room"
        );
        assert!(
            invited_member_exists,
            "the invitation's invitee key is an existing member → restore-access case"
        );
    }

    #[test]
    fn fingerprint_is_deterministic() {
        let a = invitation_fingerprint("invitation-code-xyz");
        let b = invitation_fingerprint("invitation-code-xyz");
        assert_eq!(a, b, "same input must hash to same fingerprint");
    }

    #[test]
    fn fingerprint_distinguishes_inputs() {
        let a = invitation_fingerprint("invitation-a");
        let b = invitation_fingerprint("invitation-b");
        assert_ne!(a, b);
    }

    #[test]
    fn fingerprint_is_compact_hex() {
        let fp = invitation_fingerprint("anything");
        assert_eq!(fp.len(), 32, "16 bytes hex-encoded = 32 chars");
        assert!(
            fp.chars().all(|c| c.is_ascii_hexdigit()),
            "fingerprint must be hex"
        );
    }

    #[test]
    fn append_dedups() {
        let list = vec!["a".to_string(), "b".to_string()];
        assert!(
            append_fingerprint(list, "a".to_string(), 64).is_none(),
            "duplicate should return None to skip the write"
        );
    }

    #[test]
    fn append_evicts_fifo_when_at_cap() {
        let list = vec!["1".to_string(), "2".to_string(), "3".to_string()];
        let result = append_fingerprint(list, "4".to_string(), 3).expect("change occurred");
        assert_eq!(
            result,
            vec!["2".to_string(), "3".to_string(), "4".to_string()],
            "oldest entry should be evicted to make room"
        );
    }

    #[test]
    fn append_evicts_multiple_when_above_cap() {
        // Simulates raising the cap or pre-existing oversized state
        let list: Vec<String> = (0..10).map(|i| i.to_string()).collect();
        let result = append_fingerprint(list, "new".to_string(), 3).expect("change occurred");
        assert_eq!(result.len(), 3);
        assert_eq!(result.last().unwrap(), "new");
        assert_eq!(result[0], "8");
    }

    #[test]
    fn append_evicts_at_actual_production_cap() {
        // Guards against off-by-one regressions in the eviction math at the
        // configured MAX_PROCESSED_INVITATIONS boundary.
        let mut list: Vec<String> = (0..MAX_PROCESSED_INVITATIONS)
            .map(|i| i.to_string())
            .collect();
        assert_eq!(list.len(), MAX_PROCESSED_INVITATIONS);
        list = append_fingerprint(list, "new".to_string(), MAX_PROCESSED_INVITATIONS)
            .expect("change occurred");
        assert_eq!(list.len(), MAX_PROCESSED_INVITATIONS);
        assert_eq!(list.last().unwrap(), "new");
        assert_eq!(list[0], "1", "oldest (\"0\") should have been evicted");
    }

    /// `Invitation::to_encoded_string` must round-trip byte-for-byte. The
    /// fingerprint dedup compares hashes of the canonical form, so two calls
    /// to `to_encoded_string` for the same `Invitation` (one at URL parse
    /// time, one at dismiss time) must produce the same bytes; otherwise
    /// `is_invitation_processed` will not recognize a previously-marked
    /// invitation across a page reload, defeating the fix.
    #[test]
    fn invitation_round_trip_is_byte_stable() {
        use ed25519_dalek::SigningKey;
        use rand::rngs::OsRng;
        use river_core::room_state::member::{AuthorizedMember, Member};

        let owner_sk = SigningKey::generate(&mut OsRng);
        let invitee_sk = SigningKey::generate(&mut OsRng);

        let member = Member {
            owner_member_id: owner_sk.verifying_key().into(),
            invited_by: owner_sk.verifying_key().into(),
            member_vk: invitee_sk.verifying_key(),
        };
        let authorized = AuthorizedMember::new(member, &owner_sk);

        let inv = Invitation {
            room: owner_sk.verifying_key(),
            invitee_signing_key: invitee_sk,
            invitee: authorized,
            room_secrets: Vec::new(),
        };

        let first = inv.to_encoded_string();
        let second = inv.to_encoded_string();
        assert_eq!(
            first, second,
            "to_encoded_string must be deterministic across calls"
        );

        // Round-trip: encode -> decode -> encode must produce the same bytes.
        let decoded = Invitation::from_encoded_string(&first)
            .expect("our own encoded form must decode cleanly");
        let re_encoded = decoded.to_encoded_string();
        assert_eq!(
            first, re_encoded,
            "encode->decode->encode must be byte-stable; otherwise the fingerprint dedup breaks across reloads"
        );

        // And the fingerprints must match too.
        assert_eq!(
            invitation_fingerprint(&first),
            invitation_fingerprint(&re_encoded),
            "fingerprints of round-tripped encodings must be equal"
        );
    }

    #[test]
    fn parse_hash_returns_empty_for_unrelated_hashes() {
        assert!(parse_processed_hash("").is_empty());
        assert!(parse_processed_hash("#").is_empty());
        assert!(parse_processed_hash("#some-other-anchor").is_empty());
        assert!(
            parse_processed_hash("#river-processed").is_empty(),
            "hash without '=' should not be misinterpreted as having entries"
        );
    }

    #[test]
    fn parse_hash_recovers_fingerprints() {
        let parsed = parse_processed_hash("#river-processed=abc,def,123");
        assert_eq!(parsed, vec!["abc", "def", "123"]);
    }

    #[test]
    fn parse_hash_filters_empty_entries() {
        // Defensive: trailing/double commas mustn't yield empty fingerprints.
        let parsed = parse_processed_hash("#river-processed=a,,b,");
        assert_eq!(parsed, vec!["a", "b"]);
    }

    #[test]
    fn build_hash_round_trips_through_parse() {
        let original: Vec<String> = vec!["fp1".into(), "fp2".into(), "fp3".into()];
        let hash = build_processed_hash(&original);
        assert!(hash.starts_with(PROCESSED_HASH_PREFIX));
        assert_eq!(parse_processed_hash(&hash), original);
    }

    #[test]
    fn build_hash_is_empty_for_empty_list() {
        assert_eq!(build_processed_hash(&[]), "");
    }

    #[test]
    fn cache_provides_read_after_write_consistency() {
        // Regression test for the lost-update race that would otherwise
        // happen if `read_processed_list` always re-read from
        // `window.location.hash`. The shell's `replaceState` does NOT fire
        // `hashchange`, so the iframe's own `location.hash` does not update
        // after a postMessage write. Without the in-memory cache, two
        // back-to-back marks would each see an empty list and the second
        // would clobber the first.
        PROCESSED_CACHE.with(|c| *c.borrow_mut() = None);

        write_processed_list(&["fp1".to_string()]);
        assert_eq!(
            read_processed_list(),
            vec!["fp1".to_string()],
            "second read must observe the first write"
        );

        // Simulate two consecutive marks: each builds on what the prior
        // call wrote, instead of overwriting it.
        mark_invitation_processed("invitation-A");
        mark_invitation_processed("invitation-B");
        let after = read_processed_list();
        assert_eq!(after.len(), 3, "all three writes must be present");
        assert_eq!(after[0], "fp1");
        assert!(after[1..].iter().all(|fp| fp.len() == 32));

        PROCESSED_CACHE.with(|c| *c.borrow_mut() = None);
    }

    // ---- #218: auto-resume subscription on reload mid-invitation-flow ----

    #[test]
    fn recovered_invitation_with_nickname_resumes() {
        // The user clicked Accept (nickname saved) and reloaded before the
        // room arrived. Even though `accept_invitation` already marked the
        // invitation processed, we must RESUME (not Discard) — otherwise the
        // user is dropped with no "Subscribing…" feedback, which is exactly
        // the bug #218 fixes.
        let action = decide_recovered_invitation(
            Some("Alice".to_string()),
            /* already_processed */ true,
        );
        assert_eq!(
            action,
            RecoveredInvitationAction::Resume {
                nickname: "Alice".to_string()
            },
            "saved nickname must take precedence over the processed flag"
        );
    }

    #[test]
    fn recovered_invitation_with_nickname_resumes_even_when_not_processed() {
        // Defensive: a nickname present but processed-flag somehow absent
        // (e.g. the top-level hash was lost) must still resume, never prompt.
        let action = decide_recovered_invitation(Some("Bob".to_string()), false);
        assert_eq!(
            action,
            RecoveredInvitationAction::Resume {
                nickname: "Bob".to_string()
            }
        );
    }

    #[test]
    fn recovered_invitation_processed_without_nickname_discards() {
        // No nickname → the user accepted-then-left or dismissed in a prior
        // session; there is no in-flight join to resume. Discard.
        let action = decide_recovered_invitation(None, true);
        assert_eq!(action, RecoveredInvitationAction::Discard);
    }

    #[test]
    fn recovered_invitation_not_processed_without_nickname_prompts() {
        // The user reloaded before deciding: no nickname, not yet acted on.
        // Re-open the modal at the nickname prompt (pre-#218 behaviour).
        let action = decide_recovered_invitation(None, false);
        assert_eq!(action, RecoveredInvitationAction::Prompt);
    }

    #[test]
    fn nickname_binding_matches_only_its_own_invitation() {
        // Regression for the Codex-review P2: a nickname saved for invitation A
        // must NOT be applied to a different invitation B that overwrote the
        // invitation key. The binding stores fp(A); recovering B compares
        // against fp(B) and rejects.
        let inv_a = "encoded-invitation-A";
        let inv_b = "encoded-invitation-B";
        let stored_fp_for_a = invitation_fingerprint(inv_a);

        assert!(
            nickname_belongs_to_invitation(&stored_fp_for_a, inv_a),
            "nickname saved for A must match A"
        );
        assert!(
            !nickname_belongs_to_invitation(&stored_fp_for_a, inv_b),
            "nickname saved for A must NOT match a different invitation B"
        );
    }

    #[test]
    fn resume_fires_at_most_once_across_many_renders() {
        // Regression for the Codex-review P1: the recovery block runs in the
        // `App` body on EVERY render, and the persisted nickname stays until
        // the join completes. Without the one-shot guard, each render would
        // re-fire the resume (re-send AcceptInvitation, reset PENDING_INVITES),
        // looping. Simulate many renders and assert the side effect fires once.
        let fired = std::cell::Cell::new(false);
        let mut side_effects = 0;
        for _ in 0..100 {
            // Each iteration is a render where the Resume action is selected.
            assert_eq!(
                decide_recovered_invitation(Some("Alice".to_string()), true),
                RecoveredInvitationAction::Resume {
                    nickname: "Alice".to_string()
                }
            );
            if take_resume_once(&fired) {
                side_effects += 1;
            }
        }
        assert_eq!(
            side_effects, 1,
            "auto-resume must fire exactly once across many renders"
        );
    }

    #[test]
    fn hash_payload_at_cap_fits_under_url_limit() {
        // Sanity-check the URL budget: 32 fingerprints (16 bytes hex = 32
        // chars each) plus separators plus the prefix must stay well under
        // the 8192-byte slice the shell-bridge applies to incoming hashes.
        let list: Vec<String> = (0..MAX_PROCESSED_INVITATIONS)
            .map(|i| format!("{:032x}", i))
            .collect();
        let hash = build_processed_hash(&list);
        assert!(
            hash.len() < 4096,
            "hash should stay compact: {}",
            hash.len()
        );
        assert!(hash.len() > PROCESSED_HASH_PREFIX.len());
    }

    // ---- invite-gravestone fix: mark on terminal success, not on accept ----
    //
    // The fix moves `mark_invitation_processed` out of `accept_invitation`
    // (up front) and into `render_subscribed_state` (terminal success).
    // `dismiss_invitation_persistently` still marks on any dismiss. The
    // processed-set lives in the durable, iframe-safe top-level URL hash and is
    // host-testable via `PROCESSED_CACHE`, so we drive it directly to assert
    // the four required outcomes. The actual call-site relocation is pinned by
    // the two source-grep tests below (the rsx-returning render fns can't run
    // without a Dioxus runtime).

    /// (a) Accepted but the join never completed → the invitation was NEVER
    /// marked processed, so the gate re-surfaces it and the user can retry.
    /// This is the bug the fix repairs (the old code marked it up front, which
    /// permanently suppressed it on reload in the sandboxed iframe).
    #[test]
    fn accepted_but_incomplete_join_is_not_suppressed() {
        PROCESSED_CACHE.with(|c| *c.borrow_mut() = Some(Vec::new()));
        // accept_invitation no longer marks; render_subscribed_state never ran.
        assert!(
            !is_invitation_processed("invitation-incomplete"),
            "an accepted-but-incomplete join must remain retryable on reload"
        );
        PROCESSED_CACHE.with(|c| *c.borrow_mut() = None);
    }

    /// (b) Accepted and the join COMPLETED → `render_subscribed_state` marks it
    /// processed, so a reload (URL still carries `?invitation=...`, which the
    /// iframe can't strip) is suppressed synchronously without re-prompting for
    /// a nickname (#215 / #216). We exercise the mark the success path makes.
    #[test]
    fn successful_join_suppresses_on_reload() {
        PROCESSED_CACHE.with(|c| *c.borrow_mut() = Some(Vec::new()));
        // The load-bearing op render_subscribed_state performs at success:
        mark_invitation_processed("invitation-joined");
        assert!(
            is_invitation_processed("invitation-joined"),
            "a successfully joined invite must be suppressed on reload (#215/#216)"
        );
        PROCESSED_CACHE.with(|c| *c.borrow_mut() = None);
    }

    /// (c) Declined / Cancelled / Closed → `dismiss_invitation_persistently`
    /// marks it processed → suppressed on reload (#279).
    #[test]
    fn dismissed_invite_suppresses_on_reload() {
        PROCESSED_CACHE.with(|c| *c.borrow_mut() = Some(Vec::new()));
        // The load-bearing op dismiss_invitation_persistently performs:
        mark_invitation_processed("invitation-declined");
        assert!(
            is_invitation_processed("invitation-declined"),
            "a dismissed invite must be suppressed on reload (#279)"
        );
        PROCESSED_CACHE.with(|c| *c.borrow_mut() = None);
    }

    /// (d) Accepted, joined, then LEFT → the success mark was written before
    /// the user left, and leaving never clears it, so the invite stays
    /// suppressed on reload (#279). Leaving a room does NOT touch the
    /// processed-set, so the already-present success mark is what suppresses.
    #[test]
    fn accepted_then_left_stays_suppressed_on_reload() {
        PROCESSED_CACHE.with(|c| *c.borrow_mut() = Some(Vec::new()));
        // Success path marked it when the join completed:
        mark_invitation_processed("invitation-left");
        // ... user later leaves the room (leave_room touches ROOMS only, NOT
        // the processed-set), so the mark survives:
        assert!(
            is_invitation_processed("invitation-left"),
            "an accepted-then-left room must stay suppressed on reload (#279)"
        );
        PROCESSED_CACHE.with(|c| *c.borrow_mut() = None);
    }

    /// Source-grep pin: `accept_invitation` must NOT mark the invitation
    /// processed (that was the gravestone). A future refactor that re-adds the
    /// up-front mark would reintroduce the bug and must update this test.
    #[test]
    fn accept_invitation_does_not_mark_processed_up_front() {
        let src = include_str!("receive_invitation_modal.rs");
        let accept_fn = src
            .split_once("pub(crate) fn accept_invitation(")
            .expect("accept_invitation must exist")
            .1;
        // Bound the search to the function body (up to the next top-level fn /
        // test module). The body ends before `#[cfg(test)]`.
        let accept_body = accept_fn
            .split_once("#[cfg(test)]")
            .map(|(body, _)| body)
            .unwrap_or(accept_fn);
        assert!(
            !accept_body.contains("mark_invitation_processed("),
            "accept_invitation must NOT call mark_invitation_processed — marking \
             on accept is the gravestone that suppresses a failed join forever \
             in the sandboxed iframe. Mark on terminal success instead."
        );
    }

    /// Source-grep pin: `accept_invitation` must guard against re-accepting an
    /// invite to a room the user is already in, BEFORE it creates the pending
    /// join. The #218 auto-resume calls `accept_invitation` directly, bypassing
    /// the modal's `check_membership_status` routing, so without this early-bail
    /// it would add a duplicate membership and clobber `self_sk`
    /// (freenet/river#365). A refactor that drops the guard or moves it after
    /// the `PENDING_INVITES` insert would re-regress #365 for the auto-resume
    /// path. (The pure decision is covered by
    /// `reaccept_while_already_member_reports_already_member`; this pins that
    /// the accept path actually USES it, since the guard reads the `ROOMS`
    /// signal and can't run under a host unit test.)
    #[test]
    fn accept_invitation_guards_against_reaccept_before_join() {
        let src = include_str!("receive_invitation_modal.rs");
        let accept_fn = src
            .split_once("pub(crate) fn accept_invitation(")
            .expect("accept_invitation must exist")
            .1;
        let accept_body = accept_fn
            .split_once("#[cfg(test)]")
            .map(|(body, _)| body)
            .unwrap_or(accept_fn);

        let guard_at = accept_body.find("vk_is_room_member(").expect(
            "accept_invitation must call vk_is_room_member to detect an existing \
             membership (freenet/river#365)",
        );
        let join_at = accept_body
            .find("PENDING_INVITES.with_mut(")
            .expect("accept_invitation must create the pending join via PENDING_INVITES");
        assert!(
            guard_at < join_at,
            "the already-member guard must run BEFORE the pending-join insert so \
             a re-accept early-bails instead of creating a duplicate membership \
             (freenet/river#365)."
        );
        assert!(
            accept_body[..join_at].contains("return;"),
            "the already-member guard must early-`return` before the join \
             (freenet/river#365)."
        );
    }

    /// Source-grep pin: the terminal-success render (`render_subscribed_state`)
    /// MUST mark the invitation processed, so a successful join is suppressed
    /// on reload (#215/#216) and the accepted-then-left case stays suppressed
    /// (#279). This is the relocation target for the mark removed from
    /// `accept_invitation`.
    #[test]
    fn render_subscribed_state_marks_processed() {
        let src = include_str!("receive_invitation_modal.rs");
        let sub_fn = src
            .split_once("fn render_subscribed_state(")
            .expect("render_subscribed_state must exist")
            .1;
        // Body ends at the start of the next fn.
        let sub_body = sub_fn
            .split_once("\nfn ")
            .map(|(body, _)| body)
            .unwrap_or(sub_fn);
        assert!(
            sub_body.contains("mark_invitation_processed(&inv.to_encoded_string())"),
            "render_subscribed_state must mark the invitation processed at \
             terminal success (the relocation target of the gravestone fix)."
        );
    }
}
