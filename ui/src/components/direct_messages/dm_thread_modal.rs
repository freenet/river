//! Per-pair DM thread modal: decrypts inbound DMs, composes outbound ones,
//! and offers a "Delete their messages" button that produces a fresh
//! `AuthorizedRecipientPurges` envelope tombstoning every inbound DM in the
//! current view.
//!
//! The header used to carry a "Hide" button alongside the close ✕; that was
//! moved to the per-row rollover ✕ in [`crate::components::room_list::dm_rail_section`]
//! after #266 reported it was visually ambiguous with the close button.
//! "Delete their messages" now goes through a confirmation modal before
//! firing the destructive `purge_thread` flow.

use crate::components::app::chat_delegate::{save_outbound_dm_now, unhide_dm_thread};
use crate::components::app::{mark_needs_sync, ROOMS};
use crate::components::direct_messages::{
    lookup_outbound_plaintext, open_invite_via_dm_picker, parse_outbound_invite_summary, DM_DRAFT,
    OPEN_DM_THREAD, OUTBOUND_DMS,
};
use crate::components::icons::{line_icon, SEND_ICON_PATH};
use crate::components::members::Invitation;
use crate::components::room_list::receive_invitation_modal::present_invitation;
use crate::components::scroll_to_latest::{is_arrival, LatestButton};
#[cfg(target_arch = "wasm32")]
use crate::components::scroll_to_latest::{
    observe_newest, scroll_to_end, HistoryDom, SentinelObserver,
};
use crate::room_data::SendMessageError;
use dioxus::logger::tracing::{error, info, warn};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_scaffold::ComposableState;
use river_core::room_state::direct_messages::{
    advance_recipient_purges, compose_direct_message, open_direct_message_in, DirectMessagesDelta,
    PurgeToken, MAX_DM_CIPHERTEXT_BYTES,
};
use river_core::room_state::dm_body::{decode_body, DirectMessageBody, InvitePayload};
use river_core::room_state::member::MemberId;
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1Delta};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Body cap (in bytes) that keeps the envelope under `MAX_DM_CIPHERTEXT_BYTES`:
/// the v2 envelope's overhead (`river_core::pq_dm::DM_V2_OVERHEAD_BYTES`)
/// plus 64 bytes for the body's CBOR framing.
const DM_BODY_BYTE_CAP: usize =
    MAX_DM_CIPHERTEXT_BYTES - river_core::pq_dm::DM_V2_OVERHEAD_BYTES - 64;

/// The thread's scroll container and newest-DM sentinel.
#[cfg(target_arch = "wasm32")]
const DM_HISTORY: HistoryDom = HistoryDom {
    container_id: "dm-scroll-container",
    sentinel_id: "dm-bottom-sentinel",
    under_dm_thread: false,
};

/// Own DMs sent this session, counted per thread `(room, peer)`. A thread's
/// render reads its own count via `.peek()` (non-reactive) to tell "user sent
/// a message here" (go to the end once) from "peer sent a message" (followed
/// only for a reader at the end, see `HistoryDom::arrival_follows`; otherwise
/// the Latest control offers it). Per thread, so a send completing in another
/// thread never moves the open one; a map rather than the last send's thread,
/// so two sends in one render window cannot hide each other. Wrap-around is
/// fine: the render compares for inequality with the value it last saw.
///
/// Lives at module scope so the invite picker's send can count too.
///
/// No `.read()` (reactive) subscription: the count always moves in the same
/// defer block as the `ROOMS` write that adds the sent DM to that thread, so
/// the thread's memo of `ROOMS` re-renders it. A future writer that counts a
/// send WITHOUT also adding a DM to the thread must add its own re-render
/// trigger, or the jump waits for the thread's next change.
static OUTBOUND_SENDS: GlobalSignal<HashMap<(VerifyingKey, MemberId), u64>> =
    Global::new(HashMap::new);

/// Record that an own DM to `peer` in `room` just landed, so that thread, if
/// open, scrolls to it. Called by the composer and by `send_structured_dm`
/// (the invite picker's path), each inside the `defer` block that adds the DM,
/// so the write is taken directly, under one guard with no read beside it.
pub(super) fn note_outbound_send(room: VerifyingKey, peer: MemberId) {
    let mut sends = OUTBOUND_SENDS.write();
    let count = sends.entry((room, peer)).or_insert(0);
    *count = count.wrapping_add(1);
}

/// Own DMs sent to `peer` in `room` this session (see `OUTBOUND_SENDS`).
fn outbound_sends(room: VerifyingKey, peer: MemberId) -> u64 {
    OUTBOUND_SENDS
        .peek()
        .get(&(room, peer))
        .copied()
        .unwrap_or(0)
}

/// Result of applying an outbound DM to the local `ROOMS` state. The
/// `send` closure uses this to map back to a user-facing error after the
/// write-lock drops.
enum ApplyOutcome {
    Applied,
    /// Room was unloaded between compose and apply.
    RoomGone,
    DeltaFailed,
    /// `apply_delta` returned Ok but the DM did not actually land in
    /// `direct_messages.messages` — the contract silently dropped it
    /// (typically: sender or recipient is not in members and no rejoin
    /// bundle was supplied). Codex P2 defence-in-depth (PR #269 review).
    SilentDrop,
}

#[component]
pub fn DmThreadModal() -> Element {
    let active = *OPEN_DM_THREAD.read();
    let Some((room, peer)) = active else {
        return rsx! {};
    };

    // Keyed on the thread, so opening another one while this is open mounts a
    // fresh body: its hooks (the read rule's witness, the draft, the opening
    // jump) are each for one thread.
    rsx! {
        DmThreadModalBody { key: "{room:?}-{peer:?}", room, peer }
    }
}

