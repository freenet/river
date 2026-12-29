//! What the invitation dialog says about the room it offers: the room's name,
//! who invited the user and how many members it has.
//!
//! An invitation carries the room owner's key, which fixes the room contract,
//! so the dialog can ask the network for the room before the user accepts. It
//! uses the same lookup a `?room=` link does ([`crate::public_room`]): one
//! plain GET, not subscribed, answered through the ordinary `GetResponse` /
//! `NotFound` handlers, which offer the answer here ([`deliver_state`],
//! [`deliver_not_found`]) as well as to the read-only viewer. Like a `?room=`
//! lookup, the GET leaves a Tier-0 copy on the node and routes interest to it.
//!
//! # What this never does
//!
//! * It does not delay or gate Accept. The dialog shows a plain fallback
//!   while the lookup runs, fails or cannot read the room, and joining works
//!   the same in every case.
//! * It does not call a slow lookup a failed one. A node that has just
//!   started can take a minute or more to reach the room (#1265's journey:
//!   about 90 s), so the dialog says it is still fetching, asks again on a
//!   schedule, and says the fetch failed only after [`LOOKUP_TIMEOUT`] or a
//!   `NotFound` once every scheduled ask has gone out. A failed fetch offers
//!   a retry.
//! * It keeps only three derived values (name, inviter, member count). The
//!   room state itself is dropped, so nothing here can leak into `ROOMS`.
//! * It never sends or claims anything once the user has accepted: from then
//!   on the room is in `PENDING_INVITES`, so the join's own GET response goes
//!   to the join.
//! * In a private room it reads names only with the secrets the invitation
//!   itself carries. Without them the dialog shows the fallback.
//! * It names the inviter only when the invitation's signature verifies
//!   against that inviter's key in the fetched room. A forged `invited_by`
//!   shows the room without an inviter.

use crate::components::members::Invitation;
use crate::public_room::{ours_state, OursState};
use crate::util::display_name::{sanitize_display_name, UNNAMED};
use crate::util::name_collision::{member_id_text, room_names, tagged, MIN_TAG_LEN};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::ContractInstanceId;
use river_core::room_state::member::{AuthorizedMember, MemberId};
use river_core::room_state::member_info::PLACEHOLDER_NICKNAME;
use river_core::room_state::ChatRoomStateV1;
use std::collections::HashMap;
use std::sync::Mutex;

/// How long a lookup may go unanswered before the dialog gives up on it and
/// shows [`FAILED_TEXT`]. A late answer still replaces that. A fresh node
/// named the room after about 90 s in a first-run walkthrough, so this leaves
/// room beyond that.
#[cfg_attr(feature = "no-sync", allow(dead_code))]
const LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// When, counted from the start of a lookup, a lookup with no answer sends
/// one more GET. Spaced out because a fresh node's answer is slow, not lost:
/// a GET it could not route yet may route a few seconds later.
#[cfg_attr(feature = "no-sync", allow(dead_code))]
const RETRY_AT_SECS: [u64; 4] = [7, 25, 50, 80];

/// When, counted from the start of a lookup, a lookup still waiting says so
/// ([`SLOW_TEXT`]).
#[cfg_attr(feature = "no-sync", allow(dead_code))]
const SLOW_AFTER_SECS: u64 = 15;

/// Scheduled asks a new lookup has left. A `NotFound` or node error while any
/// remain is not final: the next ask may find the room. The no-sync build has
/// no timer to send them, so it has none.
const INITIAL_RETRIES: usize = if cfg!(feature = "no-sync") {
    0
} else {
    RETRY_AT_SECS.len()
};

/// The longest inviter name shown in the title, in characters.
const INVITER_NAME_MAX_CHARS: usize = 24;

/// Shown while the lookup runs.
pub const LOADING_TEXT: &str = "Fetching room details from the network\u{2026}";

/// Shown while the lookup runs past [`SLOW_AFTER_SECS`].
pub const SLOW_TEXT: &str = "Still fetching. A new node can take a minute or two.";

/// Shown when the fetch failed: no answer within [`LOOKUP_TIMEOUT`], or the
/// network or node said no once every scheduled ask had gone out. The dialog
/// offers [`RETRY_LABEL`] beside it.
pub const FAILED_TEXT: &str = "Couldn't fetch room details. You can still accept.";

/// The retry button shown with [`FAILED_TEXT`].
pub const RETRY_LABEL: &str = "Try again";

/// Shown when the room was fetched but cannot be named: a private room the
/// invitation carries no usable secret for, or a state that does not parse.
pub const UNAVAILABLE_TEXT: &str = "Room details unavailable. You can still accept.";

/// The title while there is nothing to name.
pub const FALLBACK_TITLE: &str = "You have been invited to a room.";

/// Said under the title in every state.
pub const VISIBILITY_NOTE: &str = "Your name will be visible to all members of this room.";

/// Label for the room's short ID, in the invitation dialog and Room Details.
pub const ROOM_ID_LABEL: &str = "Room ID:";

/// What the lookup has learned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preview {
    Loading,
    /// Still loading, past [`SLOW_AFTER_SECS`]. Only the timer (and, in the
    /// no-sync wasm build, a test hook) makes it.
    #[cfg_attr(feature = "no-sync", allow(dead_code))]
    Slow,
    Ready(Details),
    /// The fetch failed (see [`FAILED_TEXT`]); the user may retry.
    Failed,
    /// The room was fetched but cannot be named (see [`UNAVAILABLE_TEXT`]).
    Unavailable,
}

impl Preview {
    /// Whether the lookup is still waiting for an answer.
    pub fn is_waiting(&self) -> bool {
        matches!(self, Preview::Loading | Preview::Slow)
    }
}

/// What the dialog names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Details {
    pub room_name: String,
    /// The inviter's nickname (or a tagged placeholder when it is unknown),
    /// only when the invitation verifies against the inviter's key.
    pub inviter: Option<String>,
    pub member_count: usize,
}

/// Which invitation a lookup is for: a new invitation to the same room (a
/// different inviter or invitee) is a different lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InviteKey {
    owner: VerifyingKey,
    invited_by: MemberId,
    invitee: VerifyingKey,
}

impl InviteKey {
    pub fn of(inv: &Invitation) -> Self {
        InviteKey {
            owner: inv.room,
            invited_by: inv.invitee.member.invited_by,
            invitee: inv.invitee.member.member_vk,
        }
    }
}

