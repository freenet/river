//! The message history a client keeps on the user's own node.
//!
//! A room holds only its newest messages (`max_recent_messages`), so in a busy
//! room a message is gone within hours. Each client saves the messages it sees
//! in the chat delegate's key-value store, for the user's own scrollback and
//! search. Client only (the `history` feature): the contract and the delegate
//! never compile it, and the delegate sees opaque values under keys that start
//! with [`KEY_PREFIX`].
//!
//! **Not proof.** A record has no signature: the client checked it when the
//! message arrived. Never send a record to another client or into a room.
//!
//! **Only what arrives while a client is open is saved.** The delegate does not
//! record in the background.
//!
//! # Layout
//!
//! | Key | Holds |
//! |---|---|
//! | `history:index` | per room: its sealed chunks, hidden authors, the room it continues |
//! | `history:tail:<room>` | the newest records, rewritten as messages arrive |
//! | `history:chunk:<room>:<hash>` | a full, sealed chunk |
//! | `history:trial` | no messages: written to find out whether there is space |
//!
//! A node keeps old versions of a value it overwrites and counts them toward
//! the delegate's quota. So only the small tail is rewritten; a sealed chunk is
//! rewritten only when one of its messages is edited or deleted.
//!
//! Message, member and room ids are opaque bytes of any length, because all
//! three change with post-quantum rooms. [`Archive::link`] records that a room
//! continues another, and a [`Reader`] then shows both histories as one.
//!
//! # Several writers
//!
//! The web UI and the desktop app write the same store at the same time. Every
//! write is a compare-and-swap of a value just read, and records merge by
//! message id: a deletion wins, then the later edit. A deleted message stays as
//! an empty record, so a writer that has not seen the deletion cannot put the
//! text back. A chunk is listed in the index before it is stored and leaves the
//! tail last, so a crash never loses a record or leaves a chunk nothing lists;
//! a listed chunk that is missing reads as empty.
//!
//! # Space
//!
//! Room keys, signing keys and sent messages share the delegate's quota and come
//! first. So before it adds anything, the history proves with a trial write that
//! the store takes that much and still has [`Limits::spare`] left. If not, or at
//! [`Limits::cap`], it drops the oldest messages of the room that holds most, so
//! that a flood in one room does not push out the others. When something else is
//! refused all the same, [`Archive::make_room`] drops more.
//!
//! The spare space is not only for others. The delegate adds a key in several
//! writes, its list of keys last. If that list no longer fits, the delegate
//! answers nothing until there is space, and nothing can make any.
//!
//! Edits and deletions are applied even when there is no space for new messages.
//!
//! # What is removed
//!
//! - **Edited or deleted by its author:** the same in the history.
//! - **Author removed by a ban**, their own or that of someone who had invited
//!   them: hidden while the ban stands and after the room drops it. Shown again
//!   once the banned member is back in the room, or once the author has written
//!   in it after a new invitation from someone else. A ban counts only if its
//!   issuer had authority over the author by what was saved with the messages.
//! - **Room left:** its history is deleted ([`Archive::forget`]).

use crate::chat_delegate::{cbor_bytes, CasStoreResult};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

mod observe;
mod reader;
#[cfg(test)]
mod tests;

pub use observe::{hash_bans, member_id, member_text, message_id, observe, room_id};
pub use reader::{matches, Reader};

/// Every history key starts with this.
pub const KEY_PREFIX: &[u8] = b"history:";
const INDEX_KEY: &[u8] = b"history:index";
/// The format written. A value with a later one is read but never rewritten.
const FORMAT: u32 = 1;
const CAS_ATTEMPTS: usize = 8;
/// How long no new messages are saved once the store has no space for them.
const FULL_PAUSE_MS: i64 = 10 * 60 * 1000;
/// What a few more keys take: their names, here and in the delegate's list.
const KEYS: u64 = 1024;
/// The largest trial value. The web UI sends larger requests in pieces.
const MAX_TRIAL: u64 = 448 * 1024;
const TRIAL_KEY: &[u8] = b"history:trial";
/// How many chunks, newest first, are searched for the target of an action that
/// is not in the room now.
const MAX_SEARCHED: usize = 32;

/// How many generations of the chat delegate, the oldest rows of
/// `legacy_delegates.toml`, are from before there was any history.
pub const GENERATIONS_WITHOUT_HISTORY: usize = 41;

/// Whether a stored key belongs to the history. A walk that carries rooms to a
/// new delegate skips these: [`Archive::carry_from`] moves them.
pub fn is_history_key(key: &[u8]) -> bool {
    key.starts_with(KEY_PREFIX)
}

/// The chat delegate's key-value store.
///
/// `Err` means no usable answer came; a store that answered "no" is
/// [`CasStoreResult::Failed`].
#[allow(async_fn_in_trait)]
pub trait Store {
    /// The value and its generation (0 when absent).
    async fn get(&self, key: &[u8]) -> Result<(Option<Vec<u8>>, u64), String>;
    async fn cas(
        &self,
        key: &[u8],
        value: Vec<u8>,
        expected: u64,
    ) -> Result<CasStoreResult, String>;
    async fn delete(&self, key: &[u8]) -> Result<(), String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The store would not take a write: most likely the quota is used up.
    Refused(String),
    /// No usable answer, or too many concurrent writers. Try again later.
    Unavailable(String),
    /// A stored value this version cannot read, which it must not overwrite.
    Unreadable,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Refused(e) => write!(f, "the store refused the message history: {e}"),
            Error::Unavailable(e) => write!(f, "the message history is unavailable: {e}"),
            Error::Unreadable => f.write_str("the message history is in an unknown format"),
        }
    }
}

/// How much the history may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of stored values, over all rooms.
    pub cap: u64,
    /// The size at which a tail is sealed into a chunk.
    pub chunk: usize,
    /// Bytes the history leaves free for everything else.
    pub spare: u64,
}

impl Limits {
    /// The user's own node, where a delegate gets 64 MiB by default.
    pub const OWN_NODE: Limits = Limits {
        cap: 32 * 1024 * 1024,
        chunk: 64 * 1024,
        spare: 256 * 1024,
    };
    /// A hosted node, where each user gets 4 MiB by default for everything.
    pub const HOSTED: Limits = Limits {
        cap: 512 * 1024,
        chunk: 16 * 1024,
        spare: 128 * 1024,
    };
}

