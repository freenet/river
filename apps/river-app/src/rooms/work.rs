//! Creating a room, joining one from an invitation and leaving one: the steps each takes on the
//! node, one request at a time, and the only writes this app makes to the chat delegate's
//! storage.
//!
//! **Leaving** ([`super::leave`]) is two writes with no network request: the room's key gets
//! the web UI's tombstone (replacing the room, which holds the user's signing key for it), then
//! `rooms_meta` drops the room from its order, identity sources and open room. The room is
//! hidden from the screen as soon as the task starts and for as long as the tombstone is, or
//! is about to be, stored; a task that fails before the tombstone is stored shows the room
//! again, with Try again. Nothing is published to the room's contract, as in the web UI.
//! Taking the room out of the follow list needs no step: the client API has no unsubscribe,
//! and a room that is no longer listed is no longer shown whatever arrives for it.
//!
//! **The steps.** Creating: store the room, publish it (the seed PUT, the one PUT this app
//! makes, of the new room's own contract), then point `rooms_meta` at it. Joining: read the
//! room from the network (a GET), build what joining sends ([`super::create::join`]), store the
//! room, send the join as an UPDATE, then point `rooms_meta` at it. The room is stored before
//! anything reaches the network, so its key is never on the network without being in the
//! store. (The web UI sends first and saves right after, without waiting for an answer.) A
//! room stored whose publish or join then fails is still the user's: the web UI seeds a room
//! the network lacks when it next loads it, and a stored invitee who is not yet a member is
//! re-added when they next send (`build_rejoin_delta`, here and in the web UI).
//!
//! **Writing the store beside the web UI.** Each write is the web UI's own read-merge-write
//! compare-and-swap (`cas_write_key` in `ui/src/components/app/chat_delegate.rs`): read the key
//! with its generation (`GetVersionedRequest`), work out what to store from what is there,
//! store it only if the generation is still the one read (`CasStoreRequest`), and on a
//! conflict read again and work it out again, at most [`CAS_ATTEMPTS`] times, as the web UI's
//! `ROOMS_CAS_MAX_ATTEMPTS`. What to store comes from `river_core::stored_rooms`: a room is
//! only ever added where its key holds nothing (or a tombstone, when joining, as the web UI's
//! explicit rejoin overwrites one), never over a room already stored, and `rooms_meta` has only
//! its open room, or one room's notification mode ([`super::modes`]), changed (or, leaving, the
//! entries naming the room taken out), with every other field kept. A conflict never
//! overwrites: what the other writer stored is read and worked from. The one deliberate
//! replacement of a stored room is leaving it, which is what the user asked for.
//!
//! **Rooms from an earlier River need no guard here.** On a node that also holds rooms in an
//! older chat delegate (a re-key the web UI has not carried forward yet), a room this app
//! stores does not hide them from the web UI. Since freenet/river#763 the web UI starts
//! freenet-migrate's completeness journal on every load from the current delegate's room list
//! (`start_journal_load`, `ui/src/components/app/freenet_api/migration_journal.rs`). With no
//! journal stored, `begin_migration_journal` (freenet-migrate 0.8 `delegate_migrate.rs`)
//! starts one with every predecessor pending, whatever the current delegate holds, and an
//! incomplete journal runs the journaled walk (`walk_decision`; the rate limit applies only
//! to predecessors found not installed). The walk imports each older delegate's rooms through
//! `Rooms::merge_from_source` at that generation's rank, below the current delegate's, so a
//! room stored here keeps its identity and a tombstone keeps a room left
//! (`apply_recovered_rooms` in `delegate_migration.rs`). The comment in `chat_delegate.rs`
//! saying legacy migration is skipped when the current delegate has data describes the older
//! sweep and predates #763.
//!
//! Two limits on that:
//! - **Version skew.** A desktop build older than the node's web UI carries an older chat
//!   delegate, registers it, and writes there. The walk reads only predecessors, and after the
//!   journal resolves the newest one it re-reads that one only for its top-up window (14 days
//!   or 30 loads, `TOPUP_WINDOW_MS` / `TOPUP_WINDOW_LOADS` in `migration_journal.rs`). A room
//!   such a build creates after that window never reaches the web UI. Before the app
//!   registered, that build showed "update this app" instead. Detecting a newer delegate
//!   through River's pointer records and refusing to write closes this (`generation.rs`,
//!   freenet/river#888). A desktop-only user's rooms are carried forward by this app itself
//!   ([`super::carry`], #889), a background task like the moves of rooms to their current
//!   contract key ([`super::rekey`]); a task the user asks for goes ahead of a background one at
//!   its next request (one request is still out at a time).
//! - **Schema skew.** The walk runs only over a complete current room set
//!   (`room_set_complete`), which needs every stored slot and `rooms_meta` to decode. A slot
//!   or meta written by this app in a shape an older web UI cannot decode refuses the walk
//!   on every load there. So anything this app stores must stay decodable by the web UI
//!   builds still in use (`river_core::stored_rooms`, pinned to the web UI's types by the
//!   `stored_rooms_drift` tests).
//!
//! **Matching answers.** Delegate answers carry no request id, and neither do contract
//! answers. So one task works at a time, with one request out, and an answer is taken only if
//! it is the kind awaited, for the key awaited: a `GetVersionedResponse` or `CasStoreResponse`
//! for the delegate key, a GET, PUT or UPDATE answer for the room's contract, a `ListResponse`
//! or `GetResponse` from the earlier chat delegate asked ([`super::carry`], whose answers name
//! that delegate's key, so nothing else on the connection can be taken for them). Nothing else on
//! the connection sends those: the stored rooms are read with `GetRequest`, and the session
//! does not start reading them while a task is working, nor a task while a read is out; while
//! a join's room is shown, nothing else is sent to it. An error that names nothing is taken
//! only when nothing else could have caused it. A request unanswered for its deadline drops
//! the connection, so its answer can never arrive late and be taken for the next one's; every
//! step can be taken again from its start (reading again, sending the same bytes again), so
//! the task goes on on the next connection, up to [`MAX_RECONNECTS`] times.
//!
//! **What the user sees.** A task working, failed (with why, Try again and Dismiss) or done
//! ([`WorkView`]). Nothing fails without saying so.
//!
//! Asking the delegate to follow a room the user owns (`EnsureRoomSubscription`, which lets it
//! rotate a private room's secret when the members change) is not a step of these tasks. The
//! background sweep in [`super::keys`] sends it, once per room per connection, after it has
//! verified the room's signing key in the delegate (the delegate refuses without it), so a
//! task is done as soon as the room is stored. (The web UI sends it for every stored room it
//! owns each time it loads, `hydrate_loaded_rooms_with_authority` in
//! `freenet_api/response_handler.rs`.)

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use ed25519_dalek::VerifyingKey;
use freenet_stdlib::client_api::{
    ClientError, ClientRequest, ContractError, ContractRequest, ContractResponse, DelegateError,
    ErrorKind, RequestError,
};
use freenet_stdlib::prelude::{ContractInstanceId, DelegateKey, StateDelta, UpdateData};
use river_core::chat_delegate::{CasStoreResult, ChatDelegateResponseMsg};
use river_core::invitation::Invitation;
use river_core::room_state::ChatRoomStateV1;
use river_core::room_state::identity::IdentityExport;
use river_core::stored_rooms::{
    NewRoom, NewRoomWrite, ROOMS_META_KEY, StoredRoom, StoredRoomSlot, decode_room_slot,
    encode_new_room, meta_with_current_room, reconcile_new_room, room_storage_key,
};

use super::carry::{self, Ask, Carry};
use super::create::{self, JoinPlan, NewRoomPlan};
use super::delegate;
use super::dm_archive::ArchiveOp;
use super::dm_cache;
use super::dm_store::{self, DmOp, EntryKey};
use super::identity::{self, IdentityToken, ImportWrite};
use super::leave::{meta_without_room, tombstone_write};
use super::modes::{NotificationMode, meta_with_mode};
use super::order::meta_with_order;
use super::read::{Known, slot_with_marker};
use super::rekey::{self, Found, Policy, Probe};
use river_core::room_state::message::MessageOrderKey;

/// How many times a write is worked out again after another writer got in first. The web UI's
/// `ROOMS_CAS_MAX_ATTEMPTS`.
pub const CAS_ATTEMPTS: u32 = 8;

/// How many connections a task may drop because a request went unanswered before it fails.
pub const MAX_RECONNECTS: u32 = 3;

/// The room as the stored-room reader reads it back.
pub fn stored(room: &NewRoom) -> StoredRoom {
    match encode_new_room(room).map(|b| decode_room_slot(&b)) {
        Ok(Ok(StoredRoomSlot::Present(r))) => *r,
        // `NewRoom` encodes every field `StoredRoom` reads, under the same names (pinned by
        // `a_new_room_reads_back_as_itself`); this only keeps the function total.
        _ => StoredRoom {
            owner_vk: room.owner_vk,
            room_state: room.room_state.clone(),
            self_sk: room.self_sk.clone(),
            self_vk: room.self_vk,
            contract_key: room.contract_key,
            last_read_message_id: room.last_read_message_id.clone(),
            self_nickname: room.self_nickname.clone(),
            invitation_secrets: room.invitation_secrets.clone(),
            self_authorized_member: room.self_authorized_member.clone(),
            invite_chain: room.invite_chain.clone(),
            self_member_info: room.self_member_info.clone(),
        },
    }
}

/// An import that was stored. No `Debug`: the nickname is private.
pub struct ImportDone {
    /// Whether the room was read from the network for this import (an add), so the state it
    /// was stored with is current.
    pub fetched: bool,
    pub room: VerifyingKey,
    pub identity: VerifyingKey,
    pub nickname: Option<String>,
}

/// A task as the screen shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkView {
    pub id: u64,
    /// What it is, for the screen: "Creating “Book club”", "Joining a room".
    pub what: String,
    /// The room a join is for (its key), from the start, so a card that started a join can tell
    /// its own from another. `None` for everything else.
    pub room: Option<String>,
    /// For a finished join: the invitee was already a member, so the room kept the nickname it
    /// already held and the name was not chosen by this join. Always false for a link join.
    pub joined_existing: bool,
    pub state: WorkState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkState {
    Working,
    /// Why, and whether Try again can help.
    Failed {
        why: String,
        retry: bool,
    },
    /// A join stopped, with nothing signed or stored: a member of the room uses the nickname
    /// given. It goes on when another is chosen ([`Work::join_as`]).
    NameTaken {
        why: String,
        nickname: String,
    },
    /// Done: the room (by key) is stored and on its way into the list.
    Done {
        room: String,
    },
}

/// How a sent-message write ended ([`Work::take_dm_ends`]).
#[derive(Debug, PartialEq, Eq)]
pub struct DmEnd {
    /// The store holds what the write asked for.
    pub ok: bool,
    /// The entries it was to add.
    pub added: Vec<EntryKey>,
    /// The entries it was to remove.
    pub removed: Vec<EntryKey>,
    /// The archive changes it was to make ([`super::dm_archive`]).
    pub archived: Vec<ArchiveOp>,
    /// The ones that found the store already as asked, or at a higher cutoff (another device got
    /// there first): the store may differ from what this app assumed.
    pub archive_skipped: Vec<ArchiveOp>,
    /// New archive entries left out because their room is not shown: not written, so they are
    /// not applied to the list either.
    pub archive_dropped: Vec<ArchiveOp>,
    /// Entries of the user it dropped to stay in bounds.
    pub evicted: Vec<EntryKey>,
    /// Why the merge refused, if it did.
    pub refusal: Option<dm_store::Refusal>,
}

/// How a move of a room to its current contract key ended ([`Work::take_seed_ends`]).
#[derive(Debug, PartialEq, Eq)]
pub struct SeedEnd {
    pub room: VerifyingKey,
    /// The node took a PUT of the room under its current key.
    pub moved: bool,
    /// The current key had the room already, and the earlier ones were folded into it. Not
    /// `moved` then also when they had nothing to add.
    pub fold: bool,
    /// Earlier keys that did not answer: their states are still to fold in.
    pub unresolved: Vec<ContractInstanceId>,
}

/// The longest a task reads a room's earlier contract keys before it gives up for now (a join
/// or an import then fails with Try again; a move is tried again later).
pub const PROBE_BUDGET: Duration = Duration::from_secs(180);

/// How long a read of an earlier room-contract key given up on may still answer, so an error
/// that names nothing could be its: [`super::session::Pace`]'s `resync_late`, the same wait for
/// a room read given up on.
pub const LATE_FOR: Duration = Duration::from_secs(300);

/// The longest the walk over earlier chat delegates may take before it stops where it is (what
/// it found is still written; the rest waits for Try again).
pub const WALK_BUDGET: Duration = Duration::from_secs(120);

