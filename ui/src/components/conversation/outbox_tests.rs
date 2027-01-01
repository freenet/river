use super::*;
use ed25519_dalek::{Signer, SigningKey};
use river_core::room_state::member::MemberId;
use river_core::room_state::message::RoomMessageBody;
use std::time::{Duration, SystemTime};

fn room() -> VerifyingKey {
    SigningKey::from_bytes(&[1u8; 32]).verifying_key()
}

fn author() -> SigningKey {
    SigningKey::from_bytes(&[2u8; 32])
}

/// A message stamped `ms` after the epoch, and its CBOR bytes.
fn message(text: &str, ms: u64) -> (MessageV1, Vec<u8>) {
    let message = MessageV1 {
        room_owner: MemberId::from(&room()),
        author: MemberId::from(&author().verifying_key()),
        content: RoomMessageBody::public(text.to_string()),
        time: (SystemTime::UNIX_EPOCH + Duration::from_millis(ms)).into(),
    };
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(&message, &mut bytes).unwrap();
    (message, bytes)
}

fn send(outbox: &mut Outbox, text: &str, ms: u64) -> (u64, SigningWork) {
    outbox.enqueue(
        room(),
        PendingKind::Send {
            text: text.to_string(),
            reply: None,
        },
        author().verifying_key(),
        vec![message(text, ms)],
    )
}

fn sign_all(outbox: &mut Outbox, id: u64, work: &SigningWork) {
    for (i, bytes) in work {
        outbox.record_signature(&room(), id, *i, author().sign(bytes));
    }
}

fn texts(entries: &[PendingEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|e| match &e.kind {
            PendingKind::Send { text, .. } => text.clone(),
            PendingKind::Action { label, .. } => label.to_string(),
        })
        .collect()
}

#[test]
fn a_send_shows_as_pending_until_its_signature_arrives_then_commits_once() {
    let mut outbox = Outbox::default();
    let (id, work) = send(&mut outbox, "hello", 10);

    let rows = outbox.pending_rows(&room(), &author().verifying_key());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "hello");
    assert_eq!(rows[0].reply, None);
    assert_eq!(rows[0].failed, None);
    assert!(
        outbox.take_ready(&room()).is_empty(),
        "nothing commits before it is signed"
    );

    sign_all(&mut outbox, id, &work);
    let ready = outbox.take_ready(&room());
    assert_eq!(texts(&ready), ["hello"]);
    let signed = ready[0].authorized();
    signed[0]
        .validate(&author().verifying_key())
        .expect("the committed message verifies under the author's key");
    assert_eq!(
        signed[0].message.time,
        (SystemTime::UNIX_EPOCH + Duration::from_millis(10)).into(),
        "signing does not restamp the message"
    );
    assert!(
        outbox
            .pending_rows(&room(), &author().verifying_key())
            .is_empty(),
        "the composer send is gone once the entry is taken to commit"
    );
    assert!(outbox.take_ready(&room()).is_empty(), "it commits once");
}

#[test]
fn messages_commit_in_the_order_they_were_sent_whatever_order_they_are_signed_in() {
    let mut outbox = Outbox::default();
    let (a, wa) = send(&mut outbox, "a", 1);
    let (b, wb) = send(&mut outbox, "b", 2);
    let (c, wc) = send(&mut outbox, "c", 3);

    sign_all(&mut outbox, c, &wc);
    sign_all(&mut outbox, b, &wb);
    assert!(
        !outbox.has_ready(&room()),
        "has_ready agrees with take_ready"
    );
    assert!(
        outbox.take_ready(&room()).is_empty(),
        "b and c are signed but must wait for a"
    );
    assert_eq!(
        outbox
            .pending_rows(&room(), &author().verifying_key())
            .len(),
        3
    );

    sign_all(&mut outbox, a, &wa);
    assert!(outbox.has_ready(&room()));
    assert_eq!(texts(&outbox.take_ready(&room())), ["a", "b", "c"]);
    assert!(!outbox.has_ready(&room()));
}

#[test]
fn a_failed_message_stays_and_does_not_hold_back_later_ones() {
    let mut outbox = Outbox::default();
    let (a, _) = send(&mut outbox, "a", 1);
    let (b, wb) = send(&mut outbox, "b", 2);

    outbox.record_failure(&room(), a, "no signing key".to_string());
    sign_all(&mut outbox, b, &wb);
    assert!(
        outbox.has_ready(&room()),
        "has_ready skips a failed head as take_ready does"
    );
    assert_eq!(texts(&outbox.take_ready(&room())), ["b"]);

    let rows = outbox.pending_rows(&room(), &author().verifying_key());
    assert_eq!(rows.len(), 1, "the failed text is kept, never dropped");
    assert_eq!(rows[0].text, "a");
    assert_eq!(rows[0].failed.as_deref(), Some("no signing key"));
}

/// The composer shows one send: the newest by the room's current identity,
/// failed or not, never an action or another identity's send.
#[test]
fn the_composer_send_is_the_newest_send_by_the_author_failed_or_not() {
    let mut outbox = Outbox::default();
    let me = author().verifying_key();
    assert_eq!(outbox.composer_send(&room(), &me), None, "nothing waits");

    let (a, _) = send(&mut outbox, "a", 1);
    let (b, _) = send(&mut outbox, "b", 2);
    outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "edit",
            effects: vec![],
        },
        me,
        vec![message("edit", 3)],
    );
    let other = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
    outbox.enqueue(
        room(),
        PendingKind::Send {
            text: "someone else".to_string(),
            reply: None,
        },
        other,
        vec![message("someone else", 4)],
    );

    let shown = outbox.composer_send(&room(), &me).expect("b waits");
    assert_eq!((shown.id, shown.text.as_str()), (b, "b"));
    assert_eq!(shown.failed, None);

    outbox.record_failure(&room(), b, "timed out".to_string());
    let shown = outbox
        .composer_send(&room(), &me)
        .expect("b failed, still shown");
    assert_eq!(shown.id, b, "a failed send is still found, to take back");
    assert_eq!(shown.failed.as_deref(), Some("timed out"));

    outbox.discard(&room(), b);
    assert_eq!(outbox.composer_send(&room(), &me).map(|r| r.id), Some(a));
    assert_eq!(
        outbox.composer_send(&room(), &other).map(|r| r.text),
        Some("someone else".to_string()),
        "each identity sees only its own"
    );
}

