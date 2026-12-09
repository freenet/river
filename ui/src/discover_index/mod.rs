//! The web UI's wiring of Atlas's public room index for Discover Rooms
//! (freenet/river#975, step R1 of #972). The reader itself (pointer
//! resolution, verification, decoding, retries) is the `river-discover`
//! crate, shared with the native app; its docs say which contract is read and
//! what each state means. This module runs one [`Session`] for the page,
//! sends its GETs over `WEB_API`, runs its timers, and puts what it learns in
//! [`DISCOVER_INDEX`].
//!
//! # Where the answer lives
//!
//! In [`DISCOVER_INDEX`], a session-only signal. Nothing here writes `ROOMS`,
//! the chat delegate or browser storage (pinned by
//! `the_reader_never_writes_rooms_the_delegate_or_storage`), so browsing
//! creates no state on a hosted instance and a reload starts clean.
//!
//! # Only when asked
//!
//! Nothing is fetched at startup. R2's Discover view calls [`open`], and
//! [`close`] stops the retries when it goes away. Answers arrive through the
//! ordinary `GetResponse` / `UpdateNotification` / `NotFound` paths, which
//! offer them here ([`deliver_state`], [`deliver_update`],
//! [`deliver_not_found`]) the way `public_room` and `generation_watch` claim
//! theirs.

#[cfg(all(feature = "example-data", feature = "no-sync"))]
pub mod fixture;

use std::sync::Mutex;
use std::time::Duration;

use dioxus::prelude::*;
use freenet_stdlib::prelude::{ContractInstanceId, UpdateData};

pub use river_discover::{atlas, Answer, DiscoverIndex, Effects, Session, Timer};
#[cfg(all(feature = "example-data", feature = "no-sync"))]
pub use river_discover::{index_id, POINTER_APP_ID};

/// Session-only. Never persisted.
pub static DISCOVER_INDEX: GlobalSignal<DiscoverIndex> = Global::new(|| DiscoverIndex::Loading);

// ---- live wiring -----------------------------------------------------------

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

fn with_session<R>(f: impl FnOnce(&mut Session, &mut Live) -> R) -> Option<R> {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = new_session();
    }
    guard.as_mut().map(|s| f(s, &mut Live))
}

#[cfg(not(all(feature = "no-sync", feature = "example-data")))]
fn new_session() -> Option<Session> {
    river_discover::atlas_session()
}

/// The example build reads a fixture index with its own keys.
#[cfg(all(feature = "no-sync", feature = "example-data"))]
fn new_session() -> Option<Session> {
    fixture::session()
}

struct Live;

impl Effects for Live {
    #[cfg(not(feature = "no-sync"))]
    fn get(&mut self, id: ContractInstanceId, subscribe: bool) {
        use crate::components::app::WEB_API;
        use freenet_stdlib::client_api::{ClientRequest, ContractRequest};
        crate::util::safe_spawn_local(async move {
            let request = ClientRequest::ContractOp(ContractRequest::Get {
                key: id,
                return_contract_code: false,
                subscribe,
                blocking_subscribe: false,
            });
            if let Some(web_api) = WEB_API.write().as_mut() {
                if let Err(e) = web_api.send(request).await {
                    dioxus::logger::tracing::warn!("discover: GET failed to send: {e}");
                }
            }
        });
    }

    // The example build has no network. A fixture answers the request later,
    // through the same delivery path a node's response takes.
    #[cfg(all(feature = "no-sync", feature = "example-data"))]
    fn get(&mut self, id: ContractInstanceId, _subscribe: bool) {
        crate::util::defer(move || {
            if let Some(bytes) = fixture::reply(&id) {
                deliver_state(&id, &bytes);
            }
        });
    }

    #[cfg(all(feature = "no-sync", not(feature = "example-data")))]
    fn get(&mut self, _id: ContractInstanceId, _subscribe: bool) {}

    fn set_view(&mut self, view: DiscoverIndex) {
        crate::util::defer(move || {
            *DISCOVER_INDEX.write() = view;
        });
    }

    fn after(&mut self, delay_ms: u64, timer: Timer) {
        crate::util::safe_spawn_local(async move {
            crate::util::sleep(Duration::from_millis(delay_ms)).await;
            with_session(|s, fx| s.on_timer(timer, fx));
        });
    }
}

/// The Discover view was opened (R2 calls this). Idempotent.
pub fn open() {
    with_session(|s, fx| s.open(fx));
}

/// The Discover view was closed: stop retrying.
pub fn close() {
    with_session(|s, _| s.close());
}

/// Whether `id` is the pointer or the index this module reads.
pub fn is_discover(id: &ContractInstanceId) -> bool {
    SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|s| s.claims(id))
}

fn deliver(id: &ContractInstanceId, answer: Answer) -> bool {
    if !is_discover(id) {
        return false;
    }
    with_session(|s, fx| s.on_answer(id, answer, fx));
    true
}

/// Route a GET response. `true` if it was ours, which the caller must then not
/// treat as one of the user's rooms.
pub fn deliver_state(id: &ContractInstanceId, bytes: &[u8]) -> bool {
    deliver(id, Answer::State(bytes))
}

/// Route a `NotFound`. `true` if it was ours.
pub fn deliver_not_found(id: &ContractInstanceId) -> bool {
    deliver(id, Answer::NotFound)
}

