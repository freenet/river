//! Finding rooms in ARCHIVED chat-delegate generations: the registry rows older
//! than [`OLDEST_STARTUP_GENERATION`] (V1-V41, last current before 2026-12-03).
//!
//! # Why they are not simply asked at startup
//!
//! Every load used to sweep and walk every registered generation, which cost a
//! brand-new user 114 failing requests (freenet/river#761, #588, #586). #1195
//! dropped the old rows to stop that, and anyone who last opened River before
//! December 2026 came back with no rooms and no identity: the data was still in
//! their node, and nothing looked for it.
//!
//! # What happens instead
//!
//! * The sweep, the journal and the walk are given only the ASKED generations
//!   ([`asked_pairs`]): the startup ones, plus any archived one this node has
//!   been found to hold ([`Record::active`]).
//! * When a load settles with no rooms at all, each archived generation gets ONE
//!   `ListRequest`, in the background ([`drive`]). The load state is not
//!   touched, so a new user keeps seeing "No rooms yet". A user who HAS rooms is
//!   not asked for automatically: an old generation can still hold a room they
//!   left before leaving was recorded (freenet/river#770), and importing it
//!   unasked would bring it back. They have the button below.
//! * A generation that answers at all is installed here. It is made active,
//!   durably, BEFORE anything is read from it, and the load runs again. From
//!   then on it is an ordinary predecessor: the same sweep, ranked merge,
//!   tombstones and completeness journal as any other, so an interrupted import
//!   resumes on the next load.
//! * The outcome is recorded in the current delegate ([`ARCHIVED_RECORD_KEY`]),
//!   so the question is not asked again on every load. A user who still has no
//!   rooms is asked for again after [`RECHECK_AFTER_MS`].
//! * "Look for rooms from older versions" ([`look_again`]) asks at any time,
//!   whatever is recorded and whatever rooms the user has.
//!
//! # What an answer means
//!
//! Only "it answered" activates a generation, and only a typed "missing
//! delegate" counts as absent. Silence is neither. A silent generation is asked
//! again ([`PROBE_ROUNDS`]), and while it stays silent nothing OLDER is
//! activated, because it may hold the tombstone of a room an older one still has
//! (freenet/river#770). The record is left open and the next loads ask again,
//! rooms or not. After [`MAX_OPEN_LOADS`] such loads the silent one is given up
//! on, so it cannot withhold the older ones for good.
//!
//! # Two identities for one room
//!
//! A user who came back to an empty River and joined a room again has a NEW
//! identity there. The ranked merge keeps it (the current delegate outranks
//! every older generation), so recovery never replaces it. The merge notes the
//! identity it did not take (`MergeRanks::displaced`), and [`refresh_offers`]
//! offers it in the rail. Switching ([`switch_with`]) stores the identity it
//! replaces first ([`KEPT_IDENTITY_PREFIX`]), and the direct messages sent under
//! it ([`KEPT_DMS_PREFIX`], the only readable copy of them), so switching back
//! brings both back.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use crate::components::app::app_move;
use dioxus::logger::tracing::{info, warn};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_migrate::DelegateLineageEntry;
use freenet_stdlib::prelude::{CodeHash, DelegateKey};
use river_core::chat_delegate::{ChatDelegateKey, OutboundDmStore};
use river_core::room_state::privacy::SealedBytes;
use serde::{Deserialize, Serialize};

use super::delegate_migration::{
    forget_not_installed, get_current, put_current, river_delegate_lineage, was_not_installed,
    NodeDelegateChannel,
};
use crate::components::app::chat_delegate::{self, legacy_delegate_pairs, RoomsLoadState};
use crate::components::app::ROOMS;
use crate::room_data::{RoomData, RoomSlot};

/// The oldest generation asked on every load: V42 (2026-12-03). Everything
/// before it in `legacy_delegates.toml` is archived. The desktop app has the
/// same boundary (`apps/river-app/src/rooms/carry.rs`).
const OLDEST_STARTUP_GENERATION: [u8; 32] =
    hex32(b"d39166581bb0a449ab02f4f0206de646df67c14c4f24aded4ec637d9aff016f7");

/// Archived generations whose WASM cannot run on any supported node, so nothing
/// can be read from them: V3, V9, V14 and V16. The release gate checks that they
/// still fail (`scripts/legacy-delegate-gate/manifest.txt`, "dead"). Asking one
/// would only cost its owner a timeout per round.
pub(crate) const KNOWN_DEAD: [[u8; 32]; 4] = [
    hex32(b"1da41b5e49067bce3804a52ea7b1b7bbdffd326a4c734e00a946ed23ec41dab6"),
    hex32(b"0ed1d5ba6d50bfe5d3f4b4698fc07eba6f2d5a91d06b45a84a7501b13c32f697"),
    hex32(b"3a4de0aca4a094e1df9a6e0ab623724e836d4e77b53d083654741b88a44bbe19"),
    hex32(b"0f7e89d3dc05585816092e195382bedaa7aaf02cc3d759b9763470dd4b9b19eb"),
];

const fn hex32(s: &[u8; 64]) -> [u8; 32] {
    const fn nibble(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            _ => panic!("not lowercase hex"),
        }
    }
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = nibble(s[2 * i]) << 4 | nibble(s[2 * i + 1]);
        i += 1;
    }
    out
}

/// The current delegate's record of the archived generations ([`Record`]).
/// Bookkeeping, so the walk never imports it as an item; but what is unfinished
/// or decided in it is merged into the new store's record after a re-key
/// ([`carry_record`], freenet/river#1276).
pub(crate) const ARCHIVED_RECORD_KEY: &[u8] = b"__river_archived_generations__";

/// Prefix of the desktop app's own marks for the same question
/// (`ARCHIVE_PENDING_KEY`, `ARCHIVE_DONE_KEY` in
/// `apps/river-app/src/rooms/carry.rs`). Bookkeeping here; never read.
pub(crate) const DESKTOP_ARCHIVED_PREFIX: &[u8] = b"__river_app_archived_walk__";

/// Storage-key prefix of an identity the user replaced with an older one:
/// `<prefix><room owner, base58>:<identity, base58>`, holding a [`RoomSlot`].
/// User data: a re-key carries it (`RecoveredItem::KeptIdentity`).
pub(crate) const KEPT_IDENTITY_PREFIX: &[u8] = b"river_kept_identity:";

/// Storage-key prefix of the direct messages sent under such an identity, keyed
/// the same way and holding an [`OutboundDmStore`]. Also carried by a re-key.
pub(crate) const KEPT_DMS_PREFIX: &[u8] = b"river_kept_dms:";

/// Whether `key` holds something [`switch_identity`] kept for the user.
pub(crate) fn is_kept_key(key: &[u8]) -> bool {
    key.starts_with(KEPT_IDENTITY_PREFIX) || key.starts_with(KEPT_DMS_PREFIX)
}

/// Archived generations asked at once: one request each, so this is the size of
/// one startup sweep wave (`SWEEP_WAVE_GENERATIONS` times three requests).
const PROBE_WAVE: usize = 12;
/// How often a silent generation is asked in one run.
pub(crate) const PROBE_ROUNDS: u32 = 3;
const PROBE_ROUND_GAP_MS: u64 = 2_000;
/// How many loads leave the record open over generations that stay silent.
pub(crate) const MAX_OPEN_LOADS: u32 = 3;
/// A user who still has no rooms is asked for again after this long: "missing"
/// is the node's word at one moment, not proof (freenet-core#5857).
pub(crate) const RECHECK_AFTER_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// The longest a run waits for the load to settle.
const SETTLE_MAX_MS: u64 = 180_000;
const SETTLE_POLL_MS: u64 = 500;
/// Polls in a row that see a load ended without the whole room set.
const STUCK_POLLS: u32 = 4;
/// How long after a load an undecided offer that did not come back is given up.
const REVIEW_GRACE_MS: u64 = 60_000;

