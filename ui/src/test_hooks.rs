//! Browser hooks (`window.__riverTest`) the Playwright specs use to deliver
//! INBOUND messages (also with chosen sender and arrival times), remove
//! messages, drive the no-room screen's load states, complete an own DM while
//! another thread is open, put reactions on the newest message, count message
//! group renders, make the room banner's sync-status read fail once, and hold
//! or fail the signing of own messages (the chat delegate's round trip).
//!
//! The composer is not a substitute: an own send is an explicit request to go
//! to the newest message, so a message sent through the UI
//! proves nothing about how an arriving one behaves. These write straight into
//! `ROOMS`, as an arriving network update does.
//!
//! The room hooks skip `apply_delta`'s verification on purpose, and every hook
//! admits test identities on self's say-so, so none may be reachable anywhere
//! the result could be pushed to the network. The module compiles only for
//! wasm32 with two features, both required:
//!
//! * `example-data`, which is off for the published webapp (`UI_FEATURES` is
//!   empty for `build-webapp`) and for every non-example build;
//! * `no-sync`, because `cargo make dev-example` turns `example-data` on
//!   WITHOUT it. A developer pointing that build at a live node would
//!   otherwise have the synchronizer push the test members and their messages
//!   into a real room, or contract-invalid state where they do not verify.

use crate::components::app::chat_delegate::{RoomsLoadState, ROOMS_LOAD_STATE};
use crate::components::app::freenet_api::error_report::ErrorReport;
use crate::components::app::sync_info::{RoomSyncStatus, SYNC_INFO};
use crate::components::app::{CURRENT_ROOM, ROOMS};
use crate::room_data::{CurrentRoom, RoomData};
use dioxus::prelude::*;
use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_scaffold::ComposableState;
use river_core::room_state::{
    configuration::AuthorizedConfigurationV1,
    direct_messages::{compose_direct_message, DirectMessagesDelta},
    member::{AuthorizedMember, Member, MemberId},
    member_info::{AuthorizedMemberInfo, MemberInfo},
    message::{AuthorizedMessageV1, MessageV1, RoomMessageBody},
    privacy::{PrivacyMode, SealedBytes},
    ChatRoomParametersV1,
};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsValue;

