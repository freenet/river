//! A second copy of the user's sent-DM texts, so "Move to my peer" can bring
//! them to a peer that already has some.
//!
//! River keeps the readable text of the direct messages the user sent in one
//! delegate secret, `outbound_dms`. "Move to my peer" copies the website's
//! secrets to the user's peer and, where both hold a secret of one name, keeps
//! the peer's. The node cannot merge the two (it sees opaque bytes under a hashed
//! name), so a user who had sent DMs from River in both places could no longer
//! read the ones sent from the website.
//!
//! So River on the website also stores the texts under
//! [`MOVED_DMS_STORAGE_KEY`], a name River on a peer never writes. The move
//! carries that secret across whatever the peer holds, the node adds its name to
//! the peer's key list, and the next load of River there merges it into
//! `outbound_dms` and deletes it. Deleting it lets a later move bring a newer
//! copy, and keeps texts the user has since dropped from coming back.
//!
//! Only the texts are copied. Archived threads are not: un-archiving leaves no
//! record, so merging another store's archives could undo it (freenet/river#776).

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

use dioxus::logger::tracing::{info, warn};
use freenet_stdlib::prelude::DelegateKey;
use river_core::chat_delegate::{
    CasStoreResult, ChatDelegateKey, ChatDelegateRequestMsg, ChatDelegateResponseMsg,
    OutboundDmEntry, OutboundDmStore, OUTBOUND_DMS_STORAGE_KEY,
};

use super::chat_delegate;
use super::freenet_api::delegate_migration::{NodeDelegateChannel, RiverDelegateChannel};
use super::freenet_api::response_handler::describe_delegate_response;

/// Where the website keeps the copy, in the same delegate as `outbound_dms`.
pub(crate) const MOVED_DMS_STORAGE_KEY: &[u8] = b"outbound_dms_from_website";

/// The hosts a freenet node accepts a "Move to my peer" from
/// (`hosted_migrate.rs` in freenet-core).
const WEBSITE_HOSTS: [&str; 2] = ["web.freenet.org", "try.freenet.org"];

/// The most the copy may take. The website gives each user 4 MiB for
/// everything, and the copy must not crowd out the rooms; past this the oldest
/// texts are left out of it.
const MAX_COPY_BYTES: usize = 256 * 1024;

/// Tries at the merge before leaving it to the next load.
const CAS_ATTEMPTS: usize = 5;

/// The entry of `WEBSITE_HOSTS` that `host` names, if any.
fn listed_website_host(host: &str) -> Option<&'static str> {
    WEBSITE_HOSTS
        .into_iter()
        .find(|h| h.eq_ignore_ascii_case(host))
}

/// The website host this page is on, or `None` on an installed node. The app
/// runs in a sandboxed iframe with an opaque origin, but its location still
/// names the host.
pub(crate) fn website_host() -> Option<&'static str> {
    #[cfg(target_arch = "wasm32")]
    let host = web_sys::window().and_then(|w| w.location().hostname().ok());
    #[cfg(not(target_arch = "wasm32"))]
    let host: Option<String> = None;
    host.and_then(|host| listed_website_host(&host))
}

/// Whether this page is River on the website.
pub(crate) fn on_website() -> bool {
    website_host().is_some()
}

fn encode(entries: Vec<OutboundDmEntry>) -> Result<Vec<u8>, String> {
    let store = OutboundDmStore {
        entries,
        hidden_threads: Vec::new(),
    };
    let mut out = Vec::new();
    ciborium::ser::into_writer(&store, &mut out).map_err(|e| format!("encode: {e}"))?;
    Ok(out)
}

/// Which of the two keys the current delegate lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Listed {
    sent_dms: bool,
    copy: bool,
}

impl Listed {
    pub(crate) fn from_keys(keys: &[ChatDelegateKey]) -> Self {
        let has = |key: &[u8]| keys.iter().any(|k| k.as_bytes() == key);
        Self {
            sent_dms: has(OUTBOUND_DMS_STORAGE_KEY),
            copy: has(MOVED_DMS_STORAGE_KEY),
        }
    }
}