// ---------------------------------------------------------------------------
// Which generations are asked
// ---------------------------------------------------------------------------

/// The registry index of [`OLDEST_STARTUP_GENERATION`]: every index below it is
/// archived. A registry without that row asks everything, as it always did.
pub(crate) fn archive_boundary() -> usize {
    boundary_in(legacy_delegate_pairs())
}

fn boundary_in(table: &[([u8; 32], [u8; 32])]) -> usize {
    table
        .iter()
        .position(|(key, _)| *key == OLDEST_STARTUP_GENERATION)
        .unwrap_or(0)
}

/// The registry indexes asked, oldest first: the startup generations and the
/// active archived ones. Pure.
fn asked_in(table: &[([u8; 32], [u8; 32])], boundary: usize, active: &[[u8; 32]]) -> Vec<usize> {
    (0..table.len())
        .filter(|&i| i >= boundary || active.contains(&table[i].0))
        .collect()
}

/// The registry indexes the sweep, the journal and the walk ask, oldest first.
/// At River's new address, only the generations that know that address
/// ([`app_move::answering`]): any other answers as if it held nothing.
pub(crate) fn asked_generations() -> Vec<usize> {
    app_move::answering(
        app_move::here(),
        legacy_delegate_pairs(),
        every_asked_generation(),
    )
}

/// The registry indexes asked at River's first address, which every generation
/// answers.
fn every_asked_generation() -> Vec<usize> {
    asked_in(
        legacy_delegate_pairs(),
        archive_boundary(),
        &active_generations(),
    )
}

/// [`asked_generations`] as registry rows.
pub(crate) fn asked_pairs() -> Vec<([u8; 32], [u8; 32])> {
    let table = legacy_delegate_pairs();
    asked_generations().into_iter().map(|i| table[i]).collect()
}

/// The lineage every journal operation is given: the asked generations, each at
/// its REGISTRY index, which is the rank scale of every merge.
pub(crate) fn asked_lineage() -> Vec<DelegateLineageEntry> {
    let asked = asked_generations();
    river_delegate_lineage(legacy_delegate_pairs())
        .into_iter()
        .filter(|e| asked.contains(&(e.generation as usize)))
        .collect()
}

/// Whether `key` is a registered generation that is not asked: an archived one
/// that is not active or, at River's new address, one that cannot answer. Its only
/// legitimate reply completes a probe's waiter; a late one must not start the
/// sweep's fan-out, which the journal knows nothing about.
pub(crate) fn is_unasked_archived(key: &[u8]) -> bool {
    let index = legacy_delegate_pairs()
        .iter()
        .position(|(k, _)| k.as_slice() == key);
    index.is_some_and(|i| !asked_generations().contains(&i))
}

/// The archived generations a probe asks, NEWEST first.
fn probe_targets(table: &[([u8; 32], [u8; 32])], active: &[[u8; 32]]) -> Vec<DelegateKey> {
    table[..boundary_in(table)]
        .iter()
        .rev()
        .filter(|(key, _)| !KNOWN_DEAD.contains(key) && !active.contains(key))
        .map(|(key, hash)| DelegateKey::new(*key, CodeHash::new(*hash)))
        .collect()
}

// ---------------------------------------------------------------------------
// The durable record
// ---------------------------------------------------------------------------

/// What [`ARCHIVED_RECORD_KEY`] holds. Every field is defaulted, so a later
/// build may add one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    /// Every archived generation was settled (or given up on, see
    /// [`MAX_OPEN_LOADS`]).
    #[serde(default)]
    pub(crate) done: bool,
    /// Runs that left a generation silent.
    #[serde(default)]
    pub(crate) open_loads: u32,
    /// When the last run finished.
    #[serde(default)]
    pub(crate) checked_at_ms: u64,
    /// Archived generations found on this node (delegate keys).
    #[serde(default)]
    pub(crate) active: Vec<[u8; 32]>,
    /// Archived generations found, and withheld while a newer one is silent.
    #[serde(default)]
    pub(crate) held: Vec<[u8; 32]>,
    /// An older identity is on offer and the user has not decided: read the
    /// active generations again on the next load, so the offer comes back.
    #[serde(default)]
    pub(crate) review: bool,
    /// Older identities the user turned down (verifying keys).
    #[serde(default)]
    pub(crate) declined: Vec<[u8; 32]>,
    /// The predecessor delegate whose record was merged into this one
    /// ([`carry_record`]), so that each is merged once.
    #[serde(default)]
    pub(crate) carried_from: Option<[u8; 32]>,
}

fn encode(record: &Record) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    ciborium::into_writer(record, &mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes)
}

#[derive(Default)]
struct State {
    /// The stored record was read on this page load.
    loaded: bool,
    record: Option<Record>,
    /// The user asked ([`look_again`]) and no run has served it yet.
    forced: bool,
    /// The next load must sweep the asked generations even though the current
    /// delegate already holds rooms.
    sweep_wanted: bool,
    /// The automatic question was asked on this page load. One per load, or a
    /// load that finds something (which loads again) would use up
    /// [`MAX_OPEN_LOADS`] by itself.
    asked: bool,
    /// The current delegate holds the desktop app's marks: it carried rooms from
    /// an archived generation, and left what only this UI carries (sent direct
    /// messages, room order, read markers).
    desktop_carried: bool,
    /// Whether the first list of this page load named no stored rooms.
    listed_no_rooms: Option<bool>,
    /// The current delegate holds messages set aside by a switch, so a switch
    /// may have been cut short.
    listed_kept: bool,
    /// Archived generations a predecessor's record made active on this page load
    /// ([`carry_record`]). Not asked until the generations are read again: the
    /// sweep and the journal under way were sized without them.
    carried_now: Vec<[u8; 32]>,
    /// What was read of the generations since they were last asked for
    /// ([`note_read`]).
    read_now: Vec<([u8; 32], Part)>,
    /// An earlier delegate's record could not be carried ([`note_record_carried`]).
    carry_failed: bool,
    /// Identities replaced earlier, as stored under [`KEPT_IDENTITY_PREFIX`].
    kept: Vec<(VerifyingKey, RoomData)>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));
/// One reader of the record at a time: two would share one correlation key.
static RECORD_READ: LazyLock<futures::lock::Mutex<()>> =
    LazyLock::new(|| futures::lock::Mutex::new(()));
/// One writer of the record at a time, for the same reason, and so an older
/// snapshot never lands after a newer one.
static RECORD_WRITE: LazyLock<futures::lock::Mutex<()>> =
    LazyLock::new(|| futures::lock::Mutex::new(()));

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(&mut STATE.lock().unwrap_or_else(|p| p.into_inner()))
}

fn active_generations() -> Vec<[u8; 32]> {
    with_state(|s| active_now(s.record.as_ref(), &s.carried_now))
}

/// The active generations asked on this page load (see [`State::carried_now`]).
/// Pure.
fn active_now(record: Option<&Record>, carried_now: &[[u8; 32]]) -> Vec<[u8; 32]> {
    let mut active = record.map(|r| r.active.clone()).unwrap_or_default();
    active.retain(|key| !carried_now.contains(key));
    active
}

/// Whether this node is known to hold older data. Counts the generations held
/// back by [`State::carried_now`]: a run the user asked for reads them. Pure.
fn holds_older_data(state: &State) -> bool {
    state.record.as_ref().is_some_and(|r| !r.active.is_empty()) || !state.kept.is_empty()
}