thread_local! {
    /// The fixture room the invitation dialog's lookup is answered with.
    static INVITE_FIXTURE: std::cell::RefCell<Option<(freenet_stdlib::prelude::ContractInstanceId, river_core::room_state::ChatRoomStateV1)>> =
        const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// Message group renders since `takeMessageGroupRenders` last read them.
    static MESSAGE_GROUP_RENDERS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static FORGE_NEXT_SEND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Invite-via-DM sends waiting for `releaseInviteSends`; `None` while
    /// sends are not held.
    static HELD_INVITE_SENDS: std::cell::RefCell<Option<Vec<futures::channel::oneshot::Sender<()>>>> =
        const { std::cell::RefCell::new(None) };
    /// Configuration signings waiting for `releaseConfigSigning`; `None` while
    /// they are not held.
    static HELD_CONFIG_SIGNS: std::cell::RefCell<Option<Vec<futures::channel::oneshot::Sender<()>>>> =
        const { std::cell::RefCell::new(None) };
    /// How many more configuration signings are to find the room's configuration
    /// changed by "another device" just before their result is applied
    /// (`raceConfigSignings`).
    static RACE_CONFIG_SIGNS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Configuration edits handed to the edit queue since the page loaded
    /// (`configEditsSubmitted`), whether or not they end up signing anything.
    static CONFIG_EDITS_SUBMITTED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Whether the raced change also moves the configuration's version on
    /// (otherwise it changes the content at the SAME version).
    static RACE_BUMPS_VERSION: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// Message signing requests waiting for `releaseMessageSign(s)`, in the
    /// order they arrived (a released slot is `None`); `None` while signing
    /// is not held.
    static HELD_MESSAGE_SIGNS: std::cell::RefCell<Option<Vec<Option<futures::channel::oneshot::Sender<()>>>>> =
        const { std::cell::RefCell::new(None) };
    static FAIL_NEXT_MESSAGE_SIGN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Requests handed to the chat delegate since the page loaded.
    static DELEGATE_REQUESTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Message signing results recorded in the outbox since the page loaded.
    static MESSAGE_SIGNS_RECORDED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Runs of a `showToast` action since `takeToastActionRuns` last read them.
    static TOAST_ACTION_RUNS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The load worker `setRoomsLoadStateKeepingRooms("migrating")` holds open
    /// (until the next call, or `releaseHeldLoadWorker`).
    static HELD_LOAD_WORKER: std::cell::RefCell<
        Option<crate::components::app::chat_delegate::LoadWorkerGuard>,
    > = const { std::cell::RefCell::new(None) };
    /// The room banner's next `SYNC_INFO` read fails, as a contended
    /// `try_read` does (armed by `showRoomSyncError`'s `failBannerRead`).
    static FAIL_NEXT_BANNER_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Banner reads that failed, since `takeBannerReadFailures` last read them.
    static BANNER_READ_FAILURES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether the room banner's `SYNC_INFO` read is to fail this time; consumes
/// the one armed failure. The banner then skips the read, so it neither
/// subscribes nor sees the status, and takes its real failure branch.
pub fn take_banner_read_failure() -> bool {
    FAIL_NEXT_BANNER_READ.with(|f| f.replace(false))
}

/// Counts one failed banner read (injected or real), for
/// `takeBannerReadFailures`. Plain counters, so reading them renders nothing.
pub fn note_banner_read_failed() {
    BANNER_READ_FAILURES.with(|n| n.set(n.get() + 1));
}

/// `signature` with one bit flipped if `forgeNextSendSignature` was called
/// since the last own message was signed, else unchanged. Called by the outbox
/// when a signature arrives.
pub fn forge_if_requested(signature: ed25519_dalek::Signature) -> ed25519_dalek::Signature {
    if !FORGE_NEXT_SEND.with(|f| f.replace(false)) {
        return signature;
    }
    let mut bytes = signature.to_bytes();
    bytes[0] ^= 1;
    ed25519_dalek::Signature::from_bytes(&bytes)
}

/// Waits while `holdInviteSends` holds invite-via-DM sends. Called by the
/// picker before it signs and sends.
pub async fn invite_send_gate() {
    let waiting = HELD_INVITE_SENDS.with(|held| {
        held.borrow_mut().as_mut().map(|senders| {
            let (tx, rx) = futures::channel::oneshot::channel();
            senders.push(tx);
            rx
        })
    });
    if let Some(rx) = waiting {
        let _ = rx.await;
    }
}

/// Waits while `holdConfigSigning` holds room-configuration signing: the
/// stand-in for a slow chat delegate. Called before each configuration is signed.
pub async fn config_sign_gate() {
    let race = RACE_CONFIG_SIGNS.with(|n| {
        let left = n.get();
        n.set(left.saturating_sub(1));
        left > 0
    });
    if race {
        let (tx, rx) = futures::channel::oneshot::channel();
        crate::util::defer(move || {
            remote_config_edit();
            let _ = tx.send(());
        });
        let _ = rx.await;
    }
    let waiting = HELD_CONFIG_SIGNS.with(|held| {
        held.borrow_mut().as_mut().map(|senders| {
            let (tx, rx) = futures::channel::oneshot::channel();
            senders.push(tx);
            rx
        })
    });
    if let Some(rx) = waiting {
        let _ = rx.await;
    }
}

/// Counts one edit handed to the configuration edit queue.
pub fn note_config_edit_submitted() {
    CONFIG_EDITS_SUBMITTED.with(|n| n.set(n.get() + 1));
}

/// Another device of the owner publishes a new configuration of the room the
/// details dialog shows (or the current room once it has closed): the next version, with `max_nickname_size` one higher.
fn remote_config_edit() {
    // The dialog's room, or (once it has closed) the current room.
    let Some(owner) = crate::components::app::EDIT_ROOM_MODAL
        .peek()
        .room
        .or(CURRENT_ROOM.peek().owner_key)
    else {
        return;
    };
    ROOMS.with_mut(|rooms| {
        let Some(room) = rooms.map.get_mut(&owner) else {
            return;
        };
        let Some(sk) = room.signing_key().cloned() else {
            return;
        };
        let mut config = room.room_state.configuration.configuration.clone();
        if RACE_BUMPS_VERSION.with(|b| b.get()) {
            config.configuration_version += 1;
        }
        config.max_nickname_size += 1;
        room.room_state.configuration = AuthorizedConfigurationV1::new(config, &sk);
    });
}

/// Waits while `holdMessageSigning` holds message signing: the stand-in for a
/// slow chat delegate. Called by the outbox before each signing request.
pub async fn message_sign_gate() {
    let waiting = HELD_MESSAGE_SIGNS.with(|held| {
        held.borrow_mut().as_mut().map(|senders| {
            let (tx, rx) = futures::channel::oneshot::channel();
            senders.push(Some(tx));
            rx
        })
    });
    if let Some(rx) = waiting {
        let _ = rx.await;
    }
}

/// Counts one request handed to the chat delegate (at every site that builds
/// a `DelegateOp`), for `delegateRequestsSent`.
pub fn note_delegate_request() {
    DELEGATE_REQUESTS.with(|n| n.set(n.get() + 1));
}

/// Counts one signing result (signature or failure) reaching the outbox, for
/// `messageSignsRecorded`.
pub fn note_message_sign_recorded() {
    MESSAGE_SIGNS_RECORDED.with(|n| n.set(n.get() + 1));
}

/// Whether the next message signing is to fail as a delegate failure with no
/// local key to fall back on; consumes the armed failure.
pub fn take_message_sign_failure() -> bool {
    FAIL_NEXT_MESSAGE_SIGN.with(|f| f.replace(false))
}

/// Counts one render of a message group, for `takeMessageGroupRenders`: a
/// group whose props are unchanged must not render again when the
/// conversation does.
pub fn note_message_group_render() {
    MESSAGE_GROUP_RENDERS.with(|n| n.set(n.get() + 1));
}

pub fn install_test_hooks() {
    let Some(window) = web_sys::window() else {
        return;
    };
    // Idempotent: `App` may re-render, and re-installing would leak closures.
    if js_sys::Reflect::has(&window, &JsValue::from_str("__riverTest")).unwrap_or(false) {
        return;
    }

    let hooks = js_sys::Object::new();
    let set_hook = |name: &str, hook: JsValue| {
        let _ = js_sys::Reflect::set(&hooks, &JsValue::from_str(name), &hook);
    };

    // A member sponsors this visitor in the open fixture room the visitor joined:
    // the newcomer entry goes and an invited member record takes its place.
    set_hook(
        "sponsorSelf",
        Closure::<dyn FnMut()>::new(move || {
            crate::util::defer(|| {
                with_current_room_mut(|room, room_key| {
                    let (Some(owner_sk), Some(vk)) = (
                        crate::example_data::fixture_owner_sk("open"),
                        room.self_verifying_key(),
                    ) else {
                        return;
                    };
                    room.room_state
                        .provisional
                        .entries
                        .retain(|e| e.provisional.member_vk != vk);
                    room.room_state.members.members.push(AuthorizedMember::new(
                        river_core::room_state::member::Member {
                            owner_member_id: (*room_key).into(),
                            invited_by: (*room_key).into(),
                            member_vk: vk,
                        },
                        &owner_sk,
                    ));
                });
            });
        })
        .into_js_value(),
    );

    // The visitor who joined the open fixture room now acts as that room's OWNER
    // (the newcomer entry their key made stays): the reader who may ban newcomers.
    // Resolves true once it has landed; false (and an error in the console) when
    // there is no such room or fixture, so a spec does not go on as someone else.
    set_hook(
        "actAsFixtureOwner",
        Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            js_sys::Promise::new(&mut |resolve, _| {
                crate::util::defer(move || {
                    let mut done = false;
                    with_current_room_mut(|room, _| {
                        let Some(owner_sk) = crate::example_data::fixture_owner_sk("open") else {
                            return;
                        };
                        room.self_vk = Some(owner_sk.verifying_key());
                        room.self_sk = Some(owner_sk);
                        done = true;
                    });
                    if !done {
                        web_sys::console::error_1(
                            &"__riverTest.actAsFixtureOwner: no current room".into(),
                        );
                    }
                    let _ = resolve.call1(&JsValue::NULL, &JsValue::from_bool(done));
                });
            })
        })
        .into_js_value(),
    );

    // The same, but as a full member the owner invited (not a deputy): a reader who
    // sees the room's newcomers and may not ban them. Resolves as above.
    set_hook(
        "actAsInvitedMember",
        Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            js_sys::Promise::new(&mut |resolve, _| {
                crate::util::defer(move || {
                    let mut done = false;
                    with_current_room_mut(|room, room_key| {
                        let Some(owner_sk) = crate::example_data::fixture_owner_sk("open") else {
                            return;
                        };
                        let member_sk = SigningKey::from_bytes(&[0x77; 32]);
                        let record = AuthorizedMember::new(
                            river_core::room_state::member::Member {
                                owner_member_id: (*room_key).into(),
                                invited_by: (*room_key).into(),
                                member_vk: member_sk.verifying_key(),
                            },
                            &owner_sk,
                        );
                        room.room_state.members.members.push(record);
                        room.self_vk = Some(member_sk.verifying_key());
                        room.self_sk = Some(member_sk);
                        done = true;
                    });
                    if !done {
                        web_sys::console::error_1(
                            &"__riverTest.actAsInvitedMember: no current room".into(),
                        );
                    }
                    let _ = resolve.call1(&JsValue::NULL, &JsValue::from_bool(done));
                });
            })
        })
        .into_js_value(),
    );

    // As `actAsInvitedMember`, but the member is an owner DEPUTY (the owner's
    // signed member info lists them): a reader who may ban newcomers and may not
    // change the room's settings. Resolves as above.
    set_hook(
        "actAsFixtureDeputy",
        Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            js_sys::Promise::new(&mut |resolve, _| {
                crate::util::defer(move || {
                    let mut done = false;
                    with_current_room_mut(|room, room_key| {
                        use river_core::room_state::member::MemberId;
                        use river_core::room_state::member_info::{
                            AuthorizedMemberInfo, MemberInfo,
                        };
                        let Some(owner_sk) = crate::example_data::fixture_owner_sk("open") else {
                            return;
                        };
                        let member_sk = SigningKey::from_bytes(&[0x78; 32]);
                        room.room_state.members.members.push(AuthorizedMember::new(
                            river_core::room_state::member::Member {
                                owner_member_id: (*room_key).into(),
                                invited_by: (*room_key).into(),
                                member_vk: member_sk.verifying_key(),
                            },
                            &owner_sk,
                        ));
                        let owner_id = MemberId::from(room_key);
                        let version = room
                            .room_state
                            .member_info
                            .member_info
                            .iter()
                            .filter(|i| i.member_info.member_id == owner_id)
                            .map(|i| i.member_info.version)
                            .max()
                            .map_or(1, |v| v + 1);
                        let mut info = MemberInfo::new_public(owner_id, version, "Owner".into());
                        info.deputies = vec![MemberId::from(&member_sk.verifying_key())];
                        room.room_state
                            .member_info
                            .member_info
                            .push(AuthorizedMemberInfo::new(info, &owner_sk));
                        room.self_vk = Some(member_sk.verifying_key());
                        room.self_sk = Some(member_sk);
                        done = true;
                    });
                    if !done {
                        web_sys::console::error_1(
                            &"__riverTest.actAsFixtureDeputy: no current room".into(),
                        );
                    }
                    let _ = resolve.call1(&JsValue::NULL, &JsValue::from_bool(done));
                });
            })
        })
        .into_js_value(),
    );

    // How many dropped-message markers the newcomer note holds for the current room.
    set_hook(
        "newcomerMarkerCount",
        Closure::<dyn FnMut() -> u32>::new(move || {
            CURRENT_ROOM.peek().owner_key.map_or(0, |k| {
                crate::components::conversation::newcomer_marker_count(&k) as u32
            })
        })
        .into_js_value(),
    );

    // The base58 owner key of an example room a `?room=` link can open
    // ("public" or "private"; "missing" is well formed but held by no room).
    // These rooms are not in `ROOMS`.
    set_hook(
        "viewableRoomKey",
        Closure::<dyn FnMut(String) -> String>::new(move |kind: String| {
            // A well-formed key no fixture room has: the not-found case.
            // A room the user is in (the example list's "Team Chat Room").
            if kind == "member" {
                return ROOMS
                    .try_read()
                    .ok()
                    .and_then(|rooms| {
                        rooms
                            .map
                            .iter()
                            .find(|(_, r)| r.display_name() == "Team Chat Room")
                            .map(|(vk, _)| crate::public_room::owner_key_b58(vk))
                    })
                    .unwrap_or_default();
            }
            if kind == "missing" {
                let vk = SigningKey::from_bytes(&[0x53; 32]).verifying_key();
                return crate::public_room::owner_key_b58(&vk);
            }
            crate::example_data::viewable_fixtures()
                .iter()
                .find(|(k, _, _)| *k == kind)
                .map(|(_, vk, _)| crate::public_room::owner_key_b58(vk))
                .unwrap_or_default()
        })
        .into_js_value(),
    );

    // The room's owner bans the key the join in progress is using, as a
    // provisional ban in the viewed state, as if learned from the network.
    set_hook(
        "banJoiner",
        Closure::<dyn FnMut(String) -> bool>::new(move |kind: String| {
            use river_core::room_state::member::MemberId;
            use river_core::room_state::provisional::{AuthorizedProvisionalBan, ProvisionalBan};
            let (Some(owner_sk), Some(vk)) = (
                crate::example_data::fixture_owner_sk(&kind),
                crate::public_join::session_member_vk(),
            ) else {
                return false;
            };
            let owner_vk = owner_sk.verifying_key();
            crate::public_room::edit_viewed_state(move |state| {
                state.provisional.bans.push(AuthorizedProvisionalBan::new(
                    &owner_vk,
                    ProvisionalBan {
                        banned_by: MemberId::from(&owner_vk),
                        banned_at: crate::util::get_current_system_time().into(),
                        target: MemberId::from(&vk),
                    },
                    &owner_sk,
                ));
            })
        })
        .into_js_value(),
    );

    // The viewed fixture room's owner takes the nickname `name`, as if learned
    // from the network.
    set_hook(
        "renameViewedOwner",
        Closure::<dyn FnMut(String, String) -> bool>::new(move |kind: String, name: String| {
            use river_core::room_state::member::MemberId;
            use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
            let Some(owner_sk) = crate::example_data::fixture_owner_sk(&kind) else {
                return false;
            };
            let owner = MemberId::from(&owner_sk.verifying_key());
            crate::public_room::edit_viewed_state(move |state| {
                let version = state
                    .member_info
                    .canonical(owner)
                    .map_or(1, |i| i.member_info.version + 1);
                let records = &mut state.member_info.member_info;
                records.retain(|i| i.member_info.member_id != owner);
                records.push(AuthorizedMemberInfo::new_with_member_key(
                    MemberInfo::new_public(owner, version, name),
                    &owner_sk,
                ));
            })
        })
        .into_js_value(),
    );

    // The viewed fixture room's owner signs a new nickname limit
    // (`max_nickname_size`), as if learned from the network.
    set_hook(
        "setViewedNicknameLimit",
        Closure::<dyn FnMut(String, u32) -> bool>::new(move |kind: String, limit: u32| {
            let Some(owner_sk) = crate::example_data::fixture_owner_sk(&kind) else {
                return false;
            };
            crate::public_room::edit_viewed_state(move |state| {
                let mut config = state.configuration.configuration.clone();
                config.max_nickname_size = limit as usize;
                config.configuration_version += 1;
                state.configuration = AuthorizedConfigurationV1::new(config, &owner_sk);
            })
        })
        .into_js_value(),
    );

    // `count` messages "<text> NN" from the fixture room's owner arrive in the
    // viewed room's state, as if learned from the network.
    set_hook(
        "appendViewedMessages",
        Closure::<dyn FnMut(String, String, u32) -> bool>::new(
            move |kind: String, text: String, count: u32| {
                let Some(owner_sk) = crate::example_data::fixture_owner_sk(&kind) else {
                    return false;
                };
                let owner_vk = owner_sk.verifying_key();
                crate::public_room::edit_viewed_state(move |state| {
                    let now = crate::util::get_current_system_time();
                    for i in 0..count {
                        state.recent_messages.messages.push(signed_message(
                            &owner_vk,
                            &owner_sk,
                            RoomMessageBody::public(format!("{text} {i:02}")),
                            now + std::time::Duration::from_millis(u64::from(i)),
                        ));
                    }
                    prune_to_cap(state);
                })
            },
        )
        .into_js_value(),
    );

    // Pin or release the join's solver (see `public_join::HOLD_SOLVER`).
    set_hook(
        "holdSolver",
        Closure::<dyn FnMut(bool)>::new(move |hold: bool| {
            crate::public_join::HOLD_SOLVER.store(hold, std::sync::atomic::Ordering::Relaxed);
        })
        .into_js_value(),
    );

    // Make the user's rooms look as if their load failed (the example build
    // never loads any), to check that a join then refuses to start.
    set_hook(
        "failRoomsLoad",
        Closure::<dyn FnMut()>::new(move || {
            *crate::components::app::chat_delegate::ROOMS_LOAD_STATE.write() =
                crate::components::app::chat_delegate::RoomsLoadState::LoadFailed;
        })
        .into_js_value(),
    );

    // Which solver the last join used: "workers" (Web Workers) or "main" (the
    // fallback), "" before any join.
    set_hook(
        "powSolverMode",
        Closure::<dyn FnMut() -> String>::new(move || {
            crate::public_join::SOLVER_MODE
                .lock()
                .map(|m| m.to_string())
                .unwrap_or_default()
        })
        .into_js_value(),
    );

    // Nonces the join's solver reports tried so far (0 when not solving).
    set_hook(
        "powTried",
        Closure::<dyn FnMut() -> f64>::new(move || crate::public_join::tried_for_test() as f64)
            .into_js_value(),
    );

    // Whether the last worker pool was handed the page's compiled wasm module.
    set_hook(
        "powModuleShared",
        Closure::<dyn FnMut() -> bool>::new(move || {
            crate::pow_worker::MODULE_SHARED.load(std::sync::atomic::Ordering::Relaxed)
        })
        .into_js_value(),
    );

    // Times the join's solver was retargeted to a changed room policy.
    set_hook(
        "powRetargets",
        Closure::<dyn FnMut() -> u32>::new(move || {
            crate::public_join::RETARGETS.load(std::sync::atomic::Ordering::Relaxed)
        })
        .into_js_value(),
    );

    // As `retargetPolicy`, for the room the user is a member of (the current
    // room): the owner raises the open-admission difficulty, as the room's
    // moderation does during an attack. False if there is no such room.
    set_hook(
        "raiseMemberRoomPolicy",
        Closure::<dyn FnMut(String, u32, u32) -> bool>::new(
            move |kind: String, bits: u32, epoch: u32| {
                let (Some(owner_sk), Some(owner)) = (
                    crate::example_data::fixture_owner_sk(&kind),
                    CURRENT_ROOM.read().owner_key,
                ) else {
                    return false;
                };
                ROOMS.with_mut(|rooms| {
                    let Some(room) = rooms.map.get_mut(&owner) else {
                        return false;
                    };
                    let mut config = room.room_state.configuration.configuration.clone();
                    config.configuration_version += 1;
                    let Some(pow) = config
                        .public_admission
                        .as_mut()
                        .and_then(|p| p.pow.as_mut())
                    else {
                        return false;
                    };
                    pow.difficulty_bits = bits as u8;
                    pow.epoch = epoch;
                    room.room_state.configuration =
                        AuthorizedConfigurationV1::new(config, &owner_sk);
                    true
                })
            },
        )
        .into_js_value(),
    );

    // The owner of that example room signs a new open-admission policy: `bits`
    // in `epoch`. False if the viewed room is not public.
    set_hook(
        "retargetPolicy",
        Closure::<dyn FnMut(String, u32, u32) -> bool>::new(
            move |kind: String, bits: u32, epoch: u32| {
                let Some(owner_sk) = crate::example_data::fixture_owner_sk(&kind) else {
                    return false;
                };
                crate::public_room::edit_viewed_state(move |state| {
                    let mut config = state.configuration.configuration.clone();
                    config.configuration_version += 1;
                    if let Some(pow) = config
                        .public_admission
                        .as_mut()
                        .and_then(|p| p.pow.as_mut())
                    {
                        pow.difficulty_bits = bits as u8;
                        pow.epoch = epoch;
                    }
                    state.configuration = AuthorizedConfigurationV1::new(config, &owner_sk);
                })
            },
        )
        .into_js_value(),
    );

    // The current room's `max_user_bans`, or 0 without a room.
    set_hook(
        "currentRoomMaxUserBans",
        Closure::<dyn FnMut() -> u32>::new(move || {
            let Some(owner) = CURRENT_ROOM.read().owner_key else {
                return 0;
            };
            ROOMS
                .try_read()
                .ok()
                .and_then(|rooms| {
                    rooms
                        .map
                        .get(&owner)
                        .map(|r| r.room_state.configuration.configuration.max_user_bans as u32)
                })
                .unwrap_or(0)
        })
        .into_js_value(),
    );

    // Whether this build offers the actions that OPEN admission (`open-admission-ui`).
    set_hook(
        "openAdmissionUi",
        Closure::<dyn FnMut() -> bool>::new(|| crate::util::open_admission::OPEN_ACTIONS_ENABLED)
            .into_js_value(),
    );

    // Gives the current room (which this device owns) the default open-admission policy,
    // as `riverctl` would have: for a build whose UI cannot open admission itself.
    set_hook(
        "openCurrentRoomAsOwner",
        Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            js_sys::Promise::new(&mut |resolve, _reject| {
                crate::util::defer(move || {
                    let done = (|| {
                        let owner = CURRENT_ROOM.peek().owner_key?;
                        ROOMS.with_mut(|rooms| {
                            let room = rooms.map.get_mut(&owner)?;
                            let sk = room.signing_key().cloned()?;
                            let held = room.room_state.configuration.configuration.clone();
                            let mut config =
                                crate::util::open_admission::with_admission(held.clone(), true);
                            config.configuration_version = held.configuration_version + 1;
                            room.room_state.configuration =
                                AuthorizedConfigurationV1::new(config, &sk);
                            Some(())
                        })
                    })()
                    .is_some();
                    let _ = resolve.call1(&JsValue::NULL, &JsValue::from_bool(done));
                });
            })
        })
        .into_js_value(),
    );

    // The owner device of the current room signs a new open-admission policy,
    // as another device of the owner (or riverctl) would: `bits` in `epoch`, or,
    // with `close`, no policy at all. Moves the configuration version on. False
    // without such a room.
    set_hook(
        "editCurrentRoomPolicyElsewhere",
        Closure::<dyn FnMut(u32, u32, bool) -> bool>::new(
            move |bits: u32, epoch: u32, close: bool| {
                let Some(owner) = CURRENT_ROOM.peek().owner_key else {
                    return false;
                };
                ROOMS.with_mut(|rooms| {
                    let Some(room) = rooms.map.get_mut(&owner) else {
                        return false;
                    };
                    let Some(sk) = room.signing_key().cloned() else {
                        return false;
                    };
                    let mut config = room.room_state.configuration.configuration.clone();
                    config.configuration_version += 1;
                    if close {
                        config.public_admission = None;
                    } else if let Some(pow) = config
                        .public_admission
                        .as_mut()
                        .and_then(|p| p.pow.as_mut())
                    {
                        pow.difficulty_bits = bits as u8;
                        pow.epoch = epoch;
                    } else {
                        return false; // nothing to retarget: not a silent no-op
                    }
                    room.room_state.configuration = AuthorizedConfigurationV1::new(config, &sk);
                    true
                })
            },
        )
        .into_js_value(),
    );

    // The current room's owner signs new newcomer limits (`max_provisional`,
    // `max_provisional_messages`) into its open policy, as the owner would with
    // riverctl. Nothing is cleaned up, so the newcomers the room holds stay.
    // False without an owner key or an open policy.
    set_hook(
        "setCurrentRoomNewcomerLimits",
        Closure::<dyn FnMut(u32, u32) -> bool>::new(move |slots: u32, messages: u32| {
            let mut done = false;
            with_current_room_mut(|room, _| {
                let Some(sk) = room.signing_key().cloned() else {
                    return;
                };
                let mut config = room.room_state.configuration.configuration.clone();
                let Some(policy) = config.public_admission.as_mut() else {
                    return;
                };
                policy.max_provisional = slots;
                policy.max_provisional_messages = messages;
                config.configuration_version += 1;
                room.room_state.configuration = AuthorizedConfigurationV1::new(config, &sk);
                done = true;
            });
            done
        })
        .into_js_value(),
    );

    // The open fixture room's owner signs `max_members` into the current room's
    // configuration (freenet/river#1222: the room "nearly full" for sponsoring).
    // Nothing is cleaned up. False without the fixture owner key.
    set_hook(
        "setCurrentRoomMaxMembers",
        Closure::<dyn FnMut(u32) -> bool>::new(move |max: u32| {
            let mut done = false;
            with_current_room_mut(|room, _| {
                let Some(sk) = crate::example_data::fixture_owner_sk("open") else {
                    return;
                };
                let mut config = room.room_state.configuration.configuration.clone();
                config.max_members = max as usize;
                config.configuration_version += 1;
                room.room_state.configuration = AuthorizedConfigurationV1::new(config, &sk);
                done = true;
            });
            done
        })
        .into_js_value(),
    );

    // How many sponsorships this page has tried to sign (freenet/river#1222):
    // a double click must count one.
    set_hook(
        "sponsorAttempts",
        Closure::<dyn FnMut() -> u32>::new(move || {
            crate::components::conversation::newcomer_sponsor::ATTEMPTS
                .load(std::sync::atomic::Ordering::Relaxed)
        })
        .into_js_value(),
    );

    // `count` newcomers join the current room, each with a message dated
    // `ahead_secs` seconds AHEAD of now (a clock ahead of ours), through the join
    // path the UI uses. Messages newer than any a newcomer sends now are what makes
    // the room turn the next newcomer away. False if one is refused.
    set_hook(
        "addFutureNewcomers",
        Closure::<dyn FnMut(u32, u32) -> bool>::new(move |count: u32, ahead_secs: u32| {
            use crate::public_join::{build_submission, check_admission_status, entry_for_nonce};
            use river_core::room_state::admission::{PowSolver, PowStep};
            let mut done = false;
            with_current_room_mut(|room, owner_vk| {
                let now = crate::util::get_current_system_time();
                let at = now + std::time::Duration::from_secs(ahead_secs as u64);
                let mut state = room.room_state.clone();
                for i in 0..count {
                    let sk = SigningKey::from_bytes(&[(0xd0 + i) as u8; 32]);
                    let Ok(req) =
                        check_admission_status(&state, owner_vk, &sk.verifying_key(), None, now)
                    else {
                        return;
                    };
                    let mut solver =
                        PowSolver::new(owner_vk, &sk.verifying_key(), &req, req.difficulty_bits);
                    let entry = loop {
                        if let PowStep::Found { nonce, .. } = solver.step(1000) {
                            break entry_for_nonce(owner_vk, &sk, nonce);
                        }
                    };
                    let Ok(sub) =
                        build_submission(&state, owner_vk, &sk, &entry, "ahead", "Ahead", at)
                    else {
                        return;
                    };
                    state = sub.state_after;
                }
                room.room_state = state;
                done = true;
            });
            done
        })
        .into_js_value(),
    );

    // One more newcomer joins the current room with a message dated now, through
    // the join path the UI uses, under a key no earlier call used. When the
    // newcomer slots are full, the newcomer whose newest message is oldest is
    // pushed out. One newcomer per call, so the owner notice can take a snapshot
    // between them as it does between network updates. False if refused.
    set_hook(
        "addCurrentNewcomer",
        Closure::<dyn FnMut() -> bool>::new(move || {
            use crate::public_join::{build_submission, check_admission_status, entry_for_nonce};
            use river_core::room_state::admission::{PowSolver, PowStep};
            thread_local! {
                static NEXT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
            }
            let n = NEXT.with(|c| {
                let n = c.get();
                c.set(n + 1);
                n
            });
            let mut done = false;
            with_current_room_mut(|room, owner_vk| {
                // A millisecond per call keeps the messages in call order.
                let now = crate::util::get_current_system_time()
                    + std::time::Duration::from_millis(n as u64);
                let mut seed = [0x5c; 32];
                seed[..4].copy_from_slice(&n.to_le_bytes());
                let sk = SigningKey::from_bytes(&seed);
                let Ok(req) = check_admission_status(
                    &room.room_state,
                    owner_vk,
                    &sk.verifying_key(),
                    None,
                    now,
                ) else {
                    return;
                };
                let mut solver =
                    PowSolver::new(owner_vk, &sk.verifying_key(), &req, req.difficulty_bits);
                let entry = loop {
                    if let PowStep::Found { nonce, .. } = solver.step(1000) {
                        break entry_for_nonce(owner_vk, &sk, nonce);
                    }
                };
                let Ok(sub) = build_submission(
                    &room.room_state,
                    owner_vk,
                    &sk,
                    &entry,
                    "hello",
                    "Visitor",
                    now,
                ) else {
                    return;
                };
                room.room_state = sub.state_after;
                done = true;
            });
            done
        })
        .into_js_value(),
    );

    // `count` provisional bans of distinct keys, signed by the current room's
    // owner, dated `ago_secs` seconds ago (negative: ahead), are held by the room (as if learned from
    // the network). False without an owner key.
    set_hook(
        "addProvisionalBans",
        Closure::<dyn FnMut(u32, i32) -> bool>::new(move |count: u32, ago_secs: i32| {
            use river_core::room_state::member::MemberId;
            use river_core::room_state::provisional::{AuthorizedProvisionalBan, ProvisionalBan};
            let mut done = false;
            with_current_room_mut(|room, _| {
                let Some(sk) = room.signing_key().cloned() else {
                    return;
                };
                let owner_vk = sk.verifying_key();
                let now = crate::util::get_current_system_time();
                let secs = std::time::Duration::from_secs(ago_secs.unsigned_abs() as u64);
                let at = if ago_secs >= 0 {
                    now - secs
                } else {
                    now + secs
                };
                let held = room.room_state.provisional.bans.len() as u32;
                for i in 0..count {
                    let target = SigningKey::from_bytes(&[(0xc0 + held + i) as u8; 32]);
                    room.room_state
                        .provisional
                        .bans
                        .push(AuthorizedProvisionalBan::new(
                            &owner_vk,
                            ProvisionalBan {
                                banned_by: MemberId::from(&owner_vk),
                                banned_at: at.into(),
                                target: MemberId::from(&target.verifying_key()),
                            },
                            &sk,
                        ));
                }
                done = true;
            });
            done
        })
        .into_js_value(),
    );

    // JSON of the current room's `public_admission` policy ("null" when it has none, "" without a room).
    set_hook(
        "currentRoomAdmission",
        Closure::<dyn FnMut() -> String>::new(move || {
            let Some(owner) = CURRENT_ROOM.read().owner_key else {
                return String::new();
            };
            ROOMS
                .try_read()
                .ok()
                .and_then(|rooms| {
                    rooms.map.get(&owner).map(|room| {
                        match &room.room_state.configuration.configuration.public_admission {
                            None => "null".to_string(),
                            Some(p) => {
                                let (bits, epoch) =
                                    p.pow.as_ref().map_or((0, 0), |w| (w.difficulty_bits, w.epoch));
                                format!(
                                    "{{\"listed\":{},\"max_provisional\":{},\"max_provisional_messages\":{},\"max_provisional_bans\":{},\"pow\":{{\"difficulty_bits\":{bits},\"epoch\":{epoch}}}}}",
                                    p.listed,
                                    p.max_provisional,
                                    p.max_provisional_messages,
                                    p.max_provisional_bans
                                )
                            }
                        }
                    })
                })
                .unwrap_or_default()
        })
        .into_js_value(),
    );

    // The join's phase: idle, solving, ready, submitting or failed. Lets a
    // test wait for "the proof finished" instead of sleeping.
    set_hook(
        "joinPhase",
        Closure::<dyn FnMut() -> String>::new(crate::public_join::phase_name).into_js_value(),
    );

    // Base58 of the verifying key the join in progress holds, "" when none:
    // empty after a cancel, ban or failure means no key was kept.
    set_hook(
        "joinSessionKey",
        Closure::<dyn FnMut() -> String>::new(move || {
            crate::public_join::session_member_vk()
                .map(|vk| crate::public_room::owner_key_b58(&vk))
                .unwrap_or_default()
        })
        .into_js_value(),
    );

    // Base58 owner key of the current room, "" when none.
    set_hook(
        "currentRoomOwnerKey",
        Closure::<dyn FnMut() -> String>::new(move || {
            crate::components::app::CURRENT_ROOM
                .read()
                .owner_key
                .map(|vk| crate::public_room::owner_key_b58(&vk))
                .unwrap_or_default()
        })
        .into_js_value(),
    );

    // Base58 of the current room's own member key, "" when none: compared
    // before and after a re-admission, which must keep it.
    set_hook(
        "currentRoomSelfKey",
        Closure::<dyn FnMut() -> String>::new(move || {
            let Some(owner) = crate::components::app::CURRENT_ROOM.read().owner_key else {
                return String::new();
            };
            crate::components::app::ROOMS
                .try_read()
                .ok()
                .and_then(|r| r.map.get(&owner).and_then(|d| d.self_verifying_key()))
                .map(|vk| crate::public_room::owner_key_b58(&vk))
                .unwrap_or_default()
        })
        .into_js_value(),
    );

    // How many times `text` is in the rooms the user holds (all rooms, every
    // message body). The exactly-once checks count this, not DOM text.
    set_hook(
        "roomMessageCount",
        Closure::<dyn FnMut(String) -> u32>::new(move |text: String| {
            ROOMS
                .try_read()
                .map(|rooms| {
                    rooms
                        .map
                        .values()
                        .flat_map(|r| r.room_state.recent_messages.messages.iter())
                        .filter(|m| m.message.content.to_string_lossy() == text)
                        .count() as u32
                })
                .unwrap_or(0)
        })
        .into_js_value(),
    );

    // The short-link handle (base58) of a viewable example room, "missing" (a key no
    // resolver entry exists for) or "mismatch" (an entry that points at another room's key).
    set_hook(
        "shortHandle",
        Closure::<dyn FnMut(String) -> String>::new(move |kind: String| {
            use crate::short_handle::ShortHandle;
            if kind == "mismatch" {
                return ShortHandle(crate::example_data::MISMATCH_HANDLE).to_base58();
            }
            if kind == "missing" {
                let vk = SigningKey::from_bytes(&[0x53; 32]).verifying_key();
                return ShortHandle::derive(vk.as_bytes()).to_base58();
            }
            crate::example_data::viewable_fixtures()
                .iter()
                .find(|(k, _, _)| *k == kind)
                .map(|(_, vk, _)| ShortHandle::derive(vk.as_bytes()).to_base58())
                .unwrap_or_default()
        })
        .into_js_value(),
    );
    // Make the fixture resolver hold the short-link entry of the room with this owner key
    // (base58), and forget earlier existence checks, as a publish would. False for a bad key.
    set_hook(
        "publishShortEntry",
        Closure::<dyn FnMut(String) -> bool>::new(move |owner: String| {
            let Ok(crate::public_room::RoomLink::Key(vk)) =
                crate::public_room::parse_room_link(&owner)
            else {
                return false;
            };
            crate::example_data::PUBLISHED_ENTRIES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(vk);
            crate::short_resolve::forget_checks();
            true
        })
        .into_js_value(),
    );
    // How many resolver lookups this page has sent (a full link sends none).
    set_hook(
        "resolverLookups",
        Closure::<dyn FnMut() -> u32>::new(move || crate::short_resolve::lookups_sent())
            .into_js_value(),
    );

    // The invitation dialog's room lookup, without a network. `presentInviteFixture`
    // opens the dialog on an invitation to a fixture room ("public", "private",
    // "private-nosecret") and returns the title it shows once the room is read;
    // the lookup then waits until a test answers it.
    set_hook(
        "presentInviteFixture",
        Closure::<dyn FnMut(String) -> String>::new(move |kind: String| {
            let fixture = crate::example_data::invite_preview_fixture(&kind);
            let title = fixture.title.clone();
            let invitation = fixture.invitation;
            let id = *crate::util::owner_vk_to_contract_key(&invitation.room).id();
            INVITE_FIXTURE.with(|s| *s.borrow_mut() = Some((id, fixture.state)));
            crate::util::defer(move || {
                *crate::components::room_list::receive_invitation_modal::PRESENT_INVITATION_REQUEST
                    .write() = Some(invitation);
            });
            title
        })
        .into_js_value(),
    );
    // The network answers the dialog's lookup with the fixture room.
    set_hook(
        "deliverInvitePreview",
        Closure::<dyn FnMut() -> bool>::new(move || {
            let Some((id, state)) = INVITE_FIXTURE.with(|s| s.borrow().clone()) else {
                return false;
            };
            let bytes = crate::util::to_cbor_vec(&state);
            crate::invite_preview::deliver_state(&id, &bytes)
        })
        .into_js_value(),
    );
    // The network has no such room.
    set_hook(
        "failInvitePreview",
        Closure::<dyn FnMut() -> bool>::new(move || {
            let Some((id, _)) = INVITE_FIXTURE.with(|s| s.borrow().clone()) else {
                return false;
            };
            crate::invite_preview::deliver_not_found(&id)
        })
        .into_js_value(),
    );
    // The lookup has been waiting long enough to say it is slow.
    set_hook(
        "slowInvitePreview",
        Closure::<dyn FnMut() -> bool>::new(move || crate::invite_preview::slow_current_for_test())
            .into_js_value(),
    );
    // The lookup times out.
    set_hook(
        "expireInvitePreview",
        Closure::<dyn FnMut() -> bool>::new(move || {
            crate::invite_preview::expire_current_for_test()
        })
        .into_js_value(),
    );

    // The fixture room refuses the nickname of the join that is pending for it.
    set_hook(
        "refuseInviteNickname",
        Closure::<dyn FnMut(String) -> bool>::new(move |reason: String| {
            let room = crate::example_data::invite_preview_fixture("public")
                .invitation
                .room;
            let Some(nickname) = crate::components::app::PENDING_INVITES
                .read()
                .map
                .get(&room)
                .map(|join| join.preferred_nickname.clone())
            else {
                return false;
            };
            crate::util::defer(move || {
                crate::components::room_list::receive_invitation_modal::refuse_join_for_nickname(
                    room, nickname, reason,
                );
            });
            true
        })
        .into_js_value(),
    );

    // Follow a short link (base58 handle) inside the page, without closing the current viewer.
    set_hook(
        "viewShortLink",
        Closure::<dyn FnMut(String)>::new(move |handle: String| {
            crate::util::defer(move || crate::public_room::view_for_test(&handle));
        })
        .into_js_value(),
    );

    // View another example room in place, without closing the current viewer.
    set_hook(
        "viewRoom",
        Closure::<dyn FnMut(String)>::new(move |kind: String| {
            let Some(vk) = crate::example_data::viewable_fixtures()
                .iter()
                .find(|(k, _, _)| *k == kind)
                .map(|(_, vk, _)| *vk)
            else {
                return;
            };
            crate::util::defer(move || {
                crate::public_room::view_for_test(&crate::public_room::owner_key_b58(&vk))
            });
        })
        .into_js_value(),
    );

    // The current room's own nickname, "" when none.
    set_hook(
        "currentRoomSelfNickname",
        Closure::<dyn FnMut() -> String>::new(move || {
            let Some(owner) = crate::components::app::CURRENT_ROOM.read().owner_key else {
                return String::new();
            };
            ROOMS
                .try_read()
                .ok()
                .and_then(|r| r.map.get(&owner).and_then(|d| d.self_nickname.clone()))
                .unwrap_or_default()
        })
        .into_js_value(),
    );

    // Base58 key of whoever authored the (first) message with this exact text
    // in the current room, found through the room's members and provisional
    // entries; "" when unknown. Compared with the key before a re-admission.
    set_hook(
        "messageAuthorKey",
        Closure::<dyn FnMut(String) -> String>::new(move |text: String| {
            use river_core::room_state::member::MemberId;
            let Some(owner) = crate::components::app::CURRENT_ROOM.read().owner_key else {
                return String::new();
            };
            let Ok(rooms) = ROOMS.try_read() else {
                return String::new();
            };
            let Some(room) = rooms.map.get(&owner) else {
                return String::new();
            };
            let state = &room.room_state;
            let Some(author) = state
                .recent_messages
                .messages
                .iter()
                .find(|m| m.message.content.to_string_lossy() == text)
                .map(|m| m.message.author)
            else {
                return String::new();
            };
            let vk = state
                .provisional
                .entries
                .iter()
                .find(|e| e.member_id() == author)
                .map(|e| e.provisional.member_vk)
                .or_else(|| {
                    state
                        .members
                        .members
                        .iter()
                        .find(|m| MemberId::from(&m.member.member_vk) == author)
                        .map(|m| m.member.member_vk)
                });
            vk.map(|vk| crate::public_room::owner_key_b58(&vk))
                .unwrap_or_default()
        })
        .into_js_value(),
    );

    // The room prunes the current room's open-admission member: their entry,
    // messages and member_info go, as the room's cleanup drops them. With
    // `forget`, the proof held this session is forgotten too, as a reload does.
    set_hook(
        "pruneJoiner",
        Closure::<dyn FnMut(bool) -> bool>::new(move |forget: bool| {
            let Some(owner) = crate::components::app::CURRENT_ROOM.read().owner_key else {
                return false;
            };
            if forget {
                crate::public_join::forget_held_entries();
            }
            crate::components::app::ROOMS.with_mut(|rooms| {
                let Some(room) = rooms.map.get_mut(&owner) else {
                    return false;
                };
                let Some(vk) = room.self_verifying_key() else {
                    return false;
                };
                let id = river_core::room_state::member::MemberId::from(&vk);
                room.room_state
                    .provisional
                    .entries
                    .retain(|e| e.provisional.member_vk != vk);
                room.room_state
                    .recent_messages
                    .messages
                    .retain(|m| m.message.author != id);
                room.room_state
                    .member_info
                    .member_info
                    .retain(|i| i.member_info.member_id != id);
                true
            })
        })
        .into_js_value(),
    );

    set_hook(
        "takeMessageGroupRenders",
        Closure::<dyn FnMut() -> u32>::new(move || MESSAGE_GROUP_RENDERS.with(|n| n.replace(0)))
            .into_js_value(),
    );

    set_hook(
        "appendMessage",
        // Resolves once the message is in the room's STATE (its row renders
        // after, so a spec still waits for the row). A spec that appends many
        // in a row so waits on the appends themselves, not on a wall-clock
        // budget that a loaded machine overruns (#1215). Rejects when there is
        // no current room to append to, so the await fails at the call.
        Closure::<dyn FnMut(String) -> js_sys::Promise>::new(move |text: String| {
            js_sys::Promise::new(&mut |resolve, reject| {
                // The executor is an FnMut that may run again, so it hands the
                // deferred closure its own copy of `text` rather than moving it.
                let text = text.clone();
                crate::util::defer(move || {
                    let mut appended = false;
                    with_current_room_mut(|room, room_key| {
                        push_test_message(room, room_key, text, Delivery::Append);
                        prune_to_cap(&mut room.room_state);
                        appended = true;
                    });
                    if appended {
                        let _ = resolve.call0(&JsValue::NULL);
                    } else {
                        let _ = reject.call1(
                            &JsValue::NULL,
                            &JsValue::from_str("__riverTest.appendMessage: no current room"),
                        );
                    }
                });
            })
        })
        .into_js_value(),
    );

    // A DM history from test peer `peer` to self, in ONE mutation: `count`
    // messages labelled "<history_label> NN", a minute apart and all in the
    // past, so a DM sent or delivered afterwards sorts below them. Long enough
    // at 30 to make the thread scroll on every test viewport.
    set_hook(
        "appendDmsForPeer",
        Closure::<dyn FnMut(u32, u32)>::new(move |peer: u32, count: u32| {
            let peer = dm_peer(peer);
            crate::util::defer(move || append_dm_history(peer, count));
        })
        .into_js_value(),
    );

    // `count` DMs from test peer `peer`, labelled like `appendDmsForPeer`'s,
    // across exactly two local days, yesterday and today, whatever the time
    // (`two_day_stamp`). The thread shows a day break between.
    set_hook(
        "appendDmsAcrossDaysForPeer",
        Closure::<dyn FnMut(u32, u32)>::new(move |peer: u32, count: u32| {
            let peer = dm_peer(peer);
            crate::util::defer(move || {
                deliver_dms(
                    peer,
                    (0..count)
                        .map(|i| format!("{} {i:02}", peer.history_label))
                        .collect(),
                    DmStamp::TwoDays,
                )
            });
        })
        .into_js_value(),
    );

    // One inbound DM from test peer `peer`, stamped after every DM in the
    // thread so it renders as the newest.
    set_hook(
        "deliverDmForPeer",
        Closure::<dyn FnMut(u32, String)>::new(move |peer: u32, text: String| {
            let peer = dm_peer(peer);
            crate::util::defer(move || deliver_dms(peer, vec![text], DmStamp::Newest));
        })
        .into_js_value(),
    );

    // Admit a test peer to the current room with no DMs, so a spec can open
    // an empty thread with them from Member Info.
    set_hook(
        "admitDmPeer",
        Closure::<dyn FnMut(u32)>::new(move |peer: u32| {
            let peer = dm_peer(peer);
            crate::util::defer(move || {
                with_current_room_mut(|room, room_key| {
                    let room_key = *room_key;
                    let peer_sk = SigningKey::from_bytes(&peer.seed);
                    admit_with_nickname(room, &room_key, &peer_sk, peer.nickname);
                })
            });
        })
        .into_js_value(),
    );

    // An own DM to test peer `peer` in the current room, through the invite
    // picker's send path, so it can complete while another thread is open.
    // Resolves to the outcome's name, "Sent" on success.
    set_hook(
        "sendDmToPeer",
        Closure::<dyn FnMut(u32, String) -> js_sys::Promise>::new(
            move |peer: u32, text: String| {
                let peer_id =
                    MemberId::from(&SigningKey::from_bytes(&dm_peer(peer).seed).verifying_key());
                let (tx, rx) = futures::channel::oneshot::channel();
                crate::util::defer(move || {
                    let _ = tx.send(CURRENT_ROOM.peek().owner_key);
                });
                wasm_bindgen_futures::future_to_promise(async move {
                    let room = rx
                        .await
                        .ok()
                        .flatten()
                        .ok_or_else(|| JsValue::from_str("sendDmToPeer: no current room"))?;
                    let body = river_core::room_state::dm_body::DirectMessageBody::Text { text };
                    let outcome =
                        crate::components::direct_messages::send_structured_dm(room, peer_id, body)
                            .await;
                    Ok(JsValue::from_str(&format!("{outcome:?}")))
                })
            },
        )
        .into_js_value(),
    );

    // A same-author run appended in ONE mutation, from fixed timed identity
    // `author` (0 or 1). Each entry is `{ text, sentSecs, receivedSecs }`,
    // relative to now: the sender's clock, and when this client first saw the
    // message (written to `RECEIVE_TIMES`, as an arrival records it). Returns
    // each message's `[sentMs, receivedMs]`, so a spec knows exactly which
    // time, clamp and delay every row should show.
    set_hook(
        "deliverTimedMessages",
        Closure::<dyn FnMut(u32, js_sys::Array) -> js_sys::Array>::new(
            move |author: u32, entries: js_sys::Array| {
                let now_ms = js_sys::Date::now().floor() as i64;
                let field = |entry: &JsValue, name: &str| {
                    js_sys::Reflect::get(entry, &JsValue::from_str(name)).unwrap_or_else(|_| {
                        wasm_bindgen::throw_str(&format!("deliverTimedMessages: no {name}"))
                    })
                };
                let secs_ms = |value: JsValue, name: &str| {
                    let secs = value.as_f64().unwrap_or_else(|| {
                        wasm_bindgen::throw_str(&format!(
                            "deliverTimedMessages: {name} not a number"
                        ))
                    });
                    now_ms + (secs * 1000.0) as i64
                };
                let timed: Vec<TimedMessage> = entries
                    .iter()
                    .map(|entry| TimedMessage {
                        text: field(&entry, "text").as_string().unwrap_or_else(|| {
                            wasm_bindgen::throw_str("deliverTimedMessages: text not a string")
                        }),
                        sent_ms: secs_ms(field(&entry, "sentSecs"), "sentSecs"),
                        received_ms: secs_ms(field(&entry, "receivedSecs"), "receivedSecs"),
                    })
                    .collect();
                let result = js_sys::Array::new();
                for message in &timed {
                    let pair = js_sys::Array::new();
                    pair.push(&JsValue::from_f64(message.sent_ms as f64));
                    pair.push(&JsValue::from_f64(message.received_ms as f64));
                    result.push(&pair);
                }
                let (sk, nickname) = timed_author(author);
                crate::util::defer(move || deliver_timed(&sk, nickname, timed));
                result
            },
        )
        .into_js_value(),
    );

    // A message from Test Sender A that @mentions the user arrives in the room
    // named `room`, open or not.
    set_hook(
        "deliverMention",
        Closure::<dyn FnMut(String, String)>::new(move |room_name: String, text: String| {
            crate::util::defer(move || {
                ROOMS.with_mut(|rooms| {
                    let Some((room_key, room)) = rooms
                        .map
                        .iter_mut()
                        .find(|(_, room)| room.display_name() == room_name)
                    else {
                        wasm_bindgen::throw_str("deliverMention: no such room");
                    };
                    let me = room
                        .self_member_id()
                        .expect("example rooms have an identity");
                    let sk = SigningKey::from_bytes(&[0x5A; 32]);
                    admit_with_nickname(room, room_key, &sk, "Test Sender A");
                    let token = river_core::mention::encode_mention(me, "You");
                    let message = signed_message(
                        room_key,
                        &sk,
                        RoomMessageBody::public(format!("{token} {text}")),
                        crate::util::get_current_system_time(),
                    );
                    room.room_state.recent_messages.messages.push(message);
                    prune_to_cap(&mut room.room_state);
                });
            });
        })
        .into_js_value(),
    );

    // `count` messages "<text> NN" from Test Sender A arrive, in one mutation,
    // in the room named `room`, open or not.
    set_hook(
        "deliverToRoom",
        Closure::<dyn FnMut(String, u32, String)>::new(
            move |room_name: String, count: u32, text: String| {
                crate::util::defer(move || {
                    ROOMS.with_mut(|rooms| {
                        let Some((room_key, room)) = rooms
                            .map
                            .iter_mut()
                            .find(|(_, room)| room.display_name() == room_name)
                        else {
                            wasm_bindgen::throw_str("deliverToRoom: no such room");
                        };
                        let sk = SigningKey::from_bytes(&[0x5A; 32]);
                        admit_with_nickname(room, room_key, &sk, "Test Sender A");
                        let now = crate::util::get_current_system_time();
                        for i in 0..count {
                            let message = signed_message(
                                room_key,
                                &sk,
                                RoomMessageBody::public(format!("{text} {i:02}")),
                                now + std::time::Duration::from_millis(u64::from(i) + 1),
                            );
                            room.room_state.recent_messages.messages.push(message);
                        }
                        prune_to_cap(&mut room.room_state);
                    });
                });
            },
        )
        .into_js_value(),
    );

    set_hook(
        "insertMessageBeforeLast",
        Closure::<dyn FnMut(String)>::new(move |text: String| {
            crate::util::defer(move || deliver([(text, Delivery::BeforeLast)]));
        })
        .into_js_value(),
    );

    // A burst in ONE state mutation — one delta application, one re-render —
    // as a network delta carrying many messages produces. The windowing specs
    // use it to grow an anchored window well past one backfill step without
    // paying per-delivery render round-trips (#505).
    set_hook(
        "appendMessages",
        Closure::<dyn FnMut(u32)>::new(move |count: u32| {
            crate::util::defer(move || {
                deliver((0..count).map(|i| (format!("batched arrival {i:02}"), Delivery::Append)))
            });
        })
        .into_js_value(),
    );

    set_hook(
        "addReactionsToNewest",
        Closure::<dyn FnMut(js_sys::Array)>::new(move |emojis: js_sys::Array| {
            let emojis: Vec<String> = emojis.iter().filter_map(|e| e.as_string()).collect();
            crate::util::defer(move || add_reactions_to_newest(emojis));
        })
        .into_js_value(),
    );

    // A signed reaction from a test member to the newest message (not an
    // action or event), so it survives the rebuild every toggle does, as the
    // chips `addReactionsToNewest` writes straight into state do not. Public
    // rooms only: a private room does not admit a public action.
    set_hook(
        "memberReactsToNewest",
        Closure::<dyn FnMut(String)>::new(move |emoji: String| {
            crate::util::defer(move || member_reacts_to_newest(emoji));
        })
        .into_js_value(),
    );

    // Replace the current room's avatar salt with 32 copies of `fill`, or
    // remove it with `null`, so a spec can see both the neutral disc and two
    // different salts colouring one member differently.
    set_hook(
        "setAvatarSalt",
        Closure::<dyn FnMut(JsValue)>::new(move |fill: JsValue| {
            let fill = fill.as_f64().map(|f| f as u8);
            crate::util::defer(move || {
                let Some(room_key) = CURRENT_ROOM.peek().owner_key else {
                    return;
                };
                let key = room_key.to_bytes();
                crate::avatar_salt::AVATAR_SALTS.with_mut(|salts| match fill {
                    Some(b) => {
                        salts.insert(key, [b; 32]);
                    }
                    None => {
                        // Render also computes a salt from a read seed,
                        // so "no salt" means the seed read gave up.
                        crate::avatar_salt::give_up_for_test();
                        salts.remove(&key);
                    }
                });
            });
        })
        .into_js_value(),
    );

    // The seed is read (32 copies of `fill`) but the current room's salt is
    // not stored: what a render sees between the seed read and the deferred
    // store, which `avatar_salt::salt_for_render` covers.
    set_hook(
        "setSeedReadUnstored",
        Closure::<dyn FnMut(u8)>::new(move |fill: u8| {
            crate::util::defer(move || {
                let Some(room_key) = CURRENT_ROOM.peek().owner_key else {
                    return;
                };
                crate::avatar_salt::seed_read_unstored_for_test([fill; 32]);
                crate::avatar_salt::AVATAR_SALTS.with_mut(|salts| {
                    salts.remove(&room_key.to_bytes());
                });
            });
        })
        .into_js_value(),
    );

    // Append `count` join events in ONE mutation, from the alternating
    // appended identities ("Test Sender A" / "Test Sender B"), so two fold into
    // one "A and B joined" notice.
    set_hook(
        "appendJoinEvents",
        Closure::<dyn FnMut(u32)>::new(move |count: u32| {
            crate::util::defer(move || {
                with_current_room_mut(|room, room_key| {
                    for _ in 0..count {
                        push_test_body(
                            room,
                            room_key,
                            RoomMessageBody::join_event(),
                            Delivery::Append,
                        );
                    }
                    prune_to_cap(&mut room.room_state);
                });
            });
        })
        .into_js_value(),
    );

    // Remove every message in the current room whose text contains the given
    // substring, in ONE mutation — the shape of a ban purge or a retention
    // drain, which take messages out of the list rather than adding a delete
    // action. The scroll specs use it for deletions above and at the reader.
    set_hook(
        "removeMessages",
        Closure::<dyn FnMut(String)>::new(move |needle: String| {
            crate::util::defer(move || remove_messages(&needle));
        })
        .into_js_value(),
    );

    // The room wait feedback's inputs (`user_waits.rs`), at its adapters: an
    // UPDATE reply for the current room's contract, and an UPDATE error as the
    // socket would report it (classified by the production classifier). The
    // native wait-state tests cover GET errors and the 20 s cap; real-node
    // checks cover the call sites themselves.
    set_hook(
        "deliverUpdateResponse",
        Closure::<dyn FnMut()>::new(move || {
            let Some(room) = CURRENT_ROOM.peek().owner_key else {
                wasm_bindgen::throw_str("deliverUpdateResponse: no room is open");
            };
            let Some(key) = ROOMS.peek().map.get(&room).map(|r| r.contract_key) else {
                wasm_bindgen::throw_str("deliverUpdateResponse: the room is not loaded");
            };
            crate::components::app::user_waits::note_update_response(key);
        })
        .into_js_value(),
    );
    // An UPDATE of the current room, built from the rooms as they are now,
    // went out (no-sync builds send nothing): what a sponsorship waits for
    // before a reply can end it (freenet/river#1222).
    set_hook(
        "deliverUpdateSent",
        Closure::<dyn FnMut()>::new(move || {
            let Some(room) = CURRENT_ROOM.peek().owner_key else {
                wasm_bindgen::throw_str("deliverUpdateSent: no room is open");
            };
            use crate::components::conversation::newcomer_sponsor;
            newcomer_sponsor::note_update_sent(
                room,
                newcomer_sponsor::Carried::Snapshot(newcomer_sponsor::sync_mark()),
            );
        })
        .into_js_value(),
    );
    set_hook(
        "deliverUpdateError",
        Closure::<dyn FnMut(String)>::new(move |kind: String| {
            use freenet_stdlib::client_api::{ClientError, ContractError, ErrorKind, RequestError};
            let Some(key) = CURRENT_ROOM
                .peek()
                .owner_key
                .and_then(|room| ROOMS.peek().map.get(&room).map(|r| r.contract_key))
            else {
                wasm_bindgen::throw_str("deliverUpdateError: no room is open");
            };
            let kind = match kind.as_str() {
                "keyed" => {
                    ErrorKind::RequestError(RequestError::ContractError(ContractError::Update {
                        key,
                        cause: "refused (test)".into(),
                    }))
                }
                "unkeyed" => ErrorKind::OperationError {
                    cause: "UPDATE failed: timed out (test)".into(),
                },
                other => wasm_bindgen::throw_str(&format!("unknown UPDATE error kind {other:?}")),
            };
            if let Some(failure) =
                crate::components::app::user_waits::update_failure(&ClientError::from(kind))
            {
                crate::components::app::user_waits::note_update_failure(failure);
            }
        })
        .into_js_value(),
    );
    set_hook(
        "userWaitRooms",
        Closure::<dyn FnMut() -> u32>::new(move || {
            crate::components::app::user_waits::USER_WAITS
                .peek()
                .room_count() as u32
        })
        .into_js_value(),
    );

    // A join in progress (an accepted invitation subscribing), or none.
    set_hook(
        "setPendingJoin",
        Closure::<dyn FnMut(bool)>::new(move |on: bool| {
            crate::util::defer(move || {
                use crate::components::app::PENDING_INVITES;
                use crate::invites::{PendingRoomJoin, PendingRoomStatus};
                let room_sk = SigningKey::from_bytes(&[0x5a; 32]);
                let room = room_sk.verifying_key();
                if !on {
                    PENDING_INVITES.with_mut(|p| p.map.remove(&room));
                    return;
                }
                let invitee = SigningKey::from_bytes(&[0x5b; 32]);
                let member = AuthorizedMember::new(
                    Member {
                        owner_member_id: MemberId::from(&room),
                        invited_by: MemberId::from(&room),
                        member_vk: invitee.verifying_key(),
                    },
                    &room_sk,
                );
                PENDING_INVITES.with_mut(|p| {
                    p.map.insert(
                        room,
                        PendingRoomJoin {
                            authorized_member: member,
                            invitee_signing_key: invitee,
                            preferred_nickname: "Joiner".to_string(),
                            status: PendingRoomStatus::Subscribing,
                            subscribing_since: None,
                            retry_count: 0,
                            room_secrets: Vec::new(),
                            get_budget: Default::default(),
                            user_initiated: true,
                        },
                    )
                });
            });
        })
        .into_js_value(),
    );

    // The current room's identity replaced, as an identity import does.
    set_hook(
        "replaceRoomIdentity",
        Closure::<dyn FnMut()>::new(move || {
            crate::util::defer(|| {
                with_current_room_mut(|room, _| {
                    let sk = SigningKey::from_bytes(&[0x6c; 32]);
                    room.self_vk = Some(sk.verifying_key());
                    room.self_sk = Some(sk);
                });
            });
        })
        .into_js_value(),
    );

    // Make the current room (owned by this identity) private, holding the
    // secrets for versions 0 to `version`, `version` current.
    set_hook(
        "makeRoomPrivate",
        Closure::<dyn FnMut(u32)>::new(move |version: u32| {
            crate::util::defer(move || {
                with_current_room_mut(|room, _| {
                    use river_core::room_state::configuration::AuthorizedConfigurationV1;
                    use river_core::room_state::privacy::{PrivacyMode, RoomCipherSpec};
                    use river_core::room_state::secret::{
                        AuthorizedSecretVersionRecord, SecretVersionRecordV1,
                    };
                    let Some(owner_sk) = room.self_sk.clone() else {
                        return;
                    };
                    let mut config = room.room_state.configuration.configuration.clone();
                    config.privacy_mode = PrivacyMode::Private;
                    config.configuration_version += 1;
                    room.room_state.configuration =
                        AuthorizedConfigurationV1::new(config, &owner_sk);
                    for v in 0..=version {
                        let record = SecretVersionRecordV1 {
                            version: v,
                            cipher_spec: RoomCipherSpec::Aes256Gcm,
                            created_at: crate::util::get_current_system_time().into(),
                        };
                        room.room_state
                            .secrets
                            .versions
                            .push(AuthorizedSecretVersionRecord::new(record, &owner_sk));
                        room.set_secret([0x5e; 32], v);
                    }
                    room.room_state.secrets.current_version = version;
                });
            });
        })
        .into_js_value(),
    );

    // Point the current room at secret `version`, as a merge that leaves
    // local state ahead of the contract's can (`RoomData`'s secret pointer).
    set_hook(
        "setSecretVersion",
        Closure::<dyn FnMut(u32)>::new(move |version: u32| {
            crate::util::defer(move || {
                with_current_room_mut(|room, _| {
                    room.current_secret_version = Some(version);
                });
            });
        })
        .into_js_value(),
    );

    // Give the current room a new contract key, as a room-contract re-key
    // does: the same room and messages under another generation. The mobile
    // message sheet closes on it, and work queued for it does nothing.
    set_hook(
        "rekeyCurrentRoom",
        Closure::<dyn FnMut()>::new(move || {
            crate::util::defer(|| {
                with_current_room_mut(|room, room_key| {
                    use freenet_stdlib::prelude::{ContractCode, ContractKey, Parameters};
                    let code = ContractCode::from(b"river test re-key".to_vec());
                    room.contract_key = ContractKey::from_params_and_code(
                        Parameters::from(room_key.to_bytes().to_vec()),
                        &code,
                    );
                });
            });
        })
        .into_js_value(),
    );

    // Show one mobile panel ("rooms", "chat" or "members"), as the panel
    // buttons do, whatever covers them.
    set_hook(
        "setMobileView",
        Closure::<dyn FnMut(String)>::new(move |view: String| {
            use crate::components::app::{MobileView, MOBILE_VIEW};
            let view = match view.as_str() {
                "rooms" => MobileView::Rooms,
                "members" => MobileView::Members,
                _ => MobileView::Chat,
            };
            crate::util::defer(move || *MOBILE_VIEW.write() = view);
        })
        .into_js_value(),
    );

    // Put the current room in the state of a private room whose secret this
    // device does not hold. The conversation then offers no composer and
    // says why. The rendered history does not change, since every example
    // message body is public.
    //
    // Only for a room self owns: the configuration is re-signed with the
    // owner's key, because a configuration that fails its signature check
    // reads as a room still awaiting its initial sync, which has no composer.
    set_hook(
        "makeRoomPrivateWithoutSecret",
        Closure::<dyn FnMut()>::new(move || {
            crate::util::defer(|| {
                with_current_room_mut(|room, room_key| {
                    let Some(owner_sk) = room
                        .signing_key()
                        .filter(|sk| sk.verifying_key() == *room_key)
                        .cloned()
                    else {
                        web_sys::console::error_1(
                            &"__riverTest.makeRoomPrivateWithoutSecret: self must own the room"
                                .into(),
                        );
                        return;
                    };
                    let mut config = room.room_state.configuration.configuration.clone();
                    config.privacy_mode = PrivacyMode::Private;
                    room.room_state.configuration =
                        AuthorizedConfigurationV1::new(config, &owner_sk);
                    room.secrets.clear();
                    room.current_secret_version = None;
                });
            });
        })
        .into_js_value(),
    );

    // Like `makeRoomPrivateWithoutSecret`, but the room's name is really sealed
    // under a secret this device then does not hold, so its field shows the
    // `[Encrypted ...]` placeholder. `deliverRoomSecret` brings the secret back.
    set_hook(
        "hideRoomSecret",
        Closure::<dyn FnMut()>::new(move || {
            crate::util::defer(|| {
                with_current_room_mut(|room, room_key| {
                    let Some(owner_sk) = room
                        .signing_key()
                        .filter(|sk| sk.verifying_key() == *room_key)
                        .cloned()
                    else {
                        return;
                    };
                    let secret = [5u8; 32];
                    let mut config = room.room_state.configuration.configuration.clone();
                    let name = crate::util::ecies::unseal_text_or_placeholder(
                        &config.display.name,
                        &room.secrets,
                    );
                    config.privacy_mode = PrivacyMode::Private;
                    config.display.name =
                        river_core::ecies::seal_bytes(name.as_bytes(), &secret, 0);
                    config.display.description = Some(river_core::ecies::seal_bytes(
                        b"Some description",
                        &secret,
                        0,
                    ));
                    room.room_state.configuration =
                        AuthorizedConfigurationV1::new(config, &owner_sk);
                    room.secrets.clear();
                    room.current_secret_version = None;
                });
            });
        })
        .into_js_value(),
    );

    // Another device of the owner renames the current (public) room.
    set_hook(
        "renameRoomElsewhere",
        Closure::<dyn FnMut(String)>::new(move |name: String| {
            crate::util::defer(move || {
                with_current_room_mut(|room, room_key| {
                    let Some(owner_sk) = room
                        .signing_key()
                        .filter(|sk| sk.verifying_key() == *room_key)
                        .cloned()
                    else {
                        return;
                    };
                    let mut config = room.room_state.configuration.configuration.clone();
                    config.configuration_version += 1;
                    config.display.name = SealedBytes::public(name.into_bytes());
                    room.room_state.configuration =
                        AuthorizedConfigurationV1::new(config, &owner_sk);
                });
            });
        })
        .into_js_value(),
    );

    // The secret `hideRoomSecret` hid reaches this device.
    set_hook(
        "deliverRoomSecret",
        Closure::<dyn FnMut()>::new(move || {
            crate::util::defer(|| {
                with_current_room_mut(|room, _| {
                    room.secrets.insert(0, [5u8; 32]);
                    room.current_secret_version = Some(0);
                });
            });
        })
        .into_js_value(),
    );

    // Self, the owner of the current room, becomes a plain member of it under
    // a new identity the owner invited, so the banned and not-a-member notices
    // can be reached (`setSelfStanding`). Every example room self does not
    // own has an owner whose key this page never held.
    set_hook(
        "makeSelfPlainMember",
        Closure::<dyn FnMut()>::new(move || {
            crate::util::defer(|| with_current_room_mut(make_self_plain_member));
        })
        .into_js_value(),
    );

    // Self's standing in the room `makeSelfPlainMember` set up: "member",
    // "banned" (an owner-signed ban of self) or "not-member" (removed, with no
    // stored invitation to rejoin with).
    set_hook(
        "setSelfStanding",
        Closure::<dyn FnMut(String)>::new(move |standing: String| {
            if !matches!(standing.as_str(), "member" | "banned" | "not-member") {
                wasm_bindgen::throw_str(&format!("unknown standing {standing:?}"));
            }
            crate::util::defer(move || {
                with_current_room_mut(|room, room_key| {
                    set_self_standing(room, room_key, &standing)
                });
            });
        })
        .into_js_value(),
    );

    // This device stops holding the current room's identity (no private key
    // and no verifying key: who self is here is unknown), or holds it again.
    set_hook(
        "setRoomIdentityAvailable",
        Closure::<dyn FnMut(bool)>::new(move |available: bool| {
            crate::util::defer(move || {
                with_current_room_mut(|room, _| {
                    if available {
                        if let Some((sk, vk)) = HIDDEN_IDENTITY.with(|h| h.borrow_mut().take()) {
                            room.self_sk = sk;
                            room.self_vk = vk;
                        }
                    } else if room.self_sk.is_some() || room.self_vk.is_some() {
                        let hidden = (room.self_sk.take(), room.self_vk.take());
                        HIDDEN_IDENTITY.with(|h| *h.borrow_mut() = Some(hidden));
                    }
                });
            });
        })
        .into_js_value(),
    );

    // Corrupt the signature of the next own message the composer sends, so
    // the room does not admit it and the send fails AFTER the composer has
    // handed it off: the failed-send case of the A06 specs.
    set_hook(
        "forgeNextSendSignature",
        Closure::<dyn FnMut()>::new(move || FORGE_NEXT_SEND.with(|f| f.set(true))).into_js_value(),
    );

    // Drive the no-room screen's load states (freenet/river#509), which the
    // example build, always seeded with rooms, never leaves. Clears ROOMS too:
    // `room_list_display_state` renders the list whenever there is anything to show.
    set_hook(
        "setRoomsLoadState",
        Closure::<dyn FnMut(String)>::new(move |state: String| {
            let parsed = match state.as_str() {
                "loading" => RoomsLoadState::Loading,
                "migrating" => RoomsLoadState::Migrating,
                "failed" => RoomsLoadState::LoadFailed,
                "loaded" => RoomsLoadState::Loaded,
                other => wasm_bindgen::throw_str(&format!("unknown rooms load state {other:?}")),
            };
            // A worker `setRoomsLoadStateKeepingRooms("migrating")` holds is
            // deliberately NOT released here: settling it over the emptied
            // ROOMS would arm the idle resolution, which rewrites this state to
            // `Loaded` 1.5 s later. Do not mix the two hooks on one page.
            crate::util::defer(move || {
                ROOMS.with_mut(|rooms| {
                    rooms.map.clear();
                    rooms.room_order.clear();
                    rooms.current_room_key = None;
                });
                *CURRENT_ROOM.write() = CurrentRoom { owner_key: None };
                *ROOMS_LOAD_STATE.write() = parsed;
            });
        })
        .into_js_value(),
    );

    // Set the load state WITHOUT clearing ROOMS, for the rail's note under a
    // partly restored list (freenet/river#802), which needs rooms showing.
    set_hook(
        "setRoomsLoadStateKeepingRooms",
        Closure::<dyn FnMut(String)>::new(move |state: String| {
            let parsed = match state.as_str() {
                "loading" => RoomsLoadState::Loading,
                "migrating" => RoomsLoadState::Migrating,
                "failed" => RoomsLoadState::LoadFailed,
                "loaded" => RoomsLoadState::Loaded,
                other => wasm_bindgen::throw_str(&format!("unknown rooms load state {other:?}")),
            };
            // The rail shows `Migrating` under a list only while a load worker
            // runs (a stale `Migrating` must not keep the note up), so
            // "migrating" holds a real worker guard until the next call.
            HELD_LOAD_WORKER.with(|held| {
                *held.borrow_mut() = (parsed == RoomsLoadState::Migrating)
                    .then(crate::components::app::chat_delegate::LoadWorkerGuard::new);
            });
            // Written only on a change, as production does
            // (`set_rooms_load_state`), so a repeated "migrating" re-renders
            // through the worker counter alone.
            crate::util::defer(move || {
                if *ROOMS_LOAD_STATE.peek() != parsed {
                    *ROOMS_LOAD_STATE.write() = parsed;
                }
            });
        })
        .into_js_value(),
    );

    // The held load worker settles while the load state stays as it is: the
    // stale-`Migrating` case, whose note must go (freenet/river#802 review).
    set_hook(
        "releaseHeldLoadWorker",
        Closure::<dyn FnMut()>::new(move || {
            // Dropped inside `defer`, like a real worker settling off a task.
            let held = HELD_LOAD_WORKER.with(|held| held.borrow_mut().take());
            crate::util::defer(move || drop(held));
        })
        .into_js_value(),
    );

    // A journaled walk that may still bring rooms back starts (`true`) or ends
    // (`false`), through the same journal-session version counter a real walk
    // bumps (freenet/river#802).
    set_hook(
        "setWalkRestoringRooms",
        Closure::<dyn FnMut(bool)>::new(move |on: bool| {
            crate::components::app::freenet_api::migration_journal::test_set_walk_restoring(on);
        })
        .into_js_value(),
    );

    // Start a load attempt whose current-delegate listing is outstanding,
    // then have the delegate refuse it: the real refusal path, which a hook
    // that writes LoadFailed directly would skip.
    set_hook(
        "beginListedLoad",
        Closure::<dyn FnMut()>::new(crate::components::app::chat_delegate::test_begin_listed_load)
            .into_js_value(),
    );
    // The outstanding listing is answered with only the stored `rooms_data`
    // blob, whose read then fails (no node in this build).
    set_hook(
        "deliverStoredRoomsBlobListing",
        Closure::<dyn FnMut()>::new(
            crate::components::app::freenet_api::response_handler::test_deliver_stored_rooms_blob_listing,
        )
        .into_js_value(),
    );
    set_hook(
        "refuseOutstandingList",
        Closure::<dyn FnMut()>::new(|| {
            crate::components::app::chat_delegate::on_current_list_refused(
                river_core::chat_delegate::LIST_REFUSED_MARKER,
            );
        })
        .into_js_value(),
    );

    // Production room setup. `false` lists first; `true` is Retry, which
    // registers first. This build has no node, so the outgoing send fails.
    set_hook(
        "reloadRooms",
        Closure::<dyn FnMut(bool)>::new(move |register_first: bool| {
            if register_first {
                crate::components::app::chat_delegate::retry_rooms_load();
            } else {
                crate::util::safe_spawn_local(async {
                    let _ = crate::components::app::chat_delegate::set_up_chat_delegate().await;
                });
            }
        })
        .into_js_value(),
    );

    // Switch rooms the way a notification click does: CURRENT_ROOM changes
    // while whatever modal is open stays open. The room list is behind the
    // modal's backdrop, so the UI itself cannot do this from a test.
    set_hook(
        "switchRoom",
        Closure::<dyn FnMut(String)>::new(move |name: String| {
            // Everything inside `defer`: reading ROOMS needs the Dioxus runtime, which
            // a raw JS call does not have (and `panic = "abort"` would kill the page).
            crate::util::defer(move || {
                let key = ROOMS.peek().map.iter().find_map(|(key, room)| {
                    let sealed = &room.room_state.configuration.configuration.display.name;
                    let shown =
                        crate::util::ecies::unseal_bytes_with_secrets(sealed, &room.secrets)
                            .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                            .unwrap_or_else(|_| sealed.to_string_lossy());
                    (shown == name).then_some(*key)
                });
                match key {
                    Some(key) => {
                        *CURRENT_ROOM.write() = CurrentRoom {
                            owner_key: Some(key),
                        };
                    }
                    None => web_sys::console::error_1(
                        &format!("__riverTest.switchRoom: no room named {name:?}").into(),
                    ),
                }
            });
        })
        .into_js_value(),
    );

    // A number from the configuration of the room with this shown name
    // (`max_recent_messages`, `max_nickname_size`, `max_user_bans`, `max_members`,
    // `configuration_version`, `description_len`), or -1: lets a
    // spec check which room an edit was signed into, and what a refused one left.
    set_hook(
        "roomConfigValue",
        Closure::<dyn FnMut(String, String) -> js_sys::Promise>::new(
            move |name: String, field: String| {
                js_sys::Promise::new(&mut |resolve, _reject| {
                    let (name, field) = (name.clone(), field.clone());
                    crate::util::defer(move || {
                        let found = ROOMS.peek().map.values().find_map(|room| {
                            let cfg = &room.room_state.configuration.configuration;
                            let shown = crate::util::ecies::unseal_bytes_with_secrets(
                                &cfg.display.name,
                                &room.secrets,
                            )
                            .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                            .unwrap_or_else(|_| cfg.display.name.to_string_lossy());
                            (shown == name).then_some(match field.as_str() {
                                "max_recent_messages" => cfg.max_recent_messages as i32,
                                "max_nickname_size" => cfg.max_nickname_size as i32,
                                "max_user_bans" => cfg.max_user_bans as i32,
                                "max_members" => cfg.max_members as i32,
                                "configuration_version" => cfg.configuration_version as i32,
                                "description_len" => {
                                    cfg.display.description.as_ref().map_or(0, |d| {
                                        crate::util::ecies::unseal_text_or_placeholder(
                                            d,
                                            &room.secrets,
                                        )
                                        .len() as i32
                                    })
                                }
                                _ => -1,
                            })
                        });
                        let _ = resolve.call1(
                            &JsValue::NULL,
                            &JsValue::from_f64(found.unwrap_or(-1) as f64),
                        );
                    });
                })
            },
        )
        .into_js_value(),
    );

    // The shown name of the current room, "" without one.
    set_hook(
        "currentRoomShownName",
        Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            js_sys::Promise::new(&mut |resolve, _reject| {
                crate::util::defer(move || {
                    let name = CURRENT_ROOM
                        .peek()
                        .owner_key
                        .and_then(|key| {
                            ROOMS.peek().map.get(&key).map(|room| {
                                let cfg = &room.room_state.configuration.configuration;
                                crate::util::ecies::unseal_bytes_with_secrets(
                                    &cfg.display.name,
                                    &room.secrets,
                                )
                                .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                                .unwrap_or_else(|_| cfg.display.name.to_string_lossy())
                            })
                        })
                        .unwrap_or_default();
                    let _ = resolve.call1(&JsValue::NULL, &JsValue::from_str(&name));
                });
            })
        })
        .into_js_value(),
    );

    // How long a mouse click on the room description waits before it
    // toggles. A spec sets it long, so the wait cannot end while the steps
    // that must happen inside it run, however slow the runner.
    set_hook(
        "setDescriptionClickWaitMs",
        Closure::<dyn FnMut(u32)>::new(move |ms: u32| {
            crate::components::conversation::set_description_click_wait_ms(u64::from(ms));
        })
        .into_js_value(),
    );

    set_hook(
        "configEditsSubmitted",
        Closure::<dyn FnMut() -> u32>::new(move || CONFIG_EDITS_SUBMITTED.with(|n| n.get()))
            .into_js_value(),
    );

    set_hook(
        "holdConfigSigning",
        Closure::<dyn FnMut()>::new(move || {
            HELD_CONFIG_SIGNS.with(|held| {
                held.borrow_mut().get_or_insert_with(Vec::new);
            });
        })
        .into_js_value(),
    );

    // How many configuration signings are waiting at the hold. The edit queue
    // signs one at a time, so this is never above 1.
    set_hook(
        "heldConfigSignings",
        Closure::<dyn FnMut() -> u32>::new(move || {
            HELD_CONFIG_SIGNS.with(|held| held.borrow().as_ref().map_or(0, |v| v.len() as u32))
        })
        .into_js_value(),
    );

    // The next `n` configuration signings each have the configuration changed
    // by another device (see `remote_config_edit`) after the edit was prepared
    // and before it is signed; `bump_version` says whether that change moves the
    // version on, or changes the content at the same version.
    set_hook(
        "raceConfigSignings",
        Closure::<dyn FnMut(u32, bool)>::new(move |n: u32, bump_version: bool| {
            RACE_CONFIG_SIGNS.with(|c| c.set(n));
            RACE_BUMPS_VERSION.with(|b| b.set(bump_version));
        })
        .into_js_value(),
    );

    set_hook(
        "releaseConfigSigning",
        Closure::<dyn FnMut()>::new(move || {
            let senders = HELD_CONFIG_SIGNS.with(|held| held.borrow_mut().take());
            for tx in senders.into_iter().flatten() {
                let _ = tx.send(());
            }
        })
        .into_js_value(),
    );

    set_hook(
        "holdInviteSends",
        Closure::<dyn FnMut()>::new(move || {
            HELD_INVITE_SENDS.with(|held| {
                held.borrow_mut().get_or_insert_with(Vec::new);
            });
        })
        .into_js_value(),
    );

    set_hook(
        "releaseInviteSends",
        Closure::<dyn FnMut()>::new(move || {
            let senders = HELD_INVITE_SENDS.with(|held| held.borrow_mut().take());
            for tx in senders.into_iter().flatten() {
                let _ = tx.send(());
            }
        })
        .into_js_value(),
    );

    set_hook(
        "holdMessageSigning",
        Closure::<dyn FnMut()>::new(move || {
            HELD_MESSAGE_SIGNS.with(|held| {
                held.borrow_mut().get_or_insert_with(Vec::new);
            });
        })
        .into_js_value(),
    );

    // Release the `index`-th held signing request (0 = the first to arrive),
    // so a spec can make signatures arrive out of order. Signing stays held.
    // Returns how many requests are held, released ones included.
    set_hook(
        "releaseMessageSign",
        Closure::<dyn FnMut(u32) -> u32>::new(move |index: u32| {
            HELD_MESSAGE_SIGNS.with(|held| {
                let mut held = held.borrow_mut();
                let Some(senders) = held.as_mut() else {
                    return 0;
                };
                if let Some(tx) = senders.get_mut(index as usize).and_then(Option::take) {
                    let _ = tx.send(());
                }
                senders.len() as u32
            })
        })
        .into_js_value(),
    );

    set_hook(
        "releaseMessageSigning",
        Closure::<dyn FnMut()>::new(move || {
            let senders = HELD_MESSAGE_SIGNS.with(|held| held.borrow_mut().take());
            for tx in senders.into_iter().flatten().flatten() {
                let _ = tx.send(());
            }
        })
        .into_js_value(),
    );

    set_hook(
        "delegateRequestsSent",
        Closure::<dyn FnMut() -> u32>::new(move || DELEGATE_REQUESTS.with(|n| n.get()))
            .into_js_value(),
    );

    // A positive control for `delegateRequestsSent`: one real delegate request,
    // through the production send path. This build has no node, so it never
    // completes; the counter moves when it is queued.
    set_hook(
        "probeDelegateRequest",
        Closure::<dyn FnMut()>::new(move || {
            crate::util::safe_spawn_local(async move {
                use river_core::chat_delegate::{ChatDelegateKey, ChatDelegateRequestMsg};
                let _ = crate::components::app::chat_delegate::send_delegate_request(
                    ChatDelegateRequestMsg::GetRequest {
                        key: ChatDelegateKey::new(b"discover-probe".to_vec()),
                    },
                )
                .await;
            });
        })
        .into_js_value(),
    );

    // Everything in `ROOMS` as one string: the keys, order and current room,
    // and a hash of each room's serialised state. Equal before and after means
    // nothing in the rooms the user holds changed.
    set_hook(
        "roomsFingerprint",
        Closure::<dyn FnMut() -> String>::new(move || {
            use std::hash::{Hash, Hasher};
            let Ok(rooms) = ROOMS.try_read() else {
                return String::from("unreadable");
            };
            let mut keys: Vec<_> = rooms.map.keys().collect();
            keys.sort_by_key(|k| k.to_bytes());
            let mut out = format!(
                "{} rooms; current {:?}; order {:?}; removed {}",
                keys.len(),
                rooms.current_room_key,
                rooms.room_order,
                rooms.removed_rooms.len()
            );
            for k in keys {
                let mut bytes = Vec::new();
                let _ = ciborium::ser::into_writer(&rooms.map[k].room_state, &mut bytes);
                let mut h = std::collections::hash_map::DefaultHasher::new();
                bytes.hash(&mut h);
                out.push_str(&format!(
                    "; {} {} {:x}",
                    crate::public_room::owner_key_b58(k),
                    bytes.len(),
                    h.finish()
                ));
            }
            out
        })
        .into_js_value(),
    );

    // What the Discover index is served as, through the real session (pointer
    // record, index state, timers): "ready", "joinable", "hidden", "empty" (signed states
    // built by the real decode, verify and safe-search pipeline) or
    // "unavailable" (an index state that fails verification); anything else is
    // never answered ("Loading").
    set_hook(
        "setDiscoverFixture",
        Closure::<dyn FnMut(String)>::new(move |kind: String| {
            crate::discover_index::fixture::set_kind(&kind);
        })
        .into_js_value(),
    );

    set_hook(
        "messageSignsRecorded",
        Closure::<dyn FnMut() -> u32>::new(move || MESSAGE_SIGNS_RECORDED.with(|n| n.get()))
            .into_js_value(),
    );

    set_hook(
        "failNextMessageSign",
        Closure::<dyn FnMut()>::new(move || FAIL_NEXT_MESSAGE_SIGN.with(|f| f.set(true)))
            .into_js_value(),
    );

    set_hook(
        "setInvitePickerWatchdogMs",
        Closure::<dyn FnMut(u32)>::new(move |ms: u32| {
            crate::components::direct_messages::invite_via_dm_picker_modal::set_watchdog_ms_override(
                u64::from(ms),
            );
        })
        .into_js_value(),
    );

    // The migration journal answers as finished with nothing pending, so the
    // Import ID gate opens once the rooms count as loaded (freenet/river#1218).
    set_hook(
        "completeMigrationJournal",
        Closure::<dyn FnMut()>::new(move || {
            crate::components::app::freenet_api::migration_journal::complete_for_test();
        })
        .into_js_value(),
    );

    // Shorten the identity-import dialog's stall clock (freenet/river#1219),
    // after which "Loading your rooms" also offers Retry.
    set_hook(
        "setImportLoadStallMs",
        Closure::<dyn FnMut(u32)>::new(move |ms: u32| {
            crate::components::members::set_import_load_stall_ms_override(u64::from(ms));
        })
        .into_js_value(),
    );

    // Shorten the identity-import dialog's ceiling (freenet/river#1219), after
    // which it offers Retry whatever the load is doing.
    set_hook(
        "setImportLoadCeilingMs",
        Closure::<dyn FnMut(u32)>::new(move |ms: u32| {
            crate::components::members::set_import_load_ceiling_ms_override(u64::from(ms));
        })
        .into_js_value(),
    );

    // What a contended read anywhere in the app does: bump the shared re-render
    // tick, which re-runs every anchored memo and effect (freenet/river#1219:
    // the import dialog's stall clock must survive it).
    set_hook(
        "scheduleNudge",
        Closure::<dyn FnMut()>::new(crate::util::signal_guard::schedule_nudge).into_js_value(),
    );

    // The current room-load attempt; every load entry point (setup, reconnect,
    // Retry) begins a new one.
    set_hook(
        "loadAttempt",
        Closure::<dyn FnMut() -> u32>::new(
            crate::components::app::chat_delegate::current_load_attempt,
        )
        .into_js_value(),
    );

    set_hook(
        "showToast",
        Closure::<dyn FnMut(String, Option<String>)>::new(
            move |message: String, action_label: Option<String>| {
                let action = action_label.map(|label| {
                    crate::components::toast::ToastAction::new(label, || {
                        TOAST_ACTION_RUNS.with(|n| n.set(n.get() + 1));
                    })
                });
                crate::components::toast::show_toast(message, action);
            },
        )
        .into_js_value(),
    );

    set_hook(
        "takeToastActionRuns",
        Closure::<dyn FnMut() -> u32>::new(move || TOAST_ACTION_RUNS.with(|n| n.replace(0)))
            .into_js_value(),
    );

    // The update banner, without the generation watch: what a re-key shows.
    set_hook(
        "showUpdateNotice",
        Closure::<dyn FnMut(Option<String>)>::new(move |kind: Option<String>| {
            use crate::components::app::freenet_api::generation_watch::{Notice, UPDATE_NOTICE};
            let notice = match kind.as_deref() {
                None => None,
                Some("manual") => Some(Notice::Manual),
                Some("countdown") => Some(Notice::Countdown { secs: 600 }),
                Some(other) => wasm_bindgen::throw_str(&format!("unknown update notice {other:?}")),
            };
            crate::util::defer(move || *UPDATE_NOTICE.write() = notice);
        })
        .into_js_value(),
    );

    // The connection pill's status, through the same deferred, ordered
    // `set_sync_status` the synchronizer uses: "connected", "connecting",
    // "disconnected", "error" (a closed connection), or "error:<message>".
    set_hook(
        "setSyncStatus",
        Closure::<dyn FnMut(String)>::new(move |status: String| {
            use crate::components::app::freenet_api::error_report::{
                ErrorReport, LABEL_DISCONNECTED,
            };
            use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
            use crate::components::app::{set_sync_status, StatusOrigin};
            let status = match status.as_str() {
                "connected" => SynchronizerStatus::Connected,
                "connecting" => SynchronizerStatus::Connecting,
                "disconnected" => SynchronizerStatus::Disconnected,
                "error" => SynchronizerStatus::Error(ErrorReport::new(
                    LABEL_DISCONNECTED,
                    "Connection closed",
                    "WebSocket error: request error: {\"error\":\"connection closed\",\"source\":\"close\"}",
                )),
                other => match other.strip_prefix("error:") {
                    Some(message) => SynchronizerStatus::Error(ErrorReport::from_text(LABEL_DISCONNECTED, message)),
                    None => wasm_bindgen::throw_str(&format!("unknown sync status {other:?}")),
                },
            };
            set_sync_status(status, StatusOrigin::Test);
        })
        .into_js_value(),
    );

    // The node rejects the auth token of a new connection, as it does after a
    // restart.
    set_hook(
        "rejectAuthToken",
        Closure::<dyn FnMut()>::new(move || {
            use crate::components::app::freenet_api::connection_manager::{
                control, on_auth_rejected,
            };
            on_auth_rejected(control::get().begin_attempt(), "AUTH_TOKEN_INVALID");
        })
        .into_js_value(),
    );

    // A connection error report with a given label (one of the report
    // labels in `error_report.rs`), summary and detail.
    set_hook(
        "setSyncErrorReport",
        Closure::<dyn FnMut(String, String, String)>::new(
            move |label: String, summary: String, detail: String| {
                use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
                use crate::components::app::{set_sync_status, StatusOrigin};
                let report = ErrorReport::new(report_label(&label), summary, detail);
                set_sync_status(SynchronizerStatus::Error(report), StatusOrigin::Test);
            },
        )
        .into_js_value(),
    );

    // The current room as still subscribing with the sync pass having skipped
    // its unsent changes: the state a message posted before the subscription
    // is confirmed is in. The room's current state becomes the last synced
    // baseline, so every message posted afterwards is one that was not sent.
    set_hook(
        "holdRoomUpdates",
        Closure::<dyn FnMut(bool)>::new(move |errored: bool| {
            crate::util::defer(move || {
                let Some(key) = CURRENT_ROOM.peek().owner_key else {
                    return;
                };
                let Some(state) = ROOMS.peek().map.get(&key).map(|r| r.room_state.clone()) else {
                    return;
                };
                // An invited room: registered with no baseline, then its PUT
                // goes out carrying the current state (as the invite path
                // does), and a pass holds what is posted afterwards.
                SYNC_INFO.with_mut(|sync_info| {
                    sync_info.register_new_room(key);
                    sync_info.update_sync_status(&key, RoomSyncStatus::Subscribing);
                    crate::components::app::sync_info::invite_put_sent_in(sync_info, key, &state);
                    if errored {
                        sync_info.update_sync_status(
                            &key,
                            RoomSyncStatus::Error(ErrorReport::new(
                                report_label("Disconnected"),
                                "publish failed",
                                "test",
                            )),
                        );
                    }
                    sync_info.hold_update_for_test(&key);
                });
            });
        })
        .into_js_value(),
    );

    // The held changes go out, as `mark_room_subscribed` and the pass it
    // requests do: the room is subscribed and its current state is the last
    // synced one.
    set_hook(
        "releaseRoomUpdates",
        Closure::<dyn FnMut()>::new(|| {
            crate::util::defer(|| {
                let Some(key) = CURRENT_ROOM.peek().owner_key else {
                    return;
                };
                let Some(state) = ROOMS.peek().map.get(&key).map(|r| r.room_state.clone()) else {
                    return;
                };
                SYNC_INFO.with_mut(|sync_info| {
                    sync_info.mark_subscribed(&key);
                    sync_info.state_updated(&key, state);
                });
            });
        })
        .into_js_value(),
    );

    set_hook(
        "showRoomInitialSync",
        Closure::<dyn FnMut()>::new(|| {
            crate::util::defer(|| set_initial_sync_status(RoomSyncStatus::Subscribing));
        })
        .into_js_value(),
    );

    // The current room as a placeholder still awaiting its initial sync (its
    // configuration no longer verifies) whose sync ended in this error: the
    // room banner and the rail's error marker. With `fail_banner_read`, the
    // banner's first read of the error fails, as a contended
    // `SYNC_INFO.try_read()` does. Armed in the same deferred action that
    // delivers the error, so it is the render that brings the error whose
    // read fails, and no other.
    set_hook(
        "showRoomSyncError",
        Closure::<dyn FnMut(String, String, String, bool)>::new(
            move |label: String, summary: String, detail: String, fail_banner_read: bool| {
                let label = report_label(&label);
                crate::util::defer(move || {
                    if fail_banner_read {
                        FAIL_NEXT_BANNER_READ.with(|f| f.set(true));
                    }
                    let report = ErrorReport::new(label, summary, detail);
                    set_initial_sync_status(RoomSyncStatus::Error(report));
                });
            },
        )
        .into_js_value(),
    );

    set_hook(
        "takeBannerReadFailures",
        Closure::<dyn FnMut() -> u32>::new(move || BANNER_READ_FAILURES.with(|n| n.replace(0)))
            .into_js_value(),
    );

    // The automatic generation reload's busy check, the production predicate.
    // Resolved from inside `defer`: it reads global signals, which need the
    // Dioxus runtime a raw JS call does not have.
    set_hook(
        "userIsBusy",
        Closure::<dyn FnMut() -> js_sys::Promise>::new(move || {
            js_sys::Promise::new(&mut |resolve, _reject| {
                crate::util::defer(move || {
                    let busy = crate::components::app::freenet_api::generation_watch::user_is_busy_for_test();
                    let _ = resolve.call1(&JsValue::NULL, &JsValue::from_bool(busy));
                });
            })
        })
        .into_js_value(),
    );
    let _ = js_sys::Reflect::set(&window, &JsValue::from_str("__riverTest"), &hooks);
}

