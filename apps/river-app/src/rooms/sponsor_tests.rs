//! Sponsoring a newcomer, checked against the room contract's own `apply_delta` and `verify`:
//! the record the app signs must be one the contract takes, and the marker must say what a press
//! would do (freenet/river#1222).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use ed25519_dalek::SigningKey;
use river_core::room_state::configuration::AuthorizedConfigurationV1;
use river_core::room_state::member::{AuthorizedMember, Member};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
use river_core::room_state::message::RoomMessageBody;
use river_core::room_state::provisional::{
    AdmissionEvidence, AuthorizedProvisionalMember, PowPolicy, ProvisionalMember, PublicRoomPolicy,
};
use river_core::room_state::{ChatRoomStateV1, ChatRoomStateV1Delta};

use crate::chat::model::NewcomerMark;
use crate::rooms::bans::tests::{TIME, World, at, contract_apply, id, k};
use crate::rooms::outbox::{Action, Outbox};
use crate::rooms::room::LiveRoom;

fn outbox() -> Outbox {
    let ticks = Arc::new(AtomicU64::new(0));
    Outbox::with_clock(Box::new(move || {
        at(TIME + ticks.fetch_add(1, Ordering::Relaxed))
    }))
}

fn minutes(t: SystemTime) -> u32 {
    (t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() / 60) as u32
}

fn next(o: &mut Outbox, room: &LiveRoom) -> Option<ChatRoomStateV1Delta> {
    let mut changed = false;
    o.next_update(room, Instant::now(), &mut changed)
}

fn newcomer() -> SigningKey {
    k(40)
}

fn sponsor(who: &SigningKey) -> Action {
    Action::Sponsor {
        target: id(who).0.0,
    }
}

/// `w`'s public room open to newcomers (no work needed), holding `max_members` members at
/// most, with one newcomer "Nell" who has written.
fn open_state(w: &World, max_members: usize) -> ChatRoomStateV1 {
    let mut state = w.state(false);
    let mut config = state.configuration.configuration.clone();
    config.public_admission = Some(PublicRoomPolicy {
        listed: false,
        max_provisional: 4,
        max_provisional_messages: 8,
        max_provisional_bans: 0,
        pow: Some(PowPolicy {
            difficulty_bits: 0,
            epoch: 1,
        }),
    });
    config.max_members = max_members;
    config.configuration_version += 1;
    state.configuration = AuthorizedConfigurationV1::new(config, w.owner());
    let n = newcomer();
    state
        .provisional
        .entries
        .push(AuthorizedProvisionalMember::new(
            &w.owner().verifying_key(),
            ProvisionalMember {
                member_vk: n.verifying_key(),
                evidence: AdmissionEvidence::Pow { nonce: 0 },
            },
            &n,
        ));
    state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo::new_public(id(&n), 0, "Nell".into()),
            &n,
        ));
    state.recent_messages.messages.push(w.f.message(
        &n,
        200,
        RoomMessageBody::public("hello".into()),
    ));
    // The contract's own judgement of the fixture: what a node would hold.
    let params = river_core::room_state::ChatRoomParametersV1 {
        owner: w.owner().verifying_key(),
    };
    freenet_scaffold::ComposableState::verify(&state, &state, &params)
        .expect("the fixture is a state the contract holds");
    state
}

fn mark(o: &Outbox, room: &LiveRoom) -> Option<NewcomerMark> {
    o.view(room, &minutes)
        .newcomer(id(&newcomer()).0.0)
        .map(|n| n.mark.clone())
}

#[test]
fn the_marker_sponsors_only_for_a_member_and_only_while_the_room_has_room() {
    let w = World::new();
    let o = outbox();
    // The owner and a full member see the control.
    for viewer in [w.owner(), &w.ann] {
        let room = w.room(open_state(&w, 200), viewer);
        assert_eq!(mark(&o, &room), Some(NewcomerMark::Sponsor));
        let view = o.view(&room, &minutes);
        assert_eq!(view.newcomers.len(), 1);
        assert_eq!(view.newcomers[0].name, "Nell");
    }
    // The newcomer themselves: a plain marker.
    let room = w.room(open_state(&w, 200), &newcomer());
    assert_eq!(mark(&o, &room), Some(NewcomerMark::Inert));
    // 5 members (the owner is not one of them) of at most 5, 90% or more: nobody can be
    // sponsored, and the marker says why.
    let room = w.room(open_state(&w, 5), w.owner());
    assert_eq!(
        mark(&o, &room),
        Some(NewcomerMark::NearlyFull { held: 5, max: 5 })
    );
    // 5 of 6 is under 90%.
    let room = w.room(open_state(&w, 6), w.owner());
    assert_eq!(mark(&o, &room), Some(NewcomerMark::Sponsor));
}