/// Read the record once per page load. Must succeed before the journal's
/// `begin`: without it an interrupted import from an archived generation would
/// be invisible. `Err` (silence, a fault) is retried by the next caller. A
/// record that does not decode counts as none.
pub(crate) async fn ensure_loaded() -> Result<(), String> {
    let _one = RECORD_READ.lock().await;
    if with_state(|s| s.loaded) {
        return Ok(());
    }
    let stored = get_current(
        &NodeDelegateChannel,
        &chat_delegate::current_delegate_key(),
        ARCHIVED_RECORD_KEY.to_vec(),
    )
    .await?;
    let record = stored.and_then(|b| match ciborium::from_reader::<Record, _>(&b[..]) {
        Ok(record) => Some(record),
        Err(e) => {
            warn!("archived generations: the stored record does not decode ({e}); starting over");
            None
        }
    });
    with_state(|s| {
        s.sweep_wanted |= record.as_ref().is_some_and(|r| r.review);
        s.record = record;
        s.loaded = true;
    });
    Ok(())
}

/// What the current delegate listed in this load.
pub(crate) fn note_listed(keys: &[ChatDelegateKey]) {
    let any = |prefix: &[u8]| keys.iter().any(|k| k.as_bytes().starts_with(prefix));
    let desktop = any(DESKTOP_ARCHIVED_PREFIX);
    let kept = any(KEPT_DMS_PREFIX);
    let no_rooms = !any(b"room:") && !any(b"rooms_data");
    with_state(|s| {
        s.desktop_carried |= desktop;
        s.listed_kept |= kept;
        s.listed_no_rooms.get_or_insert(no_rooms);
    });
}

/// Whether this user is asked for although they have rooms by now: the desktop
/// app carried some and left the rest, or they joined one (from an invitation
/// link, say) while a load that found nothing stored anywhere was settling.
fn wanted_with_rooms() -> bool {
    let (desktop, no_rooms) = with_state(|s| (s.desktop_carried, s.listed_no_rooms == Some(true)));
    let startup = &legacy_delegate_pairs()[archive_boundary()..];
    desktop
        || (no_rooms
            && startup.iter().all(|(key, hash)| {
                was_not_installed(&DelegateKey::new(*key, CodeHash::new(*hash)))
            }))
}

/// Take the request to sweep the asked generations over a non-empty room set.
pub(crate) fn take_sweep_wanted() -> bool {
    with_state(|s| std::mem::take(&mut s.sweep_wanted))
}

async fn store_record(record: &Record) -> Result<(), String> {
    put_current(
        &NodeDelegateChannel,
        &chat_delegate::current_delegate_key(),
        ARCHIVED_RECORD_KEY.to_vec(),
        &encode(record)?,
    )
    .await
}

// ---------------------------------------------------------------------------
// Across a re-key (freenet/river#1276)
// ---------------------------------------------------------------------------

/// The record a predecessor's store is read as having, given its key index:
/// `None` when it never asked. One that holds only the desktop app's marks
/// (see [`State::desktop_carried`]) counts as an unfinished question.
pub(crate) fn predecessor_record_kind(keys: &[ChatDelegateKey]) -> Option<PredecessorRecord> {
    let any = |f: &dyn Fn(&[u8]) -> bool| keys.iter().any(|k| f(k.as_bytes()));
    if any(&|k| k == ARCHIVED_RECORD_KEY) {
        Some(PredecessorRecord::Stored)
    } else if any(&|k| k.starts_with(DESKTOP_ARCHIVED_PREFIX)) {
        Some(PredecessorRecord::DesktopOnly)
    } else {
        None
    }
}

/// See [`predecessor_record_kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PredecessorRecord {
    Stored,
    DesktopOnly,
}

/// A predecessor's stored record. One that does not decode is an open question:
/// asking again costs requests, never data.
pub(crate) fn decode_predecessor_record(bytes: &[u8]) -> Record {
    ciborium::from_reader(bytes).unwrap_or_else(|e| {
        warn!("archived generations: an earlier record does not decode ({e}); asking again");
        Record::default()
    })
}

/// Whether the record of predecessor `from` is still to be merged into `live`:
/// nothing was merged yet, or only an older generation's. Pure.
fn carry_wanted(live: Option<&Record>, from: &[u8; 32]) -> bool {
    live.and_then(|r| r.carried_from.as_ref())
        .is_none_or(|carried| age(from) > age(carried))
}

/// `live` with the record `old` of predecessor `from` merged in. An unfinished
/// question stays unfinished, with a fresh count of loads, because this node may
/// answer now; what was found is asked again; what was turned down stays so. Pure.
fn record_carried(live: Option<Record>, old: Record, from: [u8; 32]) -> Record {
    let mut record = live.unwrap_or(Record {
        done: true,
        ..Default::default()
    });
    if record.done {
        // Given up on there is given up on here ([`left_unread`]).
        record.open_loads = if old.done {
            record.open_loads.max(old.open_loads)
        } else {
            0
        };
    }
    record.done &= old.done && !may_have_given_up_earlier(&old, &from);
    record.checked_at_ms = record.checked_at_ms.max(old.checked_at_ms);
    record.review |= old.review;
    let add = |to: &mut Vec<[u8; 32]>, keys: Vec<[u8; 32]>| {
        for key in keys {
            if !to.contains(&key) {
                to.push(key);
            }
        }
    };
    add(&mut record.active, old.active);
    add(&mut record.held, old.held);
    let active = record.active.clone();
    record.held.retain(|key| !active.contains(key));
    add(&mut record.declined, old.declined);
    record.carried_from = Some(from);
    record
}

/// Whether `old` may come from a record that gave up on a silent generation: up
/// to V44, carrying a record dropped that count. Then the question is asked once
/// more. Pure.
fn may_have_given_up_earlier(old: &Record, from: &[u8; 32]) -> bool {
    old.done
        && old.open_loads == 0
        && old.carried_from.is_some()
        && age(from) <= age(&app_move::LAST_GENERATION_BEFORE_MOVE)
}

/// Merge the record of predecessor `from` into the current delegate's, durably.
/// The walk calls it BEFORE it imports anything, and the post-resolve top-up
/// again, for a walk that could not. The generations it makes active are read
/// from the next load on ([`State::carried_now`]).
pub(crate) async fn carry_record(from: [u8; 32], old: Record) -> Result<(), String> {
    ensure_loaded().await?;
    let new = carry_with(&LiveIo, from, old).await?;
    with_state(|s| s.carried_now.extend(new));
    note_record_carried(true);
    Ok(())
}

/// [`carry_record`] over `io`. The generations it made active, or `Err` with
/// nothing changed when the record could not be stored.
async fn carry_with<IO: ArchiveIo>(
    io: &IO,
    from: [u8; 32],
    old: Record,
) -> Result<Vec<[u8; 32]>, String> {
    if !carry_wanted(io.record().as_ref(), &from) {
        return Ok(Vec::new());
    }
    let mut new = Vec::new();
    io.update(|live| {
        let known = live.as_ref().map(|r| r.active.clone()).unwrap_or_default();
        // Asked again: another write may have finished while this one waited.
        let record = if carry_wanted(live.as_ref(), &from) {
            record_carried(live, old, from)
        } else {
            live.unwrap_or_default()
        };
        new.extend(record.active.iter().filter(|key| !known.contains(key)));
        record
    })
    .await?;
    Ok(new)
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// What one archived generation said to its `ListRequest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// It replied, so it is installed and runs.
    Installed,
    /// The node said, typed, that it does not have it.
    Missing,
    /// No reply.
    Silent,
}

/// Only a typed "missing" is an absence: a timeout read as one would hide the
/// generation for a month. Pure.
pub(crate) fn answer(replied: bool, said_missing: bool) -> Answer {
    match (replied, said_missing) {
        (true, _) => Answer::Installed,
        (false, true) => Answer::Missing,
        (false, false) => Answer::Silent,
    }
}