#[test]
fn a_late_signature_for_a_failed_attempt_is_ignored() {
    let mut outbox = Outbox::default();
    let (a, wa) = send(&mut outbox, "a", 1);
    outbox.record_failure(&room(), a, "timed out".to_string());
    sign_all(&mut outbox, a, &wa);
    assert!(outbox.take_ready(&room()).is_empty());
    assert!(outbox.pending_rows(&room(), &author().verifying_key())[0]
        .failed
        .is_some());
}

#[test]
fn a_message_the_room_refused_goes_back_failed_in_its_place() {
    let mut outbox = Outbox::default();
    let (a, wa) = send(&mut outbox, "a", 1);
    let (b, wb) = send(&mut outbox, "b", 2);
    let (c, _) = send(&mut outbox, "c", 3);
    outbox.record_failure(&room(), c, "x".to_string());
    sign_all(&mut outbox, a, &wa);
    sign_all(&mut outbox, b, &wb);
    let mut ready = outbox.take_ready(&room());
    assert_eq!(texts(&ready), ["a", "b"]);

    let b_entry = ready.pop().unwrap();
    outbox.restore_failed(room(), b_entry, "not admitted".to_string());
    let rows = outbox.pending_rows(&room(), &author().verifying_key());
    assert_eq!(
        rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
        ["b", "c"],
        "restored in send order, before later entries"
    );
    assert_eq!(rows[0].failed.as_deref(), Some("not admitted"));
}

#[test]
fn a_reaction_swap_commits_only_when_both_halves_are_signed() {
    let mut outbox = Outbox::default();
    let (id, work) = outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "reaction",
            effects: vec![],
        },
        author().verifying_key(),
        vec![message("remove", 1), message("add", 1)],
    );
    assert!(
        outbox
            .pending_rows(&room(), &author().verifying_key())
            .is_empty(),
        "an action is not shown as a composer send"
    );
    outbox.record_signature(&room(), id, 1, author().sign(&work[1].1));
    assert!(outbox.take_ready(&room()).is_empty());
    outbox.record_signature(&room(), id, 0, author().sign(&work[0].1));
    let ready = outbox.take_ready(&room());
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].authorized().len(), 2);
}

#[test]
fn discard_removes_the_entry() {
    let mut outbox = Outbox::default();
    let (a, _) = send(&mut outbox, "a", 1);
    outbox.record_failure(&room(), a, "x".to_string());
    assert!(outbox.discard(&room(), a).is_some());
    assert!(outbox
        .pending_rows(&room(), &author().verifying_key())
        .is_empty());
    assert!(outbox.discard(&room(), a).is_none());
}

/// Discard from a room's notice drops only what it showed: `author`'s failed
/// send `id`. A second click, a stale id, another identity, a send still being
/// signed and an action are all left as they are.
#[test]
fn a_notice_discards_only_the_authors_failed_send_it_showed() {
    let me = author().verifying_key();
    let other = SigningKey::from_bytes(&[5u8; 32]).verifying_key();
    let mut outbox = Outbox::default();
    let (failed, _) = send(&mut outbox, "failed", 1);
    outbox.record_failure(&room(), failed, "x".to_string());
    let (signing, _) = send(&mut outbox, "signing", 2);
    let (action, _) = outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "edit",
            effects: vec![],
        },
        me,
        vec![message("edit", 3)],
    );
    let (failed_action, _) = outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "delete",
            effects: vec![],
        },
        me,
        vec![message("delete", 4)],
    );
    outbox.record_failure(&room(), failed_action, "x".to_string());

    assert!(
        !outbox.discard_failed_send(&room(), &other, failed),
        "another identity"
    );
    assert!(
        !outbox.discard_failed_send(&room(), &me, signing),
        "a send still being signed"
    );
    assert!(
        !outbox.discard_failed_send(&room(), &me, action),
        "an action"
    );
    assert!(
        !outbox.discard_failed_send(&room(), &me, failed_action),
        "a failed action is reported and dropped elsewhere"
    );
    assert!(
        !outbox.discard_failed_send(&room(), &me, 999),
        "an id never made"
    );
    let other_room = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
    assert!(
        !outbox.discard_failed_send(&other_room, &me, failed),
        "another room"
    );
    for id in [failed, signing, action, failed_action] {
        assert!(outbox.entry(&room(), id).is_some(), "entry {id} untouched");
    }

    assert!(outbox.is_failed_send(&room(), &me, failed));
    assert!(outbox.discard_failed_send(&room(), &me, failed));
    assert!(outbox.entry(&room(), failed).is_none());
    assert!(
        !outbox.discard_failed_send(&room(), &me, failed),
        "a second click does nothing"
    );
    for id in [signing, action, failed_action] {
        assert!(outbox.entry(&room(), id).is_some(), "entry {id} kept");
    }
}

/// A click that lands after the composer took the send back finds nothing:
/// the take-back's discard removed it.
#[test]
fn a_notice_discard_after_the_composer_took_the_send_back_does_nothing() {
    let me = author().verifying_key();
    let mut outbox = Outbox::default();
    let (failed, _) = send(&mut outbox, "failed", 1);
    outbox.record_failure(&room(), failed, "x".to_string());
    let (later, _) = send(&mut outbox, "sent again", 2);
    assert!(outbox.discard(&room(), failed).is_some(), "taken back");
    assert!(!outbox.discard_failed_send(&room(), &me, failed));
    assert!(outbox.entry(&room(), later).is_some());
}