#[component]
fn DmThreadModalBody(room: VerifyingKey, peer: MemberId) -> Element {
    let mut draft = use_signal(String::new);
    let mut send_error: Signal<Option<String>> = use_signal(|| None);

    // Drain any DM_DRAFT seeded by the invite-via-DM picker (#252) once
    // it matches this (room, peer). If the user has ALREADY typed
    // something into the composer (e.g. picker invoked over an open
    // thread), append the invite below the existing draft separated by
    // blank lines — never silently overwrite (Code-first / Skeptical
    // found that the previous version clobbered the user's text).
    //
    // CRITICAL: the DM_DRAFT clear MUST be synchronous, BEFORE we
    // mutate `draft`. Two prior bugs (issue #267 — Ivvor's "tab locks
    // up at Generating…" report on 2026-05-17) both stemmed from
    // deferring the clear:
    //
    // 1. The effect subscribes to DM_DRAFT. If the clear runs in a
    //    `defer()` (setTimeout(0) → macrotask), Dioxus's re-render
    //    triggered by `draft.set()` (microtask) sees the still-Some
    //    DM_DRAFT, re-fires the effect, appends `body` again, and
    //    loops forever — the project rule "Never defer signal
    //    clears in `use_effect`" exists for exactly this case
    //    (AGENTS.md "Dioxus WASM Signal Safety Rules").
    // 2. `draft.read()` here also subscribes the effect to the local
    //    `draft` signal; once we set it, the re-fire is guaranteed.
    //    Using `.peek()` makes the read non-reactive, which is the
    //    correct semantics regardless: we only ever want to merge
    //    once per DM_DRAFT arrival.
    use_effect(move || {
        // freenet/river#559: anchor before the fallible try_read below —
        // `room`/`peer` are plain captured props (not signals) and `draft`
        // is read via `peek()` further down (deliberately non-reactive), so
        // DM_DRAFT is this effect's ONLY subscription. A contended pass would
        // otherwise leave it with zero subscriptions and it would never
        // re-fire, permanently breaking the invite-via-DM draft merge for
        // this thread.
        crate::util::signal_guard::anchor();
        let pending = {
            match DM_DRAFT.try_read() {
                Ok(opt) => opt.clone().filter(|(r, p, _)| *r == room && *p == peer),
                Err(_) => {
                    crate::util::signal_guard::schedule_nudge();
                    None
                }
            }
        };
        if let Some((_, _, body)) = pending {
            // Clear DM_DRAFT SYNCHRONOUSLY before any further state
            // mutation. The write itself doesn't re-fire the effect
            // because Dioxus dedups same-tick subscriber notifications,
            // and the synchronous clear ensures any deferred re-fire
            // sees `None` and exits cleanly.
            *DM_DRAFT.write() = None;
            // `peek()` (not `read()`) — never subscribe the effect to
            // its own writes.
            let existing = draft.peek().clone();
            let merged = merge_invite_into_draft(&existing, &body);
            draft.set(merged);
        }
    });

    // The thread as plain Strings, so the render holds no ROOMS borrow. The
    // body is keyed by thread, so `last_view` is this thread's last good view
    // (see `next_view`).
    let last_view = use_hook(|| Rc::new(std::cell::RefCell::new(None::<ViewData>)));
    let view = use_memo({
        let last_view = last_view.clone();
        move || {
            // Before the fallible reads: a contended pass subscribes to nothing
            // else (freenet/river#555).
            crate::util::signal_guard::anchor();
            let Ok(rooms) = ROOMS.try_read() else {
                crate::util::signal_guard::schedule_nudge();
                return next_view(&mut last_view.borrow_mut(), RoomRead::Contended);
            };
            let Some(room_data) = rooms.map.get(&room) else {
                return next_view(&mut last_view.borrow_mut(), RoomRead::Gone);
            };

            // INBOUND bodies are ECIES-sealed to us, so reading them needs the
            // private key — but its absence must not blank the thread. Outbound
            // rows come from the plaintext cache, and an unreadable inbound
            // body degrades to the same placeholder a decrypt failure already
            // renders. `None` here only costs the bodies.
            let self_sk = room_data.signing_key().cloned();
            // Direction (inbound vs outbound) is decided against the local
            // member id, and the id survives without the private key
            // (`self_verifying_key` falls back to the persisted `self_vk`).
            // With NO identity at all, direction is undecidable: every DM here
            // involves `peer`, and picking a default would render some other
            // member's message as one the user sent. Constraint: never
            // mislabel. So the message loop is skipped entirely and the thread
            // renders with no rows (the peer's name, membership state and the
            // composer's own key check are unaffected) rather than wrong.
            //
            // That "no rows" state is NOT the same as an empty thread, and
            // `identity_known` below carries the difference to the render: the
            // empty-state copy must not claim a thread with real history is
            // empty.
            let self_id: Option<MemberId> = room_data.self_member_id();
            let owner_id = MemberId::from(&room);

            // Nickname / membership lookup.
            let nicknames = room_data
                .room_state
                .member_info
                .member_info
                .iter()
                .map(|info| {
                    (
                        info.member_info.member_id,
                        crate::util::display_name::display_nickname(
                            &info.member_info.preferred_nickname,
                            &room_data.secrets,
                        ),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>();

            let peer_nickname = nicknames
                .get(&peer)
                .cloned()
                .unwrap_or_else(|| short_member_id(&peer));

            // Peer must still be a member for sends to be accepted; surface
            // that constraint to the user up front.
            let peer_still_member = peer == owner_id
                || room_data
                    .room_state
                    .members
                    .members
                    .iter()
                    .any(|m| m.member.id() == peer);

            // Snapshot the outbound-DM cache once so each rendered
            // outbound row does an O(1) HashMap lookup instead of
            // re-acquiring the signal guard per message. Reading via
            // `try_read` here registers the memo's subscription to
            // [`OUTBOUND_DMS`], so a successful save_outbound_dm_now write
            // also re-runs this memo and the row flips from
            // placeholder to plaintext (see AGENTS.md "Dioxus WASM
            // Signal Safety": the subscription is registered ONLY on
            // the success path).
            // Second fallible read in this memo, so it needs its own nudge: the
            // anchor above keeps the memo alive, but a contended OUTBOUND_DMS
            // read still drops THAT subscription, and without a retry the row
            // stays on the placeholder until some other subscribed signal moves.
            let outbound_cache = match OUTBOUND_DMS.try_read() {
                Ok(g) => Some(g.clone()),
                Err(_) => {
                    crate::util::signal_guard::schedule_nudge();
                    None
                }
            };

            let mut latest_inbound_ts: u64 = 0;
            let mut rendered: Vec<RenderedDm> = Vec::new();
            for msg in &room_data.room_state.direct_messages.messages {
                // Both `false` when `self_id` is `None`, so `between_us` below
                // is false for every message and the thread renders empty —
                // the "never mislabel" degradation described above, with no
                // special case needed here.
                let is_self_sender = Some(msg.message.sender) == self_id;
                let is_self_recipient = Some(msg.message.recipient) == self_id;
                let between_us = (is_self_sender && msg.message.recipient == peer)
                    || (is_self_recipient && msg.message.sender == peer);
                if !between_us {
                    continue;
                }

                if is_self_recipient {
                    latest_inbound_ts = latest_inbound_ts.max(msg.message.timestamp);
                }

                let (body, kind) = if is_self_recipient {
                    // `None` = no private key held locally, so the ECIES
                    // envelope cannot be opened at all. Rendered with the same
                    // placeholder shape as a failed decrypt, below.
                    match self_sk
                        .as_ref()
                        .map(|sk| open_direct_message_in(&room_data.room_state, &room, sk, msg))
                    {
                        Some(Ok(bytes)) => match decode_body(&bytes) {
                            Ok(DirectMessageBody::Text { text }) => (text, BodyKind::Plaintext),
                            Ok(DirectMessageBody::Invite(payload)) => {
                                // Resolve a friendly room label and the
                                // "already a member" flag for the card.
                                // We treat "loaded but observer-only" as
                                // NOT-a-member: the user can join via
                                // the invite even though they have the
                                // room loaded. `can_participate()` is
                                // the canonical check used elsewhere in
                                // the codebase. Computed here under the
                                // existing `rooms` read so the card
                                // render path itself is purely
                                // declarative.
                                let target_room_data = rooms.map.get(&payload.room_owner_vk);
                                let card_state = classify_invite_card_state(
                                    target_room_data.map(|rd| rd.can_participate()),
                                );
                                let room_label = target_room_data
                                    .map(|rd| rd.display_name_for_text())
                                    .unwrap_or_else(|| {
                                        format!("Room {}", short_vk_prefix(&payload.room_owner_vk))
                                    });
                                let personal = payload.personal_message.clone();
                                (
                                    String::new(),
                                    BodyKind::Invite(Box::new(InviteCardData {
                                        payload: *payload,
                                        room_label,
                                        card_state,
                                        personal_message: personal,
                                    })),
                                )
                            }
                            Err(err) => (
                                // Body bytes didn't decode (malformed new-
                                // format CBOR). Surface as a placeholder
                                // rather than a card or text — same UX as
                                // the decrypt-failed branch.
                                format!("unable to decode invite: {}", err),
                                BodyKind::Placeholder,
                            ),
                        },
                        Some(Err(err)) => (
                            // Skeptical reviewer caught: putting `<...>`
                            // through `message_to_html` produces mangled
                            // markup because `<unable:` looks like a
                            // markdown autolink scheme. Tag the kind so
                            // the renderer skips markdown for these.
                            format!("unable to decrypt: {}", err),
                            BodyKind::Placeholder,
                        ),
                        None => (
                            // No signing key for this room on this device.
                            // Same placeholder shape (and the same
                            // markdown-skipping `Placeholder` kind) as the
                            // decrypt-failure branch above.
                            "unable to decrypt: no signing key for this room on this device"
                                .to_string(),
                            BodyKind::Placeholder,
                        ),
                    }
                } else {
                    // Outbound: check the delegate-backed plaintext
                    // cache (#256). Hit → render the original plaintext
                    // through the markdown path; miss → fall through to
                    // the legacy "ciphertext only" placeholder for DMs
                    // sent before the cache shipped or on a second
                    // device without the cache yet hydrated. Goes
                    // through the shared pure helper
                    // `lookup_outbound_plaintext` so the regression
                    // tests in `direct_messages.rs` pin THIS behaviour.
                    let token = msg.purge_token();
                    let resolved = outbound_cache.as_ref().and_then(|cache| {
                        lookup_outbound_plaintext(cache, &room, &msg.message.recipient, &token).ok()
                    });
                    match resolved {
                        // An invitation the local user sent. It used to render
                        // as the bare text "[Invitation]", so two invites to
                        // different rooms were indistinguishable in the
                        // sender's own thread while the RECIPIENT saw a card
                        // naming the room. Same card here, minus the Accept
                        // button — you cannot accept your own invitation.
                        Some(plaintext) => match parse_outbound_invite_summary(&plaintext) {
                            Some(parts) => (
                                String::new(),
                                BodyKind::SentInvite(Box::new(SentInviteData { note: parts.note })),
                            ),
                            None => (plaintext, BodyKind::Plaintext),
                        },
                        None => ("sent — ciphertext only".to_string(), BodyKind::Placeholder),
                    }
                };

                rendered.push(RenderedDm {
                    outgoing: is_self_sender,
                    timestamp: msg.message.timestamp,
                    body,
                    kind,
                    token: msg.purge_token(),
                });
            }
            rendered.sort_by_key(|d| d.timestamp);

            // The avatar salt for the DM's ROOM, a further fallible read: on
            // contention both discs render neutral and the nudge re-runs this.
            let salt = crate::avatar_salt::salt_for_render(&room.to_bytes());
            let hue_of = |member: MemberId| {
                let salt = salt?;
                crate::components::conversation::avatar::member_vk_bytes(
                    &room_data.room_state,
                    &room,
                    member,
                )
                .map(|vk| crate::components::conversation::avatar::display_hue(&salt, &vk))
            };
            let self_nickname = self_id
                .and_then(|id| nicknames.get(&id).cloned())
                .unwrap_or_else(|| "You".to_string());
            // Member-ID tags for names that collide in the DM's room
            // (freenet/river#1213), as the room's own surfaces show them.
            let name_tags = crate::util::name_collision::name_tags_for_room(
                &room_data.room_state,
                &room,
                &room_data.secrets,
            );
            let peer_tag = name_tags.get(peer).map(str::to_owned);
            let self_tag = self_id.and_then(|id| name_tags.get(id)).map(str::to_owned);
            let view = ViewData {
                peer_tag,
                self_tag,
                self_hue: self_id.and_then(hue_of),
                peer_hue: hue_of(peer),
                self_nickname,
                peer_nickname,
                peer_still_member,
                messages: rendered,
                latest_inbound_ts,
                identity_known: self_id.is_some(),
                can_send: self_sk.is_some(),
            };
            next_view(&mut last_view.borrow_mut(), RoomRead::Read(view))
        }
    });

    // The read rule (`ThreadSeenWitness::check`): never from render, since an
    // arrival renders below the fold.
    let seen_witness = use_hook(|| ThreadSeenWitness {
        room,
        peer,
        newest_inbound_ts: Rc::new(std::cell::Cell::new(0)),
    });
    #[cfg(target_arch = "wasm32")]
    {
        let seen_witness = seen_witness.clone();
        use_effect(move || {
            // Anchored before the fallible reads below, which are this effect's
            // only subscriptions (freenet/river#555).
            crate::util::signal_guard::anchor();
            // Re-run after the thread's messages change...
            let Ok(has_view) = view.try_read().map(|v| v.is_some()) else {
                crate::util::signal_guard::schedule_nudge();
                return;
            };
            // ...and when the tab becomes visible.
            if crate::components::app::document_title::DOCUMENT_VISIBLE
                .try_read()
                .is_err()
            {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
            if has_view {
                seen_witness.check();
            }
        });
    }

    // Placement (`.claude/rules/history-scrolling.md`): render sets `to_end`,
    // a pending request to go to the end, and queues an effect that completes
    // it once that render is in the DOM. Pending from the start: the opening.
    let to_end = use_hook(|| Rc::new(std::cell::Cell::new(true)));
    // This thread's own-send count as last seen, so a change tells an own send
    // from an arrival. Starts at the count as this thread mounts: a send
    // before it was already in place when the thread opened.
    let outbound_seen = use_hook(|| Rc::new(std::cell::Cell::new(outbound_sends(room, peer))));
    // The newest DM the last render showed (a purge lowers it).
    let newest_recorded = use_hook(|| Rc::new(std::cell::Cell::new(None::<DmKey>)));

    // Drives the Latest control: is the newest DM's bottom on screen, give or
    // take `NEWEST_IN_VIEW_SLACK_PX`? Written only by the observer on
    // `dm-bottom-sentinel` (see `observe_newest`), so nothing reads layout
    // on scroll. Starts `true` so the control stays hidden until it reports.
    let newest_in_view = use_signal(|| true);
    // That observer, held for as long as the modal is open: replaced when the
    // sentinel remounts, disconnected when the modal closes.
    #[cfg(target_arch = "wasm32")]
    let newest_dm_observer =
        use_hook(|| Rc::new(std::cell::RefCell::new(None::<SentinelObserver>)));
    #[cfg(target_arch = "wasm32")]
    {
        let newest_dm_observer = newest_dm_observer.clone();
        use_drop(move || drop(newest_dm_observer.borrow_mut().take()));
    }

    // Confirmation modal for the destructive "Delete their messages" action.
    // Single-click would erase every inbound DM from `peer` with no undo
    // (#266). The confirmation gate forces a deliberate second click; the
    // primary Cancel/Esc path closes it without mutating anything.
    let mut confirm_delete_open: Signal<bool> = use_signal(|| false);
    let on_close_dm = use_callback(move |_| {
        crate::util::defer(move || {
            *OPEN_DM_THREAD.write() = None;
        });
    });
    let on_close_confirm_delete = use_callback(move |_| {
        confirm_delete_open.set(false);
    });

    // Every hook is above this, so each render calls the same hooks.
    let view_value = view.read();
    // Inter-render memory for the read rule's triggers, some of them raw DOM
    // callbacks with no Dioxus runtime. The shown view's cutoff, so a retained
    // view only marks what it shows; 0 (nothing) with no view.
    seen_witness
        .newest_inbound_ts
        .set(view_value.as_ref().map_or(0, |v| v.latest_inbound_ts));
    let Some(view_data) = view_value.as_ref() else {
        return rsx! {
            div { "data-testid": "dm-thread-unavailable", "Room state not available" }
        };
    };
    // A thread opened empty has no opening to place: its first DM is an
    // arrival like any other (#753).
    if view_data.identity_known && view_data.messages.is_empty() {
        to_end.set(false);
    }
    // An own send to this thread, from the composer or the invite picker, goes
    // to the end.
    let outbound_now = outbound_sends(room, peer);
    if outbound_seen.replace(outbound_now) != outbound_now {
        to_end.set(true);
    }
    // In render, so the DOM still shows the previous render: measured after
    // the patch, a tall arrival's own height would count against the band.
    let arrival = note_newest_dm(&newest_recorded, newest_dm_key(&view_data.messages));
    // With no DMs there is nothing to place, and the request (only ever the
    // opening, here) waits for them.
    #[cfg(target_arch = "wasm32")]
    if !view_data.messages.is_empty() {
        if arrival && DM_HISTORY.arrival_follows() {
            to_end.set(true);
        }
        // Effects run once this render's edits are in the DOM, so the newest
        // DM is laid out when this measures it. Queued from render, so it runs
        // only after a render that asked for it, and never once the thread
        // has unmounted (Dioxus drops a removed scope's queued effects).
        if to_end.get() {
            let to_end = to_end.clone();
            let seen_witness = seen_witness.clone();
            dioxus::core::queue_effect(move || {
                let Some(container) = DM_HISTORY.container() else {
                    return;
                };
                if !to_end.replace(false) {
                    return;
                }
                scroll_to_end(&container);
                // The end is on screen now, so it counts as seen.
                seen_witness.check();
            });
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = arrival;
    // The avatars' colour salt for the DM's room (safe from render).
    crate::avatar_salt::ensure_avatar_salt(room.to_bytes());
    let peer_label = view_data.peer_nickname.clone();
    let peer_tag = view_data.peer_tag.clone();
    // The peer as plain text, tag included, for accessible labels.
    let peer_label_text = crate::util::name_collision::tagged(&peer_label, peer_tag.as_deref());
    let peer_still_member = view_data.peer_still_member;
    let identity_known = view_data.identity_known;
    let can_send = view_data.can_send;

    let close = move |_| {
        crate::util::defer(move || {
            *OPEN_DM_THREAD.write() = None;
        });
    };

    // No-arg send callback so both `onclick` and `onkeydown` (Enter)
    // can invoke it. `mut` because Dioxus signal `.set()` borrows the
    // closure as `FnMut`.
    let mut do_send = move || {
        let body = draft.read().clone();
        if body.trim().is_empty() {
            return;
        }
        if body.len() > DM_BODY_BYTE_CAP {
            send_error.set(Some(format!(
                "Message too long: {} bytes (cap is {} bytes)",
                body.len(),
                DM_BODY_BYTE_CAP
            )));
            return;
        }
        send_error.set(None);

        let Some(room_data) = ROOMS
            .try_read()
            .ok()
            .and_then(|r| r.map.get(&room).cloned())
        else {
            error!("DM send: room data missing");
            return;
        };

        // Composing a DM signs and seals with the local key. Without it the
        // send is refused through the composer's existing error slot rather
        // than attempted.
        let Some(self_sk) = room_data.signing_key().cloned() else {
            error!("DM send: no local signing key for this room");
            send_error.set(Some(
                "This device doesn't hold your key for this room, so you can't send DMs here."
                    .into(),
            ));
            return;
        };
        let self_id: MemberId = (&self_sk.verifying_key()).into();
        let peer_vk = match resolve_peer_vk(&room_data, room, peer) {
            Some(vk) => vk,
            None => {
                send_error.set(Some(
                    "Recipient is not currently a member of the room.".into(),
                ));
                return;
            }
        };
        if self_id == peer {
            send_error.set(Some("Cannot DM yourself.".into()));
            return;
        }
        // DMs are sealed to the peer's post-quantum key; with none published
        // the send is refused here, never sent X25519-only (the same check
        // as `SendDmOutcome::RecipientNoPqKey`).
        let peer_kem_key: Option<Vec<u8>> = room_data
            .room_state
            .member_info
            .kem_public_key_of(peer)
            .map(<[u8]>::to_vec);
        if peer_kem_key.is_none() {
            send_error.set(Some(super::RECIPIENT_NO_PQ_KEY_TEXT.into()));
            return;
        }

        // NO per-pair cap guard, and no "this thread is full" error. The
        // contract's per-pair cap is newest-N now (`trim_pairs_to_cap`), so a
        // send at the cap is ADMITTED and the pair's oldest DM is evicted. The
        // old first-come-wins cap silently discarded the arrival, which is what
        // this block existed to surface. Blocking here would keep the user
        // unable to send for a purely client-side reason.

        let plaintext = body.clone();
        let body_bytes = body.into_bytes();
        // Bug #1 (Ivvor, Matrix 2026-05-16): an invited-but-inactive sender
        // can be pruned from `members.members` by `post_apply_cleanup`,
        // after which the contract's `DirectMessagesV1::apply_delta`
        // silent-drops any DM whose sender isn't currently in members. The
        // regular message-send path bundles a rejoin delta
        // (`MembersDelta` + `member_info`) to re-add the pruned sender —
        // do the same here so DMs from a pruned-but-invited sender land
        // atomically. `MembersV1` precedes `DirectMessagesV1` in
        // `ChatRoomStateV1`'s field order, so by the time the DM
        // sub-state apply runs the sender is back in members. Pinned by
        // `pruned_sender_can_dm_when_bundling_rejoin_delta` in
        // `common/tests/direct_messages_test.rs`. Returns `(None, None)`
        // when not pruned, which `ChatRoomStateV1Delta` accepts as no-op.
        let (rejoin_members, rejoin_member_info) = room_data.build_rejoin_delta();
        // Codex P2 (PR #269 review): if the sender is pruned AND
        // `build_rejoin_delta` returned no credentials (e.g. an imported
        // identity missing `self_authorized_member`), the contract will
        // silent-drop the DM. The local `apply_delta` succeeds in that
        // case but the message never lands, leaving the composer
        // empty-looking-successful. Surface the failure up front instead.
        let self_in_members = self_id == MemberId::from(&room)
            || room_data
                .room_state
                .members
                .members
                .iter()
                .any(|m| m.member.id() == self_id);
        if !self_in_members && rejoin_members.is_none() {
            send_error.set(Some(
                "You're not currently in this room's member list and no \
                 rejoin credentials are stored locally. Reload the room or \
                 re-accept your invitation before sending a DM."
                    .into(),
            ));
            return;
        }
        wasm_bindgen_futures::spawn_local(async move {
            let now = unix_now();
            let auth = match compose_direct_message(
                &self_sk,
                &peer_vk,
                peer_kem_key.as_deref(),
                &room,
                now,
                now,
                &body_bytes,
            ) {
                Ok(a) => a,
                Err(e) => {
                    error!("compose_direct_message failed: {}", e);
                    send_error.set(Some(format!("Failed to compose DM: {}", e)));
                    return;
                }
            };

            // Capture the metadata we need for the outbound-plaintext
            // cache (#256) BEFORE moving `auth` into the delta below.
            let purge_token = auth.purge_token();
            let dm_timestamp = auth.message.timestamp;

            let delta = ChatRoomStateV1Delta {
                members: rejoin_members,
                member_info: rejoin_member_info,
                direct_messages: Some(DirectMessagesDelta {
                    new_messages: vec![auth.clone()],
                    advanced_purges: vec![],
                }),
                ..Default::default()
            };

            let params = ChatRoomParametersV1 { owner: room };
            let auth_sig = auth.sender_signature;
            crate::util::defer(move || {
                let outcome = ROOMS.with_mut(|rooms| {
                    let Some(rd) = rooms.map.get_mut(&room) else {
                        return ApplyOutcome::RoomGone;
                    };
                    let parent = rd.room_state.clone();
                    if let Err(e) = rd.room_state.apply_delta(&parent, &params, &Some(delta)) {
                        error!("DM apply_delta failed: {:?}", e);
                        return ApplyOutcome::DeltaFailed;
                    }
                    // Codex P2 defence-in-depth (PR #269 review):
                    // `DirectMessagesV1::apply_delta` silently drops
                    // DMs whose sender or recipient is not in members
                    // and returns Ok. Verify our DM actually landed
                    // before reporting success — otherwise the UI
                    // would clear the composer and the user would
                    // think the message was sent.
                    let landed = rd
                        .room_state
                        .direct_messages
                        .messages
                        .iter()
                        .any(|m| m.sender_signature == auth_sig);
                    if !landed {
                        warn!(
                            "DM apply_delta returned Ok but the message was \
                             silently dropped by the contract (membership check?)"
                        );
                        return ApplyOutcome::SilentDrop;
                    }
                    // #310: apply_delta's MessagesV1 step always re-runs the
                    // public-only rebuild_actions_state, which wipes private
                    // edits/deletes/reactions. Re-derive them with decryption
                    // so sending a DM doesn't transiently revert an edited
                    // message. No-op on public rooms.
                    rd.rebuild_private_actions_state();
                    ApplyOutcome::Applied
                });
                match outcome {
                    ApplyOutcome::Applied => {
                        info!("DM appended locally; marking room for sync");
                        mark_needs_sync(room);
                        // Count the send for this thread, so its render
                        // goes to the end once, from any scroll position.
                        note_outbound_send(room, peer);
                        // Persist plaintext for the sender's own view
                        // (#256): the cache write here, in this defer
                        // block, and the delegate save via
                        // `safe_spawn_local`, inside `save_outbound_dm_now`.
                        save_outbound_dm_now(
                            room,
                            self_id,
                            peer,
                            purge_token,
                            dm_timestamp,
                            plaintext,
                        );
                        // Issue freenet/river#261 (Codex P1): if the
                        // thread had been hidden, an outbound send must
                        // revive it. The filter's "max_message_ts >
                        // hidden_at_ts" check isn't sufficient on its
                        // own because both `unix_now()` calls (the one
                        // captured into `hidden_at_ts` and the one
                        // stamped onto the outbound message) can land
                        // in the same second — leaving the thread
                        // stuck-hidden right after the user sent a
                        // message. Explicit unhide is deterministic
                        // and idempotent (no-op when no entry exists).
                        unhide_dm_thread(room, peer);
                        crate::util::try_set(draft, String::new());
                    }
                    ApplyOutcome::RoomGone => {
                        crate::util::try_set(
                            send_error,
                            Some("This room is no longer loaded.".into()),
                        );
                    }
                    ApplyOutcome::DeltaFailed => {
                        // No "please try again" — `apply_delta` failures
                        // are deterministic (signature / membership /
                        // tombstone / cap), so retrying byte-identical
                        // input gives the same result. See the
                        // `warn!`/`error!` log for the diagnostic.
                        crate::util::try_set(
                            send_error,
                            Some("Couldn't send this message — something went wrong.".into()),
                        );
                    }
                    ApplyOutcome::SilentDrop => {
                        // The contract accepted the delta but dropped
                        // the DM. The most likely cause is that the
                        // sender or recipient is not in members and
                        // the rejoin bundle was insufficient (or
                        // empty). Don't clear the composer — the user
                        // can adjust and retry.
                        crate::util::try_set(
                            send_error,
                            Some(
                                "This message couldn't be added to the room \
                             (your member entry may be missing). Try \
                             posting a message in the room first, then \
                             retry the DM."
                                    .into(),
                            ),
                        );
                    }
                }
            });
        });
    };

    let purge_thread = {
        move |_| {
            // Close the confirmation modal first — if the user clicks
            // Delete and then the apply path fails, the surfaced error
            // toast is on the main composer, NOT on the dismissed
            // confirm modal. Closing immediately also matches the
            // "destructive primary action commits before result" UX
            // convention used elsewhere in the codebase.
            confirm_delete_open.set(false);

            // Re-read tokens INSIDE the click closure (not from the
            // already-rendered memo) so any DM that arrived between the
            // last render and the click is also tombstoned. Without this,
            // a fast inbound during the user's hesitation survives the
            // purge.
            let Some(room_data) = ROOMS
                .try_read()
                .ok()
                .and_then(|r| r.map.get(&room).cloned())
            else {
                error!("DM purge: room data missing");
                return;
            };
            // The purge envelope is signed with the local key, so with no key
            // there is nothing to publish: bail like the "room data missing"
            // branch above (the confirm modal is already closed).
            let Some(self_sk) = room_data.signing_key().cloned() else {
                error!("DM purge: no local signing key for this room");
                send_error.set(Some(
                    "This device doesn't hold your key for this room, so their messages \
                     can't be deleted from here."
                        .into(),
                ));
                return;
            };
            let self_id: MemberId = (&self_sk.verifying_key()).into();

            let tokens: Vec<PurgeToken> = room_data
                .room_state
                .direct_messages
                .messages
                .iter()
                .filter(|m| m.message.recipient == self_id && m.message.sender == peer)
                .map(|m| m.purge_token())
                .collect();
            if tokens.is_empty() {
                send_error.set(Some("No messages from them to delete.".into()));
                return;
            }

            let previous = room_data
                .room_state
                .direct_messages
                .purges
                .iter()
                .find(|p| p.recipient_id == self_id)
                .cloned();
            let purged_tokens = tokens.clone();
            let envelope =
                match advance_recipient_purges(&self_sk, &room, previous.as_ref(), tokens) {
                    Ok(e) => e,
                    Err(e) => {
                        warn!("advance_recipient_purges failed: {}", e);
                        send_error.set(Some(
                            "Couldn't delete those messages — something went wrong.".into(),
                        ));
                        return;
                    }
                };

            crate::util::defer(move || {
                let applied = ROOMS.with_mut(|rooms| {
                    let Some(rd) = rooms.map.get_mut(&room) else {
                        return false;
                    };
                    rd.apply_own_purge(envelope, purged_tokens)
                        .map_err(|e| error!("DM purge apply_delta failed: {:?}", e))
                        .is_ok()
                });
                if applied {
                    mark_needs_sync(room);
                } else {
                    crate::util::try_set(
                        send_error,
                        Some("Couldn't delete those messages — something went wrong.".into()),
                    );
                }
            });
        }
    };

    rsx! {
        div {
            "data-testid": "dm-thread-modal",
            class: "fixed inset-0 z-50 flex items-center justify-center",
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "dm-thread-panel".to_string(),
                on_close: Some(on_close_dm),
            }
            // Backdrop
            div {
                class: "absolute inset-0 bg-black/50",
                onclick: close,
            }
            // Modal body. As wide as a room's rows need for their 76ch text
            // measure plus the avatar gutter, so a DM reads like the room.
            div {
                id: "dm-thread-panel",
                "data-testid": "dm-thread-panel",
                role: "dialog",
                "aria-modal": "true",
                "aria-labelledby": "dm-thread-modal-title",
                tabindex: "-1",
                class: "relative z-10 w-full max-w-3xl mx-4 bg-panel rounded-xl shadow-xl border border-border flex flex-col max-h-[85vh]",
                // Header. After #266 the Hide/Archive affordance moved
                // out of this header onto the per-row rollover ✕ in
                // `DmRailSection`, so the header is just the title and
                // the close ✕ — no visual collision with the per-row
                // archive control.
                div { class: "flex items-center justify-between px-5 py-4 border-b border-border",
                    h2 {
                        id: "dm-thread-modal-title",
                        class: "text-[16px] font-semibold text-text",
                        "Direct messages with "
                        span { class: "font-bold", "{peer_label}" }
                        if let Some(tag) = peer_tag.as_deref() {
                            {crate::components::members::member_id_tag("dm-thread-peer-id-tag", &peer_label, tag)}
                        }
                    }
                    button {
                        r#type: "button",
                        "data-testid": "dm-thread-close-button",
                        class: "p-1 text-text-muted hover:text-text transition-colors text-xl",
                        title: "Close dialog",
                        "aria-label": "Close dialog",
                        onclick: close,
                        span { "aria-hidden": "true", "✕" }
                    }
                }

                // Thread body, wrapped so the Latest control can sit over its
                // bottom-right corner.
                div { class: "relative flex-1 min-h-0 flex flex-col",
                    // Stable id so the auto-scroll effect can reach the same
                    // DOM node across re-renders without having to walk the
                    // tree.
                    div {
                        id: "dm-scroll-container",
                        // No side padding: rows and their tint span the thread.
                        class: "flex-1 min-h-0 overflow-y-auto py-4",
                        // The spacing lives on this inner list, not on the
                        // container, so the sentinel below gets no gap: its top
                        // edge is the newest DM's bottom.
                        // `.msg-history` (main.css): grouped rows like the
                        // room's, and the newest row's bottom padding cancelled
                        // so the sentinel below sits at the newest DM's bottom.
                        div { class: "msg-history",
                            if view_data.messages.is_empty() && !identity_known {
                                // NOT "No messages yet". With no local identity every
                                // DM in this thread was skipped rather than shown (see
                                // the memo), so the history may be substantial — and
                                // telling the reader it is empty is a claim about their
                                // data that happens to be false. Same register as the
                                // send path's refusal below.
                                p {
                                    "data-testid": "dm-thread-identity-unavailable",
                                    class: "text-sm text-text-muted italic",
                                    "This device doesn't hold your key for this room, so this conversation can't be shown here."
                                }
                            } else if view_data.messages.is_empty() {
                                p { class: "text-sm text-text-muted italic",
                                    "No messages yet. Say hello!"
                                }
                            } else {
                                // Day breaks as in a room: a hairline with the
                                // label above each day's first group, labels
                                // taken at render so "Today" stays fresh.
                                for row in dm_thread_rows(&view_data.messages, |ts| {
                                    crate::util::local_message_date((ts as i64).saturating_mul(1000))
                                }, crate::util::local_today(), unix_now_secs()) {
                                    match row {
                                        DmThreadRow::Day { key, label } => rsx! {
                                            div {
                                                key: "{key}",
                                                "data-testid": "dm-date-separator",
                                                class: "msg-day",
                                                "{label}"
                                            }
                                        },
                                        DmThreadRow::Group { key, messages } => rsx! {
                                            div { key: "{key}", class: "msg-group",
                                                for (idx, m) in messages.iter().enumerate() {
                                                    DmRow {
                                                        key: "{idx}_{m.timestamp}",
                                                        message: m.clone(),
                                                        first: idx == 0,
                                                        author: if m.outgoing { view_data.self_nickname.clone() } else { view_data.peer_nickname.clone() },
                                                        author_tag: if m.outgoing { view_data.self_tag.clone() } else { view_data.peer_tag.clone() },
                                                        hue: if m.outgoing { view_data.self_hue } else { view_data.peer_hue },
                                                    }
                                                }
                                            }
                                        },
                                    }
                                }
                            }
                        }
                        // Right under the newest DM, watched by `observe_newest`.
                        // Remounts with the thread body, and each mount replaces
                        // the observer.
                        div {
                            id: "dm-bottom-sentinel",
                            class: "h-px pointer-events-none",
                            onmounted: {
                                let seen_witness = seen_witness.clone();
                                move |_| {
                                    // Each report re-applies the read rule:
                                    // the reader scrolling the end into view
                                    // is what usually changes it.
                                    #[cfg(target_arch = "wasm32")]
                                    {
                                        drop(newest_dm_observer.borrow_mut().take());
                                        let seen_witness = seen_witness.clone();
                                        *newest_dm_observer.borrow_mut() =
                                            observe_newest(&DM_HISTORY, newest_in_view, move |_| {
                                                seen_witness.check()
                                            });
                                    }
                                    #[cfg(not(target_arch = "wasm32"))]
                                    let _ = &seen_witness;
                                }
                            },
                        }
                    }
                    // Latest: shown whenever the newest DM's bottom is off
                    // screen by more than the slack, which is how an inbound DM
                    // that landed below is offered.
                    if !newest_in_view() {
                        LatestButton {
                            aria_label: "Scroll to latest direct messages",
                            test_id: "dm-scroll-to-latest",
                            // A DOM scroll only, no signal write, so no `defer`
                            // (`check` defers its own).
                            onclick: {
                                let seen_witness = seen_witness.clone();
                                move |_| {
                                    #[cfg(target_arch = "wasm32")]
                                    {
                                        if let Some(container) = DM_HISTORY.container() {
                                            scroll_to_end(&container);
                                        }
                                        seen_witness.check();
                                    }
                                    #[cfg(not(target_arch = "wasm32"))]
                                    let _ = &seen_witness;
                                }
                            },
                        }
                    }
                }

                // Footer with composer + actions
                div { class: "border-t border-border px-5 py-3 space-y-2",
                    if let Some(err) = send_error.read().as_ref() {
                        div { class: "text-xs text-danger", "{err}" }
                    }
                    if !peer_still_member {
                        div { class: "text-xs text-warning-text",
                            "This member is not currently in the room — outbound DMs will be rejected by the contract."
                        }
                    }
                    // Up front, not on Send. Composing a DM signs and seals with
                    // the local private key, so without it the send can only
                    // ever be refused; letting the user type a message first and
                    // then fail is the worse of the two. Same wording as the
                    // send path's refusal, which stays in place as the action
                    // boundary. `edit_room_modal` warns the same way.
                    if !can_send {
                        div {
                            "data-testid": "dm-thread-no-key-notice",
                            class: "text-xs text-warning-text",
                            "This device doesn't hold your key for this room, so you can't send DMs here."
                        }
                    }
                    // One box like the room's composer: the draft and an icon
                    // Send, the box drawing the border and the focus ring.
                    div {
                        "data-testid": "dm-composer-box",
                        class: "flex items-end gap-0.5 px-1.5 bg-surface border border-border rounded-xl focus-within:border-text-muted transition-colors",
                        textarea {
                            "aria-label": format!("Direct message to {peer_label_text}"),
                            class: "flex-1 px-2 py-2.5 leading-6 bg-transparent border border-transparent text-[15px] text-text placeholder-text-muted focus:outline-hidden resize-none min-h-[44px] max-h-32",
                            placeholder: "Type a direct message...",
                            value: "{draft.read()}",
                            oninput: move |e| draft.set(e.value()),
                            // Match the room-message composer: Enter sends,
                            // Shift+Enter inserts a newline. Without this
                            // the composer felt broken (zorolin reported
                            // on 2026-05-16).
                            onkeydown: move |e| {
                                if e.key() == Key::Enter && !e.modifiers().shift() {
                                    e.prevent_default();
                                    if !draft.read().trim().is_empty() && peer_still_member && can_send {
                                        do_send();
                                    }
                                }
                            },
                            disabled: !peer_still_member || !can_send,
                        }
                        // An accent-coloured icon, no solid fill: the primary
                        // action by position and colour, as in the room.
                        button {
                            "data-testid": "dm-send-button",
                            class: "flex-shrink-0 mb-1 inline-flex items-center justify-center w-9 h-9 rounded-lg text-link hover:bg-surface-hover disabled:opacity-50 disabled:text-text-muted transition-colors",
                            disabled: draft.read().trim().is_empty() || !peer_still_member || !can_send,
                            onclick: move |_| do_send(),
                            title: "Send",
                            "aria-label": "Send",
                            {line_icon(SEND_ICON_PATH, 20)}
                        }
                    }
                    // Wraps rather than crushing: three children share this
                    // row, and at a 320px viewport its inner width is ~248px,
                    // so without wrapping the disclaimer gets squeezed to a
                    // few characters per line. The point of moving the invite
                    // link out of the composer was to stop trading away
                    // phone-width space, so it must not be re-traded here.
                    div { class: "flex flex-wrap justify-between items-center gap-x-3 gap-y-1 pt-1",
                        // The "you" half of the disclaimer is backed by
                        // the OUTBOUND_DMS local plaintext cache (#256).
                        // On-wire encryption is to `{peer}` only —
                        // the sender cannot decrypt the network copy.
                        // If you delete or break that cache, this
                        // disclaimer becomes inaccurate ("you" can no
                        // longer read your own outbound rows) and
                        // should be revisited.
                        span { class: "text-[10px] text-text-muted",
                            "Only you and "
                            span { class: "text-text-secondary font-semibold", "{peer_label_text}" }
                            " can read these messages."
                        }
                        // Sharing an invite is a SECONDARY action here:
                        // sending a message is what this modal is for, so
                        // Send is the accent icon in the composer box, and
                        // this is a bare text link at the same SIZE as "Delete
                        // their messages" — no background, border or heavy
                        // padding. Its resting COLOUR deliberately differs;
                        // see below.
                        //
                        // It deliberately does NOT sit in the composer row.
                        // A same-height bordered button beside Send competes
                        // with it for attention (arguably reading as MORE
                        // prominent, since "Share invite" is the wider label)
                        // and eats horizontal space the message box needs —
                        // the textarea lost ~90px at phone widths. Ian asked
                        // for smaller and less prominent, twice; this row is
                        // where the modal's non-primary actions live.
                        //
                        // Same WEIGHT as "Delete their messages" (bare text,
                        // `text-xs`) but deliberately not the same
                        // PRESENTATION: these two are opposites — one offers
                        // someone access, the other destroys messages — and
                        // rendering them identically, distinguishable only by
                        // a hover colour that touch devices never show, makes
                        // them read as a matched pair. So this one is
                        // accent-coloured at rest, like a link you are meant
                        // to use; Delete stays muted grey and only turns red
                        // on hover, like a thing you are meant to be sure
                        // about. Prominence runs Send ≫ Share invite > Delete.
                        //
                        // Middle of a `justify-between` row, so it is also
                        // physically separated from Delete: both are small hit
                        // targets, and a mis-tap between them is the one that
                        // matters.
                        //
                        // Disabled in lockstep with Send when the peer has
                        // left the room — an invitation IS an outbound DM and
                        // the contract rejects it for the same reason. The
                        // banner above already says why.
                        button {
                            "data-testid": "dm-thread-share-invite-button",
                            // The vertical padding here is hit target, not
                            // visual weight: with no background it is
                            // invisible, and the bare text size alone gives a
                            // ~16px target against WCAG 2.2 SC 2.5.8's 24x24.
                            // Deliberately not the larger button padding, which
                            // `the_share_invite_button_stays_less_prominent_than_send`
                            // forbids by name. (That pin scans this file with
                            // whitespace stripped but comments INTACT, so do
                            // not write the forbidden class names here — this
                            // comment tripped it once already.)
                            class: "text-xs py-1 text-link hover:text-link-hover disabled:opacity-50 disabled:hover:text-link transition-colors",
                            // Also disabled with no local private key, for the
                            // same reason Send is: an invitation IS an outbound
                            // DM, signed and sealed with that key.
                            disabled: !peer_still_member || !can_send,
                            // Same name the Member Info dialog uses, so the
                            // feature reads as one thing across the app. It
                            // collides with no Playwright selector: the specs
                            // match `/share an invite/i` and `/^send invite$/i`,
                            // and this is neither.
                            "aria-label": "Share invite with {peer_label_text}",
                            title: "Send them an invitation to one of your other rooms",
                            onclick: move |_| {
                                // Writes INVITE_VIA_DM_PICKER behind `defer()`
                                // itself, which is what the signal-safety rule
                                // requires of an event handler touching a
                                // global.
                                open_invite_via_dm_picker(room, peer);
                            },
                            "Share invite"
                        }
                        // Destructive, so it keeps the far right of the row
                        // and the red hover, away from the invite link.
                        button {
                            class: "text-xs text-text-muted hover:text-danger transition-colors",
                            onclick: move |_| confirm_delete_open.set(true),
                            title: "Removes messages they sent you from the network. Your own sent messages stay. Cannot be undone.",
                            "Delete their messages"
                        }
                    }
                }
            }

            // Confirmation modal for "Delete their messages" (#266). Cancel
            // is the primary / default-focused action and Escape closes
            // the modal without mutating. The Delete action calls into
            // `purge_thread`, which also closes this modal as its first
            // step so a failure surfaces on the underlying composer.
            //
            // Focus + stacked Escape handling (Codex P2 review finding on #275):
            //
            // * `DialogA11yGuard` pushes `dm-confirm-delete-modal` onto
            //   `DIALOG_STACK` above `dm-thread-panel`, moves initial focus to
            //   the dialog container (`tabindex="-1"`), traps Tab/Shift+Tab
            //   within Cancel/Delete, and routes topmost-only Escape to close
            //   this confirmation dialog without closing the outer DM thread
            //   modal.
            if *confirm_delete_open.read() {
                div {
                    class: "absolute inset-0 z-20 flex items-center justify-center",
                    crate::modal_a11y::DialogA11yGuard {
                        dialog_id: "dm-confirm-delete-modal".to_string(),
                        on_close: Some(on_close_confirm_delete),
                    }
                    // Inner backdrop — clicking it cancels.
                    div {
                        class: "absolute inset-0 bg-black/60",
                        onclick: move |_| confirm_delete_open.set(false),
                    }
                    div {
                        id: "dm-confirm-delete-modal",
                        role: "dialog",
                        "aria-modal": "true",
                        "aria-labelledby": "dm-confirm-delete-title",
                        tabindex: "-1",
                        class: "relative z-10 w-full max-w-sm mx-4 bg-panel rounded-xl shadow-xl border border-border p-5 space-y-4",
                        h3 {
                            id: "dm-confirm-delete-title",
                            class: "text-[16px] font-semibold text-text",
                            "Delete messages from "
                            span { class: "font-bold", "{peer_label_text}" }
                            "?"
                        }
                        p { class: "text-sm text-text-muted",
                            "This removes their messages to you from the network. Your own sent messages stay. Cannot be undone."
                        }
                        div { class: "flex justify-end gap-2 pt-2",
                            button {
                                // `DialogA11yGuard` places initial focus on the
                                // dialog container (`tabindex="-1"`), so Escape
                                // closes safely, Enter does nothing destructive,
                                // and the first Tab lands on Cancel.
                                class: "px-3 py-1.5 text-sm rounded-lg bg-surface hover:bg-surface/80 text-text transition-colors",
                                onclick: move |_| confirm_delete_open.set(false),
                                "Cancel"
                            }
                            button {
                                class: "px-3 py-1.5 text-sm rounded-lg bg-danger hover:bg-danger-hover text-white transition-colors",
                                onclick: purge_thread,
                                "Delete"
                            }
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, PartialEq)]
struct ViewData {
    peer_nickname: String,
    /// The peer's member-ID tag when their name collides (freenet/river#1213).
    peer_tag: Option<String>,
    /// The local user's member-ID tag when their name collides.
    self_tag: Option<String>,
    /// The local user's nickname in this room, for the own rows' header.
    self_nickname: String,
    /// Avatar hues under this viewer's salt for the DM's room, or `None`
    /// for the neutral disc (the conversation's rule).
    self_hue: Option<u16>,
    peer_hue: Option<u16>,
    peer_still_member: bool,
    messages: Vec<RenderedDm>,
    latest_inbound_ts: u64,
    /// Whether this build knows the local user's `MemberId` in this room.
    ///
    /// `false` means the message loop could not attribute a single DM, so
    /// `messages` is empty for a reason that has nothing to do with the thread
    /// being new. The empty state uses this to say "cannot be shown here"
    /// instead of "no messages yet".
    identity_known: bool,
    /// Whether this build holds the local private key for this room.
    ///
    /// Composing a DM signs and seals with it, so `false` disables the composer
    /// up front rather than letting the user write a message that only fails at
    /// Send. Distinct from `identity_known`: an identity can be known (from the
    /// persisted verifying key) while the private key is not held.
    can_send: bool,
}

/// Inbound DM body presentation.
#[derive(Clone, PartialEq)]
enum BodyKind {
    /// User-supplied plaintext — runs through the markdown / linkify pass
    /// so URLs (notably invite links — see #252) become anchors.
    Plaintext,
    /// Local UI string (outbound row, "decrypt failed", etc.). Rendered
    /// as a muted text node, never through markdown — keeps the markdown
    /// crate from autolinking literal placeholders like
    /// `"unable to decrypt: …"` into broken `unable:` schemes.
    Placeholder,
    /// Structured invite delivered via DM. Rendered as an inset card with
    /// the target room name, an optional personal message, and an Accept
    /// button that hands off to the URL-bar invite-accept flow via
    /// [`present_invitation`]. Only ever set on INBOUND DMs: the sender
    /// cannot decrypt their own outbound DM, so a sent invite has no
    /// structured body to build this from — see [`Self::SentInvite`].
    ///
    /// Boxed because [`InviteCardData`] is ~240 bytes and would otherwise
    /// blow up `BodyKind`'s stack size (clippy::large_enum_variant). Wire
    /// format is unaffected — `BodyKind` is a render-time enum, not a
    /// wire type.
    Invite(Box<InviteCardData>),
    /// An invite the LOCAL USER sent, recovered from the `OUTBOUND_DMS`
    /// plaintext-summary cache rather than from wire bytes.
    ///
    /// The sender's copy is ECIES-sealed to the recipient, so this is the
    /// only material available for their own row, which previously
    /// rendered as the literal text `[Invitation]` in a plain message. It now
    /// gets the same card chrome the recipient sees, with no Accept button,
    /// because accepting one's own invitation is meaningless.
    ///
    /// It does NOT name the invited room — see [`SentInviteData`] for why
    /// that needs a delegate migration rather than a UI change.
    SentInvite(Box<SentInviteData>),
}

/// Parts of a sent-invite card, recovered from the outbound summary cache.
///
/// Boxed at the `BodyKind` use site for the same reason as
/// [`InviteCardData`].
///
/// There is deliberately no room name here. The cache holds a single display
/// `String` that `riverctl dm list` also prints, so it is not a data channel
/// (see `direct_messages::summarise_body_for_outbound_cache`); naming the
/// invited room on the sender's side needs structured storage in
/// `OutboundDmEntry`, which re-keys the chat delegate.
#[derive(Clone, PartialEq)]
struct SentInviteData {
    /// Whatever the sender wrote alongside the invitation, verbatim.
    note: Option<String>,
}

/// Pre-resolved metadata for an inbound invite-DM card. Built during the
/// memo pass (under the existing ROOMS read) so the row render path
/// itself does no extra signal reads.
#[derive(Clone, PartialEq)]
struct InviteCardData {
    /// The decoded structured payload. Includes the room owner key and
    /// the CBOR-encoded `Invitation` bytes that the Accept button hands
    /// off to [`present_invitation`].
    payload: InvitePayload,
    /// Friendly target-room label resolved at memo time:
    /// configured display name if the local user is already a member of
    /// that room, otherwise a short owner-key prefix.
    room_label: String,
    /// State of the local user with respect to the target room. Drives
    /// the Accept button label / disabled state on the card. Replaces an
    /// earlier `already_member: bool` that conflated "banned" with
    /// "joinable" — banned users saw an enabled "Accept invitation"
    /// button that would silently fail on submit (#280).
    card_state: InviteCardState,
    /// Optional sender-typed message rendered inside the card above the
    /// Accept button. `None` collapses the message slot entirely so we
    /// don't render an empty line.
    personal_message: Option<String>,
}

/// Three-way classification of the local user vs the invitation's
/// target room, computed at memo time from `RoomData::can_participate`.
///
/// * `Joinable` — room not loaded OR loaded but the user is neither a
///   member nor banned. Accept proceeds normally.
/// * `AlreadyMember` — `can_participate() == Ok(())`. Accept button is
///   disabled and re-labelled to avoid duplicate-join attempts.
/// * `Banned` — `can_participate() == Err(UserBanned)`. Accept button
///   is disabled with destructive styling and a clear message; without
///   this, the prior `already_member = can_participate().is_ok()`
///   collapse left the Accept button enabled for banned users, which
///   would silently fail on submit (#280).
#[derive(Clone, Copy, PartialEq, Debug)]
enum InviteCardState {
    Joinable,
    AlreadyMember,
    Banned,
}

/// Classify `can_participate()` (or "room not loaded") into the
/// three-way card state used by [`DmInviteCard`]. Extracted as a pure
/// function so the regression test
/// `invite_card_state_distinguishes_banned_from_not_a_member` doesn't
/// have to stand up a full `RoomData`.
fn classify_invite_card_state(
    can_participate: Option<Result<(), SendMessageError>>,
) -> InviteCardState {
    match can_participate {
        Some(Ok(())) => InviteCardState::AlreadyMember,
        Some(Err(SendMessageError::UserBanned)) => InviteCardState::Banned,
        // `UserNotMember`, "room not loaded", and "we hold no key for that
        // room" all fall through to joinable — the Accept flow itself handles
        // "not yet a member" via the normal invitation path, and accepting is
        // precisely what would (re)establish a local identity there.
        Some(Err(SendMessageError::UserNotMember | SendMessageError::IdentityUnavailable))
        | None => InviteCardState::Joinable,
    }
}

#[derive(Clone, PartialEq)]
struct RenderedDm {
    outgoing: bool,
    timestamp: u64,
    body: String,
    kind: BodyKind,
    token: PurgeToken,
}

/// A thread's newest DM, as the follow rule compares it: by timestamp, then
/// purge token, so the order is total.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct DmKey {
    timestamp: u64,
    token: PurgeToken,
}

/// The greatest [`DmKey`] among `messages`.
fn newest_dm_key(messages: &[RenderedDm]) -> Option<DmKey> {
    messages
        .iter()
        .map(|m| DmKey {
            timestamp: m.timestamp,
            token: m.token,
        })
        .max()
}

/// Record `now` as the newest rendered DM; true when it is an arrival (newer
/// than the last one recorded). A purge of the newest DM lowers the record.
fn note_newest_dm(recorded: &std::cell::Cell<Option<DmKey>>, now: Option<DmKey>) -> bool {
    let previous = recorded.replace(now);
    is_arrival(previous.as_ref(), now.as_ref(), true)
}

/// One keyed root of the thread body: a day break, or a group of rows.
enum DmThreadRow {
    Day {
        key: String,
        label: String,
    },
    Group {
        key: String,
        messages: Vec<RenderedDm>,
    },
}

/// How far a DM's sender-supplied timestamp may run ahead of this client's
/// clock before it is clamped for grouping, day breaks and the shown time:
/// the room's own tolerance, one constant for both.
const DM_CLOCK_SKEW_TOLERANCE_SECS: u64 =
    crate::components::conversation::CLOCK_SKEW_TOLERANCE_SECS.unsigned_abs();

/// A DM's timestamp as the thread presents it: the sender's, but no later
/// than `now_secs` plus the tolerance, so a skewed or hostile clock (up to
/// `u64::MAX`, which as an `i64` would read as 1970) cannot date or group a
/// DM in the future. Ordering still uses the sender's value.
fn shown_dm_secs(timestamp: u64, now_secs: u64) -> u64 {
    timestamp.min(now_secs.saturating_add(DM_CLOCK_SKEW_TOLERANCE_SECS))
}

/// Seconds since the epoch, by this client's clock.
fn unix_now_secs() -> u64 {
    crate::util::get_current_system_time()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The thread's groups ([`dm_groups`]) with a day break above each local
/// calendar day's first group, labelled like the room's
/// ([`crate::util::date_separator_labels`]). `day_of` maps a DM's timestamp
/// (seconds) to its local date; injected, with `today` and `now_secs`, so the
/// rule is testable natively. Times are clamped ([`shown_dm_secs`]).
fn dm_thread_rows(
    messages: &[RenderedDm],
    day_of: impl Fn(u64) -> chrono::NaiveDate,
    today: chrono::NaiveDate,
    now_secs: u64,
) -> Vec<DmThreadRow> {
    let groups = dm_groups(messages, &day_of, now_secs);
    let days: Vec<chrono::NaiveDate> = groups
        .iter()
        .map(|g| day_of(shown_dm_secs(g[0].timestamp, now_secs)))
        .collect();
    let labels = crate::util::date_separator_labels(&days, today);
    let mut rows = Vec::with_capacity(groups.len() * 2);
    for (idx, (group, label)) in groups.into_iter().zip(labels).enumerate() {
        let key = format!("{idx}_{}", group[0].timestamp);
        if let Some(label) = label {
            rows.push(DmThreadRow::Day {
                key: format!("day-{key}"),
                label,
            });
        }
        rows.push(DmThreadRow::Group {
            key,
            messages: group,
        });
    }
    rows
}

/// Consecutive DMs from one side, at most five minutes apart and on one
/// local day (`day_of`), as one group: the same rule the room history groups
/// by. The thread is in timestamp order; a DM older than the one before it
/// starts a group rather than joining on a negative gap. Times are clamped
/// ([`shown_dm_secs`]).
fn dm_groups(
    messages: &[RenderedDm],
    day_of: impl Fn(u64) -> chrono::NaiveDate,
    now_secs: u64,
) -> Vec<Vec<RenderedDm>> {
    const GROUP_WINDOW_SECS: u64 = 5 * 60;
    let shown = |m: &RenderedDm| shown_dm_secs(m.timestamp, now_secs);
    let mut groups: Vec<Vec<RenderedDm>> = Vec::new();
    for m in messages {
        let joins = groups.last().and_then(|g| g.last()).is_some_and(|last| {
            let (at, before) = (shown(m), shown(last));
            last.outgoing == m.outgoing
                && at >= before
                && at - before < GROUP_WINDOW_SECS
                && day_of(at) == day_of(before)
        });
        if joins {
            groups
                .last_mut()
                .expect("joins implies a group")
                .push(m.clone());
        } else {
            groups.push(vec![m.clone()]);
        }
    }
    groups
}

/// One DM as a row of the thread, laid out like a room message
/// (`.msg-row`): the avatar and a name + time header on a group's first row,
/// the time in the gutter on hover after that, and your own rows tinted.
#[component]
fn DmRow(
    message: RenderedDm,
    first: bool,
    author: String,
    /// The author's member-ID tag when their name collides (freenet/river#1213).
    author_tag: Option<String>,
    hue: Option<u16>,
) -> Element {
    // The full stamp on hover; the row shows the time of day, as a room does.
    // Both clamped like the grouping, so a far-future stamp never shows.
    let shown = shown_dm_secs(message.timestamp, unix_now_secs());
    let ts_full = format_local_time(shown);
    let ts_label = crate::util::format_utc_as_local_time((shown as i64).saturating_mul(1000));
    let body = match message.kind {
        BodyKind::Plaintext => {
            // Reuse the room-message linkify path so pasted URLs (notably
            // invite links shared via DM — see #252) render as clickable
            // anchors, and Freenet web-contract URLs get host-stripped to
            // a same-origin path the recipient's gateway can serve. The
            // `prose` wrapper matches the room's message body so
            // multi-paragraph bodies don't collapse to a single block.
            let body_html = crate::components::conversation::message_to_html(&message.body);
            rsx! {
                div {
                    "data-testid": "dm-body",
                    class: "prose prose-sm max-w-[76ch] text-[15px] leading-[22px] text-text-message break-words",
                    dangerous_inner_html: "{body_html}",
                }
            }
        }
        BodyKind::Placeholder => {
            rsx! {
                div {
                    "data-testid": "dm-body",
                    class: "max-w-[76ch] text-[13px] italic text-text-muted",
                    "{message.body}"
                }
            }
        }
        BodyKind::Invite(card) => {
            // Inset card. The Accept button decodes the CBOR-encoded
            // `Invitation` payload and hands off to `present_invitation`,
            // which is the same entry point the URL-bar accept flow uses.
            // Already-member rooms disable the button and relabel it.
            //
            // Deref the box at the boundary so `DmInviteCard`'s prop
            // type stays the unboxed `InviteCardData` — the box exists
            // purely to satisfy `clippy::large_enum_variant` on
            // `BodyKind`.
            let card: InviteCardData = *card;
            rsx! {
                DmInviteCard { card: card }
            }
        }
        BodyKind::SentInvite(sent) => {
            let sent: SentInviteData = *sent;
            rsx! {
                DmSentInviteCard { sent: sent }
            }
        }
    };
    let initials = crate::components::conversation::avatar::initials(&author);
    let avatar_class = format!(
        "msg-avatar{}{}",
        if hue.is_some() {
            " msg-avatar-hued"
        } else {
            ""
        },
        if message.outgoing {
            " msg-avatar-self"
        } else {
            ""
        },
    );
    let name_class = if message.outgoing {
        "text-link"
    } else {
        "text-text"
    };
    rsx! {
        div {
            "data-testid": "dm-row",
            "data-message-self": "{message.outgoing}",
            class: "msg-row dm-row",
            div { class: "msg-gutter",
                if first {
                    div {
                        "aria-hidden": "true",
                        class: "{avatar_class}",
                        style: crate::components::conversation::avatar::avatar_style(hue),
                        "{initials}"
                    }
                } else {
                    span { class: "msg-gutter-time", title: "{ts_full}", "{ts_label}" }
                }
            }
            div { class: "min-w-0",
                if first {
                    div { "data-testid": "dm-group-header", class: "flex flex-wrap items-baseline gap-x-2 mb-0.5 leading-5",
                        span { class: "text-[15px] font-bold [overflow-wrap:anywhere] {name_class}", "{author}"
                            if let Some(tag) = author_tag.as_deref() {
                                {crate::components::members::member_id_tag("dm-author-id-tag", &author, tag)}
                            }
                        }
                        span { class: "text-xs text-text-muted tabular-nums", title: "{ts_full}", "{ts_label}" }
                    }
                }
                {body}
            }
        }
    }
}

/// Inbound invite-DM card. Decodes the CBOR `Invitation` payload on
/// Accept and routes through [`present_invitation`] — the same entry
/// point the URL-bar accept flow uses, so there's exactly one
/// invitation-accept code path. If the local user is already a member
/// of the target room, the Accept button is disabled and relabelled.
///
/// Pure-presentational: takes `InviteCardData` snapshotted by the
/// memo, so re-renders triggered by `decode_invitation_from_payload`
/// errors don't churn ROOMS subscriptions. All cross-component state
/// goes through `present_invitation` → `PRESENT_INVITATION_REQUEST` →
/// the `App` bridge effect, which sets `receive_invitation` and pops
/// the modal.
/// Both invite cards' chrome: a quiet card at the body's start, no wider
/// than the body's measure.
const INVITE_CARD_CLASS: &str =
    "mt-1 max-w-[min(100%,52ch)] rounded-lg border border-border bg-surface p-3 space-y-2";
/// The cards' small-caps label.
const INVITE_CARD_EYEBROW_CLASS: &str =
    "flex items-center gap-2 text-[10.5px] font-semibold uppercase tracking-wide text-text-muted";

#[component]
fn DmInviteCard(card: InviteCardData) -> Element {
    let room_label = card.room_label.clone();
    let card_state = card.card_state;
    let invitation_payload_bytes = card.payload.invitation_payload.clone();
    let expected_room = card.payload.room_owner_vk;
    let personal_message = card.personal_message.clone();

    // Local error string for "couldn't decode" — surfaced inline rather
    // than dropping into a toast so the user has context (the card is
    // right above the message that caused the failure). Empty by default.
    let mut accept_error: Signal<Option<String>> = use_signal(|| None);

    let accept_label = match card_state {
        InviteCardState::AlreadyMember => "Already a member",
        InviteCardState::Banned => "You're banned from this room",
        InviteCardState::Joinable => "Accept invitation",
    };
    let button_class = match card_state {
        InviteCardState::AlreadyMember => {
            "px-3 py-1.5 text-sm rounded-lg bg-surface text-text-muted cursor-not-allowed"
        }
        InviteCardState::Banned => {
            // Destructive-tinted disabled button. `cursor-not-allowed`
            // mirrors the AlreadyMember styling so the affordance is
            // identical (the button doesn't act); the red tint
            // communicates the failure mode.
            "px-3 py-1.5 text-sm rounded-lg bg-error-bg text-danger border border-danger cursor-not-allowed"
        }
        InviteCardState::Joinable => {
            "px-3 py-1.5 text-sm rounded-lg bg-surface hover:bg-surface-hover border border-border-hover text-text transition-colors"
        }
    };
    let is_disabled = !matches!(card_state, InviteCardState::Joinable);

    let on_accept = move |_| {
        if is_disabled {
            return;
        }
        accept_error.set(None);
        match decode_invitation_from_payload(&invitation_payload_bytes, &expected_room) {
            Ok(invitation) => {
                info!("DM invite card: accept → present_invitation");
                present_invitation(invitation);
            }
            Err(e) => {
                warn!("DM invite card: decode failed: {}", e);
                accept_error.set(Some(format!("Couldn't open invitation: {}", e)));
            }
        }
    };

    rsx! {
        // A quiet card in the content column: a hairline and the raised
        // surface, no accent fill (the design keeps the accent for text,
        // links and focus).
        div {
            "data-testid": "dm-invite-card",
            class: "{INVITE_CARD_CLASS}",
            // Subtle banner label so the recipient knows at a glance
            // this is structured (vs prose).
            div { class: "{INVITE_CARD_EYEBROW_CLASS}",
                span { "Invitation" }
            }
            div { class: "text-sm text-text",
                "Invitation to "
                span { class: "font-semibold", "{room_label}" }
            }
            if let Some(msg) = personal_message.as_ref() {
                // Render the personal message as plain text — no markdown
                // pass, matching the conservative Placeholder path. Inside
                // a card we keep typography minimal so the Accept button
                // remains the primary visual anchor.
                div { class: "text-xs text-text-muted whitespace-pre-wrap break-words",
                    "{msg}"
                }
            }
            if let Some(err) = accept_error.read().as_ref() {
                div { class: "text-xs text-danger", "{err}" }
            }
            div { class: "flex justify-end pt-1",
                button {
                    class: "{button_class}",
                    disabled: is_disabled,
                    onclick: on_accept,
                    "{accept_label}"
                }
            }
        }
    }
}

/// The local user's own sent invitation, rendered as the outbound twin of
/// [`DmInviteCard`].
///
/// The same quiet card, in the row's content column, so a thread reads as
/// one conversation. Two differences follow from it being the sender's own
/// message: no Accept button, because you cannot accept your own invitation,
/// and a past-tense eyebrow. Direction comes from the row (your avatar and
/// name, the own-row tint), as for any other DM.
///
/// It names no room — see [`SentInviteData`]. Before this existed the same
/// message rendered as the raw string `"[Invitation]"` in a plain message.
#[component]
fn DmSentInviteCard(sent: SentInviteData) -> Element {
    let note = sent.note.clone();

    rsx! {
        div {
            "data-testid": "dm-sent-invite-card",
            class: "{INVITE_CARD_CLASS}",
            div { class: "{INVITE_CARD_EYEBROW_CLASS}",
                span { "Invitation sent" }
            }
            if let Some(msg) = note.as_ref() {
                div { class: "text-sm text-text-message whitespace-pre-wrap break-words", "{msg}" }
            }
        }
    }
}

/// Decode the CBOR-encoded `Invitation` carried inside an `InvitePayload`
/// and validate that its inner `invitation.room` matches the payload's
/// outer `room_owner_vk` (per `dm_body.rs`'s documented invariant).
/// Mismatches are rejected so a malicious sender can't construct a card
/// labelled with one room and an Accept payload that joins a different
/// room.
///
/// Pulled out as a pure function so the regression test
/// `decode_invitation_rejects_room_mismatch` doesn't have to touch any
/// signal wiring.
fn decode_invitation_from_payload(
    bytes: &[u8],
    expected_room: &VerifyingKey,
) -> Result<Invitation, String> {
    let invitation: Invitation = ciborium::de::from_reader(bytes)
        .map_err(|e| format!("invitation payload not valid CBOR: {}", e))?;
    if &invitation.room != expected_room {
        return Err("invitation's room key doesn't match the card's room key".into());
    }
    Ok(invitation)
}

fn resolve_peer_vk(
    room_data: &crate::room_data::RoomData,
    owner_vk: VerifyingKey,
    peer: MemberId,
) -> Option<VerifyingKey> {
    let owner_id = MemberId::from(&owner_vk);
    if peer == owner_id {
        return Some(owner_vk);
    }
    room_data
        .room_state
        .members
        .members
        .iter()
        .find(|m| m.member.id() == peer)
        .map(|m| m.member.member_vk)
}

fn short_member_id(id: &MemberId) -> String {
    id.to_string().chars().take(8).collect()
}

/// Short base58 prefix for a room owner verifying key, used when the
/// local user isn't already a member of the target room (and so has no
/// configured display name to surface). Matches the CLI's
/// `format_dm_body_for_cli` convention so UI / CLI users see the same
/// short identifier for the same room.
fn short_vk_prefix(vk: &VerifyingKey) -> String {
    bs58::encode(vk.as_bytes())
        .into_string()
        .chars()
        .take(8)
        .collect()
}

fn unix_now() -> u64 {
    // `SystemTime::now()` panics on `wasm32-unknown-unknown` (the JS
    // platform-time stub is not implemented). Route through
    // `crate::util::get_current_system_time` which uses the
    // `wasm_bindgen` `Date.now()` shim on Wasm and `SystemTime::now()` on
    // native.
    crate::util::get_current_system_time()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_local_time(unix_secs: u64) -> String {
    let datetime = SystemTime::UNIX_EPOCH
        .checked_add(std::time::Duration::from_secs(unix_secs))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let dt: chrono::DateTime<chrono::Utc> = datetime.into();
    let local: chrono::DateTime<chrono::Local> = dt.into();
    local.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// What the DM read rule needs to mark the open thread seen
/// from any of its triggers, raw DOM callbacks included.
#[derive(Clone)]
// Only `check` reads the thread, and it needs the DOM.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
struct ThreadSeenWitness {
    room: VerifyingKey,
    peer: MemberId,
    /// The newest inbound DM the thread's last render showed (0: none).
    newest_inbound_ts: Rc<std::cell::Cell<u64>>,
}

impl ThreadSeenWitness {
    /// Mark the thread seen up to its newest inbound DM if the reader can see
    /// the end of the thread right now (`HistoryDom::end_seen`); the rule is
    /// in `.claude/rules/history-scrolling.md`. Safe from a raw DOM callback:
    /// it reads no signal, and `mark_thread_read` defers its write and never
    /// moves backwards.
    ///
    /// Every caller runs while its thread is mounted, so the DOM ids it reads
    /// are this thread's.
    #[cfg(target_arch = "wasm32")]
    fn check(&self) {
        let ts = self.newest_inbound_ts.get();
        if ts == 0 || !DM_HISTORY.end_seen() {
            return;
        }
        crate::components::direct_messages::mark_thread_read(self.room, self.peer, ts);
    }
}

/// The outcome of the thread's `ROOMS` read.
enum RoomRead<V> {
    /// The read failed because `ROOMS` was borrowed: transient, retried by the
    /// nudge.
    Contended,
    /// The thread's room is no longer loaded.
    Gone,
    /// The thread, built from a successful read.
    Read(V),
}

/// What the thread shows after a `ROOMS` read, given `last`, its last good
/// view, which this updates. A contended read keeps showing `last` rather than
/// unmounting the thread, which would drop its draft and the reader's place
/// (`.claude/rules/dioxus-signal-safety.md`); a room that is gone clears it.
fn next_view<V: Clone>(last: &mut Option<V>, read: RoomRead<V>) -> Option<V> {
    match read {
        RoomRead::Contended => last.clone(),
        RoomRead::Gone => {
            *last = None;
            None
        }
        RoomRead::Read(view) => {
            *last = Some(view.clone());
            Some(view)
        }
    }
}

/// Pure helper: merge an incoming DM_DRAFT body into whatever the user
/// has already typed into the composer. If the existing draft is empty
/// (or whitespace-only), the new body replaces it entirely; otherwise
/// the body is appended after a blank line so the user's text is
/// preserved.
///
/// Pinned by `merge_invite_into_draft_*` tests below. Pulled out as a
/// pure function so the regression test for issue freenet/river#267
/// ("Generating…" tab lockup) can verify the result *without* touching
/// the Dioxus signal subscription wiring — the bug was in the effect,
/// the merge logic itself is fine and worth keeping testable.
fn merge_invite_into_draft(existing: &str, body: &str) -> String {
    if existing.trim().is_empty() {
        body.to_string()
    } else {
        format!("{}\n\n{}", existing.trim_end(), body)
    }
}

#[cfg(test)]
mod tests {

    mod grouping {
        use super::super::*;
        use chrono::NaiveDate;

        fn dm(outgoing: bool, timestamp: u64) -> RenderedDm {
            RenderedDm {
                outgoing,
                timestamp,
                body: format!("at {timestamp}"),
                kind: BodyKind::Plaintext,
                token: PurgeToken([0; 16]),
            }
        }

        /// Days of 100,000 s, so a test can cross midnight on purpose.
        fn day(ts: u64) -> NaiveDate {
            NaiveDate::from_ymd_opt(2026, 10, 1).unwrap() + chrono::Days::new(ts / 100_000)
        }

        /// A clock far past every test stamp, so nothing is clamped.
        const NOW: u64 = 10_000_000;

        fn shape(groups: &[Vec<RenderedDm>]) -> Vec<Vec<u64>> {
            groups
                .iter()
                .map(|g| g.iter().map(|m| m.timestamp).collect())
                .collect()
        }

        #[test]
        fn the_five_minute_window_is_exclusive() {
            let base = 1_000;
            for (gap, joins) in [(299, true), (300, false), (301, false)] {
                let groups = dm_groups(&[dm(false, base), dm(false, base + gap)], day, NOW);
                assert_eq!(groups.len(), if joins { 1 } else { 2 }, "a {gap} s gap");
            }
        }

        #[test]
        fn a_change_of_sender_starts_a_group() {
            let groups = dm_groups(
                &[dm(false, 10), dm(true, 20), dm(true, 30), dm(false, 40)],
                day,
                NOW,
            );
            assert_eq!(shape(&groups), vec![vec![10], vec![20, 30], vec![40]]);
        }

        #[test]
        fn an_out_of_order_dm_starts_a_group() {
            let groups = dm_groups(&[dm(false, 500), dm(false, 400)], day, NOW);
            assert_eq!(shape(&groups), vec![vec![500], vec![400]]);
        }

        #[test]
        fn no_dms_no_groups() {
            assert!(dm_groups(&[], day, NOW).is_empty());
            assert!(dm_thread_rows(&[], day, day(0), NOW).is_empty());
        }

        #[test]
        fn a_group_never_spans_midnight() {
            let groups = dm_groups(&[dm(false, 99_990), dm(false, 100_010)], day, NOW);
            assert_eq!(groups.len(), 2);
        }

        /// A sender's clock running ahead is clamped to now plus the
        /// tolerance, for grouping and the day break, as in a room.
        #[test]
        fn a_future_stamp_is_clamped() {
            let now = 100_010;
            // An hour ahead joins the DM sent a moment ago, under today.
            let dms = [dm(false, now - 5), dm(false, now + 3_600)];
            let rows = dm_thread_rows(&dms, day, day(now), now);
            assert_eq!(rows.len(), 2, "one break, one group");
            assert!(matches!(&rows[0], DmThreadRow::Day { label, .. } if label == "Today"));
            assert!(matches!(&rows[1], DmThreadRow::Group { messages, .. } if messages.len() == 2));
            // Within the tolerance it is left alone.
            assert_eq!(shown_dm_secs(now + 60, now), now + 60);
            assert_eq!(shown_dm_secs(now + 61, now), now + 60);
        }

        /// A stamp at or past 2^63 is not read as a negative time (1970).
        #[test]
        fn a_huge_stamp_is_dated_today() {
            let now = 100_010;
            for stamp in [1u64 << 63, u64::MAX] {
                let rows = dm_thread_rows(&[dm(true, stamp)], day, day(now), now);
                assert!(
                    matches!(&rows[0], DmThreadRow::Day { label, .. } if label == "Today"),
                    "{stamp}"
                );
                assert_eq!(shown_dm_secs(stamp, now), now + 60);
            }
        }

        #[test]
        fn each_day_gets_one_break_above_its_first_group() {
            let dms = [
                dm(false, 10),
                dm(true, 50_000),
                dm(false, 100_010),
                dm(false, 100_020),
            ];
            let rows = dm_thread_rows(&dms, day, day(100_000), NOW);
            let labels: Vec<String> = rows
                .iter()
                .map(|r| match r {
                    DmThreadRow::Day { label, .. } => format!("day {label}"),
                    DmThreadRow::Group { messages, .. } => format!("group of {}", messages.len()),
                })
                .collect();
            assert_eq!(
                labels,
                vec![
                    "day Yesterday",
                    "group of 1",
                    "group of 1",
                    "day Today",
                    "group of 2"
                ]
            );
        }
    }

    /// This file's production source with whitespace stripped, cut at the test
    /// module so the needles below cannot match themselves.
    ///
    /// Caveat for every pin built on it: whitespace is stripped, comments are
    /// NOT. Commenting a call out therefore leaves the needle intact and the
    /// pin green while the behaviour is dead — the realistic path being
    /// "commented it out while debugging and forgot". Verified against
    /// `note_outbound_send(room, peer)`. This is the shape of every source pin
    /// in this file, not a property of any one of them; treat a green pin as
    /// evidence the text is present, not that the code runs.
    fn dm_thread_production_source() -> String {
        let raw = include_str!("dm_thread_modal.rs");
        let cut = raw
            .find("mod tests {")
            .expect("this file must have a `mod tests {`");
        raw[..cut].chars().filter(|c| !c.is_whitespace()).collect()
    }

    /// The in-thread "Invite to a room" entry point. The render path ends in
    /// `rsx!` and a `GlobalSignal` write, so no native test can click it —
    /// these pins are the only thing standing between a refactor and a button
    /// that silently does nothing.
    #[test]
    fn the_share_invite_button_opens_the_picker_for_this_thread() {
        let src = dm_thread_production_source();
        assert!(
            src.contains("open_invite_via_dm_picker(room,peer)"),
            "the DM thread's invite button must open the picker for THIS \
             thread's (room, peer) — passing anything else would invite the \
             wrong person, or into the wrong room's DM"
        );
        // Going through the helper is what keeps the GlobalSignal write behind
        // `defer()`, as `.claude/rules/dioxus-signal-safety.md` requires of an
        // event handler. A raw write here would be a re-entrancy hazard.
        assert!(
            !src.contains("*INVITE_VIA_DM_PICKER.write()"),
            "write INVITE_VIA_DM_PICKER through `open_invite_via_dm_picker`, \
             which defers; a raw write in an event handler can re-enter"
        );
        assert!(
            src.contains("\"data-testid\":\"dm-thread-share-invite-button\""),
            "the invite control must keep its stable test id"
        );
    }

    /// Send stays the primary action: the accent icon in the composer box
    /// (no solid fill anywhere since the redesign), and the invite control stays a bare
    /// text link — no background, border or button padding. Ian asked for
    /// smaller and less prominent than Send twice; a bordered same-height
    /// button beside Send was rejected for reading as MORE prominent.
    #[test]
    fn the_share_invite_button_stays_less_prominent_than_send() {
        let src = dm_thread_production_source();
        assert!(
            src.contains("\"Shareinvite\""),
            "the invite control's label changed; keep this pin in step with it"
        );
        assert!(
            src.contains("\"data-testid\":\"dm-send-button\",class:\"flex-shrink-0mb-1inline-flexitems-centerjustify-centerw-9h-9rounded-lgtext-link"),
            "Send stopped being the composer box's accent icon, the primary action"
        );
        // The window is bounded by the button's own label, so it cannot
        // silently slide onto neighbouring markup if this block shrinks.
        let after_testid = src
            .split_once("\"data-testid\":\"dm-thread-share-invite-button\"")
            .expect("the invite button is present")
            .1;
        let invite_block = after_testid
            .split_once("\"Shareinvite\"")
            .expect("the invite button's label closes its block")
            .0;
        // It must carry NO background, border or padding — a bare text link,
        // the same treatment as "Delete their messages". A bordered,
        // same-height button next to Send competes with it (and reads as more
        // prominent, the label being wider), which is the opposite of what
        // this control is for.
        for heavy in ["bg-accent", "bg-surface", "border-border", "px-3", "py-2"] {
            assert!(
                !invite_block.contains(heavy),
                "the invite control picked up `{heavy}`; it must stay a bare \
                 text link, smaller and quieter than Send"
            );
        }
        assert!(
            invite_block.contains("text-xs"),
            "the invite control left the small bare-text weight it shares \
             with \"Delete their messages\""
        );
        // …but it must NOT be presented identically to the destructive
        // action. They are opposites — one offers access, the other destroys
        // messages — and a hover-only distinction is invisible on touch.
        //
        // Pinned on the two class strings directly rather than by slicing to
        // the delete button's label: `"Delete their messages"` first appears
        // in this file's MODULE DOC COMMENT, and this scrape strips whitespace
        // but not comments, so a `split_once` on the label silently cut at
        // line 2 and made the assertion unreachable.
        assert!(
            src.contains("class:\"text-xstext-text-mutedhover:text-dangertransition-colors\""),
            "the delete control stopped being the recessive muted-until-hover one"
        );
        assert!(
            invite_block.contains("text-link") && !invite_block.contains("text-text-muted"),
            "the invite control now renders identically to the destructive \
             \"Delete their messages\"; give it its own resting colour so the \
             two are not a matched pair"
        );
    }

    /// The invite control must not sit in the composer row. Beside Send it
    /// eats horizontal space the message box needs — measured at ~90px of
    /// textarea at phone widths — and competes with the modal's primary
    /// action. It belongs in the footer row with the other secondary action.
    ///
    /// Anchored on the FOOTER ROW, not on Send. An earlier version asserted
    /// `invite > send`, which only forbade the slot between the textarea and
    /// Send: moving the button into the composer row on the far side of Send
    /// left every pin green while re-creating exactly the regression this
    /// exists to prevent.
    #[test]
    fn the_share_invite_button_is_not_in_the_composer_row() {
        let src = dm_thread_production_source();
        let footer_row = src
            .find("class:\"flexflex-wrapjustify-betweenitems-centergap-x-3gap-y-1pt-1\"")
            .expect("the footer row is present");
        let invite = src
            .find("\"data-testid\":\"dm-thread-share-invite-button\"")
            .expect("the invite button is present");
        assert!(
            invite > footer_row,
            "the invite control moved out of the footer row and back up into \
             the composer, where it takes width from the message box"
        );
        // Belt and braces: it must also come after Send, so it cannot end up
        // between the textarea and Send either.
        let send = src
            .find("onclick:move|_|do_send(),title:\"Send\",\"aria-label\":\"Send\"")
            .expect("the Send button is present");
        assert!(invite > send, "the invite control is ahead of Send");
    }

    /// An invitation IS an outbound DM, so the contract rejects it for the
    /// same reason it rejects a message to a departed peer. The control must
    /// therefore be disabled in lockstep with Send, rather than letting the
    /// user through the whole picker flow to fail at the end.
    #[test]
    fn the_share_invite_button_is_disabled_when_send_is() {
        let src = dm_thread_production_source();
        let after_testid = src
            .split_once("\"data-testid\":\"dm-thread-share-invite-button\"")
            .expect("the invite button is present")
            .1;
        let invite_block = after_testid
            .split_once("\"Shareinvite\"")
            .expect("the invite button's label closes its block")
            .0;
        assert!(
            invite_block.contains("disabled:!peer_still_member"),
            "the invite control is enabled for a peer who has left the room, \
             while Send is disabled for exactly that case"
        );
    }

    /// Sending from the picker must scroll an open thread to the new message,
    /// like the composer's own send. The app-wide toast confirms the send;
    /// bumping `OUTBOUND_SENDS` is what scrolls an open thread to the
    /// invitation, so a reader scrolled up in it sees what was sent.
    #[test]
    fn a_structured_send_bumps_the_outbound_scroll_counter() {
        let raw = include_str!("../direct_messages.rs");
        let cut = raw
            .find("mod tests {")
            .expect("direct_messages.rs must have a `mod tests {`");
        let src: String = raw[..cut].chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            src.contains("dm_thread_modal::note_outbound_send(room,peer)"),
            "send_structured_dm stopped bumping the outbound scroll counter, \
             so a thread scrolled up when an invite is sent from it stays \
             away from the sent invitation"
        );
    }

    /// A sent invite must render as the outbound twin of the recipient's card
    /// rather than the bare `[Invitation]` text it used to show.
    #[test]
    fn a_sent_invite_renders_as_a_card_without_an_accept_button() {
        let src = dm_thread_production_source();
        assert!(
            src.contains("parse_outbound_invite_summary(&plaintext)"),
            "the outbound branch stopped recognising sent invites, so they \
             render as the literal text `[Invitation]` again"
        );
        // The sender's card must not offer to accept their own invitation.
        // Bounded by the component's own closing marker rather than a char
        // count: a fixed window slides onto neighbouring code if this
        // component ever shrinks, and would then fail for an unrelated reason.
        let card = src
            .split_once("fnDmSentInviteCard")
            .expect("the sent-invite card component is present")
            .1;
        let card = card
            .split_once("///")
            .map(|(before, _)| before)
            .unwrap_or(card);
        assert!(
            !card.contains("present_invitation") && !card.contains("Acceptinvitation"),
            "the sender's own invite card must not carry an Accept button"
        );
        // Rows, not bubbles: both cards sit in the content column, in the
        // same quiet chrome, never aligned to a side.
        assert!(
            card.contains("INVITE_CARD_CLASS") && !card.contains("self-end"),
            "the sent card shares the inbound card's chrome and alignment"
        );
    }

    /// Issue freenet/river#526: the archive clock is INBOUND-only, so an
    /// outbound send no longer revives an archived thread through the
    /// timestamp filter. The unconditional `unhide_dm_thread` call in
    /// `do_send` is now the ONLY mechanism that does, which makes it
    /// load-bearing rather than belt-and-braces.
    ///
    /// Routing it through the cutoff-gated `unhide_dm_thread_if_dm_is_newer`
    /// (the "consistency" refactor) would make replying stop reviving
    /// archived threads entirely, with a green suite: at that moment the
    /// thread's inbound clock is by construction at or below the cutoff.
    #[test]
    fn outbound_send_keeps_the_unconditional_unhide() {
        let raw = include_str!("dm_thread_modal.rs");
        let cut = raw
            .find("mod tests {")
            .expect("this file must have a `mod tests {`");
        let src: String = raw[..cut].chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            !src.contains(&format!("{}{}", "unhide_dm_thread_if_dm_is_newer", "(")),
            "the outbound send must NOT use the cutoff-gated unhide (#526) - \
             replying would silently stop reviving archived threads."
        );
        assert_eq!(
            src.matches(&format!("{}{}", "unhide_dm_thread", "("))
                .count(),
            1,
            "the outbound send must keep calling the unconditional \
             unhide_dm_thread (#526); it is the only remaining mechanism that \
             revives an archived thread on reply."
        );
    }
    /// The DM send path in this file must NOT carry a client-side per-pair cap
    /// guard.
    ///
    /// It used to block at `MAX_DM_MESSAGES_PER_PAIR` because the contract's
    /// cap was first-come-wins and silently discarded the arrival. The cap is
    /// newest-N now, so a send at the cap succeeds (evicting the pair's oldest).
    /// Re-adding a block here would leave the user unable to send for a purely
    /// client-side reason and make the contract fix invisible — and this is the
    /// UI, so that is nearly the whole population.
    ///
    /// Source-scrape rather than behavioural: the send path needs a Dioxus
    /// runtime and a live node. Three deliberate choices:
    ///
    /// * **Whole non-test body, not one function.** The CLI's equivalent pin was
    ///   first written scoped to `execute_send` while the guard actually lived
    ///   in `deliver_dm`, so it passed while the guard sat untouched. Scope-by-
    ///   function is how these go vacuous.
    /// * **Cut at `mod tests`** so this comment and the assertion below cannot
    ///   satisfy their own check. Verified: this file has exactly ONE
    ///   `mod tests`, and it is the real module — the cut point resolving
    ///   correctly is a property of the file, not a guarantee of the technique.
    /// * **BOTH symbols**, not just `pair_message_count`. Neither has any
    ///   legitimate non-test use left in this file, so keying on
    ///   `MAX_DM_MESSAGES_PER_PAIR` too also catches a hand-rolled
    ///   `.filter(..).count() >= MAX_DM_MESSAGES_PER_PAIR`, which a
    ///   symbol-only pin would miss. (The CLI pin cannot do this — it uses the
    ///   constant legitimately for outbound-cache pruning.)
    ///
    /// Residual limitation: a guard that inlines the literal 100 and counts by
    /// hand still slips past. That is tolerated; every realistic re-add goes
    /// through one of these two symbols.
    #[test]
    fn dm_thread_modal_send_has_no_client_side_pair_cap_guard() {
        let src = include_str!("dm_thread_modal.rs");
        let body = crate::util::source_scan::production_only(src);
        for symbol in ["pair_message_count(", "MAX_DM_MESSAGES_PER_PAIR"] {
            assert!(
                !body.contains(symbol),
                "dm_thread_modal.rs references `{symbol}` outside its test module, which means a \
                 client-side per-pair DM cap guard has been re-added. The contract \
                 evicts the pair's oldest DM to admit a newer one now, so blocking \
                 the send here makes that fix invisible to UI users."
            );
        }
    }

    use super::*;

    #[test]
    fn merge_invite_into_draft_replaces_empty() {
        assert_eq!(merge_invite_into_draft("", "INVITE_URL"), "INVITE_URL");
    }

    #[test]
    fn merge_invite_into_draft_replaces_whitespace_only() {
        assert_eq!(
            merge_invite_into_draft("   \n  ", "INVITE_URL"),
            "INVITE_URL"
        );
    }

    #[test]
    fn merge_invite_into_draft_appends_after_user_text() {
        assert_eq!(
            merge_invite_into_draft("hello there", "INVITE_URL"),
            "hello there\n\nINVITE_URL"
        );
    }

    #[test]
    fn merge_invite_into_draft_trims_trailing_whitespace_before_appending() {
        assert_eq!(
            merge_invite_into_draft("hello there   \n", "INVITE_URL"),
            "hello there\n\nINVITE_URL"
        );
    }

    /// Issue freenet/river#267 regression: the merge is idempotent
    /// only when DM_DRAFT is cleared between effect runs. The effect
    /// itself enforces that, but if the clear ever regressed to a
    /// `defer()` and the effect re-fired before the clear ran, the
    /// merge would produce `"INVITE_URL\n\nINVITE_URL\n\nINVITE_URL"`
    /// instead. This test pins the math the effect's loop-guard
    /// depends on: re-applying the merge with the previous output as
    /// the existing draft keeps growing the string — i.e. the merge
    /// is NOT self-stable, so the synchronous clear in the effect is
    /// load-bearing.
    #[test]
    fn merge_invite_into_draft_is_not_self_stable_without_external_clear() {
        let body = "INVITE_URL";
        let first = merge_invite_into_draft("", body);
        let second = merge_invite_into_draft(&first, body);
        assert_ne!(
            first, second,
            "merge must NOT be idempotent on its own — \
            the effect's synchronous DM_DRAFT clear is the only thing preventing the loop"
        );
        let third = merge_invite_into_draft(&second, body);
        assert!(
            third.len() > second.len(),
            "string grows on each re-merge — \
            confirms #267's growth pattern"
        );
    }

    use ed25519_dalek::SigningKey;
    use river_core::room_state::member::{AuthorizedMember, Member, MemberId as MemberIdInner};

    fn fixed_signing(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn make_invitation(room_owner_sk: &SigningKey) -> Invitation {
        let room_owner_vk = room_owner_sk.verifying_key();
        let owner_id: MemberIdInner = (&room_owner_vk).into();
        let invitee_signing_key = fixed_signing(99);
        let invitee_vk = invitee_signing_key.verifying_key();
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: invitee_vk,
        };
        let authorized = AuthorizedMember::new(member, room_owner_sk);
        Invitation {
            room: room_owner_vk,
            invitee_signing_key,
            invitee: authorized,
            room_secrets: Vec::new(),
        }
    }

    fn encode_invitation_bytes(inv: &Invitation) -> Vec<u8> {
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(inv, &mut bytes).expect("encode invitation");
        bytes
    }

    /// Happy path: a well-formed CBOR `Invitation` whose inner room key
    /// matches the outer payload room key decodes into the same value
    /// it was encoded from.
    #[test]
    fn decode_invitation_accepts_well_formed_matching_card() {
        let room_owner_sk = fixed_signing(1);
        let invitation = make_invitation(&room_owner_sk);
        let bytes = encode_invitation_bytes(&invitation);
        let decoded =
            decode_invitation_from_payload(&bytes, &room_owner_sk.verifying_key()).expect("ok");
        assert_eq!(decoded.room, invitation.room);
        assert_eq!(
            decoded.invitee.member.member_vk,
            invitation.invitee.member.member_vk
        );
    }

    /// Security-relevant: the card's outer `room_owner_vk` MUST match
    /// the embedded invitation's `room` field. A sender that lies about
    /// the destination (card says "Room A" but the embedded Invitation
    /// joins Room B) is rejected. Pinned because the only thing
    /// stopping that attack from confusing users is this check.
    #[test]
    fn decode_invitation_rejects_room_mismatch() {
        let room_owner_sk = fixed_signing(1);
        let attacker_sk = fixed_signing(2);
        let invitation = make_invitation(&room_owner_sk);
        let bytes = encode_invitation_bytes(&invitation);
        // Caller passes `attacker_sk.verifying_key()` as the "expected"
        // room — i.e. the card claimed it was for Room B but the
        // payload is actually for Room A. Must reject.
        let result = decode_invitation_from_payload(&bytes, &attacker_sk.verifying_key());
        assert!(result.is_err(), "mismatched room must be rejected");
    }

    /// Garbage bytes that don't even parse as CBOR fail cleanly with
    /// an error string the UI can surface, not a panic. Pinned because
    /// the Accept button's error-surfacing depends on this returning
    /// `Err`, not unwinding.
    #[test]
    fn decode_invitation_rejects_invalid_cbor() {
        let room_owner_sk = fixed_signing(1);
        let bytes = vec![0xff, 0xff, 0xff, 0xff];
        let result = decode_invitation_from_payload(&bytes, &room_owner_sk.verifying_key());
        assert!(result.is_err(), "invalid CBOR must be rejected");
    }

    /// Empty bytes — defensive guard. CBOR allows the empty sequence
    /// for some shapes but not for our struct.
    #[test]
    fn decode_invitation_rejects_empty_bytes() {
        let room_owner_sk = fixed_signing(1);
        let result = decode_invitation_from_payload(&[], &room_owner_sk.verifying_key());
        assert!(result.is_err(), "empty payload must be rejected");
    }

    /// Pin the prefix length for [`short_vk_prefix`] — the card's label
    /// for "not-yet-a-member" rooms is "Room <8-char prefix>", and
    /// the CLI uses the same convention so users see the same string
    /// for the same room.
    #[test]
    fn short_vk_prefix_is_eight_chars() {
        let vk = fixed_signing(7).verifying_key();
        let prefix = short_vk_prefix(&vk);
        assert_eq!(prefix.chars().count(), 8);
    }

    // -----------------------------------------------------------------
    // Issue freenet/river#280 regression coverage:
    // `classify_invite_card_state` must distinguish "banned" from
    // "not-a-member" / "already-member" so the Accept button is
    // appropriately disabled with destructive copy when the local user
    // is banned. The previous `already_member = can_participate().is_ok()`
    // collapse rendered an ENABLED "Accept invitation" button for
    // banned users that would silently fail on submit.
    // -----------------------------------------------------------------

    /// `Some(Ok(()))` — local user IS a member of the target room.
    /// Card must read "Already a member".
    #[test]
    fn invite_card_state_classifies_already_member() {
        assert_eq!(
            classify_invite_card_state(Some(Ok(()))),
            InviteCardState::AlreadyMember,
        );
    }

    /// `Some(Err(UserBanned))` — local user is BANNED. Must NOT collapse
    /// to "Joinable" (the #280 bug); must distinguish from the
    /// not-a-member case so the card can render a clear disabled-with-
    /// reason state instead of an enabled-but-doomed-to-fail button.
    #[test]
    fn invite_card_state_classifies_banned() {
        assert_eq!(
            classify_invite_card_state(Some(Err(SendMessageError::UserBanned))),
            InviteCardState::Banned,
        );
    }

    /// `Some(Err(UserNotMember))` — room is loaded (observer-only) but
    /// the user can still join via the invite. Card stays joinable.
    #[test]
    fn invite_card_state_classifies_not_member_as_joinable() {
        assert_eq!(
            classify_invite_card_state(Some(Err(SendMessageError::UserNotMember))),
            InviteCardState::Joinable,
        );
    }

    /// `None` — room not loaded at all. Card stays joinable — the Accept
    /// flow will resolve the room on demand.
    #[test]
    fn invite_card_state_classifies_room_not_loaded_as_joinable() {
        assert_eq!(classify_invite_card_state(None), InviteCardState::Joinable,);
    }

    /// Explicit "banned must not collide with not-a-member" sanity
    /// check. Mirrors the issue title verbatim so a future refactor
    /// that re-merges the two states is caught by a test name match.
    #[test]
    fn invite_card_state_distinguishes_banned_from_not_a_member() {
        let banned = classify_invite_card_state(Some(Err(SendMessageError::UserBanned)));
        let not_member = classify_invite_card_state(Some(Err(SendMessageError::UserNotMember)));
        assert_ne!(
            banned, not_member,
            "Banned and UserNotMember must classify to distinct InviteCardStates (#280)"
        );
    }

    fn dm_key(timestamp: u64, token: u8) -> DmKey {
        DmKey {
            timestamp,
            token: PurgeToken([token; 16]),
        }
    }

    #[test]
    fn a_contended_room_read_keeps_the_last_view_and_a_gone_room_clears_it() {
        let mut last = None;
        assert_eq!(
            next_view(&mut last, RoomRead::Contended),
            None,
            "a read contended before any view has nothing to keep"
        );
        assert_eq!(next_view(&mut last, RoomRead::Read("first")), Some("first"));
        assert_eq!(
            next_view(&mut last, RoomRead::Contended),
            Some("first"),
            "a contended read unmounted the open thread"
        );
        assert_eq!(
            next_view(&mut last, RoomRead::Contended),
            Some("first"),
            "a second contended read lost the view the first one kept"
        );
        assert_eq!(
            next_view(&mut last, RoomRead::Read("second")),
            Some("second")
        );
        assert_eq!(
            next_view(&mut last, RoomRead::Contended),
            Some("second"),
            "a contended read showed a view older than the last good one"
        );
        assert_eq!(next_view(&mut last, RoomRead::Gone), None, "a gone room");
        assert_eq!(
            next_view(&mut last, RoomRead::Contended),
            None,
            "a contended read after the room went revived its thread"
        );
    }

    /// "Delete their messages" records the purged tokens as this device's
    /// own, so `RoomData::heal_own_purges` can re-sign them if a concurrent
    /// envelope from another device of the member wins without them.
    #[test]
    fn a_purge_records_its_tokens_as_own() {
        let raw = include_str!("dm_thread_modal.rs");
        let cut = raw
            .find("mod tests {")
            .expect("this file must have a `mod tests {`");
        let src: String = raw[..cut].chars().filter(|c| !c.is_whitespace()).collect();
        assert!(src.contains(&format!(
            "{}{}",
            "rd.apply_own_purge(envelope,", "purged_tokens)"
        )));
        assert!(src.contains(&format!("{}{}", "letpurged_tokens=", "tokens.clone();")));
    }

    #[test]
    fn a_purge_lowers_the_dm_baseline() {
        let recorded = std::cell::Cell::new(None);
        assert!(
            note_newest_dm(&recorded, Some(dm_key(500, 0))),
            "the first DM"
        );
        assert!(
            !note_newest_dm(&recorded, Some(dm_key(100, 0))),
            "a purge of the newest is not an arrival"
        );
        assert!(
            note_newest_dm(&recorded, Some(dm_key(200, 0))),
            "a DM below the purged one, above what is left"
        );
        assert!(
            !note_newest_dm(&recorded, None),
            "a purge that empties the thread"
        );
        assert!(
            note_newest_dm(&recorded, Some(dm_key(50, 0))),
            "the first DM after the thread was emptied"
        );
        assert!(
            !note_newest_dm(&recorded, Some(dm_key(50, 0))),
            "a re-render"
        );
    }
}