thread_local! {
    /// The owner's key and self's membership in the room `makeSelfPlainMember`
    /// set up, for `setSelfStanding`.
    static PLAIN_MEMBER: std::cell::RefCell<Option<(SigningKey, AuthorizedMember)>> =
        const { std::cell::RefCell::new(None) };
    /// The identity `setRoomIdentityAvailable(false)` took away.
    static HIDDEN_IDENTITY: std::cell::RefCell<Option<(Option<SigningKey>, Option<VerifyingKey>)>> =
        const { std::cell::RefCell::new(None) };
}

/// `makeSelfPlainMember`: self (the owner) invites a new identity, which
/// becomes self in `room`. Call it only from inside a `defer` closure.
fn make_self_plain_member(room: &mut RoomData, room_key: &VerifyingKey) {
    let Some(owner_sk) = room
        .signing_key()
        .filter(|sk| sk.verifying_key() == *room_key)
        .cloned()
    else {
        web_sys::console::error_1(
            &"__riverTest.makeSelfPlainMember: self must own the room".into(),
        );
        return;
    };
    let member_sk = SigningKey::from_bytes(&[0x7d; 32]);
    let member_vk = member_sk.verifying_key();
    let owner_id = MemberId::from(room_key);
    let member = AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk,
        },
        &owner_sk,
    );
    let info = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: MemberId::from(&member_vk),
            version: 0,
            preferred_nickname: SealedBytes::public(b"Plain Member".to_vec()),
            deputies: Vec::new(),
            kem_public_key: river_core::pq_kem::published_kem_public_key(&member_sk),
        },
        &member_sk,
    );
    room.room_state.members.members.push(member.clone());
    room.room_state.member_info.member_info.push(info.clone());
    room.self_sk = Some(member_sk);
    room.self_vk = Some(member_vk);
    room.self_authorized_member = Some(member.clone());
    room.invite_chain = Vec::new();
    room.self_member_info = Some(info);
    PLAIN_MEMBER.with(|p| *p.borrow_mut() = Some((owner_sk, member)));
}