/// Whether a settled load asks the archived generations. `wanted`: it has no
/// rooms, or the desktop app carried some and left the rest. Pure.
pub(crate) fn probe_wanted(
    record: Option<&Record>,
    wanted: bool,
    forced: bool,
    now_ms: u64,
) -> bool {
    match record {
        _ if forced => true,
        None => wanted,
        // Not finished: a tab closed half way, or a generation that stayed
        // silent and may hold a newer copy of what was found.
        Some(r) if !r.done => true,
        Some(r) => wanted && now_ms.saturating_sub(r.checked_at_ms) >= RECHECK_AFTER_MS,
    }
}

/// Whether an archived generation may hold something that was neither copied nor
/// decided on, once this page load's search has ended (`app_move`): it was not
/// read on this load, stayed silent until it was given up on, or has an older
/// identity on offer. Pure.
fn left_unread(state: &State) -> bool {
    let open = |r: &Record| !r.done || r.review || r.open_loads >= MAX_OPEN_LOADS;
    state.carry_failed || !state.carried_now.is_empty() || state.record.as_ref().is_some_and(open)
}

/// [`left_unread`] on this page load.
pub(crate) fn left_unread_now() -> bool {
    with_state(|s| left_unread(s))
}

/// The two places a generation keeps rooms in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    /// One key per room.
    PerRoom,
    /// All of them under one key.
    Blob,
}

/// The sweep read `part` of generation `key` whole, and any rooms in it were
/// merged.
pub(crate) fn note_read(key: &[u8], part: Part) {
    if let Ok(key) = <[u8; 32]>::try_from(key) {
        with_state(|s| s.read_now.push((key, part)));
    }
}

/// Whether the walk could carry an earlier delegate's record. If not, nobody
/// knows yet what that record names.
pub(crate) fn note_record_carried(carried: bool) {
    with_state(|s| s.carry_failed = !carried);
}

/// Whether this page load's search ran to its end (or was not needed).
pub(crate) fn search_ended() -> bool {
    !RUNNING.load(Ordering::Relaxed) && with_state(|s| s.asked)
}

/// How new an archived generation is: its registry index.
fn age(key: &[u8; 32]) -> usize {
    legacy_delegate_pairs()
        .iter()
        .position(|(k, _)| k == key)
        .unwrap_or(0)
}

/// The record after a run that found `found` installed and got no answer from
/// `silent`. Pure.
pub(crate) fn record_after(
    before: Option<Record>,
    found: &[[u8; 32]],
    silent: &[[u8; 32]],
    forced: bool,
    now_ms: u64,
) -> Record {
    let mut record = before.unwrap_or_default();
    if record.done {
        // A new question, a month later or because the user asked.
        record.open_loads = 0;
    }
    if forced {
        // The user is looking again: offer what they once turned down.
        record.declined.clear();
    }
    // Only loads count, not presses of the button: giving up is about time.
    if !silent.is_empty() && !forced {
        record.open_loads = record.open_loads.saturating_add(1);
    }
    record.done = silent.is_empty() || record.open_loads >= MAX_OPEN_LOADS;
    let newest_silent = silent.iter().map(age).max();
    let known = std::mem::take(&mut record.held);
    for key in known.iter().chain(found) {
        // Withheld: see "What an answer means" in the module docs.
        let withheld = !record.done && newest_silent.is_some_and(|silent| age(key) < silent);
        let list = if withheld {
            &mut record.held
        } else {
            &mut record.active
        };
        if !list.contains(key) {
            list.push(*key);
        }
    }
    record.checked_at_ms = now_ms;
    record
}

/// What a run reads from and does to its environment ([`LiveIo`]; scripted in
/// the tests).
pub(crate) trait ArchiveIo {
    /// Wait for the load to settle: `Some(nothing here yet)` (see
    /// [`probe_wanted`]), or `None` if it did not, or the current room set is
    /// not known complete.
    fn settled(&self, forced: bool) -> impl Future<Output = Option<bool>>;
    /// Ask `targets` for their key index, all at once. `Err`: the connection is
    /// down.
    fn probe(&self, targets: &[DelegateKey]) -> impl Future<Output = Result<Vec<Answer>, String>>;
    /// The record as it is now.
    fn record(&self) -> Option<Record>;
    /// Change the record, durably. `Err`: not stored, and nothing changed.
    fn update(
        &self,
        change: impl FnOnce(Option<Record>) -> Record,
    ) -> impl Future<Output = Result<(), String>>;
    fn sleep(&self, ms: u64) -> impl Future<Output = ()>;
    fn now_ms(&self) -> u64;
}

/// What a run did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Nothing was asked.
    NotNeeded,
    /// The load did not settle, or the connection or a store failed. Nothing
    /// became active; a later load tries again.
    Failed,
    /// Every question was asked; `activated` generations became active, and
    /// `finished` says none is still waited for.
    Asked { activated: usize, finished: bool },
}

