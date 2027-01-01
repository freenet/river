//! Carrying the user's rooms over from earlier chat delegates (freenet/river#889).
//!
//! The chat delegate's key is a hash of its WASM, so every River release that changes that WASM
//! gives the user a new, empty store. The rooms stay in the older delegates on the node, which
//! the node keeps running for whoever registered them. The web UI carries them forward on every
//! load with freenet-migrate's journaled walk (`ui/src/components/app/freenet_api/
//! migration_journal.rs` and `delegate_migration.rs`); a user who only runs this app never runs
//! that walk, so the app carries them itself, here.
//!
//! **Which delegates.** The predecessors are the rows of `legacy_delegates.toml`, compiled in,
//! oldest first, as the web UI's `LEGACY_DELEGATES` is generated from it. Never from the network.
//! A predecessor is asked as the web UI asks one (`send_legacy_delegate_request`): its recorded
//! key and code hash, empty parameters, a CBOR [`ChatDelegateRequestMsg`]. This app never
//! registers one; a predecessor the node does not hold answers `DelegateError::Missing` and is
//! passed over.
//!
//! **Reading a predecessor.** As the web UI's `fetch_secrets` reads one, so a short export is
//! never taken for a complete one (freenet/river#592): the listing; the raw key index twice (the
//! two reads must agree, decode, and equal the listing: a frozen delegate's listing turns an
//! unreadable index into an empty one, and a failed read reports "not found",
//! freenet-core#5857); `rooms_meta` (stored but not indexed, or listed with no value, is a
//! fault); every room `rooms_meta` names that the index does not list (`rooms_named_by_meta`:
//! its order, notification modes, open room and identity sources; a stored one proves the index
//! short); the fixed keys `rooms_data` and `outbound_dms`, read even when unlisted
//! (`candidate_keys`: stored but unlisted proves the index short); then the room keys to carry
//! (a listed one with no value is a read fault).
//!
//! **What is carried, at what rank.** As the web UI's ranked merge (`Rooms::merge_from_source`
//! at each generation's lineage rank): for each room key (`room:<owner>`) the current store did
//! not list, the copy with the highest RANK decides. A copy's rank is its generation's, LOWERED
//! to the older generation the predecessor's own `rooms_meta.identity_sources` records for the
//! room's identity, when it has one (`identity_source_ranks`, applied by `flush_predecessor`'s
//! `lower_identity_ranks`): a copy that V40 carried from V38 ranks 38, so a rejoin V39 holds
//! still wins. So a predecessor older than the one that holds a copy is still read for that
//! room while it could outrank it. A tombstone wins over a present copy, and a present copy over
//! a tombstone, only from a strictly higher rank; of two identities the higher rank wins. A
//! tombstone is written as a tombstone, so a room the user left stays left. A room the current
//! store holds in any form is never touched, as the web UI never lets an older generation
//! replace the current one's copy.
//!
//! **A generation that can't be read stops the walk.** An error, no answer, or any fault above
//! ends the walk at that predecessor: it may hold a newer copy of any room (a rejoin under a new
//! identity) or the tombstone of one the user left, so nothing it or an older generation could
//! outrank is decided. A short index (a room its `rooms_meta` names is stored but unlisted) and
//! a `rooms_meta` that does not decode are such faults too. What is decided at a rank no unread generation can outrank is still written; the rest waits
//! for Try again. A slot that does not decode (or names another room) holds its room back from
//! older generations the same way. Writing an older copy instead would be permanent: the write
//! never replaces what the current key holds, and the web UI reads a room in the current
//! delegate as authoritative. "Not installed" (a typed `Missing`: the node holds no such
//! delegate) is an empty store and is passed over; the web UI keeps such a predecessor pending,
//! since a node can unregister a delegate without deleting its store, which River never does.
//!
//! **Residual: a permanently unreadable generation.** A generation that can never be read (a
//! frozen short index, an old WASM that traps on the current runtime) stops the walk on every
//! start. This is decided, not a gap to close here: a desktop-only user then does not get the
//! rooms only that generation and older ones hold until the web UI runs on the node once (its
//! journaled walk carries older generations past a faulty one under ranks and corrects them
//! later, which needs its room merge, `merge_from_source`; sharing that merge is
//! freenet/river#1000). The failure row says to open River in the browser once, then Try again.
//!
//! **Its rank is recorded, before the room.** For each room written, `rooms_meta`'s
//! `identity_sources` gets the generation its rank is (as the web UI persists ranks below the
//! current one, `persisted_identity_sources`), so the web UI's ranked merge still lets a newer
//! generation's copy win when that generation answers later. The room's key is read first, and
//! a room the store holds by now is skipped. The rank is written BEFORE the room's slot, so a
//! quit between the two can't leave a carried room unranked (which the web UI would read as
//! authoritative for good); an entry another writer made for the room is never replaced; when
//! another writer stored the room first under another identity, the exact entry this carry
//! added (and only if it added one) is taken out again; under the same identity it stays (both
//! carried the same copy, so the rank is right). A removal not made yet is kept across Try again
//! and made first. A rank write that can't be made fails the carry with Try again, before the
//! slot. A room written is never carried again, Try again included. A rank added before a Try
//! again is remembered for the run, and taken out when the room's key turns out to hold another
//! identity. Residual: a quit between the rank write and the slot write, between a lost slot and
//! its rank's removal, or after a removal that failed, can leave a stray rank; its effect is
//! that the web UI ranks the other writer's copy of that room lower than it should, so a
//! generation newer than that rank could still replace its identity (freenet/river#1000).
//!
//! The room is written as [`NewRoom`], the fields this app already writes for a room it creates
//! or joins, which the `stored_rooms_drift` tests in `ui/src/room_data.rs` pin as decodable by
//! the web UI, plus the slot's `previous_contract_key` and `rekey_merge` when they read as the web
//! UI reads them (so a room-contract merge the web UI still owes is not dropped). Raw bytes from
//! an older web UI are not copied: a field whose shape changed since would be refused by the
//! current web UI's reader, and an unreadable slot stops its walk on every load
//! (`room_set_complete`). The room keeps the contract key it was stored with, so the web UI still
//! sees that the room contract moved and merges the old contract's state
//! (`regenerate_contract_key`). A slot is encoded when it is decided, so a room that would not
//! encode is held back and said, never a write that can't be made.
//!
//! Each write is the web UI's compare-and-swap, through [`super::work`], and only where the
//! current key still holds nothing; another writer's value, read at the write, wins.
//!
//! **What is left to the web UI.** This app never writes freenet-migrate's journal or its
//! markers, so a browser tab's journaled walk still runs as it would have, and merges over what
//! was carried here (the same rooms at the same ranks, so they converge). For the archived
//! generations the web UI takes the marks below as its reason to read them too. What only that walk
//! does: folding older generations' other fields into the winning copy (`own_purges`,
//! `invitation_secrets`, read markers), merging `rooms_meta`'s room order, the single-blob
//! `rooms_data` era, and the sent-message store (`outbound_dms`, with the archive list). For a
//! desktop-only user those stay in the earlier delegate (stranded, not lost): sent direct
//! messages from before the re-key do not show their text, and archived threads show again.
//!
//! **When.** Once per run, after the first read of the stored rooms; again with Try again. It is
//! a task like a create or join, one request at a time, behind the write gate; a task the user
//! asks for goes ahead of it at its next request. An earlier delegate that does not answer costs
//! one new connection (so its answer can't be taken for another request's) and stops the walk;
//! the whole walk stops at [`super::work::WALK_BUDGET`]. The node answers a delegate it does not
//! hold with a typed `Missing` (freenet-core 0.2.156 and later, which the app grant needs).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