/// Only that a failed send waits, by any identity, for a notice that cannot
/// tell who self is: never a send being signed, an action, or another room's.
#[test]
fn presence_of_a_failed_send_is_by_room_not_by_identity() {
    let me = author().verifying_key();
    let other = SigningKey::from_bytes(&[5u8; 32]).verifying_key();
    let mut outbox = Outbox::default();
    assert!(!outbox.has_failed_send(&room()));
    let (signing, _) = send(&mut outbox, "signing", 1);
    let (action, _) = outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "edit",
            effects: vec![],
        },
        me,
        vec![message("edit", 2)],
    );
    outbox.record_failure(&room(), action, "x".to_string());
    assert!(
        !outbox.has_failed_send(&room()),
        "a send being signed and a failed action are not failed sends"
    );
    outbox.record_failure(&room(), signing, "x".to_string());
    assert!(outbox.has_failed_send(&room()));
    let other_room = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
    assert!(!outbox.has_failed_send(&other_room));
    assert!(
        outbox.composer_send(&room(), &other).is_none(),
        "the text is still only its author's to see"
    );
    assert!(outbox
        .composer_send(&room(), &me)
        .is_some_and(|row| row.failed.is_some()));
}

/// Discarding a failed send keeps the room's sealed mark: a send made after
/// it is still never sealed under an older secret.
#[test]
fn a_notice_discard_keeps_the_sealed_mark() {
    let me = author().verifying_key();
    let mut outbox = Outbox::default();
    let (id, _) = sealed_entry(&mut outbox, "sealed at five", 1, 5);
    outbox.record_failure(&room(), id, "x".to_string());
    assert!(outbox.discard_failed_send(&room(), &me, id));
    assert!(!outbox.has_room(&room()), "nothing else waited");
    assert!(!outbox.may_seal_at(&room(), 4), "the mark is kept");
    assert!(outbox.may_seal_at(&room(), 5));
}

#[test]
fn rooms_are_independent() {
    let mut outbox = Outbox::default();
    let other = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
    let (_a, _) = send(&mut outbox, "held", 1);
    let (b, wb) = outbox.enqueue(
        other,
        PendingKind::Send {
            text: "other room".to_string(),
            reply: None,
        },
        author().verifying_key(),
        vec![message("other room", 2)],
    );
    for (i, bytes) in &wb {
        outbox.record_signature(&other, b, *i, author().sign(bytes));
    }
    assert_eq!(
        texts(&outbox.take_ready(&other)),
        ["other room"],
        "an unsigned message in one room does not hold back another room"
    );
}

#[test]
fn a_failed_action_is_taken_out_and_a_failed_send_is_not() {
    let mut outbox = Outbox::default();
    let (a, _) = send(&mut outbox, "a", 1);
    let (e, _) = outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "edit",
            effects: vec![],
        },
        author().verifying_key(),
        vec![message("edit", 2)],
    );
    let (_pending_edit, _) = outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "delete",
            effects: vec![],
        },
        author().verifying_key(),
        vec![message("delete", 3)],
    );
    outbox.record_failure(&room(), a, "x".to_string());
    assert!(
        !outbox.has_failed_actions(&room()),
        "a failed send is not one"
    );
    outbox.record_failure(&room(), e, "x".to_string());
    assert!(outbox.has_failed_actions(&room()));
    assert_eq!(texts(&outbox.take_failed_actions(&room())), ["edit"]);
    assert!(!outbox.has_failed_actions(&room()));
    assert_eq!(
        outbox
            .pending_rows(&room(), &author().verifying_key())
            .len(),
        1,
        "the failed send stays"
    );
    assert!(
        outbox.take_ready(&room()).is_empty(),
        "the still-signing delete keeps its place"
    );
}

#[test]
fn pending_effects_are_those_of_actions_still_signing() {
    let mut outbox = Outbox::default();
    let effect = |n: &str| PendingEffect::Edit {
        target: river_core::room_state::message::MessageId(freenet_scaffold::util::FastHash(1)),
        text: n.to_string(),
    };
    send(&mut outbox, "a send has no effect", 1);
    let (failed, _) = outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "edit",
            effects: vec![effect("failed")],
        },
        author().verifying_key(),
        vec![message("x", 2)],
    );
    outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "edit",
            effects: vec![effect("signing")],
        },
        author().verifying_key(),
        vec![message("y", 3)],
    );
    outbox.record_failure(&room(), failed, "x".to_string());
    assert_eq!(
        outbox.pending_effects(&room(), &author().verifying_key()),
        vec![effect("signing")]
    );
    let other = SigningKey::from_bytes(&[5u8; 32]).verifying_key();
    assert!(
        outbox.pending_effects(&room(), &other).is_empty(),
        "another identity's actions are not shown"
    );
}

#[test]
fn a_reaction_swap_with_one_half_failed_is_reported_whole() {
    let mut outbox = Outbox::default();
    let (id, work) = outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "reaction",
            effects: vec![],
        },
        author().verifying_key(),
        vec![message("remove", 1), message("add", 1)],
    );
    outbox.record_failure(&room(), id, "timed out".to_string());
    // The other half's signature arrives afterwards and is ignored.
    outbox.record_signature(&room(), id, 1, author().sign(&work[1].1));
    assert!(
        outbox.take_ready(&room()).is_empty(),
        "neither half commits"
    );
    assert_eq!(texts(&outbox.take_failed_actions(&room())), ["reaction"]);
}