/// Whether the node says of every one of `targets` that it is not installed.
/// Any other answer, and silence, is a no.
pub(crate) async fn none_installed<IO: ArchiveIo>(
    io: &IO,
    targets: &[DelegateKey],
) -> Result<bool, String> {
    for wave in targets.chunks(PROBE_WAVE) {
        let answers = io.probe(wave).await?;
        if answers.len() != wave.len() || answers.iter().any(|a| *a != Answer::Missing) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// One run: decide, ask, record. The caller sweeps again when it should.
pub(crate) async fn drive<IO: ArchiveIo>(io: &IO, forced: bool) -> Outcome {
    let Some(wanted) = io.settled(forced).await else {
        return Outcome::Failed;
    };
    if app_move::here() == app_move::Address::Next {
        // No archived generation answers this address. Asking would record, in
        // the store the old address shares, that they hold nothing.
        return Outcome::NotNeeded;
    }
    let before = io.record();
    if !probe_wanted(before.as_ref(), wanted, forced, io.now_ms()) {
        return Outcome::NotNeeded;
    }
    if before.is_none() {
        // An open record, so a user who closes the tab now, or joins a room
        // before the next load, is still asked for.
        if let Err(e) = io.update(Option::unwrap_or_default).await {
            warn!("archived generations: could not open the record ({e}); a later load asks");
            return Outcome::Failed;
        }
    }
    let active = before.map(|r| r.active).unwrap_or_default();
    let mut unanswered = probe_targets(legacy_delegate_pairs(), &active);
    info!(
        "archived generations: asking {} older chat delegates once, in the background",
        unanswered.len()
    );
    let mut found: Vec<[u8; 32]> = Vec::new();
    for round in 0..PROBE_ROUNDS {
        if unanswered.is_empty() {
            break;
        }
        if round > 0 {
            io.sleep(PROBE_ROUND_GAP_MS).await;
        }
        let mut silent = Vec::new();
        for wave in unanswered.chunks(PROBE_WAVE) {
            let answers = match io.probe(wave).await {
                Ok(answers) => answers,
                Err(e) => {
                    warn!("archived generations: asking failed ({e}); a later load asks again");
                    return Outcome::Failed;
                }
            };
            for (i, target) in wave.iter().enumerate() {
                match answers.get(i).copied().unwrap_or(Answer::Silent) {
                    Answer::Installed => found.extend(<[u8; 32]>::try_from(target.bytes())),
                    Answer::Missing => {}
                    Answer::Silent => silent.push(target.clone()),
                }
            }
        }
        unanswered = silent;
    }
    let silent: Vec<[u8; 32]> = unanswered
        .iter()
        .filter_map(|key| key.bytes().try_into().ok())
        .collect();
    info!(
        "archived generations: {} hold a store on this node, {} did not answer",
        found.len(),
        silent.len()
    );
    // Durable before anything is imported: the journal entries of a generation
    // that is not in the record are invisible to the next load.
    let now_ms = io.now_ms();
    if let Err(e) = io
        .update(|live| record_after(live, &found, &silent, forced, now_ms))
        .await
    {
        warn!("archived generations: could not record the answer ({e}); not importing");
        return Outcome::Failed;
    }
    let after = io.record().unwrap_or_default();
    Outcome::Asked {
        activated: after.active.len().saturating_sub(active.len()),
        finished: after.done,
    }
}

pub(crate) struct LiveIo;

impl ArchiveIo for LiveIo {
    async fn settled(&self, forced: bool) -> Option<bool> {
        let mut waited = 0;
        let (mut stuck, mut retried) = (0, false);
        loop {
            // Signals are read inside `defer` (dioxus-signal-safety.md).
            let (tx, rx) = futures::channel::oneshot::channel();
            crate::util::defer(move || {
                let state = *chat_delegate::ROOMS_LOAD_STATE.peek();
                let over = matches!(state, RoomsLoadState::Loaded | RoomsLoadState::LoadFailed)
                    && chat_delegate::pending_load_workers() == 0;
                let ready = over
                    && state == RoomsLoadState::Loaded
                    && chat_delegate::room_set_complete(chat_delegate::current_load_attempt());
                let _ = tx.send((over, ready.then(|| ROOMS.peek().map.is_empty())));
            });
            let (over, ready) = rx.await.unwrap_or_default();
            if let Some(rooms_empty) = ready {
                return Some(rooms_empty || wanted_with_rooms());
            }
            // A load that ended without the whole room set does not get better
            // by waiting. The user is waiting: load again once, then say so.
            stuck = if over { stuck + 1 } else { 0 };
            if forced && stuck >= STUCK_POLLS {
                if retried {
                    return None;
                }
                (stuck, retried) = (0, true);
                chat_delegate::retry_rooms_load();
            }
            if waited >= SETTLE_MAX_MS {
                return None;
            }
            self.sleep(SETTLE_POLL_MS).await;
            waited += SETTLE_POLL_MS;
        }
    }

    async fn probe(&self, targets: &[DelegateKey]) -> Result<Vec<Answer>, String> {
        use futures::future::{select, Either};
        use river_core::chat_delegate::ChatDelegateRequestMsg;

        // Only a "missing" said to THIS question counts.
        forget_not_installed(targets);
        let mut pending = Vec::with_capacity(targets.len());
        for target in targets {
            // One send at a time: each holds the `WEB_API` write borrow (see
            // `NodeDelegateChannel::request_all`).
            pending.push(
                chat_delegate::enqueue_delegate_request_to(
                    target.clone(),
                    ChatDelegateRequestMsg::ListRequest,
                )
                .await?,
            );
        }
        let answers = pending
            .into_iter()
            .zip(targets)
            .map(|(p, target)| async move {
                let reply = Box::pin(chat_delegate::await_delegate_response_outcome(p));
                // A missing delegate answers with an error that completes no
                // waiter, so watch for it rather than sit out the timeout.
                let missing = Box::pin(async {
                    while !was_not_installed(target) {
                        crate::util::sleep(std::time::Duration::from_millis(100)).await;
                    }
                });
                let replied = match select(reply, missing).await {
                    Either::Left((outcome, _)) => {
                        matches!(outcome, chat_delegate::DelegateAwaitOutcome::Response(_))
                    }
                    Either::Right(_) => false,
                };
                answer(replied, was_not_installed(target))
            });
        Ok(futures::future::join_all(answers).await)
    }

    fn record(&self) -> Option<Record> {
        with_state(|s| s.record.clone())
    }

    async fn update(&self, change: impl FnOnce(Option<Record>) -> Record) -> Result<(), String> {
        let _one = RECORD_WRITE.lock().await;
        let before = self.record();
        let new = change(before.clone());
        store_record(&new).await?;
        let changed_meanwhile = with_state(|s| {
            let merged = keep_decisions(before, s.record.take(), new.clone());
            let changed = merged != new;
            s.record = Some(merged);
            changed
        });
        if changed_meanwhile {
            crate::util::safe_spawn_local(persist_record());
        }
        Ok(())
    }

    async fn sleep(&self, ms: u64) {
        crate::util::sleep(std::time::Duration::from_millis(ms)).await
    }

    fn now_ms(&self) -> u64 {
        crate::components::app::sync_info::now_ms() as u64
    }
}

/// `new`, made from `before`, with what the user decided meanwhile (`live`). Pure.
pub(crate) fn keep_decisions(before: Option<Record>, live: Option<Record>, new: Record) -> Record {
    let before = before.unwrap_or_default();
    let live = live.unwrap_or_default();
    let mut merged = new;
    for identity in live.declined {
        if !before.declined.contains(&identity) && !merged.declined.contains(&identity) {
            merged.declined.push(identity);
        }
    }
    if live.review != before.review {
        merged.review = live.review;
    }
    merged
}

/// Store the record as it is when its turn comes. Tried a few times: a lost
/// `review` would cost the user the offer.
async fn persist_record() {
    let _one = RECORD_WRITE.lock().await;
    let Some(record) = with_state(|s| s.record.clone()) else {
        return;
    };
    for _ in 0..3 {
        let Err(e) = store_record(&record).await else {
            return;
        };
        warn!("archived generations: could not store the record ({e})");
        crate::util::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// What the "Look for rooms from older versions" button is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LookStatus {
    #[default]
    Idle,
    Looking,
    /// Older storage was found and is being read.
    Found,
    /// No older storage on this node.
    Nothing,
    Failed,
}

pub(crate) static LOOK_STATUS: GlobalSignal<LookStatus> = Global::new(LookStatus::default);

fn set_look_status(status: LookStatus) {
    crate::util::defer(move || {
        if *LOOK_STATUS.peek() != status {
            *LOOK_STATUS.write() = status;
        }
    });
}

static RUNNING: AtomicBool = AtomicBool::new(false);

/// Called when a load lists the current delegate, on every load attempt: a run
/// that failed is tried again after a reconnect or a Retry.
pub(crate) fn on_load_begun() {
    if !RUNNING.swap(true, Ordering::Relaxed) {
        crate::util::safe_spawn_local(run());
    }
}

/// The user asked to look for older rooms: ask every archived generation again,
/// then read every asked generation again.
pub(crate) fn look_again() {
    if app_move::look_at_first_address() {
        return;
    }
    with_state(|s| s.forced = true);
    set_look_status(LookStatus::Looking);
    on_load_begun();
}

async fn run() {
    loop {
        let forced = with_state(|s| std::mem::take(&mut s.forced));
        let mut outcome = Outcome::Failed;
        if ensure_loaded().await.is_ok() {
            let (asked, review, kept) = with_state(|s| {
                let review = s.record.as_ref().is_some_and(|r| r.review);
                (s.asked, review, s.listed_kept)
            });
            if forced || ((review || kept) && !asked) {
                load_kept_identities().await;
                crate::util::defer(refresh_offers);
            }
            outcome = if asked && !forced {
                Outcome::NotNeeded
            } else {
                drive(&LiveIo, forced).await
            };
            if outcome != Outcome::Failed {
                restore_stranded_dms().await;
                let first = with_state(|s| !std::mem::replace(&mut s.asked, true));
                if first && review {
                    crate::util::safe_spawn_local(close_stale_review());
                }
            }
        }
        if forced {
            set_look_status(look_result(outcome, with_state(|s| holds_older_data(s))));
        }
        if reload_after(outcome, forced) {
            // Read the asked generations with the ordinary load: over an empty
            // room set it sweeps by itself, over a non-empty one only because
            // of `sweep_wanted`.
            read_active_again();
        }
        if !with_state(|s| s.forced) {
            break;
        }
    }
    RUNNING.store(false, Ordering::Relaxed);
    // A press between the check above and the store found RUNNING set.
    if with_state(|s| s.forced) {
        on_load_begun();
    }
}

/// What the button says about a run it started. Pure.
fn look_result(outcome: Outcome, any_older_data: bool) -> LookStatus {
    match outcome {
        Outcome::Failed
        | Outcome::Asked {
            finished: false, ..
        } => LookStatus::Failed,
        _ if any_older_data => LookStatus::Found,
        _ => LookStatus::Nothing,
    }
}

/// Whether the asked generations are read (again) after a run. Not after a
/// failed one: what it would import may not be recorded. Pure.
fn reload_after(outcome: Outcome, forced: bool) -> bool {
    match outcome {
        Outcome::Failed => false,
        Outcome::Asked { activated, .. } => forced || activated > 0,
        Outcome::NotNeeded => forced,
    }
}

/// Load again, sweeping the asked generations even over rooms already loaded.
fn read_active_again() {
    with_state(|s| {
        s.sweep_wanted = true;
        s.carried_now.clear();
        s.read_now.clear();
    });
    super::migration_journal::rearm_for_new_lineage();
    chat_delegate::retry_rooms_load();
}

/// An offer can go away without a decision: the user left the room, or imported
/// that identity by hand. Then nothing brings it back, and the active
/// generations must not be read on every load for it.
async fn close_stale_review() {
    crate::util::sleep(std::time::Duration::from_millis(REVIEW_GRACE_MS)).await;
    crate::util::defer(|| {
        if chat_delegate::pending_load_workers() == 0
            && !super::migration_journal::walk_may_restore_rooms_now()
        {
            refresh_after_decision();
        }
    });
}

// ---------------------------------------------------------------------------
// Older identities on offer
// ---------------------------------------------------------------------------

/// An older identity of the user's in a room where they have another one now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    pub(crate) owner: VerifyingKey,
    /// The older identity (its verifying key names it).
    pub(crate) identity: VerifyingKey,
    pub(crate) room_name: String,
    pub(crate) old_name: Option<String>,
    pub(crate) current_name: Option<String>,
}

/// The offers the rail shows.
pub(crate) static OFFERS: GlobalSignal<Vec<Offer>> = Global::new(Vec::new);

/// Whether an identity the merge did not take is worth offering: it comes from
/// an archived generation, and the one that won does not. An identity one
/// ARCHIVED generation replaced with another is a choice the user made then. Pure.
pub(crate) fn worth_offering(rank: u32, kept_rank: u32, boundary: usize) -> bool {
    (rank as usize) < boundary && kept_rank as usize >= boundary
}

/// The older identities available now: `(room, copy)`.
fn candidates() -> Vec<(VerifyingKey, RoomData)> {
    let boundary = archive_boundary();
    // Kept ones first: they are newer than the archived copy of the same
    // identity (its name, its purges).
    let mut out = with_state(|s| s.kept.clone());
    out.extend(chat_delegate::with_identity_source_ranks(|ranks| {
        ranks
            .displaced
            .values()
            .filter(|d| worth_offering(d.rank, d.kept_rank, boundary))
            .map(|d| (d.room.owner_vk, (*d.room).clone()))
            .collect::<Vec<_>>()
    }));
    out
}

/// Recompute [`OFFERS`] from what the merges noted. Call inside a `defer`,
/// after a merge.
pub(crate) fn refresh_offers() {
    let declined = with_state(|s| {
        s.record
            .as_ref()
            .map(|r| r.declined.clone())
            .unwrap_or_default()
    });
    let mut offers: Vec<Offer> = Vec::new();
    {
        let rooms = ROOMS.peek();
        for (owner, mut old) in candidates() {
            old.repopulate_secrets_from_state();
            let (Some(current), Some(identity)) = (rooms.map.get(&owner), old.self_verifying_key())
            else {
                continue;
            };
            let Some(current_identity) = current.self_verifying_key() else {
                continue;
            };
            if identity == current_identity
                || declined.contains(&identity.to_bytes())
                || offers
                    .iter()
                    .any(|o| o.owner == owner && o.identity == identity)
            {
                continue;
            }
            offers.push(Offer {
                owner,
                identity,
                room_name: current.display_name(),
                old_name: own_name(&old),
                current_name: own_name(current),
            });
        }
    }
    offers.sort_by_key(|o| (o.owner.to_bytes(), o.identity.to_bytes()));
    let undecided = !offers.is_empty();
    if *OFFERS.peek() != offers {
        *OFFERS.write() = offers;
    }
    // Only ever set here: early in a load the older copies have not been read
    // yet, so "nothing to offer" is not "nothing left to decide".
    if undecided {
        set_record(|r| r.review = true);
    }
}

/// The user decided one offer: recompute them, and stop reading the archived
/// generations on every load once none is left.
fn refresh_after_decision() {
    refresh_offers();
    let undecided = !OFFERS.peek().is_empty();
    let unread = with_state(|s| offers_unseen(s));
    set_record(|r| r.review = review_after(r.review, undecided, unread));
}

/// Whether an active generation was not read whole on this page load, so that an
/// identity only it has is not on offer: it was held back
/// ([`State::carried_now`]), did not answer, or cannot (at River's new address).
fn offers_unseen(state: &State) -> bool {
    let read = |key: &[u8; 32]| {
        [Part::PerRoom, Part::Blob]
            .iter()
            .all(|part| state.read_now.contains(&(*key, *part)))
    };
    let record = state.record.as_ref();
    record.is_some_and(|r| !r.active.iter().all(read))
}

/// Whether the offers are still to be reviewed. While a generation is `unread`
/// ([`offers_unseen`]) its offers have not been seen, so none on show does not
/// mean none left. Pure.
fn review_after(review: bool, undecided: bool, unread: bool) -> bool {
    undecided || (review && unread)
}

/// The name the user goes by in `room`, for display, if this copy still knows it.
fn own_name(room: &RoomData) -> Option<String> {
    if let Some(name) = room.self_nickname.as_ref().filter(|n| !n.trim().is_empty()) {
        return Some(crate::util::display_name::sanitize_display_name(name));
    }
    let id = room.self_member_id()?;
    let info = room
        .self_member_info
        .as_ref()
        .or_else(|| room.room_state.member_info.canonical(id))?;
    let sealed = &info.member_info.preferred_nickname;
    if let SealedBytes::Private { secret_version, .. } = sealed {
        // No name beats "[Encrypted message ...]" in a question.
        room.secrets.get(secret_version)?;
    }
    Some(crate::util::display_name::display_nickname(
        sealed,
        &room.secrets,
    ))
}

/// `record` with `change` made, or `None` when there is nothing to store. A
/// store without a record gets one that asks nothing by itself, or a decision
/// made after a re-key could not be kept (freenet/river#1276); `checked_at_ms`
/// stays 0, so a user left without rooms is still asked for at once. Never
/// before the stored record was read (`loaded`): it would be replaced. Pure.
fn record_changed(
    loaded: bool,
    record: Option<&Record>,
    change: impl FnOnce(&mut Record),
) -> Option<Record> {
    if !loaded {
        return None;
    }
    let before = record.cloned().unwrap_or(Record {
        done: true,
        ..Default::default()
    });
    let mut after = before.clone();
    change(&mut after);
    (after != before).then_some(after)
}

/// Change the record and store it in the background.
fn set_record(change: impl FnOnce(&mut Record)) {
    let changed = with_state(|s| {
        let new = record_changed(s.loaded, s.record.as_ref(), change);
        let changed = new.is_some();
        if changed {
            s.record = new;
        }
        changed
    });
    if changed {
        crate::util::safe_spawn_local(persist_record());
    }
}

fn add_declined(record: &mut Record, identity: &VerifyingKey) {
    let identity = identity.to_bytes();
    if !record.declined.contains(&identity) {
        record.declined.push(identity);
    }
}

/// The user keeps their current identity: stop offering `identity`.
pub(crate) fn decline(identity: VerifyingKey) {
    set_record(|r| add_declined(r, &identity));
    crate::util::defer(refresh_after_decision);
}

fn kept_key(prefix: &[u8], owner: &VerifyingKey, identity: &VerifyingKey) -> Vec<u8> {
    let mut key = prefix.to_vec();
    key.extend_from_slice(bs58::encode(owner.to_bytes()).into_string().as_bytes());
    key.push(b':');
    key.extend_from_slice(bs58::encode(identity.to_bytes()).into_string().as_bytes());
    key
}

/// The stored key of a kept identity.
pub(crate) fn kept_identity_key(owner: &VerifyingKey, identity: &VerifyingKey) -> Vec<u8> {
    kept_key(KEPT_IDENTITY_PREFIX, owner, identity)
}

/// The stored key of the direct messages sent under a kept identity.
pub(crate) fn kept_dms_key(owner: &VerifyingKey, identity: &VerifyingKey) -> Vec<u8> {
    kept_key(KEPT_DMS_PREFIX, owner, identity)
}

/// Read the identities replaced earlier, so the user can switch back.
async fn load_kept_identities() {
    use river_core::chat_delegate::{ChatDelegateRequestMsg, ChatDelegateResponseMsg};
    let Ok(ChatDelegateResponseMsg::ListResponse { keys }) =
        chat_delegate::send_delegate_request(ChatDelegateRequestMsg::ListRequest).await
    else {
        return;
    };
    let mut kept = Vec::new();
    for key in keys {
        if !key.as_bytes().starts_with(KEPT_IDENTITY_PREFIX) {
            continue;
        }
        let stored = get_current(
            &NodeDelegateChannel,
            &chat_delegate::current_delegate_key(),
            key.as_bytes().to_vec(),
        )
        .await;
        if let Ok(Some(bytes)) = stored {
            match ciborium::from_reader::<RoomSlot, _>(&bytes[..]) {
                Ok(RoomSlot::Present(room)) => kept.push((room.owner_vk, *room)),
                _ => warn!("archived generations: a kept identity does not decode"),
            }
        }
    }
    with_state(|s| s.kept = kept);
}

/// What a switch reads from and does to its environment ([`LiveSwitch`];
/// scripted in the tests).
pub(crate) trait SwitchIo {
    /// The user's copy of the room now.
    fn current(&self) -> impl Future<Output = Option<RoomData>>;
    /// The direct messages sent in the room under the current identity.
    fn sent_dms(&self) -> impl Future<Output = Result<OutboundDmStore, String>>;
    fn get(&self, key: Vec<u8>) -> impl Future<Output = Result<Option<Vec<u8>>, String>>;
    /// Durable once `Ok`.
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> impl Future<Output = Result<(), String>>;
    /// Replace the value under `key` with what `edit` makes of it (`None`: leave
    /// it), in one step: another tab may be storing there.
    fn edit(
        &self,
        key: Vec<u8>,
        edit: impl FnMut(Option<&[u8]>) -> Result<Option<Vec<u8>>, String>,
    ) -> impl Future<Output = Result<(), String>>;
    /// Use `old` in the room, unless its identity is no longer `replaced`.
    fn adopt(
        &self,
        replaced: VerifyingKey,
        old: RoomData,
    ) -> impl Future<Output = Result<(), String>>;
    /// Show `sent` again, and store it with the other sent messages.
    fn restore_dms(&self, sent: OutboundDmStore) -> impl Future<Output = Result<(), String>>;
    /// Store the room set as it is now. Durable once `Ok`.
    fn save_rooms(&self) -> impl Future<Output = Result<(), String>>;
}

fn cbor<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes)
}