use ciborium::Value;
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::client_api::{ClientRequest, DelegateRequest, HostResponse};
use freenet_stdlib::prelude::ContractKey;
use freenet_stdlib::prelude::{
    ApplicationMessage, CodeHash, DelegateKey, InboundDelegateMsg, OutboundDelegateMsg, Parameters,
};
use river_core::chat_delegate::{ChatDelegateKey, ChatDelegateRequestMsg, ChatDelegateResponseMsg};
use river_core::stored_rooms::{
    NewRoom, ROOMS_META_KEY, StoredRoom, StoredRoomSlot, decode_room_slot, encode_new_room,
    parse_room_storage_key, room_storage_key,
};
use zeroize::{Zeroize, Zeroizing};

/// River's registry of earlier chat delegates, as committed. CI checks each row
/// (`cargo make check-migration`).
const REGISTRY_TOML: &str = include_str!("../../../../legacy_delegates.toml");

/// One earlier chat delegate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Predecessor {
    /// Its version in the registry ("V39").
    pub version: String,
    pub key: DelegateKey,
    /// Its place in the registry, oldest first (V1 is 0): the web UI's lineage index, the rank
    /// its merge gives what this generation supplies (`river_delegate_lineage`).
    pub rank: u32,
}

impl Predecessor {
    fn key_bytes(&self) -> &[u8; 32] {
        self.key
            .bytes()
            .try_into()
            .expect("a delegate key is 32 bytes")
    }
}

#[derive(serde::Deserialize)]
struct Registry {
    entry: Vec<Row>,
}

#[derive(serde::Deserialize)]
struct Row {
    version: String,
    delegate_key: String,
    code_hash: String,
}

fn hex32(s: &str) -> Result<[u8; 32], String> {
    if s.len() != 64 {
        return Err(format!("{s:?} is not 64 hex digits"));
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
            .map_err(|_| format!("{s:?} is not hex"))?;
    }
    Ok(out)
}

/// The oldest generation read at every start: V42 (2026-12-03). Everything before it is ARCHIVED
/// (the web UI's `archived_recovery::OLDEST_STARTUP_GENERATION`). Moving it past a store hides that
/// store's [`ARCHIVE_PENDING_KEY`] from a user who has rooms.
const OLDEST_STARTUP_GENERATION: &str =
    "d39166581bb0a449ab02f4f0206de646df67c14c4f24aded4ec637d9aff016f7";

/// Generations whose WASM runs on no supported node (V3, V9, V14, V16): nothing can be read from
/// them, and one that is installed would stop the walk (the web UI's
/// `archived_recovery::KNOWN_DEAD`).
const KNOWN_DEAD: [&str; 4] = [
    "1da41b5e49067bce3804a52ea7b1b7bbdffd326a4c734e00a946ed23ec41dab6",
    "0ed1d5ba6d50bfe5d3f4b4698fc07eba6f2d5a91d06b45a84a7501b13c32f697",
    "3a4de0aca4a094e1df9a6e0ab623724e836d4e77b53d083654741b88a44bbe19",
    "0f7e89d3dc05585816092e195382bedaa7aaf02cc3d759b9763470dd4b9b19eb",
];

/// Marks in the current store (presence is the whole message) that the archived generations are
/// being carried, stored before any room of that walk, so a quit half way is picked up again
/// although the store is no longer empty; and that they were read to the end. A new chat delegate
/// starts without them, so the walk looks for them in the earlier stores ([`Carry::read_marks`]).
pub const ARCHIVE_PENDING_KEY: &[u8] = b"__river_app_archived_walk__:pending";
pub const ARCHIVE_DONE_KEY: &[u8] = b"__river_app_archived_walk__:done";

/// Whether a walk goes on into the archived generations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Archive {
    /// No: they were read before.
    Skip,
    /// Only when neither the current store nor a newer generation holds a room, or the marks of an
    /// earlier store say that a walk of them was cut short.
    IfNoRooms,
    /// Yes: the user asked, or an earlier walk of them was cut short.
    Read,
}

impl Archive {
    /// What a store's marks say, given every key it lists.
    pub fn at_start<'a>(listed: impl IntoIterator<Item = &'a [u8]>) -> Archive {
        let (mut done, mut pending) = (false, false);
        for key in listed {
            done |= key == ARCHIVE_DONE_KEY;
            pending |= key == ARCHIVE_PENDING_KEY;
        }
        if done {
            Archive::Skip
        } else if pending {
            Archive::Read
        } else {
            Archive::IfNoRooms
        }
    }
}

/// Where the archived generations begin in `preds` (newest first).
fn archive_start(preds: &[Predecessor]) -> usize {
    let oldest = hex32(OLDEST_STARTUP_GENERATION).expect("64 hex digits");
    preds
        .iter()
        .position(|p| p.key.bytes() == oldest)
        .map_or(preds.len(), |i| i + 1)
}

/// The predecessors in a registry, NEWEST first (the registry lists them oldest first).
pub fn parse_registry(toml_text: &str) -> Result<Vec<Predecessor>, String> {
    let registry: Registry =
        toml::from_str(toml_text).map_err(|e| format!("legacy_delegates.toml: {e}"))?;
    let mut out = Vec::new();
    for (rank, row) in registry.entry.into_iter().enumerate() {
        let key = hex32(&row.delegate_key)?;
        let code_hash = hex32(&row.code_hash)?;
        out.push(Predecessor {
            version: row.version,
            key: DelegateKey::new(key, CodeHash::new(code_hash)),
            rank: rank as u32,
        });
    }
    out.reverse();
    Ok(out)
}

/// River's earlier chat delegates, newest first.
pub fn predecessors() -> &'static [Predecessor] {
    static LIST: OnceLock<Vec<Predecessor>> = OnceLock::new();
    LIST.get_or_init(|| {
        // The registry is committed and checked by CI (and by a test here), so this does not
        // fail in a build; if it did, carrying nothing is the safe outcome.
        let mut list = parse_registry(REGISTRY_TOML).unwrap_or_else(|e| {
            crate::diag!("River: {}", crate::diag::scrub(&e));
            Vec::new()
        });
        // Never this build's own delegate (a registry row committed before the WASM swap, or a
        // revert): its answers are the current store's, not an earlier one's.
        list.retain(|p| &p.key != super::delegate::chat_delegate_key());
        list.retain(|p| {
            !KNOWN_DEAD
                .iter()
                .any(|d| hex32(d).as_ref() == Ok(p.key_bytes()))
        });
        list
    })
}

/// The earlier chat delegates that can hold message history, newest first.
pub fn predecessors_with_history() -> Vec<Predecessor> {
    let mut list = parse_registry(REGISTRY_TOML).unwrap_or_default();
    list.truncate(
        list.len()
            .saturating_sub(river_core::history::GENERATIONS_WITHOUT_HISTORY),
    );
    list.retain(|p| &p.key != super::delegate::chat_delegate_key());
    list
}