enum Kind {
    Create(Box<NewRoomPlan>),
    Join {
        invitation: Box<Invitation>,
        nickname: String,
        /// The join must add a new member: it is refused when the invitee is a member of the
        /// room already. For an invitation from a message, which could hand over the key of a
        /// member of that room (an identity to adopt).
        only_new: bool,
        /// `nickname` was made for the user, so it may be cut to what the room allows and given
        /// a number; one the user typed is not changed.
        generated: bool,
        /// Built when the room is read, so its join event carries that time. Kept across
        /// connections, so a resend is the same bytes; built again on Try again, so a join
        /// retried much later is not stamped with a time the room has trimmed.
        plan: Option<Box<JoinPlan>>,
    },
    /// Join the open room `room` from its link, as `nickname`, with the fresh member key `key`
    /// (the web UI's join from the room viewer): read it (`Get`), store it (`Slot`) as a
    /// newcomer not yet admitted, and name it (`Meta`). Nothing is sent: the first message
    /// carries the proof of work ([`create::link_join`]). No nickname: the one generated from
    /// `key` (the web UI's `nickname_for`), cut to what the room allows once it is read.
    LinkJoin {
        room: VerifyingKey,
        key: ed25519_dalek::SigningKey,
        nickname: Option<String>,
        plan: Option<Box<JoinPlan>>,
    },
    /// Store `mode` as `room`'s notification mode in `rooms_meta` (the one step, `Meta`).
    /// Not about a room being created or joined: it has no owner as far as the rest of this
    /// module is concerned (so it holds no room), and is not shown unless it fails.
    Mode {
        room: VerifyingKey,
        mode: NotificationMode,
    },
    /// Store `order` (the room list as shown) as the room order in `rooms_meta` (the one step,
    /// `Meta`), keeping what else is there ([`super::order`]). Like `Mode`, it holds no room and
    /// is shown only when it fails.
    Order {
        order: Vec<VerifyingKey>,
    },
    /// Move `room`'s read marker to `mark` in its slot (the one step, `Slot`), never backwards
    /// ([`super::read`]). `known` are the places of the room's messages as this app holds them,
    /// and `state` its copy of the room, merged into the slot's when the marker is not in the
    /// slot's copy. Holds no room and is never shown: a marker that could not be stored is not
    /// worth a row (it is held again, [`Work::forget_done`]).
    Read {
        room: VerifyingKey,
        mark: MessageOrderKey,
        known: Known,
        state: Option<Box<ChatRoomStateV1>>,
    },
    /// Leave `room` (named `name` on the screen): tombstone its key (the step `Slot`), then take
    /// it out of `rooms_meta` (`Meta`), as the web UI's leave does ([`super::leave`]).
    /// `identity` is the user's key in the room when it was left: a stored room under another
    /// one was joined again since, and a retry must not tombstone it.
    Leave {
        room: VerifyingKey,
        name: String,
        identity: Option<Box<VerifyingKey>>,
    },
    /// Import an identity (`export`, checked already): add its room, or with `replace` swap the
    /// identity of the room the store holds ([`super::identity`]). Adding reads the room from the
    /// network first (`plan` holds the room built from it); replacing starts at the slot.
    Import {
        export: Box<IdentityExport>,
        replace: bool,
        plan: Option<Box<NewRoom>>,
    },
    /// Change the sent-message store (`outbound_dms`) by `ops`, merged into what it holds now
    /// ([`super::dm_store`]). One step, `Meta`, on a different key. Never shown, not even when
    /// it fails: the session retries it on its own ([`super::dm_save`]). `listed` says the
    /// cache had read the key with a value.
    DmSave {
        ops: Vec<DmOp>,
        listed: bool,
    },
    /// Carry the user's rooms over from earlier chat delegates ([`super::carry`]): read them
    /// (`Walk`), then make each write (`Slot`): a room's rank in `rooms_meta`, its slot, and the
    /// rank taken out again when another writer stored the room first; a tombstone's slot.
    /// Shown while it works, and when it failed with Try again.
    Carry(Box<Carry>),
    /// Carry `room` (named `name`), stored under an earlier room-contract key, to the current
    /// key, which has no state on the network ([`super::rekey`]): read the earlier keys
    /// (`Probe`), then PUT the newest real state found, merged with `local` (`Forward`).
    /// `candidates` are the earlier keys to read, newest first; `owed` those of them a merge is
    /// owed from (the stored key, and the slot's `rekey_merge.owed`): one answering NotFound is
    /// read again later, as the web UI keeps an owed key until it answered. `held` is the state
    /// the current key has, when it has one: then nothing is PUT unless the result adds to it.
    Seed {
        room: VerifyingKey,
        name: String,
        candidates: Vec<ContractInstanceId>,
        owed: Vec<ContractInstanceId>,
        local: Box<ChatRoomStateV1>,
        held: Option<Box<ChatRoomStateV1>>,
    },
    /// Refused before it started; never works.
    Refused(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Read earlier chat delegates (carrying rooms over).
    Walk,
    /// Read the room from the network (joining).
    Get,
    /// Read the room's earlier contract keys, the current one having no state.
    Probe,
    /// PUT the state found under an earlier key to the current one.
    Forward,
    /// Add the room to the store.
    Slot,
    /// Publish a new room.
    Put,
    /// Send the join.
    Update,
    /// Point `rooms_meta` at the room.
    Meta,
    Done,
}

/// Where a write (the `Slot` and `Meta` steps) stands.
#[derive(Clone, PartialEq, Eq)]
enum Phase {
    /// Read the key and its generation.
    Read,
    /// Store these bytes if the key is still at this generation.
    Store { value: Vec<u8>, generation: u64 },
}

/// The bytes of a store can be what the user wrote, so only their length is printed.
impl std::fmt::Debug for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Phase::Read => f.write_str("Read"),
            Phase::Store { value, generation } => f
                .debug_struct("Store")
                .field("value", &format_args!("<{} bytes>", value.len()))
                .field("generation", generation)
                .finish(),
        }
    }
}

/// What a task has out on the connection.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Out {
    /// A `GetVersionedRequest` for this delegate key.
    Read(Vec<u8>),
    /// A `CasStoreRequest` for this delegate key.
    Store(Vec<u8>),
    /// A GET, PUT or UPDATE of this room contract.
    Contract(ContractInstanceId),
    /// A read of an earlier chat delegate ([`super::carry`]).
    Pred(Ask),
}

/// A wait before the next request, for a write that was beaten to the key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Cool {
    #[default]
    No,
    /// Work out when, at the next request.
    Wanted,
    Until(Instant),
}

/// The first wait after a write lost the compare-and-swap, and the most it doubles to. Another
/// writer got in first, so asking again at once mostly meets the same writer.
const CONFLICT_WAIT_FIRST: Duration = Duration::from_millis(25);
const CONFLICT_WAIT_MAX: Duration = Duration::from_millis(400);

struct Task {
    id: u64,
    kind: Kind,
    step: Step,
    phase: Phase,
    out: Option<(Out, Instant)>,
    /// A refused write already made the history give up space: a second refusal fails the task.
    space_asked: bool,
    /// Connections dropped for this task's unanswered requests.
    reconnects: u32,
    /// Conflicts in the current write.
    conflicts: u32,
    failed: Option<(String, bool)>,
    /// A join failed only because a member of the room uses its nickname: it keeps what it holds,
    /// and goes on under another ([`Work::join_as`]).
    name_taken: bool,
    /// Whether the stored rooms were asked to be read again for this task's finishing.
    reload_asked: bool,
    /// For a mode task: whether its end (stored, or failed) was handed to [`Work::settle_modes`].
    settled: bool,
    /// Whether the node answered the last request with a refusal of it (the UPDATE was not
    /// taken, or the room is not there), rather than leaving its outcome unknown.
    refused: bool,
    /// For a [`Kind::DmSave`]: the wait before it reads again after a conflict.
    cool: Cool,
    /// For a [`Kind::DmSave`] that ended well: the entries it dropped to stay in bounds.
    dm_evicted: Vec<EntryKey>,
    /// For a [`Kind::DmSave`]: the adds it left out because their room is not shown.
    dm_dropped: Vec<EntryKey>,
    /// For a [`Kind::DmSave`]: the rooms it may add for, as of the answer being decided.
    dm_rooms: Vec<[u8; 32]>,
    /// For a [`Kind::DmSave`] the merge refused: why.
    dm_refusal: Option<dm_store::Refusal>,
    /// For a [`Kind::DmSave`] that ended well: an archive change found nothing to change.
    dm_archive_skipped: Vec<ArchiveOp>,
    /// For a [`Kind::DmSave`]: the archive entries it left out because their room is not shown.
    dm_archive_dropped: Vec<ArchiveOp>,
    /// For a finished join: the room's name, kept for the line that says it is done after the
    /// plan (which holds the invitee's key and the room's secrets) has been wiped.
    done_name: Option<String>,
    /// For a finished join: the invitee was already a member of the room, so the join added no
    /// member and kept the nickname the room already held (set before the plan is wiped).
    joined_existing: bool,
    /// Reading the room's earlier contract keys (the `Probe` step).
    probe: Option<Box<Probe>>,
    /// The state found under an earlier key, to PUT under the current one (the `Forward` step).
    carried: Option<Box<ChatRoomStateV1>>,
    /// For a [`Kind::Seed`]: earlier keys that did not answer while the room was moved, still
    /// to fold in ([`Work::take_seed_ends`]).
    unresolved: Vec<ContractInstanceId>,
    /// When the reading of earlier keys began ([`PROBE_BUDGET`]).
    probe_began: Option<Instant>,
    /// Earlier keys read that answered NotFound.
    absent: Vec<ContractInstanceId>,
}

/// For tests: how many non-zero secrets of an invitation and of a join plan were wiped on this
/// thread, so a test can see that a copy was reached (a dropped value cannot be looked at).
#[cfg(test)]
pub(crate) mod wiped {
    use std::cell::Cell;

    thread_local! {
        static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    pub(super) fn note(invitation: bool, secret: &[u8; 32]) {
        if *secret != [0; 32] {
            COUNTS.with(|c| {
                let (i, p) = c.get();
                c.set(if invitation { (i + 1, p) } else { (i, p + 1) });
            });
        }
    }

    /// (invitation secrets, plan secrets) wiped since the last call, and reset.
    pub(crate) fn take() -> (usize, usize) {
        COUNTS.with(|c| c.replace((0, 0)))
    }
}

impl Kind {
    /// Wipe the credential a join holds: the invitation's secrets and signing key, and the plan
    /// (which holds the invitee's key as the room's `self_sk`, and the secrets). The room it is
    /// for stays, so the task still names it.
    fn wipe_credential(&mut self) {
        self.wipe_invitation();
        if let Kind::Join { plan, .. } = self {
            if let Some(p) = plan.as_mut() {
                for secret in p.room.invitation_secrets.values_mut() {
                    #[cfg(test)]
                    wiped::note(false, secret);
                    zeroize::Zeroize::zeroize(secret);
                }
            }
            *plan = None;
        }
        if let Kind::LinkJoin { key, plan, .. } = self {
            *key = ed25519_dalek::SigningKey::from_bytes(&[0; 32]);
            *plan = None;
        }
    }

    /// Wipe the invitation of a join: its room secrets, and its signing key (replaced by a zero
    /// one; the old key wipes itself as it is dropped).
    fn wipe_invitation(&mut self) {
        if let Kind::Join { invitation, .. } = self {
            for (_, secret) in &mut invitation.room_secrets {
                #[cfg(test)]
                wiped::note(true, secret);
                zeroize::Zeroize::zeroize(secret);
            }
            invitation.room_secrets.clear();
            invitation.invitee_signing_key = ed25519_dalek::SigningKey::from_bytes(&[0; 32]);
        }
    }
}

/// A task that held an invitation wipes it when it goes (finished, put away, or the session
/// ended): an `Invitation` does not wipe its room secrets itself.
impl Drop for Task {
    fn drop(&mut self) {
        self.kind.wipe_credential();
    }
}

impl Task {
    fn new(id: u64, kind: Kind, step: Step) -> Task {
        Task {
            id,
            kind,
            step,
            phase: Phase::Read,
            out: None,
            space_asked: false,
            reconnects: 0,
            conflicts: 0,
            failed: None,
            name_taken: false,
            reload_asked: false,
            settled: false,
            refused: false,
            cool: Cool::No,
            dm_evicted: Vec::new(),
            dm_dropped: Vec::new(),
            dm_rooms: Vec::new(),
            dm_archive_skipped: Vec::new(),
            dm_archive_dropped: Vec::new(),
            dm_refusal: None,
            done_name: None,
            joined_existing: false,
            probe: None,
            carried: None,
            unresolved: Vec::new(),
            probe_began: None,
            absent: Vec::new(),
        }
    }

    fn owner(&self) -> Option<VerifyingKey> {
        match &self.kind {
            Kind::Create(plan) => Some(plan.room.owner_vk),
            Kind::Join { invitation, .. } => Some(invitation.room),
            Kind::LinkJoin { room, .. } => Some(*room),
            Kind::Leave { room, .. } => Some(*room),
            Kind::Import { export, .. } => Some(export.room_owner),
            Kind::Seed { room, .. } => Some(*room),
            Kind::Mode { .. }
            | Kind::Order { .. }
            | Kind::Read { .. }
            | Kind::DmSave { .. }
            | Kind::Carry(_)
            | Kind::Refused(_) => None,
        }
    }

    /// Whether this carries rooms over from earlier chat delegates.
    fn is_carry(&self) -> bool {
        matches!(self.kind, Kind::Carry(_))
    }

    /// Whether this moves a stored room to its current contract key.
    fn is_seed(&self) -> bool {
        matches!(self.kind, Kind::Seed { .. })
    }

    /// Whether this folds earlier keys into a current key that has the room already.
    fn is_fold(&self) -> bool {
        matches!(self.kind, Kind::Seed { held: Some(_), .. })
    }

    /// Whether this is work the app does on its own (carrying rooms over, moving a room), which
    /// a task the user asked for goes ahead of.
    fn is_background(&self) -> bool {
        self.is_carry() || self.is_seed()
    }

    /// Whether this only saves a notification mode.
    fn is_mode(&self) -> bool {
        matches!(self.kind, Kind::Mode { .. })
    }

    /// Whether this only saves the room order.
    fn is_order(&self) -> bool {
        matches!(self.kind, Kind::Order { .. })
    }

    /// Whether this only moves a read marker.
    fn is_read(&self) -> bool {
        matches!(self.kind, Kind::Read { .. })
    }

    /// Whether this changes the sent-message store.
    fn is_dm(&self) -> bool {
        matches!(self.kind, Kind::DmSave { .. })
    }

    /// Whether this leaves a room.
    fn is_leave(&self) -> bool {
        matches!(self.kind, Kind::Leave { .. })
    }

