//! Moving outbox entries (`outbox.rs`) through signing into `ROOMS`.
//!
//! Every signal write here runs in a clean execution context (inside
//! `crate::util::defer`), per `.claude/rules/dioxus-signal-safety.md`. The
//! `*_now` functions write directly and must be called from a deferred
//! closure; `discard` and `discard_failed_send` defer themselves.

use super::outbox::{NewMessage, PendingEntry, PendingKind, SigningWork, OUTBOX};
use super::send_ahead::{self, SentAhead};
use crate::components::app::ROOMS;
use crate::room_data::RoomData;
use dioxus::logger::tracing::{error, info, warn};
use dioxus::prelude::*;
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use freenet_scaffold::ComposableState;
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1Delta};

/// Add an entry to `room`'s outbox and start signing it. Returns the entry's
/// id. From a deferred closure only: a pending send renders from here, so
/// this is the write the user sees on Enter.
pub(crate) fn submit_now(
    room: VerifyingKey,
    kind: PendingKind,
    author_vk: VerifyingKey,
    messages: Vec<NewMessage>,
    fallback_key: Option<SigningKey>,
) -> u64 {
    let (id, work) = OUTBOX.with_mut(|o| o.enqueue_sealed(room, kind, author_vk, messages));
    start_signing(room, id, author_vk, work, fallback_key);
    id
}

/// The room's local fallback key and current secret (`(secret, version)`),
/// read without holding a `ROOMS` borrow afterwards.
fn room_signing_context(room: &VerifyingKey) -> (Option<SigningKey>, Option<([u8; 32], u32)>) {
    let rooms = ROOMS.peek();
    let Some(room_data) = rooms.map.get(room) else {
        return (None, None);
    };
    (
        room_data.signing_key().cloned(),
        room_data
            .get_secret()
            .map(|(secret, version)| (*secret, version)),
    )
}

/// Whether a page reload would lose a message the user can still act on
/// (`Outbox::has_unsent`). The outbox is memory only: the generation reload
/// treats this as the reader being busy, as it does a draft in the composer,
/// and a clicked reload waits for messages still signing. Unreadable means
/// "cannot tell": busy.
#[cfg(target_arch = "wasm32")]
pub(crate) fn has_unsent() -> bool {
    let (Ok(outbox), Ok(rooms)) = (OUTBOX.try_read(), ROOMS.try_read()) else {
        return true;
    };
    outbox.has_unsent(|room| rooms.map.get(room).and_then(|r| r.self_verifying_key()))
}

/// Whether any message is still being signed (`Outbox::has_unsent` with no
/// room shown): what a clicked reload waits for. Unreadable means busy.
#[cfg(target_arch = "wasm32")]
pub(crate) fn has_signing() -> bool {
    OUTBOX.try_read().map_or(true, |o| o.has_unsent(|_| None))
}

/// Drop everything the outbox keeps for `room`: the user left it. From a
/// deferred closure only.
///
/// Unconditional: a drained queue can still hold the room's sealed mark
/// (`Outbox::may_seal_at`), so "nothing waits" is no reason to skip it. A
/// leave is a single user action that already writes `ROOMS`, so the one
/// extra write costs nothing worth guarding against.
pub(crate) fn clear_room_now(room: VerifyingKey) {
    OUTBOX.with_mut(|o| o.clear_room(&room));
    super::message_input::clear_room_drafts(&room);
    crate::components::app::user_waits::clear_room_now(&room);
}

/// Drop a failed entry: the composer has taken the send back as its draft.
pub(crate) fn discard(room: VerifyingKey, id: u64) {
    crate::util::defer(move || {
        OUTBOX.with_mut(|o| o.discard(&room, id));
    });
}

/// Drop `author`'s failed send `id` in `room`: the user discarded it from the
/// notice the room shows instead of the composer (`failed_send_notice.rs`).
/// Deferred, and checked again when it runs, so a second click, an id that is
/// gone, or a send the composer has taken back since does nothing (and writes
/// no signal).
pub(crate) fn discard_failed_send(room: VerifyingKey, author: VerifyingKey, id: u64) {
    crate::util::defer(move || {
        if OUTBOX.peek().is_failed_send(&room, &author, id) {
            OUTBOX.with_mut(|o| o.discard_failed_send(&room, &author, id));
        }
    });
}

/// One delegate request per message, each in its own task, so a stalled one
/// does not delay the others' requests (their commits still wait their turn).
fn start_signing(
    room: VerifyingKey,
    id: u64,
    author_vk: VerifyingKey,
    work: SigningWork,
    fallback_key: Option<SigningKey>,
) {
    for (index, bytes) in work {
        let fallback_key = fallback_key.clone();
        crate::util::safe_spawn_local(async move {
            #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
            let injected_failure = {
                crate::test_hooks::message_sign_gate().await;
                crate::test_hooks::take_message_sign_failure()
            };
            #[cfg(not(all(
                target_arch = "wasm32",
                feature = "example-data",
                feature = "no-sync"
            )))]
            let injected_failure = false;

            let result = if injected_failure {
                Err("signing failed (test hook)".to_string())
            } else {
                crate::signing::sign_message_with_fallback(
                    room.to_bytes(),
                    bytes,
                    author_vk,
                    fallback_key,
                )
                .await
            };
            match &result {
                Ok((_, signer)) => {
                    crate::util::debug_log(&format!("[send] signed via {signer:?}"));
                    info!("Message {id} signed via {signer:?}");
                }
                Err(e) => {
                    crate::util::debug_log(&format!("[send] signing FAILED: {e}"));
                    warn!("Message {id} could not be signed: {e}");
                }
            }
            crate::util::defer(move || {
                let sent = match &result {
                    Ok((sig, _)) => send_ahead::try_send(room, id, index, *sig),
                    Err(_) => None,
                };
                if sent.is_some() {
                    // Let the update leave the page before the commit renders.
                    crate::util::defer(move || record_result_now(room, id, index, result, sent));
                } else {
                    record_result_now(room, id, index, result, None);
                }
            });
        });
    }
}

