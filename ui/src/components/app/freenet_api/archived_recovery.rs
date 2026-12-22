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
//!   touched, so a new user keeps seeing "No rooms yet".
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
//! delegate" counts as absent. Silence is neither. Silent generations are asked
//! again ([`PROBE_ROUNDS`]) before anything older is activated, because a newer
//! one may hold the tombstone of a room an older one still has
//! (freenet/river#770). If some stay silent the record is left open and the next
//! loads ask again, rooms or not, at most [`MAX_OPEN_LOADS`] times.
//!
//! # Two identities for one room
//!
//! A user who came back to an empty River and joined a room again has a NEW
//! identity there. The ranked merge keeps it (the current delegate outranks
//! every older generation), so recovery never replaces it. The merge notes the
//! identity it did not take (`MergeRanks::displaced`), and [`refresh_offers`]
//! offers it in the rail. Switching saves the identity it replaces first
//! ([`KEPT_IDENTITY_PREFIX`]), so neither is ever lost.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use dioxus::logger::tracing::{info, warn};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_migrate::DelegateLineageEntry;
use freenet_stdlib::prelude::{CodeHash, DelegateKey};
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
const KNOWN_DEAD: [[u8; 32]; 4] = [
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
/// River's own bookkeeping, never migrated: a re-key starts a new store, whose
/// first load decides afresh.
pub(crate) const ARCHIVED_RECORD_KEY: &[u8] = b"__river_archived_generations__";

/// Prefix of the desktop app's own marks for the same question
/// (`ARCHIVE_PENDING_KEY`, `ARCHIVE_DONE_KEY` in
/// `apps/river-app/src/rooms/carry.rs`). Bookkeeping here; never read.
pub(crate) const DESKTOP_ARCHIVED_PREFIX: &[u8] = b"__river_app_archived_walk__";

/// Storage-key prefix of an identity the user replaced with an older one:
/// `<prefix><room owner, base58>:<identity, base58>`, holding a [`RoomSlot`].
/// User data: a re-key carries it (`RecoveredItem::KeptIdentity`).
pub(crate) const KEPT_IDENTITY_PREFIX: &[u8] = b"river_kept_identity:";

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
pub(crate) fn asked_generations() -> Vec<usize> {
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

/// Whether `key` is an archived generation that is not active. Its only
/// legitimate reply completes a probe's waiter; a late one must not start the
/// sweep's fan-out, which the journal knows nothing about.
pub(crate) fn is_unasked_archived(key: &[u8]) -> bool {
    let table = legacy_delegate_pairs();
    table[..archive_boundary()]
        .iter()
        .any(|(k, _)| k.as_slice() == key)
        && !active_generations().iter().any(|k| k.as_slice() == key)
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
    /// An older identity is on offer and the user has not decided: read the
    /// active generations again on the next load, so the offer comes back.
    #[serde(default)]
    pub(crate) review: bool,
    /// Older identities the user turned down (verifying keys).
    #[serde(default)]
    pub(crate) declined: Vec<[u8; 32]>,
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
    /// Identities replaced earlier, as stored under [`KEPT_IDENTITY_PREFIX`].
    kept: Vec<(VerifyingKey, RoomData)>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));
/// One reader of the record at a time: two would share one correlation key.
static RECORD_READ: LazyLock<futures::lock::Mutex<()>> =
    LazyLock::new(|| futures::lock::Mutex::new(()));

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(&mut STATE.lock().unwrap_or_else(|p| p.into_inner()))
}

fn active_generations() -> Vec<[u8; 32]> {
    with_state(|s| {
        s.record
            .as_ref()
            .map(|r| r.active.clone())
            .unwrap_or_default()
    })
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

/// Whether a settled load asks the archived generations. Pure.
pub(crate) fn probe_wanted(
    record: Option<&Record>,
    rooms_empty: bool,
    forced: bool,
    now_ms: u64,
) -> bool {
    match record {
        _ if forced => true,
        None => rooms_empty,
        // Something stayed silent: it may hold a newer copy of what was found.
        Some(r) if !r.done => true,
        Some(r) => rooms_empty && now_ms.saturating_sub(r.checked_at_ms) >= RECHECK_AFTER_MS,
    }
}

/// The record after a run that found `found` installed and left `silent`
/// generations unanswered. Pure.
pub(crate) fn record_after(
    before: Option<Record>,
    found: &[[u8; 32]],
    silent: usize,
    forced: bool,
    now_ms: u64,
) -> Record {
    let mut record = before.unwrap_or_default();
    if forced {
        // The user is looking again: offer what they once turned down.
        record.declined.clear();
        record.open_loads = 0;
    }
    for key in found {
        if !record.active.contains(key) {
            record.active.push(*key);
        }
    }
    record.checked_at_ms = now_ms;
    if silent > 0 {
        record.open_loads = record.open_loads.saturating_add(1);
    }
    record.done = silent == 0 || record.open_loads >= MAX_OPEN_LOADS;
    record
}

/// What a run reads from and does to its environment ([`LiveIo`]; scripted in
/// the tests).
pub(crate) trait ArchiveIo {
    /// Wait for the load to settle: `Some(no rooms)`, or `None` if it did not,
    /// or the current room set is not known complete.
    fn settled(&self, forced: bool) -> impl Future<Output = Option<bool>>;
    /// Ask `targets` for their key index, all at once. `Err`: the connection is
    /// down.
    fn probe(&self, targets: &[DelegateKey]) -> impl Future<Output = Result<Vec<Answer>, String>>;
    fn store(&self, record: &Record) -> impl Future<Output = Result<(), String>>;
    fn sleep(&self, ms: u64) -> impl Future<Output = ()>;
    fn now_ms(&self) -> u64;
}

/// What a run did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Nothing was asked.
    NotNeeded,
    /// The load did not settle, or the connection or a store failed. Nothing
    /// changed; a later load tries again.
    Failed,
    /// Every question was asked; `found` generations became active.
    Asked { found: usize },
}