/// `text` cut to `max` characters, with an ellipsis when cut.
fn clamp_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// The title: names the inviter, the room and its size once known, and is a
/// plain sentence otherwise. The count never splits from its number. Pure, so
/// it is unit-tested.
pub fn title_text(preview: &Preview) -> String {
    match preview {
        Preview::Ready(d) => {
            let count = crate::components::viewed_room::member_count_label(d.member_count)
                .replace(' ', "\u{a0}");
            match &d.inviter {
                Some(inviter) => format!(
                    "{} invited you to {} ({count})",
                    clamp_chars(inviter, INVITER_NAME_MAX_CHARS),
                    d.room_name
                ),
                None => format!("You have been invited to {} ({count})", d.room_name),
            }
        }
        Preview::Loading | Preview::Slow | Preview::Failed | Preview::Unavailable => {
            FALLBACK_TITLE.to_string()
        }
    }
}

/// The line under the title: empty once the room is named.
pub fn detail_text(preview: &Preview) -> &'static str {
    match preview {
        Preview::Loading => LOADING_TEXT,
        Preview::Slow => SLOW_TEXT,
        Preview::Failed => FAILED_TEXT,
        Preview::Unavailable => UNAVAILABLE_TEXT,
        Preview::Ready(_) => "",
    }
}

/// How the inviter is shown: their nickname, with the short member-ID tag the
/// app uses for duplicate names when another member shares it; with no
/// nickname known, a placeholder carrying that tag, so two unnamed inviters
/// still read differently.
pub fn inviter_label(name: Option<&str>, id: MemberId, collision_tag: Option<&str>) -> String {
    match name {
        Some(name) => tagged(name, collision_tag),
        None => {
            let full = member_id_text(id.0 .0);
            let tag: String = full.chars().take(MIN_TAG_LEN).collect();
            tagged(PLACEHOLDER_NICKNAME, Some(&tag))
        }
    }
}

/// The inviter, if the invitation proves it: the owner when `invited_by` is
/// the owner's id, else the member with that id, and the invitation's
/// signature must verify against that key. A forged `invited_by`, or an
/// inviter the room does not list, gives `None`.
pub fn verified_inviter(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    invitee: &AuthorizedMember,
) -> Option<MemberId> {
    let inviter = invitee.member.invited_by;
    let inviter_vk = if inviter == MemberId::from(owner_vk) {
        *owner_vk
    } else {
        state
            .members
            .members
            .iter()
            .find(|m| m.member.id() == inviter)?
            .member
            .member_vk
    };
    invitee.verify_signature(&inviter_vk).ok()?;
    Some(inviter)
}

/// The room's details from its state, or `None` when the room cannot be named
/// with the secrets held (a private room the invitation carries no usable
/// secret for, or a name that is empty once sanitised).
pub fn details_from_state(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    invitee: &AuthorizedMember,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<Details> {
    let raw = crate::util::ecies::unseal_bytes_with_secrets(
        &state.configuration.configuration.display.name,
        secrets,
    )
    .ok()?;
    let room_name = sanitize_display_name(&String::from_utf8_lossy(&raw));
    if room_name.is_empty() || room_name == UNNAMED {
        return None;
    }
    let inviter = verified_inviter(state, owner_vk, invitee).map(|inviter| {
        let names = room_names(state, owner_vk, secrets);
        let name = names
            .names()
            .find(|(id, _)| *id == inviter)
            .and_then(|(_, name)| name.map(str::to_string));
        inviter_label(name.as_deref(), inviter, names.tags().get(inviter))
    });
    Some(Details {
        room_name,
        inviter,
        // The owner and everyone on the members list, as the room view counts.
        member_count: 1 + state.members.members.len(),
    })
}

/// The preview being shown, with the invitation it is about.
pub static INVITE_PREVIEW: GlobalSignal<Option<(InviteKey, Preview)>> = Global::new(|| None);

/// What the response handlers need, kept out of any signal so they can read it
/// from any context.
struct Active {
    key: InviteKey,
    id: ContractInstanceId,
    invitee: AuthorizedMember,
    secrets: HashMap<u32, [u8; 32]>,
    requested: bool,
    /// Whether the last pass saw the socket connected (to tell a reconnect).
    was_connected: bool,
    preview: Preview,
    /// Bumped by each lookup, so a timer left from an earlier one stops.
    generation: u64,
    /// Scheduled asks not yet reached (see [`INITIAL_RETRIES`]).
    retries_left: usize,
    /// GETs sent for this lookup that no `NotFound` or error has answered yet.
    unanswered: usize,
}

static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn lock() -> std::sync::MutexGuard<'static, Option<Active>> {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_active<R>(f: impl FnOnce(&mut Active) -> R) -> Option<R> {
    lock().as_mut().map(f)
}

fn next_generation() -> u64 {
    GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// The preview for the dialog's invitation. Never blocks the dialog: a signal
/// that is busy reads as `Loading` and the render is asked for again.
pub fn preview_for(inv: &Invitation) -> Preview {
    match INVITE_PREVIEW.try_read() {
        Ok(p) => match p.as_ref() {
            Some((key, preview)) if *key == InviteKey::of(inv) => preview.clone(),
            _ => Preview::Loading,
        },
        Err(_) => {
            crate::util::name_collision::render_again_after_busy_read();
            Preview::Loading
        }
    }
}

/// Record a new preview in the mirror. `false` if the lookup is gone.
fn update_mirror(key: InviteKey, preview: &Preview) -> bool {
    with_active(|a| {
        if a.key == key {
            a.preview = preview.clone();
            true
        } else {
            false
        }
    }) == Some(true)
}

/// Show `preview`: the mirror at once, the signal in a deferred write.
fn publish(key: InviteKey, preview: Preview) {
    crate::util::defer(move || {
        let still_active = lock().as_ref().is_some_and(|a| a.key == key);
        if still_active {
            *INVITE_PREVIEW.write() = Some((key, preview));
        }
    });
}

fn set_preview(key: InviteKey, preview: Preview) {
    if update_mirror(key, &preview) {
        publish(key, preview);
    }
}

/// Start tracking `inv` unless it is already the lookup: a new invitation
/// (new room, inviter or invitee) replaces the lookup, refreshing the inviter
/// and secrets. `Some(generation)` if one was started.
fn install_if_new(inv: &Invitation) -> Option<u64> {
    let key = InviteKey::of(inv);
    let mut guard = lock();
    if guard.as_ref().is_some_and(|a| a.key == key) {
        return None;
    }
    let generation = next_generation();
    *guard = Some(Active {
        key,
        id: *crate::util::owner_vk_to_contract_key(&inv.room).id(),
        invitee: inv.invitee.clone(),
        secrets: inv.room_secrets.iter().copied().collect(),
        requested: false,
        was_connected: false,
        preview: Preview::Loading,
        generation,
        retries_left: INITIAL_RETRIES,
        unanswered: 0,
    });
    Some(generation)
}

/// What one pass of [`ensure`] does.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Idle,
    /// A signal was contended: look again shortly.
    WaitBusy,
    /// The user holds (or is joining) this room: name it from what they hold,
    /// or give up, but never send a GET whose answer the join would take.
    FromRooms,
    /// Send the GET, with a fresh wait: the first ask, or a reconnect (the
    /// node has lost the earlier request).
    Send,
}