/// `setSelfStanding`. Call it only from inside a `defer` closure.
fn set_self_standing(room: &mut RoomData, room_key: &VerifyingKey, standing: &str) {
    use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
    let Some((owner_sk, member)) = PLAIN_MEMBER.with(|p| p.borrow().clone()) else {
        web_sys::console::error_1(
            &"__riverTest.setSelfStanding: call makeSelfPlainMember first".into(),
        );
        return;
    };
    let owner_id = MemberId::from(room_key);
    let self_id = member.member.id();
    let members = &mut room.room_state.members.members;
    match standing {
        "member" => {
            room.room_state
                .bans
                .0
                .retain(|b| b.ban.banned_user != self_id);
            if !members.iter().any(|m| m.member.id() == self_id) {
                members.push(member.clone());
            }
            room.self_authorized_member = Some(member);
        }
        "banned" => {
            room.room_state.bans.0.push(AuthorizedUserBan::new(
                UserBan {
                    owner_member_id: owner_id,
                    banned_at: crate::util::get_current_system_time().into(),
                    banned_user: self_id,
                },
                owner_id,
                &owner_sk,
            ));
        }
        _ => {
            members.retain(|m| m.member.id() != self_id);
            room.self_authorized_member = None;
        }
    }
}

/// Model an imported placeholder until it receives a valid signed configuration.
/// Caller runs inside `defer`; release ROOMS before notifying SYNC_INFO readers.
fn set_initial_sync_status(status: RoomSyncStatus) {
    let mut found = None;
    with_current_room_mut(|room, key| {
        room.room_state.configuration.signature = ed25519_dalek::Signature::from_bytes(&[0; 64]);
        found = Some(*key);
    });
    let Some(key) = found else {
        return;
    };
    SYNC_INFO.with_mut(|sync_info| {
        sync_info.register_new_room(key);
        sync_info.update_sync_status(&key, status);
    });
}