/// The copy to store for `entries`: the newest that fit in `max_bytes`, in
/// the order given, so unchanged entries always encode to the same bytes.
fn encode_copy(entries: &[OutboundDmEntry], max_bytes: usize) -> Result<Vec<u8>, String> {
    let all = encode(entries.to_vec())?;
    if all.len() <= max_bytes {
        return Ok(all);
    }
    let empty = encode(Vec::new())?.len();
    // The list's length prefix grows by at most 8 bytes.
    let mut room = max_bytes.saturating_sub(empty + 8);
    let mut newest_first: Vec<usize> = (0..entries.len()).collect();
    newest_first.sort_by_key(|&i| std::cmp::Reverse(entries[i].timestamp));
    let mut keep = vec![false; entries.len()];
    for i in newest_first {
        let size = encode(vec![entries[i].clone()])?.len() - empty;
        if size > room {
            break;
        }
        room -= size;
        keep[i] = true;
    }
    let kept = entries.iter().zip(keep).filter(|(_, keep)| *keep);
    encode(kept.map(|(e, _)| e.clone()).collect())
}

fn sent_dms_key() -> ChatDelegateKey {
    ChatDelegateKey::new(OUTBOUND_DMS_STORAGE_KEY.to_vec())
}

fn copy_key() -> ChatDelegateKey {
    ChatDelegateKey::new(MOVED_DMS_STORAGE_KEY.to_vec())
}

/// Send `request` and require an answer.
async fn ask<C: RiverDelegateChannel>(
    channel: &C,
    delegate: &DelegateKey,
    request: ChatDelegateRequestMsg,
) -> Result<ChatDelegateResponseMsg, String> {
    channel
        .request(delegate, request)
        .await?
        .ok_or_else(|| "the delegate did not answer".to_string())
}

fn unexpected(response: &ChatDelegateResponseMsg) -> String {
    format!(
        "unexpected response: {}",
        describe_delegate_response(response)
    )
}

async fn read_copy<C: RiverDelegateChannel>(
    channel: &C,
    delegate: &DelegateKey,
) -> Result<Option<Vec<u8>>, String> {
    let request = ChatDelegateRequestMsg::GetRequest { key: copy_key() };
    match ask(channel, delegate, request).await? {
        ChatDelegateResponseMsg::GetResponse { key, value } if key == copy_key() => Ok(value),
        other => Err(unexpected(&other)),
    }
}

async fn store_copy<C: RiverDelegateChannel>(
    channel: &C,
    delegate: &DelegateKey,
    value: Vec<u8>,
) -> Result<(), String> {
    let request = ChatDelegateRequestMsg::StoreRequest {
        key: copy_key(),
        value,
    };
    match ask(channel, delegate, request).await? {
        ChatDelegateResponseMsg::StoreResponse { result, .. } => result,
        other => Err(unexpected(&other)),
    }
}

fn decode(bytes: &[u8]) -> Result<OutboundDmStore, String> {
    ciborium::from_reader(bytes).map_err(|e| format!("cannot read the stored sent DMs: {e}"))
}

/// The stored `outbound_dms` and its generation, for a compare-and-swap.
async fn read_sent_dms<C: RiverDelegateChannel>(
    channel: &C,
    delegate: &DelegateKey,
) -> Result<(Option<Vec<u8>>, u64), String> {
    let request = ChatDelegateRequestMsg::GetVersionedRequest {
        key: sent_dms_key(),
    };
    match ask(channel, delegate, request).await? {
        ChatDelegateResponseMsg::GetVersionedResponse {
            key,
            value,
            generation,
        } if key == sent_dms_key() => Ok((value, generation)),
        other => Err(unexpected(&other)),
    }
}

/// Bring the website's copy up to date: it is missing for a user who sent no
/// DM since this shipped, and outdated after a failed write or a save from a
/// tab on an older build. Works from the stored texts, not this tab's memory,
/// which another tab may have moved past, and never writes `outbound_dms`.
async fn refresh_copy<C: RiverDelegateChannel>(
    channel: &C,
    delegate: &DelegateKey,
) -> Result<(), String> {
    let (Some(sent), _) = read_sent_dms(channel, delegate).await? else {
        return Ok(());
    };
    let wanted = encode_copy(&decode(&sent)?.entries, MAX_COPY_BYTES)?;
    if read_copy(channel, delegate).await?.as_ref() == Some(&wanted) {
        return Ok(());
    }
    store_copy(channel, delegate, wanted).await
}

/// Add `moved` to `entries`, keeping the newer of two for one message. Returns
/// whether anything changed.
fn add_entries(entries: &mut Vec<OutboundDmEntry>, moved: &[OutboundDmEntry]) -> bool {
    let id = |e: &OutboundDmEntry| (e.room_owner_vk, e.recipient, e.purge_token);
    let mut at: HashMap<_, usize> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| (id(e), i))
        .collect();
    let mut changed = false;
    for entry in moved {
        match at.get(&id(entry)) {
            Some(&i) if entries[i].timestamp >= entry.timestamp => continue,
            Some(&i) => entries[i] = entry.clone(),
            None => {
                at.insert(id(entry), entries.len());
                entries.push(entry.clone());
            }
        }
        changed = true;
    }
    changed
}