/// Route an update notification. `true` if it was ours.
pub fn deliver_update(id: &ContractInstanceId, update: &UpdateData) -> bool {
    match update {
        UpdateData::State(bytes) => deliver(id, Answer::State(bytes.as_ref())),
        UpdateData::StateAndDelta { state, .. } => deliver(id, Answer::State(state.as_ref())),
        _ => deliver(id, Answer::Delta),
    }
}

#[cfg(test)]
mod tests {
    // ---- source pins ------------------------------------------------------------

    fn production_source(rel: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join(rel);
        crate::util::source_scan::production_only(&std::fs::read_to_string(path).expect("readable"))
    }

    #[test]
    fn the_reader_never_writes_rooms_the_delegate_or_storage() {
        let shared = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../discover/src");
        for (file, src) in [
            (
                "discover_index/mod.rs",
                production_source("discover_index/mod.rs"),
            ),
            (
                "river-discover lib.rs",
                crate::util::source_scan::production_only(
                    &std::fs::read_to_string(shared.join("lib.rs")).expect("readable"),
                ),
            ),
            (
                "river-discover atlas.rs",
                crate::util::source_scan::production_only(
                    &std::fs::read_to_string(shared.join("atlas.rs")).expect("readable"),
                ),
            ),
        ] {
            for forbidden in [
                "ROOMS",
                "SYNC_INFO",
                "PENDING_INVITES",
                "chat_delegate",
                "ContractRequest::Put",
                "ContractRequest::Update",
                "DelegateRequest",
                "localStorage",
                "local_storage",
                "sessionStorage",
                "set_item",
            ] {
                assert!(!src.contains(forbidden), "{file} must not use {forbidden}");
            }
        }
    }

    #[test]
    fn nothing_is_fetched_at_startup() {
        // Only R2's Discover view may call `open`. Nothing the app runs at
        // startup (main, the App component, anything under components/app/)
        // may, and no startup file may even name the module except the
        // response handlers' hooks, which call `is_discover`/`deliver_*`.
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = crate::util::source_scan::rust_files(&src_dir.join("components/app"));
        files.push(src_dir.join("components/app.rs"));
        files.push(src_dir.join("main.rs"));
        for f in files {
            let text = std::fs::read_to_string(&f).expect("readable");
            let src = crate::util::source_scan::production_only(&text);
            assert!(
                !src.contains("discover_index::open"),
                "{f:?} must not open Discover: it is fetched only when the view is opened"
            );
            // The shared crate's session is reachable without this module too.
            assert!(
                !src.contains("river_discover"),
                "{f:?} must not reach the Discover reader's crate directly"
            );
            let hooks = f.to_string_lossy().contains("response_handler");
            if !hooks {
                assert!(
                    !src.replace("mod discover_index;", "")
                        .contains("discover_index"),
                    "{f:?} must not refer to the Discover reader"
                );
            }
        }
    }

    /// The block opened right after `needle`, brace-matched (same helper
    /// generation_watch pins its hooks with).
    fn hook_block<'a>(src: &'a str, needle: &str) -> Option<&'a str> {
        let at = src.find(needle)?;
        let open = at + src[at..].find('{')?;
        let mut depth = 0usize;
        for (i, c) in src[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&src[open..open + i]);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn hook_block_exits(src: &str, needle: &str) -> bool {
        hook_block(src, needle).is_some_and(|b| b.contains("return") || b.contains("continue"))
    }

    fn handler_source(rel: &str) -> String {
        production_source(&format!("components/app/freenet_api/{rel}"))
    }

    #[test]
    fn every_response_path_offers_the_answer_to_discover_before_any_room_lookup() {
        let get = handler_source("response_handler/get_response.rs");
        assert!(hook_block_exits(&get, "discover_index::deliver_state("));
        assert!(hook_block_exits(&get, "discover_index::deliver_not_found("));
        let at = get
            .find("discover_index::deliver_state(")
            .expect("GET hook");
        assert!(at < get.find("SYNC_INFO.read()").expect("lookup"));
        let nf = get
            .find("discover_index::deliver_not_found(")
            .expect("NotFound hook");
        assert!(
            nf < get
                .find("get_owner_vk_for_instance_id(&instance_id)")
                .expect("lookup")
        );
        let upd = handler_source("response_handler/update_notification.rs");
        assert!(
            upd.find("discover_index::deliver_update(")
                .expect("update hook")
                < upd
                    .find("get_owner_vk_for_instance_id(key.id())")
                    .expect("lookup")
        );
        let upd_fn = upd.find("pub fn handle_update_notification").unwrap();
        assert!(hook_block_exits(
            &upd[upd_fn..],
            "discover_index::deliver_update("
        ));
        let sub = handler_source("response_handler/subscribe_response.rs");
        assert!(
            hook_block(&sub, "discover_index::is_discover(")
                .is_some_and(|b| b.contains("return false")),
            "a subscribe to the index must never ask for a room re-PUT"
        );
        assert!(
            sub.find("discover_index::is_discover(").unwrap()
                < sub.find("get_owner_vk_for_instance_id").unwrap()
        );
        let dispatch: String = handler_source("response_handler.rs")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            dispatch.contains("&& !crate::discover_index::is_discover(key.id())"),
            "an index subscribe must not trigger the room re-GET"
        );
    }
}