/// One pass's step plus the `was_connected` and `requested` flags to keep.
/// A pass that has to wait for a busy read keeps the old `was_connected`, so
/// the retried pass still sees a reconnect that arrived during the wait.
fn pass(
    requested: bool,
    was_connected: bool,
    connected: bool,
    ours: OursState,
    preview: &Preview,
) -> (Plan, bool, bool) {
    let just_connected = connected && !was_connected;
    let step = plan(requested, just_connected, connected, ours, preview);
    let was_connected = if step == Plan::WaitBusy {
        was_connected
    } else {
        connected
    };
    let requested = requested || matches!(step, Plan::Send);
    (step, was_connected, requested)
}

/// Decide a pass. Pure, so every case is unit-tested.
fn plan(
    requested: bool,
    just_connected: bool,
    connected: bool,
    ours: OursState,
    preview: &Preview,
) -> Plan {
    match ours {
        OursState::Busy => Plan::WaitBusy,
        OursState::Yes if preview.is_waiting() => Plan::FromRooms,
        OursState::Yes => Plan::Idle,
        OursState::No if !connected || matches!(preview, Preview::Ready(_)) => Plan::Idle,
        OursState::No if !requested => Plan::Send,
        OursState::No if just_connected => Plan::Send,
        OursState::No => Plan::Idle,
    }
}

/// Whether the one retry may go out: still waiting, asked once, connected,
/// and the user has not started joining (a GET after Accept would be taken
/// as the join's own answer).
#[cfg_attr(feature = "no-sync", allow(dead_code))]
fn retry_allowed(loading: bool, requested: bool, connected: bool, ours: OursState) -> bool {
    loading && requested && connected && ours == OursState::No
}

fn is_connected() -> bool {
    use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
    crate::components::app::SYNC_STATUS
        .try_read()
        .is_ok_and(|s| matches!(&*s, SynchronizerStatus::Connected))
}

/// Run one pass for `inv`. Called from an effect each time the invitation, the
/// connection or the user's rooms change, so it only acts on what is new.
pub fn ensure(inv: &Invitation, connected: bool) {
    if let Some(generation) = install_if_new(inv) {
        let key = InviteKey::of(inv);
        publish(key, Preview::Loading);
        start_timer(key, generation);
    }
    let key = InviteKey::of(inv);
    let owner_vk = inv.room;
    let id = *crate::util::owner_vk_to_contract_key(&owner_vk).id();
    let ours = ours_state(&owner_vk, &id);
    let step = with_active(|a| {
        let (step, was_connected, requested) =
            pass(a.requested, a.was_connected, connected, ours, &a.preview);
        a.was_connected = was_connected;
        a.requested = requested;
        step
    });
    match step {
        None | Some(Plan::Idle) => {}
        Some(Plan::WaitBusy) => crate::util::signal_guard::schedule_nudge(),
        Some(Plan::FromRooms) => name_from_rooms(inv, key),
        Some(Plan::Send) => {
            // The wait and the schedule count from the GET, not from when the
            // dialog opened: a dialog opened offline, or one that already gave
            // up, gets its full wait once the GET can actually go out.
            let generation = next_generation();
            with_active(|a| {
                a.generation = generation;
                a.retries_left = INITIAL_RETRIES;
                a.unanswered = 1;
            });
            set_preview(key, Preview::Loading);
            start_timer(key, generation);
            crate::public_room::send_lookup_get(owner_vk);
        }
    }
}

/// A room the user holds: name it from their copy, else show the fallback.
fn name_from_rooms(inv: &Invitation, key: InviteKey) {
    let Ok(rooms) = crate::components::app::ROOMS.try_read() else {
        crate::util::signal_guard::schedule_nudge();
        return;
    };
    let preview = rooms
        .map
        .get(&inv.room)
        .filter(|room| !room.has_placeholder_state())
        .and_then(|room| {
            let mut secrets: HashMap<u32, [u8; 32]> = inv.room_secrets.iter().copied().collect();
            secrets.extend(room.secrets.iter().map(|(v, s)| (*v, *s)));
            details_from_state(&room.room_state, &inv.room, &inv.invitee, &secrets)
        })
        .map_or(Preview::Unavailable, Preview::Ready);
    drop(rooms);
    set_preview(key, preview);
}

/// One step of a lookup's schedule.
#[cfg_attr(feature = "no-sync", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Send one more GET if nothing has answered and it is still safe.
    Retry,
    /// Say the lookup is taking a while.
    Slow,
    /// Give up: the fetch failed.
    Expire,
}

/// The schedule, as (seconds from the lookup's start, step), in order.
#[cfg_attr(feature = "no-sync", allow(dead_code))]
fn schedule() -> Vec<(u64, Step)> {
    let mut steps: Vec<(u64, Step)> = RETRY_AT_SECS.iter().map(|s| (*s, Step::Retry)).collect();
    steps.push((SLOW_AFTER_SECS, Step::Slow));
    steps.push((LOOKUP_TIMEOUT.as_secs(), Step::Expire));
    steps.sort_by_key(|(at, _)| *at);
    steps
}