/// The report label named `label`; anything else throws.
fn report_label(label: &str) -> &'static str {
    use crate::components::app::freenet_api::error_report::*;
    [
        LABEL_DISCONNECTED,
        LABEL_INVALID_OPERATION,
        LABEL_UNEXPECTED_MESSAGE,
        LABEL_REFRESHING,
        LABEL_ROOM_NOT_FOUND,
        LABEL_ROOM_FULL,
    ]
    .into_iter()
    .find(|known| *known == label)
    .unwrap_or_else(|| wasm_bindgen::throw_str(&format!("unknown report label {label:?}")))
}

/// Where a delivered message lands in the room's message list.
#[derive(Clone, Copy)]
enum Delivery {
    /// At the end, as an ordinary arrival does.
    Append,
    /// One position from the end — the mid-list insert that grows the history
    /// WITHOUT remounting its last row, which is the case the old
    /// `onmounted`-on-the-last-message scroll trigger could not see.
    BeforeLast,
}

// Drives the append-author alternation, across single and batched deliveries.
thread_local! {
    static APPEND_SEQ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Fixed identities, so a delivered message never merges into the group above
/// it by accident: grouping needs the same author within 5 minutes, and
/// `BeforeLast` in particular has to leave the last group's key (its first
/// message's id) untouched or the row remounts and the test proves nothing.
///
/// APPENDED arrivals ALTERNATE between two identities per message, so a burst
/// of N arrivals is N display items rather than folding into one group — a
/// six-arrival follow loop that renders as a single item exercises the
/// windowing's grow/trim interleave zero times (#505).
fn test_author(delivery: Delivery) -> (SigningKey, &'static str) {
    match delivery {
        Delivery::Append => {
            let seq = APPEND_SEQ.with(|s| s.replace(s.get() + 1));
            if seq % 2 == 0 {
                (SigningKey::from_bytes(&[0x5A; 32]), "Test Sender A")
            } else {
                (SigningKey::from_bytes(&[0x6A; 32]), "Test Sender B")
            }
        }
        Delivery::BeforeLast => (SigningKey::from_bytes(&[0x7B; 32]), "Test Sender Insert"),
    }
}

/// Admit `member_vk` to `room` as a member invited by self, so its messages
/// survive `MessagesV1::apply_delta`, which keeps only messages signed by a
/// member or the owner. The invitation chain is test identity -> self ->
/// owner. Skipped where self cannot vouch: an observer is not a member, and
/// such a room has no composer, so no local `apply_delta` runs there anyway.
fn admit_test_member(room: &mut RoomData, room_key: &VerifyingKey, member_vk: VerifyingKey) {
    let owner_id = MemberId::from(room_key);
    let members = &room.room_state.members.members;
    if member_vk == *room_key || members.iter().any(|m| m.member.member_vk == member_vk) {
        return;
    }
    let Some(self_sk) = room.signing_key().cloned() else {
        return;
    };
    let self_vk = self_sk.verifying_key();
    if self_vk != *room_key && !members.iter().any(|m| m.member.member_vk == self_vk) {
        return;
    }
    room.room_state.members.members.push(AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: MemberId::from(&self_vk),
            member_vk,
        },
        &self_sk,
    ));
}