/// One saved message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: Vec<u8>,
    pub author: Vec<u8>,
    /// The author's nickname when the message was saved.
    pub nickname: String,
    /// Who had invited the author then, who had invited that member, and so on,
    /// without the room's owner: a ban on any of them removed the author too.
    pub inviters: Vec<Vec<u8>>,
    /// The time the author gave it, in ms since the epoch.
    pub time: i64,
    pub text: String,
    pub reply_to: Option<Vec<u8>>,
    /// The time of the last edit applied.
    pub edited: Option<i64>,
    pub deleted: bool,
}

impl Record {
    fn erase(&mut self) {
        self.deleted = true;
        self.text = String::new();
        self.reply_to = None;
        self.edited = None;
    }

    /// Take in another copy of the same message. Returns whether it changed.
    fn merge(&mut self, other: &Record) -> bool {
        if self.deleted || self.author != other.author {
            return false;
        }
        if other.deleted {
            self.erase();
            return true;
        }
        if other.edited > self.edited {
            self.text = other.text.clone();
            self.edited = other.edited;
            return true;
        }
        false
    }

    /// Apply an action by the room's rules: only the author may edit or delete,
    /// and a deleted message stays deleted. Returns whether it changed.
    fn apply(&mut self, action: &Action) -> bool {
        if self.deleted || self.author != action.author || self.id != action.target {
            return false;
        }
        match &action.kind {
            ActionKind::Delete => {
                self.erase();
                true
            }
            ActionKind::Edit(text) => {
                if self.edited.is_some_and(|at| at > action.time)
                    || (self.edited == Some(action.time) && self.text == *text)
                {
                    return false;
                }
                self.text = text.clone();
                self.edited = Some(action.time);
                true
            }
        }
    }

    /// Roughly what the record takes in a chunk.
    fn weight(&self) -> usize {
        self.text.len() + self.id.len() + self.reply_to.as_ref().map_or(0, Vec::len) + 40
    }
}

/// An edit or deletion in the room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub id: Vec<u8>,
    pub author: Vec<u8>,
    pub target: Vec<u8>,
    pub time: i64,
    pub kind: ActionKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionKind {
    Edit(String),
    Delete,
}

/// What a client sees in a room now ([`observe`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    pub room: Vec<u8>,
    /// Messages as first sent; `actions` holds their edits and deletions.
    pub messages: Vec<Record>,
    /// In the room's order.
    pub actions: Vec<Action>,
    /// The bans in force on members who are not in the room.
    pub banned: Vec<Ban>,
    /// Who is in the room now.
    pub present: Vec<Vec<u8>>,
}

/// A ban, with what shows whether it has authority over the author of a saved
/// message. The room alone cannot tell once it has dropped the target's member
/// record: anyone can then invite the target's key anew and ban it as the inviter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ban {
    pub member: Vec<u8>,
    /// It counts if the target came in through one of these: who issued the ban,
    /// and those who made the issuer a deputy. Empty: it counts for everyone,
    /// because it is the owner's or an owner's deputy's.
    pub by: Vec<Vec<u8>>,
}

/// [`Ban`] as stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Hidden {
    i: Bytes,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    by: Vec<Bytes>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
struct Bytes(#[serde(with = "cbor_bytes")] Vec<u8>);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Author {
    i: Bytes,
    n: String,
    /// [`Record::inviters`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    b: Vec<Bytes>,
}

/// A chunk or tail as stored. Authors are listed once.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Block {
    v: u32,
    #[serde(default)]
    authors: Vec<Author>,
    #[serde(default)]
    records: Vec<Row>,
    /// Tail only: actions whose target is nowhere in the history, so that it is
    /// not searched for them at every start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scanned: Vec<Bytes>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Row {
    i: Bytes,
    a: u32,
    t: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    x: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    r: Option<Bytes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    e: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    d: bool,
}

impl Block {
    fn new(records: &[Record], scanned: Vec<Bytes>) -> Block {
        let mut at = HashMap::new();
        let mut authors = Vec::new();
        let rows = records
            .iter()
            .map(|m| Row {
                i: Bytes(m.id.clone()),
                a: *at
                    .entry((&m.author, &m.nickname, &m.inviters))
                    .or_insert_with(|| {
                        authors.push(Author {
                            i: Bytes(m.author.clone()),
                            n: m.nickname.clone(),
                            b: m.inviters.iter().cloned().map(Bytes).collect(),
                        });
                        authors.len() as u32 - 1
                    }),
                t: m.time,
                x: m.text.clone(),
                r: m.reply_to.clone().map(Bytes),
                e: m.edited,
                d: m.deleted,
            })
            .collect();
        Block {
            v: FORMAT,
            authors,
            records: rows,
            scanned,
        }
    }