/// Run the lookup's [`schedule`]: more GETs at [`RETRY_AT_SECS`] while
/// nothing has answered and it is still safe, [`SLOW_TEXT`] at
/// [`SLOW_AFTER_SECS`], and [`FAILED_TEXT`] at [`LOOKUP_TIMEOUT`]. Started with
/// the lookup, whether or not the GET could be sent yet, so an offline dialog
/// does not say "Fetching" forever. Stops as soon as the lookup has an answer
/// or is replaced. The no-sync build has no network: its tests answer through
/// [`deliver_state`] and end through the test hook.
#[cfg(not(feature = "no-sync"))]
fn start_timer(key: InviteKey, generation: u64) {
    crate::util::safe_spawn_local(async move {
        let mut elapsed = 0;
        for (at, step) in schedule() {
            crate::util::sleep(std::time::Duration::from_secs(at - elapsed)).await;
            elapsed = at;
            if !is_loading(&key, generation) {
                return;
            }
            match step {
                Step::Retry => {
                    let state = with_active(|a| (a.requested, a.id));
                    let sent = state.is_some_and(|(requested, id)| {
                        retry_allowed(true, requested, is_connected(), ours_state(&key.owner, &id))
                    });
                    with_active(|a| {
                        a.retries_left = a.retries_left.saturating_sub(1);
                        if sent {
                            a.unanswered += 1;
                        }
                    });
                    if sent {
                        crate::public_room::send_lookup_get(key.owner);
                    }
                }
                Step::Slow => {
                    let still_loading = with_active(|a| {
                        a.key == key && a.generation == generation && a.preview == Preview::Loading
                    }) == Some(true);
                    if still_loading {
                        set_preview(key, Preview::Slow);
                    }
                }
                Step::Expire => {
                    expire_if_loading(&key, generation);
                }
            }
        }
    });
}

#[cfg(feature = "no-sync")]
fn start_timer(_key: InviteKey, _generation: u64) {}

fn is_loading(key: &InviteKey, generation: u64) -> bool {
    with_active(|a| a.key == *key && a.generation == generation && a.preview.is_waiting())
        .unwrap_or(false)
}

/// Give up on a lookup still waiting, in the mirror. `true` if it was waiting.
fn expire_mirror(key: &InviteKey, generation: u64) -> bool {
    is_loading(key, generation) && update_mirror(*key, &Preview::Failed)
}

/// Give up on a lookup still waiting: the dialog then shows [`FAILED_TEXT`].
/// `true` if it was still waiting.
pub fn expire_if_loading(key: &InviteKey, generation: u64) -> bool {
    let waiting = expire_mirror(key, generation);
    if waiting {
        publish(*key, Preview::Failed);
    }
    waiting
}

/// The user asked to try a failed lookup again: start it over (a fresh wait
/// and schedule) and send the GET now if it is safe. Only a lookup that
/// failed is restarted; one still waiting or answered is left alone. Offline,
/// the GET goes out when the dialog's effect sees the connection return, as
/// for a new lookup.
pub fn retry(inv: &Invitation) {
    let key = InviteKey::of(inv);
    let generation = next_generation();
    if restart_failed_mirror(key, generation) {
        let connected = is_connected() || cfg!(feature = "no-sync");
        publish(key, Preview::Loading);
        // The wait for an offline retry. A GET sent now (by `ensure`, or by
        // the effect on reconnect) starts its own and stops this one.
        start_timer(key, generation);
        ensure(inv, connected);
        // A contended read of the connection above reads as offline; the
        // dialog's effect then sends the GET on its next pass.
        crate::util::signal_guard::schedule_nudge();
    }
}

/// [`retry`]'s step in the mirror: a failed lookup for `key` starts over as
/// `generation`, not yet asked. `true` if it was failed.
fn restart_failed_mirror(key: InviteKey, generation: u64) -> bool {
    with_active(|a| {
        let failed = a.key == key && a.preview == Preview::Failed;
        if failed {
            a.generation = generation;
            a.requested = false;
            a.retries_left = INITIAL_RETRIES;
            a.unanswered = 0;
            a.preview = Preview::Loading;
        }
        failed
    }) == Some(true)
}

/// Record a `NotFound` or node error for the lookup; `true` if it ends the
/// lookup. Only a waiting lookup can fail (a fetched one keeps what it has),
/// and only once no scheduled ask remains and this answers the last GET
/// still out: until then a later ask may still find the room.
fn record_failure(a: &mut Active) -> bool {
    if !a.preview.is_waiting() {
        return false;
    }
    a.unanswered = a.unanswered.saturating_sub(1);
    a.retries_left == 0 && a.unanswered == 0
}

/// Test hook support: give up on the current lookup now.
#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
pub fn expire_current_for_test() -> bool {
    let current = with_active(|a| (a.key, a.generation));
    current.is_some_and(|(key, generation)| expire_if_loading(&key, generation))
}

/// Test hook support: the current lookup reaches [`SLOW_AFTER_SECS`] now, as
/// the timer would make it. `true` if it was still at its first wait.
#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
pub fn slow_current_for_test() -> bool {
    let current = with_active(|a| (a.key, a.preview == Preview::Loading));
    match current {
        Some((key, true)) => {
            set_preview(key, Preview::Slow);
            true
        }
        _ => false,
    }
}

/// The dialog closed or moved to another invitation: forget the lookup.
pub fn end() {
    let had = lock().take().is_some();
    if had {
        crate::util::defer(|| {
            *INVITE_PREVIEW.write() = None;
        });
    }
}

/// What a claimed answer needs.
type Waiting = (InviteKey, AuthorizedMember, HashMap<u32, [u8; 32]>);

/// The lookup this answer belongs to, if it is the dialog's: asked for, for
/// this contract, still without a good answer, and not a room the user is in
/// or joining.
fn claimed_by(id: &ContractInstanceId) -> Option<Waiting> {
    let waiting = waiting_lookup(id)?;
    (!crate::public_room::is_ours(&waiting.0.owner, id)).then_some(waiting)
}

/// The lookup waiting for an answer about `id`: asked for, for this contract,
/// and still without a good answer. Split from [`claimed_by`] so it is tested
/// without the signals. It only reads, so the same answer can be offered to
/// the read-only viewer as well.
fn waiting_lookup(id: &ContractInstanceId) -> Option<Waiting> {
    let guard = lock();
    let a = guard.as_ref()?;
    (a.id == *id && a.requested && !matches!(a.preview, Preview::Ready(_)))
        .then(|| (a.key, a.invitee.clone(), a.secrets.clone()))
}

/// Offer a GET response. `true` if the dialog's lookup took it. The caller
/// must still offer it to the read-only viewer (which may be showing the same
/// room), and stop only after both have been asked.
pub fn deliver_state(id: &ContractInstanceId, bytes: &[u8]) -> bool {
    let Some((key, invitee, secrets)) = claimed_by(id) else {
        return false;
    };
    let preview = crate::util::try_from_cbor_slice::<ChatRoomStateV1>(bytes)
        .and_then(|state| details_from_state(&state, &key.owner, &invitee, &secrets))
        .map_or(Preview::Unavailable, Preview::Ready);
    set_preview(key, preview);
    true
}