/// Admit `sk`'s identity (see `admit_test_member`) and register its nickname
/// the first time it speaks, so it renders like any other member rather than
/// as "Unknown".
fn admit_with_nickname(
    room: &mut RoomData,
    room_key: &VerifyingKey,
    sk: &SigningKey,
    nickname: &str,
) {
    let id = MemberId::from(&sk.verifying_key());
    admit_test_member(room, room_key, sk.verifying_key());
    if !room
        .room_state
        .member_info
        .member_info
        .iter()
        .any(|entry| entry.member_info.member_id == id)
    {
        room.room_state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: id,
                    version: 0,
                    preferred_nickname: SealedBytes::public(nickname.as_bytes().to_vec()),
                    deputies: Vec::new(),
                    // Published, as a real client does, so a DM to the
                    // test member can be sealed.
                    kem_public_key: Some(river_core::pq_kem::member_kem_public(sk).to_bytes()),
                },
                sk,
            ));
    }
}

/// Insert `text` into `room` where `delivery` says, as that delivery's test
/// identity.
fn push_test_message(
    room: &mut RoomData,
    room_key: &VerifyingKey,
    text: String,
    delivery: Delivery,
) {
    push_test_body(room, room_key, RoomMessageBody::public(text), delivery);
}

/// Insert `content` into `room` where `delivery` says, as that delivery's
/// test identity.
fn push_test_body(
    room: &mut RoomData,
    room_key: &VerifyingKey,
    content: RoomMessageBody,
    delivery: Delivery,
) {
    let (sk, nickname) = test_author(delivery);
    admit_with_nickname(room, room_key, &sk, nickname);
    let message = signed_message(
        room_key,
        &sk,
        content,
        crate::util::get_current_system_time(),
    );

    let messages = &mut room.room_state.recent_messages.messages;
    let at = match delivery {
        Delivery::Append => messages.len(),
        // Before the last RENDERED message: the example rooms end with
        // reaction action messages, which render no row.
        Delivery::BeforeLast => messages
            .iter()
            .rposition(|m| !m.message.content.is_action())
            .unwrap_or(0),
    };
    messages.insert(at, message);
}