    /// The room being stored, once there is one.
    fn room(&self) -> Option<&NewRoom> {
        match &self.kind {
            Kind::Create(plan) => Some(&plan.room),
            Kind::Join { plan, .. } | Kind::LinkJoin { plan, .. } => plan.as_ref().map(|p| &p.room),
            Kind::Leave { .. }
            | Kind::Mode { .. }
            | Kind::Order { .. }
            | Kind::Read { .. }
            | Kind::DmSave { .. }
            | Kind::Carry(_)
            | Kind::Seed { .. }
            | Kind::Refused(_) => None,
            Kind::Import { plan, .. } => plan.as_deref(),
        }
    }

    fn view(&self) -> WorkView {
        let what = match &self.kind {
            Kind::Create(plan) => format!("Creating “{}”", plan.name()),
            Kind::Join { .. } | Kind::LinkJoin { .. } if self.done_name.is_some() => format!(
                "Joining “{}”",
                self.done_name.as_deref().unwrap_or_default()
            ),
            Kind::Join { plan: Some(p), .. } | Kind::LinkJoin { plan: Some(p), .. } => format!(
                "Joining “{}”",
                super::room::LiveRoom::new(stored(&p.room)).name()
            ),
            Kind::Join { .. } | Kind::LinkJoin { .. } => "Joining a room".to_owned(),
            Kind::Import { replace: true, .. } => "Replacing your ID in a room".to_owned(),
            Kind::Import { .. } => "Importing your ID".to_owned(),
            Kind::Mode { .. } => "Saving the notification setting".to_owned(),
            Kind::Order { .. } => "Saving the room order".to_owned(),
            Kind::Read { .. } => "Saving the read position".to_owned(),
            Kind::DmSave { .. } => "Saving sent messages".to_owned(),
            Kind::Leave { name, .. } => format!("Leaving “{name}”"),
            Kind::Carry(c) => carry_line(c),
            Kind::Seed { name, .. } => {
                format!("Moving “{name}” to this version of River")
            }
            Kind::Refused(what) => what.clone(),
        };
        let state = match (&self.failed, self.step, self.owner()) {
            (Some((why, _)), _, _) if self.name_taken => WorkState::NameTaken {
                why: why.clone(),
                nickname: match &self.kind {
                    Kind::Join { nickname, .. } => nickname.clone(),
                    Kind::LinkJoin { nickname, .. } => nickname.clone().unwrap_or_default(),
                    _ => String::new(),
                },
            },
            (Some((why, retry)), _, _) => WorkState::Failed {
                why: if self.is_leave() {
                    format!("{why} Unsent messages for this room were discarded.")
                } else {
                    why.clone()
                },
                retry: *retry,
            },
            (None, Step::Done, Some(owner)) => WorkState::Done {
                room: bs58::encode(owner.to_bytes()).into_string(),
            },
            _ => WorkState::Working,
        };
        WorkView {
            id: self.id,
            what,
            room: self
                .is_join()
                .then(|| self.owner())
                .flatten()
                .map(|o| bs58::encode(o.to_bytes()).into_string()),
            joined_existing: self.joined_existing,
            state,
        }
    }

    /// Forget the bytes a write was about to store: for a sent-message store they hold the
    /// text of what the user wrote.
    fn wipe(&mut self) {
        if let Phase::Store { value, .. } = &mut self.phase {
            zeroize::Zeroize::zeroize(value);
        }
        self.phase = Phase::Read;
    }

    fn fail(&mut self, why: impl Into<String>, retry: bool) {
        self.out = None;
        self.wipe();
        // A join that can't be tried again has no use for the invitation it holds.
        if !retry {
            self.kind.wipe_credential();
        }
        self.failed = Some((why.into(), retry));
    }

    /// Fail a join as `refusal` says.
    fn refuse_join(&mut self, refusal: create::JoinRefusal) {
        self.fail(refusal.why, refusal.retry);
        self.name_taken = refusal.name_taken;
    }

    /// Whether a join that failed is over, so another join of its room may replace it: nothing
    /// to try again, or a nickname that is taken (the invitation may be pasted again with
    /// another one).
    fn join_over(&self) -> bool {
        self.is_join()
            && self
                .failed
                .as_ref()
                .is_some_and(|(_, retry)| !retry || self.name_taken)
    }

    fn is_join(&self) -> bool {
        matches!(self.kind, Kind::Join { .. } | Kind::LinkJoin { .. })
    }

    /// On to the next step.
    fn advance(&mut self) {
        self.out = None;
        self.wipe();
        self.conflicts = 0;
        if let Kind::Carry(c) = &self.kind {
            // Walked, or a room written: the next room, then the identity sources in
            // `rooms_meta`, then done (failed, with Try again, when rooms were left behind).
            if c.walked() && c.writes_left() {
                self.step = Step::Slot;
            } else if c.walked() {
                self.step = Step::Done;
                if c.stopped.is_some() || c.held() > 0 || c.left_in_old_form().is_some() {
                    let why = carry_failure(c);
                    self.fail(why, true);
                } else if c.asked_in_vain() {
                    self.fail(
                        "No earlier version of River has rooms on this computer that are missing \
                         from your list. To get back an earlier identity in a room you already \
                         have, open River in your browser and choose “Look for rooms from older \
                         versions”.",
                        false,
                    );
                }
            }
            return;
        }
        self.step = match (&self.kind, self.step) {
            (Kind::Create(_), Step::Slot) => Step::Put,
            (Kind::Create(_), Step::Put) => Step::Meta,
            (
                Kind::Join { .. } | Kind::LinkJoin { .. } | Kind::Import { .. },
                Step::Get | Step::Forward,
            ) => Step::Slot,
            // Nothing is sent at a join from a link: the first message carries the proof.
            (Kind::LinkJoin { .. }, Step::Slot) => Step::Meta,
            (Kind::Seed { .. }, Step::Probe) => Step::Forward,
            (Kind::Seed { .. }, Step::Forward) => Step::Done,
            // Nothing to send: the room, read just before, already has the invitee as a member
            // (another tab that accepted the same invitation, or an invitation accepted twice).
            // That is decided from the room alone, as the web UI's `build_state_for_put` does,
            // never from who stored the slot.
            (Kind::Join { plan, .. }, Step::Slot)
                if plan.as_ref().is_none_or(|p| p.delta.is_none()) =>
            {
                Step::Meta
            }
            (Kind::Join { .. }, Step::Slot) => Step::Update,
            (Kind::Join { .. }, Step::Update) => Step::Meta,
            (Kind::Leave { .. }, Step::Slot) => Step::Meta,
            (Kind::Read { .. }, Step::Slot) => Step::Done,
            (Kind::Import { .. }, Step::Slot) => Step::Meta,
            (_, Step::Meta) => Step::Done,
            (_, step) => step,
        };
        // A finished join has no use for the invitation or the plan: nothing reads them after the
        // last write but the line that names the room, which keeps the name.
        if self.step == Step::Done {
            if let Kind::Join { plan: Some(p), .. } | Kind::LinkJoin { plan: Some(p), .. } =
                &self.kind
            {
                self.done_name = Some(super::room::LiveRoom::new(stored(&p.room)).name());
            }
            if let Kind::Join { plan: Some(p), .. } = &self.kind {
                self.joined_existing = !p.adds_member();
            }
            self.kind.wipe_credential();
        }
    }

    fn running(&self) -> bool {
        self.failed.is_none() && self.step != Step::Done
    }

    /// What the write step stores, given the key's current value: bytes, nothing (the step is
    /// done), or why it can't. A refusal here does not change by trying again, so it is final.
    fn decide(&mut self, value: Option<&[u8]>) -> Result<Option<Vec<u8>>, String> {
        let unexpected = || "Something unexpected went wrong.".to_owned();
        if let Kind::DmSave { ops, listed } = &self.kind {
            // An add for a room that is not shown (left meanwhile) is not written: its entry
            // would be orphaned. It is only left out of this write: its text stays in the cache
            // until a complete read of the rooms says the room is gone, so a room missing from a
            // partial list is saved when it is back.
            let rooms = &self.dm_rooms;
            let (kept, left_out): (Vec<DmOp>, Vec<DmOp>) =
                ops.iter().cloned().partition(|op| match op {
                    DmOp::Add { key, .. } => rooms.contains(&key.0),
                    // A new archive entry for a room that is gone would never be cleared: left
                    // out (it still ends as done, so the cache stops owing it). Taking one out
                    // is always fine.
                    DmOp::Archive(ArchiveOp::Hide { thread, .. }) => rooms.contains(&thread.0),
                    DmOp::Remove { .. } | DmOp::Archive(_) => true,
                });
            let dropped: Vec<EntryKey> = left_out
                .iter()
                .filter_map(|op| match op {
                    DmOp::Add { key, .. } => Some(*key),
                    DmOp::Remove { .. } | DmOp::Archive(_) => None,
                })
                .collect();
            let merged = dm_store::merge(value, *listed, &kept);
            self.dm_archive_dropped = left_out
                .iter()
                .filter_map(|op| match op {
                    DmOp::Archive(a) => Some(*a),
                    _ => None,
                })
                .collect();
            self.dm_dropped = dropped;
            return match merged {
                Ok(m) => {
                    self.dm_evicted = m.evicted;
                    self.dm_refusal = None;
                    self.dm_archive_skipped = m.archive_skipped;
                    Ok(m.bytes)
                }
                Err(refusal) => {
                    self.dm_refusal = Some(refusal);
                    Err(refusal.to_string())
                }
            };
        }
        if let Kind::Carry(c) = &mut self.kind {
            let Some(write) = c.write() else {
                return Err(unexpected());
            };
            if let carry::Write::Check(_) = write {
                c.checked(value);
                return Ok(None);
            }
            if let carry::Write::Slot(..) = write {
                c.slot_seen(value);
            }
            return write.decide(value).map_err(|e| {
                format!(
                    "River's room list in its storage can't be read by this app ({e}), so the \
                     rooms from an earlier version were not carried over."
                )
            });
        }
        if let Kind::Mode { room, mode } = &self.kind {
            return meta_with_mode(value, room, *mode).map_err(|e| {
                format!(
                    "The notification setting was not saved: River's room list in its storage \
                     can't be read by this app ({e}), so it stays as it was."
                )
            });
        }
        if let Kind::Order { order } = &self.kind {
            return meta_with_order(value, order).map_err(|e| {
                format!(
                    "The room order was not saved: River's room list in its storage can't be \
                     read by this app ({e}), so it stays as it was."
                )
            });
        }
        if let Kind::Read {
            mark, known, state, ..
        } = &self.kind
        {
            return slot_with_marker(value, mark, known, state.as_deref()).map_err(|e| {
                format!(
                    "The read position was not saved: the room in River's storage can't be \
                     read by this app ({e}), so it stays as it was."
                )
            });
        }
        if let Kind::Leave { room, identity, .. } = &self.kind {
            return if self.step == Step::Slot {
                // Joined again since (another invitation, or the web UI), under another key:
                // that room is not the one left, and is left alone.
                if let (Some(mine), Some(bytes)) = (identity, value)
                    && let Ok(StoredRoomSlot::Present(stored)) = decode_room_slot(bytes)
                    && stored.self_verifying_key().is_some_and(|k| k != **mine)
                {
                    return Err("You have joined this room again since, so it was not \
                                left. Nothing was changed."
                        .into());
                }
                tombstone_write(value)
            } else {
                meta_without_room(value, room).map_err(|e| {
                    format!(
                        "You left the room, but River's room list in its storage can't be read \
                         by this app ({e}), so River in your browser may still list it until it \
                         next saves. You can dismiss this."
                    )
                })
            };
        }
        let owner = self.owner().ok_or_else(unexpected)?;
        if self.step == Step::Meta {
            return meta_with_current_room(value, &owner).map_err(|e| {
                format!(
                    "The room is saved and shows here, but River's room list in its storage \
                     can't be read by this app ({e}), so River in your browser won't open the \
                     room first. Nothing else is affected; you can dismiss this."
                )
            });
        }
        if let Kind::Import {
            export,
            replace: true,
            ..
        } = &self.kind
        {
            return match identity::slot_with_identity(value, export)? {
                ImportWrite::Store(bytes) => Ok(Some(bytes)),
                ImportWrite::Unchanged => Ok(None),
                ImportWrite::Refuse(why) => Err(why),
            };
        }
        let room = self.room().ok_or_else(unexpected)?;
        if let Kind::Import { export, .. } = &self.kind {
            return match identity::add_room(value, room, export) {
                ImportWrite::Store(bytes) => Ok(Some(bytes)),
                ImportWrite::Unchanged => Ok(None),
                ImportWrite::Refuse(why) => Err(why),
            };
        }
        // Joining may overwrite a tombstone: accepting an invitation is an explicit rejoin, and
        // so is joining from a room's link, asked for after the room was left; refusing it would
        // leave a room once left with no way back from its link. (The web UI's join from the
        // viewer does not clear its own leave record, `removed_rooms`: a difference, not a model.)
        let over_tombstone = matches!(self.kind, Kind::Join { .. } | Kind::LinkJoin { .. });
        match reconcile_new_room(value, room, over_tombstone) {
            NewRoomWrite::Store(bytes) => Ok(Some(bytes)),
            NewRoomWrite::AlreadyStored => Ok(None),
            NewRoomWrite::Refuse(why) => Err(why),
        }
    }
}

/// Whether the store has space for what a task writes. Message history fills the same store and
/// gives way ([`super::history`]).
#[derive(Default)]
enum Space {
    #[default]
    Enough,
    /// The store refused the task's write of `bytes` bytes, saying `why`.
    Wanted {
        task: u64,
        bytes: usize,
        why: String,
    },
    /// The history was asked to give up space.
    Asked { task: u64, why: String },
}

/// The tasks, oldest first. Only the oldest one still working works.
#[derive(Default)]
pub struct Work {
    /// A carry finished with rooms in the store that are not read into the list yet. Outlives
    /// the task, which [`Work::forget_done`] drops before that read.
    carry_unread: bool,
    /// There is a message history that can give up space, so a refused write is not the end.
    pub(super) history_kept: bool,
    space: Space,
    tasks: VecDeque<Task>,
    /// The rooms joined from their link whose first message the room has not taken yet, kept
    /// on disk ([`super::link_pending`]): set when a [`Kind::LinkJoin`] finishes, cleared by
    /// [`super::outbox::Outbox::reconcile`] once the room holds the user's entry.
    pub(crate) link_pending: super::link_pending::LinkPending,
    next_id: u64,
    /// A task finished since the stored rooms were last read: read them now.
    reload: bool,
    /// The rooms (owner key bytes) the sent-message saves may add entries for: the rooms shown
    /// now. An add for any other room is dropped before it is written.
    dm_rooms: Vec<[u8; 32]>,
    /// The last request that went unanswered was a sent-message save's.
    expired_dm: bool,
    /// A fixed point of the jitter's range (0 to 1) for tests; random otherwise.
    jitter_unit: Option<f64>,
    /// Another delegate request than the working task's may be out ([`Work::set_delegate_shared`]).
    delegate_shared: bool,
    /// Earlier room-contract keys whose read was given up on, until their answer comes.
    late: HashMap<ContractInstanceId, Instant>,
    /// Read markers waiting their turn, by room: the furthest one asked for since the room's last
    /// write, and when it may be written ([`Work::mark_read`]).
    held_reads: HashMap<VerifyingKey, HeldRead>,
    /// When each room's last read marker write was dispatched (its first request went out).
    last_read_write: HashMap<VerifyingKey, Instant>,
    /// Rooms whose queued read marker task has not sent a request yet.
    read_unsent: HashSet<VerifyingKey>,
    /// How many times in a row each room's read marker could not be stored. A new marker, or a
    /// store that works, starts the count again.
    read_failures: HashMap<VerifyingKey, u32>,
}

/// The least time between two read marker writes for one room. The web UI saves a room at most
/// every `ROOM_SNAPSHOT_MIN_INTERVAL_MS`; a reader of a busy room moves the marker with every
/// message, and each write is a read and a store through the node.
pub const READ_WRITE_INTERVAL: Duration = Duration::from_secs(10);

/// The longest wait before a read marker that could not be stored is tried again: the wait
/// doubles from [`READ_WRITE_INTERVAL`] with each failure up to this.
const READ_RETRY_CEILING: Duration = Duration::from_secs(300);

/// How many failures in a row a read marker is held again after. Past it the marker is left
/// unwritten until a newer one is asked for, so a store that always refuses is not tried forever.
const READ_RETRIES: u32 = 6;

struct HeldRead {
    mark: MessageOrderKey,
    known: Known,
    state: Option<Box<ChatRoomStateV1>>,
    due: Instant,
    /// The window went away: written without waiting out the interval since the last write.
    flush: bool,
}

impl Work {
    fn push(&mut self, kind: Kind, step: Step) {
        self.next_id += 1;
        self.tasks.push_back(Task::new(self.next_id, kind, step));
    }