#[test]
fn one_press_sends_one_member_record_the_contract_takes() {
    let w = World::new();
    let state = open_state(&w, 200);
    let mut room = w.room(state.clone(), &w.ann);
    let mut o = outbox();
    assert!(o.command(&room, sponsor(&newcomer())));
    // Shown at once as on its way; a second press does nothing.
    let Some(NewcomerMark::Sponsoring(p)) = mark(&o, &room) else {
        panic!("pending: {:?}", mark(&o, &room));
    };
    assert_eq!(p.failed, None);
    assert!(!o.command(&room, sponsor(&newcomer())), "a second press");
    let view = o.view(&room, &minutes);
    assert!(view.notices.is_empty());
    assert_eq!(view.newcomers.len(), 1, "one row, not two");
    // One update: one member record for Nell's key, invited by Ann and signed by her.
    let delta = next(&mut o, &room).expect("goes out");
    let added = delta.members.as_ref().unwrap().added();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].member.member_vk, newcomer().verifying_key());
    assert_eq!(added[0].member.invited_by, id(&w.ann));
    let after = contract_apply(&w, &state, delta);
    assert!(
        after
            .members
            .members
            .iter()
            .any(|m| m.member.member_vk == newcomer().verifying_key())
    );
    assert!(next(&mut o, &room).is_none(), "one at a time");
    assert!(o.answered(&mut room, Ok(())));
    // Taken and held: done, with nothing left to dismiss. The member list shows it.
    assert!(o.is_empty(), "nothing is left behind");
    let view = o.view(&room, &minutes);
    assert!(view.notices.is_empty(), "{:?}", view.notices);
    assert!(view.newcomers.is_empty(), "a member now, not a newcomer");
    assert!(view.members.iter().any(|m| m.nickname == "Nell"));
}

#[test]
fn a_refused_sponsorship_says_whom_and_retry_sends_it_again() {
    let w = World::new();
    let room = w.room(open_state(&w, 200), w.owner());
    let mut live = room.clone();
    let mut o = outbox();
    o.command(&room, sponsor(&newcomer()));
    next(&mut o, &room).unwrap();
    o.answered(&mut live, Err("no".into()));
    let view = o.view(&room, &minutes);
    assert_eq!(
        view.notices[0].text,
        "Your sponsorship of Nell couldn't be sent. Freenet refused it: no"
    );
    assert!(view.notices[0].retry);
    let Some(NewcomerMark::Sponsoring(p)) = mark(&o, &room) else {
        panic!("still marked");
    };
    assert!(p.failed.is_some());
    // A press while refused is a new try that replaces the refused one.
    assert!(o.command(&room, sponsor(&newcomer())));
    assert_eq!(o.view(&room, &minutes).notices.len(), 0);
    assert!(next(&mut o, &room).is_some());
    o.answered(&mut live, Err("still no".into()));
    let entry = o.view(&room, &minutes).notices[0].entry;
    assert!(o.command(&room, Action::Retry { entry }));
    assert!(next(&mut o, &room).is_some());
}

#[test]
fn a_sponsorship_by_another_member_first_settles_ours_without_sending() {
    let w = World::new();
    let state = open_state(&w, 200);
    let mut room = w.room(state, w.owner());
    let mut o = outbox();
    o.command(&room, sponsor(&newcomer()));
    // Ann's sponsorship of the same key reaches the room first.
    let theirs = AuthorizedMember::new(
        Member {
            owner_member_id: id(w.owner()),
            invited_by: id(&w.ann),
            member_vk: newcomer().verifying_key(),
        },
        &w.ann,
    );
    room.apply_delta(super::delta(&theirs)).unwrap();
    assert!(next(&mut o, &room).is_none(), "nothing is sent");
    o.reconcile(&mut room);
    assert!(o.is_empty());
    assert!(o.view(&room, &minutes).notices.is_empty());
}