/// Record one signing result and commit what is now ready. `sent` is the update
/// that already went out with it, if one did.
fn record_result_now(
    room: VerifyingKey,
    id: u64,
    index: usize,
    result: Result<(Signature, crate::signing::MessageSigner), String>,
    sent: Option<SentAhead>,
) {
    #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
    crate::test_hooks::note_message_sign_recorded();
    OUTBOX.with_mut(|o| match result {
        Ok((sig, _)) => {
            #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
            let sig = crate::test_hooks::forge_if_requested(sig);
            o.record_signature(&room, id, index, sig)
        }
        Err(e) => o.record_failure(&room, id, e),
    });
    report_failed_actions_now(room);
    commit_ready_now(room, sent);
}

/// Commit, in order, every entry of `room` that is ready, in the same tick
/// that removes it from the outbox: the composer clears (or pending action
/// overlay drops) and the committed message shows in one render, so neither a
/// gap nor a duplicate shows. `sent` is the update that already carried them
/// to the node, if one did.
pub(crate) fn commit_ready_now(room: VerifyingKey, sent: Option<SentAhead>) {
    if !ROOMS.peek().map.contains_key(&room) {
        // Left (on any path) while these were signing: there is nowhere to
        // commit them or show them, so they go with the room.
        if OUTBOX.peek().has_room(&room) {
            warn!("Room left with unsent message(s); clearing room state");
        }
        clear_room_now(room);
        return;
    }
    // An identity import replaced the room's identity while these waited:
    // they are never committed (`apply_entry`) or shown under the new one.
    // The key is bound first so no `ROOMS` borrow is live during the write.
    let current = ROOMS
        .peek()
        .map
        .get(&room)
        .and_then(|r| r.self_verifying_key());
    if let Some(current) = current {
        if OUTBOX.peek().has_other_identities(&room, &current) {
            let dropped = OUTBOX.with_mut(|o| o.drop_other_identities(&room, &current));
            warn!(
                "Room identity replaced with {dropped} unsent message(s) from the old one; dropped"
            );
            crate::components::toast::show_toast(
                format!("{dropped} unsent message(s) or action(s) from your previous identity in this room were discarded"),
                None,
            );
        }
    }
    // Checked first so a result that commits nothing writes no signal.
    if !OUTBOX.peek().has_ready(&room) {
        return;
    }
    // An entry sealed under a secret the room has since rotated away from (a
    // join, prune or ban while it was signing) is sealed again under the
    // current secret and signed again, keeping its timestamp and its place;
    // one that cannot be is failed and passed over (`take_committable`).
    let (fallback_key, secret) = room_signing_context(&room);
    let (ready, resign) = OUTBOX.with_mut(|o| o.take_committable(&room, secret));
    for (id, author_vk, work) in resign {
        info!("Message {id}: the room's secret rotated while signing; sealed again");
        start_signing(room, id, author_vk, work, fallback_key.clone());
    }
    // A failed action (one that could not be sealed again) has no row.
    report_failed_actions_now(room);
    if ready.is_empty() {
        return;
    }
    // Own messages a newcomer's cap dropped in these applies (#1119), noted for
    // the composer; recorded below, outside the ROOMS write. Every action counts
    // toward the cap (a message, an edit, a delete, a reaction), so every one is
    // watched, not only sends.
    let sealed_floor = OUTBOX.peek().sealed_high(&room);
    let mut cap_dropped: Vec<super::newcomer_limit::OwnMessage> = Vec::new();
    let mut synced = None;
    let outcomes: Option<Vec<Result<(), String>>> = ROOMS.with_mut(|rooms| {
        let room_data = rooms.map.get_mut(&room)?;
        if let Some(sent) = sent.filter(|s| s.commit_to(room_data, &ready)) {
            synced = Some(sent);
            return Some(vec![Ok(()); ready.len()]);
        }
        Some(
            ready
                .iter()
                .map(|e| {
                    let before = room_data.is_self_provisional().then(|| {
                        let live = room_data
                            .self_member_id()
                            .map(|me| {
                                super::newcomer_limit::own_live_messages(
                                    &room_data.room_state.recent_messages,
                                    me,
                                )
                            })
                            .unwrap_or_default();
                        // What this entry itself deletes or edits is not offered as
                        // it was: the user just changed it.
                        let (deletes, edits) = entry_deletes_and_edits(e);
                        super::newcomer_limit::adjust_for_entry(live, &deletes, &edits)
                    });
                    let outcome = apply_entry_with_floor(room_data, e, sealed_floor);
                    if let (Some(before), Ok(()), Some(me)) =
                        (before, &outcome, room_data.self_member_id())
                    {
                        cap_dropped.extend(super::newcomer_limit::tracked_drops(
                            true,
                            super::newcomer_limit::allowance(
                                &room_data.room_state.configuration.configuration,
                            ),
                            &before,
                            &super::newcomer_limit::own_message_ids(
                                &room_data.room_state.recent_messages,
                                me,
                            ),
                        ));
                    }
                    outcome
                })
                .collect(),
        )
    });
    super::newcomer_limit::record_dropped(room, cap_dropped);
    if let Some(sent) = synced {
        sent.record_synced_now(&room);
    }
    let Some(outcomes) = outcomes else {
        // Unreachable: checked above, in the same synchronous call.
        warn!("Room left with {} unsent message(s); dropped", ready.len());
        return;
    };
    let mut any_applied = false;
    let mut lights_wait_dots = false;
    for (entry, outcome) in ready.into_iter().zip(outcomes) {
        match outcome {
            Ok(()) => {
                any_applied = true;
                lights_wait_dots |= entry.kind.lights_wait_dots();
                // The composer's send is done: it clears as the entry leaves
                // the outbox, and its conversation goes to the end.
                if matches!(entry.kind, PendingKind::Send { .. }) {
                    note_own_send_committed(room);
                }
            }
            Err(reason) => {
                error!("Failed to apply message delta: {reason}");
                crate::util::debug_log(&format!("[send] delta FAILED: {reason}"));
                match entry.kind {
                    PendingKind::Send { .. } => {
                        OUTBOX.with_mut(|o| o.restore_failed(room, entry, reason))
                    }
                    PendingKind::Action { label, .. } => action_failed_toast(label),
                }
            }
        }
    }
    if any_applied {
        crate::util::debug_log("[send] delta applied OK, marking NEEDS_SYNC");
        // Queued synchronously, here, so the reload protection it gives is
        // not delayed by a task hop.
        crate::components::app::mark_needs_sync(room);
    }
    if lights_wait_dots {
        // Only an edit or a delete lights the room's wait dots, and restarts
        // its cap; the feedback mark itself is deferred.
        crate::components::app::user_waits::mark_user_change(room);
    }
}