/// Add `moved` to the stored `outbound_dms` by compare-and-swap, so a save by
/// another tab in between is merged with, not overwritten. A value that cannot
/// be read is left alone.
async fn add_to_sent_dms<C: RiverDelegateChannel>(
    channel: &C,
    delegate: &DelegateKey,
    sent_dms_listed: bool,
    moved: &[OutboundDmEntry],
) -> Result<(), String> {
    let (mut value, mut generation) = read_sent_dms(channel, delegate).await?;
    for _ in 0..CAS_ATTEMPTS {
        let mut store = match &value {
            Some(bytes) => decode(bytes)?,
            None if sent_dms_listed => return Err("the stored sent DMs did not read back".into()),
            None => OutboundDmStore::default(),
        };
        if !add_entries(&mut store.entries, moved) {
            return Ok(());
        }
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&store, &mut bytes).map_err(|e| format!("encode: {e}"))?;
        let request = ChatDelegateRequestMsg::CasStoreRequest {
            key: sent_dms_key(),
            value: bytes,
            expected_generation: generation,
        };
        match ask(channel, delegate, request).await? {
            ChatDelegateResponseMsg::CasStoreResponse { result, .. } => match result {
                CasStoreResult::Stored { .. } => return Ok(()),
                CasStoreResult::Conflict {
                    current_generation,
                    current_value,
                } => {
                    value = current_value;
                    generation = current_generation;
                }
                CasStoreResult::Failed(e) => return Err(e),
            },
            other => return Err(unexpected(&other)),
        }
    }
    Err("the stored sent DMs kept changing".to_string())
}

/// Merge the copy a move brought to this peer into the stored sent DMs and
/// `show` it in this session, then delete it. Any failure leaves the copy for
/// the next load. Returns how many texts it held, or `None` if there was none.
async fn take_copy<C, F, Fut>(
    channel: &C,
    delegate: &DelegateKey,
    sent_dms_listed: bool,
    show: F,
) -> Result<Option<usize>, String>
where
    C: RiverDelegateChannel,
    F: FnOnce(Vec<OutboundDmEntry>) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let Some(bytes) = read_copy(channel, delegate).await? else {
        // Listed, but another tab has taken it since. This session may have
        // read the sent DMs before that, and its next save writes its memory.
        if let (Some(sent), _) = read_sent_dms(channel, delegate).await? {
            show(decode(&sent)?.entries).await?;
        }
        return Ok(None);
    };
    let moved = decode(&bytes)?.entries;
    let count = moved.len();
    add_to_sent_dms(channel, delegate, sent_dms_listed, &moved).await?;
    // Before the delete: this session's next save writes what it holds in
    // memory, so the texts must be there too.
    show(moved).await?;
    let request = ChatDelegateRequestMsg::DeleteRequest { key: copy_key() };
    match ask(channel, delegate, request).await? {
        ChatDelegateResponseMsg::DeleteResponse { result, .. } => result?,
        other => return Err(unexpected(&other)),
    }
    Ok(Some(count))
}

/// What a load does: the website refreshes the copy, a peer takes it.
async fn on_load<C, F, Fut>(
    website: bool,
    listed: Listed,
    refused: &AtomicBool,
    channel: &C,
    delegate: &DelegateKey,
    show: F,
) -> Result<Option<usize>, String>
where
    C: RiverDelegateChannel,
    F: FnOnce(Vec<OutboundDmEntry>) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    match (website, listed) {
        (true, Listed { sent_dms: true, .. }) => {
            refresh_copy(channel, delegate).await?;
            refused.store(false, Ordering::Relaxed);
            Ok(None)
        }
        (false, Listed { copy: true, .. }) => {
            take_copy(channel, delegate, listed.sent_dms, show).await
        }
        _ => Ok(None),
    }
}

/// Merge `entries` into this session's sent DMs, dropping any the user has
/// deleted or sent under an identity since replaced. Returns once it has run.
async fn show_in_session(entries: Vec<OutboundDmEntry>) -> Result<(), String> {
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::util::defer(move || {
        chat_delegate::hydrate_outbound_dms_cache_now(entries);
        chat_delegate::prune_outbound_dms_for_purges();
        let _ = tx.send(());
    });
    rx.await
        .map_err(|_| "the merge was dropped before it ran".to_string())
}

