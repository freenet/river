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
    assert!(o.is_empty(), "taken and held: done");
    let view = o.view(&room, &minutes);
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