    /// A task refused before it started: shown as failed, with nothing to try again.
    fn refuse(&mut self, what: &str, why: String) {
        self.next_id += 1;
        let mut t = Task::new(self.next_id, Kind::Refused(what.to_owned()), Step::Get);
        t.fail(why, false);
        self.tasks.push_back(t);
    }

    /// Create a room. Refused at once (and shown as failed) if its name or nickname can't be
    /// used.
    pub fn create(&mut self, name: &str, nickname: &str, private: bool) {
        self.create_with(name, nickname, private, false);
    }

    /// [`Work::create`], open to anyone when `anyone_can_join` ([`create::new_room_with`]).
    pub fn create_with(
        &mut self,
        name: &str,
        nickname: &str,
        private: bool,
        anyone_can_join: bool,
    ) {
        self.create_with_options(name, nickname, private, anyone_can_join, false);
    }

    /// [`Work::create_with`], also marking the room `listed` in Discover when `list_in_discover`
    /// is set (`anyone_can_join && !private`).
    pub fn create_with_options(
        &mut self,
        name: &str,
        nickname: &str,
        private: bool,
        anyone_can_join: bool,
        list_in_discover: bool,
    ) {
        let owner = ed25519_dalek::SigningKey::from_bytes(&rand::random::<[u8; 32]>());
        match create::new_room_with_options(
            owner,
            name,
            nickname,
            private,
            anyone_can_join,
            list_in_discover,
        ) {
            Ok(plan) => self.push(Kind::Create(Box::new(plan)), Step::Slot),
            Err(why) => self.refuse(&format!("Creating “{}”", name.trim()), why),
        }
    }

    /// Carry rooms over from earlier chat delegates ([`super::carry`]), unless that is under way.
    pub fn carry(&mut self, mut carry: Carry) {
        if self.tasks.iter().any(|t| t.is_carry() && t.running()) {
            return;
        }
        // One that failed is done again by this one, with what it still had to undo.
        for task in &mut self.tasks {
            if let Kind::Carry(earlier) = &mut task.kind {
                carry.take_unranks(earlier);
            }
        }
        self.tasks.retain(|t| !t.is_carry());
        self.push(Kind::Carry(Box::new(carry)), Step::Walk);
    }

    /// Move `room` to its current contract key, which has no state on the network, from the
    /// earlier keys `candidates` (newest first), folding them into `local`, the copy the user holds
    /// ([`super::rekey`]). Also folds keys that did not answer last time into a key that now has
    /// state (a PUT of a contract that exists merges). False when a move of the room is under way.
    pub fn seed(
        &mut self,
        room: VerifyingKey,
        name: String,
        candidates: Vec<ContractInstanceId>,
        local: ChatRoomStateV1,
    ) -> bool {
        self.seed_owing(room, name, candidates, Vec::new(), local, None)
    }

    /// [`Work::seed`], with the earlier keys a merge is owed from (`owed`), and the state the
    /// current key has, if any (`held`).
    pub fn seed_owing(
        &mut self,
        room: VerifyingKey,
        name: String,
        candidates: Vec<ContractInstanceId>,
        owed: Vec<ContractInstanceId>,
        local: ChatRoomStateV1,
        held: Option<ChatRoomStateV1>,
    ) -> bool {
        if self
            .tasks
            .iter()
            .any(|t| t.is_seed() && t.running() && t.owner() == Some(room))
        {
            return false;
        }
        // A move that ended and was not taken yet is replaced.
        self.tasks
            .retain(|t| !(t.is_seed() && t.owner() == Some(room)));
        self.push(
            Kind::Seed {
                room,
                name,
                candidates,
                owed,
                local: Box::new(local),
                held: held.map(Box::new),
            },
            Step::Probe,
        );
        true
    }

    /// The moves of rooms to their current contract key that ended since the last call, taken
    /// off the list: the room, whether the node took it under the current key, and the earlier
    /// keys still to fold in. A move that did not end well is tried again by the session, after
    /// a wait; it is not shown (the room is followed under its earlier key meanwhile).
    pub fn take_seed_ends(&mut self) -> Vec<SeedEnd> {
        let mut out = Vec::new();
        self.tasks.retain_mut(|t| {
            if !t.is_seed() || t.running() {
                return true;
            }
            let Some(room) = t.owner() else {
                return false;
            };
            out.push(SeedEnd {
                room,
                // What a fold did not need to PUT is still carried ([`forward_or_done`]).
                moved: t.failed.is_none() && t.carried.is_none(),
                fold: t.is_fold(),
                unresolved: std::mem::take(&mut t.unresolved),
            });
            false
        });
        out
    }

    /// An answer from an earlier chat delegate (`from`). True when it was the working task's.
    pub fn on_predecessor(
        &mut self,
        from: &DelegateKey,
        answers: &[ChatDelegateResponseMsg],
    ) -> bool {
        let Some(t) = self.active() else {
            return false;
        };
        let Some((Out::Pred(ask), _)) = t.out.clone() else {
            return false;
        };
        let Kind::Carry(c) = &mut t.kind else {
            return false;
        };
        let mut taken = false;
        for answer in answers {
            if c.on_answer(&ask, from, answer) {
                taken = true;
                break;
            }
        }
        if !taken {
            return false;
        }
        t.out = None;
        if c.walked() {
            t.advance();
        }
        self.note_done();
        true
    }

    /// Join the room `pasted` invites to, as `nickname`. `shown` says whether a room is in the
    /// list already.
    pub fn join(&mut self, pasted: &str, nickname: &str, shown: &dyn Fn(&VerifyingKey) -> bool) {
        const WHAT: &str = "Joining a room";
        let invitation = match create::decode_invitation(pasted) {
            Ok(i) => i,
            Err(why) => return self.refuse(WHAT, why),
        };
        if let Err(why) = self.join_invitation(invitation, nickname, false, shown) {
            self.refuse(WHAT, why);
        }
    }

    /// Join the room `invitation` is for, as `nickname`, or say at once why it is not queued
    /// (nothing is shown as failed: the caller says it). The invitation is not checked for
    /// consistency here beyond what [`create::join`] does when the room is read.
    pub fn join_invitation(
        &mut self,
        invitation: Invitation,
        nickname: &str,
        only_new: bool,
        shown: &dyn Fn(&VerifyingKey) -> bool,
    ) -> Result<(), String> {
        if let Some(why) = create::join_refusal(nickname) {
            super::dm_invite::wipe_invitation(invitation);
            return Err(why);
        }
        if shown(&invitation.room) {
            // Joining writes the room into the store, and over a stored room only the web UI
            // can write without losing what it keeps there. The window opens such a room
            // instead of asking for this ([`crate::chat::Chat::submit_join`]); this is for an
            // invitation that reaches here some other way.
            super::dm_invite::wipe_invitation(invitation);
            return Err(
                "You are already a member of this room, so this invitation was not used.".into(),
            );
        }
        // Another join of this room, working, finished, or failed with Try again: a second one
        // would send a second join event.
        let earlier = self
            .tasks
            .iter()
            .filter(|t| t.owner() == Some(invitation.room) && !t.is_leave())
            .find_map(|t| {
                if t.step == Step::Done && t.failed.is_none() {
                    Some("You have just joined this room.")
                } else if t.running() {
                    Some("You're already joining this room.")
                } else if matches!(t.failed, Some((_, true))) && !t.join_over() {
                    Some(
                        "You're already joining this room: use Try again on it, or dismiss it \
                         first.",
                    )
                } else {
                    None
                }
            });
        if let Some(why) = earlier {
            super::dm_invite::wipe_invitation(invitation);
            return Err(why.into());
        }
        // A leave of this room that failed is over: it must not be tried again over the room
        // joined now. So is a join that failed with nothing to try again: it is replaced, not
        // shown beside the new one.
        self.tasks.retain(|t| {
            let over = if t.is_leave() {
                t.failed.is_some()
            } else {
                t.join_over()
            };
            !(over && t.owner() == Some(invitation.room))
        });
        self.push(
            Kind::Join {
                invitation: Box::new(invitation),
                nickname: nickname.trim().to_owned(),
                only_new,
                // The one join that must be new is from a message, which asks for no nickname.
                generated: only_new,
                plan: None,
            },
            Step::Get,
        );
        Ok(())
    }

    /// Join the open room `room` from its link, as `nickname`, with a fresh member key (the web
    /// UI's join from the room viewer). Refused at once, as a failed row, when it is in the list
    /// already or joined by another task; whether the room admits this way is decided when it is
    /// read ([`create::link_join`]).
    pub fn link_join(
        &mut self,
        room: VerifyingKey,
        nickname: Option<&str>,
        shown: &dyn Fn(&VerifyingKey) -> bool,
    ) {
        const WHAT: &str = "Joining a room";
        if let Some(why) = nickname.and_then(create::join_refusal) {
            return self.refuse(WHAT, why);
        }
        if shown(&room) {
            // The web UI's `AlreadyMember`: a second key in a room is never made.
            return self.refuse(WHAT, "You are already in this room.".into());
        }
        let earlier = self
            .tasks
            .iter()
            .filter(|t| t.owner() == Some(room) && !t.is_leave())
            .find_map(|t| {
                if t.step == Step::Done && t.failed.is_none() {
                    Some("You have just joined this room.")
                } else if t.running() {
                    Some("You're already joining this room.")
                } else if matches!(t.failed, Some((_, true))) && !t.join_over() {
                    Some(
                        "You're already joining this room: use Try again on it, or dismiss it \
                         first.",
                    )
                } else {
                    None
                }
            });
        if let Some(why) = earlier {
            return self.refuse(WHAT, why.into());
        }
        self.tasks.retain(|t| {
            let over = if t.is_leave() {
                t.failed.is_some()
            } else {
                t.join_over()
            };
            !(over && t.owner() == Some(room))
        });
        let key = ed25519_dalek::SigningKey::from_bytes(&rand::random::<[u8; 32]>());
        // None keeps the nickname generated from the key, as the web UI's `nickname_for`.
        let nickname = nickname.map(|n| n.trim().to_owned());
        self.push(
            Kind::LinkJoin {
                room,
                key,
                nickname,
                plan: None,
            },
            Step::Get,
        );
    }

    /// Leave `room`, which the screen calls `name`. Nothing is queued when it is being left
    /// already. Returns whether anything was.
    pub fn leave(
        &mut self,
        room: VerifyingKey,
        name: String,
        identity: Option<VerifyingKey>,
    ) -> bool {
        if self.leaving(&room) {
            return false;
        }
        // A read marker held for the room has no use any more.
        self.held_reads.remove(&room);
        self.read_failures.remove(&room);
        // An earlier leave that failed is replaced by this one, not shown beside it.
        self.tasks
            .retain(|t| !(t.is_leave() && t.owner() == Some(room) && t.failed.is_some()));
        self.push(
            Kind::Leave {
                room,
                name,
                identity: identity.map(Box::new),
            },
            Step::Slot,
        );
        true
    }