/// Switch room `owner` to the identity in `old`. Everything about the identity
/// it replaces is stored FIRST, and the switch happens only once the delegate
/// confirmed that, so the user never has fewer identities, or fewer readable
/// messages, than before. Returns the replaced identity's copy, or `None` when
/// `old` was in use already (switched before, or imported by hand).
pub(crate) async fn switch_with<IO: SwitchIo>(
    io: &IO,
    owner: VerifyingKey,
    old: RoomData,
) -> Result<Option<RoomData>, String> {
    let identity = old
        .self_verifying_key()
        .ok_or("The older identity has no private key.")?;
    let current = io
        .current()
        .await
        .ok_or("That room is no longer in your list.")?;
    let current_identity = current
        .self_verifying_key()
        .ok_or("River can't tell which identity you use in that room.")?;
    let not_saved = |e: String| {
        format!("You are switched, but River could not store that yet ({e}). Keep River open.")
    };
    if identity == current_identity {
        // Perhaps not saved the first time. Nothing else to do.
        io.save_rooms().await.map_err(not_saved)?;
        return Ok(None);
    }
    let unchanged = |e: String| format!("Nothing was changed: {e}");
    let sent = io.sent_dms().await.map_err(unchanged)?;
    // Read before the switch: failing after it would leave them behind.
    let purged = purged_in(&current);
    let to_restore = kept_dms(io, &owner, &identity).await.map_err(unchanged)?;
    let to_restore = without_purged(to_restore, &purged);
    // Some may be there still: a switch back that was cut short never showed
    // them, and this is the only readable copy.
    let still_kept = kept_dms(io, &owner, &current_identity)
        .await
        .map_err(unchanged)?;
    let mut to_keep = sent;
    let missing = missing_dms(&to_keep, still_kept);
    to_keep.entries.extend(missing.entries);
    let to_keep = without_purged(to_keep, &purged);
    let replaced = crate::components::members::identity_copy(&current);
    let slot = cbor(&RoomSlot::Present(Box::new(replaced.clone()))).map_err(unchanged)?;
    io.put(
        kept_dms_key(&owner, &current_identity),
        cbor(&to_keep).map_err(unchanged)?,
    )
    .await
    .map_err(unchanged)?;
    io.put(kept_identity_key(&owner, &current_identity), slot)
        .await
        .map_err(unchanged)?;
    io.adopt(current_identity, old).await?;
    // The kept copy stays: were it cleared, a room save or a second client that
    // puts the other identity back would take the last readable copy with it.
    // Only purged messages leave it (`forget_purged`).
    let restored = io.restore_dms(to_restore).await;
    io.save_rooms().await.map_err(not_saved)?;
    if let Err(e) = restored {
        // `restore_stranded_dms` tries again on the next load.
        warn!("archived generations: could not restore sent direct messages ({e})");
    }
    Ok(Some(replaced))
}