/// `content` from `sk`, stamped `time`, signed for `room_key`'s room.
fn signed_message(
    room_key: &VerifyingKey,
    sk: &SigningKey,
    content: RoomMessageBody,
    time: std::time::SystemTime,
) -> AuthorizedMessageV1 {
    AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: MemberId::from(room_key),
            author: MemberId::from(&sk.verifying_key()),
            content,
            time: time.into(),
        },
        sk,
    )
}

/// One message `deliverTimedMessages` delivers: its text, the sender's
/// clock and when this client first saw it, in ms since the epoch.
struct TimedMessage {
    text: String,
    sent_ms: i64,
    received_ms: i64,
}

/// `deliverTimedMessages`' two fixed identities; throws for any other index.
fn timed_author(index: u32) -> (SigningKey, &'static str) {
    match index {
        0 => (SigningKey::from_bytes(&[0x3C; 32]), "Timed Sender A"),
        1 => (SigningKey::from_bytes(&[0x4C; 32]), "Timed Sender B"),
        _ => wasm_bindgen::throw_str(&format!("deliverTimedMessages: no author {index}")),
    }
}

/// Append `messages` from `sk` to the current room, with their arrival times,
/// in one `RECEIVE_TIMES` write and one `ROOMS` mutation. Call it only from
/// inside a `defer` closure.
fn deliver_timed(sk: &SigningKey, nickname: &str, messages: Vec<TimedMessage>) {
    let Some(room_key) = CURRENT_ROOM.peek().owner_key else {
        return;
    };
    let signed: Vec<(AuthorizedMessageV1, i64)> = messages
        .into_iter()
        .map(|message| {
            let time = std::time::UNIX_EPOCH
                + std::time::Duration::from_millis(message.sent_ms.max(0) as u64);
            let content = RoomMessageBody::public(message.text);
            (
                signed_message(&room_key, sk, content, time),
                message.received_ms,
            )
        })
        .collect();
    crate::components::app::receive_times::RECEIVE_TIMES.with_mut(|times| {
        for (message, received_ms) in &signed {
            times.insert(message.id().0 .0, *received_ms as f64);
        }
    });
    with_current_room_mut(|room, room_key| {
        admit_with_nickname(room, room_key, sk, nickname);
        room.room_state
            .recent_messages
            .messages
            .extend(signed.into_iter().map(|(message, _)| message));
        prune_to_cap(&mut room.room_state);
    });
}