    /// Whether `room` is being left, or was left and the stored rooms have not been read since.
    /// A leave that failed does not count: before its tombstone was stored the room is still
    /// the user's (the stored rooms are read again to show it), and after, a read finds the
    /// tombstone.
    pub fn leaving(&self, room: &VerifyingKey) -> bool {
        self.tasks.iter().any(|t| {
            matches!(&t.kind, Kind::Leave { room: r, .. } if r == room) && t.failed.is_none()
        })
    }

    /// Import the identity `pasted` holds. Without `replace` it adds the room (refused if one
    /// is shown); with it, it swaps the identity of the room the store holds. `shown` says
    /// whether a room is in the list already.
    pub fn import_identity(
        &mut self,
        pasted: &IdentityToken,
        replace: bool,
        shown: &dyn Fn(&VerifyingKey) -> bool,
    ) {
        const WHAT: &str = "Importing your ID";
        let export = match identity::parse_token(&pasted.0) {
            Ok(e) => e,
            Err(why) => return self.refuse(WHAT, why),
        };
        let owner = export.room_owner;
        if shown(&owner) && !replace {
            return self.refuse(
                WHAT,
                "You already have this room. Import again and choose to replace your identity in it."
                    .into(),
            );
        }
        // Another create, join or import of this room, working or waiting for Try again: a
        // second one would race it for the same slot.
        // A leave of the room is not "another change" here: tasks run one at a time, so an import
        // queued behind a leave runs after it and finds its tombstone (an explicit rejoin).
        let earlier = self
            .tasks
            .iter()
            .filter(|t| t.owner() == Some(owner) && !t.is_leave())
            .find_map(|t| {
            if t.running() {
                Some("This room is being changed: wait for that to finish first.")
            } else if matches!(t.failed, Some((_, true))) {
                Some("This room has a change that failed: use Try again on it, or dismiss it first.")
            } else {
                None
            }
        });
        if let Some(why) = earlier {
            return self.refuse(WHAT, why.into());
        }
        // A leave of this room that failed is over when the room is added again: it must not be
        // tried again over it. A replace keeps the row: the user still meant to leave, and a retry
        // does not tombstone a room whose identity changed since.
        if !replace {
            self.tasks
                .retain(|t| !(t.is_leave() && t.owner() == Some(owner) && t.failed.is_some()));
        }
        let step = if replace { Step::Slot } else { Step::Get };
        self.push(
            Kind::Import {
                export: Box::new(export),
                replace,
                plan: None,
            },
            step,
        );
    }

    /// Store `mode` as `room`'s notification mode. A save still waiting to start for the same
    /// room is changed instead of queueing another, so picking quickly writes the last pick.
    pub fn set_mode(&mut self, room: VerifyingKey, mode: NotificationMode) {
        if let Some(Task {
            kind: Kind::Mode { mode: queued, .. },
            ..
        }) = self.tasks.iter_mut().rev().find(|t| {
            matches!(&t.kind, Kind::Mode { room: r, .. } if *r == room)
                && t.running()
                && t.out.is_none()
                && t.phase == Phase::Read
        }) {
            *queued = mode;
            return;
        }
        self.push(Kind::Mode { room, mode }, Step::Meta);
        // Nothing here changes what the stored rooms say beyond what the screen already shows.
        if let Some(t) = self.tasks.back_mut() {
            t.reload_asked = true;
        }
    }

    /// The modes chosen and still being stored: they override what the store says, which is
    /// older. One that failed is not here: it was not saved, so the store's word stands.
    pub fn pending_modes(&self) -> Vec<(VerifyingKey, NotificationMode)> {
        self.tasks
            .iter()
            .filter(|t| t.running())
            .filter_map(|t| match &t.kind {
                Kind::Mode { room, mode } => Some((*room, *mode)),
                _ => None,
            })
            .collect()
    }

    /// The mode saves that ended since the last call: the room, the mode, and whether it was
    /// stored (else it failed and the store still holds what it did). Each is reported once.
    pub fn settle_modes(&mut self) -> Vec<(VerifyingKey, NotificationMode, bool)> {
        let mut out = Vec::new();
        for t in &mut self.tasks {
            let Kind::Mode { room, mode } = &t.kind else {
                continue;
            };
            if t.settled || t.running() {
                continue;
            }
            t.settled = true;
            out.push((*room, *mode, t.failed.is_none()));
        }
        out
    }

    /// Store `order`, the room list as shown, as the room order. A save still waiting to start
    /// is replaced by this one (the order shown is the whole order), so moving quickly writes the
    /// last arrangement.
    pub fn set_order(&mut self, order: Vec<VerifyingKey>) {
        if let Some(Task {
            kind: Kind::Order { order: queued },
            ..
        }) = self
            .tasks
            .iter_mut()
            .rev()
            .find(|t| t.is_order() && t.running() && t.out.is_none() && t.phase == Phase::Read)
        {
            *queued = order;
            return;
        }
        self.push(Kind::Order { order }, Step::Meta);
        // Nothing here changes what the stored rooms say beyond what the screen already shows.
        if let Some(t) = self.tasks.back_mut() {
            t.reload_asked = true;
        }
    }

    /// The order chosen and still being stored: it overrides what a read of the store says,
    /// which is older. One that failed is not here, so the store's word stands.
    pub fn pending_order(&self) -> Option<Vec<VerifyingKey>> {
        self.tasks.iter().rev().find_map(|t| match &t.kind {
            Kind::Order { order } if t.running() => Some(order.clone()),
            _ => None,
        })
    }

    /// The user has read `room` up to `mark` (a place in the room, with `known` the places of the
    /// messages this app holds). Written to the room's slot at once if the room's last write was
    /// longer ago than [`READ_WRITE_INTERVAL`], else held and written when that has passed; marks
    /// that come meanwhile are folded into the held one, the furthest kept. So a reader of a busy
    /// room causes one write per interval, and a marker never moves back.
    pub fn mark_read(
        &mut self,
        room: VerifyingKey,
        mark: MessageOrderKey,
        known: Known,
        state: Option<Box<ChatRoomStateV1>>,
        now: Instant,
    ) {
        // A newer marker is a fresh start for a room whose writes had been failing.
        self.read_failures.remove(&room);
        match self.held_reads.get_mut(&room) {
            Some(held) => {
                if mark > held.mark {
                    held.mark = mark;
                    held.known = known;
                    held.state = state;
                }
            }
            None => {
                let due = self
                    .last_read_write
                    .get(&room)
                    .map_or(now, |at| (*at + READ_WRITE_INTERVAL).max(now));
                self.held_reads.insert(
                    room,
                    HeldRead {
                        mark,
                        known,
                        state,
                        due,
                        flush: false,
                    },
                );
            }
        }
    }

    /// Start the writes of the held read markers that are due.
    fn release_reads(&mut self, now: Instant) {
        // One read task per room, queued or working: a newer marker stays held (and is folded
        // into by [`Work::mark_read`]) until that one has ended, and the interval counts from
        // when the last write was dispatched.
        let busy: HashSet<VerifyingKey> = self
            .tasks
            .iter()
            .filter_map(|t| match &t.kind {
                Kind::Read { room, .. } => Some(*room),
                _ => None,
            })
            .collect();
        let due: Vec<VerifyingKey> = self
            .held_reads
            .iter()
            .filter(|(room, h)| {
                h.due <= now
                    && !busy.contains(*room)
                    && (h.flush
                        || self
                            .last_read_write
                            .get(*room)
                            .is_none_or(|at| *at + READ_WRITE_INTERVAL <= now))
            })
            .map(|(room, _)| *room)
            .collect();
        for room in due {
            let Some(HeldRead {
                mark, known, state, ..
            }) = self.held_reads.remove(&room)
            else {
                continue;
            };
            self.read_unsent.insert(room);
            self.push(
                Kind::Read {
                    room,
                    mark,
                    known,
                    state,
                },
                Step::Slot,
            );
            if let Some(t) = self.tasks.back_mut() {
                t.reload_asked = true;
            }
        }
    }

    /// Make every held read marker due now, not after the interval: the window went away, and
    /// what is held only lives here (the next [`Work::next_request`] starts the writes).
    pub fn release_all_reads(&mut self, now: Instant) {
        for held in self.held_reads.values_mut() {
            held.due = now;
            held.flush = true;
        }
    }

    /// Whether a read marker is held for `room`, or being written.
    #[cfg(test)]
    pub(super) fn read_held(&self, room: &VerifyingKey) -> bool {
        self.held_reads.contains_key(room)
    }

    /// Change the sent-message store by `ops` (one write at a time: nothing is queued while
    /// another is). False when one is already queued or working.
    pub fn dm_save(&mut self, ops: Vec<DmOp>, listed: bool) -> bool {
        if self.has_dm() || ops.is_empty() {
            return false;
        }
        self.push(Kind::DmSave { ops, listed }, Step::Meta);
        // Nothing here changes what the stored rooms say.
        if let Some(t) = self.tasks.back_mut() {
            t.reload_asked = true;
        }
        true
    }

    /// The rooms shown now: a sent-message save adds entries only for these.
    pub fn set_dm_rooms(&mut self, rooms: Vec<[u8; 32]>) {
        self.dm_rooms = rooms;
    }

    /// Ask for the stored rooms to be read again.
    pub fn ask_reload(&mut self) {
        self.reload = true;
    }

    /// Whether the request that last went unanswered was a sent-message save's.
    pub fn expired_dm(&self) -> bool {
        self.expired_dm
    }

    #[cfg(test)]
    fn fix_jitter(&mut self, unit: f64) {
        self.jitter_unit = Some(unit);
    }

    /// Whether a sent-message write is queued or working.
    pub fn has_dm(&self) -> bool {
        self.tasks.iter().any(Task::is_dm)
    }

    /// The sent-message writes that ended since the last call, each once. Their tasks go.
    pub fn take_dm_ends(&mut self) -> Vec<DmEnd> {
        let mut ends = Vec::new();
        self.tasks.retain_mut(|t| {
            if !t.is_dm() || t.running() {
                return true;
            }
            let ok = t.failed.is_none();
            let Kind::DmSave { ops, .. } = &t.kind else {
                return true;
            };
            let (mut added, mut removed, mut archived) = (Vec::new(), Vec::new(), Vec::new());
            let mut dropped_archive = Vec::new();
            for op in ops {
                match op {
                    // An add left out for a room that is gone is not one the store holds.
                    DmOp::Add { key, .. } if t.dm_dropped.contains(key) => {}
                    DmOp::Add { key, .. } => added.push(*key),
                    DmOp::Remove { key } => removed.push(*key),
                    DmOp::Archive(op) if t.dm_archive_dropped.contains(op) => {
                        dropped_archive.push(*op)
                    }
                    DmOp::Archive(op) => archived.push(*op),
                }
            }
            ends.push(DmEnd {
                ok,
                added,
                removed,
                archived,
                archive_skipped: std::mem::take(&mut t.dm_archive_skipped),
                archive_dropped: dropped_archive,
                evicted: std::mem::take(&mut t.dm_evicted),
                refusal: t.dm_refusal.take(),
            });
            false
        });
        ends
    }

    /// The imports that finished since the last call: the room, the imported identity, and the
    /// nickname the token carries, if any. Each is reported once.
    pub fn take_done_imports(&mut self) -> Vec<ImportDone> {
        let mut out = Vec::new();
        for t in &mut self.tasks {
            let Kind::Import {
                export, replace, ..
            } = &t.kind
            else {
                continue;
            };
            if t.settled || t.step != Step::Done || t.failed.is_some() {
                continue;
            }
            t.settled = true;
            out.push(ImportDone {
                fetched: !*replace,
                room: export.room_owner,
                identity: export.signing_key.verifying_key(),
                nickname: identity::nickname_of(export),
            });
        }
        out
    }

    /// The rooms whose leave finished since the last call, each once. A leave that failed is
    /// not here, and a leave tried again is reported again when it ends well.
    pub fn take_done_leaves(&mut self) -> Vec<VerifyingKey> {
        let mut out = Vec::new();
        for t in &mut self.tasks {
            if !t.is_leave() || t.settled || t.step != Step::Done || t.failed.is_some() {
                continue;
            }
            let Some(room) = t.owner() else {
                continue;
            };
            t.settled = true;
            out.push(room);
        }
        out
    }

    /// Go on with the join `id` as `nickname`, when it stopped because a member of the room uses
    /// the one it had ([`WorkState::NameTaken`]): the room is read again and checked again.
    pub fn join_as(&mut self, id: u64, nickname: &str) -> bool {
        let Some(t) = self.tasks.iter_mut().find(|t| t.id == id && t.name_taken) else {
            return false;
        };
        if let Some(why) = create::join_refusal(nickname) {
            t.failed = Some((why, true));
            return true;
        }
        let typed = nickname.trim().to_owned();
        match &mut t.kind {
            Kind::Join {
                nickname,
                generated,
                ..
            } => {
                *nickname = typed;
                *generated = false;
            }
            Kind::LinkJoin { nickname, .. } => *nickname = Some(typed),
            _ => return false,
        }
        self.retry(id)
    }