#[test]
fn leaving_a_room_drops_what_waits_in_it() {
    let mut outbox = Outbox::default();
    send(&mut outbox, "a", 1);
    send(&mut outbox, "b", 2);
    assert!(outbox.has_room(&room()));
    assert_eq!(outbox.clear_room(&room()), 2);
    assert!(outbox
        .pending_rows(&room(), &author().verifying_key())
        .is_empty());
    assert!(!outbox.has_room(&room()));
}

#[test]
fn entries_from_a_replaced_identity_are_neither_shown_nor_kept() {
    let mut outbox = Outbox::default();
    send(&mut outbox, "old identity", 1);
    let new_identity = SigningKey::from_bytes(&[5u8; 32]).verifying_key();
    assert!(
        outbox.pending_rows(&room(), &new_identity).is_empty(),
        "the new identity does not see the old one's pending text"
    );
    assert!(outbox.has_other_identities(&room(), &new_identity));
    assert_eq!(outbox.drop_other_identities(&room(), &new_identity), 1);
    assert!(!outbox.has_room(&room()));
}

#[test]
fn a_reload_would_lose_signing_messages_and_failed_rows_on_screen_only() {
    let me = author().verifying_key();
    let shown = |_: &VerifyingKey| Some(me);
    let mut outbox = Outbox::default();
    assert!(!outbox.has_unsent(shown));
    let (a, _) = send(&mut outbox, "a", 1);
    assert!(outbox.has_unsent(|_| None), "signing counts even unseen");
    outbox.record_failure(&room(), a, "x".to_string());
    assert!(
        outbox.has_unsent(shown),
        "a failed row on screen is held like a draft"
    );
    assert!(
        !outbox.has_unsent(|_| None),
        "a failed row in a room no longer held does not hold a reload forever"
    );
    let other = SigningKey::from_bytes(&[5u8; 32]).verifying_key();
    assert!(
        !outbox.has_unsent(|_| Some(other)),
        "nor does one written as a replaced identity"
    );
    let (e, _) = outbox.enqueue(
        room(),
        PendingKind::Action {
            label: "edit",
            effects: vec![],
        },
        me,
        vec![message("edit", 2)],
    );
    outbox.record_failure(&room(), e, "x".to_string());
    outbox.discard(&room(), a);
    assert!(
        !outbox.has_unsent(shown),
        "a failed action has no row; it is reported and dropped"
    );
    let (s, work) = send(&mut outbox, "b", 3);
    assert!(outbox.has_unsent(|_| None));
    sign_all(&mut outbox, s, &work);
    let _ = outbox.take_ready(&room());
    let _ = outbox.take_failed_actions(&room());
    assert!(!outbox.has_unsent(shown));
}

/// A private message sealed under v1, signed while the room rotated to v2.
fn sealed_entry(outbox: &mut Outbox, text: &str, ms: u64, version: u32) -> (u64, SigningWork) {
    use super::super::seal::SealInput;
    let seal = SealInput::Text(text.to_string());
    let (mut message, _) = message(text, ms);
    message.content = seal.seal(&[1u8; 32], version);
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(&message, &mut bytes).unwrap();
    outbox.enqueue_sealed(
        room(),
        PendingKind::Send {
            text: text.to_string(),
            reply: None,
        },
        author().verifying_key(),
        vec![(message, bytes, Some(seal))],
    )
}

/// A message sealed under v1, nothing to seal it from (`enqueue` keeps no
/// `SealInput`), so it cannot be sealed again.
fn sealed_without_input(
    outbox: &mut Outbox,
    text: &str,
    ms: u64,
    version: u32,
) -> (u64, SigningWork) {
    use super::super::seal::SealInput;
    let (mut message, _) = message(text, ms);
    message.content = SealInput::Text(text.to_string()).seal(&[1u8; 32], version);
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(&message, &mut bytes).unwrap();
    outbox.enqueue(
        room(),
        PendingKind::Send {
            text: text.to_string(),
            reply: None,
        },
        author().verifying_key(),
        vec![(message, bytes)],
    )
}

fn version_of(entry: &PendingEntry) -> u32 {
    match &entry.messages[0].message.content {
        RoomMessageBody::Private { secret_version, .. } => *secret_version,
        RoomMessageBody::Public { .. } => panic!("expected a sealed body"),
    }
}

/// The room's secret rotated (a join, a prune or a ban) while a private
/// message was being signed: it is not committed under the old secret, it is
/// sealed again under the new one, re-signed, and committed, keeping its
/// timestamp and its place ahead of what was sent after it.
#[test]
fn a_message_signed_across_a_rotation_is_sealed_again_and_committed_in_order() {
    let mut outbox = Outbox::default();
    let (a, wa) = sealed_entry(&mut outbox, "across the rotation", 10, 1);
    let (b, wb) = sealed_entry(&mut outbox, "after it", 20, 2);
    sign_all(&mut outbox, a, &wa);
    sign_all(&mut outbox, b, &wb);

    let (ready, stale) = outbox.take_ready_sealed_under(&room(), Some(Some(2)));
    assert!(ready.is_empty(), "nothing commits ahead of the stale entry");
    assert_eq!(stale, Some(a));

    let (vk, work) = outbox
        .reseal(&room(), a, &[2u8; 32], 2)
        .expect("sealed again under the current secret");
    assert_eq!(vk, author().verifying_key());
    assert_ne!(work, wa, "new bytes to sign");
    sign_all(&mut outbox, a, &work);

    let (ready, stale) = outbox.take_ready_sealed_under(&room(), Some(Some(2)));
    assert_eq!(stale, None);
    assert_eq!(texts(&ready), ["across the rotation", "after it"]);
    assert_eq!(version_of(&ready[0]), 2, "committed under the new secret");
    assert_eq!(
        ready[0].messages[0].message.time,
        (SystemTime::UNIX_EPOCH + Duration::from_millis(10)).into(),
        "keeping its Enter-time timestamp"
    );
    ready[0].authorized()[0]
        .validate(&author().verifying_key())
        .expect("the new signature covers the resealed message");
}

