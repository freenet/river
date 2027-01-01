//! Saves the messages this tab sees to the user's own node, so they can be
//! read and searched after the room has dropped them. What is stored, and how,
//! is [`river_core::history`], shared with the desktop app; this is the web
//! UI's side: when to save, and the chat delegate as its store. The dialog that
//! reads it is [`crate::components::message_history_view`].

use crate::components::app::ROOMS;
use dioxus::logger::tracing::{info, warn};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use river_core::chat_delegate::{CasStoreResult, ChatDelegateRequestMsg, ChatDelegateResponseMsg};
use river_core::history::{
    is_history_key, observe, Archive, Error, Limits, Observed, Reader, Record,
};
use river_core::room_state::ChatRoomParametersV1;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

/// Changes within this long are saved together. A room keeps its newest
/// messages, so closing the tab before a save loses nothing: the next one
/// finds them still there.
const SAVE_DELAY_MS: u64 = 10_000;

thread_local! {
    /// The chat delegate answered in this session.
    static READY: Cell<bool> = const { Cell::new(false) };
    /// A save is waiting to start and will see whatever the rooms hold then.
    static WAITING: Cell<bool> = const { Cell::new(false) };
    /// Each room as last saved.
    static SAVED: RefCell<HashMap<[u8; 32], u64>> = RefCell::default();
    /// The housekeeping of [`start`] was done.
    static STARTED: Cell<bool> = const { Cell::new(false) };
}

/// Held for a whole save, deletion or eviction: one at a time in this tab.
static ARCHIVE: futures::lock::Mutex<Option<Archive>> = futures::lock::Mutex::new(None);

fn limits() -> Limits {
    #[cfg(target_arch = "wasm32")]
    let host = web_sys::window().and_then(|w| w.location().hostname().ok());
    #[cfg(not(target_arch = "wasm32"))]
    let host: Option<String> = None;
    if host.is_some_and(|host| own_node(&host)) {
        Limits::OWN_NODE
    } else {
        Limits::HOSTED
    }
}