    /// Try a failed task again from the step it failed at.
    pub fn retry(&mut self, id: u64) -> bool {
        let Some(t) = self.tasks.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if !matches!(t.failed, Some((_, true))) {
            return false;
        }
        t.failed = None;
        t.name_taken = false;
        t.settled = false;
        t.reload_asked = t.is_mode();
        t.reconnects = 0;
        t.conflicts = 0;
        t.out = None;
        t.phase = Phase::Read;
        // Carrying rooms over reads every earlier delegate again.
        if let Kind::Carry(c) = &mut t.kind {
            c.restart();
            t.step = Step::Walk;
        }
        // Moving a room reads its earlier keys again (a PUT that failed is built again from what
        // they hold now).
        t.probe = None;
        t.carried = None;
        t.probe_began = None;
        t.absent.clear();
        if t.is_seed() {
            t.step = Step::Probe;
        }
        // A join reads the room again, so what it sends is built against the room as it is now,
        // with the time it is sent, when it failed before its UPDATE, or when the node refused
        // the UPDATE (the room may have filled up or banned the invitee since; whether to send
        // at all is decided from the room, so reading it again can't join twice). When the
        // UPDATE's outcome is unknown (no answer, or an error that says nothing about it), the
        // same join goes again: the node may hold it, and the same message id can't show twice.
        let refused = std::mem::take(&mut t.refused);
        if let Kind::Join { plan, .. } | Kind::LinkJoin { plan, .. } = &mut t.kind
            && (matches!(t.step, Step::Get | Step::Probe | Step::Forward | Step::Slot)
                || (t.step == Step::Update && refused))
        {
            *plan = None;
            t.step = Step::Get;
        }
        // An import that adds a room reads it again, as a join does. One that replaces an
        // identity has nothing to read: it works out its write from the slot again.
        if let Kind::Import {
            replace: false,
            plan,
            ..
        } = &mut t.kind
            && matches!(t.step, Step::Get | Step::Probe | Step::Forward | Step::Slot)
        {
            *plan = None;
            t.step = Step::Get;
        }
        true
    }

    /// Fail every task still working with nothing out, with `why` and no Try again: River has
    /// moved on and this build writes nothing more ([`super::generation`]). A task with a
    /// request out keeps it until its answer or its deadline, so that answer is never taken
    /// for another's; it is failed here the next time. True when anything failed.
    pub fn halt(&mut self, why: &str) -> bool {
        let mut changed = false;
        for t in &mut self.tasks {
            if t.running() && t.out.is_none() {
                t.fail(why, false);
                changed = true;
            }
        }
        // A leave halted before its tombstone shows its room again.
        self.note_done();
        changed
    }

    /// Drop a failed or finished task. A working one stays: its request may be out.
    pub fn dismiss(&mut self, id: u64) -> bool {
        let before = self.tasks.len();
        self.tasks.retain(|t| t.id != id || t.running());
        self.tasks.len() != before
    }

    /// The task that works now: the one with a request out, else the oldest the user asked for,
    /// else the oldest background one (carrying rooms over, moving one to its current key). So
    /// a create, join or leave goes ahead of the background work at its next request instead of
    /// waiting for it to end.
    fn active_index(&self) -> Option<usize> {
        let running = |t: &Task| t.running();
        self.tasks
            .iter()
            .position(|t| running(t) && t.out.is_some())
            .or_else(|| {
                self.tasks
                    .iter()
                    .position(|t| running(t) && !t.is_background())
            })
            .or_else(|| self.tasks.iter().position(running))
    }

    fn active(&mut self) -> Option<&mut Task> {
        let i = self.active_index()?;
        self.tasks.get_mut(i)
    }

    fn active_ref(&self) -> Option<&Task> {
        self.tasks.get(self.active_index()?)
    }

    /// Whether another delegate request than the working task's may be out: the session's
    /// signing key sweep or read of the stored rooms. Set by the session before it hands an
    /// error to [`Work::on_error`].
    pub fn set_delegate_shared(&mut self, shared: bool) {
        self.delegate_shared = shared;
    }

    /// Whether a read of an earlier room-contract key was given up on and may still answer, so an
    /// error that names nothing could be its.
    pub fn has_late(&self) -> bool {
        !self.late.is_empty()
    }

    /// Whether a task is working: the stored rooms are not read meanwhile.
    pub fn busy(&self) -> bool {
        self.active_ref().is_some()
    }

    /// Whether the working task has a request out whose answer or error another request's could
    /// be taken for. A read of an earlier chat delegate is not one: its answers name that
    /// delegate, its errors are typed delegate errors (an error that names nothing is never a
    /// delegate's: a delegate runs on the node itself, with no ring), and an `Unhandled` is taken
    /// for it only when nothing else is out. So contract reads may go beside it; other delegate
    /// requests may not: the signing key sweep and the read of the stored rooms wait while a task
    /// works ([`Work::busy`]), and a typed error is taken for the read only when neither is out
    /// ([`Work::set_delegate_shared`]).
    pub fn has_out(&self) -> bool {
        self.active_ref().is_some_and(|t| {
            t.out
                .as_ref()
                .is_some_and(|(o, _)| !matches!(o, Out::Pred(_)))
        })
    }

    /// Whether a task is working on the room owned by `owner`, so nothing else may be sent to
    /// it: an answer names only the room, and the task's must not be taken for another's. A fold
    /// reading earlier keys does not hold its room, which is live: only its PUT does.
    pub fn holds(&self, owner: &VerifyingKey) -> bool {
        self.active_ref()
            .filter(|t| !(t.is_fold() && t.step == Step::Probe))
            .and_then(Task::owner)
            == Some(*owner)
    }

    /// The room the working task folds earlier keys into, when it has its current key already.
    pub fn folding(&self) -> Option<VerifyingKey> {
        self.active_ref()
            .filter(|t| t.is_fold())
            .and_then(Task::owner)
    }

    /// Whether a read of the stored rooms is wanted because a task finished, without clearing it.
    pub fn reload_pending(&self) -> bool {
        self.reload
    }

    /// Whether to read the stored rooms now, because a task finished. Asking clears it.
    pub fn take_reload(&mut self) -> bool {
        std::mem::take(&mut self.reload)
    }

    /// The connection is gone, and with it whatever was out. Each step starts again from its
    /// beginning on the next one.
    pub fn connection_lost(&mut self) {
        self.late.clear();
        for t in &mut self.tasks {
            t.out = None;
            t.wipe();
        }
    }

    /// The working task's next request, if it has none out. `reading` says the stored rooms
    /// are being read: no task request goes out until that is done.
    pub fn next_request(&mut self, reading: bool, now: Instant) -> Option<ClientRequest<'static>> {
        let request = self.next_request_inner(reading, now);
        if request.is_some()
            && let Some(Kind::Read { room, .. }) = self.active_ref().map(|t| &t.kind)
        {
            let room = *room;
            if self.read_unsent.remove(&room) {
                self.last_read_write.insert(room, now);
            }
        }
        request
    }