/// One run: decide, ask, record. The caller sweeps again when it should.
pub(crate) async fn drive<IO: ArchiveIo>(
    io: &IO,
    before: Option<Record>,
    forced: bool,
) -> (Outcome, Option<Record>) {
    let Some(rooms_empty) = io.settled(forced).await else {
        return (Outcome::Failed, before);
    };
    if !probe_wanted(before.as_ref(), rooms_empty, forced, io.now_ms()) {
        return (Outcome::NotNeeded, before);
    }
    let active = before
        .as_ref()
        .map(|r| r.active.clone())
        .unwrap_or_default();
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
                    return (Outcome::Failed, before);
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
    let record = record_after(
        before.clone(),
        &found,
        unanswered.len(),
        forced,
        io.now_ms(),
    );
    info!(
        "archived generations: {} hold a store on this node, {} did not answer",
        found.len(),
        unanswered.len()
    );
    // Durable before anything is imported: the journal entries of a generation
    // that is not in the record are invisible to the next load.
    match io.store(&record).await {
        Ok(()) => (Outcome::Asked { found: found.len() }, Some(record)),
        Err(e) => {
            warn!("archived generations: could not record the answer ({e}); not importing");
            (Outcome::Failed, before)
        }
    }
}

struct LiveIo;

impl ArchiveIo for LiveIo {
    async fn settled(&self, forced: bool) -> Option<bool> {
        let mut waited = 0;
        loop {
            // Signals are read inside `defer` (dioxus-signal-safety.md).
            let (tx, rx) = futures::channel::oneshot::channel();
            crate::util::defer(move || {
                let state = *chat_delegate::ROOMS_LOAD_STATE.peek();
                let resolved = state == RoomsLoadState::Loaded
                    || (forced && state == RoomsLoadState::LoadFailed);
                let ready = resolved
                    && chat_delegate::pending_load_workers() == 0
                    && chat_delegate::room_set_complete(chat_delegate::current_load_attempt());
                let _ = tx.send(ready.then(|| ROOMS.peek().map.is_empty()));
            });
            if let Ok(Some(rooms_empty)) = rx.await {
                return Some(rooms_empty);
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
                match select(reply, missing).await {
                    Either::Left((chat_delegate::DelegateAwaitOutcome::Response(_), _)) => {
                        Answer::Installed
                    }
                    Either::Left(_) if was_not_installed(target) => Answer::Missing,
                    Either::Left(_) => Answer::Silent,
                    Either::Right(_) => Answer::Missing,
                }
            });
        Ok(futures::future::join_all(answers).await)
    }

    async fn store(&self, record: &Record) -> Result<(), String> {
        store_record(record).await
    }

    async fn sleep(&self, ms: u64) {
        crate::util::sleep(std::time::Duration::from_millis(ms)).await
    }