/// What a real arrival does once the room is at `max_recent_messages`: drop
/// the oldest of its kind (join events have a window of their own). Mirrors the
/// room's `post_apply_cleanup` message caps (common/src/room_state.rs).
/// Without this, the hooks grow the message list unboundedly and the at-cap
/// index-shift path (#505) is unreachable from the browser suite.
fn prune_to_cap(state: &mut river_core::room_state::ChatRoomStateV1) {
    let max = state.configuration.configuration.max_recent_messages;
    let non_events = state.recent_messages.non_event_count();
    let messages = &mut state.recent_messages.messages;
    let mut extra = non_events.saturating_sub(max);
    let mut extra_events = (messages.len() - non_events)
        .saturating_sub(river_core::room_state::message::max_recent_events(max));
    messages.retain(|m| {
        let extra = if m.message.content.is_event() {
            &mut extra_events
        } else {
            &mut extra
        };
        let keep = *extra == 0;
        *extra = extra.saturating_sub(1);
        keep
    });
}

/// Run `f` on the current room in ONE `ROOMS` mutation. It writes `ROOMS`, so
/// call it only from inside a `defer` closure.
fn with_current_room_mut(f: impl FnOnce(&mut RoomData, &VerifyingKey)) {
    let Some(room_key) = CURRENT_ROOM.peek().owner_key else {
        return;
    };
    ROOMS.with_mut(|rooms| {
        if let Some(room) = rooms.map.get_mut(&room_key) {
            f(room, &room_key);
        }
    });
}

/// Drop the current room's messages whose public text contains `needle`.
fn remove_messages(needle: &str) {
    with_current_room_mut(|room, _| {
        room.room_state.recent_messages.messages.retain(|m| {
            !m.message
                .content
                .as_public_string()
                .is_some_and(|text| text.contains(needle))
        });
    });
}

/// One reaction per emoji on the current room's newest message, in ONE mutation,
/// all held by Test Sender Insert. A send drops the example data's reactions, so a
/// spec that needs a row's chips to fill the line sets them here.
fn add_reactions_to_newest(emojis: Vec<String>) {
    with_current_room_mut(|room, room_key| {
        let Some(newest) = room
            .room_state
            .recent_messages
            .messages
            .iter()
            .rev()
            .find(|m| !m.message.content.is_action())
            .map(|m| m.id())
        else {
            web_sys::console::error_1(&"__riverTest.addReactionsToNewest: no messages".into());
            return;
        };
        let (sk, nickname) = test_author(Delivery::BeforeLast);
        admit_with_nickname(room, room_key, &sk, nickname);
        let reactor = MemberId::from(&sk.verifying_key());
        // One member holding several reactions breaks the one-per-member rule
        // on purpose: only the chips' geometry matters here.
        let reactions = room
            .room_state
            .recent_messages
            .actions_state
            .reactions
            .entry(newest)
            .or_default();
        for emoji in emojis {
            reactions.insert(emoji, vec![reactor]);
        }
    });
}

fn member_reacts_to_newest(emoji: String) {
    with_current_room_mut(|room, room_key| {
        let Some(target) = room
            .room_state
            .recent_messages
            .messages
            .iter()
            .rev()
            .find(|m| !m.message.content.is_action() && !m.message.content.is_event())
            .map(|m| m.id())
        else {
            web_sys::console::error_1(&"__riverTest.memberReactsToNewest: no messages".into());
            return;
        };
        push_test_body(
            room,
            room_key,
            RoomMessageBody::reaction(target, emoji),
            Delivery::Append,
        );
        room.room_state.recent_messages.rebuild_actions_state();
    });
}

/// Deliver every message to the current room in ONE `ROOMS` mutation, so one
/// re-render, as a network delta does.
fn deliver(messages: impl IntoIterator<Item = (String, Delivery)>) {
    with_current_room_mut(|room, room_key| {
        for (text, delivery) in messages {
            push_test_message(room, room_key, text, delivery);
        }
        prune_to_cap(&mut room.room_state);
    });
}

/// A fixed test identity on the other side of a DM thread.
struct DmPeer {
    seed: [u8; 32],
    /// What the specs open the thread by, so no nickname may contain another.
    nickname: &'static str,
    /// Prefix of the DMs `append_dm_history` seeds, "<prefix> NN".
    history_label: &'static str,
}

/// The DM hooks' test peers, by index: a spec that needs a second thread in the
/// same room uses peer 1.
const DM_PEERS: [DmPeer; 2] = [
    DmPeer {
        seed: [0x9D; 32],
        nickname: "DM Test Peer",
        history_label: "dm history",
    },
    DmPeer {
        seed: [0xAE; 32],
        nickname: "Other DM Peer",
        history_label: "other dm history",
    },
];

/// The test peer at `index`; throws to the caller for any other index.
fn dm_peer(index: u32) -> &'static DmPeer {
    DM_PEERS.get(index as usize).unwrap_or_else(|| {
        wasm_bindgen::throw_str(&format!(
            "__riverTest DM hooks: no test peer {index} (there are {})",
            DM_PEERS.len()
        ))
    })
}

/// `count` DMs from `peer` labelled "<history_label> NN", a minute apart and
/// all in the past, in ONE mutation (see `appendDmsForPeer`).
fn append_dm_history(peer: &DmPeer, count: u32) {
    deliver_dms(
        peer,
        (0..count)
            .map(|i| format!("{} {i:02}", peer.history_label))
            .collect(),
        DmStamp::History,
    )
}

/// How a DM delivery is timestamped.
#[derive(Clone, Copy)]
enum DmStamp {
    /// A minute apart, the last one a minute ago.
    History,
    /// The second half between local midnight and now (a minute apart when
    /// there is room, closer just after midnight), the first half the same
    /// times a day earlier: today and yesterday at any time of day.
    TwoDays,
    /// Now, or one second after the thread's newest DM if that is later, so
    /// the delivery sorts last even within one second of the previous one
    /// (the thread orders same-second DMs by signature).
    Newest,
}

/// The `i`th of `count` `DmStamp::TwoDays` timestamps: the second half's
/// slots fall between local midnight and `now`, and the first half reuses
/// the same slots a day earlier, so the thread spans exactly yesterday and
/// today whatever the time (a spec stamped "now less a few minutes" failed
/// just after midnight).
fn two_day_stamp(i: u64, count: u64, now: u64) -> u64 {
    let midnight = {
        let d = js_sys::Date::new_0();
        d.set_hours(0);
        d.set_minutes(0);
        d.set_seconds(0);
        d.set_milliseconds(0);
        (d.get_time() / 1000.0) as u64
    };
    let half = count / 2;
    let today = count - half;
    let slot = if i < half { i } else { i - half };
    let spacing = (now.saturating_sub(midnight) / (today + 1)).min(60);
    let at = now.saturating_sub((today - slot) * spacing);
    if i < half {
        // The same wall-clock time on the previous calendar day: the day
        // after a DST change, yesterday was not 86,400 s (nor midnight plus
        // today's offset) long.
        let d = js_sys::Date::new(&JsValue::from_f64(at as f64 * 1000.0));
        d.set_date(d.get_date() - 1);
        (d.get_time() / 1000.0) as u64
    } else {
        at
    }
}

/// Deliver `texts` from `peer` to self in the current room, in ONE `ROOMS`
/// mutation, through the DM field's `apply_delta`: it checks each signature
/// and both memberships, and keeps the stored order and caps.
fn deliver_dms(peer: &DmPeer, texts: Vec<String>, stamp: DmStamp) {
    with_current_room_mut(|room, room_key| {
        let room_key = *room_key;
        let Some(self_sk) = room.signing_key().cloned() else {
            web_sys::console::error_1(&"__riverTest DM hooks: self holds no key here".into());
            return;
        };
        let self_vk = self_sk.verifying_key();
        let self_kem_key = river_core::pq_kem::member_kem_public(&self_sk).to_bytes();
        let peer_sk = SigningKey::from_bytes(&peer.seed);
        admit_with_nickname(room, &room_key, &peer_sk, peer.nickname);

        let self_id = MemberId::from(&self_vk);
        let peer_id = MemberId::from(&peer_sk.verifying_key());
        let now = crate::util::get_current_system_time()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let count = texts.len() as u64;
        let (first, step) = match stamp {
            DmStamp::History | DmStamp::TwoDays => (now.saturating_sub(count * 60), 60),
            DmStamp::Newest => (
                room.room_state
                    .direct_messages
                    .messages
                    .iter()
                    .filter(|m| {
                        let (s, r) = (m.message.sender, m.message.recipient);
                        (s == self_id && r == peer_id) || (s == peer_id && r == self_id)
                    })
                    .map(|m| m.message.timestamp + 1)
                    .fold(now, u64::max),
                1,
            ),
        };
        let new_messages: Vec<_> = texts
            .into_iter()
            .zip(0..)
            .filter_map(|(text, i)| {
                let ts = match stamp {
                    DmStamp::TwoDays => two_day_stamp(i, count, now),
                    _ => first + i * step,
                };
                compose_direct_message(
                    &peer_sk,
                    &self_vk,
                    Some(&self_kem_key),
                    &room_key,
                    ts,
                    now,
                    text.as_bytes(),
                )
                .inspect_err(|e| {
                    web_sys::console::error_1(&format!("__riverTest DM compose: {e}").into())
                })
                .ok()
            })
            .collect();
        let expected = new_messages.len();
        let delta = Some(DirectMessagesDelta {
            new_messages,
            advanced_purges: vec![],
        });
        let parent = room.room_state.clone();
        let params = ChatRoomParametersV1 { owner: room_key };
        let held_before = room.room_state.direct_messages.messages.len();
        if let Err(e) = room
            .room_state
            .direct_messages
            .apply_delta(&parent, &params, &delta)
        {
            web_sys::console::error_1(&format!("__riverTest DM apply: {e}").into());
        } else if room.room_state.direct_messages.messages.len() != held_before + expected {
            web_sys::console::error_1(&"__riverTest DM apply dropped a delivery".into());
        }
    });
}