async fn kept_dms<IO: SwitchIo>(
    io: &IO,
    owner: &VerifyingKey,
    identity: &VerifyingKey,
) -> Result<OutboundDmStore, String> {
    match io.get(kept_dms_key(owner, identity)).await? {
        Some(bytes) => ciborium::from_reader(&bytes[..]).map_err(|e| e.to_string()),
        None => Ok(OutboundDmStore::default()),
    }
}

/// The `(recipient, token)` of each message purged in a room.
type Purged = HashSet<(
    river_core::room_state::member::MemberId,
    river_core::room_state::direct_messages::PurgeToken,
)>;

fn purged_in(room: &RoomData) -> Purged {
    chat_delegate::purged_dms(room).collect()
}

/// `sent`, all of one room, without the messages purged in it.
fn without_purged(mut sent: OutboundDmStore, purged: &Purged) -> OutboundDmStore {
    sent.entries
        .retain(|e| !purged.contains(&(e.recipient, e.purge_token)));
    sent
}

/// The messages kept under `identity`, without the purged ones, which are also
/// removed from the stored copy. That copy is rewritten, never deleted, even
/// when no message is left: a re-key or a sweep fills a missing key from an
/// older generation, purged messages included.
async fn forget_purged<IO: SwitchIo>(
    io: &IO,
    owner: &VerifyingKey,
    identity: &VerifyingKey,
    purged: &Purged,
) -> Result<OutboundDmStore, String> {
    let kept = kept_dms(io, owner, identity).await?;
    let before = kept.entries.len();
    let kept = without_purged(kept, purged);
    if kept.entries.len() < before {
        let edited = io
            .edit(kept_dms_key(owner, identity), |stored| {
                let Some(bytes) = stored else {
                    return Ok(None);
                };
                let stored = ciborium::from_reader(bytes).map_err(|e| e.to_string())?;
                cbor(&without_purged(stored, purged)).map(Some)
            })
            .await;
        if let Err(e) = edited {
            // The next load tries again.
            warn!("archived generations: could not remove purged direct messages ({e})");
        }
    }
    Ok(kept)
}