    fn now_ms(&self) -> u64 {
        crate::components::app::sync_info::now_ms() as u64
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

/// Called once a load's journal has begun (so the record is loaded).
pub(crate) fn on_load_begun() {
    if !RUNNING.swap(true, Ordering::Relaxed) {
        crate::util::safe_spawn_local(run());
    }
}

/// The user asked to look for older rooms: ask every archived generation again,
/// then read every asked generation again.
pub(crate) fn look_again() {
    with_state(|s| s.forced = true);
    set_look_status(LookStatus::Looking);
    on_load_begun();
}

async fn run() {
    loop {
        let forced = with_state(|s| std::mem::take(&mut s.forced));
        let outcome = if ensure_loaded().await.is_ok() {
            if forced {
                load_kept_identities().await;
            }
            let (before, asked) = with_state(|s| (s.record.clone(), s.asked));
            if asked && !forced {
                Outcome::NotNeeded
            } else {
                let (outcome, record) = drive(&LiveIo, before, forced).await;
                if let Outcome::Asked { .. } = outcome {
                    with_state(|s| {
                        s.record = record;
                        s.asked = true;
                    });
                }
                outcome
            }
        } else {
            Outcome::Failed
        };
        let found = matches!(outcome, Outcome::Asked { found } if found > 0);
        let any_active = !active_generations().is_empty();
        if forced {
            set_look_status(match outcome {
                Outcome::Failed => LookStatus::Failed,
                _ if any_active => LookStatus::Found,
                _ => LookStatus::Nothing,
            });
        }
        if found || forced {
            // Read the asked generations with the ordinary load: over an empty
            // room set it sweeps by itself, over a non-empty one only because
            // of `sweep_wanted`.
            with_state(|s| s.sweep_wanted = true);
            super::migration_journal::rearm_for_new_lineage();
            chat_delegate::retry_rooms_load();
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
    let mut out: Vec<(VerifyingKey, RoomData)> =
        chat_delegate::with_identity_source_ranks(|ranks| {
            ranks
                .displaced
                .values()
                .filter(|d| worth_offering(d.rank, d.kept_rank, boundary))
                .map(|d| (d.room.owner_vk, (*d.room).clone()))
                .collect()
        });
    out.extend(with_state(|s| s.kept.clone()));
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
    set_record(|r| r.review = undecided);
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

/// Change the record and store it in the background, if there is one and the
/// change is one. A lost store costs a repeated offer, never data.
fn set_record(change: impl FnOnce(&mut Record)) {
    let changed = with_state(|s| {
        let record = s.record.as_mut()?;
        let before = record.clone();
        change(record);
        (*record != before).then(|| record.clone())
    });
    if let Some(record) = changed {
        crate::util::safe_spawn_local(async move {
            if let Err(e) = store_record(&record).await {
                warn!("archived generations: could not store the record ({e})");
            }
        });
    }
}

/// The user keeps their current identity: stop offering `identity`.
pub(crate) fn decline(identity: VerifyingKey) {
    set_record(|r| {
        if !r.declined.contains(&identity.to_bytes()) {
            r.declined.push(identity.to_bytes());
        }
    });
    crate::util::defer(refresh_after_decision);
}

/// The stored key of a kept identity.
pub(crate) fn kept_identity_key(owner: &VerifyingKey, identity: &VerifyingKey) -> Vec<u8> {
    let mut key = KEPT_IDENTITY_PREFIX.to_vec();
    key.extend_from_slice(bs58::encode(owner.to_bytes()).into_string().as_bytes());
    key.push(b':');
    key.extend_from_slice(bs58::encode(identity.to_bytes()).into_string().as_bytes());
    key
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

/// Switch room `owner` to the older `identity`. The identity it replaces is
/// stored FIRST, and the switch happens only once the delegate confirms that
/// store, so the user never has fewer identities than before.
pub(crate) async fn switch_identity(
    owner: VerifyingKey,
    identity: VerifyingKey,
) -> Result<(), String> {
    let old = candidates()
        .into_iter()
        .find(|(o, room)| *o == owner && room.self_verifying_key() == Some(identity))
        .map(|(_, room)| crate::components::members::identity_copy(&room))
        .ok_or("River no longer has that identity to hand. Look for older rooms again.")?;
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::util::defer(move || {
        let _ = tx.send(ROOMS.peek().map.get(&owner).cloned());
    });
    let current = rx
        .await
        .ok()
        .flatten()
        .ok_or("That room is no longer in your list.")?;
    let current_identity = current
        .self_verifying_key()
        .ok_or("River can't tell which identity you use in that room.")?;
    let replaced = crate::components::members::identity_copy(&current);
    let mut bytes = Vec::new();
    ciborium::into_writer(&RoomSlot::Present(Box::new(replaced.clone())), &mut bytes)
        .map_err(|e| format!("Could not save your current identity: {e}"))?;
    put_current(
        &NodeDelegateChannel,
        &chat_delegate::current_delegate_key(),
        kept_identity_key(&owner, &current_identity),
        &bytes,
    )
    .await
    .map_err(|e| format!("Could not save your current identity, so nothing was changed: {e}"))?;
    with_state(|s| {
        s.kept
            .retain(|(o, room)| *o != owner || room.self_verifying_key() != Some(current_identity));
        s.kept.push((owner, replaced));
        // Known, and one press away: not offered again by itself.
        if let Some(r) = s.record.as_mut() {
            r.declined.push(current_identity.to_bytes());
        }
    });
    crate::components::members::adopt_older_identity(owner, current_identity, old).await?;
    crate::util::defer(refresh_after_decision);
    Ok(())
}

#[cfg(test)]
#[path = "archived_recovery_tests.rs"]
mod tests;