    fn next_request_inner(
        &mut self,
        reading: bool,
        now: Instant,
    ) -> Option<ClientRequest<'static>> {
        if reading || !matches!(self.space, Space::Enough) {
            return None;
        }
        let unit = self.jitter_unit.unwrap_or_else(rand::random::<f64>);
        self.release_reads(now);
        let t = self.active()?;
        if t.out.is_some() {
            return None;
        }
        match t.cool {
            Cool::No => {}
            // A write that lost the race waits a little, so the other writer can finish. The
            // wait is spread by plus or minus a fifth, so writers that lost together do not
            // meet again together.
            Cool::Wanted => {
                let wait = CONFLICT_WAIT_FIRST
                    .saturating_mul(1u32 << t.conflicts.saturating_sub(1).min(8))
                    .min(CONFLICT_WAIT_MAX)
                    .mul_f64(0.8 + 0.4 * unit.clamp(0.0, 1.0));
                t.cool = Cool::Until(now + wait);
                return None;
            }
            Cool::Until(at) if now < at => return None,
            Cool::Until(_) => t.cool = Cool::No,
        }
        // Reading earlier keys may be over: go on to the PUT (in this same call), or end.
        if t.step == Step::Probe {
            settle_probe(t, now);
            if !t.running() || t.step != Step::Probe && t.step != Step::Forward {
                return None;
            }
        }
        let owner = t.owner();
        let (out, request) = match (t.step, &mut t.kind) {
            (Step::Walk, Kind::Carry(c)) => {
                let began = *c.began.get_or_insert(now);
                if now.saturating_duration_since(began) >= WALK_BUDGET {
                    c.stop("reading the earlier versions took too long".to_owned());
                }
                let Some(ask) = c.next_ask() else {
                    t.advance();
                    return None;
                };
                let request = ask.to_request();
                (Out::Pred(ask), request)
            }
            (Step::Slot, Kind::Carry(c)) => {
                let Some(key) = c.write().map(|w| w.key()) else {
                    t.advance();
                    return None;
                };
                match &t.phase {
                    Phase::Read => (
                        Out::Read(key.clone()),
                        delegate::versioned(&delegate::Versioned::Read(key)),
                    ),
                    Phase::Store { value, generation } => (
                        Out::Store(key.clone()),
                        delegate::versioned(&delegate::Versioned::Store {
                            key,
                            value: value.clone(),
                            generation: *generation,
                        }),
                    ),
                }
            }
            (Step::Probe, _) => {
                let Some(Ok(id)) = t.probe.as_mut().map(|p| p.next_read()) else {
                    return None;
                };
                (
                    Out::Contract(id),
                    ClientRequest::ContractOp(ContractRequest::Get {
                        key: id,
                        return_contract_code: false,
                        subscribe: false,
                        blocking_subscribe: false,
                    }),
                )
            }
            (Step::Forward, _) => {
                let (Some(owner), Some(state)) = (owner, t.carried.as_deref()) else {
                    t.fail("Something unexpected went wrong.", true);
                    return None;
                };
                match rekey::put_forward(&owner, state) {
                    Ok(put) => (
                        Out::Contract(*create::contract_key(&owner).id()),
                        ClientRequest::ContractOp(put),
                    ),
                    Err(e) => {
                        t.fail(
                            format!(
                                "The room's copy from an earlier version of River can't be moved: {e}"
                            ),
                            false,
                        );
                        return None;
                    }
                }
            }
            (Step::Get, _) => {
                let id = *create::contract_key(&owner?).id();
                (
                    Out::Contract(id),
                    ClientRequest::ContractOp(ContractRequest::Get {
                        key: id,
                        return_contract_code: false,
                        subscribe: false,
                        blocking_subscribe: false,
                    }),
                )
            }
            (Step::Slot | Step::Meta, _) => {
                let key = if let Kind::Read { room, .. } = &t.kind {
                    room_storage_key(room)
                } else if t.step == Step::Slot {
                    room_storage_key(&owner?)
                } else if t.is_dm() {
                    dm_cache::KEY.to_vec()
                } else {
                    ROOMS_META_KEY.to_vec()
                };
                match &t.phase {
                    Phase::Read => (
                        Out::Read(key.clone()),
                        delegate::versioned(&delegate::Versioned::Read(key)),
                    ),
                    Phase::Store { value, generation } => (
                        Out::Store(key.clone()),
                        delegate::versioned(&delegate::Versioned::Store {
                            key,
                            value: value.clone(),
                            generation: *generation,
                        }),
                    ),
                }
            }
            (Step::Put, Kind::Create(plan)) => (
                Out::Contract(*plan.room.contract_key.id()),
                ClientRequest::ContractOp(plan.put()),
            ),
            (Step::Update, Kind::Join { plan: Some(p), .. }) => {
                let Some(delta) = &p.delta else {
                    t.advance();
                    return None;
                };
                let mut bytes = Vec::new();
                if let Err(e) = ciborium::ser::into_writer(delta, &mut bytes) {
                    t.fail(format!("The join could not be encoded: {e}"), false);
                    return None;
                }
                (
                    Out::Contract(*p.room.contract_key.id()),
                    ClientRequest::ContractOp(ContractRequest::Update {
                        key: p.room.contract_key,
                        data: UpdateData::Delta(StateDelta::from(bytes)),
                    }),
                )
            }
            _ => return None,
        };
        t.out = Some((out, now));
        Some(request)
    }

    /// A chat delegate answer. True when it was the working task's.
    pub fn on_delegate(&mut self, answer: &ChatDelegateResponseMsg) -> bool {
        let rooms = self.dm_rooms.clone();
        let history_kept = self.history_kept;
        let mut space = Space::Enough;
        let Some(t) = self.active() else {
            return false;
        };
        let Some((out, _)) = t.out.clone() else {
            return false;
        };
        if t.is_dm() {
            t.dm_rooms = rooms;
        }
        match (&out, answer) {
            (
                Out::Read(key),
                ChatDelegateResponseMsg::GetVersionedResponse {
                    key: k,
                    value,
                    generation,
                },
            ) if k.as_bytes() == key.as_slice() => match t.decide(value.as_deref()) {
                Ok(Some(bytes)) => {
                    t.out = None;
                    t.phase = Phase::Store {
                        value: bytes,
                        generation: *generation,
                    };
                }
                // Nothing to store: the room is already there, or the meta already opens it.
                Ok(None) => {
                    if let Kind::Carry(c) = &mut t.kind {
                        c.written(false);
                    }
                    t.advance()
                }
                // A carry's write it can't work out is said, with Try again (it reads
                // everything again); the others' refusals do not change by trying again.
                Err(why) => {
                    let retry = t.is_carry();
                    t.fail(why, retry)
                }
            },
            (Out::Store(key), ChatDelegateResponseMsg::CasStoreResponse { key: k, result })
                if k.as_bytes() == key.as_slice() =>
            {
                match result {
                    CasStoreResult::Stored { .. } => {
                        if let Kind::Carry(c) = &mut t.kind {
                            c.written(true);
                        }
                        t.advance()
                    }
                    // Another writer stored first: read what it stored and work from that.
                    CasStoreResult::Conflict { .. } => {
                        t.out = None;
                        t.wipe();
                        t.conflicts += 1;
                        if t.is_dm() {
                            t.cool = Cool::Wanted;
                        }
                        if t.conflicts >= CAS_ATTEMPTS {
                            t.fail(
                                "River's storage kept changing while the room was being saved.",
                                true,
                            );
                        }
                    }
                    CasStoreResult::Failed(e) => {
                        let why = format!("River's storage on this computer refused: {e}");
                        if history_kept && !std::mem::replace(&mut t.space_asked, true) {
                            space = Space::Wanted {
                                task: t.id,
                                bytes: match &t.phase {
                                    Phase::Store { value, .. } => value.len(),
                                    Phase::Read => 0,
                                },
                                why,
                            };
                            t.out = None;
                            t.wipe();
                        } else {
                            t.fail(why, true)
                        }
                    }
                }
            }
            _ => return false,
        }
        if matches!(self.space, Space::Enough) {
            self.space = space;
        }
        self.note_done();
        true
    }

    /// How many bytes a task needs space for, once per refusal. The answer comes through
    /// [`Work::space_made`], and no task goes on before it.
    pub fn space_wanted(&mut self) -> Option<usize> {
        match std::mem::take(&mut self.space) {
            Space::Wanted { task, bytes, why } => {
                self.space = Space::Asked { task, why };
                Some(bytes)
            }
            other => {
                self.space = other;
                None
            }
        }
    }

    /// Whether the history gave up space: the refused write is made again, or its task fails.
    /// Returns whether anything was waiting for this.
    pub fn space_made(&mut self, made: bool) -> bool {
        let Space::Asked { task, why } = std::mem::take(&mut self.space) else {
            return false;
        };
        if !made && let Some(t) = self.tasks.iter_mut().find(|t| t.id == task && t.running()) {
            t.fail(why, true);
            self.note_done();
        }
        true
    }

    /// A contract answer. True when it was the working task's.
    pub fn on_contract(&mut self, response: &ContractResponse) -> bool {
        self.on_contract_beside(response, &|_| false)
    }

    /// [`Work::on_contract`], when the session itself awaits an answer for some keys
    /// (`session_awaits`: a subscribe or a read of a room it follows, which during a move can be
    /// a key a move gave up reading). Such an answer is the session's: it is not taken as the
    /// late read's, whose entry stays, so an error naming nothing is still not blamed on others.
    pub fn on_contract_beside(
        &mut self,
        response: &ContractResponse,
        session_awaits: &dyn Fn(&ContractInstanceId) -> bool,
    ) -> bool {
        // An answer to a read of an earlier key given up on: nobody else asked for that key.
        let named = match response {
            ContractResponse::GetResponse { key, .. } => Some(*key.id()),
            ContractResponse::NotFound { instance_id } => Some(*instance_id),
            _ => None,
        };
        if let Some(id) = named
            && self.late.contains_key(&id)
            && !session_awaits(&id)
        {
            self.late.remove(&id);
            // The same key asked again (a probe tried again) takes it as its own answer: both
            // are GETs of one key. Otherwise it is nobody's.
            let awaited = self.active_ref().is_some_and(|t| {
                t.step == Step::Probe
                    && matches!(&t.out, Some((Out::Contract(out), _)) if *out == id)
            });
            if !awaited {
                return true;
            }
        }
        let Some(t) = self.active() else {
            return false;
        };
        let Some((Out::Contract(id), _)) = &t.out else {
            return false;
        };
        let id = *id;
        match (t.step, response) {
            (Step::Get, ContractResponse::GetResponse { key, state, .. }) if *key.id() == id => {
                match ciborium::de::from_reader::<ChatRoomStateV1, _>(state.as_ref()) {
                    Ok(state) => {
                        if !take_state(t, &state) {
                            return false;
                        }
                    }
                    Err(e) => t.fail(
                        format!("Freenet gave back a room this app can't read ({e})."),
                        true,
                    ),
                }
            }
            // The current key has no state: after a room-contract re-key the room may be under
            // an earlier key only. Read those, newest first ([`super::rekey`]).
            (Step::Get, ContractResponse::NotFound { instance_id })
                if *instance_id == id && t.probe.is_none() =>
            {
                let Some(owner) = t.owner() else {
                    return false;
                };
                let candidates = rekey::candidates_down_to(&owner, None);
                t.probe = Some(Box::new(Probe::new(
                    owner,
                    candidates,
                    ChatRoomStateV1::default(),
                    Policy::Newest,
                )));
                t.probe_began = None;
                t.out = None;
                t.step = Step::Probe;
            }
            (Step::Get, ContractResponse::NotFound { instance_id }) if *instance_id == id => {
                t.fail(NOT_FOUND, true)
            }
            (Step::Probe, ContractResponse::GetResponse { key, state, .. }) if *key.id() == id => {
                if let Some(p) = t.probe.as_mut() {
                    p.state(id, state.as_ref());
                }
                t.out = None;
            }
            (Step::Probe, ContractResponse::NotFound { instance_id }) if *instance_id == id => {
                if let Some(p) = t.probe.as_mut() {
                    p.absent(id);
                }
                t.absent.push(id);
                t.out = None;
            }
            (Step::Forward, ContractResponse::PutResponse { key }) if *key.id() == id => {
                match (&t.kind, t.carried.take()) {
                    // A join or an import goes on as if the current key had answered with it.
                    (
                        Kind::Join { .. } | Kind::LinkJoin { .. } | Kind::Import { .. },
                        Some(state),
                    ) => {
                        if !take_state(t, &state) {
                            return false;
                        }
                    }
                    _ => t.advance(),
                }
            }
            (Step::Put, ContractResponse::PutResponse { key }) if *key.id() == id => t.advance(),
            (Step::Update, ContractResponse::UpdateResponse { key, .. }) if *key.id() == id => {
                t.advance()
            }
            _ => return false,
        }
        self.note_done();
        true
    }

    /// An error from the node. `alone` says nothing but the working task could have caused an
    /// error that names nothing (no update owed, no subscribe or read out); `subscribing` says
    /// a subscribe of a room contract is out, which a `MissingContract` could answer as well.
    /// True when it was the working task's.
    pub fn on_error(
        &mut self,
        e: &ClientError,
        alone: bool,
        subscribing: &dyn Fn(&ContractInstanceId) -> bool,
    ) -> bool {
        // An error that names a read of an earlier key given up on is that read's: over.
        let late_named = match e.kind() {
            ErrorKind::RequestError(RequestError::ContractError(ContractError::Get {
                key,
                ..
            })) => Some(*key.id()),
            ErrorKind::RequestError(RequestError::ContractError(
                ContractError::MissingContract { key },
            )) => Some(*key),
            _ => None,
        };
        if let Some(id) = late_named
            && self.late.contains_key(&id)
            // The session's own subscribe or read of that key (a room followed under it): the
            // error is theirs.
            && !subscribing(&id)
            && !self
                .active_ref()
                .is_some_and(|t| matches!(&t.out, Some((Out::Contract(out), _)) if *out == id))
        {
            self.late.remove(&id);
            return true;
        }
        let shared = self.delegate_shared;
        let Some(t) = self.active() else {
            return false;
        };
        let Some((out, _)) = &t.out else {
            return false;
        };
        let short = |cause: &str| -> String { cause.chars().take(200).collect() };
        // An answer about this very request: the node refused it.
        let refused = matches!(
            (out, e.kind()),
            (
                Out::Contract(_),
                ErrorKind::RequestError(RequestError::ContractError(
                    ContractError::Update { .. } | ContractError::MissingContract { .. }
                ))
            )
        );
        // A read of an earlier chat delegate: while a task works nothing else asks a delegate, so
        // a delegate error is this read's. The node not holding it is the usual answer.
        if let Out::Pred(ask) = out {
            let ask = ask.clone();
            let why = match e.kind() {
                ErrorKind::RequestError(RequestError::DelegateError(DelegateError::Missing(k))) => {
                    if k == ask.delegate() {
                        None
                    } else {
                        // Another delegate's: never this read's.
                        return false;
                    }
                }
                // A typed delegate error that names no delegate is this read's only when no
                // other delegate request can be out (the signing key sweep, a read of the
                // stored rooms); otherwise it is left to them, and this read runs to its
                // deadline.
                ErrorKind::RequestError(RequestError::DelegateError(d)) if !shared => {
                    Some(d.to_string())
                }
                ErrorKind::Unhandled { cause } if alone && !shared => Some(short(cause)),
                _ => return false,
            };
            let Kind::Carry(c) = &mut t.kind else {
                return false;
            };
            t.out = None;
            match why {
                None => {
                    c.not_installed(ask.delegate());
                }
                Some(why) => c.stop(why),
            }
            if c.walked() {
                t.advance();
            }
            self.note_done();
            return true;
        }
        // Reading an earlier key: a failure of one read is not the task's; the next key is read.
        if let (Out::Contract(id), Step::Probe) = (out, t.step) {
            let id = *id;
            let absent = match e.kind() {
                ErrorKind::RequestError(RequestError::ContractError(ContractError::Get {
                    key,
                    ..
                })) if *key.id() == id => false,
                ErrorKind::RequestError(RequestError::ContractError(
                    ContractError::MissingContract { key },
                )) if *key == id => true,
                ErrorKind::EmptyRing
                | ErrorKind::PeerNotJoined
                | ErrorKind::Shutdown
                | ErrorKind::OperationError { .. }
                | ErrorKind::FailedOperation
                    if alone =>
                {
                    false
                }
                _ => return false,
            };
            if let Some(p) = t.probe.as_mut() {
                if absent {
                    p.absent(id);
                } else {
                    p.unknown(id);
                }
            }
            if absent {
                t.absent.push(id);
            }
            t.out = None;
            return true;
        }
        let why = match (out, e.kind()) {
            (Out::Contract(id), ErrorKind::RequestError(RequestError::ContractError(c))) => match c
            {
                ContractError::Put { key, cause } if key.id() == id && t.step == Step::Forward => {
                    format!(
                        "Freenet didn't take the room's copy from an earlier version of River: {}",
                        short(cause)
                    )
                }
                ContractError::Get { key, cause } if key.id() == id && t.step == Step::Get => {
                    format!("Couldn't read the room from Freenet: {}", short(cause))
                }
                ContractError::Put { key, cause } if key.id() == id && t.step == Step::Put => {
                    format!(
                        "The room is saved on this computer, but Freenet didn't take it: {}",
                        short(cause)
                    )
                }
                ContractError::Update { key, cause }
                    if key.id() == id && t.step == Step::Update =>
                {
                    format!("Freenet didn't take your join: {}", short(cause))
                }
                ContractError::MissingContract { key } if key == id && !subscribing(key) => {
                    "Freenet doesn't have this room.".to_owned()
                }
                _ => return false,
            },
            // While a task works, nothing else on the connection asks the chat delegate.
            // The session reconnects on this, which registers the store again. Only the chat
            // delegate's own `Missing` (the session's `chat_delegate_missing`); another key's
            // falls to the arm below.
            (
                Out::Read(_) | Out::Store(_),
                ErrorKind::RequestError(RequestError::DelegateError(DelegateError::Missing(key))),
            ) if key == delegate::chat_delegate_key() => {
                "River's storage went missing from this computer's Freenet, so the room \
                  wasn't saved. River is setting it up again: try again in a moment."
                    .to_owned()
            }
            (
                Out::Read(_) | Out::Store(_),
                ErrorKind::RequestError(RequestError::DelegateError(d)),
            ) => format!("River's storage on this computer refused: {d}"),
            (Out::Read(_) | Out::Store(_), ErrorKind::Unhandled { cause }) if alone => {
                format!("River's storage on this computer refused: {}", short(cause))
            }
            (
                _,
                ErrorKind::EmptyRing
                | ErrorKind::PeerNotJoined
                | ErrorKind::Shutdown
                | ErrorKind::OperationError { .. }
                | ErrorKind::FailedOperation,
            ) if alone => e.kind().to_string(),
            _ => return false,
        };
        t.fail(why, true);
        t.refused = refused;
        self.note_done();
        true
    }

    /// Whether the working task's request has gone unanswered past its deadline, so the
    /// connection must be dropped: its answer must not arrive late and be taken for a later
    /// request's. The task goes on on the next connection, or fails once it has cost
    /// [`MAX_RECONNECTS`] of them.
    pub fn expire(
        &mut self,
        delegate_wait: Duration,
        network_wait: Duration,
        now: Instant,
    ) -> bool {
        // A read of an earlier key given up on stops being waited for after a while, as a
        // room read given up on does (`Resyncs`, `Pace::resync_late`).
        self.late
            .retain(|_, at| now.saturating_duration_since(*at) < LATE_FOR);
        let Some(t) = self.active() else {
            return false;
        };
        let Some((out, at)) = &t.out else {
            return false;
        };
        let wait = match out {
            Out::Read(_) | Out::Store(_) | Out::Pred(_) => delegate_wait,
            Out::Contract(_) => network_wait,
        };
        if now.saturating_duration_since(*at) < wait {
            return false;
        }
        // An earlier key that does not answer is passed over without a new connection: its
        // answer names a key nothing else asks for, and is dropped when it comes
        // ([`Work::has_late`] covers an error that names nothing).
        if let (Out::Contract(id), Step::Probe) = (out, t.step) {
            let id = *id;
            t.out = None;
            if let Some(p) = t.probe.as_mut() {
                p.unknown(id);
            }
            self.late.insert(id, now);
            return false;
        }
        // An earlier delegate that does not answer stops the walk there (it may hold a newer
        // copy of any room): one new connection, so its answer can't be taken for another's,
        // and the rooms decided so far are still written. It does not count against the task.
        if matches!(out, Out::Pred(_)) {
            t.out = None;
            if let Kind::Carry(c) = &mut t.kind {
                c.stop("it did not answer".to_owned());
                t.advance();
            }
            self.expired_dm = false;
            self.note_done();
            return true;
        }
        t.out = None;
        t.wipe();
        t.reconnects += 1;
        // A save of sent messages may not cost the session more than one new connection: it is
        // tried again later on its own pace.
        let is_dm = t.is_dm();
        let limit = if is_dm { 1 } else { MAX_RECONNECTS };
        if t.reconnects > limit {
            t.fail("Freenet didn't answer.", true);
            self.note_done();
        }
        self.expired_dm = is_dm;
        true
    }

    /// A task that just finished asks for the stored rooms to be read, once.
    fn note_done(&mut self) {
        for t in &mut self.tasks {
            // A leave that failed before the tombstone was stored: the room was taken off the
            // screen, so the stored rooms are read to show it again.
            let restored = t.is_leave() && t.failed.is_some() && t.step == Step::Slot;
            // A carry that wrote nothing, and found no room another writer stored meanwhile, leaves
            // the store as it was read; reloading would only add an unnecessary store read that
            // can race with early user updates.
            let noop_carry = matches!(&t.kind, Kind::Carry(c) if c.carried == 0 && c.tombstones == 0 && c.taken == 0);
            if t.step == Step::Done
                && t.failed.is_none()
                && !t.reload_asked
                && let Kind::LinkJoin { room, .. } = &t.kind
            {
                self.link_pending.insert(*room);
            }
            if (t.step == Step::Done || restored) && !t.reload_asked && !t.is_seed() && !noop_carry
            {
                t.reload_asked = true;
                self.reload = true;
                self.carry_unread |= t.is_carry();
            }
        }
    }

    /// Whether no join task holds an invitation's key or secrets, for tests.
    #[cfg(test)]
    pub(crate) fn join_credentials_wiped(&self) -> bool {
        self.tasks.iter().all(|t| match &t.kind {
            Kind::Join {
                invitation, plan, ..
            } => {
                invitation.room_secrets.is_empty()
                    && invitation.invitee_signing_key.to_bytes() == [0; 32]
                    && plan.is_none()
            }
            Kind::LinkJoin { key, plan, .. } => key.to_bytes() == [0; 32] && plan.is_none(),
            _ => true,
        })
    }

    pub fn views(&self) -> Vec<WorkView> {
        // A mode that was saved needs no row; one still working or failed does. What the user
        // asked for is listed first, the app's own background work after it.
        let (asked, background): (Vec<&Task>, Vec<&Task>) =
            self.tasks.iter().partition(|t| !t.is_background());
        asked
            .into_iter()
            .chain(background)
            .filter(|t| !t.is_dm() && !t.is_read())
            .filter(|t| !((t.is_mode() || t.is_order() || t.is_leave()) && t.step == Step::Done))
            // A room order is stored too quickly to be worth a row; one that failed is said.
            .filter(|t| !(t.is_order() && t.failed.is_none()))
            .filter(|t| match &t.kind {
                // Carrying rooms over is shown while it works, and when it failed with something
                // to try again. Not once done (the rooms show), and not when River moved on
                // (halted: the newer build carries them). A move of a room only while it works:
                // the session tries one that failed again on its own. Never a fold into a key that
                // has the room already: it can be used meanwhile.
                Kind::Carry(_) => match &t.failed {
                    Some((_, retry)) => *retry,
                    None => t.step != Step::Done,
                },
                Kind::Seed { held, .. } => held.is_none() && t.running(),
                _ => true,
            })
            .map(Task::view)
            .collect()
    }

    /// Whether rooms of earlier River versions may still be missing from the list.
    pub fn older_rooms(&self) -> super::OlderRooms {
        use super::OlderRooms::{Failed, Looking, Settled};
        let carry = self.tasks.iter().find(|t| t.is_carry());
        if carry.is_some_and(|t| matches!(t.failed, Some((_, true)))) {
            Failed
        } else if self.carry_unread || carry.is_some_and(Task::running) {
            Looking
        } else {
            Settled
        }
    }

    /// The stored rooms were just read, and say which rooms there are: a finished leave has
    /// done its work (the read does not list the room, or a rejoin since put it back).
    pub fn rooms_read(&mut self) {
        self.carry_unread = false;
        self.tasks
            .retain(|t| !(t.is_leave() && t.step == Step::Done && t.failed.is_none()));
    }

    /// Drop finished tasks whose room is shown.
    pub fn forget_done(&mut self, shown: &dyn Fn(&VerifyingKey) -> bool, now: Instant) {
        // A read marker that ended is forgotten, but one that was not stored is held again, to be
        // tried after the usual interval: in a quiet room no later marker would carry it.
        let mut again = Vec::new();
        for mut t in std::mem::take(&mut self.tasks) {
            if t.is_read() && !t.running() {
                if t.failed.is_none() {
                    if let Kind::Read { room, .. } = &t.kind {
                        self.read_failures.remove(room);
                    }
                } else if matches!(t.failed, Some((_, true))) {
                    // `Task` has a destructor, so its kind is swapped out, not moved.
                    again.push(std::mem::replace(
                        &mut t.kind,
                        Kind::Order { order: Vec::new() },
                    ));
                }
            } else {
                self.tasks.push_back(t);
            }
        }
        for kind in again {
            if let Kind::Read {
                room,
                mark,
                known,
                state,
            } = kind
                && !self.leaving(&room)
            {
                let failures = {
                    let n = self.read_failures.entry(room).or_insert(0);
                    *n += 1;
                    *n
                };
                if failures > READ_RETRIES {
                    // Given up until a newer marker is asked for ([`Work::mark_read`]).
                    continue;
                }
                match self.held_reads.get_mut(&room) {
                    // A later marker is already waiting: it is further on, and carries its own.
                    Some(held) if held.mark >= mark => {}
                    Some(held) => {
                        held.mark = mark;
                        held.known = known;
                        held.state = state;
                    }
                    None => {
                        let wait =
                            (READ_WRITE_INTERVAL * 2u32.pow(failures - 1)).min(READ_RETRY_CEILING);
                        let due = now + wait;
                        self.held_reads.insert(
                            room,
                            HeldRead {
                                mark,
                                known,
                                state,
                                due,
                                flush: false,
                            },
                        );
                    }
                }
            }
        }
        self.tasks.retain(|t| !(t.is_read() && !t.running()));
        self.tasks.retain(|t| {
            !(t.step == Step::Done
                && t.failed.is_none()
                && !t.is_seed()
                && (t.is_mode()
                    || t.is_order()
                    || t.is_carry()
                    || (!t.is_leave() && t.owner().is_some_and(|o| shown(&o)))))
        });
    }
}