#[test]
fn resealing_is_bounded() {
    let mut outbox = Outbox::default();
    let (a, _) = sealed_entry(&mut outbox, "keeps rotating", 10, 1);
    for v in 2..2 + MAX_RESEALS {
        assert!(outbox.reseal(&room(), a, &[3u8; 32], v).is_some());
    }
    assert!(
        outbox.reseal(&room(), a, &[3u8; 32], 99).is_none(),
        "bounded"
    );
    let rows = outbox.pending_rows(&room(), &author().verifying_key());
    assert!(
        rows[0].failed.is_some(),
        "failed, text kept for the composer"
    );
}

/// A stale entry that cannot be sealed again fails, and the entries behind it
/// still commit: one failure never strands the queue.
#[test]
fn a_reseal_that_fails_does_not_strand_what_follows() {
    let current = Some(([2u8; 32], 2));
    // At the bound.
    let mut outbox = Outbox::default();
    let (a, wa) = sealed_entry(&mut outbox, "keeps rotating", 1, 1);
    let (b, wb) = sealed_entry(&mut outbox, "behind it", 2, 2);
    // Sealed again at v1 each time, so at current v2 it is stale and sealed
    // at or below the current version: only the bound fails it.
    for _ in 0..MAX_RESEALS {
        outbox.reseal(&room(), a, &[9u8; 32], 1).unwrap();
    }
    let _ = wa;
    let work = outbox.entry(&room(), a).unwrap().work();
    sign_all(&mut outbox, a, &work);
    sign_all(&mut outbox, b, &wb);
    let (ready, resign) = outbox.take_committable(&room(), current);
    assert!(resign.is_empty());
    assert_eq!(texts(&ready), ["behind it"]);
    assert!(outbox.pending_rows(&room(), &author().verifying_key())[0]
        .failed
        .is_some());

    // No current secret on this device, and nothing to seal from: each fails,
    // and the public entry behind them commits.
    for (current, make) in [
        (
            None,
            sealed_entry as fn(&mut Outbox, &str, u64, u32) -> (u64, SigningWork),
        ),
        (current, sealed_without_input),
    ] {
        let mut outbox = Outbox::default();
        let (a, wa) = make(&mut outbox, "stale", 1, 1);
        let (b, wb) = send(&mut outbox, "public behind it", 2);
        sign_all(&mut outbox, a, &wa);
        sign_all(&mut outbox, b, &wb);
        let (ready, resign) = outbox.take_committable(&room(), current);
        assert!(resign.is_empty());
        assert_eq!(texts(&ready), ["public behind it"]);
    }
}

/// A body sealed under a newer version than this device holds is never sealed
/// down to the older secret.
#[test]
fn a_reseal_never_moves_to_an_older_secret() {
    let mut outbox = Outbox::default();
    let (a, wa) = sealed_entry(&mut outbox, "sealed at v3", 1, 3);
    sign_all(&mut outbox, a, &wa);
    let (ready, resign) = outbox.take_committable(&room(), Some(([2u8; 32], 2)));
    assert!(ready.is_empty() && resign.is_empty());
    assert!(outbox.pending_rows(&room(), &author().verifying_key())[0]
        .failed
        .is_some());

    // The composer takes the failed send back and drops the entry. Sending
    // it again is a new message, and still not one sealed below v3.
    outbox.discard(&room(), a);
    assert!(!outbox.has_room(&room()));
    assert!(!outbox.may_seal_at(&room(), 2));
    assert!(outbox.may_seal_at(&room(), 3));
    assert!(outbox.may_seal_at(&room(), 4));
}

/// The highest version sealed under in a room is kept past the entries that
/// set it (commit, failure, discard, a send again), per room, until the user
/// leaves the room, which ends it even once the queue has drained.
#[test]
fn the_sealed_mark_follows_a_reseal_and_ends_with_the_room() {
    let other = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
    let mut outbox = Outbox::default();
    let (p, wp) = send(&mut outbox, "public", 1);
    sign_all(&mut outbox, p, &wp);
    assert!(outbox.may_seal_at(&room(), 0), "public entries set no mark");

    let (a, wa) = sealed_entry(&mut outbox, "sealed at v1", 2, 1);
    assert!(!outbox.may_seal_at(&room(), 0));
    assert!(outbox.may_seal_at(&room(), 1));

    sign_all(&mut outbox, a, &wa);
    let (_, resign) = outbox.take_committable(&room(), Some(([2u8; 32], 2)));
    assert_eq!(resign.len(), 1, "sealed again at v2");
    assert!(!outbox.may_seal_at(&room(), 1));
    assert!(outbox.may_seal_at(&room(), 2));
    assert!(
        outbox.may_seal_at(&other, 0),
        "another room is not held to it"
    );

    // The resealed entry commits: the queue drains, the mark stays.
    let (id, _, work) = resign.into_iter().next().unwrap();
    sign_all(&mut outbox, id, &work);
    let (ready, resign) = outbox.take_committable(&room(), Some(([2u8; 32], 2)));
    assert!(resign.is_empty());
    assert_eq!(texts(&ready), ["sealed at v1"]);
    assert!(!outbox.has_room(&room()), "the queue has drained");
    assert!(!outbox.may_seal_at(&room(), 1), "kept past a commit");

    // A send at v2 fails and the composer takes it back: still kept. Sent
    // again, it is a new entry at v2, which commits and drains the queue.
    let (b, _) = sealed_entry(&mut outbox, "sealed at v2", 3, 2);
    outbox.record_failure(&room(), b, "timed out".to_string());
    outbox.discard(&room(), b);
    assert!(!outbox.has_room(&room()));
    assert!(!outbox.may_seal_at(&room(), 1), "kept past a discard");
    let (c, wc) = sealed_entry(&mut outbox, "sealed at v2", 4, 2);
    sign_all(&mut outbox, c, &wc);
    let (ready, _) = outbox.take_committable(&room(), Some(([2u8; 32], 2)));
    assert_eq!(texts(&ready), ["sealed at v2"]);
    assert!(!outbox.has_room(&room()), "the queue has drained again");
    assert!(!outbox.may_seal_at(&room(), 1), "kept past a send again");

    // The user leaves, through the leave path itself: nothing waits, and the
    // mark still goes with the room.
    let dom = VirtualDom::new(|| rsx! {});
    dom.in_scope(ScopeId::ROOT, || {
        *OUTBOX.write() = outbox;
        super::super::outbox_commit::clear_room_now(room());
        assert!(
            OUTBOX.peek().may_seal_at(&room(), 0),
            "the mark goes with the room"
        );
    });
}