/// The messages only `kept` has. Its archived threads are not compared: the
/// user may have opened one again since.
fn missing_dms(live: &OutboundDmStore, kept: OutboundDmStore) -> OutboundDmStore {
    let id = |e: &river_core::chat_delegate::OutboundDmEntry| {
        (e.room_owner_vk, e.recipient, e.purge_token)
    };
    OutboundDmStore {
        entries: kept
            .entries
            .into_iter()
            .filter(|k| !live.entries.iter().any(|l| id(l) == id(k)))
            .collect(),
        hidden_threads: vec![],
    }
}

/// Show again the sent messages kept under the identity a room uses NOW: a
/// switch (or a switch back) was cut short after they were set aside. Messages
/// purged since are not shown, and leave the copies of `others` (the room's
/// other kept identities) too.
pub(crate) async fn restore_stranded<IO: SwitchIo>(
    io: &IO,
    owner: VerifyingKey,
    others: &[VerifyingKey],
) {
    let Some(room) = io.current().await else {
        return;
    };
    let Some(identity) = room.self_verifying_key() else {
        return;
    };
    let purged = purged_in(&room);
    if !purged.is_empty() {
        for other in others.iter().filter(|other| **other != identity) {
            if let Err(e) = forget_purged(io, &owner, other, &purged).await {
                warn!("archived generations: could not read kept direct messages ({e})");
            }
        }
    }
    let Ok(kept) = forget_purged(io, &owner, &identity, &purged).await else {
        return;
    };
    // The stored ones are read first, or restoring would replace them.
    let Ok(live) = io.sent_dms().await else {
        return;
    };
    let missing = missing_dms(&live, kept);
    if missing.entries.is_empty() {
        return;
    }
    if let Err(e) = io.restore_dms(missing).await {
        warn!("archived generations: could not restore sent direct messages ({e})");
    }
}

/// [`restore_stranded`] for every room with a kept identity. Call once the load
/// has settled.
async fn restore_stranded_dms() {
    let mut kept: HashMap<VerifyingKey, Vec<VerifyingKey>> = HashMap::new();
    with_state(|s| {
        for (owner, room) in &s.kept {
            kept.entry(*owner)
                .or_default()
                .extend(room.self_verifying_key());
        }
    });
    for (owner, identities) in kept {
        if claim_switch() {
            restore_stranded(&LiveSwitch(owner), owner, &identities).await;
            SWITCHING.store(false, Ordering::Relaxed);
        }
    }
}

struct LiveSwitch(VerifyingKey);

impl SwitchIo for LiveSwitch {
    async fn current(&self) -> Option<RoomData> {
        let owner = self.0;
        let (tx, rx) = futures::channel::oneshot::channel();
        crate::util::defer(move || {
            let _ = tx.send(ROOMS.peek().map.get(&owner).cloned());
        });
        rx.await.ok().flatten()
    }
    async fn sent_dms(&self) -> Result<OutboundDmStore, String> {
        chat_delegate::sent_dms_of_room(self.0).await
    }
    async fn get(&self, key: Vec<u8>) -> Result<Option<Vec<u8>>, String> {
        let successor = chat_delegate::current_delegate_key();
        get_current(&NodeDelegateChannel, &successor, key).await
    }
    async fn put(&self, key: Vec<u8>, value: Vec<u8>) -> Result<(), String> {
        let successor = chat_delegate::current_delegate_key();
        put_current(&NodeDelegateChannel, &successor, key, &value).await
    }
    async fn edit(
        &self,
        key: Vec<u8>,
        edit: impl FnMut(Option<&[u8]>) -> Result<Option<Vec<u8>>, String>,
    ) -> Result<(), String> {
        chat_delegate::cas_write_delegate_key(key, edit)
            .await
            .map(|_| ())
    }
    async fn adopt(&self, replaced: VerifyingKey, old: RoomData) -> Result<(), String> {
        crate::components::members::adopt_older_identity(self.0, replaced, old).await
    }
    async fn restore_dms(&self, sent: OutboundDmStore) -> Result<(), String> {
        chat_delegate::restore_sent_dms(sent).await
    }
    async fn save_rooms(&self) -> Result<(), String> {
        let mut tries = 0;
        loop {
            tries += 1;
            match chat_delegate::save_rooms_to_delegate().await {
                Err(_) if tries < 3 => {
                    crate::util::sleep(std::time::Duration::from_secs(2)).await;
                }
                result => return result,
            }
        }
    }
}

static SWITCHING: AtomicBool = AtomicBool::new(false);

/// Claim the one switch that may run at a time (a second press of the button
/// would collide with the first). Released when [`switch_identity`] returns.
pub(crate) fn claim_switch() -> bool {
    !SWITCHING.swap(true, Ordering::Relaxed)
}

/// Switch room `owner` to the older `identity`. Call after [`claim_switch`].
pub(crate) async fn switch_identity(
    owner: VerifyingKey,
    identity: VerifyingKey,
) -> Result<(), String> {
    let result = switch_live(owner, identity).await;
    SWITCHING.store(false, Ordering::Relaxed);
    result
}

/// Recompute the offers after a switch, then, if `read_again`, read the active
/// generations again. In that order, in one deferred step: the read lets go of
/// [`State::carried_now`], which [`refresh_after_decision`] looks at.
fn close_offer_after_switch(read_again: bool) {
    crate::util::defer(move || {
        refresh_after_decision();
        if read_again {
            read_active_again();
        }
    });
}

async fn switch_live(owner: VerifyingKey, identity: VerifyingKey) -> Result<(), String> {
    let old = candidates()
        .into_iter()
        .find(|(o, room)| *o == owner && room.self_verifying_key() == Some(identity))
        .map(|(_, room)| crate::components::members::identity_copy(&room))
        .ok_or("River no longer has that identity to hand. Look for older rooms again.")?;
    let was_kept = with_state(|s| {
        s.kept
            .iter()
            .any(|(o, room)| *o == owner && room.self_verifying_key() == Some(identity))
    });
    let Some(replaced) = switch_with(&LiveSwitch(owner), owner, old).await? else {
        // The first press may have failed before it read them again.
        close_offer_after_switch(true);
        return Ok(());
    };
    let replaced_identity = replaced.self_verifying_key();
    with_state(|s| {
        s.kept
            .retain(|(o, room)| *o != owner || room.self_verifying_key() != replaced_identity);
        s.kept.push((owner, replaced));
    });
    // Known, and one press away: not offered again by itself.
    if let Some(identity) = replaced_identity {
        set_record(|r| add_declined(r, &identity));
    }
    // If it was not kept, the messages sent under it were refused while the other
    // identity was in use. They are still in the generation it came from.
    close_offer_after_switch(!was_kept);
    Ok(())
}

#[cfg(test)]
#[path = "archived_recovery_tests.rs"]
mod tests;