    fn into_records(self) -> Vec<Record> {
        let authors = self.authors;
        self.records
            .into_iter()
            .filter_map(|row| {
                let author = authors.get(row.a as usize)?;
                Some(Record {
                    id: row.i.0,
                    author: author.i.0.clone(),
                    nickname: author.n.clone(),
                    inviters: author.b.iter().map(|id| id.0.clone()).collect(),
                    time: row.t,
                    text: row.x,
                    reply_to: row.r.map(|r| r.0),
                    edited: row.e,
                    deleted: row.d,
                })
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Index {
    v: u32,
    #[serde(default)]
    rooms: Vec<RoomEntry>,
    /// Keys no longer listed above whose values are still to be deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    trash: Vec<Bytes>,
    /// The largest [`Limits::cap`] of the clients that write here, which is the
    /// one that counts: a client may not know that this is the user's own node.
    #[serde(default)]
    cap: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RoomEntry {
    room: Bytes,
    /// The room this one continues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prev: Option<Bytes>,
    /// Oldest first, in the order they were sealed.
    #[serde(default)]
    chunks: Vec<ChunkMeta>,
    /// The bans seen on members who were not back since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hidden: Vec<Hidden>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ChunkMeta {
    id: Bytes,
    first: i64,
    last: i64,
    bytes: u64,
    /// When it was sealed, by the clock of the client that did it.
    at: i64,
}

impl Index {
    fn room(&self, room: &[u8]) -> Option<&RoomEntry> {
        self.rooms.iter().find(|r| r.room.0 == room)
    }

    fn room_mut(&mut self, room: &[u8]) -> &mut RoomEntry {
        let at = match self.rooms.iter().position(|r| r.room.0 == room) {
            Some(at) => at,
            None => {
                self.rooms.push(RoomEntry {
                    room: Bytes(room.to_vec()),
                    prev: None,
                    chunks: Vec::new(),
                    hidden: Vec::new(),
                });
                self.rooms.len() - 1
            }
        };
        &mut self.rooms[at]
    }

    /// `room` and the rooms it continues, newest first.
    fn chain(&self, room: &[u8]) -> Vec<Vec<u8>> {
        let mut chain = vec![room.to_vec()];
        while let Some(prev) = self
            .room(&chain[chain.len() - 1])
            .and_then(|r| r.prev.as_ref())
        {
            if chain.contains(&prev.0) {
                break;
            }
            chain.push(prev.0.clone());
        }
        chain
    }
}

fn tail_key(room: &[u8]) -> Vec<u8> {
    format!("history:tail:{}", bs58::encode(room).into_string()).into_bytes()
}

fn chunk_key(room: &[u8], id: &[u8]) -> Vec<u8> {
    format!(
        "history:chunk:{}:{}",
        bs58::encode(room).into_string(),
        bs58::encode(id).into_string()
    )
    .into_bytes()
}

fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::into_writer(value, &mut out).expect("CBOR into a Vec cannot fail");
    out
}

/// An absent or emptied value decodes to `None`.
fn decode<T: DeserializeOwned>(value: Option<&[u8]>) -> Result<Option<T>, Error> {
    match value {
        None | Some([]) => Ok(None),
        Some(bytes) => ciborium::from_reader(bytes)
            .map(Some)
            .map_err(|_| Error::Unreadable),
    }
}

/// A tail or chunk: its records, and a tail's `scanned`.
type Contents = (Vec<Record>, Vec<Bytes>);

/// [`decode`] for a value about to be rewritten.
fn decode_block(value: Option<&[u8]>) -> Result<Option<Contents>, Error> {
    match decode::<Block>(value)? {
        Some(block) if block.v > FORMAT => Err(Error::Unreadable),
        Some(mut block) => {
            let scanned = std::mem::take(&mut block.scanned);
            Ok(Some((block.into_records(), scanned)))
        }
        None => Ok(None),
    }
}

fn decode_index(value: Option<&[u8]>) -> Result<Index, Error> {
    match decode::<Index>(value)? {
        Some(index) if index.v > FORMAT => Err(Error::Unreadable),
        Some(index) => Ok(index),
        None => Ok(Index {
            v: FORMAT,
            ..Index::default()
        }),
    }
}

async fn get<S: Store>(store: &S, key: &[u8]) -> Result<(Option<Vec<u8>>, u64), Error> {
    store.get(key).await.map_err(Error::Unavailable)
}

/// Read, change, and compare-and-swap one key. `change` returns the new value,
/// or `None` to leave it; it runs again on the other writer's value after a
/// conflict.
async fn update<S: Store>(
    store: &S,
    key: &[u8],
    mut change: impl FnMut(Option<&[u8]>) -> Result<Option<Vec<u8>>, Error>,
) -> Result<(), Error> {
    for _ in 0..CAS_ATTEMPTS {
        let (current, generation) = get(store, key).await?;
        let Some(new) = change(current.as_deref())? else {
            return Ok(());
        };
        if current.as_deref() == Some(new.as_slice()) {
            return Ok(());
        }
        match store.cas(key, new, generation).await {
            Ok(CasStoreResult::Stored { .. }) => return Ok(()),
            Ok(CasStoreResult::Conflict { .. }) => {}
            Ok(CasStoreResult::Failed(e)) => return Err(Error::Refused(e)),
            Err(e) => return Err(Error::Unavailable(e)),
        }
    }
    Err(Error::Unavailable("too many concurrent writers".into()))
}

async fn update_index<S: Store>(
    store: &S,
    mut change: impl FnMut(&mut Index),
) -> Result<Index, Error> {
    let mut out = Index::default();
    update(store, INDEX_KEY, |current| {
        let mut index = decode_index(current)?;
        let before = index.clone();
        change(&mut index);
        out = index.clone();
        Ok((index != before).then(|| encode(&index)))
    })
    .await?;
    Ok(out)
}

/// Delete a value. A full store can refuse even the delegate's note of the
/// deletion, but always takes a smaller value, which frees the space.
async fn delete<S: Store>(store: &S, key: &[u8]) -> Result<(), Error> {
    if store.delete(key).await.is_ok() {
        return Ok(());
    }
    update(store, key, |current| {
        Ok(current.is_some_and(|v| !v.is_empty()).then(Vec::new))
    })
    .await?;
    store.delete(key).await.map_err(Error::Unavailable)
}

/// Rewrite the value under `key` as it is. A node keeps the value before an
/// overwrite and counts it; this lets it drop a large one.
async fn rewrite<S: Store>(store: &S, key: &[u8]) -> Result<(), Error> {
    if let (Some(value), generation) = get(store, key).await? {
        store
            .cas(key, value, generation)
            .await
            .map_err(Error::Unavailable)?;
    }
    Ok(())
}

/// Write a trial value. Whether the store took it.
async fn set_trial<S: Store>(store: &S, value: Vec<u8>) -> Result<bool, Error> {
    match update(store, TRIAL_KEY, |_| Ok(Some(value.clone()))).await {
        Ok(()) => Ok(true),
        Err(Error::Refused(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the store takes `bytes` more, proved by writing and dropping them.
async fn fits<S: Store>(store: &S, bytes: u64) -> Result<bool, Error> {
    // Once its key is listed, the trial is one write, which a full store refuses
    // without harm.
    if !set_trial(store, vec![0]).await? {
        return Ok(false);
    }
    let taken = set_trial(store, vec![0xa5; bytes.min(MAX_TRIAL) as usize]).await?;
    // Twice, as in `rewrite`.
    set_trial(store, vec![1]).await?;
    set_trial(store, vec![0]).await?;
    Ok(taken)
}

/// The sizes of the tails of the rooms in `index`, in its order.
async fn tail_sizes<S: Store>(store: &S, index: &Index) -> Result<Vec<u64>, Error> {
    let mut sizes = Vec::new();
    for entry in &index.rooms {
        let (value, _) = get(store, &tail_key(&entry.room.0)).await?;
        sizes.push(value.map_or(0, |v| v.len() as u64));
    }
    Ok(sizes)
}

fn chunks_size(entry: &RoomEntry) -> u64 {
    entry.chunks.iter().map(|c| c.bytes).sum()
}

/// The oldest messages of a tail that is due to be sealed, as a chunk.
struct FullPart {
    records: Vec<Record>,
    bytes: Vec<u8>,
    /// The size of the whole tail.
    tail: usize,
}

async fn full_part<S: Store>(
    store: &S,
    room: &[u8],
    chunk: usize,
) -> Result<Option<FullPart>, Error> {
    let (value, _) = get(store, &tail_key(room)).await?;
    let tail = value.as_ref().map_or(0, Vec::len);
    let Some((mut records, _)) = decode_block(value.as_deref())? else {
        return Ok(None);
    };
    if tail < chunk || records.is_empty() {
        return Ok(None);
    }
    records.sort_by(|a, b| (a.time, &a.id).cmp(&(b.time, &b.id)));
    let mut weight = 0;
    let mut take = 0;
    while take < records.len() && (take == 0 || weight < chunk * 9 / 10) {
        weight += records[take].weight();
        take += 1;
    }
    records.truncate(take);
    let bytes = encode(&Block::new(&records, Vec::new()));
    Ok(Some(FullPart {
        records,
        bytes,
        tail,
    }))
}

/// Drop the oldest messages of a tail until about `keep` bytes are left.
async fn cut_tail<S: Store>(store: &S, room: &[u8], keep: u64) -> Result<(), Error> {
    let key = tail_key(room);
    update(store, &key, |current| {
        let Some((mut records, scanned)) = decode_block(current)? else {
            return Ok(None);
        };
        records.sort_by(|a, b| (a.time, &a.id).cmp(&(b.time, &b.id)));
        let mut from = records.len();
        let mut size = 0;
        while from > 0 && size + records[from - 1].weight() as u64 <= keep {
            from -= 1;
            size += records[from].weight() as u64;
        }
        records.drain(..from);
        Ok(Some(if records.is_empty() {
            Vec::new()
        } else {
            encode(&Block::new(&records, scanned))
        }))
    })
    .await?;
    rewrite(store, &key).await
}

/// What this client knows about a room's stored history, so that a room update
/// with nothing new costs no request.
#[derive(Default)]
struct Known {
    /// Messages in the room now that are in the history.
    saved: HashSet<Vec<u8>>,
    /// Actions in the room now that were applied.
    applied: HashSet<Vec<u8>>,
    /// Chunks whose message ids were looked at.
    chunks: HashSet<Vec<u8>>,
    hidden: Option<Vec<Hidden>>,
}

/// Drops history in growing steps while a trial fails.
struct MakingSpace {
    step: u64,
    freed: u64,
    /// Once this much went and the trial still fails, space is not the reason.
    enough: u64,
}

impl MakingSpace {
    fn new(limits: &Limits, needed: u64) -> MakingSpace {
        MakingSpace {
            step: limits.chunk as u64 / 4,
            freed: 0,
            enough: 2 * needed + 2 * limits.chunk as u64,
        }
    }

    /// Whether anything more was dropped.
    async fn more<S: Store>(&mut self, archive: &mut Archive, store: &S) -> Result<bool, Error> {
        if self.freed >= self.enough {
            return Ok(false);
        }
        let freed = archive.evict(store, self.step).await?;
        self.freed += freed;
        self.step *= 2;
        Ok(freed > 0)
    }
}

/// The writing side of the history. Keep one per client.
pub struct Archive {
    limits: Limits,
    rooms: HashMap<Vec<u8>, Known>,
    /// Bytes that may still be added on the strength of the last trial.
    credit: u64,
    /// There was no space for new messages: not tried again before this.
    paused_until: i64,
    /// The history was compared with the cap in this session.
    measured: bool,
}

impl Archive {
    pub fn new(limits: Limits) -> Archive {
        Archive {
            limits,
            rooms: HashMap::new(),
            credit: 0,
            paused_until: i64::MIN,
            measured: false,
        }
    }

    fn unsaved(&self, seen: &Observed) -> bool {
        let known = self.rooms.get(&seen.room);
        seen.messages
            .iter()
            .any(|m| known.is_none_or(|k| !k.saved.contains(&m.id)))
    }

    /// Edits, deletions or bans this client has not applied yet.
    fn unapplied(&self, seen: &Observed) -> bool {
        self.rooms.get(&seen.room).is_none_or(|known| {
            seen.actions.iter().any(|a| !known.applied.contains(&a.id))
                || known
                    .hidden
                    .as_ref()
                    .is_none_or(|hidden| *hidden != hidden_now(hidden, seen))
        })
    }

    /// Save what is new in a room, and apply its new edits, deletions and bans.
    /// Safe to repeat after any error, and no request if there is nothing to do.
    /// [`Error::Refused`] means that there was no space for the new messages.
    pub async fn save<S: Store>(
        &mut self,
        store: &S,
        seen: &Observed,
        now: i64,
    ) -> Result<(), Error> {
        let mut dropped = false;
        while self.unsaved(seen) || self.unapplied(seen) {
            if now < self.paused_until && !self.unapplied(seen) {
                return Err(no_space());
            }
            match self.try_save(store, seen, now).await {
                // One pass takes about a chunk of new messages.
                Ok(true) => {}
                Ok(false) => return Err(no_space()),
                // Something else took the space that was left.
                Err(Error::Refused(_)) if !dropped => {
                    dropped = true;
                    self.evict(store, self.limits.chunk as u64).await?;
                }
                Err(e) => {
                    if matches!(e, Error::Refused(_)) {
                        self.pause(now);
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// A pause under way is not made longer, or steady edits would keep it up.
    fn pause(&mut self, now: i64) {
        if now >= self.paused_until {
            self.paused_until = now + FULL_PAUSE_MS;
        }
    }

    /// One pass of [`Archive::save`]. Whether there was space for its messages.
    async fn try_save<S: Store>(
        &mut self,
        store: &S,
        seen: &Observed,
        now: i64,
    ) -> Result<bool, Error> {
        let room = &seen.room;
        let (value, _) = get(store, INDEX_KEY).await?;
        let index = decode_index(value.as_deref())?;
        // First, or a room joined again could lose its new tail to an old deletion.
        empty_trash(store, &index).await?;
        // The index is read again after the tail, because another writer lists a
        // chunk before it takes the messages out of the tail.
        let (in_tail, index) = if self.unsaved(seen) {
            let (value, _) = get(store, &tail_key(room)).await?;
            let tail = decode::<Block>(value.as_deref())?.unwrap_or_default();
            let (value, _) = get(store, INDEX_KEY).await?;
            (tail.records, decode_index(value.as_deref())?)
        } else {
            (Vec::new(), index)
        };
        let entry = index.room(room).cloned();
        let stored = entry.is_some();
        // Put back at the end: after an error it is learned again.
        let mut known = self.rooms.remove(room).unwrap_or_default();

        // Which of the room's messages are already stored.
        let in_room: HashMap<&[u8], i64> = seen
            .messages
            .iter()
            .map(|m| (m.id.as_slice(), m.time))
            .collect();
        known.saved.extend(
            in_tail
                .into_iter()
                .map(|row| row.i.0)
                .filter(|id| in_room.contains_key(id.as_slice())),
        );
        let oldest = in_room.values().min().copied().unwrap_or(i64::MAX);
        for chunk in entry.iter().flat_map(|e| &e.chunks) {
            if known.chunks.contains(&chunk.id.0) {
                continue;
            }
            if chunk.last >= oldest {
                let (value, _) = get(store, &chunk_key(room, &chunk.id.0)).await?;
                let block = decode::<Block>(value.as_deref())?.unwrap_or_default();
                for row in block.records {
                    if in_room.contains_key(row.i.0.as_slice()) {
                        known.saved.insert(row.i.0);
                    }
                }
            }
            known.chunks.insert(chunk.id.0.clone());
        }

        let mut new: Vec<Record> = seen
            .messages
            .iter()
            .filter(|m| !known.saved.contains(&m.id))
            .cloned()
            .collect();
        new.sort_by(|a, b| (a.time, &a.id).cmp(&(b.time, &b.id)));
        let mut size = 0;
        let mut take = 0;
        while take < new.len() && (take == 0 || size < self.limits.chunk) {
            size += new[take].weight();
            take += 1;
        }
        new.truncate(take);
        for m in &mut new {
            for action in &seen.actions {
                m.apply(action);
            }
        }
        let full = !new.is_empty() && !self.admit(store, size as u64 + KEYS, now).await?;
        if full {
            new.clear();
        }
        let actions: Vec<&Action> = seen
            .actions
            .iter()
            .filter(|a| !known.applied.contains(&a.id))
            .collect();
        let applied = || seen.actions.iter().map(|a| a.id.clone()).collect();

        if !stored && new.is_empty() {
            // Nothing of this room is stored that could be edited or hidden.
            known.applied = applied();
            known.hidden = Some(hidden_now(&[], seen));
            self.rooms.insert(room.clone(), known);
            return Ok(!full);
        }
        let index = update_index(store, |index| {
            index.cap = index.cap.max(self.limits.cap);
            let entry = index.room_mut(room);
            entry.hidden = hidden_now(&entry.hidden, seen);
        })
        .await?;
        let hidden = index.room(room).map(|r| r.hidden.clone());

        // Messages and actions into the tail. `chase` are the actions to look
        // for in sealed chunks too, with the target's time if it is known.
        let first = known.hidden.is_none();
        let mut chase: Vec<(&Action, Option<i64>)> = Vec::new();
        let mut tail_len = 0;
        update(store, &tail_key(room), |current| {
            let (mut records, scanned) = decode_block(current)?.unwrap_or_default();
            merge_into(&mut records, &new);
            chase.clear();
            for action in &actions {
                let mut time = in_room.get(action.target.as_slice()).copied();
                if let Some(record) = records.iter_mut().find(|m| m.id == action.target) {
                    record.apply(action);
                    time = Some(record.time);
                }
                // Only at the start: later, this client may have saved the
                // target after another one searched for it.
                let searched = first && scanned.iter().any(|s| s.0 == action.id);
                if time.is_some() || !searched {
                    chase.push((action, time));
                }
            }
            if records.is_empty() {
                tail_len = 0;
                return Ok(None);
            }
            let bytes = encode(&Block::new(&records, scanned));
            tail_len = bytes.len();
            Ok(Some(bytes))
        })
        .await?;
        known.saved.extend(new.into_iter().map(|m| m.id));

        // Then the chunks: those of the target's time, or newest first until it
        // is found. The index is read after the tail, because another writer
        // lists a chunk before it takes the messages out of the tail.
        let chunks = if chase.is_empty() {
            Vec::new()
        } else {
            let (value, _) = get(store, INDEX_KEY).await?;
            let index = decode_index(value.as_deref())?;
            index.room(room).map_or(Vec::new(), |r| r.chunks.clone())
        };
        let mut resized: Vec<(Bytes, u64)> = Vec::new();
        for (back, chunk) in chunks.iter().rev().enumerate() {
            let here: Vec<&Action> = chase
                .iter()
                .filter(|(_, time)| match time {
                    Some(t) => (chunk.first..=chunk.last).contains(t),
                    // Members act on what they see in the room, so the target is
                    // recent. An invented one must not cost the whole history.
                    None => back < MAX_SEARCHED,
                })
                .map(|(action, _)| *action)
                .collect();
            if here.is_empty() {
                continue;
            }
            let (found, bytes) = apply_to_chunk(store, room, &chunk.id.0, &here).await?;
            chase.retain(|(a, time)| time.is_some() || !found.contains(&a.id));
            if let Some(bytes) = bytes {
                resized.push((chunk.id.clone(), bytes));
            }
        }
        let lost: Vec<&Action> = chase
            .iter()
            .filter(|(_, time)| time.is_none())
            .map(|(action, _)| *action)
            .collect();
        if !resized.is_empty() {
            update_index(store, |index| {
                for chunk in &mut index.room_mut(room).chunks {
                    if let Some((_, bytes)) = resized.iter().find(|(id, _)| *id == chunk.id) {
                        chunk.bytes = *bytes;
                    }
                }
            })
            .await?;
        }
        if !lost.is_empty() {
            update(store, &tail_key(room), |current| {
                let Some((records, mut scanned)) = decode_block(current)? else {
                    return Ok(None);
                };
                // Only actions the room still holds are ever looked up.
                scanned.retain(|s| seen.actions.iter().any(|a| a.id == s.0));
                for action in &lost {
                    if !scanned.iter().any(|s| s.0 == action.id) {
                        scanned.push(Bytes(action.id.clone()));
                    }
                }
                Ok(Some(encode(&Block::new(&records, scanned))))
            })
            .await?;
        }

        known.applied = applied();
        known.saved.retain(|id| in_room.contains_key(id.as_slice()));
        known.hidden = hidden;
        self.rooms.insert(room.clone(), known);
        if full {
            return Ok(false);
        }
        let sealed = tail_len >= self.limits.chunk && self.seal(store, room, now).await?;
        if sealed || !stored || !self.measured {
            self.enforce_cap(store).await?;
        }
        Ok(true)
    }

    /// Move the full part of a tail into sealed chunks. Whether any was made.
    async fn seal<S: Store>(&mut self, store: &S, room: &[u8], now: i64) -> Result<bool, Error> {
        let mut sealed = false;
        loop {
            let Some(part) = full_part(store, room, self.limits.chunk).await? else {
                return Ok(sealed);
            };
            // For a moment the messages are stored twice.
            if !self
                .admit(store, part.bytes.len() as u64 + KEYS, now)
                .await?
            {
                if part.tail >= 2 * self.limits.chunk {
                    cut_tail(store, room, self.limits.chunk as u64).await?;
                }
                return Ok(sealed);
            }
            // Again: making space can have taken the oldest out of the tail.
            let Some(FullPart { records, bytes, .. }) =
                full_part(store, room, self.limits.chunk).await?
            else {
                return Ok(sealed);
            };
            let id = blake3::hash(&bytes).as_bytes()[..12].to_vec();
            let meta = ChunkMeta {
                id: Bytes(id.clone()),
                first: records[0].time,
                last: records[records.len() - 1].time,
                bytes: bytes.len() as u64,
                at: now,
            };

            update_index(store, |index| {
                let chunks = &mut index.room_mut(room).chunks;
                if !chunks.iter().any(|c| c.id == meta.id) {
                    chunks.push(meta.clone());
                }
            })
            .await?;
            let stored = update(store, &chunk_key(room, &id), |current| {
                Ok(decode_block(current)?.is_none().then(|| bytes.clone()))
            })
            .await;
            if let Err(e) = stored {
                // Best effort: a listed chunk that is missing reads as empty.
                let _ = update_index(store, |index| {
                    index.room_mut(room).chunks.retain(|c| c.id != meta.id);
                })
                .await;
                return Err(e);
            }
            trim_sealed(store, room, &id).await?;
            let known = self.rooms.entry(room.to_vec()).or_default();
            known.chunks.insert(id);
            sealed = true;
        }
    }

    /// Whether `bytes` may be added. While the store has no space for them and the
    /// spare, drops the oldest history, in steps, so that little more goes than is
    /// needed. This client does not save the dropped messages again, although the
    /// room may still hold them.
    async fn admit<S: Store>(&mut self, store: &S, bytes: u64, now: i64) -> Result<bool, Error> {
        if now < self.paused_until {
            return Ok(false);
        }
        let needed = bytes + self.trial_credit() + self.limits.spare;
        let mut space = MakingSpace::new(&self.limits, needed);
        while !self.proved(store, bytes).await? {
            if !space.more(self, store).await? {
                self.pause(now);
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// How much one trial lets in, so that not every message needs one.
    fn trial_credit(&self) -> u64 {
        self.limits.spare / 4
    }

    async fn proved<S: Store>(&mut self, store: &S, bytes: u64) -> Result<bool, Error> {
        if self.credit >= bytes {
            self.credit -= bytes;
            return Ok(true);
        }
        let credit = self.trial_credit();
        let fits = fits(store, bytes + credit + self.limits.spare).await?;
        self.credit = if fits { credit } else { 0 };
        Ok(fits)
    }

    /// Drop the oldest history until it is under the cap.
    async fn enforce_cap<S: Store>(&mut self, store: &S) -> Result<(), Error> {
        let (value, _) = get(store, INDEX_KEY).await?;
        let index = decode_index(value.as_deref())?;
        let cap = index.cap.max(self.limits.cap);
        let tails: u64 = tail_sizes(store, &index).await?.iter().sum();
        let total = tails + index.rooms.iter().map(chunks_size).sum::<u64>();
        if total > cap {
            // A little under, so that not every chunk evicts.
            self.evict(store, total - cap / 20 * 19).await?;
        }
        self.measured = true;
        Ok(())
    }

    /// Drop at least `bytes` of history, or all of it: each time the oldest of
    /// the room that holds most. Returns about how much went.
    async fn evict<S: Store>(&mut self, store: &S, bytes: u64) -> Result<u64, Error> {
        self.credit = 0;
        let (value, _) = get(store, INDEX_KEY).await?;
        let index = decode_index(value.as_deref())?;
        let before = tail_sizes(store, &index).await?;
        let mut tails = before.clone();
        let mut chunks: Vec<&[ChunkMeta]> = index.rooms.iter().map(|r| &r.chunks[..]).collect();
        let mut gone: Vec<(&[u8], &Bytes)> = Vec::new();
        let mut freed = 0;
        while freed < bytes {
            let size = |at: &usize| tails[*at] + chunks[*at].iter().map(|c| c.bytes).sum::<u64>();
            let largest = (0..tails.len()).max_by_key(size);
            let Some(at) = largest.filter(|at| size(at) > 0) else {
                break;
            };
            if let Some((oldest, rest)) = chunks[at].split_first() {
                gone.push((&index.rooms[at].room.0, &oldest.id));
                chunks[at] = rest;
                freed += oldest.bytes;
            } else {
                let left = if tails[at] < KEYS { 0 } else { tails[at] / 2 };
                freed += tails[at] - left;
                tails[at] = left;
            }
        }
        // Values first: in a full store the index cannot be relied on to change,
        // and a listed chunk that is missing reads as empty.
        for (room, id) in &gone {
            delete(store, &chunk_key(room, &id.0)).await?;
        }
        for (at, entry) in index.rooms.iter().enumerate() {
            if tails[at] < before[at] {
                cut_tail(store, &entry.room.0, tails[at]).await?;
            }
        }
        if !gone.is_empty() {
            update_index(store, |now| {
                for entry in &mut now.rooms {
                    let room = &entry.room.0;
                    entry
                        .chunks
                        .retain(|c| !gone.iter().any(|(r, id)| r == room && **id == c.id));
                }
            })
            .await?;
        }
        Ok(freed)
    }

    /// Call when the store refused to write `refused` bytes of something else.
    /// Drops history unless the store has space after all. Whether the write may
    /// work now.
    pub async fn make_room<S: Store>(&mut self, store: &S, refused: usize) -> Result<bool, Error> {
        if self.rooms(store).await?.is_empty() {
            return Ok(false);
        }
        let wanted = (refused as u64 + KEYS).max(self.limits.spare);
        if wanted > MAX_TRIAL {
            // A trial cannot tell.
            return Ok(self.evict(store, wanted).await? > 0);
        }
        let mut space = MakingSpace::new(&self.limits, wanted);
        while !fits(store, wanted).await? {
            if !space.more(self, store).await? {
                return Ok(space.freed > 0);
            }
        }
        Ok(true)
    }

    /// The rooms that have any history.
    pub async fn rooms<S: Store>(&self, store: &S) -> Result<Vec<Vec<u8>>, Error> {
        let (value, _) = get(store, INDEX_KEY).await?;
        let index = decode_index(value.as_deref())?;
        Ok(index.rooms.into_iter().map(|r| r.room.0).collect())
    }

    /// Delete a room's history, and that of the rooms it continues: the user
    /// left it. Does nothing while another room continues this one.
    pub async fn forget<S: Store>(&mut self, store: &S, room: &[u8]) -> Result<(), Error> {
        let index = update_index(store, |index| {
            if index
                .rooms
                .iter()
                .any(|r| r.prev.as_ref().is_some_and(|prev| prev.0 == room))
            {
                return;
            }
            let chain = index.chain(room);
            let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut index.rooms)
                .into_iter()
                .partition(|r| chain.contains(&r.room.0));
            index.rooms = kept;
            for entry in gone {
                let room = &entry.room.0;
                index.trash.push(Bytes(tail_key(room)));
                for chunk in &entry.chunks {
                    index.trash.push(Bytes(chunk_key(room, &chunk.id.0)));
                }
            }
        })
        .await?;
        let listed = |room: &Vec<u8>| index.room(room).is_some();
        self.rooms.retain(|room, _| listed(room));
        empty_trash(store, &index).await
    }

    /// Record that `room` continues `old` under a new id.
    pub async fn link<S: Store>(
        &mut self,
        store: &S,
        room: &[u8],
        old: &[u8],
    ) -> Result<(), Error> {
        update_index(store, |index| {
            if !index.chain(old).iter().any(|r| r == room) {
                index.room_mut(room).prev = Some(Bytes(old.to_vec()));
            }
        })
        .await
        .map(|_| ())
    }

    /// Move the history an earlier chat delegate holds into this one, newest
    /// first. What is over the cap is deleted there, and so is the oldest when
    /// there is no space: on a hosted node both count toward one quota. A value
    /// leaves the old store as soon as it is in the new one. Safe to run again
    /// after an error, and one read when there is nothing to move.
    pub async fn carry_from<O: Store, S: Store>(
        &mut self,
        old: &O,
        store: &S,
    ) -> Result<(), Error> {
        let (value, _) = get(old, INDEX_KEY).await?;
        if value.as_ref().is_none_or(Vec::is_empty) {
            return Ok(());
        }
        let from = decode_index(value.as_deref())?;
        empty_trash(old, &from).await?;
        // Oldest first. Those an earlier run moved are gone, and the index still
        // lists them: it goes last.
        let mut waiting: std::collections::VecDeque<(&[u8], &ChunkMeta)> = {
            let mut chunks: Vec<_> = from
                .rooms
                .iter()
                .flat_map(|r| r.chunks.iter().map(|c| (r.room.0.as_slice(), c)))
                .collect();
            chunks.sort_by_key(|(_, c)| c.at);
            chunks.into()
        };
        self.rooms.clear();

        self.prove_from(store, old, &mut waiting, KEYS).await?;
        let index = update_index(store, |index| {
            index.cap = index.cap.max(from.cap).max(self.limits.cap);
            for entry in &from.rooms {
                let to = index.room_mut(&entry.room.0);
                to.prev = to.prev.take().or_else(|| entry.prev.clone());
                for ban in &entry.hidden {
                    add_ban(&mut to.hidden, ban.clone());
                }
            }
        })
        .await?;
        for entry in &from.rooms {
            let key = tail_key(&entry.room.0);
            let (value, _) = get(old, &key).await?;
            let records = decode_block(value.as_deref())?.unwrap_or_default().0;
            if !records.is_empty() {
                let size = value.map_or(0, |v| v.len()) as u64 + KEYS;
                self.prove_from(store, old, &mut waiting, size).await?;
            }
            update(store, &key, |current| {
                let here = decode_block(current)?;
                if here.is_none() && records.is_empty() {
                    return Ok(None);
                }
                let mut here = here.unwrap_or_default().0;
                merge_into(&mut here, &records);
                // Without the actions that found no target: it may come now.
                Ok(Some(encode(&Block::new(&here, Vec::new()))))
            })
            .await?;
            delete(old, &key).await?;
        }

        let tails: u64 = tail_sizes(store, &index).await?.iter().sum();
        let mut total = tails + index.rooms.iter().map(chunks_size).sum::<u64>();
        while let Some((room, chunk)) = waiting.pop_back() {
            let key = chunk_key(room, &chunk.id.0);
            let here = index.room(room);
            let listed = here.is_some_and(|r| r.chunks.iter().any(|c| c.id == chunk.id));
            let value = match get(old, &key).await? {
                (Some(value), _) if !value.is_empty() => value,
                _ => continue,
            };
            if listed || total + chunk.bytes <= index.cap {
                let size = value.len() as u64 + KEYS;
                self.prove_from(store, old, &mut waiting, size).await?;
                update_index(store, |index| {
                    let chunks = &mut index.room_mut(room).chunks;
                    if !chunks.iter().any(|c| c.id == chunk.id) {
                        chunks.push(chunk.clone());
                        chunks.sort_by_key(|c| c.at);
                    }
                })
                .await?;
                update(store, &key, |current| {
                    Ok(current.is_none_or(<[u8]>::is_empty).then(|| value.clone()))
                })
                .await?;
                total += if listed { 0 } else { chunk.bytes };
            }
            delete(old, &key).await?;
        }
        delete(old, TRIAL_KEY).await?;
        delete(old, INDEX_KEY).await
    }

    /// [`Archive::proved`], dropping the oldest chunks of `old` for space.
    async fn prove_from<O: Store, S: Store>(
        &mut self,
        store: &S,
        old: &O,
        waiting: &mut std::collections::VecDeque<(&[u8], &ChunkMeta)>,
        bytes: u64,
    ) -> Result<(), Error> {
        while !self.proved(store, bytes).await? {
            let Some((room, chunk)) = waiting.pop_front() else {
                return Err(no_space());
            };
            delete(old, &chunk_key(room, &chunk.id.0)).await?;
        }
        Ok(())
    }
}

fn no_space() -> Error {
    Error::Refused("no space for more messages".into())
}

/// The most bans remembered per room.
const MAX_HIDDEN: usize = 1000;
/// The most members one remembered ban names as its authority.
const MAX_BY: usize = 8;

/// Add a ban to those remembered, or its authority to one of the same member.
fn add_ban(bans: &mut Vec<Hidden>, ban: Hidden) {
    let Some(known) = bans.iter_mut().find(|b| b.i == ban.i) else {
        bans.push(ban);
        return;
    };
    if known.by.is_empty() || ban.by.is_empty() {
        known.by.clear();
        return;
    }
    for by in ban.by {
        if known.by.len() < MAX_BY && !known.by.contains(&by) {
            known.by.push(by);
        }
    }
}

/// The bans to remember after seeing a room. Repeating it with the same room
/// changes nothing.
fn hidden_now(hidden: &[Hidden], seen: &Observed) -> Vec<Hidden> {
    let mut out = hidden.to_vec();
    out.retain(|ban| !seen.present.contains(&ban.i.0));
    for ban in &seen.banned {
        let by = ban.by.iter().take(MAX_BY).cloned().map(Bytes).collect();
        let i = Bytes(ban.member.clone());
        if out.len() < MAX_HIDDEN || out.iter().any(|b| b.i == i) {
            add_ban(&mut out, Hidden { i, by });
            continue;
        }
        // Too many: the oldest one the room has dropped makes way, but never the
        // owner's for a member's, or any member could push those out.
        let in_force: HashSet<&[u8]> = seen.banned.iter().map(|b| &b.member[..]).collect();
        let old = |b: &Hidden| !in_force.contains(&b.i.0[..]);
        let member = |b: &Hidden| !b.by.is_empty();
        let at = out.iter().position(|b| old(b) && member(b));
        let at = at.or_else(|| {
            let any = by.is_empty().then(|| out.iter().position(old))?;
            any.or_else(|| out.iter().rposition(member))
        });
        if let Some(at) = at {
            out.remove(at);
            out.push(Hidden { i, by });
        }
    }
    out
}

fn merge_into(records: &mut Vec<Record>, more: &[Record]) {
    let at: HashMap<Vec<u8>, usize> = records
        .iter()
        .enumerate()
        .map(|(i, m)| (m.id.clone(), i))
        .collect();
    for m in more {
        match at.get(&m.id) {
            Some(&i) => {
                records[i].merge(m);
            }
            None => records.push(m.clone()),
        }
    }
}

/// Apply `actions` to a chunk. Returns the ids of those whose target is in it,
/// and its new size if it changed.
async fn apply_to_chunk<S: Store>(
    store: &S,
    room: &[u8],
    id: &[u8],
    actions: &[&Action],
) -> Result<(HashSet<Vec<u8>>, Option<u64>), Error> {
    let mut found = HashSet::new();
    let mut size = None;
    update(store, &chunk_key(room, id), |current| {
        found.clear();
        size = None;
        // Gone (evicted): never bring it back.
        let Some((mut records, _)) = decode_block(current)? else {
            return Ok(None);
        };
        let mut changed = false;
        for action in actions {
            if let Some(record) = records.iter_mut().find(|m| m.id == action.target) {
                found.insert(action.id.clone());
                changed |= record.apply(action);
            }
        }
        Ok(changed.then(|| {
            let bytes = encode(&Block::new(&records, Vec::new()));
            size = Some(bytes.len() as u64);
            bytes
        }))
    })
    .await?;
    Ok((found, size))
}

/// Take out of a tail what the chunk `id` now holds. Another writer may have edited or deleted one of those messages since
/// the chunk was made: the chunk gets that before the tail loses it.
async fn trim_sealed<S: Store>(store: &S, room: &[u8], id: &[u8]) -> Result<(), Error> {
    let key = tail_key(room);
    for _ in 0..CAS_ATTEMPTS {
        let (chunk, _) = get(store, &chunk_key(room, id)).await?;
        let Some((sealed, _)) = decode_block(chunk.as_deref())? else {
            return Err(Error::Unavailable("a new chunk is gone".into()));
        };
        let sealed: HashMap<Vec<u8>, Record> =
            sealed.into_iter().map(|m| (m.id.clone(), m)).collect();
        let (tail, generation) = get(store, &key).await?;
        let Some((records, scanned)) = decode_block(tail.as_deref())? else {
            return Ok(());
        };
        let (here, keep): (Vec<Record>, Vec<Record>) = records
            .into_iter()
            .partition(|m| sealed.contains_key(&m.id));
        let newer: Vec<Record> = here
            .into_iter()
            .filter(|m| sealed[&m.id].clone().merge(m))
            .collect();
        if !newer.is_empty() {
            update(store, &chunk_key(room, id), |current| {
                let Some((mut records, _)) = decode_block(current)? else {
                    return Ok(None);
                };
                merge_into(&mut records, &newer);
                Ok(Some(encode(&Block::new(&records, Vec::new()))))
            })
            .await?;
        }
        let bytes = encode(&Block::new(&keep, scanned));
        match store.cas(&key, bytes, generation).await {
            Ok(CasStoreResult::Stored { .. }) => return Ok(()),
            Ok(CasStoreResult::Conflict { .. }) => {}
            Ok(CasStoreResult::Failed(e)) => return Err(Error::Refused(e)),
            Err(e) => return Err(Error::Unavailable(e)),
        }
    }
    Err(Error::Unavailable("too many concurrent writers".into()))
}

/// Delete the values an index no longer lists.
async fn empty_trash<S: Store>(store: &S, index: &Index) -> Result<(), Error> {
    if index.trash.is_empty() {
        return Ok(());
    }
    for key in &index.trash {
        delete(store, &key.0).await?;
    }
    update_index(store, |now| now.trash.retain(|k| !index.trash.contains(k)))
        .await
        .map(|_| ())
}