/// The everyday path: public messages, and messages sealed under the current
/// secret (v0 included), commit with no resealing.
#[test]
fn current_and_public_messages_commit_without_resealing() {
    let mut outbox = Outbox::default();
    let (a, wa) = send(&mut outbox, "public", 1);
    let (b, wb) = sealed_entry(&mut outbox, "sealed at v0", 2, 0);
    sign_all(&mut outbox, a, &wa);
    sign_all(&mut outbox, b, &wb);
    let (ready, resign) = outbox.take_committable(&room(), Some(([0u8; 32], 0)));
    assert!(resign.is_empty());
    assert_eq!(texts(&ready), ["public", "sealed at v0"]);

    let mut outbox = Outbox::default();
    let (a, wa) = send(&mut outbox, "public room", 1);
    sign_all(&mut outbox, a, &wa);
    let (ready, resign) = outbox.take_committable(&room(), None);
    assert!(resign.is_empty());
    assert_eq!(
        texts(&ready),
        ["public room"],
        "a public room has no secret"
    );
}

/// Both halves of a reaction swap are sealed again, and both must be signed
/// again before it commits.
#[test]
fn every_message_of_an_entry_is_sealed_again() {
    use super::super::seal::SealInput;
    use river_core::room_state::content::ActionContentV1;
    let mut outbox = Outbox::default();
    let target = river_core::room_state::message::MessageId(freenet_scaffold::util::FastHash(1));
    let half = |action: ActionContentV1, ms: u64| {
        let seal = SealInput::Action(action);
        let (mut message, _) = message("half", ms);
        message.content = seal.seal(&[1u8; 32], 1);
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&message, &mut bytes).unwrap();
        (message, bytes, Some(seal))
    };
    let (id, work) = outbox.enqueue_sealed(
        room(),
        PendingKind::Action {
            label: "reaction",
            effects: vec![],
        },
        author().verifying_key(),
        vec![
            half(
                ActionContentV1::remove_reaction(target.clone(), "a".into()),
                1,
            ),
            half(ActionContentV1::reaction(target, "b".into()), 1),
        ],
    );
    sign_all(&mut outbox, id, &work);
    let (_, resign) = outbox.take_committable(&room(), Some(([2u8; 32], 2)));
    let (_, _, work) = resign.into_iter().next().unwrap();
    assert_eq!(work.len(), 2, "both halves are signed again");
    outbox.record_signature(&room(), id, 0, author().sign(&work[0].1));
    assert!(!outbox.has_ready(&room()), "one half signed is not enough");
    outbox.record_signature(&room(), id, 1, author().sign(&work[1].1));
    let (ready, _) = outbox.take_committable(&room(), Some(([2u8; 32], 2)));
    for m in &ready[0].messages {
        assert!(matches!(
            m.message.content,
            RoomMessageBody::Private {
                secret_version: 2,
                ..
            }
        ));
    }
}

/// What `commit_ready_now` marks the room for: an edit or a delete. A send
/// keeps the composer's draft instead, and a reaction (added, taken back or
/// swapped) shows no loading at all.
#[test]
fn only_an_edit_or_a_delete_lights_the_wait_dots() {
    let target = || river_core::room_state::message::MessageId(freenet_scaffold::util::FastHash(1));
    let react = || PendingEffect::React {
        target: target(),
        emoji: "👍".to_string(),
    };
    let unreact = || PendingEffect::Unreact {
        target: target(),
        emoji: "🎉".to_string(),
    };
    let action = |label, effects| PendingKind::Action { label, effects };
    for (kind, lights) in [
        (
            PendingKind::Send {
                text: "a send".to_string(),
                reply: None,
            },
            false,
        ),
        (action("reaction", vec![react()]), false),
        (action("reaction", vec![unreact()]), false),
        (action("reaction", vec![unreact(), react()]), false),
        (
            action(
                "edit",
                vec![PendingEffect::Edit {
                    target: target(),
                    text: "changed".to_string(),
                }],
            ),
            true,
        ),
        (
            action("delete", vec![PendingEffect::Delete { target: target() }]),
            true,
        ),
    ] {
        assert_eq!(kind.lights_wait_dots(), lights, "{kind:?}");
    }
}