/// What a join or import says when no key holds the room.
const NOT_FOUND: &str = "Freenet couldn't find this room. It may be gone, or Freenet may not reach \
     it yet.";

/// A join or an import has read the room (`state`): build what it stores and sends, and go on.
/// False when the task is neither.
fn take_state(t: &mut Task, state: &ChatRoomStateV1) -> bool {
    match &mut t.kind {
        Kind::LinkJoin {
            room,
            key,
            nickname,
            plan,
        } => {
            // A nickname made for the user is cut to what this room allows, as for a join from
            // a message; one the user typed is not changed.
            let nick = match nickname {
                Some(typed) => Some(typed.clone()),
                None => {
                    let read = create::read_before_join(
                        *room,
                        key,
                        state,
                        create::contract_key(room),
                        Default::default(),
                    );
                    create::free_nickname(
                        &crate::chat::visual_fold::generate_default_nickname(&key.verifying_key()),
                        &state.configuration.configuration,
                        &|name| read.nickname_refused(name),
                    )
                }
            };
            let Some(nick) = nick else {
                t.fail(
                    "This room's nickname limit is too small for a generated nickname. Join again with a shorter nickname.",
                    false,
                );
                return true;
            };
            match create::link_join(
                *room,
                key.clone(),
                &nick,
                state,
                create::contract_key(room),
                crate::signed_time::now(),
            ) {
                Ok(p) => {
                    *plan = Some(Box::new(p));
                    t.advance();
                }
                Err(refusal) => t.refuse_join(refusal),
            }
        }
        Kind::Join {
            invitation,
            nickname,
            only_new,
            generated,
            plan,
        } => {
            let key = create::contract_key(&invitation.room);
            // A nickname made for the user (a join from a message) is cut to what this room
            // allows; one the user typed is not changed.
            let nick = if *generated {
                let read = create::read_before_join(
                    invitation.room,
                    &invitation.invitee_signing_key,
                    state,
                    key,
                    create::reached_secrets(invitation, state),
                );
                create::free_nickname(nickname, &state.configuration.configuration, &|name| {
                    read.nickname_refused(name)
                })
            } else {
                Some(nickname.clone())
            };
            let Some(nick) = nick else {
                t.fail(
                    "This room's nickname limit is too small for a generated nickname, so the invitation is not used.",
                    false,
                );
                return true;
            };
            match create::join(invitation, &nick, state, key, crate::signed_time::now()) {
                Ok(p) => {
                    // Kept in the task before it is judged, so a plan that is refused is wiped
                    // with the task's credential.
                    let rejected = *only_new && !p.adds_member();
                    *plan = Some(Box::new(p));
                    if rejected {
                        t.fail(
                            "This invitation is for someone who is a member of the room already, so it is not used.",
                            false,
                        );
                    } else {
                        t.advance();
                    }
                }
                Err(r) => t.refuse_join(r),
            }
        }
        Kind::Import { export, plan, .. } => {
            let key = create::contract_key(&export.room_owner);
            match identity::new_room(export, state, key) {
                Ok(room) => {
                    *plan = Some(Box::new(room));
                    t.advance();
                }
                Err(r) => t.fail(r.why, r.retry),
            }
        }
        _ => return false,
    }
    true
}

/// For a task reading a room's earlier contract keys: start the reading (a move of a stored
/// room starts it here, and again on Try again), and when it is over, go on: to the PUT when
/// there is a state to carry, otherwise a join or an import fails as when the current key holds
/// nothing, and a move ends unmoved (tried again later). Reading longer than [`PROBE_BUDGET`]
/// gives up the same way.
fn settle_probe(t: &mut Task, now: Instant) {
    if t.probe.is_none()
        && let Kind::Seed {
            room,
            candidates,
            local,
            ..
        } = &t.kind
    {
        t.probe = Some(Box::new(Probe::new(
            *room,
            candidates.clone(),
            (**local).clone(),
            Policy::Fold,
        )));
    }
    let began = *t.probe_began.get_or_insert(now);
    let Some(p) = t.probe.as_mut() else {
        t.fail("Something unexpected went wrong.", true);
        return;
    };
    let outcome = match p.next_read() {
        Ok(_) if now.saturating_duration_since(began) < PROBE_BUDGET => return,
        Ok(_) => Found::Nothing,
        Err(found) => found,
    };
    t.probe = None;
    t.probe_began = None;
    match outcome {
        Found::State(state, unresolved) => {
            t.carried = Some(state);
            t.unresolved = unresolved;
            t.unresolved.extend(owed_absent(t));
            t.step = forward_or_done(t);
        }
        // Every earlier key answered and none holds the room: the user's copy goes to the
        // current key, as the web UI seeds it. Only a stored room has a copy.
        Found::Local(state) if t.is_seed() => {
            t.carried = Some(state);
            t.unresolved = owed_absent(t);
            t.step = forward_or_done(t);
        }
        Found::Local(_) | Found::Nothing if !t.is_seed() => t.fail(NOT_FOUND, true),
        Found::Local(_) | Found::Nothing => {
            crate::diag!(
                "River: a re-keyed room's earlier keys did not all answer; trying again later"
            );
            t.fail("Not all of the room's earlier keys answered.", true);
        }
    }
}

/// Whether what a task carries goes to the room's current key, or that key holds all of it (then
/// it stays in `carried`).
fn forward_or_done(t: &Task) -> Step {
    if let Kind::Seed {
        room,
        held: Some(held),
        ..
    } = &t.kind
        && let Some(carried) = &t.carried
        && !rekey::adds(room, held, carried)
    {
        return Step::Done;
    }
    Step::Forward
}

/// The owed keys of a move that answered NotFound: kept to read again, since NotFound is not
/// proof the key holds nothing (`.claude/rules/contract-upgrade.md`).
fn owed_absent(t: &Task) -> Vec<ContractInstanceId> {
    match &t.kind {
        Kind::Seed { owed, .. } => t
            .absent
            .iter()
            .filter(|id| owed.contains(id))
            .copied()
            .collect(),
        _ => Vec::new(),
    }
}

/// What the screen says while rooms are carried over.
fn carry_line(c: &Carry) -> String {
    match c.rooms_found() {
        0 => "Looking for your rooms from an earlier version of River".to_owned(),
        1 => "Carrying 1 room over from an earlier version of River".to_owned(),
        n => format!("Carrying {n} rooms over from an earlier version of River"),
    }
}

/// Why carrying rooms over did not finish: an earlier version's storage could not be read, so
/// what it holds (and anything older) was not carried, or some rooms in it can't be read.
fn carry_failure(c: &Carry) -> String {
    let carried = match c.carried {
        0 => String::new(),
        1 => "1 room was carried over. ".to_owned(),
        n => format!("{n} rooms were carried over. "),
    };
    let stopped = match &c.stopped {
        Some((version, why)) => format!(
            "River couldn't read its storage from an earlier version ({version}: {why}), so rooms \
             kept there or in older versions are not shown yet. "
        ),
        None => String::new(),
    };
    let held = match (c.held(), c.held_reasons().next()) {
        (0, _) | (_, None) => String::new(),
        (1, Some(why)) => format!("1 room from an earlier version can't be read ({why}). "),
        (n, Some(why)) => format!("{n} rooms from an earlier version can't be read ({why}, ...). "),
    };
    let old_form = match c.left_in_old_form() {
        Some(version) => format!(
            "An earlier version ({version}) has rooms stored in a form only River in the browser can \
             bring back. "
        ),
        None => String::new(),
    };
    format!(
        "{carried}{stopped}{held}{old_form}What helps: open River in your browser once on this computer's \
         Freenet (it can carry these rooms over), then Try again here."
    )
}

#[cfg(test)]
#[path = "work_tests.rs"]
mod tests;