/// A request to a predecessor, as the web UI sends one: its key, empty parameters, one CBOR
/// application message.
pub fn request(key: &DelegateKey, msg: &ChatDelegateRequestMsg) -> ClientRequest<'static> {
    let mut payload = Vec::new();
    ciborium::ser::into_writer(msg, &mut payload).expect("CBOR into a Vec cannot fail");
    ClientRequest::DelegateOp(DelegateRequest::ApplicationMessages {
        key: key.clone(),
        params: Parameters::from(Vec::<u8>::new()),
        inbound: vec![InboundDelegateMsg::ApplicationMessage(
            ApplicationMessage::new(payload),
        )],
    })
}

/// The answers in a response from the delegate `key`, if the response is that delegate's. The
/// payloads are wiped once decoded: a room's slot holds the user's signing key for it.
pub fn answers_from(
    response: &mut HostResponse,
) -> Option<(DelegateKey, Vec<ChatDelegateResponseMsg>)> {
    let HostResponse::DelegateResponse { key, values } = response else {
        return None;
    };
    let mut out = Vec::new();
    for v in values.iter_mut() {
        if let OutboundDelegateMsg::ApplicationMessage(m) = v {
            if let Ok(answer) = ciborium::de::from_reader(m.payload.as_slice()) {
                out.push(answer);
            }
            m.payload.zeroize();
        }
    }
    Some((key.clone(), out))
}

/// What the walk asks next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    /// List the keys of this predecessor.
    List(DelegateKey),
    /// Read this key of this predecessor.
    Get(DelegateKey, Vec<u8>),
}

impl Ask {
    pub fn delegate(&self) -> &DelegateKey {
        match self {
            Ask::List(k) | Ask::Get(k, _) => k,
        }
    }

    pub fn to_request(&self) -> ClientRequest<'static> {
        match self {
            Ask::List(k) => request(k, &ChatDelegateRequestMsg::ListRequest),
            Ask::Get(k, key) => request(
                k,
                &ChatDelegateRequestMsg::GetRequest {
                    key: ChatDelegateKey::new(key.clone()),
                },
            ),
        }
    }
}

/// The chat delegate's own key index, read as a plain key: every generation stores it under
/// this key, and a `GetRequest` reads its raw bytes (the web UI's `KEY_INDEX_STORAGE_KEY`).
pub const KEY_INDEX_KEY: &[u8] = b"::key_index";

/// The delegate's stored key index (the web UI's `RawKeyIndex`).
#[derive(serde::Deserialize)]
struct RawKeyIndex {
    keys: Vec<ChatDelegateKey>,
}

/// The web UI's `RoomsMeta` (`ui/src/room_data.rs`), the fields a walk reads, every one
/// defaulted as there.
#[derive(serde::Deserialize)]
struct MetaShape {
    #[serde(default)]
    current_room_key: Option<VerifyingKey>,
    #[serde(default)]
    notification_modes: HashMap<VerifyingKey, Value>,
    #[serde(default)]
    room_order: Vec<VerifyingKey>,
    #[serde(default)]
    identity_sources: Vec<(VerifyingKey, [u8; 32])>,
}

impl MetaShape {
    /// Every room it names (the web UI's `rooms_named_by_meta`): its order, its notification
    /// modes, its cursor and its identity provenance.
    fn named(&self) -> Vec<VerifyingKey> {
        let mut out: Vec<VerifyingKey> = Vec::new();
        for vk in self
            .room_order
            .iter()
            .chain(self.notification_modes.keys())
            .chain(self.current_room_key.iter())
            .chain(self.identity_sources.iter().map(|(vk, _)| vk))
        {
            if !out.contains(vk) {
                out.push(*vk);
            }
        }
        out
    }
}

/// The web UI's `RekeyMerge` (`ui/src/room_data.rs`), every field defaulted as there: read only
/// to check a carried slot's value is one the web UI reads, before it is kept.
#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct RekeyMergeShape {
    #[serde(default)]
    owed: Vec<ContractKey>,
    #[serde(default)]
    previous_queued: Option<ContractKey>,
    #[serde(default)]
    first_owed_at: Option<u64>,
    #[serde(default)]
    unfinished_loads: u32,
}

/// Where the read of one predecessor stands. Its reads follow the web UI's `fetch_secrets`: the
/// listing, the raw index twice, `rooms_meta`, every room `rooms_meta` names that the index does
/// not list (`rooms_named_by_meta`), the fixed keys `rooms_data` and `outbound_dms`
/// (`candidate_keys`), then the room keys to carry.
enum Phase {
    List,
    /// The first read of the raw index.
    Index,
    /// The second read; `first` is the first read's bytes (`None`: no index stored).
    IndexAgain {
        first: Option<Vec<u8>>,
    },
    Meta,
    /// Named rooms not listed, still to read.
    Named {
        named: VecDeque<Vec<u8>>,
    },
    Fixed(VecDeque<Vec<u8>>),
    Rooms(VecDeque<Vec<u8>>),
}

/// The single-blob era's key and the sent-message store: probed even when unlisted, as the web
/// UI's `candidate_keys` probes them (`ROOMS_STORAGE_KEY`, `OUTBOUND_DMS_STORAGE_KEY`).
const FIXED_KEYS: [&[u8]; 2] = [b"rooms_data", b"outbound_dms"];

/// One write of a carry, to the current chat delegate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Write {
    /// Read the room key, to skip a room the store holds by now ([`Carry::checked`]).
    Check(Vec<u8>),
    /// Add (room, delegate key) to `rooms_meta`'s identity sources, unless it has one for the
    /// room already.
    AddRank(VerifyingKey, [u8; 32]),
    /// Store this slot under this room key, where it holds nothing.
    Slot(Vec<u8>, Vec<u8>),
    /// Take out the identity source this carry added: another writer stored the room first.
    RemoveRank(VerifyingKey, [u8; 32]),
}

impl Write {
    /// The delegate key written.
    pub fn key(&self) -> Vec<u8> {
        match self {
            Write::Check(key) | Write::Slot(key, _) => key.clone(),
            Write::AddRank(..) | Write::RemoveRank(..) => ROOMS_META_KEY.to_vec(),
        }
    }