/// Regression test: once `sealed_high` reaches v2 for a room, `take_committable`
/// must neither commit an entry sealed at v1 nor reseal an entry from v0 to v1
/// if the room's current secret pointer temporarily moves back to v1.
#[test]
fn take_committable_refuses_commit_and_reseal_below_sealed_high() {
    // Scenario A: v1 entry ready while sealed_high is already 2 and current regressed to 1.
    let mut outbox = Outbox::default();
    let (e1, w1) = sealed_entry(&mut outbox, "sealed at one", 10, 1);
    let (e2, w2) = sealed_entry(&mut outbox, "sealed at two", 20, 2);
    sign_all(&mut outbox, e1, &w1);
    sign_all(&mut outbox, e2, &w2);
    assert_eq!(outbox.sealed_high(&room()), Some(2));

    let (ready, resign) = outbox.take_committable(&room(), Some(([1u8; 32], 1)));
    assert!(
        ready.is_empty(),
        "must not commit v1 entry when sealed_high is 2"
    );
    assert!(
        resign.is_empty(),
        "must not reseal under downgraded v1 when sealed_high is 2"
    );
    assert_eq!(
        outbox.entry(&room(), e1).unwrap().state,
        PendingState::Failed(KEY_NOT_YET_HERE.to_string()),
        "v1 entry fails rather than committing below sealed_high"
    );
    assert_eq!(
        outbox.entry(&room(), e2).unwrap().state,
        PendingState::Failed(KEY_NOT_YET_HERE.to_string()),
        "v2 entry also fails when current secret is older than v2"
    );

    // Scenario B: v0 entry ready while sealed_high is 2 and current regressed to 1.
    let mut outbox = Outbox::default();
    let (e0, w0) = sealed_entry(&mut outbox, "sealed at zero", 10, 0);
    let (e2, _w2) = sealed_entry(&mut outbox, "sealed at two", 20, 2);
    sign_all(&mut outbox, e0, &w0);
    assert_eq!(outbox.sealed_high(&room()), Some(2));

    let (ready, resign) = outbox.take_committable(&room(), Some(([1u8; 32], 1)));
    assert!(ready.is_empty());
    assert!(
        resign.is_empty(),
        "must not reseal v0 entry to downgraded v1 when sealed_high is 2"
    );
    let entry = outbox
        .entry(&room(), e0)
        .expect("failed v0 entry stays in outbox");
    assert_eq!(
        entry.state,
        PendingState::Failed(KEY_NOT_YET_HERE.to_string())
    );
    assert_eq!(
        outbox.entry(&room(), e2).unwrap().state,
        PendingState::Signing,
        "later still-signing v2 entry stays untouched"
    );
}

/// freenet/river#1253: a reply built against a room whose newest message is
/// dated ahead of this clock sorts after it under the room's `(time, id)` key.
#[test]
fn a_reply_to_a_future_dated_message_sorts_after_it() {
    use river_core::room_state::message::AuthorizedMessageV1;
    use river_core::room_state::ChatRoomStateV1;
    let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_800_000_000_000);
    let sk = author();
    let target = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: MemberId::from(&room()),
            author: MemberId::from(&sk.verifying_key()),
            content: RoomMessageBody::public("question".into()),
            time: (now + Duration::from_secs(15)).into(),
        },
        &sk,
    );
    let mut state = ChatRoomStateV1::default();
    state.recent_messages.messages.push(target.clone());
    let newest = crate::util::send_time::newest_message_time(&state, now.into());

    let reply_body =
        RoomMessageBody::reply("answer".into(), target.id(), "A".into(), "question".into());
    let (reply, _bytes, _) = super::super::unsigned_message_at(
        room(),
        &sk.verifying_key(),
        (reply_body, None),
        now,
        newest,
    )
    .expect("builds");
    assert_eq!(
        reply.time,
        (now + Duration::from_secs(15) + Duration::from_millis(1)).into()
    );
    state
        .recent_messages
        .messages
        .push(AuthorizedMessageV1::new(reply.clone(), &sk));
    state
        .recent_messages
        .messages
        .sort_by_key(|m| m.order_key());
    let order: Vec<String> = state
        .recent_messages
        .messages
        .iter()
        .map(|m| m.message.content.to_string_lossy())
        .collect();
    assert_eq!(order.len(), 2);
    assert_eq!(state.recent_messages.messages[0].id(), target.id());

    // Clock ahead or normal, and an empty room: the stamp is now.
    let (m, _, _) = super::super::unsigned_message_at(
        room(),
        &sk.verifying_key(),
        (RoomMessageBody::public("x".into()), None),
        now,
        None,
    )
    .unwrap();
    assert_eq!(m.time, now.into());
}

/// freenet/river#1253: with this clock behind the room, two sends made before the first lands
/// do not tie. The second is stamped after the first, which is still only in the outbox.
#[test]
fn back_to_back_sends_against_one_state_are_stamped_in_order() {
    use river_core::room_state::message::AuthorizedMessageV1;
    use river_core::room_state::ChatRoomStateV1;
    let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_800_000_000_000);
    let sk = author();
    let ahead = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: MemberId::from(&room()),
            author: MemberId::from(&SigningKey::from_bytes(&[5u8; 32]).verifying_key()),
            content: RoomMessageBody::public("fast clock".into()),
            time: (now + Duration::from_secs(15)).into(),
        },
        &SigningKey::from_bytes(&[5u8; 32]),
    );
    let mut state = ChatRoomStateV1::default();
    state.recent_messages.messages.push(ahead);
    let room_newest = crate::util::send_time::newest_message_time(&state, now.into());

    let dom = VirtualDom::new(|| rsx! {});
    dom.in_scope(ScopeId::ROOT, || {
        *OUTBOX.write() = Outbox::default();
        let mut stamps = Vec::new();
        for text in ["first", "second"] {
            let newest = super::super::newest_for_send(
                &room(),
                &sk.verifying_key(),
                room_newest,
                now.into(),
            );
            let (message, bytes, seal) = super::super::unsigned_message_at(
                room(),
                &sk.verifying_key(),
                (RoomMessageBody::public(text.into()), None),
                now,
                newest,
            )
            .expect("builds");
            stamps.push(message.time);
            OUTBOX.write().enqueue_sealed(
                room(),
                PendingKind::Send {
                    text: text.into(),
                    reply: None,
                },
                sk.verifying_key(),
                vec![(message, bytes, seal)],
            );
        }
        assert!(
            stamps[1] > stamps[0],
            "the second send ties or precedes the first: {stamps:?}"
        );
        *OUTBOX.write() = Outbox::default();
    });
}