#[test]
fn a_room_filled_before_it_goes_out_fails_it_with_the_reason() {
    let w = World::new();
    let room = w.room(open_state(&w, 200), w.owner());
    let mut o = outbox();
    o.command(&room, sponsor(&newcomer()));
    // The owner lowered the limit meanwhile.
    let full = w.room(open_state(&w, 5), w.owner());
    assert!(next(&mut o, &full).is_none());
    let view = o.view(&full, &minutes);
    assert_eq!(view.notices.len(), 1);
    assert!(
        view.notices[0]
            .text
            .contains("The room is nearly full (5 of 5 members)"),
        "{}",
        view.notices[0].text
    );
}

#[test]
fn a_newcomer_cannot_sponsor() {
    let w = World::new();
    let room = w.room(open_state(&w, 200), &newcomer());
    let mut o = outbox();
    assert!(o.command(&room, sponsor(&newcomer())));
    assert!(next(&mut o, &room).is_none());
    let view = o.view(&room, &minutes);
    assert_eq!(view.notices.len(), 1, "{:?}", view.notices);
    assert!(view.notices[0].text.starts_with("Your sponsorship"));
}

/// A ban of `who` by the owner, in the room's member `bans` (not the newcomer bans).
fn ban_in_room_bans(w: &World, room: &mut LiveRoom, who: &SigningKey) {
    room.stored
        .room_state
        .bans
        .0
        .push(river_core::room_state::ban::AuthorizedUserBan::new(
            river_core::room_state::ban::UserBan {
                owner_member_id: id(w.owner()),
                banned_at: at(TIME).into(),
                banned_user: id(who),
            },
            id(w.owner()),
            w.owner(),
        ));
}

/// `by`'s sponsorship of the newcomer's key, reaching the room.
fn sponsored_by(w: &World, room: &mut LiveRoom, by: &SigningKey) {
    let record = AuthorizedMember::new(
        Member {
            owner_member_id: id(w.owner()),
            invited_by: id(by),
            member_vk: newcomer().verifying_key(),
        },
        by,
    );
    room.apply_delta(super::delta(&record)).unwrap();
}

/// Ann's sponsorship of the newcomer's key, reaching the room before ours.
fn sponsored_by_ann(w: &World, room: &mut LiveRoom) {
    sponsored_by(w, room, &w.ann);
}

#[test]
fn a_newcomer_banned_in_the_rooms_bans_is_not_offered_sponsor() {
    let w = World::new();
    let mut o = outbox();
    for viewer in [w.owner(), &w.ann] {
        let mut room = w.room(open_state(&w, 200), viewer);
        assert_eq!(
            mark(&o, &room),
            Some(NewcomerMark::Sponsor),
            "before the ban"
        );
        ban_in_room_bans(&w, &mut room, &newcomer());
        // Still listed as the web UI lists newcomers, but the marker does nothing.
        assert_eq!(mark(&o, &room), Some(NewcomerMark::Inert));
        assert!(o.command(&room, sponsor(&newcomer())));
        assert!(next(&mut o, &room).is_none(), "nothing goes out");
    }
    // A room nearly full does not say "nearly full" about someone it would never offer.
    let mut room = w.room(open_state(&w, 5), w.owner());
    ban_in_room_bans(&w, &mut room, &newcomer());
    assert_eq!(mark(&o, &room), Some(NewcomerMark::Inert));
}