/// Run once per load attempt, after the rooms, which tell which texts were
/// sent under a replaced identity.
pub(crate) async fn after_room_load(listed: Listed) {
    let _saves = chat_delegate::hold_outbound_dm_saves().await;
    let delegate = chat_delegate::current_delegate_key();
    let website = on_website();
    let result = on_load(
        website,
        listed,
        &COPY_REFUSED,
        &NodeDelegateChannel,
        &delegate,
        show_in_session,
    )
    .await;
    match result {
        Ok(Some(count)) => info!("Merged {} sent DMs moved from the website", count),
        Ok(None) => {}
        Err(e) => warn!("The sent-DM copy for a move is not up to date: {}", e),
    }
}

/// Set when the delegate did not store a copy, which it may go on refusing (a
/// full quota). An unanswered store holds the save for 10 s, so saves then skip
/// the copy until a load, which a reconnect also starts, has brought it up to
/// date.
static COPY_REFUSED: AtomicBool = AtomicBool::new(false);

/// After each `outbound_dms` save, which `entries` were the texts of: store the
/// website's copy. Best-effort, since the texts themselves are saved.
pub(crate) async fn after_save(entries: &[OutboundDmEntry]) {
    let delegate = chat_delegate::current_delegate_key();
    copy_after_save(
        on_website(),
        &COPY_REFUSED,
        &NodeDelegateChannel,
        &delegate,
        entries,
    )
    .await;
}

