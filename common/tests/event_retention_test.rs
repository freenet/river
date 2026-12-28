//! Join events have their own window (backlog #728).
//!
//! A room keeps the newest `max_recent_messages` messages that are not events,
//! and beside them the newest half as many events (rounded up). Before this,
//! events and messages shared one window, so a burst of joins in a busy public
//! room pushed the conversation out of history.

use ed25519_dalek::SigningKey;
use freenet_scaffold::ComposableState;
use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersDelta};
use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use std::time::{Duration, SystemTime};

fn sk(n: u16) -> SigningKey {
    let mut b = [3u8; 32];
    b[..2].copy_from_slice(&n.to_le_bytes());
    SigningKey::from_bytes(&b)
}

fn owner() -> SigningKey {
    sk(60_000)
}

fn id(k: &SigningKey) -> MemberId {
    k.verifying_key().into()
}

fn params() -> ChatRoomParametersV1 {
    ChatRoomParametersV1 {
        owner: owner().verifying_key(),
    }
}

fn at(t: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + t)
}

fn config(window: usize, version: u32) -> AuthorizedConfigurationV1 {
    AuthorizedConfigurationV1::new(
        Configuration {
            owner_member_id: id(&owner()),
            configuration_version: version,
            max_recent_messages: window,
            max_members: 500,
            ..Default::default()
        },
        &owner(),
    )
}

fn room(window: usize) -> ChatRoomStateV1 {
    ChatRoomStateV1 {
        configuration: config(window, 1),
        ..Default::default()
    }
}

fn message(who: &SigningKey, t: u64, content: RoomMessageBody) -> AuthorizedMessageV1 {
    AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: id(&owner()),
            author: id(who),
            time: at(t).into(),
            content,
        },
        who,
    )
}

fn chat(who: &SigningKey, t: u64) -> AuthorizedMessageV1 {
    message(who, t, RoomMessageBody::public(format!("chat {t}")))
}

/// What a client sends when `who` accepts an invitation: the member record and
/// the join event.
fn join(who: &SigningKey, t: u64) -> ChatRoomStateV1Delta {
    joins([(who.clone(), t)])
}

fn joins(who: impl IntoIterator<Item = (SigningKey, u64)>) -> ChatRoomStateV1Delta {
    let (mut members, mut events) = (vec![], vec![]);
    for (k, t) in who {
        members.push(AuthorizedMember::new(
            Member {
                owner_member_id: id(&owner()),
                invited_by: id(&owner()),
                member_vk: k.verifying_key(),
            },
            &owner(),
        ));
        events.push(message(&k, t, RoomMessageBody::join_event()));
    }
    ChatRoomStateV1Delta {
        members: Some(MembersDelta::new(members)),
        recent_messages: Some(events),
        ..Default::default()
    }
}

fn says(messages: Vec<AuthorizedMessageV1>) -> ChatRoomStateV1Delta {
    ChatRoomStateV1Delta {
        recent_messages: Some(messages),
        ..Default::default()
    }
}

/// Apply `delta` as the contract does, and check the result is one the
/// contract stores: it verifies, and cleanup leaves it unchanged.
fn apply(state: &mut ChatRoomStateV1, delta: ChatRoomStateV1Delta) {
    let p = params();
    state
        .apply_delta(&state.clone(), &p, &Some(delta))
        .expect("the delta applies");
    assert_stored_form(state);
}

fn assert_stored_form(state: &ChatRoomStateV1) {
    let p = params();
    state.verify(state, &p).expect("the state verifies");
    let mut again = state.clone();
    again.post_apply_cleanup(&p).expect("cleanup runs");
    assert!(&again == state, "cleanup changes an applied state");
}

fn secs(m: &AuthorizedMessageV1) -> u64 {
    let t: SystemTime = m.message.time.into();
    t.duration_since(at(0)).unwrap().as_secs()
}