/// Offer a `NotFound`. `true` if the dialog's lookup took it (see
/// [`deliver_state`]).
pub fn deliver_not_found(id: &ContractInstanceId) -> bool {
    let Some((key, _, _)) = claimed_by(id) else {
        return false;
    };
    if with_active(record_failure) == Some(true) {
        set_preview(key, Preview::Failed);
    }
    true
}

/// Route an error the node sent. It counts when it names the dialog's
/// contract while the lookup is waiting.
pub fn deliver_error(error_text: &str) {
    let waiting = with_active(|a| {
        (a.requested && error_text.contains(&a.id.to_string()) && record_failure(a))
            .then_some((a.key, a.id))
    })
    .flatten();
    if let Some((key, id)) = waiting {
        if !crate::public_room::is_ours(&key.owner, &id) {
            set_preview(key, Preview::Failed);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::Member;
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use river_core::room_state::privacy::{RoomDisplayMetadata, SealedBytes};

    const ROOM_ID_GOLDEN_FOR_FIXTURE_OWNER: &str = "UDHHM9oAfskcy9br96yPDi";

    fn details(inviter: Option<&str>) -> Details {
        Details {
            room_name: "Freenet Official".into(),
            inviter: inviter.map(str::to_string),
            member_count: 78,
        }
    }

    fn ready() -> Preview {
        Preview::Ready(details(Some("Alice")))
    }

    #[test]
    fn the_room_id_is_the_short_handle_derivation() {
        // The owner key of the invitation fixture, and its handle worked out
        // outside this code (b3sum of "freenet-shortkey/v1" || key, first 16
        // bytes, base58); `short_handle` pins the derivation's own vectors.
        let vk = SigningKey::from_bytes(&[0x5c; 32]).verifying_key();
        let shown = crate::short_resolve::room_id_text(&vk);
        assert_eq!(
            shown,
            crate::short_handle::ShortHandle::derive(vk.as_bytes()).to_base58()
        );
        assert_eq!(shown, ROOM_ID_GOLDEN_FOR_FIXTURE_OWNER);
        assert!(shown.len() == 21 || shown.len() == 22);
    }

    #[test]
    fn the_title_names_inviter_room_and_size() {
        assert_eq!(
            title_text(&ready()),
            "Alice invited you to Freenet Official (78\u{a0}members)"
        );
        let one = Preview::Ready(Details {
            room_name: "Tiny".into(),
            inviter: Some("Bo".into()),
            member_count: 1,
        });
        assert_eq!(title_text(&one), "Bo invited you to Tiny (1\u{a0}member)");
    }

    #[test]
    fn without_a_verified_inviter_the_title_names_only_the_room() {
        assert_eq!(
            title_text(&Preview::Ready(details(None))),
            "You have been invited to Freenet Official (78\u{a0}members)"
        );
    }

    #[test]
    fn a_long_inviter_name_is_cut_so_it_cannot_push_the_room_out() {
        let long = "W".repeat(80);
        let title = title_text(&Preview::Ready(details(Some(&long))));
        assert!(
            title.starts_with(&format!(
                "{}\u{2026} invited you to Freenet Official",
                "W".repeat(23)
            )),
            "{title}"
        );
        assert_eq!(clamp_chars("short", 24), "short");
        assert_eq!(clamp_chars(&"x".repeat(24), 24).chars().count(), 24);
        assert_eq!(clamp_chars(&"x".repeat(25), 24).chars().count(), 24);
    }

    #[test]
    fn without_details_the_title_is_a_plain_sentence_and_the_line_says_why() {
        for p in [
            Preview::Loading,
            Preview::Slow,
            Preview::Failed,
            Preview::Unavailable,
        ] {
            assert_eq!(title_text(&p), FALLBACK_TITLE);
        }
        assert_eq!(detail_text(&Preview::Loading), LOADING_TEXT);
        assert_eq!(detail_text(&Preview::Slow), SLOW_TEXT);
        assert_eq!(detail_text(&Preview::Failed), FAILED_TEXT);
        assert_eq!(detail_text(&Preview::Unavailable), UNAVAILABLE_TEXT);
        assert_eq!(detail_text(&ready()), "");
    }

    #[test]
    fn the_fallback_texts_use_no_em_dash() {
        for t in [
            LOADING_TEXT,
            SLOW_TEXT,
            FAILED_TEXT,
            RETRY_LABEL,
            UNAVAILABLE_TEXT,
            FALLBACK_TITLE,
            VISIBILITY_NOTE,
        ] {
            assert!(!t.contains('\u{2014}'), "{t}");
        }
    }

    #[test]
    fn an_unnamed_inviter_is_shown_by_the_member_id_tag() {
        let id = MemberId::from(&SigningKey::from_bytes(&[3; 32]).verifying_key());
        let label = inviter_label(None, id, None);
        let tag: String = member_id_text(id.0 .0).chars().take(MIN_TAG_LEN).collect();
        assert_eq!(label, format!("{PLACEHOLDER_NICKNAME} \u{b7} {tag}"));
        let other = MemberId::from(&SigningKey::from_bytes(&[4; 32]).verifying_key());
        assert_ne!(label, inviter_label(None, other, None));
        assert_eq!(inviter_label(Some("Alice"), id, None), "Alice");
        assert_eq!(
            inviter_label(Some("Alice"), id, Some("AB12")),
            "Alice \u{b7} AB12"
        );
    }

    struct Room {
        owner_sk: SigningKey,
        owner_vk: VerifyingKey,
        state: ChatRoomStateV1,
        /// The members' keys, in list order.
        member_sks: Vec<SigningKey>,
    }

    fn nick(sk: &SigningKey, name: SealedBytes) -> AuthorizedMemberInfo {
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: MemberId::from(&sk.verifying_key()),
                version: 0,
                preferred_nickname: name,
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(sk),
            },
            sk,
        )
    }

    /// A room with an owner and `members` plain members; the first is named
    /// `first_name` when given. Names and the room name are sealed by `seal`.
    fn room(
        room_name: &str,
        members: usize,
        first_name: Option<&str>,
        seal: &dyn Fn(&str) -> SealedBytes,
    ) -> Room {
        let owner_sk = SigningKey::from_bytes(&[0x61; 32]);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let mut state = ChatRoomStateV1::default();
        let config = Configuration {
            display: RoomDisplayMetadata {
                name: seal(room_name),
                description: None,
            },
            owner_member_id: owner_id,
            ..Default::default()
        };
        state.configuration = AuthorizedConfigurationV1::new(config, &owner_sk);
        let mut member_sks = Vec::new();
        for i in 0..members {
            let sk = SigningKey::from_bytes(&[i as u8 + 1; 32]);
            state.members.members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: owner_id,
                    member_vk: sk.verifying_key(),
                },
                &owner_sk,
            ));
            if i == 0 {
                if let Some(name) = first_name {
                    state.member_info.member_info.push(nick(&sk, seal(name)));
                }
            }
            member_sks.push(sk);
        }
        Room {
            owner_sk,
            owner_vk,
            state,
            member_sks,
        }
    }

    fn public(s: &str) -> SealedBytes {
        SealedBytes::public(s.as_bytes().to_vec())
    }

    /// An invitation to `room`'s owner key, invited by `invited_by`, signed
    /// by `signer`.
    fn invitee(room: &Room, invited_by: MemberId, signer: &SigningKey) -> AuthorizedMember {
        let signer_id = MemberId::from(&signer.verifying_key());
        let mut invitee = AuthorizedMember::new(
            Member {
                owner_member_id: MemberId::from(&room.owner_vk),
                invited_by: signer_id,
                member_vk: SigningKey::from_bytes(&[0xee; 32]).verifying_key(),
            },
            signer,
        );
        // `new` refuses a claim that is not the signer's: a forgery edits the
        // record after it is signed.
        invitee.member.invited_by = invited_by;
        invitee
    }

    fn by_first_member(room: &Room) -> AuthorizedMember {
        let sk = &room.member_sks[0];
        invitee(room, MemberId::from(&sk.verifying_key()), sk)
    }

    #[test]
    fn a_public_room_is_named_with_its_inviter_and_size() {
        let room = room("Freenet Official", 4, Some("Alice"), &public);
        let d = details_from_state(
            &room.state,
            &room.owner_vk,
            &by_first_member(&room),
            &HashMap::new(),
        )
        .expect("a public room is readable");
        assert_eq!(d.room_name, "Freenet Official");
        assert_eq!(d.inviter.as_deref(), Some("Alice"));
        // The owner and four members.
        assert_eq!(d.member_count, 5);
    }

    #[test]
    fn the_owner_can_be_the_verified_inviter() {
        let room = room("Room", 1, None, &public);
        let inv = invitee(&room, MemberId::from(&room.owner_vk), &room.owner_sk);
        assert_eq!(
            verified_inviter(&room.state, &room.owner_vk, &inv),
            Some(MemberId::from(&room.owner_vk))
        );
    }

    /// A forged `invited_by`: the invitation is signed by the owner but claims
    /// Alice invited it. The signature does not verify against Alice's key, so
    /// the dialog names no inviter rather than putting Alice's name on it.
    #[test]
    fn a_forged_inviter_is_not_named() {
        let room = room("Freenet Official", 4, Some("Alice"), &public);
        let alice = MemberId::from(&room.member_sks[0].verifying_key());
        let forged = invitee(&room, alice, &room.owner_sk);
        assert_eq!(verified_inviter(&room.state, &room.owner_vk, &forged), None);
        let d = details_from_state(&room.state, &room.owner_vk, &forged, &HashMap::new())
            .expect("the room itself still reads");
        assert_eq!(d.inviter, None);
        assert_eq!(d.room_name, "Freenet Official");
        // An inviter the room does not list is not named either.
        let stranger = SigningKey::from_bytes(&[0x99; 32]);
        let unlisted = invitee(&room, MemberId::from(&stranger.verifying_key()), &stranger);
        assert_eq!(
            verified_inviter(&room.state, &room.owner_vk, &unlisted),
            None
        );
    }

    #[test]
    fn an_inviter_with_no_record_falls_back_to_the_tag() {
        let room = room("Room", 2, None, &public);
        let inv = by_first_member(&room);
        let d = details_from_state(&room.state, &room.owner_vk, &inv, &HashMap::new()).unwrap();
        let id = inv.member.invited_by;
        assert_eq!(d.inviter, Some(inviter_label(None, id, None)));
        assert!(d.inviter.unwrap().starts_with(PLACEHOLDER_NICKNAME));
    }

    #[test]
    fn a_room_name_with_nothing_visible_is_not_named() {
        let room = room("\u{200b}", 1, Some("Alice"), &public);
        assert_eq!(
            details_from_state(
                &room.state,
                &room.owner_vk,
                &by_first_member(&room),
                &HashMap::new()
            ),
            None
        );
    }

    #[test]
    fn a_private_room_is_read_only_with_the_invitations_secret() {
        let secret = [9u8; 32];
        let seal = move |s: &str| crate::util::ecies::seal_bytes(s.as_bytes(), &secret, 1);
        let room = room("Hidden Place", 3, Some("Alice"), &seal);
        let inv = by_first_member(&room);
        let with: HashMap<u32, [u8; 32]> = HashMap::from([(1, secret)]);
        let d = details_from_state(&room.state, &room.owner_vk, &inv, &with).expect("secret held");
        assert_eq!(d.room_name, "Hidden Place");
        assert_eq!(d.inviter.as_deref(), Some("Alice"));
        for secrets in [
            HashMap::new(),
            HashMap::from([(2, secret)]),
            HashMap::from([(1, [8u8; 32])]),
        ] {
            assert_eq!(
                details_from_state(&room.state, &room.owner_vk, &inv, &secrets),
                None,
                "{secrets:?}"
            );
        }
    }

    // ---- the lookup's own state ------------------------------------------

    /// The lookup state is process-global: tests that use it run one at a
    /// time, and each leaves it empty.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn invitation(room: &Room, invited_by: &SigningKey, secret: Option<[u8; 32]>) -> Invitation {
        Invitation {
            room: room.owner_vk,
            invitee_signing_key: SigningKey::from_bytes(&[0xee; 32]),
            invitee: invitee(
                room,
                MemberId::from(&invited_by.verifying_key()),
                invited_by,
            ),
            room_secrets: secret.map(|s| vec![(1, s)]).unwrap_or_default(),
        }
    }

    fn id_of(owner: &VerifyingKey) -> ContractInstanceId {
        *crate::util::owner_vk_to_contract_key(owner).id()
    }

    #[test]
    fn the_dialog_waits_only_for_its_own_asked_lookup() {
        let _g = serial();
        let room = room("R", 2, None, &public);
        let inv = invitation(&room, &room.member_sks[0], None);
        let other = id_of(&SigningKey::from_bytes(&[0x72; 32]).verifying_key());
        let id = id_of(&room.owner_vk);
        install_if_new(&inv).unwrap();
        assert!(waiting_lookup(&id).is_none(), "nothing was asked yet");
        with_active(|a| a.requested = true);
        assert!(waiting_lookup(&id).is_some());
        assert!(waiting_lookup(&other).is_none(), "another contract");
        // Reading does not consume: the same answer can go to the viewer too.
        assert!(waiting_lookup(&id).is_some());
        with_active(|a| a.preview = ready());
        assert!(waiting_lookup(&id).is_none(), "a good answer is kept");
        with_active(|a| a.preview = Preview::Unavailable);
        assert!(waiting_lookup(&id).is_some(), "a late answer still helps");
        *lock() = None;
    }

    /// A new invitation to the same room replaces the lookup, with its own
    /// inviter and secrets; the same invitation again changes nothing.
    #[test]
    fn a_new_invitation_to_the_same_room_refreshes_the_lookup() {
        let _g = serial();
        let room = room("R", 3, None, &public);
        let first = invitation(&room, &room.member_sks[0], None);
        let second = invitation(&room, &room.member_sks[1], Some([5; 32]));
        let g1 = install_if_new(&first).expect("new");
        assert_eq!(install_if_new(&first), None, "same invitation");
        with_active(|a| {
            a.requested = true;
            a.preview = Preview::Unavailable;
        });
        let g2 = install_if_new(&second).expect("a different inviter is new");
        assert!(g2 > g1);
        with_active(|a| {
            assert_eq!(
                a.invitee.member.invited_by,
                second.invitee.member.invited_by
            );
            assert_eq!(a.secrets.get(&1), Some(&[5; 32]));
            assert!(!a.requested, "asked afresh");
            assert_eq!(a.preview, Preview::Loading);
        })
        .unwrap();
        *lock() = None;
    }

    #[test]
    fn the_timeout_gives_up_only_on_the_lookup_it_belongs_to() {
        let _g = serial();
        let room = room("R", 2, None, &public);
        let inv = invitation(&room, &room.member_sks[0], None);
        let key = InviteKey::of(&inv);
        let g = install_if_new(&inv).unwrap();
        assert!(!expire_mirror(&key, g + 1), "an older timer is stale");
        assert!(expire_mirror(&key, g));
        with_active(|a| assert_eq!(a.preview, Preview::Failed)).unwrap();
        assert!(!expire_mirror(&key, g), "already given up");
        // A good answer is never replaced by a timeout.
        with_active(|a| a.preview = ready());
        assert!(!expire_mirror(&key, g));
        *lock() = None;
    }

    /// A slow lookup is still a lookup: it takes a late answer, the timeout
    /// still applies to it, and it is never shown as a failure (#1265).
    #[test]
    fn a_slow_lookup_still_waits_and_times_out() {
        let _g = serial();
        let room = room("R", 2, None, &public);
        let inv = invitation(&room, &room.member_sks[0], None);
        let key = InviteKey::of(&inv);
        let id = id_of(&room.owner_vk);
        let g = install_if_new(&inv).unwrap();
        with_active(|a| {
            a.requested = true;
            a.preview = Preview::Slow;
        });
        assert!(is_loading(&key, g));
        assert!(waiting_lookup(&id).is_some(), "an answer is still taken");
        assert!(expire_mirror(&key, g));
        with_active(|a| assert_eq!(a.preview, Preview::Failed)).unwrap();
        assert!(waiting_lookup(&id).is_some(), "a late answer still helps");
        *lock() = None;
    }

    /// The schedule asks again several times, says it is slow before the
    /// first minute, and gives up last, well after a fresh node's ~90 s.
    #[test]
    fn the_schedule_asks_again_before_it_gives_up() {
        let steps = schedule();
        assert!(steps.windows(2).all(|w| w[0].0 <= w[1].0), "in order");
        assert_eq!(
            steps.last(),
            Some(&(LOOKUP_TIMEOUT.as_secs(), Step::Expire))
        );
        assert!(LOOKUP_TIMEOUT.as_secs() >= 120);
        let retries: Vec<u64> = steps
            .iter()
            .filter(|(_, s)| *s == Step::Retry)
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(retries, RETRY_AT_SECS.to_vec());
        assert!(retries.iter().all(|at| *at < LOOKUP_TIMEOUT.as_secs()));
        let slow = steps.iter().find(|(_, s)| *s == Step::Slow).unwrap().0;
        assert!(slow < 60 && slow < LOOKUP_TIMEOUT.as_secs());
    }

    /// A `NotFound` or node error ends the lookup only once no scheduled ask
    /// remains and every GET sent has been answered; before that a later ask
    /// may still find the room. A fetched lookup is never turned into a failure.
    #[test]
    fn a_failure_ends_the_lookup_only_after_the_last_ask_is_answered() {
        let _g = serial();
        let room = room("R", 2, None, &public);
        let inv = invitation(&room, &room.member_sks[0], None);
        install_if_new(&inv).unwrap();
        with_active(|a| {
            a.requested = true;
            a.retries_left = 2;
            a.unanswered = 1;
            assert!(!record_failure(a), "two asks still to come");
            assert_eq!(a.unanswered, 0);
            // The last two asks go out; the first is answered NotFound.
            a.retries_left = 0;
            a.unanswered = 2;
            assert!(!record_failure(a), "the last GET is still out");
            assert!(record_failure(a), "every GET answered NotFound");
            // Slow is still waiting.
            a.preview = Preview::Slow;
            a.unanswered = 1;
            assert!(record_failure(a));
            for p in [ready(), Preview::Unavailable, Preview::Failed] {
                a.preview = p;
                a.unanswered = 1;
                assert!(!record_failure(a), "not waiting");
                assert_eq!(a.unanswered, 1, "and not counted");
            }
        })
        .unwrap();
        *lock() = None;
    }

    /// Retry restarts only a failed lookup, with a fresh wait, schedule and
    /// ask; it leaves a waiting or answered one alone.
    #[test]
    fn retry_restarts_only_a_failed_lookup() {
        let _g = serial();
        let room = room("R", 2, None, &public);
        let inv = invitation(&room, &room.member_sks[0], None);
        let key = InviteKey::of(&inv);
        let g = install_if_new(&inv).unwrap();
        for p in [
            Preview::Loading,
            Preview::Slow,
            ready(),
            Preview::Unavailable,
        ] {
            with_active(|a| {
                a.requested = true;
                a.preview = p.clone();
            });
            assert!(!restart_failed_mirror(key, g + 1));
            with_active(|a| {
                assert_eq!(a.preview, p, "left alone");
                assert_eq!(a.generation, g);
                assert!(a.requested);
            })
            .unwrap();
        }
        with_active(|a| {
            a.preview = Preview::Failed;
            a.retries_left = 0;
        });
        let other = invitation(&room, &room.member_sks[1], None);
        assert!(
            !restart_failed_mirror(InviteKey::of(&other), g + 1),
            "another invitation's retry"
        );
        assert!(restart_failed_mirror(key, g + 1));
        with_active(|a| {
            assert_eq!(a.preview, Preview::Loading, "fetching again");
            assert_eq!(a.generation, g + 1);
            assert!(!a.requested, "asked afresh");
            assert_eq!(a.retries_left, INITIAL_RETRIES);
        })
        .unwrap();
        assert!(!is_loading(&key, g), "an older timer is stale");
        assert!(is_loading(&key, g + 1));
        *lock() = None;
    }

    // ---- what one pass does ----------------------------------------------

    #[test]
    fn a_pass_sends_once_connected_and_only_once() {
        use OursState::*;
        let l = Preview::Loading;
        assert_eq!(plan(false, true, true, No, &l), Plan::Send);
        // Offline: nothing is sent, and nothing was marked asked.
        assert_eq!(plan(false, false, false, No, &l), Plan::Idle);
        // Asked already: later passes send nothing.
        assert_eq!(plan(true, false, true, No, &l), Plan::Idle);
    }

    /// After a reconnect the node has lost the request: ask again, with a
    /// fresh wait, also when the earlier wait already gave up.
    /// A reconnect seen while a read is busy is still acted on by the
    /// retried pass, not lost because the busy pass recorded "connected".
    #[test]
    fn a_reconnect_during_a_busy_read_still_asks_again() {
        use OursState::*;
        let loading = Preview::Loading;
        // Requested earlier, then the socket dropped (was_connected false).
        let (step, was, req) = pass(true, false, true, Busy, &loading);
        assert_eq!(step, Plan::WaitBusy);
        assert!(!was, "a busy pass must not record the reconnect as seen");
        let (step, _, _) = pass(req, was, true, No, &loading);
        assert_eq!(step, Plan::Send);
    }

    #[test]
    fn a_reconnect_asks_again() {
        use OursState::*;
        for p in [
            Preview::Loading,
            Preview::Slow,
            Preview::Failed,
            Preview::Unavailable,
        ] {
            assert_eq!(plan(true, true, true, No, &p), Plan::Send);
        }
        // A good answer needs nothing more.
        assert_eq!(plan(true, true, true, No, &ready()), Plan::Idle);
    }

    /// A room the user holds or is joining is never looked up (its answer
    /// would be taken as the join's), and a contended read is not "ours".
    #[test]
    fn a_held_room_is_never_looked_up_and_a_busy_read_waits() {
        use OursState::*;
        for requested in [false, true] {
            for connected in [false, true] {
                for just in [false, true] {
                    for waiting in [Preview::Loading, Preview::Slow] {
                        let step = plan(requested, just, connected, Yes, &waiting);
                        assert_eq!(step, Plan::FromRooms);
                    }
                    assert!(!matches!(
                        plan(requested, just, connected, Yes, &Preview::Unavailable),
                        Plan::Send
                    ));
                    assert_eq!(
                        plan(requested, just, connected, Busy, &Preview::Loading),
                        Plan::WaitBusy
                    );
                }
            }
        }
    }

    /// Accept before the retry: the room is then the user's own, so the
    /// retry sends no second GET.
    #[test]
    fn the_retry_is_not_sent_once_the_user_accepts() {
        use OursState::*;
        assert!(retry_allowed(true, true, true, No));
        assert!(!retry_allowed(true, true, true, Yes), "after Accept");
        assert!(!retry_allowed(true, true, true, Busy));
        assert!(!retry_allowed(true, true, false, No), "offline");
        assert!(!retry_allowed(false, true, true, No), "already answered");
        assert!(!retry_allowed(true, false, true, No), "never asked");
    }

    // ---- routing, pinned in source ---------------------------------------

    fn position(src: &str, needle: &str) -> usize {
        src.find(needle)
            .unwrap_or_else(|| panic!("`{needle}` not found"))
    }

    /// The dialog's lookup and the read-only viewer can be waiting for the
    /// same room (an invitation opened over a `?room=` view of it). Both must
    /// be offered each answer: the dialog first (it only reads), the viewer
    /// next, and only then does the handler stop. Reversing the order, or
    /// stopping on the dialog's claim, starves the viewer; stopping on the
    /// viewer's claim starves the dialog.
    #[test]
    fn answers_are_offered_to_the_dialog_and_the_viewer_before_the_generic_path() {
        let src = crate::util::source_scan::production_only(include_str!(
            "components/app/freenet_api/response_handler/get_response.rs"
        ));
        let state_src = &src[position(&src, "pub async fn handle_get_response")..];
        let took = position(
            state_src,
            "let preview_took = crate::invite_preview::deliver_state(",
        );
        let viewer = position(state_src, "crate::public_room::deliver_state(");
        let stop = position(state_src, "|| preview_took");
        let generic = position(state_src, "SYNC_INFO.read().get_owner_vk_for_instance_id");
        assert!(took < viewer && viewer < stop && stop < generic);

        let nf_src = &src[position(&src, "pub async fn handle_get_not_found")..];
        let took = position(
            nf_src,
            "let preview_took = crate::invite_preview::deliver_not_found(",
        );
        let viewer = position(nf_src, "crate::public_room::deliver_not_found(");
        let stop = position(nf_src, "|| preview_took");
        let generic = position(nf_src, "SYNC_INFO.read().get_owner_vk_for_instance_id");
        assert!(took < viewer && viewer < stop && stop < generic);

        // Errors: both are told, the viewer first as it always was.
        let sync = crate::util::source_scan::production_only(include_str!(
            "components/app/freenet_api/freenet_synchronizer.rs"
        ));
        let viewer = position(&sync, "crate::public_room::deliver_error(");
        let dialog = position(&sync, "crate::invite_preview::deliver_error(");
        let generic = position(&sync, "let current = current_delegate_key();");
        assert!(viewer < dialog && dialog < generic);
    }
}
