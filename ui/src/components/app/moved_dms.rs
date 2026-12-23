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

use std::future::Future;

use dioxus::logger::tracing::{info, warn};
use freenet_stdlib::prelude::DelegateKey;
use river_core::chat_delegate::{
    ChatDelegateKey, ChatDelegateRequestMsg, ChatDelegateResponseMsg, OutboundDmEntry,
    OutboundDmStore,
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
const MAX_COPY_BYTES: usize = 512 * 1024;

fn is_website_host(host: &str) -> bool {
    WEBSITE_HOSTS.iter().any(|h| h.eq_ignore_ascii_case(host))
}

/// Whether this page is River on the website. The app runs in a sandboxed
/// iframe with an opaque origin, but its location still names the host.
pub(crate) fn on_website() -> bool {
    #[cfg(target_arch = "wasm32")]
    let host = web_sys::window().and_then(|w| w.location().hostname().ok());
    #[cfg(not(target_arch = "wasm32"))]
    let host: Option<String> = None;
    host.is_some_and(|host| is_website_host(&host))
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

/// Whether a delegate's key list names the copy.
pub(crate) fn is_listed(keys: &[ChatDelegateKey]) -> bool {
    keys.iter().any(|k| k.as_bytes() == MOVED_DMS_STORAGE_KEY)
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

/// Store the website's copy of `entries`.
pub(crate) async fn store_copy<C: RiverDelegateChannel>(
    channel: &C,
    delegate: &DelegateKey,
    entries: &[OutboundDmEntry],
) -> Result<(), String> {
    let request = ChatDelegateRequestMsg::StoreRequest {
        key: copy_key(),
        value: encode_copy(entries, MAX_COPY_BYTES)?,
    };
    match ask(channel, delegate, request).await? {
        ChatDelegateResponseMsg::StoreResponse { result, .. } => result,
        other => Err(unexpected(&other)),
    }
}

/// Whether the stored copy is not the one `entries` call for: never written, or
/// left behind by a failed write or a tab on an older build.
async fn copy_is_stale<C: RiverDelegateChannel>(
    channel: &C,
    delegate: &DelegateKey,
    entries: &[OutboundDmEntry],
) -> Result<bool, String> {
    let stored = read_copy(channel, delegate).await?;
    Ok(stored != Some(encode_copy(entries, MAX_COPY_BYTES)?))
}

/// Merge the copy a move brought to this peer, then delete it. `merge_and_save`
/// must return `Ok` only once the merged texts are stored: after that the copy
/// is gone. Any failure leaves the copy for the next load. Returns how many
/// texts the copy held, or `None` if there was none.
async fn take_copy<C, F, Fut>(
    channel: &C,
    delegate: &DelegateKey,
    merge_and_save: F,
) -> Result<Option<usize>, String>
where
    C: RiverDelegateChannel,
    F: FnOnce(Vec<OutboundDmEntry>) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let Some(bytes) = read_copy(channel, delegate).await? else {
        return Ok(None);
    };
    let entries = ciborium::from_reader::<OutboundDmStore, _>(&bytes[..])
        .map_err(|e| format!("cannot read the copy: {e}"))?
        .entries;
    let count = entries.len();
    merge_and_save(entries).await?;
    let request = ChatDelegateRequestMsg::DeleteRequest { key: copy_key() };
    match ask(channel, delegate, request).await? {
        ChatDelegateResponseMsg::DeleteResponse { result, .. } => result?,
        other => return Err(unexpected(&other)),
    }
    Ok(Some(count))
}

/// Merge `entries` into this session's sent DMs and save them.
async fn merge_and_save(entries: Vec<OutboundDmEntry>) -> Result<(), String> {
    // The save reads the merged texts, so wait for the deferred merge to run.
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::util::defer(move || {
        chat_delegate::hydrate_outbound_dms_cache_now(entries);
        chat_delegate::prune_outbound_dms_for_purges();
        let _ = tx.send(());
    });
    rx.await
        .map_err(|_| "the merge was dropped before it ran".to_string())?;
    chat_delegate::save_outbound_dms_to_delegate().await
}

/// Run once per load, after the rooms: the merge drops texts sent under an
/// identity the user has since replaced, which it can only tell from the room.
/// `copy_listed` is whether the current delegate lists the copy.
pub(crate) async fn after_room_load(copy_listed: bool) {
    let website = on_website();
    if !website && !copy_listed {
        return;
    }
    // Before then the texts in memory are not yet the stored ones.
    if !chat_delegate::outbound_dms_hydrated().await {
        return;
    }
    let delegate = chat_delegate::current_delegate_key();
    if website {
        let Some(entries) = chat_delegate::outbound_dm_entries() else {
            return;
        };
        if entries.is_empty() && !copy_listed {
            return;
        }
        match copy_is_stale(&NodeDelegateChannel, &delegate, &entries).await {
            // The ordinary save writes the copy too, in order with other saves.
            Ok(true) => {
                if let Err(e) = chat_delegate::save_outbound_dms_to_delegate().await {
                    warn!("Could not refresh the sent-DM copy for a move: {}", e);
                }
            }
            Ok(false) => {}
            Err(e) => warn!("Could not check the sent-DM copy for a move: {}", e),
        }
    } else {
        match take_copy(&NodeDelegateChannel, &delegate, merge_and_save).await {
            Ok(Some(count)) => info!("Merged {} sent DMs moved from the website", count),
            Ok(None) => {}
            Err(e) => warn!("Sent DMs moved from the website are not merged yet: {}", e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::chat_delegate::OUTBOUND_DMS_STORAGE_KEY;
    use super::super::freenet_api::delegate_migration::tests_support::{
        successor_key, DelegateSim, MockChannel,
    };
    use super::*;
    use futures::executor::block_on;
    use river_core::room_state::direct_messages::PurgeToken;
    use river_core::room_state::member::MemberId;
    use std::cell::RefCell;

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

    fn encode(entries: Vec<OutboundDmEntry>) -> Vec<u8> {
        super::encode(entries).unwrap()
    }

    fn texts(bytes: &[u8]) -> Vec<String> {
        ciborium::from_reader::<OutboundDmStore, _>(bytes)
            .unwrap()
            .entries
            .into_iter()
            .map(|e| e.plaintext)
            .collect()
    }

    fn store(channel: &MockChannel, key: &[u8]) -> Option<Vec<u8>> {
        channel.stored(&successor_key(), key)
    }

    /// What the node does on "Move to my peer": a secret the peer has is kept,
    /// any other is added, and the key lists are combined (which the simulator
    /// derives from what is stored).
    fn move_to_peer(website: &MockChannel, peer: &MockChannel) {
        for key in [OUTBOUND_DMS_STORAGE_KEY, MOVED_DMS_STORAGE_KEY] {
            if let (Some(value), None) = (store(website, key), store(peer, key)) {
                peer.put(&successor_key(), key, &value);
            }
        }
    }

    /// River's merge on the peer, reduced to its effect on the store.
    async fn merge_on_peer(
        peer: &MockChannel,
        entries: Vec<OutboundDmEntry>,
    ) -> Result<(), String> {
        let own = store(peer, OUTBOUND_DMS_STORAGE_KEY).unwrap();
        let mut all = ciborium::from_reader::<OutboundDmStore, _>(&own[..])
            .unwrap()
            .entries;
        all.extend(entries);
        peer.put(&successor_key(), OUTBOUND_DMS_STORAGE_KEY, &encode(all));
        Ok(())
    }

    fn channel() -> MockChannel {
        MockChannel::default().with_delegate(&successor_key(), DelegateSim::default())
    }

    /// The bug (backlog #569): DMs sent from River in both places.
    #[test]
    fn a_move_keeps_the_dms_sent_from_both_places() {
        let (website, peer) = (channel(), channel());
        let sent_there = vec![entry(1, 10, "from the website")];
        website.put(
            &successor_key(),
            OUTBOUND_DMS_STORAGE_KEY,
            &encode(sent_there.clone()),
        );
        block_on(store_copy(&website, &successor_key(), &sent_there)).unwrap();
        peer.put(
            &successor_key(),
            OUTBOUND_DMS_STORAGE_KEY,
            &encode(vec![entry(2, 20, "from the peer")]),
        );

        move_to_peer(&website, &peer);
        let took = block_on(take_copy(&peer, &successor_key(), |e| {
            merge_on_peer(&peer, e)
        }));

        assert_eq!(took, Ok(Some(1)));
        assert_eq!(
            texts(&store(&peer, OUTBOUND_DMS_STORAGE_KEY).unwrap()),
            ["from the peer", "from the website"]
        );
        assert_eq!(store(&peer, MOVED_DMS_STORAGE_KEY), None);

        // A second move brings what was sent on the website since.
        let more = vec![entry(1, 10, "from the website"), entry(4, 40, "later")];
        block_on(store_copy(&website, &successor_key(), &more)).unwrap();
        move_to_peer(&website, &peer);
        let seen = RefCell::new(0);
        block_on(take_copy(&peer, &successor_key(), |e| {
            *seen.borrow_mut() = e.len();
            merge_on_peer(&peer, e)
        }))
        .unwrap();
        assert_eq!(*seen.borrow(), 2);
    }

    /// Deleting the copy before the merge is stored would lose the texts.
    #[test]
    fn the_copy_stays_until_the_merge_is_stored() {
        let peer = channel();
        let copy = encode(vec![entry(1, 10, "text")]);
        peer.put(&successor_key(), MOVED_DMS_STORAGE_KEY, &copy);

        let result = block_on(take_copy(&peer, &successor_key(), |_| async {
            assert!(store(&peer, MOVED_DMS_STORAGE_KEY).is_some());
            Err("the save failed".to_string())
        }));

        assert!(result.is_err());
        assert_eq!(store(&peer, MOVED_DMS_STORAGE_KEY), Some(copy));
    }

    #[test]
    fn a_copy_this_build_cannot_read_is_left_alone() {
        let peer = channel();
        peer.put(&successor_key(), MOVED_DMS_STORAGE_KEY, b"not cbor");
        let result = block_on(take_copy(&peer, &successor_key(), |_| async {
            panic!("nothing to merge")
        }));
        assert!(result.is_err());
        assert!(store(&peer, MOVED_DMS_STORAGE_KEY).is_some());
    }

    #[test]
    fn no_copy_and_no_answer_merge_nothing() {
        let peer = channel();
        let never = |_| async { panic!("nothing to merge") };
        assert_eq!(
            block_on(take_copy(&peer, &successor_key(), never)),
            Ok(None)
        );
        peer.silence(&successor_key(), true);
        assert!(block_on(take_copy(&peer, &successor_key(), never)).is_err());
        assert!(block_on(copy_is_stale(&peer, &successor_key(), &[])).is_err());
        assert!(block_on(store_copy(&peer, &successor_key(), &[])).is_err());
    }

    #[test]
    fn a_missing_or_outdated_copy_is_stale() {
        let website = channel();
        let old = [entry(1, 10, "a")];
        let new = [entry(1, 10, "a"), entry(2, 20, "b")];
        let stale =
            |e: &[OutboundDmEntry]| block_on(copy_is_stale(&website, &successor_key(), e)).unwrap();
        assert!(stale(&old));
        block_on(store_copy(&website, &successor_key(), &old)).unwrap();
        assert!(!stale(&old));
        assert!(stale(&new));
        // Texts the user no longer has must leave the copy too.
        assert!(stale(&[]));
    }

    #[test]
    fn a_refused_store_is_an_error() {
        let website = MockChannel::default().with_delegate(
            &successor_key(),
            DelegateSim {
                store_error: Some("quota".to_string()),
                ..Default::default()
            },
        );
        assert!(block_on(store_copy(&website, &successor_key(), &[])).is_err());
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
    fn the_copy_is_found_in_a_key_list() {
        let key = |k: &[u8]| ChatDelegateKey::new(k.to_vec());
        assert!(is_listed(&[key(b"rooms_meta"), key(MOVED_DMS_STORAGE_KEY)]));
        assert!(!is_listed(&[
            key(b"rooms_meta"),
            key(OUTBOUND_DMS_STORAGE_KEY)
        ]));
    }

    #[test]
    fn only_the_website_hosts_write_the_copy() {
        for host in ["web.freenet.org", "try.freenet.org", "Web.Freenet.org"] {
            assert!(is_website_host(host), "{host}");
        }
        for host in [
            "127.0.0.1",
            "localhost",
            "",
            "freenet.org",
            "web.freenet.org.example.com",
            "xweb.freenet.org",
        ] {
            assert!(!is_website_host(host), "{host}");
        }
    }

    /// The parts that need a browser: the save writes the copy after
    /// `outbound_dms`, and a load takes a listed copy once the rooms are loaded.
    #[test]
    fn the_copy_is_wired_into_the_save_and_the_load() {
        let strip = |s: &str| s.split_whitespace().collect::<String>();
        let delegate_src = strip(include_str!("chat_delegate.rs"));
        let start = delegate_src
            .find(&strip("async fn do_save_outbound_dms_to_delegate()"))
            .unwrap();
        let save = &delegate_src[start..];
        let save = &save[..save.find("pubfnsave_outbound_dm_now(").unwrap()];
        let primary = save.find("send_delegate_request(request).await").unwrap();
        let copy = save.find("moved_dms::store_copy(").unwrap();
        assert!(primary < copy);
        assert!(save.contains("moved_dms::on_website()"));

        let handler = include_str!("freenet_api/response_handler.rs");
        let handler = strip(handler.split("mod tests {").next().unwrap());
        assert!(handler.contains(&strip(
            "load_rooms_per_room(keys).await;
             moved_dms::after_room_load(moved_copy).await;"
        )));
    }
}