/// A refused sponsorship whose newcomer is no newcomer any more by the time it is looked at
/// again: no "SPONSOR AGAIN" chip, and the entry is settled once the room shows it.
fn a_failed_sponsorship_is_dropped_once(change: fn(&World, &mut LiveRoom)) {
    let w = World::new();
    let mut room = w.room(open_state(&w, 200), w.owner());
    let mut o = outbox();
    o.command(&room, sponsor(&newcomer()));
    next(&mut o, &room).unwrap();
    o.answered(&mut room, Err("no".into()));
    assert!(matches!(
        mark(&o, &room),
        Some(NewcomerMark::Sponsoring(p)) if p.failed.is_some()
    ));
    change(&w, &mut room);
    // Shown at once: no chip, whatever the entry says (a banned newcomer keeps a plain one).
    let plain =
        |o: &Outbox, room: &LiveRoom| matches!(mark(o, room), None | Some(NewcomerMark::Inert));
    assert!(plain(&o, &room), "no SPONSOR AGAIN for a non-newcomer");
    // A Retry builds it again into a refusal, and the room's next look settles it.
    let entry = o.view(&room, &minutes).notices[0].entry;
    o.command(&room, Action::Retry { entry });
    assert!(plain(&o, &room));
    let mut changed = false;
    assert!(o.next_update(&room, Instant::now(), &mut changed).is_none());
    assert!(changed);
    assert!(o.is_empty(), "settled, not a failure to retry");
    assert!(o.view(&room, &minutes).notices.is_empty());
    // And reconcile settles one that is only refused.
    let mut room = w.room(open_state(&w, 200), w.owner());
    let mut o = outbox();
    o.command(&room, sponsor(&newcomer()));
    next(&mut o, &room).unwrap();
    o.answered(&mut room, Err("no".into()));
    change(&w, &mut room);
    assert!(o.reconcile(&mut room));
    assert!(o.is_empty(), "settled by reconcile");
}

#[test]
fn a_failed_sponsorship_of_someone_banned_since_is_dropped() {
    a_failed_sponsorship_is_dropped_once(|w, room| ban_in_room_bans(w, room, &newcomer()));
}

#[test]
fn a_failed_sponsorship_of_someone_another_member_sponsored_is_dropped() {
    a_failed_sponsorship_is_dropped_once(sponsored_by_ann);
}

/// The node's answer was a refusal, but the record the room then shows is ours all the same.
#[test]
fn a_failed_sponsorship_the_room_has_after_all_is_dropped() {
    a_failed_sponsorship_is_dropped_once(|w, room| sponsored_by(w, room, w.owner()));
}

#[test]
fn our_sponsorship_the_network_brings_in_before_the_answer_leaves_no_notice() {
    let w = World::new();
    let mut room = w.room(open_state(&w, 200), w.owner());
    let mut o = outbox();
    o.command(&room, sponsor(&newcomer()));
    let delta = next(&mut o, &room).unwrap();
    // Our record reaches the room through the network before the node's answer.
    room.apply_delta(delta).unwrap();
    assert!(o.reconcile(&mut room));
    let notices = o.view(&room, &minutes).notices;
    assert!(notices.is_empty(), "{notices:?}");
    // Nor does the answer that follows.
    o.answered(&mut room, Ok(()));
    let notices = o.view(&room, &minutes).notices;
    assert!(notices.is_empty(), "{notices:?}");
    assert!(o.is_empty());
}

#[test]
fn a_sponsorship_taken_after_another_members_landed_leaves_no_notice() {
    // Ours goes out; Ann's record of the same key reaches the room first; then the node takes
    // ours. The room keeps Ann's.
    let w = World::new();
    let mut room = w.room(open_state(&w, 200), w.owner());
    let mut o = outbox();
    o.command(&room, sponsor(&newcomer()));
    next(&mut o, &room).unwrap();
    sponsored_by_ann(&w, &mut room);
    let anns = room
        .stored
        .room_state
        .members
        .members
        .iter()
        .find(|m| m.member.member_vk == newcomer().verifying_key())
        .cloned()
        .unwrap();
    assert!(o.answered(&mut room, Ok(())));
    let kept = room
        .stored
        .room_state
        .members
        .members
        .iter()
        .find(|m| m.member.member_vk == newcomer().verifying_key())
        .cloned()
        .unwrap();
    // The room keeps the record it had (the contract does not replace a member's record).
    assert!(kept == anns, "Ann's record is the room's");
    let notices = o.view(&room, &minutes).notices;
    assert!(notices.is_empty(), "{notices:?}");
    assert!(o.is_empty());
    assert!(o.view(&room, &minutes).newcomers.is_empty());
}