/// A message beyond `SEND_FUTURE_CAP` is ignored so it cannot pull later sends into the future.
#[test]
fn a_far_future_message_is_ignored_not_contagious() {
    use river_core::room_state::message::AuthorizedMessageV1;
    use river_core::room_state::ChatRoomStateV1;
    let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_800_000_000_000);
    let sk = author();
    let other = SigningKey::from_bytes(&[5u8; 32]);
    let outlier = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: MemberId::from(&room()),
            author: MemberId::from(&other.verifying_key()),
            content: RoomMessageBody::public("far future".into()),
            time: (now + Duration::from_secs(3600)).into(),
        },
        &other,
    );
    let mut state = ChatRoomStateV1::default();
    state.recent_messages.messages.push(outlier);
    let newest = crate::util::send_time::newest_message_time(&state, now.into());
    assert_eq!(newest, None);

    let (reply, _bytes, _) = super::super::unsigned_message_at(
        room(),
        &sk.verifying_key(),
        (RoomMessageBody::public("normal".into()), None),
        now,
        newest,
    )
    .expect("builds");
    assert_eq!(reply.time, now.into());
}

/// A far-future queued outbox entry beyond `SEND_FUTURE_CAP` is ignored by `newest_for_send`
/// so it neither pulls later sends into the future nor masks a valid near-future room message.
#[test]
fn newest_for_send_ignores_far_future_pending_entry() {
    use river_core::room_state::message::AuthorizedMessageV1;
    use river_core::room_state::ChatRoomStateV1;
    let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_800_000_000_000);
    let sk = author();
    let other = SigningKey::from_bytes(&[5u8; 32]);
    let near = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: MemberId::from(&room()),
            author: MemberId::from(&other.verifying_key()),
            content: RoomMessageBody::public("near future".into()),
            time: (now + Duration::from_secs(10)).into(),
        },
        &other,
    );
    let mut state = ChatRoomStateV1::default();
    state.recent_messages.messages.push(near);
    let room_newest = crate::util::send_time::newest_message_time(&state, now.into());

    let (outlier_msg, outlier_bytes, outlier_seal) = super::super::unsigned_message_at(
        room(),
        &sk.verifying_key(),
        (RoomMessageBody::public("stale future pending".into()), None),
        now + Duration::from_secs(3600),
        None,
    )
    .expect("builds");

    let dom = VirtualDom::new(|| rsx! {});
    dom.in_scope(ScopeId::ROOT, || {
        *OUTBOX.write() = Outbox::default();
        OUTBOX.write().enqueue_sealed(
            room(),
            PendingKind::Send {
                text: "stale future pending".into(),
                reply: None,
            },
            sk.verifying_key(),
            vec![(outlier_msg, outlier_bytes, outlier_seal)],
        );
        let newest =
            super::super::newest_for_send(&room(), &sk.verifying_key(), room_newest, now.into());
        assert_eq!(newest, Some((now + Duration::from_secs(10)).into()));
        let (reply, _, _) = super::super::unsigned_message_at(
            room(),
            &sk.verifying_key(),
            (RoomMessageBody::public("reply".into()), None),
            now,
            newest,
        )
        .expect("builds");
        assert_eq!(
            reply.time,
            (now + Duration::from_secs(10) + Duration::from_millis(1)).into()
        );
        *OUTBOX.write() = Outbox::default();
    });
}

/// A reaction swap's removal and new reaction never tie, whatever the newest message
/// before them: at the edge of `SEND_FUTURE_CAP` too. A later send follows both.
#[test]
fn the_messages_of_one_action_are_stamped_in_order() {
    use crate::util::send_time::{send_cap, SEND_FUTURE_CAP};
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
    let target = MessageId(freenet_scaffold::util::FastHash(7));
    for newest in [
        None,
        Some(now + Duration::from_secs(5)),
        Some(now + SEND_FUTURE_CAP),
    ] {
        let bodies = vec![
            (
                RoomMessageBody::remove_reaction(target.clone(), "a".into()),
                None,
            ),
            (RoomMessageBody::reaction(target.clone(), "b".into()), None),
        ];
        let messages = super::super::unsigned_messages_at(
            room(),
            &author().verifying_key(),
            bodies.clone(),
            now,
            newest.map(Into::into),
        )
        .unwrap();
        let times: Vec<_> = messages.iter().map(|(m, _, _)| m.time).collect();
        assert_eq!(
            messages
                .iter()
                .map(|(m, _, _)| &m.content)
                .collect::<Vec<_>>(),
            bodies.iter().map(|(b, _)| b).collect::<Vec<_>>(),
        );
        assert!(times[0] < times[1], "{newest:?}: {times:?}");
        assert_eq!(times[1], times[0] + Duration::from_millis(1));

        let mut outbox = Outbox::default();
        outbox.enqueue_sealed(
            room(),
            PendingKind::Action {
                label: "reaction",
                effects: vec![],
            },
            author().verifying_key(),
            messages,
        );
        let later = now + Duration::from_millis(1);
        assert_eq!(
            outbox.newest_pending_time(&room(), &author().verifying_key(), send_cap(later.into())),
            Some(times[1]),
        );
    }
}

/// A failed entry never reaches the room, so it does not push a later send's time.
#[test]
fn a_failed_entry_does_not_date_later_sends() {
    let mut outbox = Outbox::default();
    let me = author().verifying_key();
    let max = (SystemTime::UNIX_EPOCH + Duration::from_secs(10)).into();
    let (_, _) = send(&mut outbox, "waiting", 10);
    let (failed, _) = send(&mut outbox, "failed", 20);
    outbox.record_failure(&room(), failed, "no".to_string());
    assert_eq!(
        outbox.newest_pending_time(&room(), &me, max),
        Some((SystemTime::UNIX_EPOCH + Duration::from_millis(10)).into())
    );
}