thread_local! {
    /// Rooms whose own send was admitted since `Conversation` last checked
    /// (`take_own_send_committed`). Keyed as a set so a background room's
    /// commit in the same frame cannot clobber the open room's scroll-to-end.
    static OWN_SEND_COMMITTED: std::cell::RefCell<std::collections::HashSet<VerifyingKey>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

fn note_own_send_committed(room: VerifyingKey) {
    OWN_SEND_COMMITTED.with(|set| {
        set.borrow_mut().insert(room);
    });
}

/// Whether an own send to `room` was admitted since the last call: the
/// conversation showing `room` then goes to the end, in the render that
/// shows the message. Any other room's note is dropped: its conversation is
/// not on screen, so nothing moves.
pub(crate) fn take_own_send_committed(room: Option<VerifyingKey>) -> bool {
    OWN_SEND_COMMITTED.with(|set| {
        let mut s = set.borrow_mut();
        let hit = room.is_some_and(|r| s.contains(&r));
        s.clear();
        hit
    })
}

/// The messages an entry deletes, and the new text of those it edits.
fn entry_deletes_and_edits(
    entry: &PendingEntry,
) -> (
    std::collections::HashSet<river_core::room_state::message::MessageId>,
    std::collections::HashMap<river_core::room_state::message::MessageId, String>,
) {
    match &entry.kind {
        PendingKind::Action { effects, .. } => super::newcomer_limit::deletes_and_edits(effects),
        PendingKind::Send { .. } => Default::default(),
    }
}

/// A failed edit, delete or reaction has no row to show it on: say so once and
/// drop it.
fn report_failed_actions_now(room: VerifyingKey) {
    if !OUTBOX.peek().has_failed_actions(&room) {
        return;
    }
    let failed: Vec<PendingEntry> = OUTBOX.with_mut(|o| o.take_failed_actions(&room));
    for entry in failed {
        if let PendingKind::Action { label, .. } = entry.kind {
            action_failed_toast(label);
        }
    }
}

fn action_failed_toast(label: &'static str) {
    crate::components::toast::show_toast(format!("Your {label} could not be sent"), None);
}

/// Apply one entry's signed messages to the room, with a rejoin if this member
/// was pruned for inactivity.
#[cfg(test)]
fn apply_entry(room_data: &mut RoomData, entry: &PendingEntry) -> Result<(), String> {
    apply_entry_with_floor(room_data, entry, None)
}

pub(super) fn apply_entry_with_floor(
    room_data: &mut RoomData,
    entry: &PendingEntry,
    sealed_floor: Option<u32>,
) -> Result<(), String> {
    // Backstop: sealed under a secret the room has since rotated away from, or
    // below the highest version this device has already sealed under for this
    // room (`sealed_floor`). `commit_ready_now` seals such an entry again before
    // it gets here (`Outbox::take_committable`); publishing it as it is would
    // reach a member the rotation excluded, and the room itself admits any
    // version it has a record of, so the sender is the only check.
    if entry.is_stale_sealed(room_data.get_secret().map(|(_, version)| version))
        || sealed_floor.is_some_and(|floor| entry.highest_sealed().is_some_and(|v| v < floor))
    {
        return Err("the room's key changed while this was sending".to_string());
    }
    // Written as an identity this room no longer uses (an identity import
    // replaced it while this was signing): never publish it under the old one.
    if room_data.self_verifying_key() != Some(entry.author_vk) {
        return Err("this room's identity changed after the message was written".to_string());
    }
    let parent = room_data.room_state.clone();
    let result = apply_entry_to(room_data, entry, &parent);
    if result.is_err() {
        // All of the entry or none of it: a reaction swap whose second half
        // the room skipped must not leave the first half applied locally.
        room_data.room_state = parent;
    }
    result
}

fn apply_entry_to(
    room_data: &mut RoomData,
    entry: &PendingEntry,
    parent: &river_core::ChatRoomStateV1,
) -> Result<(), String> {
    let (members, member_info) = room_data.build_rejoin_delta();
    let delta = ChatRoomStateV1Delta {
        recent_messages: Some(entry.authorized()),
        members,
        member_info,
        ..Default::default()
    };
    room_data
        .room_state
        .apply_delta(
            parent,
            &ChatRoomParametersV1 {
                owner: room_data.owner_vk,
            },
            &Some(delta),
        )
        .map_err(|e| format!("{e:?}"))?;
    // apply_delta's built-in rebuild only handles public actions, so without
    // this the apply wipes private edits/deletes/reactions until the network
    // echo re-applies them (#310).
    room_data.rebuild_private_actions_state();
    // The room skips (does not reject) a message it does not admit (a banned
    // or pruned author, a cap), so an apply without error may still have
    // added nothing. Actions are messages too, so this holds for every kind.
    // The entry's last message decides: in a room that keeps one message of a
    // newcomer, a reaction swap's new reaction pushes its own removal out, and the
    // room shows what the user chose.
    let held = &room_data.room_state.recent_messages.messages;
    if !entry
        .message_ids()
        .last()
        .is_none_or(|id| held.iter().any(|m| m.id() == *id))
    {
        return Err("the room did not admit the message".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::outbox::Outbox;
    use super::*;
    use ed25519_dalek::Signer;
    use river_core::room_state::member::MemberId;
    use river_core::room_state::message::MessageV1;
    use river_core::room_state::message::RoomMessageBody;
    use std::time::{Duration, SystemTime};

    fn owner_sk() -> SigningKey {
        // The key `test_minimal_room_data` stores as `self_sk`.
        SigningKey::from_bytes(&[1u8; 32])
    }

    fn queue_send(outbox: &mut Outbox, room: VerifyingKey, text: &str, ms: u64) -> u64 {
        let message = MessageV1 {
            room_owner: MemberId::from(&room),
            author: MemberId::from(&owner_sk().verifying_key()),
            content: RoomMessageBody::public(text.to_string()),
            time: (SystemTime::now() - Duration::from_secs(60) + Duration::from_millis(ms)).into(),
        };
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&message, &mut bytes).unwrap();
        let (id, work) = outbox.enqueue(
            room,
            PendingKind::Send {
                text: text.to_string(),
                reply: None,
            },
            owner_sk().verifying_key(),
            vec![(message, bytes)],
        );
        for (i, bytes) in work {
            outbox.record_signature(&room, id, i, owner_sk().sign(&bytes));
        }
        id
    }

    fn texts_in(room_data: &RoomData) -> Vec<String> {
        room_data
            .room_state
            .recent_messages
            .messages
            .iter()
            .filter_map(|m| m.message.content.as_public_string())
            .collect()
    }

    #[test]
    fn signed_messages_commit_to_the_room_in_sent_order() {
        let room = owner_sk().verifying_key();
        let mut room_data = crate::room_data::test_minimal_room_data(room);
        let mut outbox = Outbox::default();
        queue_send(&mut outbox, room, "first", 1);
        queue_send(&mut outbox, room, "second", 2);
        for entry in outbox.take_ready(&room) {
            apply_entry(&mut room_data, &entry).expect("a signed message commits");
        }
        assert_eq!(texts_in(&room_data), ["first", "second"]);
    }

    #[test]
    fn a_wrongly_signed_message_is_refused() {
        let room = owner_sk().verifying_key();
        let mut room_data = crate::room_data::test_minimal_room_data(room);
        let mut outbox = Outbox::default();
        queue_send(&mut outbox, room, "forged", 1);
        // A signature by some other key: what a stale delegate key would give
        // if the fallback check were bypassed.
        let other = SigningKey::from_bytes(&[7u8; 32]);
        let mut entry = outbox.take_ready(&room).pop().unwrap();
        let bytes = entry.messages[0].bytes.clone();
        entry.messages[0].signature = Some(other.sign(&bytes));
        assert!(apply_entry(&mut room_data, &entry).is_err());
        assert!(texts_in(&room_data).is_empty());
    }

    #[test]
    fn an_edit_and_a_reaction_commit_and_change_what_the_room_shows() {
        let room = owner_sk().verifying_key();
        let mut room_data = crate::room_data::test_minimal_room_data(room);
        let mut outbox = Outbox::default();
        queue_send(&mut outbox, room, "original", 1);
        let sent = outbox.take_ready(&room).pop().unwrap();
        apply_entry(&mut room_data, &sent).unwrap();
        let target = sent.message_ids()[0].clone();

        let action = |body: RoomMessageBody, ms: u64| {
            let message = MessageV1 {
                room_owner: MemberId::from(&room),
                author: MemberId::from(&owner_sk().verifying_key()),
                content: body,
                time: (SystemTime::now() - Duration::from_secs(30) + Duration::from_millis(ms))
                    .into(),
            };
            let mut bytes = Vec::new();
            ciborium::ser::into_writer(&message, &mut bytes).unwrap();
            (message, bytes)
        };
        let (id, work) = outbox.enqueue(
            room,
            PendingKind::Action {
                label: "edit",
                effects: vec![],
            },
            owner_sk().verifying_key(),
            vec![
                action(
                    RoomMessageBody::edit(target.clone(), "changed".to_string()),
                    1,
                ),
                action(
                    RoomMessageBody::reaction(target.clone(), "👍".to_string()),
                    2,
                ),
            ],
        );
        for (i, bytes) in work {
            outbox.record_signature(&room, id, i, owner_sk().sign(&bytes));
        }
        let entry = outbox.take_ready(&room).pop().unwrap();
        apply_entry(&mut room_data, &entry).expect("signed actions are admitted");
        let messages = &room_data.room_state.recent_messages;
        assert!(messages.is_edited(&target));
        assert!(messages
            .reactions(&target)
            .is_some_and(|r| r.contains_key("👍")));

        // The other two kinds: removing the reaction, then deleting.
        let (id, work) = outbox.enqueue(
            room,
            PendingKind::Action {
                label: "delete",
                effects: vec![],
            },
            owner_sk().verifying_key(),
            vec![
                action(
                    RoomMessageBody::remove_reaction(target.clone(), "👍".to_string()),
                    3,
                ),
                action(RoomMessageBody::delete(target.clone()), 4),
            ],
        );
        for (i, bytes) in work {
            outbox.record_signature(&room, id, i, owner_sk().sign(&bytes));
        }
        let entry = outbox.take_ready(&room).pop().unwrap();
        apply_entry(&mut room_data, &entry)
            .expect("a reaction removal and a delete are admitted, not reported as refused");
        let messages = &room_data.room_state.recent_messages;
        assert!(messages
            .reactions(&target)
            .is_none_or(|r| !r.contains_key("👍")));
        assert!(messages.display_messages().all(|m| m.id() != target));
    }

    /// Where the room keeps one message, a reaction swap commits with its new
    /// reaction alone. One whose new reaction is not kept is refused whole.
    #[test]
    fn a_reaction_swap_commits_when_only_its_new_reaction_is_kept() {
        use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
        let room = owner_sk().verifying_key();
        let target =
            river_core::room_state::message::MessageId(freenet_scaffold::util::FastHash(7));
        for (remove_ms, add_ms, commits) in [(1, 2, true), (2, 1, false)] {
            let mut room_data = crate::room_data::test_minimal_room_data(room);
            room_data.room_state.configuration = AuthorizedConfigurationV1::new(
                Configuration {
                    max_recent_messages: 1,
                    ..Default::default()
                },
                &owner_sk(),
            );
            let message = |content: RoomMessageBody, ms: u64| {
                let message = MessageV1 {
                    room_owner: MemberId::from(&room),
                    author: MemberId::from(&owner_sk().verifying_key()),
                    content,
                    time: (SystemTime::now() - Duration::from_secs(30) + Duration::from_millis(ms))
                        .into(),
                };
                let mut bytes = Vec::new();
                ciborium::ser::into_writer(&message, &mut bytes).unwrap();
                (message, bytes)
            };
            let mut outbox = Outbox::default();
            let (id, work) = outbox.enqueue(
                room,
                PendingKind::Action {
                    label: "reaction",
                    effects: vec![],
                },
                owner_sk().verifying_key(),
                vec![
                    message(
                        RoomMessageBody::remove_reaction(target.clone(), "a".into()),
                        remove_ms * 1000,
                    ),
                    message(
                        RoomMessageBody::reaction(target.clone(), "b".into()),
                        add_ms * 1000,
                    ),
                ],
            );
            for (i, bytes) in work {
                outbox.record_signature(&room, id, i, owner_sk().sign(&bytes));
            }
            let entry = outbox.take_ready(&room).pop().unwrap();
            assert_eq!(apply_entry(&mut room_data, &entry).is_ok(), commits);
            let held: Vec<_> = room_data
                .room_state
                .recent_messages
                .messages
                .iter()
                .map(|m| m.id())
                .collect();
            let new_reaction = entry.message_ids().pop();
            assert_eq!(held, Vec::from_iter(new_reaction.filter(|_| commits)));
        }
    }

    /// An action the room does not admit is reported, so the user is told
    /// (`commit_ready_now` toasts it) instead of the change silently undoing.
    #[test]
    fn an_action_the_room_does_not_admit_is_reported() {
        let room = owner_sk().verifying_key();
        let mut room_data = crate::room_data::test_minimal_room_data(room);
        let mut outbox = Outbox::default();
        queue_send(&mut outbox, room, "original", 1);
        let sent = outbox.take_ready(&room).pop().unwrap();
        apply_entry(&mut room_data, &sent).unwrap();
        let target = sent.message_ids()[0].clone();

        // Validly signed by someone who is not a member of the room: the room
        // skips it without an error. (This device holds that identity, so it
        // is the admission check that refuses it, not the identity check.)
        let stranger = SigningKey::from_bytes(&[9u8; 32]);
        room_data.self_sk = Some(stranger.clone());
        let message = MessageV1 {
            room_owner: MemberId::from(&room),
            author: MemberId::from(&stranger.verifying_key()),
            content: RoomMessageBody::edit(target.clone(), "hijacked".to_string()),
            time: SystemTime::now().into(),
        };
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&message, &mut bytes).unwrap();
        let (id, work) = outbox.enqueue(
            room,
            PendingKind::Action {
                label: "edit",
                effects: vec![],
            },
            stranger.verifying_key(),
            vec![(message, bytes)],
        );
        outbox.record_signature(&room, id, 0, stranger.sign(&work[0].1));
        let entry = outbox.take_ready(&room).pop().unwrap();
        let before = room_data.room_state.clone();
        assert_eq!(
            apply_entry(&mut room_data, &entry),
            Err("the room did not admit the message".to_string())
        );
        assert!(!room_data.room_state.recent_messages.is_edited(&target));
        assert!(
            room_data.room_state == before,
            "a refused entry leaves no trace"
        );
    }

    /// A refused entry is undone whole: a two-message entry whose second
    /// message the room skips must not leave the first applied locally.
    #[test]
    fn a_refused_entry_leaves_no_half_applied() {
        let room = owner_sk().verifying_key();
        let mut room_data = crate::room_data::test_minimal_room_data(room);
        let mut outbox = Outbox::default();
        queue_send(&mut outbox, room, "original", 1);
        let sent = outbox.take_ready(&room).pop().unwrap();
        apply_entry(&mut room_data, &sent).unwrap();
        let target = sent.message_ids()[0].clone();

        let by = |sk: &SigningKey, body: RoomMessageBody| {
            let message = MessageV1 {
                room_owner: MemberId::from(&room),
                author: MemberId::from(&sk.verifying_key()),
                content: body,
                time: SystemTime::now().into(),
            };
            let mut bytes = Vec::new();
            ciborium::ser::into_writer(&message, &mut bytes).unwrap();
            (message, bytes)
        };
        // The first half is the owner's and is admitted; the second is a
        // validly signed message by a non-member, which the room skips.
        let stranger = SigningKey::from_bytes(&[9u8; 32]);
        let (id, work) = outbox.enqueue(
            room,
            PendingKind::Action {
                label: "reaction",
                effects: vec![],
            },
            owner_sk().verifying_key(),
            vec![
                by(
                    &owner_sk(),
                    RoomMessageBody::reaction(target.clone(), "👍".to_string()),
                ),
                by(
                    &stranger,
                    RoomMessageBody::reaction(target.clone(), "🎉".to_string()),
                ),
            ],
        );
        outbox.record_signature(&room, id, 0, owner_sk().sign(&work[0].1));
        outbox.record_signature(&room, id, 1, stranger.sign(&work[1].1));
        let entry = outbox.take_ready(&room).pop().unwrap();
        let before = room_data.room_state.clone();
        assert!(apply_entry(&mut room_data, &entry).is_err());
        assert!(
            room_data.room_state == before,
            "the admitted half was rolled back with the refused one"
        );
        assert!(room_data
            .room_state
            .recent_messages
            .reactions(&target)
            .is_none());
    }

    /// Guards that have no runtime to test them in: leaving a room clears its
    /// outbox, and a signing result that commits or reports nothing writes no
    /// signal (each write re-renders the conversation).
    #[test]
    fn leave_clears_and_empty_results_write_nothing() {
        let squash = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
        let leave = squash(include_str!("../room_list/edit_room_modal.rs"));
        let left = leave
            .find("ROOMS.write().leave_room(room_vk);")
            .expect("leave site");
        assert!(
            leave[left..].contains("clear_outbox_for_room_now(room_vk);"),
            "leaving a room must clear its outbox"
        );
        let source = include_str!("outbox_commit.rs");
        let prod = squash(&source[..source.find("#[cfg(test)]\nmod tests").unwrap()]);
        for (guard, write) in [
            (
                "OUTBOX.peek().has_other_identities(&room,&current)",
                "o.drop_other_identities(&room,&current)",
            ),
            ("OUTBOX.peek().has_ready(&room)", "o.take_committable("),
            (
                "OUTBOX.peek().has_failed_actions(&room)",
                "o.take_failed_actions(&room)",
            ),
        ] {
            let g = prod
                .find(guard)
                .unwrap_or_else(|| panic!("missing `{guard}`"));
            let w = prod
                .find(write)
                .unwrap_or_else(|| panic!("missing `{write}`"));
            assert!(g < w, "`{guard}` must come before `{write}`");
        }
    }

    #[test]
    fn stale_sealed_is_any_private_body_under_another_version() {
        let room = owner_sk().verifying_key();
        let mut outbox = Outbox::default();
        let sealed = |version: u32| {
            let message = MessageV1 {
                room_owner: MemberId::from(&room),
                author: MemberId::from(&owner_sk().verifying_key()),
                content: RoomMessageBody::private(
                    river_core::room_state::content::CONTENT_TYPE_TEXT,
                    river_core::room_state::content::TEXT_CONTENT_VERSION,
                    vec![1, 2, 3],
                    [0u8; 12],
                    version,
                ),
                time: SystemTime::now().into(),
            };
            let mut bytes = Vec::new();
            ciborium::ser::into_writer(&message, &mut bytes).unwrap();
            (message, bytes)
        };
        let kind = || PendingKind::Send {
            text: "x".to_string(),
            reply: None,
        };
        let vk = owner_sk().verifying_key();
        outbox.enqueue(room, kind(), vk, vec![sealed(1)]);
        outbox.enqueue(room, kind(), vk, vec![sealed(2), sealed(1)]);
        queue_send(&mut outbox, room, "public", 3);
        let mut entries = Vec::new();
        for e in outbox.pending_rows(&room, &vk) {
            entries.push(e.id);
        }
        let get = |n: usize| outbox.entry(&room, entries[n]).unwrap();
        assert!(get(0).is_stale_sealed(Some(2)), "sealed v1, room now at v2");
        assert!(
            !get(0).is_stale_sealed(Some(1)),
            "sealed under the current version"
        );
        assert!(get(0).is_stale_sealed(None), "no current secret: stale");
        assert!(
            get(1).is_stale_sealed(Some(2)),
            "any stale half makes the entry stale"
        );
        assert!(
            !get(2).is_stale_sealed(None),
            "a public body is never stale"
        );
    }

    /// The commit refuses a message sealed under a secret the room has since
    /// rotated away from, leaving the room unchanged, and admits one sealed
    /// under the current secret.
    #[test]
    fn a_stale_sealed_message_is_not_committed() {
        let room = owner_sk().verifying_key();
        let sealed_send = |outbox: &mut Outbox, version: u32| {
            let message = MessageV1 {
                room_owner: MemberId::from(&room),
                author: MemberId::from(&owner_sk().verifying_key()),
                content: RoomMessageBody::private(
                    river_core::room_state::content::CONTENT_TYPE_TEXT,
                    river_core::room_state::content::TEXT_CONTENT_VERSION,
                    vec![1, 2, 3],
                    [0u8; 12],
                    version,
                ),
                time: SystemTime::now().into(),
            };
            let mut bytes = Vec::new();
            ciborium::ser::into_writer(&message, &mut bytes).unwrap();
            let (id, work) = outbox.enqueue(
                room,
                PendingKind::Send {
                    text: "secret".to_string(),
                    reply: None,
                },
                owner_sk().verifying_key(),
                vec![(message, bytes)],
            );
            outbox.record_signature(&room, id, 0, owner_sk().sign(&work[0].1));
            outbox.take_ready(&room).pop().unwrap()
        };
        let mut outbox = Outbox::default();
        let mut room_data = crate::room_data::test_minimal_room_data(room);
        room_data.secrets.insert(2, [7u8; 32]);
        room_data.current_secret_version = Some(2);

        let before = room_data.room_state.clone();
        let stale = sealed_send(&mut outbox, 1);
        assert!(
            apply_entry(&mut room_data, &stale).is_err(),
            "sealed v1, room at v2"
        );
        assert!(room_data.room_state == before);

        let current = sealed_send(&mut outbox, 2);
        apply_entry(&mut room_data, &current).expect("sealed under the current secret");

        room_data.current_secret_version = None;
        let unknown = sealed_send(&mut outbox, 2);
        assert!(
            apply_entry(&mut room_data, &unknown).is_err(),
            "no current secret: refused"
        );

        // `sealed_floor` backstop: even if `room_data.current_secret_version`
        // moved back to v1 (so `is_stale_sealed(Some(1))` is false), an entry
        // sealed at v1 must be refused when `sealed_floor` is Some(2).
        room_data.secrets.insert(1, [6u8; 32]);
        room_data.current_secret_version = Some(1);
        let before_downgrade = room_data.room_state.clone();
        let downgraded = sealed_send(&mut outbox, 1);
        assert!(
            apply_entry_with_floor(&mut room_data, &downgraded, Some(2)).is_err(),
            "v1 entry below sealed_floor=2 must be refused even when room is at v1"
        );
        assert!(room_data.room_state == before_downgrade);

        // At v2 with sealed_floor=2, commit succeeds; a public entry also
        // commits regardless of sealed_floor.
        room_data.current_secret_version = Some(2);
        let at_floor = sealed_send(&mut outbox, 2);
        apply_entry_with_floor(&mut room_data, &at_floor, Some(2))
            .expect("v2 entry at sealed_floor=2 succeeds");
        queue_send(&mut outbox, room, "public", 10);
        let pub_entry = outbox.take_ready(&room).pop().unwrap();
        apply_entry_with_floor(&mut room_data, &pub_entry, Some(2))
            .expect("public message commits regardless of sealed_floor");
    }

    /// The commit path as `commit_ready_now` drives it: a private message
    /// sealed under v1, signed while the room rotated to v2, is sealed again,
    /// re-signed and committed under v2, not refused.
    #[test]
    fn a_message_signed_across_a_rotation_commits_under_the_new_secret() {
        use super::super::seal::SealInput;
        let room = owner_sk().verifying_key();
        let mut room_data = crate::room_data::test_minimal_room_data(room);
        room_data.secrets.insert(2, [7u8; 32]);
        room_data.current_secret_version = Some(2);
        let mut outbox = Outbox::default();

        let seal = SealInput::Text("rotated".to_string());
        let message = MessageV1 {
            room_owner: MemberId::from(&room),
            author: MemberId::from(&owner_sk().verifying_key()),
            content: seal.seal(&[6u8; 32], 1),
            time: SystemTime::now().into(),
        };
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&message, &mut bytes).unwrap();
        let (id, work) = outbox.enqueue_sealed(
            room,
            PendingKind::Send {
                text: "rotated".to_string(),
                reply: None,
            },
            owner_sk().verifying_key(),
            vec![(message, bytes, Some(seal))],
        );
        outbox.record_signature(&room, id, 0, owner_sk().sign(&work[0].1));

        let current = room_data.get_secret().map(|(s, v)| (*s, v));
        let (ready, resign) = outbox.take_committable(&room, current);
        assert!(ready.is_empty(), "not committed under the old secret");
        let (resealed, _, work) = resign.into_iter().next().expect("sealed again");
        assert_eq!(resealed, id);
        outbox.record_signature(&room, id, 0, owner_sk().sign(&work[0].1));
        let (ready, resign) = outbox.take_committable(&room, current);
        assert!(resign.is_empty());
        apply_entry(&mut room_data, &ready[0]).expect("committed under the current secret");
        let held = room_data
            .room_state
            .recent_messages
            .messages
            .iter()
            .find(|m| m.id() == ready[0].message_ids()[0])
            .expect("in the room");
        assert!(matches!(
            held.message.content,
            RoomMessageBody::Private {
                secret_version: 2,
                ..
            }
        ));
    }

    /// A message written as an identity the room has since replaced (an
    /// identity import while it was signing) is never committed under it.
    #[test]
    fn a_message_from_a_replaced_identity_is_not_committed() {
        let room = owner_sk().verifying_key();
        let mut room_data = crate::room_data::test_minimal_room_data(room);
        let mut outbox = Outbox::default();
        queue_send(&mut outbox, room, "from the old identity", 1);
        let entry = outbox.take_ready(&room).pop().unwrap();
        room_data.self_sk = Some(SigningKey::from_bytes(&[3u8; 32]));
        assert!(apply_entry(&mut room_data, &entry).is_err());
        assert!(texts_in(&room_data).is_empty());
    }

    /// The commit takes the entry out of the outbox and writes it to `ROOMS`
    /// in one synchronous function, so the composer clears (or pending action
    /// overlay drops) and the committed message appears in one render: no gap
    /// and no duplicate. And messages are signed through the delegate, never
    /// with a local key directly.
    #[test]
    fn a_commit_is_one_tick_and_signing_goes_through_the_delegate() {
        let source = include_str!("outbox_commit.rs");
        let prod = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        let squashed: String = prod.chars().filter(|c| !c.is_whitespace()).collect();
        let start = squashed
            .find("pub(crate)fncommit_ready_now(")
            .expect("commit_ready_now exists");
        let body = &squashed[start..];
        let body = &body[..body.find("fnreport_failed_actions_now(").expect("next fn")];
        // Resealing is wired: the take is given the room's current secret, and
        // what it seals again is signed again.
        assert!(body.contains("o.take_committable(&room,secret)"));
        let resign_at = body
            .find("inresign{")
            .expect("re-signs what was sealed again");
        assert!(
            body[resign_at
                ..resign_at + body[resign_at..].find("report_failed_actions_now").unwrap()]
                .contains("start_signing(room,id,author_vk,work,fallback_key.clone())"),
            "what was sealed again is signed again, with the fallback key"
        );
        let report = body
            .find("report_failed_actions_now(room);")
            .expect("a failed reseal of an action is reported");
        let empty = body.find("ifready.is_empty(){").expect("early return");
        assert!(
            body.find("o.take_committable(").unwrap() < report && report < empty,
            "failed actions are reported after the take, before returning"
        );
        let take = body
            .find("o.take_committable(")
            .expect("takes from the outbox");
        let write = body.find("ROOMS.with_mut(").expect("writes ROOMS");
        assert!(take < write);
        let between = &body[take..write];
        for forbidden in [".await", "defer(", "spawn_local("] {
            assert!(
                !between.contains(forbidden),
                "`{forbidden}` between taking an entry and committing it would \
                 render a frame with the message in neither place"
            );
        }
        assert!(squashed.contains("crate::signing::sign_message_with_fallback("));
        assert!(
            !squashed.contains(".sign("),
            "outbox_commit must not sign with a local key; the fallback lives in \
             `signing::sign_message_with_fallback`"
        );
    }
}