/// The times of the chat messages held, and of the events held.
fn held(state: &ChatRoomStateV1) -> (Vec<u64>, Vec<u64>) {
    let (events, chat): (Vec<_>, Vec<_>) = state
        .recent_messages
        .messages
        .iter()
        .partition(|m| m.message.content.is_event());
    (
        chat.into_iter().map(secs).collect(),
        events.into_iter().map(secs).collect(),
    )
}

fn is_member(state: &ChatRoomStateV1, k: &SigningKey) -> bool {
    state.members.members.iter().any(|m| m.member.id() == id(k))
}

fn merged(a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> ChatRoomStateV1 {
    let mut out = a.clone();
    out.merge(a, &params(), b).expect("the merge succeeds");
    assert_stored_form(&out);
    out
}

/// The regression test: a full window of conversation survives sixty joins,
/// whether they arrive one at a time or in one delta.
#[test]
fn a_burst_of_joins_does_not_evict_chat_messages() {
    let mut start = room(10);
    apply(
        &mut start,
        says((0..10).map(|t| chat(&owner(), t)).collect()),
    );
    let everything: Vec<u64> = (0..10).collect();

    let mut one_by_one = start.clone();
    for n in 0..60u16 {
        apply(&mut one_by_one, join(&sk(n), 100 + n as u64));
        assert_eq!(held(&one_by_one).0, everything, "after join {n}");
        assert!(
            is_member(&one_by_one, &sk(n)),
            "the newest joiner is a member"
        );
    }

    let mut at_once = start;
    apply(
        &mut at_once,
        joins((0..60u16).map(|n| (sk(n), 100 + n as u64))),
    );
    assert_eq!(held(&at_once).0, everything);
    // The events have a window of their own: the newest five of sixty.
    assert_eq!(held(&at_once).1, (155..160).collect::<Vec<_>>());
    assert!(at_once == one_by_one, "both orders end in the same state");
}

/// The other direction: conversation does not push out a join, so a member who
/// has not spoken yet is not dropped for other people's messages.
#[test]
fn a_burst_of_chat_does_not_evict_joins() {
    let mut s = room(10);
    apply(&mut s, joins((0..3u16).map(|n| (sk(n), n as u64))));
    apply(
        &mut s,
        says((0..60).map(|t| chat(&owner(), 100 + t)).collect()),
    );
    assert_eq!(held(&s), ((150..160).collect(), vec![0, 1, 2]));
    assert!((0..3).all(|n| is_member(&s, &sk(n))));
}

/// Every window size keeps room for a join, and none keeps more events than
/// half its messages, rounded up.
#[test]
fn the_event_window_is_half_the_message_window_rounded_up() {
    for (window, events) in [(1usize, 1usize), (2, 1), (3, 2), (10, 5), (11, 6)] {
        let mut s = room(window);
        apply(&mut s, says((0..20).map(|t| chat(&owner(), t)).collect()));
        apply(&mut s, joins((0..20u16).map(|n| (sk(n), 100 + n as u64))));
        let (chat, joined) = held(&s);
        assert_eq!(
            (chat.len(), joined.len()),
            (window, events),
            "window {window}"
        );
    }
}

/// Two peers holding different windows stop sending each other anything after a
/// few rounds, in the same state. `ahead` is full of events newer than all of
/// `behind`'s records, but short of chat: it must be offered the older chat and
/// not the older events.
#[test]
fn peers_with_different_events_settle_and_stop_resending() {
    let p = params();
    let mut ahead = room(10);
    apply(
        &mut ahead,
        joins((20..30u16).map(|n| (sk(n), 100 + n as u64))),
    );
    let mut behind = room(10);
    apply(
        &mut behind,
        says((0..6).map(|t| chat(&owner(), t)).collect()),
    );
    apply(
        &mut behind,
        joins((0..5u16).map(|n| (sk(n), 10 + n as u64))),
    );

    let offered = behind
        .delta(&behind, &p, &ahead.summarize(&ahead, &p))
        .and_then(|d| d.recent_messages)
        .expect("the older chat is offered");
    assert_eq!(
        offered.iter().map(secs).collect::<Vec<_>>(),
        (0..6).collect::<Vec<_>>(),
        "only the chat: the receiver would drop each older event on arrival"
    );

    for round in 0.. {
        let to_ahead = behind.delta(&behind, &p, &ahead.summarize(&ahead, &p));
        let to_behind = ahead.delta(&ahead, &p, &behind.summarize(&behind, &p));
        if to_ahead.is_none() && to_behind.is_none() {
            break;
        }
        assert!(round < 5, "the peers keep sending each other records");
        if let Some(d) = to_ahead {
            apply(&mut ahead, d);
        }
        if let Some(d) = to_behind {
            apply(&mut behind, d);
        }
    }
    assert!(ahead == behind, "the peers settle in one state");
    assert_eq!(held(&ahead), ((0..6).collect(), (125..130).collect()));
}

/// A ban in one state frees event slots in the merge. The other state's older
/// joins take them whichever side merges.
#[test]
fn a_merge_that_frees_event_slots_fills_them_from_either_side() {
    let mut a = room(10);
    apply(&mut a, joins((20..25u16).map(|n| (sk(n), 100 + n as u64))));
    let mut b = room(10);
    apply(&mut b, joins((0..5u16).map(|n| (sk(n), n as u64))));
    let bans = [23u16, 24].map(|n| {
        AuthorizedUserBan::new(
            UserBan {
                owner_member_id: id(&owner()),
                banned_at: at(200).into(),
                banned_user: id(&sk(n)),
            },
            id(&owner()),
            &owner(),
        )
    });
    apply(
        &mut b,
        ChatRoomStateV1Delta {
            bans: Some(bans.to_vec()),
            ..Default::default()
        },
    );
    let ab = merged(&a, &b);
    assert!(ab == merged(&b, &a), "the merge commutes");
    assert_eq!(held(&ab).1, vec![3, 4, 120, 121, 122]);
}

/// The same when the other state's newer configuration raises the window.
#[test]
fn a_merge_that_raises_the_window_keeps_the_events_it_has_room_for() {
    let mut a = room(4);
    apply(&mut a, joins((20..22u16).map(|n| (sk(n), 100 + n as u64))));
    let mut b = room(4);
    b.configuration = config(10, 2);
    apply(&mut b, joins((0..5u16).map(|n| (sk(n), n as u64))));
    let ab = merged(&a, &b);
    assert!(ab == merged(&b, &a), "the merge commutes");
    assert_eq!(held(&ab).1, vec![2, 3, 4, 120, 121]);
}

/// A state stored under the old shared window can hold more events than the
/// event window. The form a client migrates it in keeps the newest of them and
/// every chat message.
#[test]
fn a_state_from_the_shared_window_normalizes_with_its_chat() {
    let mut old = room(20);
    apply(&mut old, says((0..6).map(|t| chat(&owner(), t)).collect()));
    let d = joins((0..14u16).map(|n| (sk(n), 100 + n as u64)));
    old.members.members = d.members.clone().unwrap().added().to_vec();
    old.recent_messages
        .messages
        .extend(d.recent_messages.clone().unwrap());
    old.verify(&old, &params()).expect("the old state verifies");
    old.post_apply_cleanup(&params()).unwrap();
    assert_stored_form(&old);
    assert_eq!(held(&old), ((0..6).collect(), (104..114).collect()));
}

/// One delta may carry both full windows, so a peer that holds nothing can be
/// sent a full room. Small rooms keep the fixed floor.
#[test]
fn the_work_bound_covers_both_full_windows() {
    use river_core::room_state::message::{max_recent_events, messages_work_bound};
    assert_eq!(messages_work_bound(10), 1000);
    assert_eq!(messages_work_bound(1000), 1500);
    for cap in [667, 1000, 1001, 5000] {
        assert!(messages_work_bound(cap) >= cap + max_recent_events(cap));
    }
}