async fn copy_after_save<C: RiverDelegateChannel>(
    website: bool,
    refused: &AtomicBool,
    channel: &C,
    delegate: &DelegateKey,
    entries: &[OutboundDmEntry],
) {
    if !website || refused.load(Ordering::Relaxed) {
        return;
    }
    let stored = match encode_copy(entries, MAX_COPY_BYTES) {
        Ok(value) => store_copy(channel, delegate, value).await,
        Err(e) => Err(e),
    };
    if let Err(e) = stored {
        refused.store(true, Ordering::Relaxed);
        warn!("Could not store the sent-DM copy for a move: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::super::freenet_api::delegate_migration::tests_support::{
        successor_key, DelegateSim, MockChannel,
    };
    use super::*;
    use futures::executor::block_on;
    use river_core::chat_delegate::HiddenDmThreadEntry;
    use river_core::room_state::direct_messages::PurgeToken;
    use river_core::room_state::member::MemberId;
    use std::cell::RefCell;

    const BOTH: Listed = Listed {
        sent_dms: true,
        copy: true,
    };

    fn entry(token: u8, timestamp: u64, text: &str) -> OutboundDmEntry {
        OutboundDmEntry {
            room_owner_vk: [1; 32],
            sender: MemberId(freenet_scaffold::util::FastHash(2)),
            recipient: MemberId(freenet_scaffold::util::FastHash(3)),
            purge_token: PurgeToken([token; 16]),
            timestamp,
            plaintext: text.to_string(),
        }
    }

    fn encode(entries: &[OutboundDmEntry]) -> Vec<u8> {
        super::encode(entries.to_vec()).unwrap()
    }

    fn texts(bytes: &[u8]) -> Vec<String> {
        let entries = decode(bytes).unwrap().entries;
        entries.into_iter().map(|e| e.plaintext).collect()
    }

    fn channel() -> MockChannel {
        MockChannel::default().with_delegate(&successor_key(), DelegateSim::default())
    }

    fn channel_holding(sent: &[OutboundDmEntry], copy: Option<&[OutboundDmEntry]>) -> MockChannel {
        let channel = channel();
        channel.put(&successor_key(), OUTBOUND_DMS_STORAGE_KEY, &encode(sent));
        if let Some(copy) = copy {
            channel.put(&successor_key(), MOVED_DMS_STORAGE_KEY, &encode(copy));
        }
        channel
    }

    fn with_sim(channel: &MockChannel, change: impl FnOnce(&mut DelegateSim)) {
        let mut delegates = channel.delegates.borrow_mut();
        change(delegates.get_mut(successor_key().bytes()).unwrap());
    }

    fn sent(channel: &MockChannel) -> Option<Vec<u8>> {
        channel.stored(&successor_key(), OUTBOUND_DMS_STORAGE_KEY)
    }

    fn copy(channel: &MockChannel) -> Option<Vec<u8>> {
        channel.stored(&successor_key(), MOVED_DMS_STORAGE_KEY)
    }

    fn load(website: bool, listed: Listed, channel: &MockChannel) -> Result<Option<usize>, String> {
        load_with(website, listed, &AtomicBool::new(false), channel)
    }

    fn load_with(
        website: bool,
        listed: Listed,
        refused: &AtomicBool,
        channel: &MockChannel,
    ) -> Result<Option<usize>, String> {
        let show = |_| async { Ok(()) };
        let delegate = successor_key();
        block_on(on_load(website, listed, refused, channel, &delegate, show))
    }

    fn save_on(website: bool, refused: &AtomicBool, channel: &MockChannel, e: &[OutboundDmEntry]) {
        block_on(copy_after_save(
            website,
            refused,
            channel,
            &successor_key(),
            e,
        ));
    }

    /// What the node does on "Move to my peer": a secret the peer has is kept,
    /// any other is added, and the key lists are combined (which the simulator
    /// derives from what is stored).
    fn move_to_peer(website: &MockChannel, peer: &MockChannel) {
        for key in [OUTBOUND_DMS_STORAGE_KEY, MOVED_DMS_STORAGE_KEY] {
            let moving = website.stored(&successor_key(), key);
            if let (Some(value), None) = (moving, peer.stored(&successor_key(), key)) {
                peer.put(&successor_key(), key, &value);
            }
        }
    }

    /// The bug (backlog #569): DMs sent from River in both places.
    #[test]
    fn a_move_keeps_the_dms_sent_from_both_places() {
        let first = entry(1, 10, "from the website");
        let website = channel_holding(std::slice::from_ref(&first), None);
        save_on(
            true,
            &AtomicBool::new(false),
            &website,
            std::slice::from_ref(&first),
        );
        let peer = channel_holding(&[entry(2, 20, "from the peer")], None);

        move_to_peer(&website, &peer);
        assert_eq!(load(false, BOTH, &peer), Ok(Some(1)));
        assert_eq!(
            texts(&sent(&peer).unwrap()),
            ["from the peer", "from the website"]
        );
        assert_eq!(copy(&peer), None);

        // A second move brings what was sent on the website since, once each.
        let both = [first, entry(4, 40, "later")];
        save_on(true, &AtomicBool::new(false), &website, &both);
        move_to_peer(&website, &peer);
        assert_eq!(load(false, BOTH, &peer), Ok(Some(2)));
        assert_eq!(
            texts(&sent(&peer).unwrap()),
            ["from the peer", "from the website", "later"]
        );
    }

    /// A tab whose memory is behind the store must not write that memory: on
    /// the website, a load writes the copy only, from what is stored.
    #[test]
    fn a_load_on_the_website_writes_only_the_copy_from_what_is_stored() {
        let old = entry(1, 10, "a");
        let stored = [old.clone(), entry(2, 20, "b")];
        for before in [None, Some(std::slice::from_ref(&old)), Some(&stored[..])] {
            let website = channel_holding(&stored, before);
            assert_eq!(load(true, BOTH, &website), Ok(None));
            assert_eq!(sent(&website), Some(encode(&stored)));
            assert_eq!(copy(&website), Some(encode(&stored)));
            let writes = usize::from(before != Some(&stored[..]));
            assert_eq!(website.requests_to_successor("store:"), writes);
            assert_eq!(website.requests_to_successor("cas:"), 0);
        }
        // Texts the user has deleted leave the copy too.
        let website = channel_holding(&[], Some(&stored));
        load(true, BOTH, &website).unwrap();
        assert_eq!(copy(&website), Some(encode(&[])));
    }

    /// Sent DMs this build cannot read, or that did not read back, are neither
    /// overwritten nor taken for "none".
    #[test]
    fn unreadable_sent_dms_change_nothing() {
        let moved = [entry(1, 10, "text")];
        for website in [true, false] {
            let bad = channel_holding(&[], Some(&moved));
            bad.put(&successor_key(), OUTBOUND_DMS_STORAGE_KEY, b"not cbor");
            assert!(load(website, BOTH, &bad).is_err());
            assert_eq!(sent(&bad), Some(b"not cbor".to_vec()));
            assert_eq!(copy(&bad), Some(encode(&moved)));

            // Another tab took the copy first.
            let taken = channel();
            taken.put(&successor_key(), OUTBOUND_DMS_STORAGE_KEY, b"not cbor");
            assert!(load(website, BOTH, &taken).is_err());
            assert_eq!(sent(&taken), Some(b"not cbor".to_vec()));
            assert_eq!(copy(&taken), None);

            let missing = channel();
            missing.put(&successor_key(), MOVED_DMS_STORAGE_KEY, &encode(&moved));
            assert_eq!(load(website, BOTH, &missing).is_err(), !website);
            assert_eq!(sent(&missing), None);
            assert_eq!(copy(&missing), Some(encode(&moved)));
        }
    }

    #[test]
    fn a_peer_with_no_sent_dms_takes_the_copy() {
        let peer = channel();
        let moved = [entry(1, 10, "text")];
        peer.put(&successor_key(), MOVED_DMS_STORAGE_KEY, &encode(&moved));
        let listed = Listed {
            sent_dms: false,
            copy: true,
        };
        assert_eq!(load(false, listed, &peer), Ok(Some(1)));
        assert_eq!(sent(&peer), Some(encode(&moved)));
        assert_eq!(copy(&peer), None);
    }

    /// Another tab saves between this load's read and its write.
    #[test]
    fn the_merge_keeps_a_save_made_meanwhile_and_the_peers_archive() {
        let peer = channel_holding(&[], Some(&[entry(1, 10, "moved")]));
        let mut other_tab = Vec::new();
        let store = OutboundDmStore {
            entries: vec![entry(2, 20, "meanwhile")],
            hidden_threads: vec![HiddenDmThreadEntry {
                room_owner_vk: [1; 32],
                peer: MemberId(freenet_scaffold::util::FastHash(3)),
                hidden_at_ts: 5,
            }],
        };
        ciborium::ser::into_writer(&store, &mut other_tab).unwrap();
        with_sim(&peer, |sim| {
            sim.cas_interleave = Some((OUTBOUND_DMS_STORAGE_KEY.to_vec(), other_tab))
        });

        assert_eq!(load(false, BOTH, &peer), Ok(Some(1)));
        let stored = sent(&peer).unwrap();
        assert_eq!(texts(&stored), ["meanwhile", "moved"]);
        assert_eq!(decode(&stored).unwrap().hidden_threads.len(), 1);
    }

    #[test]
    fn the_newer_text_of_one_message_wins() {
        let mut held = vec![entry(1, 10, "old"), entry(2, 20, "new")];
        assert!(add_entries(
            &mut held,
            &[entry(1, 11, "newer"), entry(2, 19, "older")]
        ));
        let now: Vec<_> = held.iter().map(|e| e.plaintext.as_str()).collect();
        assert_eq!(now, ["newer", "new"]);
        let same = held.clone();
        assert!(!add_entries(&mut held, &same));
    }

    /// The copy goes only after the texts are both stored and in memory: the
    /// session's next save writes its memory.
    #[test]
    fn the_copy_is_deleted_last() {
        let peer = channel_holding(&[], Some(&[entry(1, 10, "text")]));
        let shown = RefCell::new(0);
        let show = |e: Vec<OutboundDmEntry>| {
            *shown.borrow_mut() = e.len();
            assert_eq!(texts(&sent(&peer).unwrap()), ["text"]);
            assert!(copy(&peer).is_some());
            async { Err("the merge was dropped".to_string()) }
        };
        let refused = AtomicBool::new(false);
        let delegate = successor_key();
        assert!(block_on(on_load(false, BOTH, &refused, &peer, &delegate, show)).is_err());
        assert_eq!(*shown.borrow(), 1);
        assert!(copy(&peer).is_some());
        // The next load finishes, without storing the text twice.
        assert_eq!(load(false, BOTH, &peer), Ok(Some(1)));
        assert_eq!(texts(&sent(&peer).unwrap()), ["text"]);
        assert_eq!(copy(&peer), None);
    }

    /// The peer's store is full, or keeps changing: the texts are not there, so
    /// the copy must stay.
    #[test]
    fn the_copy_stays_when_the_merge_is_not_stored() {
        let own = [entry(2, 20, "own")];
        let moved = [entry(1, 10, "moved")];
        let changes: [fn(&mut DelegateSim); 2] = [
            |sim| sim.cas_error = Some("quota".to_string()),
            |sim| sim.cas_always_conflicts = true,
        ];
        for change in changes {
            let peer = channel_holding(&own, Some(&moved));
            with_sim(&peer, change);
            assert!(load(false, BOTH, &peer).is_err());
            assert_eq!(sent(&peer), Some(encode(&own)));
            assert_eq!(copy(&peer), Some(encode(&moved)));
        }
    }

    #[test]
    fn a_refused_delete_is_finished_by_the_next_load() {
        let peer = channel_holding(&[], Some(&[entry(1, 10, "text")]));
        with_sim(&peer, |sim| sim.delete_error = Some("no".to_string()));
        assert!(load(false, BOTH, &peer).is_err());
        assert!(copy(&peer).is_some());
        with_sim(&peer, |sim| sim.delete_error = None);
        assert_eq!(load(false, BOTH, &peer), Ok(Some(1)));
        assert_eq!(texts(&sent(&peer).unwrap()), ["text"]);
        assert_eq!(copy(&peer), None);
    }

    /// Two tabs load after a move and the other one takes the copy first. This
    /// one may hold the sent DMs from before the merge.
    #[test]
    fn a_copy_another_tab_took_still_reaches_this_session() {
        let merged = [entry(2, 20, "own"), entry(1, 10, "moved")];
        let peer = channel_holding(&merged, None);
        let shown = RefCell::new(Vec::new());
        let show = |e: Vec<OutboundDmEntry>| {
            shown
                .borrow_mut()
                .extend(e.into_iter().map(|e| e.plaintext));
            async { Ok(()) }
        };
        let refused = AtomicBool::new(false);
        let delegate = successor_key();
        let took = block_on(on_load(false, BOTH, &refused, &peer, &delegate, show));
        assert_eq!(took, Ok(None));
        assert_eq!(*shown.borrow(), ["own", "moved"]);
    }

    #[test]
    fn a_copy_this_build_cannot_read_is_left_alone() {
        let peer = channel_holding(&[], None);
        peer.put(&successor_key(), MOVED_DMS_STORAGE_KEY, b"not cbor");
        assert!(load(false, BOTH, &peer).is_err());
        assert_eq!(copy(&peer), Some(b"not cbor".to_vec()));
        assert_eq!(sent(&peer), Some(encode(&[])));
    }

    #[test]
    fn a_load_with_nothing_to_do_asks_the_delegate_nothing() {
        let channel = channel_holding(&[entry(1, 10, "a")], None);
        let only = |sent_dms, copy| Listed { sent_dms, copy };
        for (website, listed) in [
            (false, only(true, false)),
            (false, only(false, false)),
            (true, only(false, false)),
            (true, only(false, true)),
        ] {
            assert_eq!(load(website, listed, &channel), Ok(None));
        }
        assert_eq!(channel.requests_to_successor(""), 0);
        // An unanswered request is an error, not "nothing there".
        channel.silence(&successor_key(), true);
        assert!(load(true, BOTH, &channel).is_err());
        assert!(load(false, BOTH, &channel).is_err());
    }

    /// A peer must never write the copy: the node would then keep the peer's
    /// on the next move, which is the bug this fixes.
    #[test]
    fn only_the_website_writes_the_copy_and_stops_once_refused() {
        let entries = [entry(1, 10, "a")];
        let peer = channel();
        save_on(false, &AtomicBool::new(false), &peer, &entries);
        assert_eq!(peer.requests_to_successor(""), 0);

        let full = MockChannel::default().with_delegate(
            &successor_key(),
            DelegateSim {
                store_error: Some("quota".to_string()),
                ..Default::default()
            },
        );
        let refused = AtomicBool::new(false);
        save_on(true, &refused, &full, &entries);
        save_on(true, &refused, &full, &entries);
        assert_eq!(full.requests_to_successor("store:"), 1);

        // A load that cannot store it either leaves saves skipping it; one that
        // can lets them write it again.
        full.put(
            &successor_key(),
            OUTBOUND_DMS_STORAGE_KEY,
            &encode(&entries),
        );
        assert!(load_with(true, BOTH, &refused, &full).is_err());
        assert!(refused.load(Ordering::Relaxed));
        with_sim(&full, |sim| sim.store_error = None);
        load_with(true, BOTH, &refused, &full).unwrap();
        let more = [entries[0].clone(), entry(2, 20, "b")];
        save_on(true, &refused, &full, &more);
        assert_eq!(copy(&full), Some(encode(&more)));
    }

    #[test]
    fn a_large_copy_keeps_the_newest_texts_within_the_limit() {
        let entries: Vec<_> = [(1, 30), (2, 10), (3, 40), (4, 20)]
            .map(|(token, ts)| entry(token, ts, &format!("{ts}{}", "x".repeat(998))))
            .to_vec();
        let all = encode_copy(&entries, usize::MAX).unwrap();
        assert_eq!(texts(&all).len(), 4);
        // An exact fit keeps everything; one byte less drops only the oldest.
        assert_eq!(encode_copy(&entries, all.len()).unwrap(), all);
        let cut = encode_copy(&entries, all.len() - 1).unwrap();
        assert!(cut.len() < all.len());
        let kept: Vec<String> = texts(&cut).iter().map(|t| t[..2].to_string()).collect();
        assert_eq!(kept, ["30", "40", "20"]);
        assert!(texts(&encode_copy(&entries, 10).unwrap()).is_empty());
    }

    #[test]
    fn the_listed_keys_are_told_apart() {
        let keys = |ks: &[&[u8]]| -> Vec<_> {
            ks.iter()
                .map(|k| ChatDelegateKey::new(k.to_vec()))
                .collect()
        };
        let listed = |ks: &[&[u8]]| Listed::from_keys(&keys(ks));
        assert_eq!(
            listed(&[b"rooms_meta", OUTBOUND_DMS_STORAGE_KEY]),
            Listed {
                sent_dms: true,
                copy: false
            }
        );
        assert_eq!(
            listed(&[MOVED_DMS_STORAGE_KEY, b"rooms_meta"]),
            Listed {
                sent_dms: false,
                copy: true
            }
        );
    }

    #[test]
    fn the_website_is_told_by_its_exact_host() {
        for (host, listed) in [
            ("web.freenet.org", "web.freenet.org"),
            ("try.freenet.org", "try.freenet.org"),
            ("Web.Freenet.org", "web.freenet.org"),
        ] {
            assert_eq!(listed_website_host(host), Some(listed));
        }
        for host in [
            "127.0.0.1",
            "localhost",
            "",
            "freenet.org",
            "web.freenet.org.example.com",
            "xweb.freenet.org",
        ] {
            assert_eq!(listed_website_host(host), None, "{host}");
        }
    }

    /// The lines that need a browser or its signals to run.
    #[test]
    fn the_copy_is_wired_into_the_save_and_the_load() {
        let strip = |s: &str| s.split_whitespace().collect::<String>();
        let between = |src: &str, from: &str, to: &str| {
            let (from, to) = (strip(from), strip(to));
            let start = src.find(&from).unwrap_or_else(|| panic!("{from}"));
            let end = src[start..].find(&to).unwrap_or_else(|| panic!("{to}"));
            src[start..start + end].to_string()
        };
        let production = |src: &str| strip(src.split("\nmod tests {").next().unwrap());

        let save = between(
            &strip(include_str!("chat_delegate.rs")),
            "async fn do_save_outbound_dms_to_delegate()",
            "pub fn save_outbound_dm_now(",
        );
        let primary = save.find("send_delegate_request(request).await").unwrap();
        let copy = save.find("moved_dms::after_save(&store.entries).await;");
        assert!(primary < copy.unwrap());

        let handler = production(include_str!("freenet_api/response_handler.rs"));
        assert!(handler.contains(&strip(
            "let listed = moved_dms::Listed::from_keys(&keys);
             crate::util::safe_spawn_local(async move {
                 load_rooms_per_room(keys).await;
                 moved_dms::after_room_load(listed).await;"
        )));

        let here = production(include_str!("moved_dms.rs"));
        let load = between(
            &here,
            "pub(crate) async fn after_room_load(",
            "static COPY_REFUSED",
        );
        assert!(load.contains(&strip(
            "{ let _saves = chat_delegate::hold_outbound_dm_saves().await;"
        )));
        assert!(load.contains(&strip(
            "let website = on_website(); let result = on_load( website, listed, &COPY_REFUSED,"
        )));
        let save = between(
            &here,
            "pub(crate) async fn after_save(",
            "async fn copy_after_save",
        );
        assert!(save.contains(&strip("copy_after_save( on_website(), &COPY_REFUSED,")));
        let host = between(&here, "pub(crate) fn website_host()", "fn encode(");
        assert!(host.contains("w.location().hostname().ok()"));
        assert!(host.contains("host.and_then(|host|listed_website_host(&host))"));
        assert!(host.contains(&strip(
            "fn on_website() -> bool { website_host().is_some() }"
        )));
        let show = between(&here, "async fn show_in_session(", "/// Run once per load");
        let steps = [
            "hydrate_outbound_dms_cache_now(entries);",
            "prune_outbound_dms_for_purges();",
            "tx.send(());",
            "rx.await",
        ]
        .map(|step| show.find(step).unwrap_or_else(|| panic!("{step}")));
        assert!(steps.is_sorted());
    }
}