    /// What to store, given what the key holds now (as a `GetVersionedResponse` gave it):
    /// bytes, nothing (already as wanted), or why not.
    pub fn decide(&self, current: Option<&[u8]>) -> Result<Option<Vec<u8>>, String> {
        match self {
            Write::Check(_) => Ok(None),
            Write::Slot(_, bytes) => Ok(decide(current, bytes)),
            Write::AddRank(room, delegate) => meta_with_sources(current, &[(*room, *delegate)]),
            Write::RemoveRank(room, delegate) => meta_without_source(current, room, delegate),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteStep {
    Check,
    Rank,
    Slot,
}

/// What decides a room key, as found.
enum Item {
    /// The slot to write (zeroed when dropped: it holds the user's signing key), and the room's
    /// owner, for `rooms_meta`'s identity sources.
    Room(Zeroizing<Vec<u8>>, Box<VerifyingKey>),
    Tombstone,
}

/// A room key decided by a predecessor.
struct Found {
    /// The version of the predecessor it was read from.
    version: String,
    /// Its rank: the generation that supplied it, which is the predecessor's own unless that
    /// predecessor's `rooms_meta` records an older one for the room's identity (the web UI's
    /// `identity_source_ranks` and `lower_identity_ranks`); and that generation's delegate key.
    rank: u32,
    delegate: [u8; 32],
    /// The rank of the predecessor it was read from.
    read_at: u32,
    item: Item,
}

/// The walk over the predecessors and what it found to carry. No `Debug`: it holds rooms.
pub struct Carry {
    /// Newest first.
    preds: Vec<Predecessor>,
    /// The one being read.
    at: usize,
    phase: Phase,
    /// The room keys the current store listed when the walk began: never carried.
    current: HashSet<Vec<u8>>,
    /// Room keys a predecessor decided (the newest that holds one), with what to write.
    found: BTreeMap<Vec<u8>, Found>,
    /// Room keys left undecided, with why: a predecessor holds them in a form this app can't
    /// read, or one that could not be read could hold a newer copy. Nothing older decides them,
    /// so they are not carried (the web UI's walk may).
    held: BTreeMap<Vec<u8>, String>,
    /// What the predecessor being read listed, whether it has a key index, and the older ranks
    /// its `rooms_meta` records for rooms' identities (by room).
    listed: Vec<Vec<u8>>,
    indexed: bool,
    provenance: HashMap<[u8; 32], u32>,
    /// The predecessor the walk stopped at, and why: it could not be read (an error, no answer,
    /// an index that does not add up). Nothing older is read, since that one may hold a newer
    /// copy of any room, or the tombstone of one the user left.
    pub stopped: Option<(String, String)>,
    /// After the walk: the writes still to make, in key order.
    writes: VecDeque<Vec<u8>>,
    /// The write being made.
    writing: Option<Vec<u8>>,
    /// Where the write of `writing` stands.
    write_step: WriteStep,
    /// The room key being carried held nothing when it was read.
    check_empty: bool,
    /// The slot write found the same room under the same identity there.
    same_identity: bool,
    /// Ranks this carry added for rooms another writer stored first: to take out, kept across
    /// Try again.
    unranks: Vec<(VerifyingKey, [u8; 32])>,
    /// The write being made is the first of `unranks`.
    unranking: bool,
    /// The ranks this carry added to `rooms_meta`, kept across Try again: one whose room turns
    /// out to hold another identity (or a tombstone, or something unreadable) when its key is
    /// read again is taken out.
    added: HashSet<(VerifyingKey, [u8; 32])>,
    /// Predecessors the node does not hold.
    pub not_installed: usize,
    /// Rooms written.
    pub carried: usize,
    /// Tombstones written.
    pub tombstones: usize,
    /// Rooms not written because their key held something by then: another writer's, stored
    /// since this app read the store.
    pub taken: usize,
    /// Whether the room list was empty when the walk began, and no room was written since.
    list_was_empty: bool,
    /// When the walk sent its first request ([`super::work::WALK_BUDGET`]).
    pub began: Option<std::time::Instant>,
    /// Where the archived generations begin in `preds`, and whether the walk goes there.
    archive_from: usize,
    archive: Archive,
    /// The user asked for this walk, so it says when it found nothing.
    asked: bool,
    /// The walk went into the archived generations.
    in_archive: bool,
    /// The rooms archived versions keep in the single-blob form, which this app does not carry, by
    /// slot key, with the newest version that has each; the rooms such a blob says were left; and
    /// the newest version whose blob does not decode.
    blob_rooms: BTreeMap<Vec<u8>, String>,
    blob_left: HashSet<Vec<u8>>,
    blob_unread: Option<String>,
    /// What [`Self::left_in_old_form`] says, decided when the walk ends.
    old_form: Option<String>,
    /// The marks still to store ([`ARCHIVE_PENDING_KEY`], [`ARCHIVE_DONE_KEY`]), and the one
    /// being stored.
    mark_pending: bool,
    mark_done: bool,
    marking: bool,
    /// What an earlier store's marks said ([`Self::read_marks`]): the archived generations were read
    /// to the end, or a walk of them was cut short, which this one goes on with.
    read_before: bool,
    resumed: bool,
}

impl Carry {
    /// A walk over `preds` (newest first), carrying no room key in `current` (the keys the
    /// current store listed, tombstones included).
    pub fn new(
        preds: Vec<Predecessor>,
        current: impl IntoIterator<Item = Vec<u8>>,
        list_was_empty: bool,
    ) -> Carry {
        let archive_from = archive_start(&preds);
        Carry {
            archive_from,
            archive: Archive::Skip,
            asked: false,
            in_archive: false,
            blob_rooms: BTreeMap::new(),
            blob_left: HashSet::new(),
            blob_unread: None,
            old_form: None,
            mark_pending: false,
            mark_done: false,
            marking: false,
            read_before: false,
            resumed: false,
            preds,
            at: 0,
            phase: Phase::List,
            current: current.into_iter().collect(),
            found: BTreeMap::new(),
            held: BTreeMap::new(),
            listed: Vec::new(),
            indexed: false,
            provenance: HashMap::new(),
            stopped: None,
            writes: VecDeque::new(),
            writing: None,
            write_step: WriteStep::Check,
            check_empty: false,
            same_identity: false,
            unranks: Vec::new(),
            unranking: false,
            added: HashSet::new(),
            not_installed: 0,
            carried: 0,
            tombstones: 0,
            taken: 0,
            list_was_empty,
            began: None,
        }
    }

    /// Whether this walk goes into the archived generations ([`Archive::Skip`] unless set).
    pub fn archive(mut self, archive: Archive) -> Carry {
        self.archive = archive;
        self
    }

    /// A walk the user asked for: every generation, whatever was read before.
    pub fn asked(mut self) -> Carry {
        self.asked = true;
        self.archive(Archive::Read)
    }

    /// The user asked, and there was nothing to carry.
    pub fn asked_in_vain(&self) -> bool {
        self.asked && self.carried == 0 && self.tombstones == 0
    }

    /// The archived version that keeps a room in a form this app can't carry, when nothing else
    /// settles that room: the web UI can bring it back.
    pub fn left_in_old_form(&self) -> Option<&str> {
        self.old_form.as_deref()
    }

    /// [`Self::left_in_old_form`], from what the walk read. A room counts as settled when the
    /// current store holds its key, or a per-room copy or tombstone of it was found (or held back,
    /// which is said on its own).
    fn find_old_form(&self) -> Option<String> {
        let settled = |k: &Vec<u8>| {
            self.current.contains(k) || self.found.contains_key(k) || self.held.contains_key(k)
        };
        let stranded = self.blob_rooms.iter().find(|(k, _)| !settled(k));
        stranded.map(|(_, version)| version.clone()).or_else(|| {
            let nothing_else = self.found.is_empty() && self.current.is_empty();
            self.blob_unread.clone().filter(|_| nothing_else)
        })
    }

    /// Note the rooms of an archived version's single blob.
    fn read_blob(&mut self, value: &[u8]) {
        #[derive(serde::Deserialize)]
        struct Blob {
            map: HashMap<ed25519_dalek::VerifyingKey, serde::de::IgnoredAny>,
            #[serde(default)]
            removed_rooms: HashSet<ed25519_dalek::VerifyingKey>,
        }
        let version = self.preds[self.at].version.clone();
        let Ok(blob) = ciborium::de::from_reader::<Blob, _>(value) else {
            self.blob_unread.get_or_insert(version);
            return;
        };
        for key in blob.map.keys().map(room_storage_key) {
            if !self.blob_left.contains(&key) {
                self.blob_rooms
                    .entry(key)
                    .or_insert_with(|| version.clone());
            }
        }
        self.blob_left
            .extend(blob.removed_rooms.iter().map(room_storage_key));
    }

    /// What to ask next, or `None` once the walk is over.
    pub fn next_ask(&self) -> Option<Ask> {
        if self.stopped.is_some() {
            return None;
        }
        let pred = self.preds.get(self.at)?;
        let key = pred.key.clone();
        Some(match &self.phase {
            Phase::List => Ask::List(key),
            Phase::Index | Phase::IndexAgain { .. } => Ask::Get(key, KEY_INDEX_KEY.to_vec()),
            Phase::Meta => Ask::Get(key, ROOMS_META_KEY.to_vec()),
            Phase::Named { named, .. } => Ask::Get(key, named.front()?.clone()),
            Phase::Fixed(keys) | Phase::Rooms(keys) => Ask::Get(key, keys.front()?.clone()),
        })
    }

    /// Whether the walk is over: every predecessor read, or stopped at one.
    pub fn walked(&self) -> bool {
        self.stopped.is_some() || self.at >= self.preds.len()
    }

    fn next_pred(&mut self) {
        self.at += 1;
        self.phase = Phase::List;
        self.listed.clear();
        self.provenance.clear();
        if self.at == self.archive_from && self.at < self.preds.len() {
            self.in_archive = match self.archive {
                Archive::Skip => false,
                Archive::IfNoRooms => {
                    self.list_was_empty && self.rooms_found() == 0 && self.held.is_empty()
                }
                Archive::Read => true,
            };
            if self.in_archive {
                // Try again goes back in, whatever was written by then.
                self.archive = Archive::Read;
            } else {
                self.at = self.preds.len();
            }
        }
        if self.walked() {
            self.end_walk();
        }
    }

    fn end_walk(&mut self) {
        self.writes = self.found.keys().cloned().collect();
        self.old_form = self.find_old_form();
        self.mark_done = self.in_archive
            && self.stopped.is_none()
            && self.held.is_empty()
            && self.left_in_old_form().is_none();
        // A resumed walk's mark is carried over even when it stopped before the archive.
        self.mark_pending =
            (self.in_archive && !self.writes.is_empty()) || (self.resumed && !self.mark_done);
    }

    /// The current store has no mark: a chat delegate that is new since a walk of the archived
    /// generations was cut short does not hold its mark, the earlier store does. The newest store
    /// that holds a mark decides whether there is a walk to go on with. A done mark there only says
    /// there is none: a user with no rooms anywhere is still looked for once in each new store, as
    /// the web UI does (`ARCHIVED_RECORD_KEY`), since "not installed" is no proof.
    fn read_marks(&mut self) {
        if self.archive != Archive::IfNoRooms || self.read_before {
            return;
        }
        match Archive::at_start(self.listed.iter().map(Vec::as_slice)) {
            Archive::Skip => self.read_before = true,
            Archive::Read => {
                self.archive = Archive::Read;
                self.resumed = true;
            }
            Archive::IfNoRooms => {}
        }
    }

    /// Stop the walk at the predecessor being read: it could not be read (`why`).
    pub fn stop(&mut self, why: String) {
        if self.stopped.is_some() || self.at >= self.preds.len() {
            return;
        }
        let (version, rank) = (
            self.preds[self.at].version.clone(),
            self.preds[self.at].rank,
        );
        crate::diag!(
            "River: an earlier River's storage ({version}) could not be read: {}",
            crate::diag::scrub(&why)
        );
        // A copy found at a rank some generation not read could outrank is not decided yet:
        // this one (unless the copy is this one's own), and every older one above its rank.
        let unread_above = |f: &Found| {
            (f.read_at != rank && f.rank < rank)
                || self.preds.iter().any(|p| p.rank > f.rank && p.rank < rank)
        };
        let undecided: Vec<Vec<u8>> = self
            .found
            .iter()
            .filter(|(_, f)| unread_above(f))
            .map(|(k, _)| k.clone())
            .collect();
        for k in undecided {
            self.found.remove(&k);
            self.held.insert(
                k,
                format!("{version} could not be read and may hold a newer copy"),
            );
        }
        self.stopped = Some((version, why));
        self.end_walk();
    }

    /// Take over the ranks an earlier walk still has to take out of `rooms_meta`.
    pub fn take_unranks(&mut self, earlier: &mut Carry) {
        self.unranks.append(&mut earlier.unranks);
    }

    /// How many rooms (not tombstones) the walk found to carry and has not written yet.
    pub fn rooms_found(&self) -> usize {
        self.found
            .values()
            .filter(|f| matches!(f.item, Item::Room(..)))
            .count()
    }

    /// The room keys left behind: held (unreadable there) or, when the walk stopped, not known.
    pub fn held(&self) -> usize {
        self.held.len()
    }

    /// The rooms the current walk could not read, with why (for the screen).
    pub fn held_reasons(&self) -> impl Iterator<Item = &String> {
        self.held.values()
    }

    /// The room keys to read from the predecessor being read, given what it lists: room keys
    /// the current store does not hold, no newer predecessor held back, and none decided at a
    /// rank this one outranks.
    fn wanted(&self, listed: &[Vec<u8>]) -> VecDeque<Vec<u8>> {
        let rank = self.preds[self.at].rank;
        let mut out = VecDeque::new();
        for k in listed {
            if parse_room_storage_key(k).is_some()
                && !self.current.contains(k)
                && self.found.get(k).is_none_or(|f| f.rank < rank)
                && !self.held.contains_key(k)
                && !out.contains(k)
            {
                out.push_back(k.clone());
            }
        }
        out
    }

    /// Go on to the room keys of the predecessor being read, or to the next one.
    fn read_rooms(&mut self) {
        // Not before: until here its index can still prove short, and lack the done mark.
        self.read_marks();
        let rooms = self.wanted(&self.listed.clone());
        if rooms.is_empty() {
            self.next_pred();
        } else {
            self.phase = Phase::Rooms(rooms);
        }
    }

    /// Go on to the fixed keys, then the rooms.
    fn read_fixed(&mut self) {
        let fixed: VecDeque<Vec<u8>> = FIXED_KEYS.iter().map(|k| k.to_vec()).collect();
        self.phase = Phase::Fixed(fixed);
    }

    /// The predecessor's answer to `ask`, the request out. True when it was that answer.
    pub fn on_answer(
        &mut self,
        ask: &Ask,
        from: &DelegateKey,
        answer: &ChatDelegateResponseMsg,
    ) -> bool {
        if ask.delegate() != from || self.next_ask().as_ref() != Some(ask) {
            return false;
        }
        let phase = std::mem::replace(&mut self.phase, Phase::List);
        match (phase, ask, answer) {
            (Phase::List, Ask::List(_), ChatDelegateResponseMsg::ListResponse { keys }) => {
                self.listed = keys.iter().map(|k| k.as_bytes().to_vec()).collect();
                self.phase = Phase::Index;
            }
            (phase, Ask::Get(_, key), ChatDelegateResponseMsg::GetResponse { key: k, value })
                if k.as_bytes() == key.as_slice() =>
            {
                self.on_value(phase, key, value.as_deref());
            }
            (phase, ..) => {
                self.phase = phase;
                return false;
            }
        }
        true
    }

    fn on_value(&mut self, phase: Phase, key: &[u8], value: Option<&[u8]>) {
        match phase {
            Phase::Index => {
                self.phase = Phase::IndexAgain {
                    first: value.map(<[u8]>::to_vec),
                };
            }
            // `fetch_secrets`: two reads that disagree, an index that does not decode, or one
            // that is not the listing are faults (freenet-core#5857, freenet/river#592).
            Phase::IndexAgain { first } => {
                if first.as_deref() != value {
                    return self.stop(
                        "two reads of its key index disagree, so one read failed".to_owned(),
                    );
                }
                let indexed: Vec<Vec<u8>> = match value {
                    None => Vec::new(),
                    Some(bytes) => match ciborium::de::from_reader::<RawKeyIndex, _>(bytes) {
                        Ok(index) => index.keys.iter().map(|k| k.as_bytes().to_vec()).collect(),
                        Err(e) => return self.stop(format!("its key index does not decode ({e})")),
                    },
                };
                if indexed != self.listed {
                    return self.stop(format!(
                        "it listed {} keys but its index holds {}",
                        self.listed.len(),
                        indexed.len()
                    ));
                }
                self.indexed = value.is_some();
                self.phase = Phase::Meta;
            }
            Phase::Meta => {
                let meta_listed = self.listed.iter().any(|k| k.as_slice() == ROOMS_META_KEY);
                match (value, meta_listed) {
                    (Some(_), _) if !self.indexed => {
                        return self.stop("rooms_meta is stored but it has no key index".into());
                    }
                    (Some(_), false) => {
                        return self.stop("rooms_meta is stored but its index is short".into());
                    }
                    (None, true) => {
                        return self.stop("rooms_meta is listed but answered no value".into());
                    }
                    _ => {}
                }
                // A `rooms_meta` that does not decode is a fault: without it neither the ranks it
                // records nor the rooms it names can be checked.
                let meta = match value.map(ciborium::de::from_reader::<MetaShape, _>) {
                    None => None,
                    Some(Ok(meta)) => Some(meta),
                    Some(Err(e)) => {
                        return self.stop(format!("its rooms_meta does not decode ({e})"));
                    }
                };
                // The older generations its `rooms_meta` records for rooms' identities
                // (`identity_source_ranks`: a delegate key the registry does not list is
                // ignored).
                self.provenance = meta
                    .as_ref()
                    .map(|m| {
                        m.identity_sources
                            .iter()
                            .filter_map(|(vk, dk)| {
                                let rank = self.preds.iter().find(|p| p.key.bytes() == dk)?.rank;
                                Some((vk.to_bytes(), rank))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                // Every room it names that the index does not list: a stored one proves the
                // index short (`rooms_named_by_meta`).
                let mut named = VecDeque::new();
                if let Some(meta) = &meta {
                    for vk in meta.named() {
                        let k = room_storage_key(&vk);
                        if !self.listed.contains(&k) && !named.contains(&k) {
                            named.push_back(k);
                        }
                    }
                }
                if named.is_empty() {
                    self.read_fixed();
                } else {
                    self.phase = Phase::Named { named };
                }
            }
            Phase::Named { mut named } => {
                // A named room stored but not listed proves the index short: a fault, like an
                // unreadable generation. Nothing in it is decided.
                if value.is_some_and(|v| !v.is_empty()) {
                    return self.stop(
                        "a room its rooms_meta names is stored but its index does not list it"
                            .into(),
                    );
                }
                named.pop_front();
                if named.is_empty() {
                    self.read_fixed();
                } else {
                    self.phase = Phase::Named { named };
                }
            }
            Phase::Fixed(mut keys) => {
                let listed = self.listed.iter().any(|k| k.as_slice() == key);
                match value {
                    Some(_) if !listed && self.indexed => {
                        return self.stop(format!(
                            "{} is stored but its index does not list it",
                            String::from_utf8_lossy(key)
                        ));
                    }
                    Some(_) if !self.indexed => {
                        return self.stop(format!(
                            "{} is stored but it has no key index",
                            String::from_utf8_lossy(key)
                        ));
                    }
                    None if listed => {
                        return self.stop(format!(
                            "{} is listed but answered no value",
                            String::from_utf8_lossy(key)
                        ));
                    }
                    _ => {}
                }
                if let Some(value) = value
                    && key == FIXED_KEYS[0]
                    && self.at >= self.archive_from
                {
                    self.read_blob(value);
                }
                keys.pop_front();
                if keys.is_empty() {
                    self.read_rooms();
                } else {
                    self.phase = Phase::Fixed(keys);
                }
            }
            Phase::Rooms(mut rooms) => {
                let Some(value) = value else {
                    // Listed, with no value: a read fault (River never deletes a room key).
                    return self.stop("a room key it lists answered no value".into());
                };
                self.decide(key, value);
                rooms.pop_front();
                if rooms.is_empty() {
                    self.next_pred();
                } else {
                    self.phase = Phase::Rooms(rooms);
                }
            }
            Phase::List => {}
        }
    }

    /// Hold `key` back: the predecessor being read holds it in a form this app can't use.
    /// Nothing older decides it; a copy already found at a higher rank still does.
    fn hold(&mut self, key: &[u8], why: String) {
        let rank = self.preds[self.at].rank;
        if self.found.get(key).is_some_and(|f| f.rank > rank) {
            return;
        }
        self.found.remove(key);
        self.held.insert(key.to_vec(), why);
    }

    /// A predecessor's slot for `key`: it decides the key at its rank (lowered to the older
    /// generation its `rooms_meta` records for the room's identity), unless a copy found at a
    /// higher rank already does, or it is held back. As `merge_from_source`: a present copy
    /// survives a tombstone only from a strictly higher rank, a tombstone wins over a present
    /// copy only from a strictly higher rank, and of two identities the higher rank wins.
    fn decide(&mut self, key: &[u8], value: &[u8]) {
        let pred = &self.preds[self.at];
        let version = pred.version.clone();
        let mut delegate = [0u8; 32];
        delegate.copy_from_slice(&pred.key.bytes()[..32]);
        let mut rank = pred.rank;
        let read_at = pred.rank;
        let item = match decode_room_slot(value) {
            Ok(StoredRoomSlot::Present(room))
                if parse_room_storage_key(key) == Some(room.owner_vk) =>
            {
                let owner = room.owner_vk;
                if let Some(older) = self.provenance.get(&owner.to_bytes()).copied()
                    && older < rank
                    && let Some(p) = self.preds.iter().find(|p| p.rank == older)
                {
                    rank = older;
                    delegate.copy_from_slice(&p.key.bytes()[..32]);
                }
                match carried_slot(*room, value) {
                    Ok(bytes) => Item::Room(Zeroizing::new(bytes), Box::new(owner)),
                    Err(e) => return self.hold(key, format!("{version}: {e}")),
                }
            }
            Ok(StoredRoomSlot::Present(_)) => {
                return self.hold(key, format!("{version}: a slot names another room"));
            }
            Ok(StoredRoomSlot::Tombstone) => Item::Tombstone,
            Err(e) => return self.hold(key, format!("{version}: {e}")),
        };
        if self.found.get(key).is_some_and(|f| f.rank >= rank) {
            return;
        }
        self.found.insert(
            key.to_vec(),
            Found {
                version,
                rank,
                delegate,
                read_at,
                item,
            },
        );
    }

    /// The node does not hold the predecessor being read (it has nothing). True when `key` is
    /// that one.
    pub fn not_installed(&mut self, key: &DelegateKey) -> bool {
        if self.stopped.is_some() || self.preds.get(self.at).map(|p| &p.key) != Some(key) {
            return false;
        }
        if !matches!(self.phase, Phase::List) {
            // It answered before: not installed now is a fault, not an empty store.
            self.stop("it went missing while being read".into());
            return true;
        }
        self.not_installed += 1;
        self.next_pred();
        true
    }

    /// The next write, or `None` when all are made. For a room: read its slot first and skip it
    /// if the key holds anything; then its rank goes to `rooms_meta` BEFORE the slot, so a quit
    /// between the two never leaves a carried room unranked (which the web UI would read as
    /// authoritative for good); and when another writer stores the room first after all, the
    /// rank this carry added (only that, and only if it added one) is taken out again.
    pub fn write(&mut self) -> Option<Write> {
        // A rank still to take out (a lost slot), before anything else, Try again included.
        if self.writing.is_none()
            && let Some(&(room, delegate)) = self.unranks.first()
        {
            self.unranking = true;
            return Some(Write::RemoveRank(room, delegate));
        }
        // Before any room when the archived generations were read or a walk of them is resumed;
        // and once nothing is left to write.
        if self.writing.is_none() {
            let last = self.writes.is_empty();
            let mark = if self.mark_pending {
                Some(ARCHIVE_PENDING_KEY)
            } else if self.mark_done && last {
                Some(ARCHIVE_DONE_KEY)
            } else {
                None
            };
            if let Some(mark) = mark {
                self.marking = true;
                return Some(Write::Slot(mark.to_vec(), vec![1]));
            }
        }
        if self.writing.is_none() {
            self.writing = self.writes.pop_front();
            self.write_step = WriteStep::Check;
            self.same_identity = false;
        }
        let key = self.writing.clone()?;
        let found = self.found.get(&key)?;
        Some(match (&found.item, self.write_step) {
            (Item::Room(..), WriteStep::Check) => Write::Check(key),
            (Item::Room(_, owner), WriteStep::Rank) => Write::AddRank(**owner, found.delegate),
            (Item::Room(bytes, _), WriteStep::Slot) => Write::Slot(key, bytes.to_vec()),
            (Item::Tombstone, _) => Write::Slot(key, tombstone_bytes()),
        })
    }

    /// What the room key being carried holds now, read by a [`Write::Check`].
    pub fn checked(&mut self, current: Option<&[u8]>) {
        self.check_empty = current.is_none_or(<[u8]>::is_empty);
        // Held by now: a rank this carry added for it before (a slot write that failed or never
        // got an answer, then Try again) is taken out unless the room is the same copy.
        if !self.check_empty
            && let Some(pair) = self.pair_of_writing()
            && self.added.contains(&pair)
            && !self.same_copy(current)
            && !self.unranks.contains(&pair)
        {
            self.unranks.push(pair);
        }
    }

    /// The (room, delegate key) rank of the room being written.
    fn pair_of_writing(&self) -> Option<(VerifyingKey, [u8; 32])> {
        let found = self.found.get(self.writing.as_ref()?)?;
        match &found.item {
            Item::Room(_, owner) => Some((**owner, found.delegate)),
            Item::Tombstone => None,
        }
    }

    /// Whether `current` holds the room being written under the same identity.
    fn same_copy(&self, current: Option<&[u8]>) -> bool {
        let Some(key) = &self.writing else {
            return false;
        };
        let ours = match self.found.get(key).map(|f| &f.item) {
            Some(Item::Room(bytes, _)) => match decode_room_slot(bytes) {
                Ok(StoredRoomSlot::Present(r)) => r.self_verifying_key(),
                _ => None,
            },
            _ => None,
        };
        let theirs = match current.map(decode_room_slot) {
            Some(Ok(StoredRoomSlot::Present(r))) => r.self_verifying_key(),
            _ => None,
        };
        ours.is_some() && ours == theirs
    }

    /// What the room key holds when the slot write reads it: whether it is the same room under
    /// the same identity as the one being carried (another writer carried it too, so the rank
    /// added is right and stays).
    pub fn slot_seen(&mut self, current: Option<&[u8]>) {
        self.same_identity = self.same_copy(current);
    }

    /// The write being made ended. For a slot: `stored`, or the key held something already
    /// (which wins). For a rank: `stored` when it changed `rooms_meta`.
    pub fn written(&mut self, stored: bool) {
        if std::mem::take(&mut self.unranking) {
            if !self.unranks.is_empty() {
                let pair = self.unranks.remove(0);
                self.added.remove(&pair);
            }
            return;
        }
        if std::mem::take(&mut self.marking) {
            // In the order `write` gives them.
            if !std::mem::take(&mut self.mark_pending) {
                self.mark_done = false;
            }
            return;
        }
        let Some(key) = self.writing.clone() else {
            return;
        };
        let room = matches!(self.found.get(&key).map(|f| &f.item), Some(Item::Room(..)));
        match (self.write_step, room) {
            (WriteStep::Check, true) if self.check_empty => {
                self.write_step = WriteStep::Rank;
                return;
            }
            (WriteStep::Rank, true) => {
                if stored && let Some(pair) = self.pair_of_writing() {
                    self.added.insert(pair);
                }
                self.write_step = WriteStep::Slot;
                return;
            }
            _ => {}
        }
        self.writing = None;
        // The key holds something now: never carried again, Try again included.
        self.current.insert(key.clone());
        let Some(found) = self.found.remove(&key) else {
            return;
        };
        self.list_was_empty &= !room;
        self.taken += usize::from(room && !stored);
        match (found.item, self.write_step) {
            (Item::Room(..), WriteStep::Slot) if stored => {
                self.carried += 1;
                crate::diag!("River: carried a room over from {}", found.version);
            }
            // Another writer stored the room first, under another identity (or something else):
            // the rank this carry added is not that room's, so it is taken out.
            (Item::Room(_, owner), WriteStep::Slot)
                if self.added.contains(&(*owner, found.delegate)) && !self.same_identity =>
            {
                if !self.unranks.contains(&(*owner, found.delegate)) {
                    self.unranks.push((*owner, found.delegate));
                }
            }
            (Item::Tombstone, _) if stored => self.tombstones += 1,
            _ => {}
        }
    }

    /// Whether writes remain.
    pub fn writes_left(&self) -> bool {
        self.writing.is_some()
            || !self.writes.is_empty()
            || !self.unranks.is_empty()
            || self.mark_pending
            || self.mark_done
    }

    /// Start again (Try again): read every predecessor again. What was written stays written
    /// (the writes check the key again anyway).
    pub fn restart(&mut self) {
        self.at = 0;
        self.phase = Phase::List;
        self.found.clear();
        self.held.clear();
        self.listed.clear();
        self.provenance.clear();
        self.stopped = None;
        self.writes.clear();
        self.writing = None;
        // The ranks still to take out stay: they are taken out first.
        self.unranking = false;
        self.in_archive = false;
        self.blob_rooms.clear();
        self.blob_left.clear();
        self.blob_unread = None;
        self.old_form = None;
        self.mark_pending = false;
        self.mark_done = false;
        self.marking = false;
        self.not_installed = 0;
        self.began = None;
    }
}

fn tombstone_bytes() -> Vec<u8> {
    // The web UI's `RoomSlot::Tombstone`: a unit variant, which CBOR encodes as its name.
    let mut out = Vec::new();
    ciborium::ser::into_writer(&Value::Text("Tombstone".into()), &mut out)
        .expect("CBOR of a short text into a Vec cannot fail");
    out
}

/// What a carried room is written as: [`NewRoom`] (the fields this app writes for any room it
/// adds, which the drift tests pin as decodable by the web UI), plus the slot's
/// `previous_contract_key` and `rekey_merge` when they are in a shape the web UI reads, so a
/// room-contract merge the web UI still owes is not dropped. Other fields are not copied (see
/// the module docs).
fn carried_slot(room: StoredRoom, raw: &[u8]) -> Result<Vec<u8>, String> {
    let bytes = encode_new_room(&new_room(room))?;
    let Ok(Value::Map(mut outer)) = ciborium::de::from_reader::<Value, _>(bytes.as_slice()) else {
        return Err("a carried room does not re-encode".into());
    };
    let extra = kept_fields(raw);
    if let Some((_, Value::Map(fields))) = outer.first_mut() {
        fields.extend(extra);
    }
    let mut out = Vec::new();
    ciborium::ser::into_writer(&Value::Map(outer), &mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The slot's `previous_contract_key` and `rekey_merge`, each only when it reads as the web UI
/// reads it.
fn kept_fields(raw: &[u8]) -> Vec<(Value, Value)> {
    let Ok(Value::Map(outer)) = ciborium::de::from_reader::<Value, _>(raw) else {
        return Vec::new();
    };
    let Some((_, Value::Map(fields))) = outer
        .into_iter()
        .find(|(k, _)| k.as_text() == Some("Present"))
    else {
        return Vec::new();
    };
    fields
        .into_iter()
        .filter(|(k, v)| match k.as_text() {
            Some("previous_contract_key") => v.deserialized::<Option<ContractKey>>().is_ok(),
            Some("rekey_merge") => v.deserialized::<RekeyMergeShape>().is_ok(),
            _ => false,
        })
        .collect()
}

/// The room as this app writes a room it adds.
fn new_room(room: StoredRoom) -> NewRoom {
    NewRoom {
        owner_vk: room.owner_vk,
        room_state: room.room_state,
        self_sk: room.self_sk,
        self_vk: room.self_vk,
        contract_key: room.contract_key,
        last_read_message_id: room.last_read_message_id,
        self_authorized_member: room.self_authorized_member,
        invite_chain: room.invite_chain,
        self_member_info: room.self_member_info,
        self_nickname: room.self_nickname,
        invitation_secrets: room.invitation_secrets,
    }
}

/// What a carry write stores, given what the current key holds (as a `GetVersionedResponse`
/// gave it): the bytes when the key holds nothing, `None` when it holds anything (which wins:
/// another writer got there first, or the user's own room or tombstone is there).
pub fn decide(current: Option<&[u8]>, bytes: &[u8]) -> Option<Vec<u8>> {
    match current {
        Some(v) if !v.is_empty() => None,
        _ => Some(bytes.to_vec()),
    }
}

/// `rooms_meta` (`current`, as a `GetVersionedResponse` gave it) with `sources` added to its
/// identity sources (the web UI's `RoomsMeta::identity_sources`: for a room whose identity an
/// earlier delegate supplied, that delegate's key, so the web UI's ranked merge still lets a
/// newer generation's copy win). A room that has an entry already (another writer's) is left as
/// it is. `Ok(None)` when nothing changes. Every other field is kept as CBOR; a value that is not a map, or an identity source
/// list in a shape the web UI never wrote, is an error and never overwritten.
pub fn meta_with_sources(
    current: Option<&[u8]>,
    sources: &[(VerifyingKey, [u8; 32])],
) -> Result<Option<Vec<u8>>, String> {
    if sources.is_empty() {
        return Ok(None);
    }
    let mut entries = match current.filter(|b| !b.is_empty()) {
        None => Vec::new(),
        Some(bytes) => match ciborium::de::from_reader::<Value, _>(bytes) {
            Ok(Value::Map(entries)) => entries,
            Ok(_) => return Err("rooms_meta: not a map".into()),
            Err(e) => return Err(format!("rooms_meta: {e}")),
        },
    };
    let field = match entries
        .iter()
        .position(|(k, _)| k.as_text() == Some("identity_sources"))
    {
        Some(i) => i,
        None => {
            entries.push((
                Value::Text("identity_sources".into()),
                Value::Array(Vec::new()),
            ));
            entries.len() - 1
        }
    };
    let Value::Array(list) = &mut entries[field].1 else {
        return Err("rooms_meta: identity_sources is not a list".into());
    };
    let mut changed = false;
    for (room, delegate) in sources {
        let entry = Value::serialized(&(room, delegate)).map_err(|e| format!("rooms_meta: {e}"))?;
        let names_room = |v: &Value| {
            v.deserialized::<(VerifyingKey, [u8; 32])>()
                .is_ok_and(|(r, _)| r == *room)
        };
        // Another entry for the room (another writer's) is never replaced.
        if list.contains(&entry) || list.iter().any(names_room) {
            continue;
        }
        list.push(entry);
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    let mut out = Vec::new();
    ciborium::ser::into_writer(&Value::Map(entries), &mut out)
        .map_err(|e| format!("rooms_meta: {e}"))?;
    Ok(Some(out))
}

/// `rooms_meta` (`current`) with the identity source (`room`, `delegate`) taken out, every
/// other entry and field kept; `Ok(None)` when it does not hold that one.
pub fn meta_without_source(
    current: Option<&[u8]>,
    room: &VerifyingKey,
    delegate: &[u8; 32],
) -> Result<Option<Vec<u8>>, String> {
    let Some(bytes) = current.filter(|b| !b.is_empty()) else {
        return Ok(None);
    };
    let mut entries = match ciborium::de::from_reader::<Value, _>(bytes) {
        Ok(Value::Map(entries)) => entries,
        Ok(_) => return Err("rooms_meta: not a map".into()),
        Err(e) => return Err(format!("rooms_meta: {e}")),
    };
    let Some(i) = entries
        .iter()
        .position(|(k, _)| k.as_text() == Some("identity_sources"))
    else {
        return Ok(None);
    };
    let Value::Array(list) = &mut entries[i].1 else {
        return Err("rooms_meta: identity_sources is not a list".into());
    };
    let before = list.len();
    list.retain(|v| {
        !v.deserialized::<(VerifyingKey, [u8; 32])>()
            .is_ok_and(|(r, d)| r == *room && d == *delegate)
    });
    if list.len() == before {
        return Ok(None);
    }
    // The web UI leaves the field out when it is empty.
    if list.is_empty() {
        entries.remove(i);
    }
    let mut out = Vec::new();
    ciborium::ser::into_writer(&Value::Map(entries), &mut out)
        .map_err(|e| format!("rooms_meta: {e}"))?;
    Ok(Some(out))
}

#[cfg(test)]
#[path = "carry_tests.rs"]
mod tests;