#[test]
fn newcomers_carry_latest_visible_message_and_keep_it_while_sponsoring() {
    let w = World::new();
    let mut state = open_state(&w, 200);
    let n = newcomer();
    // Add a newer visible text message and a join event for Nell.
    let newer =
        w.f.message(&n, 250, RoomMessageBody::public("second".into()));
    state.recent_messages.messages.push(newer);
    state
        .recent_messages
        .messages
        .push(w.f.message(&n, 260, RoomMessageBody::join_event()));
    // Add a second newcomer "Quill" whose only record is a reaction (no visible message).
    let quill = k(41);
    state
        .provisional
        .entries
        .push(AuthorizedProvisionalMember::new(
            &w.owner().verifying_key(),
            ProvisionalMember {
                member_vk: quill.verifying_key(),
                evidence: AdmissionEvidence::Pow { nonce: 0 },
            },
            &quill,
        ));
    state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo::new_public(id(&quill), 0, "Quill".into()),
            &quill,
        ));
    let target_id = state.recent_messages.messages[0].id();
    state.recent_messages.messages.push(w.f.message(
        &quill,
        270,
        RoomMessageBody::reaction(target_id, "👍".into()),
    ));

    let room = w.room(state.clone(), w.owner());
    let mut o = outbox();
    let view = o.view(&room, &minutes);
    let nell = view.newcomer(id(&n).0.0).expect("Nell listed");
    let newest_shown = view
        .messages
        .iter()
        .rfind(|m| m.text == "second")
        .expect("second message shown")
        .id;
    assert_eq!(nell.latest_message, Some(newest_shown));
    let quill_row = view.newcomer(id(&quill).0.0).expect("Quill listed");
    assert_eq!(quill_row.latest_message, None);

    // While sponsoring Nell is in flight, her waiting entry keeps latest_message.
    assert!(o.command(&room, sponsor(&n)));
    let view_pending = o.view(&room, &minutes);
    let nell_pending = view_pending
        .newcomer(id(&n).0.0)
        .expect("Nell still shown while sponsoring");
    assert_eq!(nell_pending.latest_message, Some(newest_shown));

    // Deleting Nell's only visible message drops latest_message to None.
    let del_target = state
        .recent_messages
        .messages
        .iter()
        .rfind(|m| m.message.author == id(&n) && !m.message.content.is_event())
        .expect("Nell's visible message in state")
        .id();
    let mut deleted_state = state.clone();
    deleted_state
        .recent_messages
        .messages
        .retain(|m| m.message.author != id(&n) || m.message.content.is_event());
    deleted_state.recent_messages.messages.push(w.f.message(
        &n,
        280,
        RoomMessageBody::delete(del_target),
    ));
    let deleted_room = w.room(deleted_state, w.owner());
    let deleted_view = outbox().view(&deleted_room, &minutes);
    let nell_after = deleted_view
        .newcomer(id(&n).0.0)
        .expect("Nell still listed via join event");
    assert_eq!(nell_after.latest_message, None);
}

/// One that was sent and never confirmed is not offered again by the marker; dismissing its
/// notice brings the Sponsor control back.
#[test]
fn an_unconfirmed_sponsorship_is_offered_again_once_dismissed() {
    let w = World::new();
    let room = w.room(open_state(&w, 200), w.owner());
    let mut o = outbox();
    o.command(&room, sponsor(&newcomer()));
    next(&mut o, &room).unwrap();
    for _ in 0..crate::rooms::outbox::MAX_FORCED_RECONNECTS {
        o.wants_reconnect(std::time::Duration::ZERO, Instant::now());
    }
    let Some(NewcomerMark::Sponsoring(p)) = mark(&o, &room) else {
        panic!("still marked");
    };
    assert!(p.failed.is_some() && !p.retry, "{p:?}");
    let notice = o.view(&room, &minutes).notices[0].clone();
    assert!(!notice.retry);
    assert!(o.command(
        &room,
        Action::Discard {
            entry: notice.entry
        }
    ));
    assert_eq!(mark(&o, &room), Some(NewcomerMark::Sponsor));
}