/// Whether the node at `host` is surely the user's own: on this computer or its
/// network. Any other may be hosted, with a small quota for each user.
fn own_node(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            // 100.64.0.0/10 is what Tailscale gives a user's devices.
            let [a, b, ..] = ip.octets();
            let shared = a == 100 && b & 0xc0 == 64;
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || shared
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            let first = ip.segments()[0];
            ip.is_loopback() || first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80
        }
        Err(_) => {
            let local = [".localhost", ".local", ".lan", ".home.arpa", ".ts.net"];
            !host.is_empty() && (!host.contains('.') || local.iter().any(|end| host.ends_with(end)))
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The current delegate is known present (once per load attempt).
pub(crate) fn current_delegate_present() {
    READY.with(|r| r.set(true));
    schedule_save();
}

/// Save what changed. Called from an effect, which this subscribes to `ROOMS`.
pub(crate) fn record_from_rooms() {
    crate::util::signal_guard::anchor();
    if ROOMS.try_read().is_err() {
        crate::util::signal_guard::schedule_nudge();
        return;
    }
    schedule_save();
}

fn schedule_save() {
    if !READY.with(Cell::get) || WAITING.with(|w| w.replace(true)) {
        return;
    }
    crate::util::safe_spawn_local(async {
        crate::util::sleep(crate::util::millis(SAVE_DELAY_MS)).await;
        // From here a new change needs a save of its own.
        WAITING.with(|w| w.set(false));
        save().await;
        if !STARTED.with(|s| s.replace(true)) {
            start().await;
        }
    });
}

/// Changes whenever a room has something new to save.
fn fingerprint(room: &crate::room_data::RoomData) -> u64 {
    let state = &room.room_state;
    let mut h = DefaultHasher::new();
    for m in &state.recent_messages.messages {
        m.id().hash(&mut h);
    }
    river_core::history::hash_bans(state, &mut h);
    room.secrets.len().hash(&mut h);
    h.finish()
}

/// The rooms that changed since they were saved.
async fn changed_rooms() -> Vec<([u8; 32], u64, Observed)> {
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::util::defer(move || {
        let Ok(rooms) = ROOMS.try_peek() else {
            return;
        };
        let changed = SAVED.with(|saved| {
            let saved = saved.borrow();
            rooms
                .map
                .iter()
                .filter_map(|(owner, room)| {
                    let key = owner.to_bytes();
                    let print = fingerprint(room);
                    if saved.get(&key) == Some(&print) {
                        return None;
                    }
                    let parameters = ChatRoomParametersV1 { owner: *owner };
                    let seen = observe(&room.room_state, &parameters, &room.secrets);
                    Some((key, print, seen))
                })
                .collect::<Vec<_>>()
        });
        let _ = tx.send(changed);
    });
    rx.await.unwrap_or_default()
}

async fn save() {
    let mut archive = ARCHIVE.lock().await;
    let archive = archive.get_or_insert_with(|| Archive::new(limits()));
    // Read under the lock: a room left before this is not saved after its
    // history was deleted.
    for (room, print, seen) in changed_rooms().await {
        #[cfg(all(feature = "example-data", feature = "no-sync"))]
        offline::add_older(archive, &seen).await;
        match archive.save(&store(), &seen, now_ms()).await {
            Ok(()) => SAVED.with(|s| {
                s.borrow_mut().insert(room, print);
            }),
            Err(e) => {
                // The next change to any room tries again. Without space for
                // new messages, other rooms can still have deletions to apply.
                warn!("Message history not saved: {e}");
                if matches!(e, Error::Unavailable(_)) {
                    return;
                }
            }
        }
    }
}

/// Once per session, after the first save: take over the history an earlier
/// chat delegate holds, and finish deletions another client left undone.
async fn start() {
    carry_over().await;
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::util::defer(move || {
        if let Ok(rooms) = ROOMS.try_peek() {
            let left = rooms.removed_rooms.iter().map(|vk| vk.to_bytes().to_vec());
            let _ = tx.send(left.collect::<Vec<_>>());
        }
    });
    let left = rx.await.unwrap_or_default();
    let mut archive = ARCHIVE.lock().await;
    let Some(archive) = archive.as_mut() else {
        return;
    };
    let kept = archive.rooms(&store()).await.unwrap_or_default();
    for room in left.iter().filter(|room| kept.contains(room)) {
        if let Err(e) = archive.forget(&store(), room).await {
            warn!("History of a room that was left is not deleted yet: {e}");
        }
    }
}

/// The user left `room`: delete its history. If that fails, [`start`] finishes
/// it in the next session, because the room is then listed as left.
pub(crate) fn forget(room: VerifyingKey) {
    SAVED.with(|s| s.borrow_mut().remove(room.as_bytes()));
    crate::util::safe_spawn_local(async move {
        let mut archive = ARCHIVE.lock().await;
        let archive = archive.get_or_insert_with(|| Archive::new(limits()));
        if let Err(e) = archive.forget(&store(), room.as_bytes()).await {
            warn!("History of a room that was left is not deleted yet: {e}");
        }
    });
}

/// Send a request to the chat delegate. Rooms, keys and sent messages come
/// before history: if the delegate refuses to store one, history gives up space
/// and the request is sent once more.
///
/// `response` is the delegate's response in an answer, if one came.
pub(crate) async fn send_before_history<A, S, R>(
    request: ChatDelegateRequestMsg,
    send: impl Fn(ChatDelegateRequestMsg) -> S,
    response: impl Fn(&A) -> Option<&ChatDelegateResponseMsg>,
    make_room: impl FnOnce(usize) -> R,
) -> A
where
    S: std::future::Future<Output = A>,
    R: std::future::Future<Output = bool>,
{
    let Some(len) = stored_len(&request) else {
        return send(request).await;
    };
    let answer = send(request.clone()).await;
    if refused(&request, response(&answer)) && make_room(len).await {
        return send(request).await;
    }
    answer
}

/// How much `request` stores, if it stores something other than history.
fn stored_len(request: &ChatDelegateRequestMsg) -> Option<usize> {
    match request {
        ChatDelegateRequestMsg::StoreRequest { key, value }
        | ChatDelegateRequestMsg::CasStoreRequest { key, value, .. }
            if !is_history_key(key.as_bytes()) =>
        {
            Some(value.len())
        }
        ChatDelegateRequestMsg::StoreSigningKey {
            signing_key_bytes, ..
        } => Some(signing_key_bytes.len()),
        _ => None,
    }
}

/// Whether `response` can mean that the delegate is full. It fails as a whole when
/// it cannot store a plain value or a signing key, and no answer comes. Both are
/// safe to send again; a compare-and-swap is so only after a clear refusal.
fn refused(request: &ChatDelegateRequestMsg, response: Option<&ChatDelegateResponseMsg>) -> bool {
    match response {
        Some(ChatDelegateResponseMsg::CasStoreResponse { result, .. }) => {
            matches!(result, CasStoreResult::Failed(_))
        }
        Some(ChatDelegateResponseMsg::StoreResponse { result, .. }) => result.is_err(),
        Some(ChatDelegateResponseMsg::StoreSigningKeyResponse { result, .. }) => result.is_err(),
        Some(_) => false,
        None => !matches!(request, ChatDelegateRequestMsg::CasStoreRequest { .. }),
    }
}

/// The delegate did not store `len` bytes of something other than history. If it
/// is full, drop history. Whether storing may work now.
pub(crate) async fn make_room(len: usize) -> bool {
    if cfg!(all(feature = "example-data", feature = "no-sync")) {
        return false;
    }
    let made = {
        let mut archive = ARCHIVE.lock().await;
        let archive = archive.get_or_insert_with(|| Archive::new(limits()));
        archive.make_room(&store(), len).await
    };
    match made {
        Ok(made) => made,
        Err(e) => {
            warn!("Could not make room in the chat delegate: {e}");
            false
        }
    }
}

/// The next `count` messages back in time. The first call saves what the room
/// holds now, so that the history has no gap before it.
pub(crate) async fn older(reader: &mut Reader, count: usize) -> Result<Vec<Record>, Error> {
    reader.older(&store(), count).await
}

/// Save at once, for a reader about to open.
pub(crate) async fn save_now() {
    if READY.with(Cell::get) || cfg!(all(feature = "example-data", feature = "no-sync")) {
        save().await;
    }
}

#[cfg(not(all(feature = "example-data", feature = "no-sync")))]
use node::{carry_over, store};

#[cfg(all(feature = "example-data", feature = "no-sync"))]
use offline::{carry_over, store};

/// The chat delegate as the store.
#[cfg_attr(all(feature = "example-data", feature = "no-sync"), allow(dead_code))]
mod node {
    use super::*;
    use crate::components::app::chat_delegate::{
        is_current_delegate_key, legacy_delegate_pairs, send_delegate_request_to,
        send_to_current_delegate,
    };
    use crate::components::app::freenet_api::response_handler::describe_delegate_response;
    use freenet_stdlib::prelude::{CodeHash, DelegateKey};
    use river_core::chat_delegate::ChatDelegateKey;
    use river_core::history::{Store, GENERATIONS_WITHOUT_HISTORY};

    /// One request at a time: replies are matched to requests by storage key,
    /// so two for one key could take each other's answers.
    static IO: futures::lock::Mutex<()> = futures::lock::Mutex::new(());

    /// The current chat delegate, or an earlier one.
    pub(crate) struct Delegate(Option<DelegateKey>);

    pub(crate) fn store() -> Delegate {
        Delegate(None)
    }

    impl Delegate {
        async fn ask(
            &self,
            request: ChatDelegateRequestMsg,
        ) -> Result<ChatDelegateResponseMsg, String> {
            let _io = IO.lock().await;
            match &self.0 {
                None => send_to_current_delegate(request).await,
                Some(key) => send_delegate_request_to(key.clone(), request).await,
            }
        }
    }

    fn unexpected<T>(response: &ChatDelegateResponseMsg) -> Result<T, String> {
        Err(format!(
            "unexpected response: {}",
            describe_delegate_response(response)
        ))
    }

    impl Store for Delegate {
        async fn get(&self, key: &[u8]) -> Result<(Option<Vec<u8>>, u64), String> {
            let key = ChatDelegateKey::new(key.to_vec());
            match self
                .ask(ChatDelegateRequestMsg::GetVersionedRequest { key })
                .await?
            {
                ChatDelegateResponseMsg::GetVersionedResponse {
                    value, generation, ..
                } => Ok((value, generation)),
                other => unexpected(&other),
            }
        }

        async fn cas(
            &self,
            key: &[u8],
            value: Vec<u8>,
            expected: u64,
        ) -> Result<CasStoreResult, String> {
            let request = ChatDelegateRequestMsg::CasStoreRequest {
                key: ChatDelegateKey::new(key.to_vec()),
                value,
                expected_generation: expected,
            };
            match self.ask(request).await? {
                ChatDelegateResponseMsg::CasStoreResponse { result, .. } => Ok(result),
                other => unexpected(&other),
            }
        }

        async fn delete(&self, key: &[u8]) -> Result<(), String> {
            let key = ChatDelegateKey::new(key.to_vec());
            match self
                .ask(ChatDelegateRequestMsg::DeleteRequest { key })
                .await?
            {
                ChatDelegateResponseMsg::DeleteResponse { result, .. } => result,
                other => unexpected(&other),
            }
        }
    }

    /// How many of the newest earlier generations can hold history.
    pub(super) fn generations_to_ask(known: usize) -> usize {
        known.saturating_sub(GENERATIONS_WITHOUT_HISTORY)
    }

    /// Move the history an earlier generation of the chat delegate holds into
    /// this one. The walk that carries rooms over leaves history keys alone
    /// (`candidate_keys`): it is big, and nothing waits for it.
    pub(crate) async fn carry_over() {
        // Newest first, as `legacy_delegates.toml` is oldest first.
        let pairs = legacy_delegate_pairs();
        for (key, code) in pairs.iter().rev().take(generations_to_ask(pairs.len())) {
            let key = DelegateKey::new(*key, CodeHash::new(*code));
            // A delegate that became current again must not lose its own history.
            if is_current_delegate_key(&key) {
                continue;
            }
            crate::components::app::freenet_api::legacy_cleanup::wait_for_sweep_reads().await;
            let old = Delegate(Some(key));
            let mut archive = ARCHIVE.lock().await;
            let archive = archive.get_or_insert_with(|| Archive::new(limits()));
            if let Err(e) = archive.carry_from(&old, &store()).await {
                // Not installed on this node, or cut short: the next session
                // tries again.
                info!("No message history taken from an earlier chat delegate: {e}");
            }
        }
    }
}

/// The example build has no delegate: a store in memory, with some messages
/// its rooms have "dropped".
#[cfg(all(feature = "example-data", feature = "no-sync"))]
mod offline {
    use super::*;
    use river_core::history::Store;

    type Values = HashMap<Vec<u8>, (Vec<u8>, u64)>;

    thread_local! {
        static VALUES: RefCell<Values> = RefCell::default();
    }

    pub(crate) struct Memory;

    pub(crate) fn store() -> Memory {
        Memory
    }

    pub(crate) async fn carry_over() {}

    impl Store for Memory {
        async fn get(&self, key: &[u8]) -> Result<(Option<Vec<u8>>, u64), String> {
            Ok(VALUES.with(|v| match v.borrow().get(key) {
                Some((value, generation)) => (Some(value.clone()), *generation),
                None => (None, 0),
            }))
        }

        async fn cas(&self, key: &[u8], value: Vec<u8>, _: u64) -> Result<CasStoreResult, String> {
            Ok(VALUES.with(|v| {
                let mut v = v.borrow_mut();
                let generation = v.get(key).map_or(0, |(_, g)| *g) + 1;
                v.insert(key.to_vec(), (value, generation));
                CasStoreResult::Stored { generation }
            }))
        }

        async fn delete(&self, key: &[u8]) -> Result<(), String> {
            VALUES.with(|v| v.borrow_mut().remove(key));
            Ok(())
        }
    }

    const OLDER: i64 = 300;

    pub(super) async fn add_older(archive: &mut Archive, seen: &Observed) {
        let first = SAVED.with(|s| !s.borrow().contains_key(seen.room.as_slice()));
        let Some(oldest) = seen.messages.iter().min_by_key(|m| m.time) else {
            return;
        };
        if !first {
            return;
        }
        let messages = (0..OLDER)
            .map(|n| {
                let from = &seen.messages[n as usize % seen.messages.len()];
                Record {
                    id: format!("older-{n}").into_bytes(),
                    author: from.author.clone(),
                    nickname: from.nickname.clone(),
                    inviters: Vec::new(),
                    time: oldest.time - (OLDER - n) * 7 * 60_000,
                    text: match n {
                        12 => "The **pelican** brought a map".to_string(),
                        _ => format!("Older message {n}"),
                    },
                    reply_to: (n == 20).then(|| b"older-12".to_vec()),
                    edited: (n == 290).then_some(oldest.time),
                    deleted: false,
                }
            })
            .collect();
        let older = Observed {
            room: seen.room.clone(),
            messages,
            present: seen.present.clone(),
            ..Observed::default()
        };
        let _ = archive.save(&store(), &older, now_ms()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::node::generations_to_ask;
    use super::*;
    use futures::executor::block_on;
    use river_core::chat_delegate::ChatDelegateKey;
    use river_core::history::GENERATIONS_WITHOUT_HISTORY;

    #[test]
    fn only_a_node_on_this_network_counts_as_the_users_own() {
        for host in [
            "127.0.0.1",
            "localhost",
            "[::1]",
            "192.168.1.20",
            "10.0.0.3",
            "[fd00::2]",
            "Nova",
            "nova.local",
            "nas.lan",
            "100.100.1.2",
            "nova.tail1234.ts.net",
        ] {
            assert!(own_node(host), "{host}");
        }
        for host in [
            "web.freenet.org",
            "try.freenet.org",
            "river.example.com",
            "8.8.8.8",
            "100.1.2.3",
            "[2001:db8::1]",
            "",
        ] {
            assert!(!own_node(host), "{host}");
        }
    }

    /// Sends `request` to a delegate that gives `answers` in turn. Returns the last
    /// answer, how often it was sent and the space asked for.
    fn send(
        request: ChatDelegateRequestMsg,
        answers: Vec<Result<ChatDelegateResponseMsg, String>>,
        made: bool,
    ) -> (
        Result<ChatDelegateResponseMsg, String>,
        usize,
        Option<usize>,
    ) {
        let answers = RefCell::new(answers.into_iter());
        let (sent, asked) = (Cell::new(0), Cell::new(None));
        let last = block_on(send_before_history(
            request,
            |_| {
                sent.set(sent.get() + 1);
                let answer = answers.borrow_mut().next().expect("sent too often");
                async move { answer }
            },
            |answer| answer.as_ref().ok(),
            |len| {
                asked.set(Some(len));
                async move { made }
            },
        ));
        (last, sent.get(), asked.get())
    }

    #[test]
    fn history_gives_way_to_every_other_refused_write() {
        let key = || ChatDelegateKey::new(b"outbound_dms".to_vec());
        let store = || ChatDelegateRequestMsg::StoreRequest {
            key: key(),
            value: vec![0; 9],
        };
        let cas = |key| ChatDelegateRequestMsg::CasStoreRequest {
            key,
            value: vec![0; 9],
            expected_generation: 0,
        };
        let signing_key = || ChatDelegateRequestMsg::StoreSigningKey {
            room_key: [1; 32],
            signing_key_bytes: [2; 32],
        };
        let stored = || {
            Ok(ChatDelegateResponseMsg::StoreResponse {
                key: key(),
                result: Ok(()),
                value_size: 9,
            })
        };
        let cas_answer =
            |key, result| Ok(ChatDelegateResponseMsg::CasStoreResponse { key, result });
        let full = || CasStoreResult::Failed("full".into());

        // A full delegate does not answer a plain store or a signing key.
        let (last, sent, asked) = send(store(), vec![Err("timeout".into()), stored()], true);
        assert!(last.is_ok());
        assert_eq!((sent, asked), (2, Some(9)));
        let (_, sent, asked) = send(signing_key(), vec![Err("failed".into()), stored()], true);
        assert_eq!((sent, asked), (2, Some(32)));
        let answers = vec![
            cas_answer(key(), full()),
            cas_answer(key(), CasStoreResult::Stored { generation: 1 }),
        ];
        assert_eq!(send(cas(key()), answers, true).1, 2);

        // Nothing to give up: the refusal stands.
        let (last, sent, _) = send(store(), vec![Err("timeout".into())], false);
        assert!(last.is_err());
        assert_eq!(sent, 1);
        // It may have been stored: the caller has to read before it tries again.
        let (_, sent, asked) = send(cas(key()), vec![Err("timeout".into())], true);
        assert_eq!((sent, asked), (1, None));
        // History never makes room for itself.
        let index = ChatDelegateKey::new(b"history:index".to_vec());
        let answers = vec![cas_answer(index.clone(), full())];
        assert_eq!(send(cas(index), answers, true).2, None);
        // A read stores nothing.
        let read = ChatDelegateRequestMsg::GetRequest { key: key() };
        assert_eq!(send(read, vec![Err("timeout".into())], true).2, None);
    }

    /// A request that goes to the current delegate another way would not get space.
    #[test]
    fn requests_to_the_current_delegate_go_before_history() {
        let body = |source: &'static str, from: &str| {
            let start = source.find(from).expect(from);
            &source[start..start + source[start..].find("\n}\n").unwrap()]
        };
        let sender = include_str!("components/app/chat_delegate.rs");
        assert!(
            body(sender, "pub async fn send_delegate_request(").contains("send_before_history(")
        );
        let channel = include_str!("components/app/freenet_api/delegate_migration.rs");
        let channel = body(
            channel,
            "\nimpl RiverDelegateChannel for NodeDelegateChannel {\n",
        );
        assert!(channel.contains("send_before_history("));
    }

    /// The record of River's address move says that all from before it was copied.
    /// No history is from before it, so that record need not wait for [`carry_over`].
    #[test]
    fn no_generation_from_before_the_address_move_has_history() {
        use crate::components::app::{app_move, chat_delegate};
        let table = chat_delegate::legacy_delegate_pairs();
        let last = table
            .iter()
            .position(|(key, _)| *key == app_move::LAST_GENERATION_BEFORE_MOVE)
            .unwrap();
        assert!(last < GENERATIONS_WITHOUT_HISTORY);
    }

    /// The delegate in use when history was added is not in the table yet. Once
    /// a re-key puts it there, its history has to be asked for.
    #[test]
    fn only_generations_that_can_hold_history_are_asked() {
        let known = crate::components::app::chat_delegate::legacy_delegate_pairs().len();
        assert!(known >= GENERATIONS_WITHOUT_HISTORY);
        assert_eq!(generations_to_ask(GENERATIONS_WITHOUT_HISTORY), 0);
        assert_eq!(generations_to_ask(GENERATIONS_WITHOUT_HISTORY + 2), 2);
    }
}
