//! Building, showing and settling what the user sends, against rooms built the way River builds
//! them (`room_tests::Fixture`). Times come from an injected clock and explicit instants, so
//! nothing here waits on the machine's clock.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ed25519_dalek::SigningKey;
use freenet_scaffold::ComposableState;
use freenet_stdlib::prelude::ContractInstanceId;
use river_core::ecies::decrypt_with_symmetric_key;
use river_core::room_state::ChatRoomParametersV1;
use river_core::room_state::ChatRoomStateV1;
use river_core::room_state::ChatRoomStateV1Delta;
use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::content::{
    ACTION_TYPE_REACTION, ACTION_TYPE_REMOVE_REACTION, ActionContentV1, CONTENT_TYPE_ACTION,
    CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT, ReplyContentV1, TextContentV1,
};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
use river_core::room_state::message::{AuthorizedMessageV1, MessageId, RoomMessageBody};
use river_core::room_state::privacy::{RoomDisplayMetadata, SealedBytes};

use super::*;
use crate::rooms::room::{LiveRoom, message_key};
use crate::rooms::room_tests::{Fixture, SECRET, add_secret};

/// A fixed time long ago (2023-11-14), so nothing depends on today.
const BASE: u64 = 1_700_000_000;

fn minutes(t: SystemTime) -> u32 {
    (t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() / 60) as u32
}

/// An outbox whose clock starts at `BASE` and moves one second each time it is read.
fn outbox() -> Outbox {
    let ticks = Arc::new(AtomicU64::new(0));
    Outbox::with_clock(Box::new(move || {
        SystemTime::UNIX_EPOCH + Duration::from_secs(BASE + ticks.fetch_add(1, Ordering::Relaxed))
    }))
}

fn at(secs: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
}

fn private_room(f: &Fixture) -> LiveRoom {
    LiveRoom::new(f.stored(f.private_state()))
}

fn admitted_by(f: &Fixture, inviter: &SigningKey, who: &SigningKey) -> AuthorizedMember {
    AuthorizedMember::new(
        Member {
            owner_member_id: f.owner_id(),
            invited_by: MemberId::from(&inviter.verifying_key()),
            member_vk: who.verifying_key(),
        },
        inviter,
    )
}

fn admitted(f: &Fixture) -> AuthorizedMember {
    admitted_by(f, &f.owner, &f.me)
}

/// A public room with `me` a member, and one message from the owner and one from `me`.
fn public_state(f: &Fixture) -> ChatRoomStateV1 {
    let mut state = ChatRoomStateV1 {
        configuration: AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: f.owner_id(),
                display: RoomDisplayMetadata::public("Town".into(), None),
                ..Configuration::default()
            },
            &f.owner,
        ),
        ..Default::default()
    };
    state.members.members.push(admitted(f));
    state.recent_messages.messages = vec![
        f.message(
            &f.owner,
            BASE - 100,
            RoomMessageBody::public("from the owner".into()),
        ),
        f.message(&f.me, BASE - 50, RoomMessageBody::public("from me".into())),
    ];
    state
}

fn public_room(f: &Fixture) -> LiveRoom {
    LiveRoom::new(f.stored(public_state(f)))
}

fn with_config(
    f: &Fixture,
    mut state: ChatRoomStateV1,
    edit: impl FnOnce(&mut Configuration),
) -> ChatRoomStateV1 {
    let mut config = state.configuration.configuration.clone();
    edit(&mut config);
    config.configuration_version += 1;
    state.configuration = AuthorizedConfigurationV1::new(config, &f.owner);
    state
}

fn key_of(room: &LiveRoom, author: &SigningKey) -> String {
    let id = MemberId::from(&author.verifying_key());
    room.stored
        .room_state
        .recent_messages
        .messages
        .iter()
        .find(|m| m.message.author == id && !m.message.content.is_action())
        .map(|m| message_key(&m.id()))
        .unwrap()
}

fn say(text: &str) -> Action {
    Action::Send {
        text: text.into(),
        reply_to: None,
    }
}

/// The next update for `room`, sent at `now`.
fn next(outbox: &mut Outbox, room: &LiveRoom, now: Instant) -> Option<ChatRoomStateV1Delta> {
    let mut changed = false;
    outbox.next_update(room, now, &mut changed)
}

/// Send `action`, then take the messages of the update it makes.
fn sent(outbox: &mut Outbox, room: &LiveRoom, action: Action) -> Vec<AuthorizedMessageV1> {
    assert!(outbox.command(room, action));
    next(outbox, room, Instant::now())
        .expect("an update goes out")
        .recent_messages
        .unwrap()
}

fn open(body: &RoomMessageBody, secret: &[u8; 32]) -> (u32, u32, Vec<u8>) {
    match body {
        RoomMessageBody::Private {
            content_type,
            ciphertext,
            nonce,
            secret_version,
            ..
        } => (
            *content_type,
            *secret_version,
            decrypt_with_symmetric_key(secret, ciphertext, nonce).unwrap(),
        ),
        RoomMessageBody::Public { .. } => panic!("a private room's body must be sealed"),
    }
}

fn pending_of(outbox: &Outbox, room: &LiveRoom, text: &str) -> Option<Option<Pending>> {
    outbox
        .view(room, &minutes)
        .messages
        .iter()
        .find(|m| m.text == text)
        .map(|m| m.pending.clone())
}

// What is built ---------------------------------------------------------------------------------

#[test]
fn public_bodies_are_the_web_uis_bodies_signed_with_the_rooms_key() {
    let f = Fixture::new();
    let room = public_room(&f);
    let theirs = key_of(&room, &f.owner);
    let mine = key_of(&room, &f.me);
    let target = room.message_by_key(&theirs).unwrap().id();
    let own_target = room.message_by_key(&mine).unwrap().id();
    let one = |mut outbox: Outbox, action| {
        let m = sent(&mut outbox, &room, action);
        assert_eq!(m.len(), 1);
        assert!(m[0].validate(&f.me.verifying_key()).is_ok());
        assert_eq!(m[0].message.author, f.me_id());
        assert_eq!(m[0].message.room_owner, f.owner_id());
        m[0].message.content.clone()
    };
    assert_eq!(
        one(outbox(), say("hello")),
        RoomMessageBody::public("hello".into())
    );
    assert_eq!(
        one(
            outbox(),
            Action::Send {
                text: "re".into(),
                reply_to: Some(theirs.clone())
            }
        ),
        RoomMessageBody::reply(
            "re".into(),
            target.clone(),
            "Member ".to_owned() + &f.owner_id().to_string(),
            "from the owner".into()
        )
    );
    assert_eq!(
        one(
            outbox(),
            Action::Edit {
                target: mine.clone(),
                text: "fixed".into()
            }
        ),
        RoomMessageBody::edit(own_target.clone(), "fixed".into())
    );
    assert_eq!(
        one(outbox(), Action::Delete { target: mine }),
        RoomMessageBody::delete(own_target)
    );
    assert_eq!(
        one(
            outbox(),
            Action::React {
                target: theirs,
                emoji: "👍".into()
            }
        ),
        RoomMessageBody::reaction(target, "👍".into())
    );
}

#[test]
fn a_private_message_and_reaction_are_sealed_under_the_current_secret() {
    let f = Fixture::new();
    let room = private_room(&f);
    let messages = sent(&mut outbox(), &room, say("secret hello"));
    let (ty, version, plain) = open(&messages[0].message.content, &SECRET);
    assert_eq!((ty, version), (CONTENT_TYPE_TEXT, 0));
    assert_eq!(TextContentV1::decode(&plain).unwrap().text, "secret hello");

    // The fixture's room already holds my 🌱 on the owner's message: a 🎉 replaces it.
    let theirs = key_of(&room, &f.owner);
    let messages = sent(
        &mut outbox(),
        &room,
        Action::React {
            target: theirs.clone(),
            emoji: "🎉".into(),
        },
    );
    let actions: Vec<ActionContentV1> = messages
        .iter()
        .map(|m| {
            let (ty, _, plain) = open(&m.message.content, &SECRET);
            assert_eq!(ty, CONTENT_TYPE_ACTION);
            ActionContentV1::decode(&plain).unwrap()
        })
        .collect();
    let id = room.message_by_key(&theirs).unwrap().id();
    assert_eq!(
        actions,
        [
            ActionContentV1::remove_reaction(id.clone(), "🌱".into()),
            ActionContentV1::reaction(id, "🎉".into())
        ]
    );
}

#[test]
fn a_reply_carries_the_target_its_author_and_a_preview() {
    let f = Fixture::new();
    let room = private_room(&f);
    let target = key_of(&room, &f.owner);
    let mut outbox = outbox();
    let messages = sent(
        &mut outbox,
        &room,
        Action::Send {
            text: "answering".into(),
            reply_to: Some(target.clone()),
        },
    );
    let (ty, _, plain) = open(&messages[0].message.content, &SECRET);
    assert_eq!(ty, CONTENT_TYPE_REPLY);
    let reply = ReplyContentV1::decode(&plain).unwrap();
    assert_eq!(message_key(&reply.target_message_id), target);
    assert_eq!(reply.text, "answering");
    assert_eq!(reply.target_author_name, "Olive");
    // The target as shown: its edited text.
    assert_eq!(reply.target_content_preview, "Hello everyone");
    assert!(
        outbox
            .view(&room, &minutes)
            .messages
            .last()
            .unwrap()
            .reply_to
            .is_some()
    );
}

/// The emoji of `me`'s reactions on `target` in the view.
fn reactions_by_me(outbox: &Outbox, room: &LiveRoom, target: &str) -> Vec<String> {
    let view = outbox.view(room, &minutes);
    let m = view.messages.iter().find(|m| m.key == target).unwrap();
    m.reactions
        .iter()
        .filter(|r| r.by.contains(&view.me))
        .map(|r| r.emoji.clone())
        .collect()
}

/// Each update's reaction actions, as "+emoji" / "-emoji", sending until none is left.
fn reaction_updates(outbox: &mut Outbox, room: &mut LiveRoom) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    while let Some(delta) = next(outbox, room, Instant::now()) {
        let actions: Vec<String> = delta
            .recent_messages
            .unwrap()
            .iter()
            .map(|m| {
                let RoomMessageBody::Public { data, .. } = &m.message.content else {
                    panic!("a public room's action is public");
                };
                let a = ActionContentV1::decode(data).unwrap();
                let sign = match a.action_type {
                    ACTION_TYPE_REACTION => "+",
                    ACTION_TYPE_REMOVE_REACTION => "-",
                    other => panic!("not a reaction action: {other}"),
                };
                format!("{sign}{}", a.reaction_payload().unwrap().emoji)
            })
            .collect();
        out.push(actions);
        assert!(outbox.answered(room, Ok(())));
    }
    out
}

#[test]
fn reacting_toggles_and_replaces_counting_reactions_still_on_their_way() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let target = key_of(&room, &f.owner);
    let mut outbox = outbox();
    let react = |emoji: &str| Action::React {
        target: target.clone(),
        emoji: emoji.into(),
    };
    assert!(outbox.command(&room, react("👍")));
    assert_eq!(reactions_by_me(&outbox, &room, &target), ["👍"]);
    assert!(outbox.command(&room, react("😂")));
    assert_eq!(reactions_by_me(&outbox, &room, &target), ["😂"]);
    assert!(outbox.command(&room, react("😂")));
    assert!(reactions_by_me(&outbox, &room, &target).is_empty());
    assert_eq!(
        reaction_updates(&mut outbox, &mut room),
        [vec!["+👍"], vec!["-👍", "+😂"], vec!["-😂"]]
    );
}

#[test]
fn reacting_toggles_and_replaces_a_reaction_the_room_already_holds() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let target = key_of(&room, &f.owner);
    let id = room.message_by_key(&target).unwrap().id();
    let held = f.message(&f.me, BASE - 10, RoomMessageBody::reaction(id, "👍".into()));
    room.apply_delta(ChatRoomStateV1Delta {
        recent_messages: Some(vec![held]),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(reactions_by_me(&Outbox::default(), &room, &target), ["👍"]);
    let react = |emoji: &str| Action::React {
        target: target.clone(),
        emoji: emoji.into(),
    };

    let mut toggle_off = outbox();
    assert!(toggle_off.command(&room, react("👍")));
    assert!(reactions_by_me(&toggle_off, &room, &target).is_empty());
    assert_eq!(
        reaction_updates(&mut toggle_off, &mut room.clone()),
        [vec!["-👍"]]
    );

    let mut replace = outbox();
    assert!(replace.command(&room, react("🎉")));
    assert_eq!(reactions_by_me(&replace, &room, &target), ["🎉"]);
    assert_eq!(
        reaction_updates(&mut replace, &mut room),
        [vec!["-👍", "+🎉"]]
    );
}

#[test]
fn edits_and_deletions_are_sealed_actions_on_your_own_messages_only() {
    let f = Fixture::new();
    let mut room = private_room(&f);
    let mine = key_of(&room, &f.me);
    let theirs = key_of(&room, &f.owner);
    let mut outbox = outbox();
    let edit = sent(
        &mut outbox,
        &room,
        Action::Edit {
            target: mine.clone(),
            text: "Hi again".into(),
        },
    );
    let (ty, _, plain) = open(&edit[0].message.content, &SECRET);
    assert_eq!(ty, CONTENT_TYPE_ACTION);
    let action = ActionContentV1::decode(&plain).unwrap();
    assert_eq!(message_key(&action.target), mine);
    assert_eq!(action.edit_payload().unwrap().new_text, "Hi again");
    let view = outbox.view(&room, &minutes);
    let shown = view.messages.iter().find(|m| m.key == mine).unwrap();
    assert_eq!(shown.text, "Hi again");
    assert!(shown.edited);
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());

    // Someone else's message: refused here, said above the composer, nothing sent.
    for action in [
        Action::Edit {
            target: theirs.clone(),
            text: "mine now".into(),
        },
        Action::Delete {
            target: theirs.clone(),
        },
    ] {
        assert!(outbox.command(&room, action));
    }
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let view = outbox.view(&room, &minutes);
    assert_eq!(view.notices.len(), 2);
    assert!(view.notices[0].text.contains("only change your own"));
    assert!(!view.notices[0].retry);

    let mut outbox = Outbox::default();
    let delete = sent(
        &mut outbox,
        &room,
        Action::Delete {
            target: mine.clone(),
        },
    );
    let (_, _, plain) = open(&delete[0].message.content, &SECRET);
    assert_eq!(
        ActionContentV1::decode(&plain).unwrap(),
        ActionContentV1::delete(room.message_by_key(&mine).unwrap().id())
    );
    assert!(
        outbox
            .view(&room, &minutes)
            .messages
            .iter()
            .all(|m| m.key != mine),
        "a deletion shows at once"
    );
}

#[test]
fn actions_on_what_is_gone_or_empty_are_said_not_sent() {
    let f = Fixture::new();
    let room = public_room(&f);
    let mine = key_of(&room, &f.me);
    let cases = [
        (say("   "), "Your message couldn't be sent. It is empty."),
        (
            Action::Edit {
                target: mine,
                text: " ".into(),
            },
            "Your edit couldn't be sent. It is empty.",
        ),
        (
            Action::Send {
                text: "re".into(),
                reply_to: Some("12345".into()),
            },
            "Your reply couldn't be sent. The message you replied to is gone.",
        ),
        (
            Action::React {
                target: "12345".into(),
                emoji: "👍".into(),
            },
            "Your reaction couldn't be sent. That message is gone.",
        ),
        (
            Action::Delete {
                target: "12345".into(),
            },
            "Your deletion couldn't be sent. That message is gone.",
        ),
    ];
    for (action, said) in cases {
        let mut outbox = outbox();
        assert!(outbox.command(&room, action));
        assert!(next(&mut outbox, &room, Instant::now()).is_none());
        let view = outbox.view(&room, &minutes);
        assert_eq!(view.notices.len(), 1);
        assert_eq!(view.notices[0].text, said);
        assert!(!view.notices[0].retry, "nothing to send again");
    }
}

#[test]
fn a_message_over_the_rooms_size_limit_is_refused_here_public_or_private() {
    let f = Fixture::new();
    let small = |c: &mut Configuration| c.max_message_size = 20;
    for state in [
        with_config(&f, public_state(&f), small),
        with_config(&f, f.private_state(), small),
    ] {
        let room = LiveRoom::new(f.stored(state));
        let mut outbox = outbox();
        assert!(outbox.command(&room, say("this is far too long for twenty bytes")));
        assert!(next(&mut outbox, &room, Instant::now()).is_none());
        let view = outbox.view(&room, &minutes);
        assert!(
            view.notices[0].text.contains("too long"),
            "{:?}",
            view.notices
        );
    }
}

#[test]
fn a_message_the_room_would_not_keep_is_refused_here() {
    let f = Fixture::new();
    // A room that keeps no messages admits the delta but holds nothing.
    let state = with_config(&f, public_state(&f), |c| c.max_recent_messages = 0);
    let room = LiveRoom::new(f.stored(state));
    let mut outbox = outbox();
    assert!(outbox.command(&room, say("into nothing")));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let view = outbox.view(&room, &minutes);
    assert!(
        view.notices[0]
            .text
            .contains("keeps only its newest messages"),
        "{:?}",
        view.notices
    );
}

// Who can send -----------------------------------------------------------------------------------

#[test]
fn who_cannot_send_is_told_why_and_nothing_goes_out() {
    let f = Fixture::new();

    let mut stored = f.stored(public_state(&f));
    stored.self_sk = None;
    stored.self_vk = Some(f.me.verifying_key());
    let no_key = LiveRoom::new(stored);
    assert_eq!(participation(&no_key), Err(Blocked::NoKey));

    let mut state = public_state(&f);
    state.members.members.clear();
    state.recent_messages.messages.truncate(1);
    let not_member = LiveRoom::new(f.stored(state));
    assert_eq!(participation(&not_member), Err(Blocked::NotMember));

    let mut state = f.private_state();
    state.secrets.encrypted_secrets.clear();
    let no_secret = LiveRoom::new(f.stored(state));
    assert_eq!(participation(&no_secret), Err(Blocked::NoSecret));

    for room in [&no_key, &not_member, &no_secret] {
        let mut outbox = outbox();
        outbox.command(room, say("hi"));
        assert!(next(&mut outbox, room, Instant::now()).is_none());
        let view = outbox.view(room, &minutes);
        assert!(view.send_block.is_some());
        assert_eq!(view.notices.len(), 1, "the refusal is said, not dropped");
    }
    assert!(
        Outbox::default()
            .view(&public_room(&f), &minutes)
            .send_block
            .is_none()
    );
}

#[test]
fn the_owner_can_always_send() {
    let f = Fixture::new();
    let mut stored = f.stored(public_state(&f));
    stored.self_sk = Some(f.owner.clone());
    let room = LiveRoom::new(stored);
    assert_eq!(participation(&room), Ok(()));
    let m = sent(&mut outbox(), &room, say("from the top"));
    assert!(m[0].validate(&f.owner.verifying_key()).is_ok());
}

fn ban(f: &Fixture, who: MemberId) -> AuthorizedUserBan {
    AuthorizedUserBan::new(
        UserBan {
            owner_member_id: f.owner_id(),
            banned_at: at(BASE).into(),
            banned_user: who,
        },
        f.owner_id(),
        &f.owner,
    )
}

#[test]
fn a_banned_member_cannot_send() {
    let f = Fixture::new();
    let mut state = public_state(&f);
    state.bans.0.push(ban(&f, f.me_id()));
    let room = LiveRoom::new(f.stored(state));
    assert_eq!(participation(&room), Err(Blocked::Banned));
}

#[test]
fn a_ban_on_whoever_invited_you_bans_you_too_even_once_you_are_pruned() {
    let f = Fixture::new();
    let inviter = SigningKey::from_bytes(&[7; 32]);
    let inviter_record = admitted_by(&f, &f.owner, &inviter);
    let mine = admitted_by(&f, &inviter, &f.me);
    let mut state = public_state(&f);
    state.members.members = vec![inviter_record.clone()];
    state.recent_messages.messages.truncate(1);
    state
        .bans
        .0
        .push(ban(&f, MemberId::from(&inviter.verifying_key())));
    let mut stored = f.stored(state);
    stored.self_authorized_member = Some(mine);
    stored.invite_chain = vec![inviter_record];
    let room = LiveRoom::new(stored);
    assert_eq!(participation(&room), Err(Blocked::Banned));
}

/// Whether the view says the room no longer has you as a member (which the join dialog uses
/// to tell "already a member" from "in your list but removed"): only for a ban or a member list
/// without you; not for a missing key or secret, and not for someone pruned who can re-add
/// themselves, whether or not they had posted.
#[test]
fn the_view_says_not_a_member_only_when_the_room_has_removed_or_banned_you() {
    let f = Fixture::new();
    let view_of = |room: &LiveRoom| Outbox::default().view(room, &minutes);

    assert!(!view_of(&public_room(&f)).not_member);

    let mut stored = f.stored(public_state(&f));
    stored.self_sk = None;
    stored.self_vk = Some(f.me.verifying_key());
    assert!(!view_of(&LiveRoom::new(stored)).not_member, "no key here");

    let mut state = f.private_state();
    state.secrets.encrypted_secrets.clear();
    let no_secret = view_of(&LiveRoom::new(f.stored(state)));
    assert!(no_secret.send_block.is_some() && !no_secret.not_member);

    let mut state = public_state(&f);
    state.bans.0.push(ban(&f, f.me_id()));
    assert!(
        view_of(&LiveRoom::new(f.stored(state))).not_member,
        "banned"
    );

    let mut state = public_state(&f);
    state.members.members.clear();
    state.recent_messages.messages.truncate(1);
    assert!(
        view_of(&LiveRoom::new(f.stored(state))).not_member,
        "removed, with no way to re-add"
    );

    // Pruned for inactivity: able to re-add themselves, with or without messages still there.
    let mut without_posts = f.stored(pruned(&f, public_state(&f)));
    without_posts.self_authorized_member = Some(admitted(&f));
    assert!(!view_of(&LiveRoom::new(without_posts)).not_member);
    let mut state = public_state(&f);
    state.members.members.clear();
    let mut with_posts = f.stored(state);
    with_posts.self_authorized_member = Some(admitted(&f));
    assert!(!view_of(&LiveRoom::new(with_posts)).not_member);
}

// Rejoining -------------------------------------------------------------------------------------

/// `state` with `me` pruned: not a member, and none of my messages left.
fn pruned(f: &Fixture, mut state: ChatRoomStateV1) -> ChatRoomStateV1 {
    state.members.members.clear();
    let me = f.me_id();
    state
        .recent_messages
        .messages
        .retain(|m| m.message.author != me);
    state
}

fn rejoin_delta(room: &LiveRoom) -> ChatRoomStateV1Delta {
    let mut outbox = outbox();
    assert!(outbox.command(room, say("back again")));
    let delta = next(&mut outbox, room, Instant::now()).expect("goes out");
    // The room takes the message with the member back.
    assert_eq!(
        outbox.view(room, &minutes).messages.last().unwrap().text,
        "back again"
    );
    delta
}

#[test]
fn a_pruned_member_rejoins_in_a_private_room_with_a_sealed_nickname() {
    let f = Fixture::new();
    let mut stored = f.stored(pruned(&f, f.private_state()));
    stored.self_authorized_member = Some(admitted(&f));
    let room = LiveRoom::new(stored);
    assert_eq!(participation(&room), Ok(()));
    let delta = rejoin_delta(&room);
    assert_eq!(delta.members.as_ref().unwrap().added(), [admitted(&f)]);
    let info = &delta.member_info.as_ref().unwrap()[0];
    let SealedBytes::Private { .. } = &info.member_info.preferred_nickname else {
        panic!("a private room's nickname must be sealed");
    };
    assert_eq!(
        river_core::ecies::unseal_bytes(&info.member_info.preferred_nickname, Some(&SECRET))
            .unwrap(),
        b"Mia"
    );
}

/// `me`'s record with the post-quantum key and one deputy.
fn record_with_deputy(
    f: &Fixture,
    version: u32,
    nickname: SealedBytes,
    deputy: &SigningKey,
) -> AuthorizedMemberInfo {
    AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version,
            preferred_nickname: nickname,
            deputies: vec![MemberId::from(&deputy.verifying_key())],
            kem_public_key: river_core::pq_kem::published_kem_public_key(&f.me),
        },
        &f.me,
    )
}

/// `state` without a record of `me`'s, but for `kept`.
fn holding(
    f: &Fixture,
    mut state: ChatRoomStateV1,
    kept: &AuthorizedMemberInfo,
) -> ChatRoomStateV1 {
    let records = &mut state.member_info.member_info;
    records.retain(|i| i.member_info.member_id != f.me_id());
    records.push(kept.clone());
    state
}

/// Through the contract's own apply: a member whose deputy banned someone they invited is
/// pruned, and the record the room kept for them is public in a room that is now private, so it
/// cannot be republished. After the rejoin the deputy and the ban are still there, whichever
/// record a peer sees first. Several deputies, because signing at the kept version left the
/// outcome to which signature digest was greater.
#[test]
fn rejoining_past_an_unusable_record_keeps_the_deputies_and_their_bans() {
    let f = Fixture::new();
    let me = f.me_id();
    let params = ChatRoomParametersV1 {
        owner: f.owner.verifying_key(),
    };
    let target = SigningKey::from_bytes(&[3; 32]);
    let target_id = MemberId::from(&target.verifying_key());
    for (seed, cached) in (10..18).flat_map(|seed| [(seed, false), (seed, true)]) {
        let case = format!("deputy {seed}, cached {cached}");
        let deputy = SigningKey::from_bytes(&[seed; 32]);
        let deputy_id = MemberId::from(&deputy.verifying_key());
        let kept = record_with_deputy(&f, 3, SealedBytes::public(b"Mia".to_vec()), &deputy);
        let mut state = holding(&f, pruned(&f, f.private_state()), &kept);
        state.members.members = vec![
            admitted(&f),
            admitted_by(&f, &f.owner, &deputy),
            admitted_by(&f, &f.me, &target),
        ];
        state.bans.0 = vec![AuthorizedUserBan::new(
            UserBan {
                owner_member_id: f.owner_id(),
                banned_at: at(BASE).into(),
                banned_user: target_id,
            },
            deputy_id,
            &deputy,
        )];
        state.recent_messages.messages.push(f.message(
            &deputy,
            BASE,
            f.private_body(CONTENT_TYPE_TEXT, 1, b"banned them"),
        ));
        // The room does not prune whoever a current secret is sealed to. The app has the secret
        // from the invitation instead.
        state.secrets.encrypted_secrets.clear();
        state.post_apply_cleanup(&params).unwrap();

        // Preconditions: pruned, yet the record and the ban are kept.
        let listed =
            |state: &ChatRoomStateV1| state.members.members.iter().any(|m| m.member.id() == me);
        assert!(!listed(&state), "{case}");
        assert_eq!(state.member_info.canonical(me), Some(&kept), "{case}");
        assert_eq!(state.bans.0.len(), 1, "{case}");

        let mut stored = f.stored(state.clone());
        stored.self_authorized_member = Some(admitted(&f));
        stored.self_nickname = Some("Mia".into());
        stored.self_member_info = cached.then(|| kept.clone());
        stored.invitation_secrets.insert(0, SECRET);
        let delta = rejoin_delta(&LiveRoom::new(stored));
        let info = delta.member_info.as_ref().unwrap()[0].clone();
        assert_eq!(
            river_core::ecies::unseal_bytes(&info.member_info.preferred_nickname, Some(&SECRET))
                .unwrap(),
            b"Mia"
        );
        assert!(info.member_info.preferred_nickname.is_private(), "{case}");

        let mut rejoined = state.clone();
        rejoined.apply_delta(&state, &params, &Some(delta)).unwrap();
        // A peer that meets the rejoin record first and the old one after.
        let mut reversed = holding(&f, rejoined.clone(), &info);
        reversed.merge(&reversed.clone(), &params, &state).unwrap();
        for (order, state) in [("rejoin last", &rejoined), ("rejoin first", &reversed)] {
            assert!(listed(state), "{order}, {case}");
            let held = state.member_info.canonical(me).unwrap();
            assert_eq!(held.member_info.deputies, [deputy_id], "{order}, {case}");
            assert_eq!(held, &info, "the sealed nickname wins ({order}, {case})");
            assert_eq!(state.bans.0.len(), 1, "{order}, {case}");
        }
    }
}

/// With nothing cached, a usable record the room kept is the member's last signed word: it goes
/// back as it is, whether or not a nickname is stored.
#[test]
fn a_usable_record_the_room_kept_is_sent_back_unchanged() {
    let f = Fixture::new();
    let deputy = SigningKey::from_bytes(&[3; 32]);
    let kept = record_with_deputy(&f, 3, SealedBytes::public(b"Renamed".to_vec()), &deputy);
    for nickname in [Some("Older".to_string()), None] {
        let mut stored = f.stored(holding(&f, pruned(&f, public_state(&f)), &kept));
        stored.self_authorized_member = Some(admitted(&f));
        stored.self_member_info = None;
        stored.self_nickname = nickname;
        let delta = rejoin_delta(&LiveRoom::new(stored));
        assert_eq!(delta.member_info.unwrap(), vec![kept.clone()]);
    }
}

/// A kept record without the post-quantum key goes back one version up with the key and its
/// deputies. An older stored copy does not stand in for it: re-signing that one would reuse the
/// kept record's version.
#[test]
fn a_rejoin_adds_the_key_to_the_kept_record_not_to_an_older_stored_one() {
    let f = Fixture::new();
    let deputy = SigningKey::from_bytes(&[3; 32]);
    let public = SealedBytes::public(b"Mia".to_vec());
    let mut kept = record_with_deputy(&f, 4, public, &deputy).member_info;
    kept.kem_public_key = None;
    let older = MemberInfo {
        version: 3,
        deputies: Vec::new(),
        ..kept.clone()
    };
    let sign = |info: &MemberInfo| AuthorizedMemberInfo::new_with_member_key(info.clone(), &f.me);
    for cached in [None, Some(sign(&older))] {
        let mut stored = f.stored(holding(&f, pruned(&f, public_state(&f)), &sign(&kept)));
        stored.self_authorized_member = Some(admitted(&f));
        stored.self_member_info = cached;
        let delta = rejoin_delta(&LiveRoom::new(stored));
        assert_eq!(
            delta.member_info.unwrap()[0].member_info,
            MemberInfo {
                version: 5,
                kem_public_key: river_core::pq_kem::published_kem_public_key(&f.me),
                ..kept.clone()
            }
        );
    }
}

/// The record to start from is the newer of the cached one and the one the room kept, so an
/// older copy does not bring back a revoked deputy. With no nickname stored, the record's own is
/// sealed.
#[test]
fn a_rejoin_starts_from_the_newer_of_the_cached_and_kept_records() {
    let f = Fixture::new();
    let deputy = SigningKey::from_bytes(&[3; 32]);
    let older = record_with_deputy(&f, 3, SealedBytes::public(b"Mia".to_vec()), &deputy);
    let newer = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            version: 4,
            deputies: Vec::new(),
            ..older.member_info.clone()
        },
        &f.me,
    );
    for (cached, kept) in [(&older, &newer), (&newer, &older)] {
        let mut stored = f.stored(holding(&f, pruned(&f, f.private_state()), kept));
        stored.self_authorized_member = Some(admitted(&f));
        stored.self_member_info = Some(cached.clone());
        stored.self_nickname = None;
        let delta = rejoin_delta(&LiveRoom::new(stored));
        let info = &delta.member_info.unwrap()[0].member_info;
        assert_eq!((info.version, info.deputies.len()), (5, 0));
        assert_eq!(
            river_core::ecies::unseal_bytes(&info.preferred_nickname, Some(&SECRET)).unwrap(),
            b"Mia"
        );
    }
}

/// Nothing can outrank an unusable record at the last version, so the rejoin sends none and the
/// member is still re-added.
#[test]
fn a_rejoin_with_no_version_left_sends_no_record() {
    let f = Fixture::new();
    let deputy = SigningKey::from_bytes(&[3; 32]);
    let last = record_with_deputy(&f, u32::MAX, SealedBytes::public(b"Mia".to_vec()), &deputy);
    let mut stored = f.stored(holding(&f, pruned(&f, f.private_state()), &last));
    stored.self_authorized_member = Some(admitted(&f));
    stored.self_nickname = Some("Mia".into());
    let delta = rejoin_delta(&LiveRoom::new(stored));
    assert!(delta.members.is_some());
    assert_eq!(delta.member_info, None);
}

#[test]
fn a_pruned_member_rejoins_a_public_room_with_ancestors_and_their_stored_nickname() {
    let f = Fixture::new();
    let inviter = SigningKey::from_bytes(&[7; 32]);
    let inviter_record = admitted_by(&f, &f.owner, &inviter);
    let mine = admitted_by(&f, &inviter, &f.me);
    let stored_info = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: 4,
            preferred_nickname: SealedBytes::public(b"Stored Me".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        },
        &f.me,
    );
    let mut stored = f.stored(pruned(&f, public_state(&f)));
    stored.self_authorized_member = Some(mine.clone());
    stored.invite_chain = vec![inviter_record.clone()];
    stored.self_member_info = Some(stored_info.clone());
    let room = LiveRoom::new(stored.clone());
    let delta = rejoin_delta(&room);
    assert_eq!(
        delta.members.as_ref().unwrap().added(),
        [mine, inviter_record]
    );
    // The stored record predates the post-quantum key, so it goes out re-signed one version
    // up with the key, its nickname and deputies kept: a record without the key would leave
    // the member out of new room secrets and direct messages.
    let sent = delta.member_info.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].member_info,
        MemberInfo {
            version: 5,
            kem_public_key: river_core::pq_kem::published_kem_public_key(&f.me),
            ..stored_info.member_info.clone()
        }
    );
    sent[0]
        .verify_signature_with_key(&f.me.verifying_key())
        .unwrap();

    // A stored record that already carries the key is sent as it is.
    let keyed = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            kem_public_key: river_core::pq_kem::published_kem_public_key(&f.me),
            ..stored_info.member_info.clone()
        },
        &f.me,
    );
    stored.self_member_info = Some(keyed.clone());
    let delta = rejoin_delta(&LiveRoom::new(stored.clone()));
    assert_eq!(delta.member_info.unwrap(), [keyed]);

    // With no version left to sign at, the stored record goes out as it is.
    let last = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            version: u32::MAX,
            ..stored_info.member_info.clone()
        },
        &f.me,
    );
    stored.self_member_info = Some(last.clone());
    let delta = rejoin_delta(&LiveRoom::new(stored.clone()));
    assert_eq!(delta.member_info.unwrap(), [last]);

    // With no stored record, the chosen nickname goes out in plain text in a public room.
    stored.self_member_info = None;
    let delta = rejoin_delta(&LiveRoom::new(stored));
    assert_eq!(
        delta.member_info.unwrap()[0].member_info.preferred_nickname,
        SealedBytes::public(b"Mia".to_vec())
    );
}

// Settling --------------------------------------------------------------------------------------

#[test]
fn what_is_sent_shows_at_once_marked_until_the_node_takes_it() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    let messages = sent(&mut outbox, &room, say("on its way"));
    let view = outbox.view(&room, &minutes);
    let shown = view.messages.last().unwrap();
    assert_eq!(shown.author, view.me);
    assert_eq!(
        pending_of(&outbox, &room, "on its way")
            .unwrap()
            .unwrap()
            .failed,
        None
    );
    assert!(
        room.message_by_key(&message_key(&messages[0].id()))
            .is_none()
    );

    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
    assert!(
        room.message_by_key(&message_key(&messages[0].id()))
            .is_some()
    );
    assert_eq!(pending_of(&outbox, &room, "on its way"), Some(None));
}

#[test]
fn an_answer_the_room_does_not_show_stays_unconfirmed_and_is_never_sent_again() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    sent(&mut outbox, &room, say("dropped"));
    // Removed from the room while the update was out: the node's room drops the message.
    let mut state = room.stored.room_state.clone();
    state.members.members.clear();
    room.stored.room_state = state;
    assert!(outbox.answered(&mut room, Ok(())));
    let view = outbox.view(&room, &minutes);
    assert!(
        view.notices[0]
            .text
            .starts_with("Your message: Freenet took it, but the room here doesn't show it.")
            && view.notices[0].text.contains("removed or banned"),
        "{:?}",
        view.notices
    );
    assert!(!view.notices[0].retry);
    // Taken by the node: Retry does nothing, and it never goes out again from here.
    let entry = view.notices[0].entry;
    assert!(!outbox.command(&room, Action::Retry { entry }));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert!(outbox.command(&room, Action::Discard { entry }));
    assert!(outbox.is_empty());
}

#[test]
fn an_answer_for_a_message_sealed_with_a_key_the_room_here_lacks_says_so() {
    let f = Fixture::new();
    let older = private_room(&f);
    let mut state = older.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &[7; 32], &f.me);
    let mut newer = older.clone();
    newer.merge_state(&state).unwrap();
    let mut outbox = outbox();
    sent(&mut outbox, &newer, say("under v1"));
    // The answer lands while the room here is a copy from before the rotation.
    let mut here = older.clone();
    assert!(outbox.answered(&mut here, Ok(())));
    let pending = pending_of(&outbox, &newer, "under v1").unwrap().unwrap();
    assert!(
        pending
            .failed
            .unwrap()
            .contains("doesn't have the key it was sealed with"),
    );
    assert!(!pending.retry);
}

#[test]
fn a_refused_send_stays_with_the_reason_and_a_retry_builds_it_again() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    let first = sent(&mut outbox, &room, say("try me"));
    assert!(outbox.answered(&mut room, Err("no room".into())));
    let pending = pending_of(&outbox, &room, "try me").unwrap().unwrap();
    assert_eq!(
        pending.failed.as_deref(),
        Some("Freenet refused it: no room")
    );
    assert!(
        next(&mut outbox, &room, Instant::now()).is_none(),
        "not again by itself"
    );

    assert!(outbox.command(
        &room,
        Action::Retry {
            entry: pending.entry
        }
    ));
    let again = next(&mut outbox, &room, Instant::now())
        .unwrap()
        .recent_messages
        .unwrap();
    // Refused, so not held: a new send, stamped again (the clock moved on).
    assert_ne!(again[0].id(), first[0].id());
    assert!(again[0].message.time > first[0].message.time);
}

#[test]
fn a_late_update_keeps_its_rooms_turn_so_its_answer_is_not_taken_for_the_next() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    let t0 = Instant::now();
    let wait = Duration::from_secs(60);
    assert!(outbox.command(&room, say("A")));
    next(&mut outbox, &room, t0).unwrap();
    assert!(!outbox.expire(wait, t0 + wait / 2));
    assert!(outbox.expire(wait, t0 + wait));
    assert_eq!(
        pending_of(&outbox, &room, "A")
            .unwrap()
            .unwrap()
            .failed
            .as_deref(),
        Some(LATE)
    );
    assert!(outbox.command(&room, say("B")));
    assert!(
        next(&mut outbox, &room, t0 + wait).is_none(),
        "B waits for A's answer"
    );

    // A's late answer is A's.
    assert!(outbox.answered(&mut room, Ok(())));
    assert_eq!(pending_of(&outbox, &room, "A"), Some(None));
    assert_eq!(
        pending_of(&outbox, &room, "B").unwrap().unwrap().failed,
        None
    );
    assert!(next(&mut outbox, &room, t0 + wait).is_some(), "now B goes");

    // A late refusal fails the late one, not the one after it.
    let mut outbox = Outbox::default();
    assert!(outbox.command(&room, say("C")));
    next(&mut outbox, &room, t0).unwrap();
    outbox.expire(wait, t0 + wait);
    assert!(outbox.command(&room, say("D")));
    assert!(outbox.answered(&mut room, Err("no".into())));
    assert!(
        pending_of(&outbox, &room, "C")
            .unwrap()
            .unwrap()
            .failed
            .unwrap()
            .contains("refused")
    );
    assert_eq!(
        pending_of(&outbox, &room, "D").unwrap().unwrap().failed,
        None
    );
}

#[test]
fn a_late_update_retried_or_resent_after_a_drop_goes_again_unchanged() {
    let f = Fixture::new();
    let mut room = private_room(&f);
    let mut outbox = outbox();
    let wait = Duration::from_secs(60);
    let first = sent(&mut outbox, &room, say("again and again"));
    let t0 = Instant::now();
    assert!(outbox.expire(wait, t0 + wait));
    let entry = pending_of(&outbox, &room, "again and again")
        .unwrap()
        .unwrap()
        .entry;
    // Retry of an unanswered update: not on this connection, which still owes its answer.
    assert!(!outbox.wants_reconnect(wait * 3, t0 + wait));
    assert!(outbox.command(&room, Action::Retry { entry }));
    assert!(next(&mut outbox, &room, t0 + wait).is_none());
    assert!(outbox.wants_reconnect(wait * 3, t0 + wait));

    // On the new connection (with the room's secret rotated meanwhile): the same signed
    // message, since the node may already hold it.
    outbox.requeue();
    assert!(!outbox.wants_reconnect(wait * 3, t0 + wait));
    let mut state = room.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &[7; 32], &f.me);
    room.merge_state(&state).unwrap();
    let resent = next(&mut outbox, &room, t0 + wait)
        .unwrap()
        .recent_messages
        .unwrap();
    assert_eq!(resent, first);
}

#[test]
fn an_unanswered_update_is_settled_when_the_network_brings_it_in() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    let t0 = Instant::now();
    let messages = sent(&mut outbox, &room, say("late"));
    assert!(outbox.expire(Duration::ZERO, t0));
    room.apply_delta(ChatRoomStateV1Delta {
        recent_messages: Some(messages),
        ..Default::default()
    })
    .unwrap();
    assert!(outbox.reconcile(&mut room));
    assert!(outbox.is_empty());
    assert_eq!(pending_of(&outbox, &room, "late"), Some(None));
}

#[test]
fn one_update_per_room_is_out_at_a_time_and_a_lost_one_goes_again_unchanged() {
    let f = Fixture::new();
    let room = public_room(&f);
    let mut outbox = outbox();
    let first = sent(&mut outbox, &room, say("one"));
    assert!(outbox.command(&room, say("two")));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let texts: Vec<String> = outbox
        .view(&room, &minutes)
        .messages
        .iter()
        .map(|m| m.text.clone())
        .collect();
    assert!(texts.ends_with(&["one".to_owned(), "two".to_owned()]));
    outbox.requeue();
    let again = next(&mut outbox, &room, Instant::now())
        .unwrap()
        .recent_messages
        .unwrap();
    assert_eq!(again, first);
}

#[test]
fn a_waiting_message_is_sealed_again_under_a_newer_secret_keeping_its_time() {
    let f = Fixture::new();
    let mut room = private_room(&f);
    let mut outbox = outbox();
    sent(&mut outbox, &room, say("first"));
    assert!(outbox.command(&room, say("second")));
    assert!(outbox.answered(&mut room, Ok(())));

    let v1 = [7u8; 32];
    let mut state = room.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &v1, &f.me);
    room.merge_state(&state).unwrap();
    assert_eq!(room.current_secret().map(|(_, v)| v), Some(1));

    let messages = next(&mut outbox, &room, Instant::now())
        .unwrap()
        .recent_messages
        .unwrap();
    let (_, version, plain) = open(&messages[0].message.content, &v1);
    assert_eq!(version, 1);
    assert_eq!(TextContentV1::decode(&plain).unwrap().text, "second");
    // Stamped when it was written (the clock's second reading), not now.
    assert_eq!(messages[0].message.time, at(BASE + 1).into());
}

/// A public room where `other` is a member too, and the room's key on this computer switches
/// from `me` to `other` (an identity import).
fn identity_replaced(f: &Fixture, other: &SigningKey) -> (LiveRoom, LiveRoom) {
    let mut state = public_state(f);
    state.members.members.push(admitted_by(f, &f.owner, other));
    let before = LiveRoom::new(f.stored(state));
    let mut stored = before.stored.clone();
    stored.self_sk = Some(other.clone());
    let after = LiveRoom::new(stored);
    assert_eq!(participation(&after), Ok(()), "the new identity can send");
    (before, after)
}

#[test]
fn a_message_written_as_another_identity_is_never_sent_as_this_one() {
    let f = Fixture::new();
    let other = SigningKey::from_bytes(&[9; 32]);
    let (before, after) = identity_replaced(&f, &other);
    let mut outbox = outbox();
    assert!(outbox.command(&before, say("as me")));
    let mut changed = false;
    assert!(
        outbox
            .next_update(&after, Instant::now(), &mut changed)
            .is_none()
    );
    assert!(changed);
    // Shown as not sent, with why.
    assert_eq!(
        pending_of(&outbox, &after, "as me")
            .unwrap()
            .unwrap()
            .failed
            .as_deref(),
        Some(IDENTITY_CHANGED)
    );
}

#[test]
fn a_retry_after_the_identity_changed_is_still_refused() {
    let f = Fixture::new();
    let other = SigningKey::from_bytes(&[9; 32]);
    let (mut before, after) = identity_replaced(&f, &other);
    let mut outbox = outbox();
    sent(&mut outbox, &before, say("as me"));
    assert!(outbox.answered(&mut before, Err("busy".into())));
    let entry = pending_of(&outbox, &before, "as me")
        .unwrap()
        .unwrap()
        .entry;
    assert!(outbox.command(&after, Action::Retry { entry }));
    assert!(next(&mut outbox, &after, Instant::now()).is_none());
    assert_eq!(
        pending_of(&outbox, &after, "as me")
            .unwrap()
            .unwrap()
            .failed
            .as_deref(),
        Some(IDENTITY_CHANGED)
    );
}

#[test]
fn retry_and_discard_act_only_on_what_failed_in_their_own_room() {
    let f = Fixture::new();
    let room = public_room(&f);
    let mut other_room = room.clone();
    other_room.stored.owner_vk = SigningKey::from_bytes(&[8; 32]).verifying_key();
    let mut outbox = outbox();
    sent(&mut outbox, &room, say("out"));
    let entry = pending_of(&outbox, &room, "out").unwrap().unwrap().entry;
    // In flight and answered by nobody yet: neither can touch it.
    assert!(!outbox.command(&room, Action::Discard { entry }));
    assert!(!outbox.command(&room, Action::Retry { entry }));
    // Nor from another room once it failed.
    outbox.expire(Duration::ZERO, Instant::now() + Duration::from_secs(1));
    assert!(!outbox.command(&other_room, Action::Discard { entry }));
    assert!(!outbox.command(&other_room, Action::Retry { entry }));
    assert!(outbox.command(&room, Action::Discard { entry }));
    assert!(outbox.is_empty());
}

#[test]
fn the_view_keeps_mention_tokens_for_editing() {
    let f = Fixture::new();
    let mut state = public_state(&f);
    let token = river_core::mention::encode_mention(f.owner_id(), "Olive");
    state.recent_messages.messages.push(f.message(
        &f.me,
        BASE - 5,
        RoomMessageBody::public(format!("hi {token}")),
    ));
    let room = LiveRoom::new(f.stored(state));
    let view = Outbox::default().view(&room, &minutes);
    let m = view.messages.last().unwrap();
    assert_eq!(m.source, format!("hi {token}"));
    assert_ne!(m.text, m.source);
}

#[test]
fn a_chip_names_a_member_the_dialog_can_open() {
    let f = Fixture::new();
    let mut state = public_state(&f);
    let token = river_core::mention::encode_mention(f.owner_id(), "Olive");
    state.recent_messages.messages.push(f.message(
        &f.me,
        BASE - 5,
        RoomMessageBody::public(format!("hi {token}")),
    ));
    let room = LiveRoom::new(f.stored(state));
    let view = Outbox::default().view(&room, &minutes);
    let m = view.messages.last().unwrap();
    let url =
        m.md.rsplit_once('(')
            .and_then(|(_, u)| u.strip_suffix(')'))
            .expect("a chip link");
    let uid = crate::chat::markdown::mention_member(url).expect("the chip carries a member id");
    assert_eq!(uid, f.owner_id().to_string());
    assert!(
        view.members.iter().any(|x| x.uid == uid),
        "the chip's id is a member's uid in the room view"
    );
}

#[test]
fn a_mention_becomes_a_chip_link_with_a_safe_name() {
    let f = Fixture::new();
    let mut state = public_state(&f);
    let known = river_core::mention::encode_mention(f.owner_id(), "Olive");
    state.recent_messages.messages.push(f.message(
        &f.me,
        BASE - 5,
        RoomMessageBody::public(format!("hi {known} [x](rvm-guess:self)")),
    ));
    let room = LiveRoom::new(f.stored(state));
    let view = Outbox::default().view(&room, &minutes);
    let m = view.messages.last().unwrap();
    let scheme = crate::chat::model::mention_scheme();
    assert!(m.md.contains(&format!("]({scheme}:")), "{}", m.md);
    // The name is escaped so it cannot end its own link, and a link the author wrote is kept
    // as written (and so is not a chip: it does not carry this process's scheme).
    assert!(m.md.starts_with("hi [@"), "{}", m.md);
    assert!(m.md.ends_with("[x](rvm-guess:self)"), "{}", m.md);
    assert!(!m.md.contains("(rv:"), "{}", m.md);
    assert!(!m.md.contains(known.as_str()), "{}", m.md);
}

#[test]
fn message_ids_are_stable_keys() {
    let id = MessageId(freenet_scaffold::util::FastHash(-42));
    assert_eq!(message_key(&id), "-42");
}

#[test]
fn a_waiting_message_is_never_sealed_back_under_an_older_secret() {
    let f = Fixture::new();
    let older = private_room(&f);
    let mut state = older.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &[7; 32], &f.me);
    let mut newer = older.clone();
    newer.merge_state(&state).unwrap();
    let mut outbox = outbox();
    let first = sent(&mut outbox, &newer, say("under v1"));
    assert!(outbox.answered(&mut newer.clone(), Err("busy".into())));
    // Retried against a copy of the room from before the rotation (after a restart): it is not
    // sealed back to v0, and says why.
    let entry = pending_of(&outbox, &newer, "under v1")
        .unwrap()
        .unwrap()
        .entry;
    assert!(outbox.command(&older, Action::Retry { entry }));
    assert!(next(&mut outbox, &older, Instant::now()).is_none());
    let pending = pending_of(&outbox, &newer, "under v1").unwrap().unwrap();
    assert!(pending.failed.unwrap().contains("newer key hasn't reached"));
    assert_eq!(outbox.entries[0].messages, first, "not resealed");
    // Once the room here catches up, Retry sends it.
    assert!(outbox.command(&newer, Action::Retry { entry }));
    let again = next(&mut outbox, &newer, Instant::now()).unwrap();
    for m in again.recent_messages.unwrap() {
        assert_eq!(m.message.content.secret_version(), Some(1));
    }
}

// An answer owed is never credited to the next update ----------------------------------------

/// Send "A", and queue "B" behind it.
fn a_then_b(outbox: &mut Outbox, room: &LiveRoom) -> Vec<AuthorizedMessageV1> {
    let a = sent(outbox, room, say("A"));
    assert!(outbox.command(room, say("B")));
    a
}

/// B has not gone out, has no answer, and is not in the room.
fn b_untouched(outbox: &Outbox, room: &LiveRoom) {
    assert_eq!(pending_of(outbox, room, "B").unwrap().unwrap().failed, None);
    assert!(
        room.stored
            .room_state
            .recent_messages
            .messages
            .iter()
            .all(|m| room.shown_text(m) != "B")
    );
}

#[test]
fn an_owed_answer_after_the_network_settled_its_update_is_not_the_next_ones() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    let a = a_then_b(&mut outbox, &room);
    // The network brings A in before A's answer.
    room.apply_delta(ChatRoomStateV1Delta {
        recent_messages: Some(a),
        ..Default::default()
    })
    .unwrap();
    assert!(outbox.reconcile(&mut room));
    assert!(
        next(&mut outbox, &room, Instant::now()).is_none(),
        "A's answer is owed"
    );
    // A's answer: consumed, not credited to B.
    assert!(!outbox.answered(&mut room, Err("late".into())));
    b_untouched(&outbox, &room);
    assert!(
        next(&mut outbox, &room, Instant::now()).is_some(),
        "now B goes"
    );
}

#[test]
fn an_owed_answer_after_its_update_was_discarded_is_not_the_next_ones() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    a_then_b(&mut outbox, &room);
    outbox.expire(Duration::ZERO, Instant::now() + Duration::from_secs(1));
    let entry = pending_of(&outbox, &room, "A").unwrap().unwrap().entry;
    assert!(outbox.command(&room, Action::Discard { entry }));
    assert!(
        next(&mut outbox, &room, Instant::now()).is_none(),
        "A's answer is owed"
    );
    assert!(!outbox.answered(&mut room, Ok(())));
    b_untouched(&outbox, &room);
    assert!(
        next(&mut outbox, &room, Instant::now()).is_some(),
        "now B goes"
    );
}

#[test]
fn an_owed_answer_after_its_update_was_retried_is_its_own() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    a_then_b(&mut outbox, &room);
    outbox.expire(Duration::ZERO, Instant::now() + Duration::from_secs(1));
    let entry = pending_of(&outbox, &room, "A").unwrap().unwrap().entry;
    assert!(!outbox.wants_reconnect(Duration::from_secs(600), Instant::now()));
    assert!(outbox.command(&room, Action::Retry { entry }));
    // Nothing goes out on this connection: not A again, not B. A new one is asked for.
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert!(outbox.wants_reconnect(Duration::from_secs(600), Instant::now()));
    assert!(outbox.answered(&mut room, Ok(())));
    assert_eq!(
        pending_of(&outbox, &room, "A"),
        Some(None),
        "A's answer settles A"
    );
    b_untouched(&outbox, &room);
}

#[test]
fn an_answer_owed_too_long_asks_for_a_new_connection() {
    let f = Fixture::new();
    let room = public_room(&f);
    let mut outbox = outbox();
    let t0 = Instant::now();
    assert!(outbox.command(&room, say("A")));
    next(&mut outbox, &room, t0).unwrap();
    let bound = Duration::from_secs(180);
    assert!(!outbox.wants_reconnect(bound, t0 + bound / 2));
    assert!(outbox.wants_reconnect(bound, t0 + bound));
    outbox.requeue();
    assert!(!outbox.wants_reconnect(bound, t0 + bound));
    assert!(
        next(&mut outbox, &room, t0 + bound).is_some(),
        "A goes again"
    );
}

#[test]
fn a_message_never_built_is_not_built_later_as_another_identity() {
    let f = Fixture::new();
    let other = SigningKey::from_bytes(&[9; 32]);
    // A private room where `me` has no secret, so nothing can be built as `me`, and `other`,
    // a member holding the secret, is the identity this computer uses later.
    let mut state = f.private_state();
    state.secrets.encrypted_secrets.clear();
    state
        .members
        .members
        .push(admitted_by(&f, &f.owner, &other));
    add_secret(&f, &mut state, 0, &SECRET, &other);
    let unbuildable = LiveRoom::new(f.stored(state));
    assert_eq!(participation(&unbuildable), Err(Blocked::NoSecret));
    let mut stored = unbuildable.stored.clone();
    stored.self_sk = Some(other.clone());
    let after = LiveRoom::new(stored);
    assert_eq!(participation(&after), Ok(()));
    let mut outbox = outbox();
    assert!(outbox.command(&unbuildable, say("as me")));
    let entry = outbox.view(&unbuildable, &minutes).notices[0].entry;
    assert!(outbox.command(&after, Action::Retry { entry }));
    assert!(next(&mut outbox, &after, Instant::now()).is_none());
    let view = outbox.view(&after, &minutes);
    assert!(
        view.notices
            .iter()
            .any(|n| n.text.contains(IDENTITY_CHANGED))
            || view
                .messages
                .iter()
                .any(|m| m.pending.as_ref().and_then(|p| p.failed.as_deref())
                    == Some(IDENTITY_CHANGED)),
        "{:?}",
        view.notices
    );
}

#[test]
fn a_message_this_computer_cannot_read_offers_nothing_to_edit() {
    let f = Fixture::new();
    let mut state = f.private_state();
    let (ct, nonce) = river_core::ecies::encrypt_with_symmetric_key(
        &[3; 32],
        &TextContentV1::new("unreadable".into()).encode(),
    );
    state.recent_messages.messages.push(f.message(
        &f.me,
        BASE,
        RoomMessageBody::private_text(ct, nonce, 0),
    ));
    let room = LiveRoom::new(f.stored(state));
    let view = Outbox::default().view(&room, &minutes);
    let m = view.messages.last().unwrap();
    assert!(m.text.starts_with("[Encrypted"), "{}", m.text);
    assert_eq!(m.source, "");
}

// Round 3 --------------------------------------------------------------------------------------

#[test]
fn a_waiting_message_in_a_room_that_moved_past_the_key_held_here_is_not_sent_under_the_old_one() {
    let f = Fixture::new();
    let mut room = private_room(&f);
    let mut outbox = outbox();
    a_then_b(&mut outbox, &room);
    // The owner rotates to v1 and seals it to themselves only: this member has no v1.
    let mut state = room.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &[7; 32], &f.owner);
    room.merge_state(&state).unwrap();
    assert_eq!(room.current_secret(), None);
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert_eq!(
        pending_of(&outbox, &room, "B")
            .unwrap()
            .unwrap()
            .failed
            .as_deref(),
        Some(Blocked::NoSecret.reason())
    );
}

#[test]
fn the_cap_and_missing_key_reasons_are_said_in_full() {
    let f = Fixture::new();
    let capped = LiveRoom::new(f.stored(with_config(&f, public_state(&f), |c| {
        c.max_recent_messages = 0
    })));
    let mut outbox = outbox();
    assert!(outbox.command(&capped, say("into nothing")));
    assert_eq!(
        outbox.view(&capped, &minutes).notices[0].text,
        format!("Your message couldn't be sent. {CAPPED}")
    );

    let older = private_room(&f);
    let mut state = older.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &[7; 32], &f.me);
    let mut newer = older.clone();
    newer.merge_state(&state).unwrap();
    let mut outbox = self::outbox();
    sent(&mut outbox, &newer, say("under v1"));
    assert!(outbox.answered(&mut older.clone(), Ok(())));
    assert_eq!(
        pending_of(&outbox, &newer, "under v1")
            .unwrap()
            .unwrap()
            .failed,
        Some(format!(
            "Freenet took it, but the room here doesn't show it. {KEY_NOT_HERE}"
        ))
    );
}

#[test]
fn an_unconfirmed_message_is_settled_when_the_network_brings_it_in() {
    let f = Fixture::new();
    let older = private_room(&f);
    let mut state = older.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &[7; 32], &f.me);
    let mut newer = older.clone();
    newer.merge_state(&state).unwrap();
    let mut outbox = outbox();
    let messages = sent(&mut outbox, &newer, say("under v1"));
    assert!(outbox.answered(&mut older.clone(), Ok(())));
    assert!(!outbox.is_empty());
    newer
        .apply_delta(ChatRoomStateV1Delta {
            recent_messages: Some(messages),
            ..Default::default()
        })
        .unwrap();
    assert!(outbox.reconcile(&mut newer));
    assert!(outbox.is_empty());
}

#[test]
fn an_update_never_answered_costs_a_bounded_number_of_reconnects() {
    let f = Fixture::new();
    let room = public_room(&f);
    let mut outbox = outbox();
    let bound = Duration::from_secs(180);
    let mut t = Instant::now();
    assert!(outbox.command(&room, say("into the void")));
    let mut sends = 0;
    // Bounded here too, so a missing bound fails instead of looping.
    for _ in 0..10 {
        if next(&mut outbox, &room, t).is_none() {
            break;
        }
        sends += 1;
        t += bound;
        assert!(outbox.wants_reconnect(bound, t));
        outbox.requeue();
    }
    assert_eq!(sends, MAX_FORCED_RECONNECTS);
    let pending = pending_of(&outbox, &room, "into the void")
        .unwrap()
        .unwrap();
    assert_eq!(pending.failed.as_deref(), Some(NEVER_ANSWERED));
    assert!(!pending.retry, "Discard only");
    assert!(!outbox.wants_reconnect(bound, t + bound));
}

#[test]
fn the_view_says_who_invited_whom_and_gives_each_members_keys() {
    let f = Fixture::new();
    let room = LiveRoom::new(f.stored(public_state(&f)));
    let view = Outbox::default().view(&room, &minutes);
    let owner = view
        .members
        .iter()
        .find(|m| m.role == crate::chat::model::Role::Owner)
        .unwrap();
    let me = view.member(view.me).unwrap();
    assert_eq!(owner.invited_by, None);
    assert_eq!(me.invited_by, Some(owner.id));
    assert_eq!(owner.uid, f.owner_id().to_string());
    assert_eq!(me.uid, f.me_id().to_string());
    assert_eq!(
        owner.key,
        bs58::encode(f.owner.verifying_key().as_bytes()).into_string()
    );
    assert_eq!(
        me.key,
        bs58::encode(f.me.verifying_key().as_bytes()).into_string()
    );
}

// Your own nickname ----------------------------------------------------------------------------

fn nick(name: &str) -> Action {
    Action::SetNickname {
        nickname: name.into(),
    }
}

/// The record the next update carries, which must be the only one.
fn next_info(outbox: &mut Outbox, room: &LiveRoom) -> (ChatRoomStateV1Delta, AuthorizedMemberInfo) {
    let delta = next(outbox, room, Instant::now()).expect("an update goes out");
    assert!(delta.recent_messages.is_none(), "no message rides along");
    let records = delta.member_info.clone().expect("a member_info record");
    assert_eq!(records.len(), 1);
    let info = records[0].clone();
    (delta, info)
}

/// What the room contract itself makes of `delta` on a copy of `room`: its apply and then its
/// whole-state verify.
fn contract_takes(room: &LiveRoom, delta: ChatRoomStateV1Delta) -> ChatRoomStateV1 {
    use freenet_scaffold::ComposableState;
    let mut copy = room.clone();
    copy.apply_delta(delta).expect("the room takes the delta");
    let state = copy.stored.room_state.clone();
    state
        .verify(&state, &room.params())
        .expect("the resulting state verifies");
    state
}

/// `room` with its owner called `name`.
fn with_owner_called(f: &Fixture, room: &LiveRoom, name: &str) -> LiveRoom {
    let mut room = room.clone();
    let owner = MemberId::from(&f.owner.verifying_key());
    let info = &mut room.stored.room_state.member_info.member_info;
    info.retain(|i| i.member_info.member_id != owner);
    info.push(AuthorizedMemberInfo::new_with_member_key(
        MemberInfo::new_public(owner, 9, name.into()),
        &f.owner,
    ));
    room
}

/// A nickname another member uses is never signed: not when it is chosen, nor when it was taken
/// while the change waited to be sent.
#[test]
fn a_nickname_in_use_is_not_sent() {
    let f = Fixture::new();
    let room = public_room(&f);
    let taken = with_owner_called(&f, &room, "mia_two");
    let refused = |outbox: &mut Outbox| {
        assert!(next(outbox, &taken, Instant::now()).is_none());
        assert!(
            outbox.entries.iter().all(|e| e.info.is_none()),
            "not signed"
        );
        let own = outbox.view(&taken, &minutes).own_nickname;
        let failed = own.and_then(|o| o.failed);
        let said =
            failed
                .into_iter()
                .chain(outbox.entries.iter().filter_map(|e| match &e.status {
                    Status::Failed(why) => Some(why.clone()),
                    _ => None,
                }));
        assert!(
            said.into_iter()
                .any(|why| why.contains(crate::chat::name_tags::NAME_TAKEN_REFUSAL))
        );
    };
    let mut chosen = outbox();
    chosen.command(&taken, nick("Mia Two"));
    refused(&mut chosen);

    let mut waiting = outbox();
    assert!(waiting.command(&room, nick("Mia Two")));
    assert!(
        waiting.entries[0].info.is_some(),
        "signed while it was free"
    );
    refused(&mut waiting);

    // One already sent went out as it was: it is not taken back.
    let mut sent = outbox();
    assert!(sent.command(&room, nick("Mia Two")));
    next_info(&mut sent, &room);
    assert!(next(&mut sent, &taken, Instant::now()).is_none());
    assert!(matches!(sent.entries[0].status, Status::InFlight { .. }));
}

/// A nickname change that failed is not sent again once another member took the name.
#[test]
fn a_nickname_taken_since_is_not_tried_again() {
    let f = Fixture::new();
    let room = public_room(&f);
    let taken = with_owner_called(&f, &room, "mia_two");
    let mut outbox = outbox();
    assert!(outbox.command(&room, nick("Mia Two")));
    outbox.entries[0].status = Status::Failed("the node said no".into());
    let entry = outbox.entries[0].id;
    assert!(outbox.command(&taken, Action::Retry { entry }));
    assert!(next(&mut outbox, &taken, Instant::now()).is_none());
    let own = outbox.view(&taken, &minutes).own_nickname.unwrap();
    let why = own.failed.unwrap();
    assert!(
        why.contains(crate::chat::name_tags::NAME_TAKEN_REFUSAL),
        "{why}"
    );
    // Its holder left: it goes out.
    assert!(outbox.command(&room, Action::Retry { entry }));
    assert!(next(&mut outbox, &room, Instant::now()).is_some());
}

fn shown_name(outbox: &Outbox, room: &LiveRoom) -> String {
    let view = outbox.view(room, &minutes);
    view.member(view.me).unwrap().nickname.clone()
}

#[test]
fn a_public_nickname_is_my_signed_record_at_the_next_version_and_the_room_takes_it() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, nick("  Mia Two  ")));
    let (delta, info) = next_info(&mut outbox, &room);
    assert!(delta.members.is_none(), "a current member is not re-added");
    assert_eq!(info.member_info.member_id, f.me_id());
    // The room holds no record of mine (only the cached nickname), so this is the first.
    assert_eq!(info.member_info.version, 1);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Mia Two".to_vec()),
        "trimmed, and plain in a public room"
    );
    assert!(
        info.verify_signature_with_key(&f.me.verifying_key())
            .is_ok()
    );
    assert!(
        info.verify_signature_with_key(&f.owner.verifying_key())
            .is_err(),
        "signed by me, not the owner"
    );
    let state = contract_takes(&room, delta);
    assert_eq!(state.member_info.canonical(f.me_id()), Some(&info));

    // On its way: shown at once, marked sending.
    assert_eq!(shown_name(&outbox, &room), "Mia Two");
    let view = outbox.view(&room, &minutes);
    let own = view.own_nickname.clone().expect("marked");
    assert_eq!(own.failed, None);
    assert!(view.notices.is_empty());
    // Not yet in the room itself.
    assert_eq!(
        room.view(&minutes)
            .member(room.view(&minutes).me)
            .unwrap()
            .nickname,
        "Mia"
    );

    // Taken: the room shows it, nothing is owed, and the record cached for rejoining follows.
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
    assert_eq!(shown_name(&outbox, &room), "Mia Two");
    assert!(outbox.view(&room, &minutes).own_nickname.is_none());
    assert_eq!(room.stored.self_nickname.as_deref(), Some("Mia Two"));
    assert_eq!(room.stored.self_member_info.as_ref(), Some(&info));
}

#[test]
fn a_private_nickname_is_sealed_under_the_current_secret_and_never_plain() {
    let f = Fixture::new();
    let room = private_room(&f);
    // The room already holds my record at version 0, so the next is 1.
    let mut outbox = outbox();
    assert!(outbox.command(&room, nick("Quiet Mia")));
    let (delta, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.version, 1);
    let SealedBytes::Private { secret_version, .. } = &info.member_info.preferred_nickname else {
        panic!("a private room's nickname must be sealed");
    };
    assert_eq!(*secret_version, 0);
    assert_eq!(
        river_core::ecies::unseal_bytes(&info.member_info.preferred_nickname, Some(&SECRET))
            .unwrap(),
        b"Quiet Mia"
    );
    let state = contract_takes(&room, delta);
    assert_eq!(state.member_info.canonical(f.me_id()), Some(&info));
    assert_eq!(shown_name(&outbox, &room), "Quiet Mia");

    // Under a newer current secret it is sealed under that one.
    let mut newer = room.clone();
    let v1 = [7u8; 32];
    let mut state = newer.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &v1, &f.me);
    newer.merge_state(&state).unwrap();
    let mut fresh = Outbox::default();
    assert!(fresh.command(&newer, nick("Newer Mia")));
    let (_, info) = next_info(&mut fresh, &newer);
    assert_eq!(
        info.member_info.preferred_nickname.secret_version(),
        Some(1)
    );
    assert_eq!(
        river_core::ecies::unseal_bytes(&info.member_info.preferred_nickname, Some(&v1)).unwrap(),
        b"Newer Mia"
    );
}

#[test]
fn a_waiting_nickname_is_sealed_again_under_a_newer_secret_keeping_its_version() {
    let f = Fixture::new();
    let mut room = private_room(&f);
    let mut outbox = outbox();
    sent(&mut outbox, &room, say("first"));
    assert!(outbox.command(&room, nick("Waiting Mia")));
    assert!(outbox.answered(&mut room, Ok(())));
    let v1 = [7u8; 32];
    let mut state = room.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &v1, &f.me);
    room.merge_state(&state).unwrap();
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(
        info.member_info.preferred_nickname.secret_version(),
        Some(1)
    );
    assert_eq!(info.member_info.version, 1);
}

#[test]
fn a_private_room_without_its_secret_refuses_rather_than_send_a_plain_nickname() {
    let f = Fixture::new();
    let mut state = f.private_state();
    state.secrets.encrypted_secrets.clear();
    let room = LiveRoom::new(f.stored(state));
    let mut outbox = outbox();
    outbox.command(&room, nick("Leaky"));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let view = outbox.view(&room, &minutes);
    assert!(view.own_nickname.unwrap().failed.is_some());
    assert_eq!(view.notices.len(), 1);
    assert!(
        view.notices[0]
            .text
            .starts_with("Your nickname couldn't be sent.")
    );
}

#[test]
fn a_nickname_the_room_would_not_take_is_refused_here_and_nothing_goes_out() {
    let f = Fixture::new();
    let state = with_config(&f, public_state(&f), |c| c.max_nickname_size = 8);
    let room = LiveRoom::new(f.stored(state));
    for (name, why) in [
        ("", "can't be empty"),
        ("   ", "can't be empty"),
        ("123456789", "at most 8"),
        ("eve\u{202e}", "can't contain emoji"),
        ("zero\u{200b}width", "can't contain emoji"),
        ("shield \u{1f6e1}", "can't contain emoji"),
    ] {
        let mut outbox = outbox();
        outbox.command(&room, nick(name));
        assert!(
            next(&mut outbox, &room, Instant::now()).is_none(),
            "{name:?} must not go out"
        );
        let view = outbox.view(&room, &minutes);
        assert!(
            view.notices[0].text.contains(why),
            "{name:?}: {}",
            view.notices[0].text
        );
        assert_eq!(
            shown_name(&outbox, &room),
            "Mia",
            "{name:?} changes nothing"
        );
    }
    // At the limit is fine, and the contract's own ceiling holds whatever the room says.
    let mut outbox = outbox();
    outbox.command(&room, nick("12345678"));
    assert!(next(&mut outbox, &room, Instant::now()).is_some());
    let state = with_config(&f, public_state(&f), |c| {
        c.max_nickname_size = river_core::room_state::member_info::NICKNAME_CEILING + 500
    });
    let room = LiveRoom::new(f.stored(state));
    let mut outbox = Outbox::default();
    outbox.command(
        &room,
        nick(&"n".repeat(river_core::room_state::member_info::NICKNAME_CEILING + 1)),
    );
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
}

#[test]
fn a_name_in_use_in_a_private_room_is_refused_and_one_like_it_is_the_users_to_choose() {
    let f = Fixture::new();
    let room = private_room(&f);
    let mut refused = outbox();
    refused.command(&room, nick("Olive"));
    assert!(next(&mut refused, &room, Instant::now()).is_none());
    let mut outbox = outbox();
    outbox.command(&room, nick("Olive 2"));
    let (delta, _) = next_info(&mut outbox, &room);
    contract_takes(&room, delta);
}

#[test]
fn only_a_member_can_set_a_nickname_and_is_told_why_if_not() {
    let f = Fixture::new();
    let mut state = public_state(&f);
    state.members.members.clear();
    state.recent_messages.messages.truncate(1);
    let not_member = LiveRoom::new(f.stored(state));
    let mut stored = f.stored(public_state(&f));
    stored.self_sk = None;
    stored.self_vk = Some(f.me.verifying_key());
    let no_key = LiveRoom::new(stored);
    for room in [&not_member, &no_key] {
        let mut outbox = outbox();
        outbox.command(room, nick("Intruder"));
        assert!(next(&mut outbox, room, Instant::now()).is_none());
        let view = outbox.view(room, &minutes);
        assert!(view.send_block.is_some());
        assert!(view.own_nickname.unwrap().failed.is_some());
        assert_eq!(view.notices.len(), 1);
    }

    // The room itself never installs a record from a key that is no member's, whoever sends
    // it: the record is skipped (not an error, freenet/river#974 X1: another key may hold the
    // same id on another peer), the rest of the delta applies, and the state still verifies.
    let outsider = SigningKey::from_bytes(&[9; 32]);
    let forged = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: 9,
            preferred_nickname: SealedBytes::public(b"Forged".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        },
        &outsider,
    );
    let mut room = public_room(&f);
    let before = room.stored.room_state.member_info.clone();
    room.apply_delta(ChatRoomStateV1Delta {
        member_info: Some(vec![forged.clone()]),
        ..Default::default()
    })
    .expect("a record no key verifies is skipped, not an error");
    let after = &room.stored.room_state;
    assert!(!after.member_info.member_info.contains(&forged));
    assert_eq!(
        after.member_info, before,
        "nothing about member_info changed"
    );
    assert!(after.verify(after, &room.params()).is_ok());
}

#[test]
fn a_banned_member_cannot_set_a_nickname() {
    let f = Fixture::new();
    let mut state = public_state(&f);
    state.bans.0.push(ban(&f, f.me_id()));
    let room = LiveRoom::new(f.stored(state));
    let mut outbox = outbox();
    outbox.command(&room, nick("Banned Mia"));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert_eq!(
        outbox.view(&room, &minutes).notices[0].text,
        format!(
            "Your nickname couldn't be sent. {}",
            Blocked::Banned.reason()
        )
    );
}

#[test]
fn a_member_the_room_removed_for_inactivity_is_told_to_send_a_message_first() {
    // The room drops a member with no recent message as soon as it applies anything, taking
    // a record sent with their re-adding along: the contract's own apply shows it.
    let f = Fixture::new();
    let mut stored = f.stored(pruned(&f, public_state(&f)));
    stored.self_authorized_member = Some(admitted(&f));
    let room = LiveRoom::new(stored);
    let info = f.nickname(&f.me, "Lost");
    let mut copy = room.clone();
    copy.apply_delta(info_delta(&room, &info)).unwrap();
    assert!(copy.stored.room_state.member_info.member_info.is_empty());
    assert!(
        copy.stored.room_state.members.members.is_empty(),
        "the room drops the member again in the same apply"
    );
    assert!(
        outbox_view_blocks(&room),
        "and Save is refused before it is pressed"
    );

    let mut outbox = outbox();
    outbox.command(&room, nick("Back As"));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert_eq!(
        outbox.view(&room, &minutes).notices[0].text,
        format!("Your nickname couldn't be sent. {PRUNED}")
    );
    // After a message re-adds them, the nickname goes.
    let mut room = room;
    let messages = sent(&mut outbox, &room, say("back"));
    assert_eq!(messages.len(), 1);
    assert!(outbox.answered(&mut room, Ok(())));
    let mut outbox = Outbox::default();
    outbox.command(&room, nick("Back As"));
    let (delta, _) = next_info(&mut outbox, &room);
    contract_takes(&room, delta);
}

#[test]
fn my_deputy_grants_survive_a_nickname_change() {
    let f = Fixture::new();
    let mut state = public_state(&f);
    state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: f.me_id(),
                version: 3,
                preferred_nickname: SealedBytes::public(b"Mia".to_vec()),
                deputies: vec![f.owner_id()],
                kem_public_key: None,
            },
            &f.me,
        ));
    let room = LiveRoom::new(f.stored(state));
    let mut outbox = outbox();
    outbox.command(&room, nick("Mia With Deputy"));
    let (delta, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.version, 4);
    assert_eq!(info.member_info.deputies, [f.owner_id()]);
    contract_takes(&room, delta);
}

#[test]
fn nicknames_in_a_row_go_out_in_order_at_rising_versions_and_a_newer_one_replaces_one_unsent() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("One"));
    // One is out; two and three wait. Three replaces two, which was never sent.
    let (_, one) = next_info(&mut outbox, &room);
    outbox.command(&room, nick("Two"));
    outbox.command(&room, nick("Three"));
    assert!(
        next(&mut outbox, &room, Instant::now()).is_none(),
        "one at a time"
    );
    assert_eq!(shown_name(&outbox, &room), "Three");
    assert!(outbox.answered(&mut room, Ok(())));
    let (delta, three) = next_info(&mut outbox, &room);
    assert!(three.member_info.version > one.member_info.version);
    assert_eq!(
        three.member_info.preferred_nickname,
        SealedBytes::public(b"Three".to_vec())
    );
    let state = contract_takes(&room, delta);
    assert_eq!(state.member_info.canonical(f.me_id()), Some(&three));
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
    assert_eq!(shown_name(&outbox, &room), "Three");
}

#[test]
fn a_nickname_goes_in_order_with_messages_written_around_it() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, say("before"));
    outbox.command(&room, nick("Between"));
    outbox.command(&room, say("after"));
    let mut order = Vec::new();
    while let Some(delta) = next(&mut outbox, &room, Instant::now()) {
        order.push(match (&delta.recent_messages, &delta.member_info) {
            (Some(m), None) => m[0].message.content.to_string_lossy(),
            (None, Some(i)) => format!("nick v{}", i[0].member_info.version),
            other => panic!("{other:?}"),
        });
        assert!(outbox.answered(&mut room, Ok(())));
    }
    assert_eq!(order.len(), 3);
    assert!(order[0].contains("before"));
    assert_eq!(order[1], "nick v1");
    assert!(order[2].contains("after"));
    assert!(outbox.is_empty());
}

#[test]
fn a_refused_nickname_stays_with_the_reason_and_retry_signs_it_again_discard_drops_it() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Try Me"));
    let (_, first) = next_info(&mut outbox, &room);
    assert!(outbox.answered(&mut room, Err("no room".into())));
    let view = outbox.view(&room, &minutes);
    let own = view.own_nickname.clone().unwrap();
    assert_eq!(
        own.failed.as_deref(),
        Some("Not saved. Freenet refused it: no room")
    );
    assert!(own.retry);
    assert_eq!(
        view.notices[0].text,
        "Your nickname couldn't be sent. Freenet refused it: no room"
    );
    // A failed change has no effect to show.
    assert_eq!(shown_name(&outbox, &room), "Mia");
    assert!(next(&mut outbox, &room, Instant::now()).is_none());

    assert!(outbox.command(&room, Action::Retry { entry: own.entry }));
    let (_, again) = next_info(&mut outbox, &room);
    assert_eq!(
        again.member_info.preferred_nickname,
        first.member_info.preferred_nickname
    );
    assert!(outbox.answered(&mut room, Err("still no".into())));
    let own = outbox.view(&room, &minutes).own_nickname.unwrap();
    assert!(outbox.command(&room, Action::Discard { entry: own.entry }));
    assert!(outbox.is_empty());
    assert!(outbox.view(&room, &minutes).own_nickname.is_none());
}

#[test]
fn a_nickname_the_network_brings_in_is_settled_and_an_unanswered_one_goes_again_unchanged() {
    let f = Fixture::new();
    let room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Net"));
    let (delta, info) = next_info(&mut outbox, &room);
    // The connection drops: it goes again, as the same signed record.
    outbox.requeue();
    let (_, again) = next_info(&mut outbox, &room);
    assert_eq!(again, info);
    // The network brings it in (another connection of mine, or the node's earlier copy).
    let mut other = room.clone();
    other.apply_delta(delta).unwrap();
    assert!(outbox.reconcile(&mut other));
    assert!(outbox.is_empty());
}

#[test]
fn a_newer_record_from_elsewhere_settles_mine_instead_of_being_overwritten() {
    // The web UI on another device published a later record while this was waiting.
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Mine"));
    let elsewhere = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: 5,
            preferred_nickname: SealedBytes::public(b"Elsewhere".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        },
        &f.me,
    );
    room.apply_delta(ChatRoomStateV1Delta {
        member_info: Some(vec![elsewhere]),
        ..Default::default()
    })
    .unwrap();
    assert!(outbox.reconcile(&mut room));
    // Not dropped silently: said, and nothing more is reported by looking again.
    let view = outbox.view(&room, &minutes);
    assert!(view.notices[0].text.contains("replaced this one"));
    assert!(!outbox.reconcile(&mut room));
    assert_eq!(shown_name(&outbox, &room), "Elsewhere");
}

fn outbox_view_blocks(room: &LiveRoom) -> bool {
    Outbox::default()
        .view(room, &minutes)
        .nickname_block
        .as_deref()
        == Some(PRUNED)
}

/// A record of mine at `version` naming `name`, as another device would sign it.
fn record(f: &Fixture, version: u32, name: &str) -> AuthorizedMemberInfo {
    AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version,
            preferred_nickname: SealedBytes::public(name.as_bytes().to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        },
        &f.me,
    )
}

fn merge_info(room: &mut LiveRoom, info: AuthorizedMemberInfo) {
    room.apply_delta(ChatRoomStateV1Delta {
        member_info: Some(vec![info]),
        ..Default::default()
    })
    .unwrap();
}

// Review round: what a waiting nickname must never become ----------------------------------

#[test]
fn a_public_nickname_queued_before_the_room_turned_private_is_sealed_not_sent_plain() {
    let f = Fixture::new();
    let public = public_room(&f);
    let private = private_room(&f);
    // Queued, never sent.
    let mut outbox = outbox();
    outbox.command(&public, nick("Was Public"));
    let (delta, info) = next_info(&mut outbox, &private);
    assert!(matches!(
        info.member_info.preferred_nickname,
        SealedBytes::Private { .. }
    ));
    assert_eq!(
        river_core::ecies::unseal_bytes(&info.member_info.preferred_nickname, Some(&SECRET))
            .unwrap(),
        b"Was Public"
    );
    contract_takes(&private, delta);

    // Already sent once in the public room, sent again after the room turned private: a new
    // sealed record at a higher version, not the plain one again.
    let mut outbox = self::outbox();
    outbox.command(&public, nick("Was Sent"));
    let (_, plain) = next_info(&mut outbox, &public);
    outbox.requeue();
    let (_, again) = next_info(&mut outbox, &private);
    assert!(matches!(
        again.member_info.preferred_nickname,
        SealedBytes::Private { .. }
    ));
    assert!(again.member_info.version > plain.member_info.version);
}

#[test]
fn a_private_nickname_queued_before_the_room_turned_public_is_not_sent_sealed() {
    let f = Fixture::new();
    let private = private_room(&f);
    let public = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&private, nick("Was Private"));
    let (_, info) = next_info(&mut outbox, &public);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Was Private".to_vec())
    );
}

#[test]
fn an_equal_version_record_that_wins_on_the_digest_is_superseded_and_never_cached() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Mine"));
    let (delta, mine) = next_info(&mut outbox, &room);
    let version = mine.member_info.version;
    // Another device signed a different record at the same version; find one the room ranks
    // above mine (Ed25519 is deterministic, so this is fixed).
    let other = (0..200)
        .map(|i| record(&f, version, &format!("Other {i}")))
        .find(|o| {
            let mut t = room.clone();
            merge_info(&mut t, o.clone());
            t.apply_delta(delta.clone()).unwrap();
            t.stored.room_state.member_info.canonical(f.me_id()) == Some(o)
        })
        .expect("some record outranks mine");
    merge_info(&mut room, other.clone());
    assert!(outbox.answered(&mut room, Ok(())));
    // Not "saved": said, and the cache holds nothing of mine.
    let view = outbox.view(&room, &minutes);
    assert!(view.notices[0].text.contains("replaced this one"));
    assert_eq!(room.stored.self_nickname.as_deref(), Some("Mia"));
    assert_eq!(room.stored.self_member_info, None);
    assert_eq!(
        shown_name(&outbox, &room),
        "Other 0".replace('0', &{
            let i = (0..200)
                .position(|i| record(&f, version, &format!("Other {i}")) == other)
                .unwrap();
            i.to_string()
        })
    );
    // An Unconfirmed nickname can be dropped.
    let own = view.own_nickname.unwrap();
    assert!(outbox.command(&room, Action::Discard { entry: own.entry }));
    assert!(outbox.is_empty());
}

#[test]
fn a_newer_record_that_arrives_before_sending_fails_it_as_superseded_not_as_banned() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Mine"));
    merge_info(&mut room, record(&f, 5, "Newer"));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let text = &outbox.view(&room, &minutes).notices[0].text;
    assert!(text.contains("replaced this one"), "{text}");
    assert!(!text.contains("banned"));
}

#[test]
fn an_equal_version_record_that_won_settles_mine_on_reconcile() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Mine"));
    let (delta, mine) = next_info(&mut outbox, &room);
    let other = (0..200)
        .map(|i| record(&f, mine.member_info.version, &format!("Race {i}")))
        .find(|o| {
            let mut t = room.clone();
            merge_info(&mut t, o.clone());
            t.apply_delta(delta.clone()).unwrap();
            t.stored.room_state.member_info.canonical(f.me_id()) == Some(o)
        })
        .unwrap();
    merge_info(&mut room, other);
    assert!(outbox.reconcile(&mut room));
    let view = outbox.view(&room, &minutes);
    assert!(view.notices[0].text.contains("replaced this one"));
    // Mine was sent, so it is "took it, replaced", with no dialog "Not saved".
    assert!(
        !view
            .own_nickname
            .unwrap()
            .failed
            .unwrap()
            .starts_with("Not saved")
    );
}

#[test]
fn deputy_grants_revoked_elsewhere_are_not_brought_back_by_a_waiting_nickname() {
    let f = Fixture::new();
    let mut state = public_state(&f);
    state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: f.me_id(),
                version: 3,
                preferred_nickname: SealedBytes::public(b"Mia".to_vec()),
                deputies: vec![f.owner_id()],
                kem_public_key: None,
            },
            &f.me,
        ));
    let mut room = LiveRoom::new(f.stored(state));
    let mut outbox = outbox();
    outbox.command(&room, nick("Waiting"));
    // Another device revokes the grant, at a higher version, before this is sent.
    merge_info(&mut room, record(&f, 6, "Mia"));
    let (delta, info) = next_info(&mut outbox, &room);
    assert!(
        info.member_info.deputies.is_empty(),
        "the revoked grant is not re-granted"
    );
    assert!(info.member_info.version > 6);
    let state = contract_takes(&room, delta);
    assert!(state.member_info.deputies_of(f.me_id()).is_empty());
}

#[test]
fn no_version_left_fails_the_nickname_instead_of_wrapping() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    merge_info(&mut room, record(&f, u32::MAX, "Last"));
    let mut outbox = outbox();
    outbox.command(&room, nick("One More"));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert_eq!(
        outbox.view(&room, &minutes).notices[0].text,
        format!("Your nickname couldn't be sent. {NO_VERSION_LEFT}")
    );
}

#[test]
fn an_intent_never_prints_the_nickname() {
    let shown = format!(
        "{:?}",
        Intent::Record(RecordEdit::nickname("hunter2-secret".into()))
    );
    assert!(!shown.contains("hunter2"));
}

#[test]
fn the_cached_record_decides_the_version_when_the_room_is_behind() {
    // Another connection of mine already published version 7; the room copy here has older.
    let f = Fixture::new();
    let mut stored = f.stored(public_state(&f));
    stored.self_member_info = Some(record(&f, 7, "Cached"));
    let room = LiveRoom::new(stored);
    let mut outbox = outbox();
    outbox.command(&room, nick("Next"));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.version, 8);
}

#[test]
fn a_sent_private_nickname_is_resent_as_is_after_a_rotation_and_a_retry_signs_higher() {
    let f = Fixture::new();
    let mut room = private_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Rotating"));
    let (_, first) = next_info(&mut outbox, &room);
    assert_eq!(
        first.member_info.preferred_nickname.secret_version(),
        Some(0)
    );
    // The secret rotates; the connection drops. The record the node may hold goes again
    // unchanged, not sealed under the new secret.
    let v1 = [7u8; 32];
    let mut state = room.stored.room_state.clone();
    add_secret(&f, &mut state, 1, &v1, &f.me);
    room.merge_state(&state).unwrap();
    outbox.requeue();
    let (_, again) = next_info(&mut outbox, &room);
    assert_eq!(again, first);
    // Refused: a retry signs it again, higher, under the current secret.
    assert!(outbox.answered(&mut room, Err("no".into())));
    let own = outbox.view(&room, &minutes).own_nickname.unwrap();
    assert!(outbox.command(&room, Action::Retry { entry: own.entry }));
    let (_, retried) = next_info(&mut outbox, &room);
    assert!(retried.member_info.version > first.member_info.version);
    assert_eq!(
        retried.member_info.preferred_nickname.secret_version(),
        Some(1)
    );
}

#[test]
fn a_private_nickname_at_the_limit_is_sealed_and_the_room_takes_it() {
    let f = Fixture::new();
    for limit in [
        16usize,
        river_core::room_state::member_info::NICKNAME_CEILING,
    ] {
        let state = with_config(&f, f.private_state(), |c| c.max_nickname_size = limit);
        let room = LiveRoom::new(f.stored(state));
        let mut outbox = Outbox::default();
        outbox.command(&room, nick(&"n".repeat(limit)));
        let (delta, info) = next_info(&mut outbox, &room);
        assert_eq!(info.member_info.preferred_nickname.declared_len(), limit);
        let state = contract_takes(&room, delta);
        assert_eq!(
            state.member_info.canonical(f.me_id()),
            Some(&info),
            "limit {limit}"
        );
        // One more byte is refused here.
        let mut outbox = Outbox::default();
        outbox.command(&room, nick(&"n".repeat(limit + 1)));
        assert!(next(&mut outbox, &room, Instant::now()).is_none());
    }
}

#[test]
fn the_dialog_follows_a_real_outbox_view() {
    use crate::chat::{Chat, LinkStatus, Source};
    let f = Fixture::new();
    let room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Via Outbox"));
    let view = outbox.view(&room, &minutes);
    let uid = view.member(view.me).unwrap().uid.clone();
    let mut chat = Chat::new(Source::Node(LinkStatus::Live), vec![view], 0, 0, 0);
    chat.open_member(&uid);
    // Sending: the dialog's state is the outbox's, and a second change waits.
    assert_eq!(
        chat.room().unwrap().own_nickname.as_ref().unwrap().failed,
        None
    );
    chat.nickname.replace_text("Another");
    chat.submit_nickname();
    assert!(chat.outgoing.is_empty());
    // Refused: the same view says why and a new change goes.
    let mut room = room;
    next(&mut outbox, &room, Instant::now()).unwrap();
    assert!(outbox.answered(&mut room, Err("nope".into())));
    let view = outbox.view(&room, &minutes);
    chat.set_rooms(vec![view]);
    let own = chat.room().unwrap().own_nickname.clone().unwrap();
    assert_eq!(
        own.failed.as_deref(),
        Some("Not saved. Freenet refused it: nope")
    );
    chat.submit_nickname();
    assert_eq!(chat.outgoing.len(), 1);
}

#[test]
fn naming_yourself_what_you_already_are_is_the_dialogs_no_op_not_the_outboxs() {
    // The dialog closes without sending when the name is unchanged (the web UI's own rule);
    // the outbox below it takes whatever it is given and publishes a new version.
    let f = Fixture::new();
    let room = private_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Mia"));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.version, 1);
}

#[test]
fn names_read_the_same_here_as_in_the_browser() {
    use crate::chat::visual_fold::{contains_hidden_chars, sanitize_display_name};
    // (name, the web's input check refuses it, what every client shows)
    let cases: &[(&str, bool, &str)] = &[
        ("Bo\u{200D}b", false, "Bob"),
        ("\u{3164}", true, "Unnamed"),
        ("\u{2800}", true, "Unnamed"),
        ("a\u{2028}b", true, "a b"),
        ("\u{1f6e1}", true, "Unnamed"),
        ("Ian\u{E0100}", true, "Ian"),
        ("\u{8fbb}\u{E0100}", false, "\u{8fbb}\u{E0100}"),
        (
            "\u{5c71}\u{7530}\u{3000}\u{592a}\u{90ce}",
            false,
            "\u{5c71}\u{7530}\u{3000}\u{592a}\u{90ce}",
        ),
        ("Plain Name", false, "Plain Name"),
    ];
    for (name, refused, shown) in cases {
        assert_eq!(contains_hidden_chars(name), *refused, "{name:?}");
        assert_eq!(sanitize_display_name(name), *shown, "{name:?}");
    }
    // A name set by another client shows sanitised in a room read here.
    let f = Fixture::new();
    let mut room = public_room(&f);
    merge_info(&mut room, record(&f, 2, "Bo\u{200D}b \u{1f6e1}"));
    assert_eq!(shown_name(&Outbox::default(), &room), "Bob");
    merge_info(&mut room, record(&f, 3, "\u{1f6e1}"));
    assert_eq!(shown_name(&Outbox::default(), &room), "Unnamed");
}

#[test]
fn a_nickname_that_failed_while_being_built_is_replaced_by_the_next_and_cannot_be_retried() {
    let f = Fixture::new();
    // A private room whose secret has not reached this computer.
    let mut state = f.private_state();
    state.secrets.encrypted_secrets.clear();
    let mut room = LiveRoom::new(f.stored(state));
    let mut outbox = outbox();
    outbox.command(&room, nick("A"));
    assert_eq!(outbox.view(&room, &minutes).notices.len(), 1);
    // The secret arrives; "B" is written, sent and held.
    let full = private_room(&f);
    room.merge_state(&full.stored.room_state).unwrap();
    let mut room = LiveRoom::new({
        let mut s = full.stored.clone();
        s.room_state = room.stored.room_state.clone();
        s
    });
    outbox.command(&room, nick("B"));
    let view = outbox.view(&room, &minutes);
    assert!(
        view.notices.is_empty(),
        "A's notice is gone: {:?}",
        view.notices
    );
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(
        river_core::ecies::unseal_bytes(&info.member_info.preferred_nickname, Some(&SECRET))
            .unwrap(),
        b"B"
    );
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(
        outbox.is_empty(),
        "nothing is left to retry and bring A back"
    );
    assert_eq!(shown_name(&outbox, &room), "B");
}

#[test]
fn a_record_the_network_brings_in_is_cached_for_rejoining_like_one_the_node_answered() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Echoed"));
    let (delta, info) = next_info(&mut outbox, &room);
    room.apply_delta(delta).unwrap();
    assert!(outbox.reconcile(&mut room));
    assert!(outbox.is_empty());
    assert_eq!(room.stored.self_member_info.as_ref(), Some(&info));
    assert_eq!(room.stored.self_nickname.as_deref(), Some("Echoed"));
}

#[test]
fn the_dialog_words_each_outcome_in_its_own_way() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Words"));
    let why = |o: &Outbox, r: &LiveRoom| o.view(r, &minutes).own_nickname.unwrap().failed;
    assert_eq!(why(&outbox, &room), None, "sending says nothing yet");
    next(&mut outbox, &room, Instant::now()).unwrap();
    // Not answered in time.
    assert!(outbox.expire(
        Duration::from_secs(1),
        Instant::now() + Duration::from_secs(5)
    ));
    assert!(why(&outbox, &room).unwrap().contains("didn't confirm"));
    // Refused.
    outbox.requeue();
    next(&mut outbox, &room, Instant::now()).unwrap();
    assert!(outbox.answered(&mut room, Err("full".into())));
    assert_eq!(
        why(&outbox, &room).unwrap(),
        "Not saved. Freenet refused it: full"
    );
}

#[test]
fn nothing_prints_a_nickname() {
    let secret = "hunter2-secret";
    let all = [
        format!(
            "{:?}",
            Action::SetNickname {
                nickname: secret.into()
            }
        ),
        format!(
            "{:?}",
            Action::CreateRoom {
                name: "r".into(),
                nickname: secret.into(),
                private: false,
                anyone_can_join: false,
                list_in_discover: false,
            }
        ),
        format!(
            "{:?}",
            Command {
                room: "r".into(),
                action: Action::SetNickname {
                    nickname: secret.into()
                }
            }
        ),
    ];
    for shown in all {
        assert!(!shown.contains("hunter2"), "{shown}");
    }
    let f = Fixture::new();
    let room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick(secret));
    assert!(!format!("{:?}", outbox.entries).contains("hunter2"));
}

#[test]
fn a_member_just_joined_or_with_a_removed_inviter_is_told_neutrally() {
    // Not listed as a member, for whatever reason: the message does not claim inactivity.
    assert!(!PRUNED.contains("removed you"));
    assert!(PRUNED.contains("doesn't list you as a member"));
}

#[test]
fn my_own_newer_nickname_is_not_reported_as_made_elsewhere() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Older"));
    let (_, older) = next_info(&mut outbox, &room);
    // Unanswered for a long time, so still out and still owed.
    assert!(outbox.expire(
        Duration::from_secs(1),
        Instant::now() + Duration::from_secs(5)
    ));
    outbox.command(&room, nick("Newer"));
    // The newer one is the room's canonical record (it went out on another connection, or the
    // network echoed it).
    let newer = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: older.member_info.version + 1,
            preferred_nickname: SealedBytes::public(b"Newer".to_vec()),
            deputies: Vec::new(),
            kem_public_key: river_core::pq_kem::published_kem_public_key(&f.me),
        },
        &f.me,
    );
    merge_info(&mut room, newer);
    outbox.requeue();
    // Older is sent again first; before it is answered the network brings the newer in.
    assert!(outbox.reconcile(&mut room));
    let view = outbox.view(&room, &minutes);
    assert!(view.notices.is_empty(), "{:?}", view.notices);
    assert!(view.own_nickname.is_none());
    assert!(outbox.is_empty());
}

#[test]
fn a_newer_nickname_settling_by_the_nodes_answer_drops_an_older_one_still_owed() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Older"));
    next_info(&mut outbox, &room);
    assert!(outbox.expire(
        Duration::from_secs(1),
        Instant::now() + Duration::from_secs(5)
    ));
    outbox.command(&room, nick("Newer"));
    // A new connection owes nothing: the newer goes first only if the older is not queued, so
    // the older is answered (taken), then the newer.
    outbox.requeue();
    next_info(&mut outbox, &room);
    assert!(outbox.answered(&mut room, Ok(())));
    next_info(&mut outbox, &room);
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
    assert!(outbox.view(&room, &minutes).notices.is_empty());
    assert_eq!(shown_name(&outbox, &room), "Newer");
}

#[test]
fn a_refused_nickname_is_replaced_by_a_newer_one_and_cannot_come_back() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Refused"));
    next_info(&mut outbox, &room);
    assert!(outbox.answered(&mut room, Err("no".into())));
    let refused = outbox.view(&room, &minutes).own_nickname.unwrap();
    assert!(refused.retry, "it was sent, and refused");
    outbox.command(&room, nick("Newer"));
    let view = outbox.view(&room, &minutes);
    assert!(view.notices.is_empty());
    assert!(!outbox.command(
        &room,
        Action::Retry {
            entry: refused.entry
        }
    ));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Newer".to_vec())
    );
}

#[test]
fn an_older_nickname_refused_after_a_newer_one_was_written_is_gone_and_cannot_come_back() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, nick("Older"));
    next_info(&mut outbox, &room);
    // Not late: still out, so it is kept when the newer is written.
    outbox.command(&room, nick("Newer"));
    assert!(outbox.answered(&mut room, Err("no".into())));
    let view = outbox.view(&room, &minutes);
    assert!(view.notices.is_empty(), "{:?}", view.notices);
    assert!(view.own_nickname.is_none_or(|p| !p.retry));
    // Only the newer goes out, and is held.
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Newer".to_vec())
    );
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
    assert_eq!(shown_name(&outbox, &room), "Newer");
}

// The room's details ----------------------------------------------------------------------------

/// A public room the local identity OWNS, with the owner's key.
fn owner_public(f: &Fixture) -> LiveRoom {
    let mut stored = f.stored(public_state(f));
    stored.self_sk = Some(f.owner.clone());
    LiveRoom::new(stored)
}

/// A private room the local identity owns, holding the room's secret.
fn owner_private(f: &Fixture) -> LiveRoom {
    let mut state = f.private_state();
    add_secret(f, &mut state, 0, &SECRET, &f.owner);
    let mut stored = f.stored(state);
    stored.self_sk = Some(f.owner.clone());
    LiveRoom::new(stored)
}

fn rename(name: &str) -> Action {
    Action::SetRoomDetails {
        edit: ConfigEdit {
            name: Some(name.into()),
            ..ConfigEdit::default()
        },
    }
}

fn the_config(delta: &ChatRoomStateV1Delta) -> AuthorizedConfigurationV1 {
    delta
        .configuration
        .clone()
        .expect("a configuration goes out")
}

/// What the room CONTRACT does with `delta`: its own `apply_delta`, then its own `verify`.
fn through_the_contract(room: &LiveRoom, delta: &ChatRoomStateV1Delta) -> ChatRoomStateV1 {
    use freenet_scaffold::ComposableState;
    let params = room.params();
    let mut state = room.stored.room_state.clone();
    state
        .apply_delta(&ChatRoomStateV1::default(), &params, &Some(delta.clone()))
        .expect("the contract takes it");
    state
        .verify(&state, &params)
        .expect("and the state still verifies");
    state
}

#[test]
fn a_public_rename_is_signed_by_the_owner_and_the_contract_takes_it() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let held = room.stored.room_state.configuration.configuration.clone();
    let mut outbox = outbox();
    let edit = ConfigEdit {
        name: Some("  New Town  ".into()),
        description: Some("About *us*".into()),
        max_members: Some(7),
        ..ConfigEdit::default()
    };
    assert!(outbox.command(&room, Action::SetRoomDetails { edit }));
    // Shown at once, with the edit on its way.
    let view = outbox.view(&room, &minutes);
    assert_eq!(view.name, "New Town");
    assert_eq!(view.description, "About *us*");
    assert_eq!(view.details.limits.max_members, 7);
    assert!(
        view.details
            .pending
            .as_ref()
            .is_some_and(|p| p.failed.is_none())
    );

    let delta = next(&mut outbox, &room, Instant::now()).expect("an update goes out");
    let config = the_config(&delta);
    assert!(config.verify_signature(&f.owner.verifying_key()).is_ok());
    let c = &config.configuration;
    assert_eq!(c.configuration_version, held.configuration_version + 1);
    assert_eq!(c.max_members, 7);
    // Nothing else moved.
    assert_eq!(c.max_message_size, held.max_message_size);
    assert_eq!(c.privacy_mode, held.privacy_mode);
    assert_eq!(c.owner_member_id, f.owner_id());
    assert_eq!(c.display.name, SealedBytes::public(b"New Town".to_vec()));
    assert_eq!(
        c.display.description,
        Some(SealedBytes::public(b"About *us*".to_vec()))
    );
    let state = through_the_contract(&room, &delta);
    assert_eq!(state.configuration, config);

    // Answered: done, and the room itself shows it.
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
    let view = outbox.view(&room, &minutes);
    assert_eq!(
        (view.name.as_str(), view.details.pending),
        ("New Town", None)
    );
}

#[test]
fn a_private_rename_is_sealed_under_the_current_secret() {
    let f = Fixture::new();
    let mut room = owner_private(&f);
    let mut outbox = outbox();
    let edit = ConfigEdit {
        name: Some("Winter garden".into()),
        description: Some("Bulbs only".into()),
        ..ConfigEdit::default()
    };
    assert!(outbox.command(&room, Action::SetRoomDetails { edit }));
    let delta = next(&mut outbox, &room, Instant::now()).expect("an update goes out");
    let config = the_config(&delta);
    let display = &config.configuration.display;
    for (sealed, plain) in [
        (&display.name, "Winter garden"),
        (display.description.as_ref().unwrap(), "Bulbs only"),
    ] {
        let SealedBytes::Private {
            ciphertext,
            nonce,
            secret_version,
            declared_len_bytes,
        } = sealed
        else {
            panic!("a private room's name and description must be sealed, never plain");
        };
        assert_eq!(*secret_version, 0);
        assert_eq!(*declared_len_bytes as usize, plain.len());
        assert_eq!(
            decrypt_with_symmetric_key(&SECRET, ciphertext, nonce).unwrap(),
            plain.as_bytes()
        );
    }
    assert!(config.verify_signature(&f.owner.verifying_key()).is_ok());
    through_the_contract(&room, &delta);
    assert!(outbox.answered(&mut room, Ok(())));
    let view = outbox.view(&room, &minutes);
    assert_eq!(view.name, "Winter garden");
    assert_eq!(view.description, "Bulbs only");
    assert!(view.private);
}

#[test]
fn a_private_room_without_its_secret_refuses_and_sends_nothing() {
    let f = Fixture::new();
    // The secret is sealed to `me`, not the owner, so this computer has none.
    let mut stored = f.stored(f.private_state());
    stored.self_sk = Some(f.owner.clone());
    let room = LiveRoom::new(stored);
    assert!(room.current_secret().is_none());
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Plain leak")));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let view = outbox.view(&room, &minutes);
    let pending = view.details.pending.expect("said");
    assert_eq!(
        pending.failed.as_deref(),
        Some(format!("Not saved. {}", Blocked::NoSecret.reason()).as_str())
    );
    assert_eq!(
        view.details.editable,
        crate::chat::model::Editable::Blocked(crate::rooms::room::NO_SECRET_TO_EDIT.into())
    );
}

#[test]
fn only_the_owner_changes_the_details() {
    let f = Fixture::new();
    let room = public_room(&f);
    assert_eq!(
        room.details().editable,
        crate::chat::model::Editable::No,
        "a member is only shown the details"
    );
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Mine now")));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let pending = outbox.view(&room, &minutes).details.pending.unwrap();
    assert_eq!(
        pending.failed.as_deref(),
        Some(format!("Not saved. {NOT_OWNER}").as_str())
    );
    assert!(pending.retry);
    // The owner on a computer with only the PUBLIC half of the key cannot sign either.
    let mut stored = f.stored(public_state(&f));
    stored.self_sk = None;
    stored.self_vk = Some(f.owner.verifying_key());
    let keyless = LiveRoom::new(stored);
    assert_eq!(
        keyless.details().editable,
        crate::chat::model::Editable::Blocked(crate::rooms::room::NO_KEY_TO_EDIT.into())
    );
    let mut outbox = self::outbox();
    assert!(outbox.command(&keyless, rename("Nope")));
    assert!(next(&mut outbox, &keyless, Instant::now()).is_none());
}

#[test]
fn values_the_room_would_refuse_are_refused_before_anything_is_signed() {
    let f = Fixture::new();
    let room = owner_public(&f);
    let held = room.details();
    let long = "x".repeat(held.limits.max_room_name + 1);
    let cases: [(ConfigEdit, &str); 7] = [
        (
            ConfigEdit {
                name: Some("   ".into()),
                ..Default::default()
            },
            "Give the room a name.",
        ),
        (
            ConfigEdit {
                name: Some("a\u{202e}b".into()),
                ..Default::default()
            },
            "characters that don't show",
        ),
        (
            ConfigEdit {
                name: Some(long),
                ..Default::default()
            },
            "Max Room Name Size",
        ),
        (
            ConfigEdit {
                description: Some("d".repeat(held.limits.max_room_description + 1)),
                ..Default::default()
            },
            "Max Room Description Size",
        ),
        (
            ConfigEdit {
                max_members: Some(0),
                ..Default::default()
            },
            "Members must be at least 1.",
        ),
        (
            ConfigEdit {
                max_nickname_size: Some(river_core::room_state::member_info::NICKNAME_CEILING + 1),
                ..Default::default()
            },
            "at most",
        ),
        (ConfigEdit::default(), "nothing to change"),
    ];
    for (edit, expect) in cases {
        let mut outbox = outbox();
        assert!(outbox.command(&room, Action::SetRoomDetails { edit: edit.clone() }));
        assert!(
            next(&mut outbox, &room, Instant::now()).is_none(),
            "{edit:?} must not be sent"
        );
        let view = outbox.view(&room, &minutes);
        let said = view
            .notices
            .iter()
            .map(|n| n.text.clone())
            .collect::<Vec<_>>()
            .join(" / ");
        assert!(said.contains(expect), "{edit:?}: {said}");
    }
    // A name over the limit is also refused with the room's limit LOWERED by the same edit.
    let edit = ConfigEdit {
        max_room_name: Some(3),
        ..Default::default()
    };
    assert!(details_refusal(&held.limits, "Town", "", &edit).is_some());
    assert!(details_refusal(&held.limits, "Tow", "", &edit).is_none());
}

#[test]
fn a_held_nickname_limit_over_the_ceiling_does_not_block_an_unrelated_edit() {
    let f = Fixture::new();
    let ceiling = river_core::room_state::member_info::NICKNAME_CEILING;
    let state = with_config(&f, public_state(&f), |c| c.max_nickname_size = ceiling + 5);
    let mut stored = f.stored(state);
    stored.self_sk = Some(f.owner.clone());
    let room = LiveRoom::new(stored);
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Still works")));
    let delta = next(&mut outbox, &room, Instant::now()).expect("sent");
    // Lowered to what the room enforces anyway, as riverctl does.
    assert_eq!(the_config(&delta).configuration.max_nickname_size, ceiling);
    through_the_contract(&room, &delta);
}

#[test]
fn edits_made_in_a_row_become_one_change_at_the_next_version() {
    let f = Fixture::new();
    let room = owner_public(&f);
    let held = room
        .stored
        .room_state
        .configuration
        .configuration
        .configuration_version;
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("First")));
    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                max_user_bans: Some(3),
                ..Default::default()
            }
        }
    ));
    let delta = next(&mut outbox, &room, Instant::now()).expect("sent");
    let c = the_config(&delta).configuration;
    assert_eq!(c.configuration_version, held + 1);
    assert_eq!(c.display.name, SealedBytes::public(b"First".to_vec()));
    assert_eq!(c.max_user_bans, 3);
    // And one on its way keeps its turn, with the next one built on top of it.
    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                max_members: Some(9),
                ..Default::default()
            }
        }
    ));
    assert!(
        next(&mut outbox, &room, Instant::now()).is_none(),
        "one at a time"
    );
}

#[test]
fn a_change_made_while_another_is_on_its_way_keeps_the_one_on_its_way() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Renamed")));
    let first = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    // Out, unanswered. A second change, to another field only.
    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                max_user_bans: Some(4),
                ..Default::default()
            }
        }
    ));
    assert!(outbox.answered(&mut room, Ok(())));
    let second = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    assert!(second.configuration.configuration_version > first.configuration.configuration_version);
    assert_eq!(second.configuration.max_user_bans, 4);
    assert_eq!(
        second.configuration.display.name,
        SealedBytes::public(b"Renamed".to_vec()),
        "the rename the first change made is not undone by the second"
    );
}

/// The owner's OTHER device signs `edit` at `version` on top of `room`'s configuration.
fn other_device(
    f: &Fixture,
    room: &LiveRoom,
    version: u32,
    edit: impl FnOnce(&mut Configuration),
) -> ChatRoomStateV1Delta {
    let mut c = room.stored.room_state.configuration.configuration.clone();
    edit(&mut c);
    c.configuration_version = version;
    ChatRoomStateV1Delta {
        configuration: Some(AuthorizedConfigurationV1::new(c, &f.owner)),
        ..Default::default()
    }
}

#[test]
fn a_change_waiting_when_the_owners_other_device_changed_the_room_goes_on_top_of_it() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Mine")));
    // Before it is sent, the other device sets the member cap at the version this was built at.
    let version = the_config(&outbox.entries[0].delta(&room))
        .configuration
        .configuration_version;
    let theirs = other_device(&f, &room, version, |c| c.max_members = 12);
    room.apply_delta(theirs).unwrap();
    assert!(!outbox.reconcile(&mut room), "not ours, so not done");
    let delta = next(&mut outbox, &room, Instant::now()).expect("still goes out");
    let c = the_config(&delta).configuration;
    assert!(
        c.configuration_version > version,
        "signed again above theirs"
    );
    assert_eq!(c.max_members, 12, "their change is kept");
    assert_eq!(c.display.name, SealedBytes::public(b"Mine".to_vec()));
    through_the_contract(&room, &delta);
}

#[test]
fn a_change_sent_and_outranked_by_the_other_device_is_said_to_be_replaced() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Mine")));
    let mine = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    let version = mine.configuration.configuration_version;
    // The other device gets in first, at a HIGHER version.
    let theirs = other_device(&f, &room, version + 1, |c| c.max_members = 12);
    room.apply_delta(theirs).unwrap();
    assert!(outbox.reconcile(&mut room));
    let view = outbox.view(&room, &minutes);
    let pending = view.details.pending.expect("not dropped silently");
    assert_eq!(pending.failed.as_deref(), Some(CONFIG_SUPERSEDED));
    // The node's answer (taken) changes nothing more: the room still holds theirs.
    assert!(!outbox.answered(&mut room, Ok(())));
    assert_eq!(
        room.stored
            .room_state
            .configuration
            .configuration
            .max_members,
        12
    );
    assert_eq!(room.name(), "Town");
    // Discard clears it.
    let id = outbox.view(&room, &minutes).details.pending.unwrap().entry;
    assert!(outbox.command(&room, Action::Discard { entry: id }));
    assert!(outbox.is_empty());
}

#[test]
fn equal_versions_are_settled_by_the_contracts_rank() {
    let f = Fixture::new();
    // The other device's change differs between runs, and with it its signature digest, so the
    // tie goes each way: both outcomes must be reached and each must be said right.
    let (mut saw_theirs, mut saw_ours) = (false, false);
    for cap in 10..200usize {
        let mut room = owner_public(&f);
        let mut outbox = outbox();
        assert!(outbox.command(&room, rename("Mine")));
        let mine = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
        let version = mine.configuration.configuration_version;
        let theirs = other_device(&f, &room, version, |c| c.max_members = cap);
        let theirs_config = theirs.configuration.clone().unwrap();
        // Whichever outranks wins in the room itself; the entry's state must say the same.
        room.apply_delta(through_the_contract_delta(&mine)).unwrap();
        room.apply_delta(theirs).unwrap();
        let params = room.params();
        let theirs_wins = theirs_config.rank(&params) > mine.rank(&params);
        outbox.reconcile(&mut room);
        let pending = outbox.view(&room, &minutes).details.pending;
        if theirs_wins {
            saw_theirs = true;
            assert_eq!(
                room.stored.room_state.configuration.signature,
                theirs_config.signature
            );
            assert_eq!(pending.unwrap().failed.as_deref(), Some(CONFIG_SUPERSEDED));
            assert_eq!(config_state(&room, &mine), ConfigState::Superseded);
        } else {
            saw_ours = true;
            assert_eq!(
                room.stored.room_state.configuration.signature,
                mine.signature
            );
            assert!(pending.is_none(), "ours holds, so it is done");
            assert!(outbox.is_empty());
            assert_eq!(config_state(&room, &mine), ConfigState::Ours);
        }
        if saw_theirs && saw_ours {
            return;
        }
    }
    panic!("the tie never went both ways (theirs: {saw_theirs}, ours: {saw_ours})");
}

fn through_the_contract_delta(config: &AuthorizedConfigurationV1) -> ChatRoomStateV1Delta {
    config_delta(config)
}

#[test]
fn a_change_waiting_when_the_room_turns_private_is_never_sent_plain() {
    let f = Fixture::new();
    let public = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&public, rename("Quiet")));
    // The room becomes private (with the owner's secret) before the change goes out.
    let private = owner_private(&f);
    let delta = next(&mut outbox, &private, Instant::now()).expect("sent, built again");
    let config = the_config(&delta);
    assert!(
        !config.configuration.display.name.is_public(),
        "a name written while the room was public must not go out plain into a private one"
    );
    assert_eq!(
        config.configuration.privacy_mode,
        private
            .stored
            .room_state
            .configuration
            .configuration
            .privacy_mode
    );
    through_the_contract(&private, &delta);
}

#[test]
fn a_refused_change_is_signed_again_at_a_new_version_on_retry() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Try")));
    let first = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    assert!(outbox.answered(&mut room, Err("busy".into())));
    let view = outbox.view(&room, &minutes);
    let pending = view.details.pending.unwrap();
    assert_eq!(
        pending.failed.as_deref(),
        Some("Not saved. Freenet refused it: busy")
    );
    // The shown room does not carry a refused change.
    assert_eq!(view.name, "Town");
    assert!(outbox.command(
        &room,
        Action::Retry {
            entry: pending.entry
        }
    ));
    let second = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    assert!(
        second.configuration.configuration_version > first.configuration.configuration_version
            || second.signature != first.signature
    );
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
    assert_eq!(room.name(), "Try");
}

#[test]
fn the_network_bringing_the_change_in_settles_it() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Seen")));
    let delta = next(&mut outbox, &room, Instant::now()).unwrap();
    room.apply_delta(delta).unwrap();
    assert!(outbox.reconcile(&mut room));
    assert!(outbox.is_empty());
}

#[test]
fn a_change_for_a_clone_of_the_edit_is_merged_by_field() {
    let a = ConfigEdit {
        name: Some("A".into()),
        max_members: Some(1),
        ..Default::default()
    };
    let b = ConfigEdit {
        name: Some("B".into()),
        max_user_bans: Some(2),
        ..Default::default()
    };
    let merged = b.over(&a);
    assert_eq!(merged.name.as_deref(), Some("B"));
    assert_eq!(merged.max_members, Some(1));
    assert_eq!(merged.max_user_bans, Some(2));
}

#[test]
fn a_refused_older_change_is_replaced_by_a_newer_one_and_cannot_come_back() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Old")));
    let _ = next(&mut outbox, &room, Instant::now()).unwrap();
    // A newer change while the older is out and unanswered: it waits its turn.
    assert!(outbox.command(&room, rename("New")));
    // The older is refused: nothing is left to Retry it back above the newer.
    assert!(outbox.answered(&mut room, Err("busy".into())));
    let pending = outbox
        .view(&room, &minutes)
        .details
        .pending
        .expect("the newer");
    assert_eq!(pending.failed, None, "only the newer is left, waiting");
    let delta = next(&mut outbox, &room, Instant::now()).expect("the newer goes out");
    assert_eq!(
        the_config(&delta).configuration.display.name,
        SealedBytes::public(b"New".to_vec())
    );
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
    assert_eq!(room.name(), "New");
}

#[test]
fn my_own_newer_change_is_not_reported_as_made_elsewhere() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("One")));
    let _ = next(&mut outbox, &room, Instant::now()).unwrap();
    assert!(outbox.command(&room, rename("Two")));
    // The older is answered, then the newer goes out and is answered.
    assert!(outbox.answered(&mut room, Ok(())));
    let _ = next(&mut outbox, &room, Instant::now()).unwrap();
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty(), "nothing is left saying it was replaced");
    assert_eq!(room.name(), "Two");
    // The network bringing the newer in first settles the older without a notice too.
    let mut room = owner_public(&f);
    let mut outbox = self::outbox();
    assert!(outbox.command(&room, rename("One")));
    let first = next(&mut outbox, &room, Instant::now()).unwrap();
    assert!(outbox.command(&room, rename("Two")));
    room.apply_delta(first).unwrap();
    assert!(outbox.reconcile(&mut room));
    // The older's answer is still owed; it is consumed, and the newer goes out after it.
    assert!(!outbox.answered(&mut room, Ok(())));
    let second = next(&mut outbox, &room, Instant::now()).expect("the newer is sent");
    room.apply_delta(second).unwrap();
    outbox.reconcile(&mut room);
    assert!(outbox.view(&room, &minutes).notices.is_empty());
    assert!(outbox.view(&room, &minutes).details.pending.is_none());
}

#[test]
fn nothing_prints_a_rooms_name_or_description() {
    let f = Fixture::new();
    let room = owner_private(&f);
    let mut outbox = outbox();
    let action = Action::SetRoomDetails {
        edit: ConfigEdit {
            name: Some("Hidden Name".into()),
            description: Some("Hidden Description".into()),
            ..Default::default()
        },
    };
    assert!(!format!("{action:?}").contains("Hidden"));
    assert!(outbox.command(&room, action));
    assert!(!format!("{:?}", outbox.entries).contains("Hidden"));
}

/// Take the delta of the next update, after the owed answer of any entry before it.
fn after_answer(outbox: &mut Outbox, room: &mut LiveRoom, ok: bool) {
    let result = if ok { Ok(()) } else { Err("busy".into()) };
    outbox.answered(room, result);
}

#[test]
fn a_change_the_dialog_never_showed_does_not_come_back_in_a_newer_one() {
    let f = Fixture::new();
    // The room replaced the name this owner wrote with the other device's.
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("Alpha")));
    let mine = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    let version = mine.configuration.configuration_version;
    let theirs = other_device(&f, &room, version + 1, |c| {
        c.display.name = SealedBytes::public(b"Beta".to_vec())
    });
    room.apply_delta(theirs).unwrap();
    outbox.reconcile(&mut room);
    assert_eq!(
        outbox
            .view(&room, &minutes)
            .details
            .pending
            .unwrap()
            .failed
            .as_deref(),
        Some(CONFIG_SUPERSEDED)
    );
    // Then only the description is edited: the name Alpha is not signed back over Beta.
    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                description: Some("About".into()),
                ..Default::default()
            }
        }
    ));
    after_answer(&mut outbox, &mut room, true);
    let c = the_config(&next(&mut outbox, &room, Instant::now()).unwrap()).configuration;
    assert_eq!(c.display.name, SealedBytes::public(b"Beta".to_vec()));
    assert_eq!(
        c.display.description,
        Some(SealedBytes::public(b"About".to_vec()))
    );
}

#[test]
fn a_refused_change_the_dialog_did_not_show_is_not_merged_into_a_newer_one() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let held_cap = room
        .stored
        .room_state
        .configuration
        .configuration
        .max_members;
    let mut outbox = outbox();
    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                max_members: Some(3),
                ..Default::default()
            }
        }
    ));
    let _ = next(&mut outbox, &room, Instant::now()).unwrap();
    assert!(outbox.answered(&mut room, Err("busy".into())));
    assert!(outbox.command(&room, rename("Only the name")));
    let c = the_config(&next(&mut outbox, &room, Instant::now()).unwrap()).configuration;
    assert_eq!(
        c.max_members, held_cap,
        "the refused cap is not resurrected"
    );
}

#[test]
fn a_waiting_change_is_built_again_when_the_other_device_gets_in_at_its_version() {
    let f = Fixture::new();
    // Whichever way the digest tie goes, the other device's change must survive.
    let (mut saw_theirs, mut saw_ours) = (false, false);
    for cap in 10..200usize {
        let mut room = owner_public(&f);
        let mut outbox = outbox();
        assert!(outbox.command(&room, rename("Mine")));
        let mine = outbox.entries[0].config.clone().unwrap();
        let version = mine.configuration.configuration_version;
        let theirs = other_device(&f, &room, version, |c| c.max_members = cap);
        let theirs_rank = theirs.configuration.clone().unwrap().rank(&room.params());
        room.apply_delta(theirs).unwrap();
        if theirs_rank > mine.rank(&room.params()) {
            saw_theirs = true;
        } else {
            saw_ours = true;
        }
        let delta = next(&mut outbox, &room, Instant::now()).expect("goes out");
        let c = the_config(&delta).configuration;
        assert_eq!(c.max_members, cap, "their change is kept (cap {cap})");
        assert!(c.configuration_version > version);
        through_the_contract(&room, &delta);
        if saw_theirs && saw_ours {
            return;
        }
    }
    panic!("the tie never went both ways");
}

#[test]
fn a_change_built_on_one_that_is_then_refused_is_built_again() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let held_bans = room
        .stored
        .room_state
        .configuration
        .configuration
        .max_user_bans;
    let mut outbox = outbox();
    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                max_user_bans: Some(3),
                ..Default::default()
            }
        }
    ));
    let _ = next(&mut outbox, &room, Instant::now()).unwrap();
    // Built on top of the one on its way, which carries bans = 3.
    assert!(outbox.command(&room, rename("B")));
    assert_eq!(
        outbox.entries[1]
            .config
            .as_ref()
            .unwrap()
            .configuration
            .max_user_bans,
        3
    );
    assert!(outbox.answered(&mut room, Err("busy".into())));
    let c = the_config(&next(&mut outbox, &room, Instant::now()).unwrap()).configuration;
    assert_eq!(c.display.name, SealedBytes::public(b"B".to_vec()));
    assert_eq!(
        c.max_user_bans, held_bans,
        "the refused values are not published"
    );
}

#[test]
fn limits_are_bounded_by_the_contracts_u32_and_a_sanity_ceiling() {
    let f = Fixture::new();
    let held = owner_public(&f).details();
    let edit = |f: fn(&mut ConfigEdit, usize), v: usize| {
        let mut e = ConfigEdit::default();
        f(&mut e, v);
        details_refusal(
            &held.limits,
            &held.name_source,
            &held.description_source,
            &e,
        )
    };
    let big = u32::MAX as usize + 1;
    assert!(
        edit(|e, v| e.max_members = Some(v), big)
            .unwrap()
            .contains("at most 4294967295")
    );
    assert!(edit(|e, v| e.max_message_size = Some(v), usize::MAX).is_some());
    // Each limit has a ceiling, and the ceiling itself is allowed.
    let setters: [fn(&mut ConfigEdit, usize); 7] = [
        |e, v| e.max_members = Some(v),
        |e, v| e.max_recent_messages = Some(v),
        |e, v| e.max_message_size = Some(v),
        |e, v| e.max_user_bans = Some(v),
        |e, v| e.max_nickname_size = Some(v),
        |e, v| e.max_room_name = Some(v),
        |e, v| e.max_room_description = Some(v),
    ];
    for (i, set) in setters.iter().enumerate() {
        assert!(LIMIT_SANITY_CEILINGS[i] <= u32::MAX as usize);
        // Above the ceiling is refused; the web UI's defaults are far below every one.
        assert!(edit(*set, LIMIT_SANITY_CEILINGS[i] + 1).is_some(), "{i}");
        let defaults = [200, 100, 1000, 10, 50, 100, 500];
        assert!(LIMIT_SANITY_CEILINGS[i] >= defaults[i] * 2, "{i}");
    }
}

#[test]
fn lowering_a_limit_below_what_the_room_uses_is_said_in_plain_words() {
    use crate::chat::model::{Details, Usage};
    let d = Details {
        usage: Usage {
            members: 7,
            bans: 4,
            messages: 90,
        },
        ..Details::default()
    };
    let w = lowering_warnings(
        &d,
        &ConfigEdit {
            max_members: Some(3),
            max_user_bans: Some(1),
            max_recent_messages: Some(50),
            ..Default::default()
        },
    );
    assert_eq!(w.len(), 3);
    assert!(w[0].contains("Lowering Members to 3 removes 4 members, starting with the longest invite chains. This cannot be undone."));
    assert!(w[1].contains("3 of the room's 4 bans"));
    assert!(w[2].contains("oldest 40 of the room's 90 messages"));
    // At or above what is used: nothing to warn about.
    assert!(
        lowering_warnings(
            &d,
            &ConfigEdit {
                max_members: Some(7),
                max_recent_messages: Some(90),
                max_user_bans: Some(4),
                ..Default::default()
            }
        )
        .is_empty()
    );
}

const SECRET1: [u8; 32] = [43; 32];

fn owner_private_rotated(f: &Fixture) -> LiveRoom {
    let mut state = f.private_state();
    add_secret(f, &mut state, 0, &SECRET, &f.owner);
    add_secret(f, &mut state, 1, &SECRET1, &f.owner);
    let mut stored = f.stored(state);
    stored.self_sk = Some(f.owner.clone());
    LiveRoom::new(stored)
}

#[test]
fn a_private_rename_after_a_rotation_is_sealed_under_the_newest_secret() {
    let f = Fixture::new();
    let room = owner_private_rotated(&f);
    assert_eq!(room.current_secret().map(|(_, v)| v), Some(1));
    let mut outbox = outbox();
    assert!(outbox.command(&room, rename("After rotation")));
    let delta = next(&mut outbox, &room, Instant::now()).unwrap();
    let c = the_config(&delta).configuration;
    let SealedBytes::Private {
        ciphertext,
        nonce,
        secret_version,
        declared_len_bytes,
    } = &c.display.name
    else {
        panic!("sealed");
    };
    assert_eq!(*secret_version, 1);
    assert_eq!(*declared_len_bytes as usize, "After rotation".len());
    assert_eq!(
        decrypt_with_symmetric_key(&SECRET1, ciphertext, nonce).unwrap(),
        b"After rotation"
    );
    through_the_contract(&room, &delta);
}

#[test]
fn a_change_waiting_when_the_secret_rotates_is_sealed_again_under_the_new_one() {
    let f = Fixture::new();
    let before = owner_private(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&before, rename("Queued")));
    let after = owner_private_rotated(&f);
    let delta = next(&mut outbox, &after, Instant::now()).unwrap();
    let c = the_config(&delta).configuration;
    assert_eq!(c.display.name.secret_version(), Some(1));
    through_the_contract(&after, &delta);
}

#[test]
fn clearing_a_private_description_publishes_none_and_trimming_applies() {
    let f = Fixture::new();
    let room = owner_private(&f);
    assert!(room.details().description_source == "Plants only");
    let mut outbox = outbox();
    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                description: Some("   ".into()),
                ..Default::default()
            }
        }
    ));
    let delta = next(&mut outbox, &room, Instant::now()).unwrap();
    assert_eq!(the_config(&delta).configuration.display.description, None);
    through_the_contract(&room, &delta);
    // Padding is trimmed from a description and a name.
    let room = owner_public(&f);
    let mut outbox = self::outbox();
    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                name: Some("  Padded  ".into()),
                description: Some("\n  words \n".into()),
                ..Default::default()
            }
        }
    ));
    let c = the_config(&next(&mut outbox, &room, Instant::now()).unwrap()).configuration;
    assert_eq!(c.display.name, SealedBytes::public(b"Padded".to_vec()));
    assert_eq!(
        c.display.description,
        Some(SealedBytes::public(b"words".to_vec()))
    );
}

#[test]
fn a_private_change_waiting_when_the_room_turns_public_goes_out_public() {
    let f = Fixture::new();
    let private = owner_private(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&private, rename("Open")));
    let public = owner_public(&f);
    let delta = next(&mut outbox, &public, Instant::now()).unwrap();
    let c = the_config(&delta).configuration;
    assert!(c.display.name.is_public());
    assert_eq!(
        c.privacy_mode,
        public
            .stored
            .room_state
            .configuration
            .configuration
            .privacy_mode
    );
    through_the_contract(&public, &delta);
}

/// The composer's counter (`Chat::draft_size`) against the body sending actually builds: they
/// must agree to the byte, because the node has no other gate and the contract silently prunes
/// a message over its limit (freenet/river#430).
fn counted_vs_built(room: &LiveRoom, text: &str, mode: crate::chat::Mode, action: Action) {
    use crate::chat::{Chat, LinkStatus, Source};
    let view = Outbox::default().view(room, &minutes);
    let mut chat = Chat::new(Source::Node(LinkStatus::Live), Vec::new(), 0, 0, 0);
    chat.show_node_rooms(vec![view], None, LinkStatus::Live, 0);
    chat.composer.replace_text(text);
    chat.mode = mode;
    let counted = chat.draft_size().expect("a limit").0;
    let intent = match Outbox::default().intent(room, action) {
        Ok(intent) => intent,
        Err(e) => panic!("{text:?}: {e:?}"),
    };
    let (_, built) = build(room, &intent, at(1_000)).expect("builds");
    assert_eq!(counted, built[0].message.content.content_len(), "{text:?}");
}

#[test]
fn the_composers_count_is_the_size_of_the_body_sending_builds() {
    use crate::chat::Mode;
    let f = Fixture::new();
    // A member who wrote and is gone, to reply to.
    let ghost = SigningKey::from_bytes(&[77; 32]);
    let mut public = public_state(&f);
    public.recent_messages.messages.push(f.message(
        &ghost,
        BASE - 20,
        RoomMessageBody::public("a long-gone voice \u{20ac}\u{20ac}".into()),
    ));
    let mut private = f.private_state();
    private.recent_messages.messages.push(f.message(
        &ghost,
        BASE - 20,
        RoomMessageBody::public("a long-gone voice".into()),
    ));
    for state in [public, private] {
        let room = LiveRoom::new(f.stored(state));
        let ghost_key = room
            .stored
            .room_state
            .recent_messages
            .messages
            .iter()
            .map(|m| message_key(&m.id()))
            .next_back()
            .unwrap();
        let owner_key = key_of(&room, &f.owner);
        let mine = key_of(&room, &f.me);
        for text in ["hi", "caf\u{e9} \u{20ac} \u{1f389}", &"x".repeat(300)] {
            counted_vs_built(&room, text, Mode::Write, say(text));
            for target in [&owner_key, &ghost_key, &mine] {
                counted_vs_built(
                    &room,
                    text,
                    Mode::Reply(target.clone()),
                    Action::Send {
                        text: text.into(),
                        reply_to: Some(target.clone()),
                    },
                );
            }
            counted_vs_built(
                &room,
                text,
                Mode::Edit {
                    key: mine.clone(),
                    draft: Box::new(rune::TextEdit::new("")),
                },
                Action::Edit {
                    target: mine.clone(),
                    text: text.into(),
                },
            );
        }
    }
}

#[test]
fn a_reply_to_a_message_the_room_no_longer_shows_counts_as_plain_text() {
    use crate::chat::{Chat, LinkStatus, Mode, Source};
    let f = Fixture::new();
    let room = public_room(&f);
    let view = Outbox::default().view(&room, &minutes);
    let mut chat = Chat::new(Source::Node(LinkStatus::Live), Vec::new(), 0, 0, 0);
    chat.show_node_rooms(vec![view], None, LinkStatus::Live, 0);
    chat.composer.replace_text("answering");
    let plain = chat.draft_size().unwrap().0;
    chat.mode = Mode::Reply("gone".into());
    assert_eq!(chat.draft_size().unwrap().0, plain);
    let gone = Action::Send {
        text: "answering".into(),
        reply_to: Some("gone".into()),
    };
    assert!(Outbox::default().intent(&room, gone).is_err());
}

// Your deputies ---------------------------------------------------------------------------------

fn grant(who: MemberId) -> Action {
    Action::SetDeputy {
        target: who.to_string(),
        grant: true,
    }
}

fn revoke(who: MemberId) -> Action {
    Action::SetDeputy {
        target: who.to_string(),
        grant: false,
    }
}

fn pal() -> SigningKey {
    SigningKey::from_bytes(&[3; 32])
}

fn pal_id() -> MemberId {
    MemberId::from(&pal().verifying_key())
}

fn other() -> SigningKey {
    SigningKey::from_bytes(&[4; 32])
}

fn other_id() -> MemberId {
    MemberId::from(&other().verifying_key())
}

/// `public_state` with two more members the owner invited, and a record of mine at version 3
/// naming `deputies`.
fn deputy_state(f: &Fixture, deputies: Vec<MemberId>) -> ChatRoomStateV1 {
    let mut state = public_state(f);
    // A member with no recent message is removed by the room at its next change, so each has one.
    for (n, who) in [pal(), other()].into_iter().enumerate() {
        state.members.members.push(admitted_by(f, &f.owner, &who));
        state.recent_messages.messages.push(f.message(
            &who,
            BASE - 40 + n as u64,
            RoomMessageBody::public("hi".into()),
        ));
    }
    state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: f.me_id(),
                version: 3,
                preferred_nickname: SealedBytes::public(b"Mia".to_vec()),
                deputies,
                kem_public_key: None,
            },
            &f.me,
        ));
    state
}

fn deputy_room(f: &Fixture, deputies: Vec<MemberId>) -> LiveRoom {
    LiveRoom::new(f.stored(deputy_state(f, deputies)))
}

/// Who the room, run through its own contract code, lists as my deputies after `delta`.
fn deputies_after(room: &LiveRoom, f: &Fixture, delta: ChatRoomStateV1Delta) -> Vec<MemberId> {
    contract_takes(room, delta)
        .member_info
        .deputies_of(f.me_id())
        .to_vec()
}

/// The deputy shield `viewer` would see on `target`, run through the app's own reading of the
/// room: the appointers the view shows for them.
fn shield_for_me(room: &LiveRoom, target: MemberId) -> Vec<crate::rooms::deputies::Badge> {
    let state = &room.stored.room_state;
    crate::rooms::deputies::badges(
        &state.members,
        &state.member_info,
        MemberId::from(&room.stored.owner_vk),
        MemberId::from(&room.stored.self_verifying_key().unwrap()),
    )
    .remove(&target)
    .into_iter()
    .collect()
}

#[test]
fn a_grant_is_my_own_record_with_the_member_added_and_the_room_takes_it() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![f.owner_id()]);
    let mut outbox = outbox();
    assert!(outbox.command(&room, grant(pal_id())));
    let (delta, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.member_id, f.me_id());
    assert_eq!(info.member_info.version, 4);
    // Added at the end, as the web UI does; the nickname and the old grant are carried over.
    assert_eq!(info.member_info.deputies, [f.owner_id(), pal_id()]);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Mia".to_vec())
    );
    assert!(delta.members.is_none() && delta.recent_messages.is_none());
    // The contract's own apply and verify are the oracle for the result.
    assert_eq!(deputies_after(&room, &f, delta), [f.owner_id(), pal_id()]);
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
    // The app's reading of the room now shows them as my deputy.
    assert_eq!(shield_for_me(&room, pal_id())[0].deputized_by, [f.me_id()]);
    let view = outbox.view(&room, &minutes);
    let pal = view
        .members
        .iter()
        .find(|m| m.uid == pal_id().to_string())
        .unwrap();
    assert!(pal.my_deputy);
    assert!(view.deputy_changes.is_empty());
}

#[test]
fn a_revoke_removes_only_that_member_and_keeps_the_nickname() {
    let f = Fixture::new();
    let room = deputy_room(&f, vec![pal_id(), other_id()]);
    let mut outbox = outbox();
    assert!(outbox.command(&room, revoke(pal_id())));
    let (delta, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.deputies, [other_id()]);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Mia".to_vec())
    );
    assert_eq!(deputies_after(&room, &f, delta), [other_id()]);
}

#[test]
fn a_private_rooms_deputy_change_carries_the_nickname_sealed_and_never_plain() {
    let f = Fixture::new();
    let mut state = f.private_state();
    state
        .members
        .members
        .push(admitted_by(&f, &f.owner, &pal()));
    let room = LiveRoom::new(f.stored(state));
    let mut outbox = outbox();
    assert!(outbox.command(&room, grant(pal_id())));
    let (delta, info) = next_info(&mut outbox, &room);
    assert!(matches!(
        info.member_info.preferred_nickname,
        SealedBytes::Private { .. }
    ));
    assert_eq!(
        river_core::ecies::unseal_bytes(&info.member_info.preferred_nickname, Some(&SECRET))
            .unwrap(),
        b"Mia"
    );
    assert_eq!(deputies_after(&room, &f, delta), [pal_id()]);
}

#[test]
fn a_change_with_no_nickname_to_carry_is_refused_and_the_dialog_says_so_first() {
    let f = Fixture::new();
    let mut state = deputy_state(&f, vec![]);
    state.member_info.member_info.clear();
    let mut stored = f.stored(state);
    stored.self_nickname = None;
    let room = LiveRoom::new(stored);
    let view = Outbox::default().view(&room, &minutes);
    assert_eq!(view.deputy_grant_block.as_deref(), Some(NO_NICKNAME));
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let text = &outbox.view(&room, &minutes).notices[0].text;
    assert!(text.contains(NO_NICKNAME), "{text}");
}

#[test]
fn nothing_goes_out_for_a_change_the_room_would_not_take() {
    let f = Fixture::new();
    let room = deputy_room(&f, vec![pal_id()]);
    let refused = |action: Action, expect: &str| {
        let mut outbox = outbox();
        outbox.command(&room, action);
        assert!(next(&mut outbox, &room, Instant::now()).is_none());
        let text = outbox.view(&room, &minutes).notices[0].text.clone();
        assert!(text.contains(expect), "{text}");
    };
    refused(grant(f.me_id()), "yourself");
    refused(grant(f.owner_id()), "owner already has full authority");
    refused(grant(pal_id()), "already your deputy");
    refused(revoke(other_id()), "not your deputy");
    refused(
        Action::SetDeputy {
            target: "12345".into(),
            grant: true,
        },
        "gone",
    );
}

#[test]
fn a_member_who_cannot_write_is_told_why_and_nothing_goes_out() {
    let f = Fixture::new();
    let mut state = deputy_state(&f, vec![]);
    state.bans.0.push(ban(&f, f.me_id()));
    let room = LiveRoom::new(f.stored(state));
    let view = Outbox::default().view(&room, &minutes);
    assert_eq!(view.deputy_block, view.send_block);
    assert!(view.deputy_block.is_some());
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
}

#[test]
fn the_room_takes_at_most_the_most_deputies_a_record_may_list() {
    use river_core::room_state::member_info::MAX_DEPUTIES;
    let f = Fixture::new();
    let full: Vec<MemberId> = (0..MAX_DEPUTIES as u8)
        .map(|i| MemberId::from(&SigningKey::from_bytes(&[100 + i; 32]).verifying_key()))
        .collect();
    let room = deputy_room(&f, full.clone());
    let view = Outbox::default().view(&room, &minutes);
    assert!(view.deputies_full);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let text = &outbox.view(&room, &minutes).notices[0].text;
    assert!(text.contains("most deputies"), "{text}");
    // A revoke is still possible when full, and the result verifies.
    let mut outbox = self::outbox();
    outbox.command(&room, revoke(full[0]));
    let (delta, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.deputies.len(), MAX_DEPUTIES - 1);
    contract_takes(&room, delta);
}

#[test]
fn a_nickname_and_a_deputy_waiting_together_are_one_record_neither_undoing_the_other() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    // A first change is out, so the next two wait.
    outbox.command(&room, nick("One"));
    let (_, one) = next_info(&mut outbox, &room);
    outbox.command(&room, nick("Two"));
    outbox.command(&room, grant(pal_id()));
    outbox.command(&room, grant(other_id()));
    outbox.command(&room, revoke(other_id()));
    assert!(
        next(&mut outbox, &room, Instant::now()).is_none(),
        "one at a time"
    );
    // As shown: the new name, the grant.
    assert_eq!(shown_name(&outbox, &room), "Two");
    let shown = outbox.view(&room, &minutes);
    assert!(
        shown
            .members
            .iter()
            .find(|m| m.uid == pal_id().to_string())
            .unwrap()
            .my_deputy
    );
    assert!(outbox.answered(&mut room, Ok(())));
    let (delta, info) = next_info(&mut outbox, &room);
    assert!(info.member_info.version > one.member_info.version);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Two".to_vec())
    );
    assert_eq!(info.member_info.deputies, [pal_id()]);
    assert_eq!(deputies_after(&room, &f, delta), [pal_id()]);
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
}

#[test]
fn a_deputy_waiting_is_not_undone_by_a_nickname_written_after_it() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    outbox.command(&room, nick("Renamed"));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.deputies, [pal_id()]);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Renamed".to_vec())
    );
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());
}

#[test]
fn a_change_made_while_another_is_out_is_built_on_the_one_out() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    let (_, first) = next_info(&mut outbox, &room);
    // The grant is on its way; a rename now must keep it, even before the room shows it.
    outbox.command(&room, nick("Renamed"));
    let (_, second) = {
        assert!(outbox.answered(&mut room, Ok(())));
        next_info(&mut outbox, &room)
    };
    assert_eq!(second.member_info.deputies, [pal_id()]);
    assert!(second.member_info.version > first.member_info.version);
    // And the display, before the answer, already counted both.
    let f2 = Fixture::new();
    let room2 = deputy_room(&f2, vec![]);
    let mut outbox2 = self::outbox();
    outbox2.command(&room2, grant(pal_id()));
    next_info(&mut outbox2, &room2);
    outbox2.command(&room2, nick("Renamed"));
    let view = outbox2.view(&room2, &minutes);
    assert!(
        view.members
            .iter()
            .find(|m| m.uid == pal_id().to_string())
            .unwrap()
            .my_deputy
    );
    assert_eq!(view.member(view.me).unwrap().nickname, "Renamed");
}

#[test]
fn a_refused_deputy_change_is_replaced_by_a_newer_one_and_cannot_come_back() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    next_info(&mut outbox, &room);
    assert!(outbox.answered(&mut room, Err("no".into())));
    let refused = outbox
        .view(&room, &minutes)
        .deputy_changes
        .pop()
        .expect("the refusal is shown");
    assert!(refused.pending.retry);
    assert!(refused.pending.failed.unwrap().starts_with("Not saved"));
    // A change to someone else: the refused grant of `pal` is not brought back with it.
    outbox.command(&room, grant(other_id()));
    assert!(!outbox.command(
        &room,
        Action::Retry {
            entry: refused.pending.entry
        }
    ));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.deputies, [other_id()]);
}

#[test]
fn retry_of_a_refused_deputy_change_signs_it_again_at_a_fresh_version() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    let (_, first) = next_info(&mut outbox, &room);
    assert!(outbox.answered(&mut room, Err("no".into())));
    let change = outbox.view(&room, &minutes).deputy_changes.pop().unwrap();
    // Refused: not shown as made.
    assert!(
        !outbox
            .view(&room, &minutes)
            .members
            .iter()
            .any(|m| m.my_deputy)
    );
    assert!(outbox.command(
        &room,
        Action::Retry {
            entry: change.pending.entry
        }
    ));
    let (_, again) = next_info(&mut outbox, &room);
    assert!(again.member_info.version > first.member_info.version);
    assert_eq!(again.member_info.deputies, [pal_id()]);
}

#[test]
fn a_waiting_change_does_not_bring_back_what_my_other_device_changed() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![pal_id()]);
    let mut outbox = outbox();
    outbox.command(&room, grant(other_id()));
    // Another device revoked `pal` and renamed me, at a higher version, before this was sent.
    merge_info(
        &mut room,
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: f.me_id(),
                version: 6,
                preferred_nickname: SealedBytes::public(b"Renamed Elsewhere".to_vec()),
                deputies: vec![],
                kem_public_key: None,
            },
            &f.me,
        ),
    );
    let (delta, info) = next_info(&mut outbox, &room);
    assert!(info.member_info.version > 6);
    assert_eq!(info.member_info.deputies, [other_id()], "pal stays revoked");
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Renamed Elsewhere".to_vec()),
        "the rename is not undone"
    );
    assert_eq!(deputies_after(&room, &f, delta), [other_id()]);
}

#[test]
fn a_deputy_change_queued_before_the_room_turned_private_is_sealed_not_sent_plain() {
    let f = Fixture::new();
    let public = deputy_room(&f, vec![]);
    let mut private_state = f.private_state();
    private_state
        .members
        .members
        .push(admitted_by(&f, &f.owner, &pal()));
    private_state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: f.me_id(),
                version: 3,
                preferred_nickname: SealedBytes::public(b"Mia".to_vec()),
                deputies: vec![],
                kem_public_key: None,
            },
            &f.me,
        ));
    let private = LiveRoom::new(f.stored(private_state));
    let mut outbox = outbox();
    outbox.command(&public, grant(pal_id()));
    let (delta, info) = next_info(&mut outbox, &private);
    assert!(matches!(
        info.member_info.preferred_nickname,
        SealedBytes::Private { .. }
    ));
    assert_eq!(
        river_core::ecies::unseal_bytes(&info.member_info.preferred_nickname, Some(&SECRET))
            .unwrap(),
        b"Mia"
    );
    contract_takes(&private, delta);
}

#[test]
fn a_deputy_change_queued_before_the_room_turned_public_is_not_sent_sealed() {
    let f = Fixture::new();
    let mut private_state = f.private_state();
    private_state
        .members
        .members
        .push(admitted_by(&f, &f.owner, &pal()));
    let private = LiveRoom::new(f.stored(private_state));
    let public = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&private, grant(pal_id()));
    let (_, info) = next_info(&mut outbox, &public);
    assert!(info.member_info.preferred_nickname.is_public());
}

#[test]
fn an_equal_version_record_that_wins_settles_a_deputy_change_as_replaced_not_as_saved() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    let (delta, mine) = next_info(&mut outbox, &room);
    let version = mine.member_info.version;
    // Another device signed a different record at the same version; find one the room ranks
    // above mine.
    let rival = (0..200)
        .map(|i| {
            AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: f.me_id(),
                    version,
                    preferred_nickname: SealedBytes::public(format!("Rival {i}").into_bytes()),
                    deputies: vec![other_id()],
                    kem_public_key: None,
                },
                &f.me,
            )
        })
        .find(|o| {
            let mut t = room.clone();
            merge_info(&mut t, o.clone());
            t.apply_delta(delta.clone()).unwrap();
            t.stored.room_state.member_info.canonical(f.me_id()) == Some(o)
        })
        .expect("some record outranks mine");
    merge_info(&mut room, rival);
    assert!(outbox.answered(&mut room, Ok(())));
    let view = outbox.view(&room, &minutes);
    assert!(view.notices[0].text.contains(RECORD_SUPERSEDED));
    let change = &view.deputy_changes[0];
    assert!(
        !change
            .pending
            .failed
            .as_ref()
            .unwrap()
            .starts_with("Not saved")
    );
    // The room's record is the rival's, so I show no grant for `pal`.
    assert!(
        !view
            .members
            .iter()
            .find(|m| m.uid == pal_id().to_string())
            .unwrap()
            .my_deputy
    );
}

#[test]
fn my_own_newer_deputy_change_is_not_reported_as_made_elsewhere() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    let (_, older) = next_info(&mut outbox, &room);
    assert!(outbox.expire(
        Duration::from_secs(1),
        Instant::now() + Duration::from_secs(5)
    ));
    outbox.command(&room, grant(other_id()));
    // The newer record reaches the room by another route, outranking the older.
    let newer = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: older.member_info.version + 1,
            preferred_nickname: SealedBytes::public(b"Mia".to_vec()),
            deputies: vec![pal_id(), other_id()],
            kem_public_key: river_core::pq_kem::published_kem_public_key(&f.me),
        },
        &f.me,
    );
    merge_info(&mut room, newer);
    outbox.requeue();
    assert!(outbox.reconcile(&mut room));
    let view = outbox.view(&room, &minutes);
    assert!(view.notices.is_empty(), "{:?}", view.notices);
    assert!(view.deputy_changes.is_empty());
    assert!(outbox.is_empty());
}

#[test]
fn a_waiting_change_built_on_one_that_is_then_refused_is_built_again_without_it() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    next_info(&mut outbox, &room);
    outbox.command(&room, grant(other_id()));
    assert!(outbox.answered(&mut room, Err("no".into())));
    let view = outbox.view(&room, &minutes);
    let mine: Vec<_> = view
        .members
        .iter()
        .filter(|m| m.my_deputy)
        .map(|m| m.uid.clone())
        .collect();
    assert_eq!(
        mine,
        [other_id().to_string()],
        "only what is still on its way"
    );
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.deputies, [other_id()]);
}

#[test]
fn no_version_left_fails_a_deputy_change_instead_of_wrapping() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    merge_info(&mut room, record(&f, u32::MAX, "Last"));
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert_eq!(
        outbox.view(&room, &minutes).notices[0].text,
        format!("Your change to a deputy couldn't be sent. {RECORD_NO_VERSION_LEFT}")
    );
}

#[test]
fn a_pruned_member_is_told_to_send_a_message_first_for_a_deputy_change_too() {
    let f = Fixture::new();
    let mut state = deputy_state(&f, vec![]);
    state
        .members
        .members
        .retain(|m| m.member.member_vk != f.me.verifying_key());
    let mut stored = f.stored(state);
    stored.self_authorized_member = Some(admitted(&f));
    let room = LiveRoom::new(stored);
    let view = Outbox::default().view(&room, &minutes);
    assert_eq!(view.deputy_block.as_deref(), Some(PRUNED_DEPUTIES));
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert!(
        outbox.view(&room, &minutes).notices[0]
            .text
            .contains(PRUNED_DEPUTIES)
    );
}

#[test]
fn nothing_about_a_deputy_change_prints_a_nickname() {
    let shown = format!(
        "{:?}",
        RecordEdit {
            nickname: Some("hunter2-secret".into()),
            deputies: vec![(pal_id(), true)]
        }
    );
    assert!(!shown.contains("hunter2"));
    let f = Fixture::new();
    let room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, nick("hunter2-secret"));
    outbox.command(&room, grant(pal_id()));
    assert!(!format!("{:?}", outbox.entries).contains("hunter2"));
}

// Review round: a revoke is always possible; carrying the nickname; a grant's member -----------

/// A private room whose current secret is v1 (`[7; 32]`), with `pal` a member and my record at
/// version 3 holding `nickname` and `deputies`. `keep_v0` keeps the v0 secret readable here.
fn rotated_state(
    f: &Fixture,
    nickname: SealedBytes,
    deputies: Vec<MemberId>,
    keep_v0: bool,
) -> ChatRoomStateV1 {
    let mut state = f.private_state();
    state.members.members.push(admitted_by(f, &f.owner, &pal()));
    state.member_info.member_info.clear();
    state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: f.me_id(),
                version: 3,
                preferred_nickname: nickname,
                deputies,
                kem_public_key: None,
            },
            &f.me,
        ));
    if !keep_v0 {
        state.secrets.encrypted_secrets.clear();
    }
    add_secret(f, &mut state, 1, &[7; 32], &f.me);
    state
}

fn plain_of(room: &LiveRoom, s: &SealedBytes) -> Option<String> {
    room.unseal(s)
}

#[test]
fn a_revoke_carries_the_held_nickname_unchanged_even_when_it_cannot_be_made_again() {
    let f = Fixture::new();
    // Held under an older secret this computer cannot read: a grant would need the name, a
    // revoke does not.
    let held = f.seal("Mia");
    let room = LiveRoom::new(f.stored(rotated_state(&f, held.clone(), vec![pal_id()], false)));
    let view = Outbox::default().view(&room, &minutes);
    assert_eq!(view.deputy_block, None);
    let mut outbox = outbox();
    assert!(outbox.command(&room, revoke(pal_id())));
    let (delta, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.preferred_nickname, held);
    assert!(info.member_info.deputies.is_empty());
    assert!(deputies_after(&room, &f, delta).is_empty());
}

#[test]
fn a_revoke_with_no_nickname_known_here_still_goes_out() {
    let f = Fixture::new();
    let mut stored = f.stored(deputy_state(&f, vec![pal_id()]));
    stored.self_nickname = None;
    let room = LiveRoom::new(stored);
    let view = Outbox::default().view(&room, &minutes);
    assert_eq!(view.deputy_block, None);
    let mut outbox = outbox();
    outbox.command(&room, revoke(pal_id()));
    let (_, info) = next_info(&mut outbox, &room);
    assert!(info.member_info.deputies.is_empty());
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Mia".to_vec())
    );
}

#[test]
fn a_revoke_seals_a_name_held_plain_in_a_room_that_turned_private() {
    let f = Fixture::new();
    let held = SealedBytes::public(b"Mia".to_vec());
    let room = LiveRoom::new(f.stored(rotated_state(&f, held, vec![pal_id()], true)));
    let mut outbox = outbox();
    outbox.command(&room, revoke(pal_id()));
    let (delta, info) = next_info(&mut outbox, &room);
    assert_eq!(
        info.member_info.preferred_nickname.secret_version(),
        Some(1)
    );
    assert_eq!(
        plain_of(&room, &info.member_info.preferred_nickname).as_deref(),
        Some("Mia")
    );
    assert!(deputies_after(&room, &f, delta).is_empty());
}

#[test]
fn a_revoke_carries_a_sealed_name_it_cannot_open_in_a_public_room_as_it_is() {
    let f = Fixture::new();
    let mut state = deputy_state(&f, vec![pal_id()]);
    state.member_info.member_info.clear();
    let held_bytes = f.seal("Sealed Mia");
    state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: f.me_id(),
                version: 3,
                preferred_nickname: held_bytes.clone(),
                deputies: vec![pal_id()],
                kem_public_key: None,
            },
            &f.me,
        ));
    let room = LiveRoom::new(f.stored(state));
    let mut outbox = outbox();
    outbox.command(&room, revoke(pal_id()));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.preferred_nickname, held_bytes);
}

#[test]
fn a_revoke_is_blocked_only_when_the_room_takes_no_write_from_me() {
    let f = Fixture::new();
    // A private room whose secret never reached this computer: nothing can be written.
    let mut state = rotated_state(&f, f.seal("Mia"), vec![pal_id()], false);
    state.secrets.encrypted_secrets.clear();
    let room = LiveRoom::new(f.stored(state));
    let view = Outbox::default().view(&room, &minutes);
    assert!(view.send_block.is_some());
    assert_eq!(view.deputy_block, view.send_block);
    let mut outbox = outbox();
    outbox.command(&room, revoke(pal_id()));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
}

#[test]
fn a_grant_with_no_nickname_is_blocked_in_the_view_but_a_revoke_is_not() {
    let f = Fixture::new();
    let mut state = deputy_state(&f, vec![pal_id()]);
    state.member_info.member_info.clear();
    let mut stored = f.stored(state);
    stored.self_nickname = None;
    let room = LiveRoom::new(stored);
    let view = Outbox::default().view(&room, &minutes);
    assert_eq!(view.deputy_grant_block.as_deref(), Some(NO_NICKNAME));
    assert_eq!(view.deputy_block, None);
}

#[test]
fn a_grant_for_a_member_who_left_is_refused_and_a_mixed_record_drops_only_that_grant() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    // The room banned or removed `pal` before it went out.
    let mut state = room.stored.room_state.clone();
    state.members.members.retain(|m| m.member.id() != pal_id());
    room.stored.room_state = state;
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let text = &outbox.view(&room, &minutes).notices[0].text;
    assert!(text.contains("no longer a member"), "{text}");

    // Together with a nickname the name still goes out, without the grant.
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = self::outbox();
    outbox.command(&room, grant(pal_id()));
    outbox.command(&room, nick("Renamed"));
    room.stored
        .room_state
        .members
        .members
        .retain(|m| m.member.id() != pal_id());
    let (_, info) = next_info(&mut outbox, &room);
    assert!(info.member_info.deputies.is_empty());
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Renamed".to_vec())
    );
}

#[test]
fn no_record_here_but_a_cached_one_with_deputies_is_never_published_as_an_empty_list() {
    let f = Fixture::new();
    let mut state = deputy_state(&f, vec![]);
    state.member_info.member_info.clear();
    let mut stored = f.stored(state);
    stored.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: 5,
            preferred_nickname: SealedBytes::public(b"Mia".to_vec()),
            deputies: vec![other_id()],
            kem_public_key: None,
        },
        &f.me,
    ));
    let room = LiveRoom::new(stored);
    assert_eq!(
        Outbox::default()
            .view(&room, &minutes)
            .deputy_grant_block
            .as_deref(),
        Some(NO_RECORD)
    );
    for (action, said) in [
        (grant(pal_id()), NO_RECORD),
        (nick("New"), NO_RECORD_NICKNAME),
    ] {
        let mut outbox = outbox();
        outbox.command(&room, action);
        assert!(next(&mut outbox, &room, Instant::now()).is_none());
        assert!(outbox.view(&room, &minutes).notices[0].text.contains(said));
    }
    // With an empty cache (or none) it still works from the name chosen here.
    let mut state = deputy_state(&f, vec![]);
    state.member_info.member_info.clear();
    let room = LiveRoom::new(f.stored(state));
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.deputies, [pal_id()]);
}

#[test]
fn a_held_name_sealed_under_an_older_secret_is_sealed_again_under_the_current_one() {
    let f = Fixture::new();
    let room = LiveRoom::new(f.stored(rotated_state(&f, f.seal("Mia"), vec![], true)));
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    let (delta, info) = next_info(&mut outbox, &room);
    assert_eq!(
        info.member_info.preferred_nickname.secret_version(),
        Some(1)
    );
    assert_eq!(
        river_core::ecies::unseal_bytes(&info.member_info.preferred_nickname, Some(&[7; 32]))
            .unwrap(),
        b"Mia"
    );
    contract_takes(&room, delta);
}

#[test]
fn a_held_name_under_a_secret_this_computer_cannot_read_is_carried_unchanged_for_a_grant() {
    let f = Fixture::new();
    let held = f.seal("Mia");
    let room = LiveRoom::new(f.stored(rotated_state(&f, held.clone(), vec![], false)));
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.preferred_nickname, held);
    assert_eq!(info.member_info.deputies, [pal_id()]);
}

#[test]
fn with_no_record_the_name_chosen_here_is_sealed_for_a_grant_in_a_private_room() {
    let f = Fixture::new();
    let mut state = rotated_state(&f, f.seal("x"), vec![], true);
    state.member_info.member_info.clear();
    let room = LiveRoom::new(f.stored(state));
    assert_eq!(room.stored.self_nickname.as_deref(), Some("Mia"));
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(
        info.member_info.preferred_nickname.secret_version(),
        Some(1)
    );
    assert_eq!(
        plain_of(&room, &info.member_info.preferred_nickname).as_deref(),
        Some("Mia")
    );
}

#[test]
fn a_plain_held_name_in_a_private_room_is_sealed_for_a_grant_and_an_unreadable_sealed_one_in_a_public_room_is_refused()
 {
    let f = Fixture::new();
    // Kind mismatch one way: plain held, room private: sealed, never republished plain.
    let room = LiveRoom::new(f.stored(rotated_state(
        &f,
        SealedBytes::public(b"Mia".to_vec()),
        vec![],
        true,
    )));
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(
        info.member_info.preferred_nickname.secret_version(),
        Some(1)
    );
    assert_eq!(
        plain_of(&room, &info.member_info.preferred_nickname).as_deref(),
        Some("Mia")
    );
    // Not readable: refused rather than guessed.
    // The other way: sealed held, room public, nothing here to open it with.
    let mut state = deputy_state(&f, vec![]);
    state.member_info.member_info.clear();
    state
        .member_info
        .member_info
        .push(f.nickname(&f.me, "Sealed Mia"));
    let mut stored = f.stored(state);
    stored.self_nickname = None;
    let room = LiveRoom::new(stored);
    let mut outbox = self::outbox();
    outbox.command(&room, grant(pal_id()));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
}

// The shared change: a settled entry only explains the entries of its own kind ----------------

#[test]
fn a_settled_message_leaves_an_older_failed_or_queued_record_entry_alone() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    // An older deputy change was refused; an older nickname still waits behind a message.
    outbox.command(&room, grant(pal_id()));
    next_info(&mut outbox, &room);
    assert!(outbox.answered(&mut room, Err("no".into())));
    outbox.command(&room, say("hello"));
    let sent_text = next(&mut outbox, &room, Instant::now()).expect("the message goes out");
    assert!(sent_text.recent_messages.is_some());
    assert!(outbox.answered(&mut room, Ok(())));
    let view = outbox.view(&room, &minutes);
    assert_eq!(view.deputy_changes.len(), 1, "the refusal is still there");
    assert!(view.deputy_changes[0].pending.failed.is_some());
}

#[test]
fn a_settled_deputy_record_removes_an_older_failed_nickname_entry() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, nick("Refused"));
    next_info(&mut outbox, &room);
    assert!(outbox.answered(&mut room, Err("no".into())));
    // The deputy change does not carry the refused nickname (it was not shown).
    outbox.command(&room, grant(pal_id()));
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Mia".to_vec())
    );
    assert!(outbox.answered(&mut room, Ok(())));
    let view = outbox.view(&room, &minutes);
    assert!(view.own_nickname.is_none());
    assert!(view.notices.is_empty(), "{:?}", view.notices);
    assert!(outbox.is_empty());
}

#[test]
fn a_grant_dropped_because_its_member_left_is_said_and_not_shown_as_sending() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![]);
    let mut outbox = outbox();
    outbox.command(&room, grant(pal_id()));
    outbox.command(&room, nick("Renamed"));
    room.stored
        .room_state
        .members
        .members
        .retain(|m| m.member.id() != pal_id());
    // Not shown as on its way once the member is gone.
    assert!(outbox.view(&room, &minutes).deputy_changes.is_empty());
    let (_, info) = next_info(&mut outbox, &room);
    assert!(info.member_info.deputies.is_empty());
    let view = outbox.view(&room, &minutes);
    let note = view
        .notices
        .iter()
        .find(|n| {
            n.text
                .contains("was not sent: they are no longer a member.")
        })
        .expect("the lost grant is said");
    // It stays until dismissed.
    assert!(outbox.command(&room, Action::Discard { entry: note.entry }));
}

#[test]
fn a_revoke_of_one_who_is_no_deputy_any_more_is_dropped_not_published_as_a_no_op() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![pal_id()]);
    let mut outbox = outbox();
    outbox.command(&room, revoke(pal_id()));
    // Another device already revoked, at a higher version.
    merge_info(&mut room, record(&f, 6, "Mia"));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert!(outbox.is_empty(), "done, nothing to say");
}

#[test]
fn a_refused_deputy_change_replaced_by_a_newer_record_edit_is_not_lost_silently() {
    let f = Fixture::new();
    let mut room = deputy_room(&f, vec![pal_id()]);
    let mut outbox = outbox();
    outbox.command(&room, revoke(pal_id()));
    next_info(&mut outbox, &room);
    assert!(outbox.answered(&mut room, Err("no".into())));
    outbox.command(&room, nick("Renamed"));
    let view = outbox.view(&room, &minutes);
    assert!(
        view.notices
            .iter()
            .any(|n| n.text.contains("Freenet refused it: no")),
        "{:?}",
        view.notices
    );
    // And it cannot come back with the rename.
    let (_, info) = next_info(&mut outbox, &room);
    assert_eq!(info.member_info.deputies, [pal_id()]);
}

#[test]
fn answers_owed_by_a_room_that_was_left_are_discarded_when_they_come() {
    let mut o = Outbox::default();
    let room = SigningKey::from_bytes(&[1; 32]).verifying_key();
    let id = ContractInstanceId::new([5; 32]);
    o.owed
        .entry(room)
        .or_default()
        .extend([(1, Instant::now()), (2, Instant::now())]);
    o.purge_room(&room, id);
    assert!(o.owed.is_empty());
    // An error that names nothing is not blamed on a room that is shown meanwhile.
    assert!(o.has_stale());
    // Exactly the two owed are taken, then the next answer is the room's own.
    assert!(o.take_stale(&id));
    assert!(o.take_stale(&id));
    assert!(!o.take_stale(&id));
    assert!(!o.has_stale());
    // A new connection owes nothing.
    o.owed
        .entry(room)
        .or_default()
        .push_back((3, Instant::now()));
    o.purge_room(&room, id);
    o.requeue();
    assert!(!o.has_stale());
}

#[test]
fn leaving_a_room_drops_its_queued_messages_and_record_entries() {
    let f = Fixture::new();
    let room = public_room(&f);
    let mut outbox = outbox();
    outbox.command(&room, say("unsent"));
    outbox.command(&room, nick("Queued Name"));
    outbox.command(&room, grant(pal_id()));
    assert!(!outbox.is_empty());
    outbox.purge_room(
        &room.stored.owner_vk,
        freenet_stdlib::prelude::ContractInstanceId::new([9; 32]),
    );
    assert!(outbox.is_empty(), "every entry of the room is gone");
}

#[test]
fn a_ban_names_no_member_in_any_debug_output() {
    use crate::rooms::bans::tests::World;
    let w = World::new();
    let room = w.room(w.state(false), w.owner());
    let mut o = outbox();
    let ann = MemberId::from(&w.ann.verifying_key());
    assert!(o.command(
        &room,
        Action::Ban {
            target: ann.to_string()
        }
    ));
    // The room holds a nickname "Ann"; none of what a developer can print may carry it.
    for text in [
        format!("{:?}", o.entries),
        format!("{:?}", Intent::Ban(ann)),
        format!(
            "{:?}",
            Action::Ban {
                target: ann.to_string()
            }
        ),
    ] {
        for name in ["Ann", "Bo", "Cy", "Di", "Mia", "Olive"] {
            assert!(!text.contains(name), "{name} in {text}");
        }
    }
}

/// A clock whose nanoseconds a Windows decode would change (freenet/river#971).
fn awkward_clock() -> Outbox {
    Outbox::with_clock(Box::new(|| {
        SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789)
    }))
}

fn assert_whole_ms(t: SystemTime) {
    let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap();
    assert_eq!(d.subsec_nanos() % 1_000_000, 0, "{d:?}");
}

#[test]
fn every_message_the_outbox_signs_is_stamped_a_whole_millisecond() {
    let f = Fixture::new();
    let room = public_room(&f);
    let theirs = key_of(&room, &f.owner);
    let mine = key_of(&room, &f.me);
    let actions = [
        say("hello"),
        Action::Send {
            text: "re".into(),
            reply_to: Some(theirs.clone()),
        },
        Action::Edit {
            target: mine.clone(),
            text: "fixed".into(),
        },
        Action::Delete { target: mine },
        Action::React {
            target: theirs,
            emoji: "👍".into(),
        },
    ];
    for action in actions {
        let mut outbox = awkward_clock();
        let messages = sent(&mut outbox, &room, action);
        assert!(!messages.is_empty());
        for m in messages {
            assert_whole_ms(m.message.time.into());
        }
    }
}

#[test]
fn the_outbox_clock_that_stamps_a_send_and_a_retry_is_rounded() {
    // `Outbox::now()` is what stamps a new send and a retry.
    let ob = awkward_clock();
    assert_whole_ms(ob.now());
}

// Open admission --------------------------------------------------------------------------------

/// A public room that admits by proof of work (no work needed to hold an entry here), with `me`
/// held as a provisional member (`held` entry) and not in `members`.
fn open_state(f: &Fixture, held: bool) -> ChatRoomStateV1 {
    use river_core::room_state::provisional::{
        AdmissionEvidence, AuthorizedProvisionalMember, PowPolicy, ProvisionalMember,
        PublicRoomPolicy,
    };
    let mut state = with_config(f, public_state(f), |c| {
        c.public_admission = Some(PublicRoomPolicy {
            listed: false,
            max_provisional: 4,
            max_provisional_messages: 8,
            max_provisional_bans: 0,
            pow: Some(PowPolicy {
                difficulty_bits: 0,
                epoch: 1,
            }),
        });
    });
    state.members.members.clear();
    state.recent_messages.messages.truncate(1);
    if held {
        // The room keeps a newcomer's entry and record while they have a message in it.
        state.recent_messages.messages.push(f.message(
            &f.me,
            BASE - 60,
            RoomMessageBody::public("first".into()),
        ));
        state
            .provisional
            .entries
            .push(AuthorizedProvisionalMember::new(
                &f.owner.verifying_key(),
                ProvisionalMember {
                    member_vk: f.me.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                &f.me,
            ));
    }
    state
}

fn open_room(f: &Fixture, held: bool) -> LiveRoom {
    let mut stored = f.stored(open_state(f, held));
    stored.self_member_info = Some(AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: 0,
            preferred_nickname: SealedBytes::public(b"Mia".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        },
        &f.me,
    ));
    LiveRoom::new(stored)
}

/// The background record fix is published only for someone in the room who stays in it: the room
/// prunes a member with no message on every update, this one included, so for them the fix would
/// be a removal, and a pruned member's record kept as ban evidence needs none.
#[test]
fn own_record_fix_is_only_for_someone_the_room_keeps() {
    let f = Fixture::new();
    let keyless = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: 3,
            preferred_nickname: SealedBytes::public(b"Mia".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        },
        &f.me,
    );
    let fixed = |mut state: ChatRoomStateV1| {
        state.member_info.member_info.push(keyless.clone());
        let mut stored = f.stored(state);
        stored.self_authorized_member = Some(admitted(&f));
        let room = LiveRoom::new(stored);
        assert_eq!(can_fix_own_record(&room), Ok(()), "premise");
        own_record_fix(&room).is_some()
    };
    let silent = |mut state: ChatRoomStateV1| {
        let me = f.me_id();
        let messages = &mut state.recent_messages.messages;
        messages.retain(|m| m.message.author != me);
        state
    };
    assert!(fixed(public_state(&f)), "a member");
    assert!(fixed(open_state(&f, true)), "a newcomer the room holds");
    assert!(!fixed(pruned(&f, public_state(&f))), "pruned");
    assert!(
        !fixed(silent(public_state(&f))),
        "a member about to be pruned"
    );
    assert!(
        !fixed(silent(open_state(&f, true))),
        "a newcomer about to be pruned"
    );
}

/// freenet/river#1218: Export tells a newcomer the room still holds that it waits for a sponsor,
/// one it pushed out (#975) to send a message first, and a banned one that the room does not
/// list them, as the web UI and riverctl do.
#[test]
fn export_tells_a_newcomer_held_or_pushed_out_that_it_waits_for_a_sponsor() {
    let f = Fixture::new();
    use crate::rooms::identity::{
        EXPORT_NEWCOMER, EXPORT_NO_MEMBERSHIP, EXPORT_PRUNED_NEWCOMER, export_token,
    };
    // Held: a member can see them and sponsor them.
    let held = open_room(&f, true);
    assert_eq!(participation(&held), Err(Blocked::Newcomer));
    assert_eq!(export_token(&held).unwrap_err(), EXPORT_NEWCOMER);
    // Pushed out: nobody can see them until they send a message.
    let pushed = open_room(&f, false);
    assert!(matches!(
        participation(&pushed),
        Err(Blocked::Pruned { .. })
    ));
    let text = export_token(&pushed).unwrap_err();
    assert_eq!(text, EXPORT_PRUNED_NEWCOMER);
    assert!(
        text.contains("Send a message so members can see you"),
        "{text}"
    );
    // Banned by a newcomer ban, held or pushed out: not told to wait for a sponsor.
    for held in [true, false] {
        let mut room = open_room(&f, held);
        room.stored.room_state.provisional.bans.push(
            river_core::room_state::provisional::AuthorizedProvisionalBan::new(
                &f.owner.verifying_key(),
                river_core::room_state::provisional::ProvisionalBan {
                    banned_by: MemberId::from(&f.owner.verifying_key()),
                    banned_at: river_core::SignedTime::new(1_700_000_000, 0).unwrap(),
                    target: f.me_id(),
                },
                &f.owner,
            ),
        );
        assert_eq!(
            export_token(&room).unwrap_err(),
            EXPORT_NO_MEMBERSHIP,
            "held: {held}"
        );
    }
}

/// The view tells a newcomer (held, not pushed out) what the room keeps of their messages; a
/// member, a pushed-out newcomer (told to rejoin instead) and a room with no open admission
/// say nothing.
#[test]
fn a_newcomer_is_told_what_the_room_keeps_of_their_messages() {
    let f = Fixture::new();
    let held = open_room(&f, true);
    let config = &held.stored.room_state.configuration.configuration;
    let allowance = config
        .public_admission
        .as_ref()
        .unwrap()
        .quota(config.max_recent_messages)
        .min(river_core::room_state::provisional::PROVISIONAL_MESSAGES_PER_AUTHOR);
    let view = outbox().view(&held, &minutes);
    let note = view.newcomer_note.expect("a newcomer is told");
    assert!(note.ends_with("until a member sponsors them."), "{note}");
    assert_eq!(Some(note), newcomer_note(config));
    assert!(allowance > 0);
    assert!(
        outbox()
            .view(&open_room(&f, false), &minutes)
            .newcomer_note
            .is_none()
    );
    let member = LiveRoom::new(f.stored(f.private_state()));
    assert!(outbox().view(&member, &minutes).newcomer_note.is_none());
}

/// The warning's words and cases are the web UI's: both read `newcomer-warning-vectors.json`
/// and run their own code on it, so neither can drift from the other.
#[test]
fn the_warning_follows_the_vectors_the_web_ui_runs() {
    let v: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../ui/src/components/conversation/newcomer-warning-vectors.json"
    ))
    .unwrap();
    assert_eq!(v["warning"], SEND_WARNING);
    assert_eq!(v["react_warning"], REACT_WARNING);
    assert_eq!(v["unreact_warning"], UNREACT_WARNING);
    assert_eq!(v["react_swap_warning"], REACT_SWAP_WARNING);
    assert_eq!(
        v["react_change_or_remove_warning"],
        REACT_CHANGE_OR_REMOVE_WARNING
    );
    assert_eq!(v["delete_warning"], DELETE_WARNING);
    assert_eq!(v["edit_warning"], EDIT_WARNING);
    assert_eq!(v["edit_self_warning"], EDIT_SELF_WARNING);
    assert_eq!(
        v["edit_self_and_other_warning"],
        EDIT_SELF_AND_OTHER_WARNING
    );
    assert_eq!(v["explainer"], SPONSOR_EXPLAINER);
    assert_eq!(v["waiting_help"], crate::chat::newcomer_sponsor::HELP);
    assert_eq!(
        v["jump_to_message"],
        crate::chat::newcomer_sponsor::JUMP_TO_MESSAGE
    );
    assert_eq!(
        v["no_visible_messages"],
        crate::chat::newcomer_sponsor::NO_VISIBLE_MESSAGES
    );
    let parse_records = |s: &str| -> Vec<bool> { s.chars().map(|ch| ch == 't').collect() };
    let cases = v["cases"].as_array().unwrap();
    assert!(cases.len() >= 10, "the vectors went vacuous");
    for c in cases {
        let records = parse_records(c["records"].as_str().unwrap());
        assert_eq!(
            send_would_drop(c["allowance"].as_u64().unwrap() as usize, &records),
            c["warn"].as_bool().unwrap(),
            "{c}"
        );
    }
    let reaction_cases = v["reaction_cases"].as_array().unwrap();
    assert!(reaction_cases.len() >= 10, "reaction_cases went vacuous");
    for c in reaction_cases {
        let allowance = c["allowance"].as_u64().unwrap() as usize;
        let records = parse_records(c["records"].as_str().unwrap());
        let has_existing = c["has_existing"].as_bool().unwrap();
        let same_emoji = c["same_emoji"].as_bool().unwrap();
        let got = reaction_warning(allowance, &records, has_existing, same_emoji);
        assert_eq!(got.is_some(), c["warn"].as_bool().unwrap(), "{c}");
        if let Some(key) = c["kind"].as_str() {
            assert_eq!(got, v[key].as_str(), "{c}");
        }
    }
    let picker_cases = v["picker_cases"].as_array().unwrap();
    assert!(picker_cases.len() >= 8, "picker_cases went vacuous");
    for c in picker_cases {
        let allowance = c["allowance"].as_u64().unwrap() as usize;
        let records = parse_records(c["records"].as_str().unwrap());
        let has_existing = c["has_existing"].as_bool().unwrap();
        let got = reaction_picker_warning(allowance, &records, has_existing);
        assert_eq!(got, c["kind"].as_str().and_then(|k| v[k].as_str()), "{c}");
    }
    let delete_cases = v["delete_cases"].as_array().unwrap();
    assert!(delete_cases.len() >= 8, "delete_cases went vacuous");
    for c in delete_cases {
        let allowance = c["allowance"].as_u64().unwrap() as usize;
        let records = parse_records(c["records"].as_str().unwrap());
        let idx = c["delete_index"].as_u64().map(|n| n as usize);
        assert_eq!(
            delete_would_drop(allowance, &records, idx),
            c["warn"].as_bool().unwrap(),
            "{c}"
        );
    }
    let edit_cases = v["edit_cases"].as_array().unwrap();
    assert!(edit_cases.len() >= 8, "edit_cases went vacuous");
    for c in edit_cases {
        let allowance = c["allowance"].as_u64().unwrap() as usize;
        let records = parse_records(c["records"].as_str().unwrap());
        let idx = c["edit_index"].as_u64().map(|n| n as usize);
        let got = edit_warning(allowance, &records, idx);
        assert_eq!(got, c["kind"].as_str().and_then(|k| v[k].as_str()), "{c}");
    }
}

/// The records a warning is worked out from count what is still on its way, as the web UI's do:
/// each case is sent through the outbox here.
#[test]
fn the_pending_cases_hold_in_the_view_as_in_the_web_ui() {
    let v: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../ui/src/components/conversation/newcomer-warning-vectors.json"
    ))
    .unwrap();
    let flags = |s: &str| -> Vec<bool> { s.chars().map(|ch| ch == 't').collect() };
    let cases = v["pending_cases"].as_array().unwrap();
    assert!(cases.len() >= 6, "pending_cases went vacuous");
    for c in cases {
        let f = Fixture::new();
        let mut stored = open_room(&f, true).stored;
        let theirs = stored.room_state.recent_messages.messages[0].id();
        let messages = &mut stored.room_state.recent_messages.messages;
        messages.retain(|m| m.message.author != f.me_id());
        let mut keys = Vec::new();
        for (i, text) in flags(c["held"].as_str().unwrap()).into_iter().enumerate() {
            let body = if text {
                RoomMessageBody::public(format!("m{i}"))
            } else {
                RoomMessageBody::reaction(theirs.clone(), "👍".into())
            };
            let m = f.message(&f.me, BASE - 50 + i as u64, body);
            keys.push(message_key(&m.id()));
            messages.push(m);
        }
        let room = LiveRoom::new(stored);
        let mut ob = outbox();
        let mut deletes = c["deletes"].as_array().unwrap().iter();
        for text in flags(c["pending"].as_str().unwrap()) {
            let action = if text {
                say("on its way")
            } else if let Some(i) = deletes.next() {
                Action::Delete {
                    target: keys[i.as_u64().unwrap() as usize].clone(),
                }
            } else {
                Action::React {
                    target: message_key(&theirs),
                    emoji: "👍".into(),
                }
            };
            assert!(ob.command(&room, action), "{c}");
        }
        let ev = ob.view(&room, &minutes).newcomer_eviction.unwrap();
        assert_eq!(ev.allowance as u64, c["allowance"].as_u64().unwrap(), "{c}");
        assert_eq!(ev.records, flags(c["records"].as_str().unwrap()), "{c}");
        assert_eq!(
            send_would_drop(ev.allowance, &ev.records),
            c["warn"].as_bool().unwrap(),
            "{c}"
        );
    }
}

#[test]
fn newcomer_eviction_view_tracks_allowance_records_and_delete_keys() {
    let f = Fixture::new();
    let mut held = open_room(&f, true);
    let second = f.message(&f.me, BASE - 30, RoomMessageBody::public("second".into()));
    held.stored.room_state.recent_messages.messages.push(second);
    let view = outbox().view(&held, &minutes);
    let ev = view
        .newcomer_eviction
        .as_ref()
        .expect("newcomer gets eviction info");
    assert_eq!(ev.allowance, 2);
    assert_eq!(ev.records, vec![true, true]);
    let mine_keys: Vec<String> = view
        .messages
        .iter()
        .filter(|m| m.author == view.me)
        .map(|m| m.key.clone())
        .collect();
    assert_eq!(mine_keys.len(), 2);
    // Deleting the older message (index 0) leaves the newer visible: no extra eviction.
    assert!(!delete_would_drop(
        ev.allowance,
        &ev.records,
        ev.key_indices.get(&mine_keys[0]).copied()
    ));
    // Deleting the newer message (index 1) adds a delete record that evicts the older one too.
    assert!(delete_would_drop(
        ev.allowance,
        &ev.records,
        ev.key_indices.get(&mine_keys[1]).copied()
    ));
    // Editing the older message evicts itself; editing the newer message evicts the older one.
    assert_eq!(
        edit_warning(
            ev.allowance,
            &ev.records,
            ev.key_indices.get(&mine_keys[0]).copied()
        ),
        Some(EDIT_SELF_WARNING)
    );
    assert_eq!(
        edit_warning(
            ev.allowance,
            &ev.records,
            ev.key_indices.get(&mine_keys[1]).copied()
        ),
        Some(EDIT_WARNING)
    );
    // An author's join_event counts toward their cap slot as non-visible (`false`) and must
    // not trigger eviction warnings on its own.
    let mut with_event = open_room(&f, true);
    with_event
        .stored
        .room_state
        .recent_messages
        .messages
        .insert(
            0,
            f.message(&f.me, BASE - 100, RoomMessageBody::join_event()),
        );
    let event_view = outbox().view(&with_event, &minutes);
    assert_eq!(event_view.newcomer_send_warning, None);
    let event_ev = event_view.newcomer_eviction.as_ref().unwrap();
    assert_eq!(event_ev.records, vec![false, true]);
    let only_key = event_view
        .messages
        .iter()
        .find(|m| m.author == event_view.me)
        .unwrap()
        .key
        .clone();
    assert_eq!(
        edit_warning(
            event_ev.allowance,
            &event_ev.records,
            event_ev.key_indices.get(&only_key).copied()
        ),
        None
    );
    // Full members and pruned newcomers get no newcomer_eviction.
    let member = LiveRoom::new(f.stored(f.private_state()));
    assert!(outbox().view(&member, &minutes).newcomer_eviction.is_none());
    assert!(
        outbox()
            .view(&open_room(&f, false), &minutes)
            .newcomer_eviction
            .is_none()
    );
}

/// Pin every newcomer warning variant (`react`, `unreact`, `swap`, `delete`, `edit`) against
/// what the room contract actually deletes when `contract_takes` applies the real delta.
#[test]
fn eviction_warnings_match_what_the_room_contract_actually_drops() {
    let f = Fixture::new();
    let mut room = open_room(&f, true);
    let second = f.message(&f.me, BASE - 30, RoomMessageBody::public("second".into()));
    room.stored.room_state.recent_messages.messages.push(second);

    let visible_texts = |state: &ChatRoomStateV1| -> Vec<String> {
        crate::rooms::sponsor::visible_messages(state)
            .filter(|m| m.message.author == f.me_id())
            .filter_map(|m| state.recent_messages.effective_text(m))
            .collect()
    };
    let apply = |room: &LiveRoom, action: Action| -> ChatRoomStateV1 {
        let mut ob = outbox();
        assert!(ob.command(room, action));
        let delta = next(&mut ob, room, Instant::now()).expect("delta produced");
        contract_takes(room, delta)
    };

    let view = outbox().view(&room, &minutes);
    let ev = view.newcomer_eviction.as_ref().unwrap();
    let theirs = key_of(&room, &f.owner);
    let mine_keys: Vec<String> = view
        .messages
        .iter()
        .filter(|m| m.author == view.me)
        .map(|m| m.key.clone())
        .collect();
    assert_eq!(mine_keys.len(), 2);

    // 1. Reacting at [first, second] warns and drops "first".
    assert_eq!(
        reaction_warning(ev.allowance, &ev.records, false, false),
        Some(REACT_WARNING)
    );
    let after_react = apply(
        &room,
        Action::React {
            target: theirs.clone(),
            emoji: "👍".into(),
        },
    );
    assert_eq!(visible_texts(&after_react), vec!["second".to_string()]);

    // 2. At [second, 👍] (records [true, false], allowance 2):
    //    - unreacting adds 1 record and drops "second" (UNREACT_WARNING);
    //    - swapping adds 2 records and also drops "second" (REACT_SWAP_WARNING).
    let mut reacted_room = room.clone();
    reacted_room.stored.room_state = after_react;
    let reacted_view = outbox().view(&reacted_room, &minutes);
    let reacted_ev = reacted_view.newcomer_eviction.as_ref().unwrap();
    assert_eq!(
        reaction_warning(reacted_ev.allowance, &reacted_ev.records, true, true),
        Some(UNREACT_WARNING)
    );
    let after_unreact = apply(
        &reacted_room,
        Action::React {
            target: theirs.clone(),
            emoji: "👍".into(),
        },
    );
    assert!(visible_texts(&after_unreact).is_empty());

    assert_eq!(
        reaction_warning(reacted_ev.allowance, &reacted_ev.records, true, false),
        Some(REACT_SWAP_WARNING)
    );
    let after_swap = apply(
        &reacted_room,
        Action::React {
            target: theirs.clone(),
            emoji: "🎉".into(),
        },
    );
    assert!(visible_texts(&after_swap).is_empty());

    // 3. At [👍, second] (records [false, true], allowance 2):
    //    - unreacting adds 1 record (drops only 👍, keeps "second"): None;
    //    - swapping adds 2 records (drops 👍 and "second"): REACT_SWAP_WARNING.
    let mut react_then_vis = room.clone();
    let owner_msg_id = react_then_vis.stored.room_state.recent_messages.messages[0].id();
    react_then_vis
        .stored
        .room_state
        .recent_messages
        .messages
        .truncate(1);
    react_then_vis
        .stored
        .room_state
        .recent_messages
        .messages
        .push(f.message(
            &f.me,
            BASE - 60,
            RoomMessageBody::reaction(owner_msg_id, "👍".into()),
        ));
    react_then_vis
        .stored
        .room_state
        .recent_messages
        .messages
        .push(f.message(&f.me, BASE - 30, RoomMessageBody::public("second".into())));
    react_then_vis
        .stored
        .room_state
        .recent_messages
        .rebuild_actions_state();
    let rtv_view = outbox().view(&react_then_vis, &minutes);
    let rtv_ev = rtv_view.newcomer_eviction.as_ref().unwrap();
    assert_eq!(
        reaction_warning(rtv_ev.allowance, &rtv_ev.records, true, true),
        None
    );
    let after_rtv_unreact = apply(
        &react_then_vis,
        Action::React {
            target: theirs.clone(),
            emoji: "👍".into(),
        },
    );
    assert_eq!(
        visible_texts(&after_rtv_unreact),
        vec!["second".to_string()]
    );

    assert_eq!(
        reaction_warning(rtv_ev.allowance, &rtv_ev.records, true, false),
        Some(REACT_SWAP_WARNING)
    );
    let after_rtv_swap = apply(
        &react_then_vis,
        Action::React {
            target: theirs,
            emoji: "🎉".into(),
        },
    );
    assert!(visible_texts(&after_rtv_swap).is_empty());

    // 4. Deleting older ("first") leaves "second" (no extra eviction); deleting newer ("second")
    //    evicts "first" too (delete_would_drop == true).
    assert!(!delete_would_drop(
        ev.allowance,
        &ev.records,
        ev.key_indices.get(&mine_keys[0]).copied()
    ));
    let after_del_old = apply(
        &room,
        Action::Delete {
            target: mine_keys[0].clone(),
        },
    );
    assert_eq!(visible_texts(&after_del_old), vec!["second".to_string()]);

    assert!(delete_would_drop(
        ev.allowance,
        &ev.records,
        ev.key_indices.get(&mine_keys[1]).copied()
    ));
    let after_del_new = apply(
        &room,
        Action::Delete {
            target: mine_keys[1].clone(),
        },
    );
    assert!(visible_texts(&after_del_new).is_empty());

    // 5. Editing older ("first") drops itself (EDIT_SELF_WARNING); editing newer ("second") drops
    //    "first" while keeping the edited "second" (EDIT_WARNING).
    assert_eq!(
        edit_warning(
            ev.allowance,
            &ev.records,
            ev.key_indices.get(&mine_keys[0]).copied()
        ),
        Some(EDIT_SELF_WARNING)
    );
    let after_edit_old = apply(
        &room,
        Action::Edit {
            target: mine_keys[0].clone(),
            text: "first edited".into(),
        },
    );
    assert_eq!(visible_texts(&after_edit_old), vec!["second".to_string()]);

    assert_eq!(
        edit_warning(
            ev.allowance,
            &ev.records,
            ev.key_indices.get(&mine_keys[1]).copied()
        ),
        Some(EDIT_WARNING)
    );
    let after_edit_new = apply(
        &room,
        Action::Edit {
            target: mine_keys[1].clone(),
            text: "second edited".into(),
        },
    );
    assert_eq!(
        visible_texts(&after_edit_new),
        vec!["second edited".to_string()]
    );
}

/// A newcomer is warned above the composer exactly when their next message would make the room
/// drop a message they can see: not while they hold one message under an allowance of 2, yes
/// at two. A member, and a newcomer the room pushed out, are not warned.
#[test]
fn a_newcomer_is_warned_only_before_the_send_that_would_drop_a_message() {
    let f = Fixture::new();
    let mut held = open_room(&f, true);
    let config = &held.stored.room_state.configuration.configuration;
    let allowance = config
        .public_admission
        .as_ref()
        .unwrap()
        .quota(config.max_recent_messages)
        .min(river_core::room_state::provisional::PROVISIONAL_MESSAGES_PER_AUTHOR);
    assert_eq!(allowance, 2, "the premise: a newcomer keeps two");
    let warning = |room: &LiveRoom| outbox().view(room, &minutes).newcomer_send_warning;
    // One held message: the next send drops nothing.
    assert_eq!(own_records(&held), vec![true]);
    assert_eq!(warning(&held), None);
    // Two held: the next send drops the oldest.
    held.stored
        .room_state
        .recent_messages
        .messages
        .push(f.message(&f.me, BASE - 30, RoomMessageBody::public("second".into())));
    assert_eq!(warning(&held).as_deref(), Some(SEND_WARNING));
    // Not for a member, however many messages they hold.
    let member = LiveRoom::new(f.stored(f.private_state()));
    assert_eq!(warning(&member), None);
    // A newcomer the room pushed out is told to rejoin instead.
    assert_eq!(warning(&open_room(&f, false)), None);
}

/// The record the next send evicts is the OLDEST, so an older reaction followed by a newer
/// text does not warn (the send evicts only the reaction), and a deleted message is not
/// something to lose.
#[test]
fn the_warning_names_the_record_the_room_would_evict() {
    let f = Fixture::new();
    let mut held = open_room(&f, true);
    let target = held.stored.room_state.recent_messages.messages[0].id();
    // The newcomer's records: an older reaction, then a newer text.
    let messages = &mut held.stored.room_state.recent_messages.messages;
    messages.retain(|m| m.message.author != f.me_id());
    // Pushed newest first: the order is the room's `(time, id)`, not the vector's.
    messages.push(f.message(&f.me, BASE - 40, RoomMessageBody::public("text".into())));
    messages.push(f.message(
        &f.me,
        BASE - 50,
        RoomMessageBody::reaction(target.clone(), "x".into()),
    ));
    assert_eq!(own_records(&held), vec![false, true]);
    assert_eq!(outbox().view(&held, &minutes).newcomer_send_warning, None);
    // The other way round: a text, then a newer reaction.
    let messages = &mut held.stored.room_state.recent_messages.messages;
    messages.retain(|m| m.message.author != f.me_id());
    messages.push(f.message(&f.me, BASE - 50, RoomMessageBody::public("text".into())));
    messages.push(f.message(
        &f.me,
        BASE - 40,
        RoomMessageBody::reaction(target, "x".into()),
    ));
    assert_eq!(own_records(&held), vec![true, false]);
    assert_eq!(
        outbox()
            .view(&held, &minutes)
            .newcomer_send_warning
            .as_deref(),
        Some(SEND_WARNING)
    );
}

/// A send that is on its way (the room does not hold it yet) already counts: one held message
/// plus one pending is two records, so the next send warns.
#[test]
fn a_pending_send_counts_toward_the_warning() {
    let f = Fixture::new();
    let held = open_room(&f, true);
    let mut ob = outbox();
    assert_eq!(ob.view(&held, &minutes).newcomer_send_warning, None);
    assert!(ob.command(&held, say("on its way")));
    assert_eq!(
        ob.view(&held, &minutes).newcomer_send_warning.as_deref(),
        Some(SEND_WARNING)
    );
}

/// Invite someone is dimmed exactly when the room would refuse the viewer's invitation: a
/// held newcomer and one the room pushed out, and nobody else, so a button that looks usable
/// is never refused. Whatever the room does with a banned or closed-room newcomer, the view
/// agrees with the refusal.
#[test]
fn invite_someone_is_dimmed_exactly_when_the_invitation_is_refused() {
    use crate::rooms::create::{NEWCOMER_CANNOT_INVITE, mint_invitation};
    let f = Fixture::new();
    let refused =
        |room: &LiveRoom| mint_invitation(room).err().as_deref() == Some(NEWCOMER_CANNOT_INVITE);
    let dimmed = |room: &LiveRoom| outbox().view(room, &minutes).newcomer_cannot_invite;

    let held = open_room(&f, true);
    assert!(dimmed(&held) && refused(&held), "a held newcomer");
    let pushed = open_room(&f, false);
    assert!(dimmed(&pushed) && refused(&pushed), "a pushed-out newcomer");
    let member = LiveRoom::new(f.stored(f.private_state()));
    assert!(!dimmed(&member) && !refused(&member), "a member");

    // A banned newcomer, held or pushed out.
    for entry_held in [true, false] {
        let mut room = open_room(&f, entry_held);
        room.stored.room_state.provisional.bans.push(
            river_core::room_state::provisional::AuthorizedProvisionalBan::new(
                &f.owner.verifying_key(),
                river_core::room_state::provisional::ProvisionalBan {
                    banned_by: MemberId::from(&f.owner.verifying_key()),
                    banned_at: river_core::SignedTime::new(1_700_000_000, 0).unwrap(),
                    target: f.me_id(),
                },
                &f.owner,
            ),
        );
        assert_eq!(dimmed(&room), refused(&room), "banned, held: {entry_held}");
    }
    // A room that has since closed public admission, with the newcomer still in it.
    for entry_held in [true, false] {
        let mut room = open_room(&f, entry_held);
        room.stored
            .room_state
            .configuration
            .configuration
            .public_admission = None;
        assert_eq!(dimmed(&room), refused(&room), "closed, held: {entry_held}");
    }
}

/// Word for word the web UI's `newcomer_limit::newcomer_note`, for every allowance it can say:
/// the web source holds each piece the native note is built from.
#[test]
fn the_newcomer_note_is_the_web_uis() {
    use river_core::room_state::provisional::PublicRoomPolicy;
    let web = include_str!("../../../../ui/src/components/conversation/newcomer_limit.rs");
    for piece in [
        "\"This room keeps no messages from newcomers until a member sponsors them.\"",
        "\"Newcomers keep their {} until a member sponsors them.\"",
        "\"latest message\"",
        "\"{n} latest messages\"",
    ] {
        assert!(web.contains(piece), "the web UI no longer says {piece}");
    }
    let mut config = Configuration::default();
    assert_eq!(newcomer_note(&config), None, "no open admission, no note");
    for (quota, said) in [
        (
            0,
            "This room keeps no messages from newcomers until a member sponsors them.",
        ),
        (
            1,
            "Newcomers keep their latest message until a member sponsors them.",
        ),
        (
            2,
            "Newcomers keep their 2 latest messages until a member sponsors them.",
        ),
        // One author keeps at most 2, whatever the room's quota.
        (
            9,
            "Newcomers keep their 2 latest messages until a member sponsors them.",
        ),
    ] {
        config.public_admission = Some(PublicRoomPolicy {
            listed: false,
            max_provisional: 8,
            max_provisional_messages: quota,
            max_provisional_bans: 16,
            pow: None,
        });
        assert_eq!(
            newcomer_note(&config).as_deref(),
            Some(said),
            "quota {quota}"
        );
    }
}

/// A newcomer's invitation would be signed by a key the room does not list, so the room would
/// never accept it: none is made, held or pushed out, and the reason is the web UI's words.
/// Listed (sponsored), the same person may invite.
#[test]
fn a_newcomer_gets_no_invitation_and_is_told_why() {
    use crate::rooms::create::{NEWCOMER_CANNOT_INVITE, invitation};
    let f = Fixture::new();
    for held in [true, false] {
        let room = open_room(&f, held);
        let refused = invitation(&room, "http://x/").err();
        assert_eq!(
            refused.as_deref(),
            Some(NEWCOMER_CANNOT_INVITE),
            "held: {held}"
        );
    }
    let mut sponsored = open_room(&f, true).stored;
    sponsored
        .room_state
        .members
        .members
        .push(AuthorizedMember::new(
            Member {
                owner_member_id: f.owner_id(),
                invited_by: f.owner_id(),
                member_vk: f.me.verifying_key(),
            },
            &f.owner,
        ));
    assert!(invitation(&LiveRoom::new(sponsored), "http://x/").is_ok());
}

#[test]
fn a_provisional_member_can_post_but_not_do_what_needs_a_listed_member() {
    let f = Fixture::new();
    let room = open_room(&f, true);
    assert_eq!(can_post(&room), Ok(()));
    assert_eq!(participation(&room), Err(Blocked::Newcomer));
    let view = outbox().view(&room, &minutes);
    assert!(view.send_block.is_none());
    assert!(!view.not_member);
    let m = sent(&mut outbox(), &room, say("hello from a newcomer"));
    assert_eq!(m[0].message.author, f.me_id());

    // A nickname goes out too: the room takes a newcomer's record.
    let mut ob = outbox();
    assert!(ob.command(
        &room,
        Action::SetNickname {
            nickname: "Mia2".into()
        }
    ));
    let d = next(&mut ob, &room, Instant::now()).unwrap_or_else(|| {
        panic!(
            "the nickname goes out: {:?}",
            ob.view(&room, &minutes).notices
        )
    });
    assert!(d.member_info.is_some());

    // The rest needs a listed member, and says so.
    let why = Blocked::Newcomer.reason();
    assert!(why.contains("need full membership"), "{why}");
    let peer = MemberId::from(&f.owner.verifying_key());
    assert_eq!(
        crate::rooms::dm_send::preflight(&room, peer, "hi"),
        Err(crate::rooms::dm_send::Refusal::Blocked(Blocked::Newcomer))
    );
    assert_eq!(
        crate::rooms::dm_purge::prepare(&room, peer, &[]).err(),
        Some(crate::rooms::dm_purge::Refusal::Blocked(Blocked::Newcomer))
    );
    let mut other = public_room(&f).stored;
    other.owner_vk = SigningKey::from_bytes(&[77; 32]).verifying_key();
    let elsewhere = LiveRoom::new(other);
    assert_eq!(
        crate::rooms::dm_invite::can_invite_to(&elsewhere, &room),
        Err(why.to_owned())
    );
    assert_eq!(
        crate::rooms::bans::build(&room, peer, at(BASE))
            .err()
            .as_deref(),
        Some(why)
    );
}

/// A room whose newcomer quota (4) and pool (2 authors) are full of OTHER provisional authors'
/// older messages, with `me` held as a provisional member.
fn full_open_room(f: &Fixture) -> (LiveRoom, Vec<SigningKey>) {
    use river_core::room_state::provisional::{
        AdmissionEvidence, AuthorizedProvisionalMember, ProvisionalMember,
    };
    let mut state = open_state(f, true);
    state.configuration = {
        let mut c = state.configuration.configuration.clone();
        c.public_admission.as_mut().unwrap().max_provisional = 2;
        c.public_admission
            .as_mut()
            .unwrap()
            .max_provisional_messages = 4;
        c.configuration_version += 1;
        AuthorizedConfigurationV1::new(c, &f.owner)
    };
    let others: Vec<SigningKey> = (0u8..2)
        .map(|i| SigningKey::from_bytes(&[90 + i; 32]))
        .collect();
    for (n, k) in others.iter().enumerate() {
        state
            .provisional
            .entries
            .push(AuthorizedProvisionalMember::new(
                &f.owner.verifying_key(),
                ProvisionalMember {
                    member_vk: k.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                k,
            ));
        for j in 0..2u64 {
            state.recent_messages.messages.push(f.message(
                k,
                BASE - 30 + n as u64 * 2 + j,
                RoomMessageBody::public(format!("older {n}.{j}")),
            ));
        }
    }
    (LiveRoom::new(f.stored(state)), others)
}

fn holds(room: &LiveRoom, text: &str) -> bool {
    room.stored
        .room_state
        .recent_messages
        .messages
        .iter()
        .any(|m| matches!(&m.message.content, RoomMessageBody::Public { data, .. } if data.windows(text.len()).any(|w| w == text.as_bytes())))
}

#[test]
fn a_newcomers_newest_message_is_kept_when_older_newcomers_fill_the_quota_and_pool() {
    let f = Fixture::new();
    let (room, _) = full_open_room(&f);
    let mut ob = outbox();
    assert!(ob.command(&room, say("mine")));
    let mut changed = false;
    let d = ob
        .next_update(&room, Instant::now(), &mut changed)
        .expect("goes out: the room keeps it");
    let mut after = room.clone();
    after.apply_delta(d).unwrap();
    assert!(holds(&after, "mine"));
    assert!(ob.view(&after, &minutes).notices.is_empty());
}

#[test]
fn a_later_newer_message_by_another_newcomer_can_push_a_newcomers_message_out() {
    // As in the web UI: the room keeps the newest provisional messages, with no warning.
    let f = Fixture::new();
    let (room, others) = full_open_room(&f);
    let m = sent(&mut outbox(), &room, say("mine"));
    let mut after = room.clone();
    after
        .apply_delta(ChatRoomStateV1Delta {
            recent_messages: Some(m),
            ..Default::default()
        })
        .unwrap();
    assert!(holds(&after, "mine"));
    let newer: Vec<_> = others
        .iter()
        .enumerate()
        .map(|(j, k)| {
            f.message(
                k,
                BASE + 1000 + j as u64,
                RoomMessageBody::public(format!("newer {j}")),
            )
        })
        .collect();
    // They come back with their entries, as the web UI's admission delta carries them.
    let entries = room
        .stored
        .room_state
        .provisional
        .entries
        .iter()
        .filter(|e| e.provisional.member_vk != f.me.verifying_key())
        .cloned()
        .collect();
    after
        .apply_delta(ChatRoomStateV1Delta {
            recent_messages: Some(newer),
            provisional: Some(river_core::room_state::provisional::ProvisionalDelta {
                entries,
                bans: Vec::new(),
            }),
            ..Default::default()
        })
        .unwrap();
    assert!(holds(&after, "newer 1"));
    assert!(
        !holds(&after, "mine"),
        "pushed out by newer newcomer messages"
    );
}

#[test]
fn a_pruned_open_member_is_told_to_send_a_message_before_changing_their_nickname() {
    // The room takes a newcomer's record only with a message of theirs, so a nickname waits
    // for the message that rejoins them.
    let f = Fixture::new();
    let room = open_room(&f, false);
    let mut ob = outbox();
    ob.command(
        &room,
        Action::SetNickname {
            nickname: "X".into(),
        },
    );
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "nothing sent"
    );
    let view = ob.view(&room, &minutes);
    assert!(view.send_block.is_none(), "{:?}", view.send_block);
    assert_eq!(view.nickname_block.as_deref(), Some(PRUNED));
    assert!(
        view.notices
            .iter()
            .any(|n| n.text.contains("Send a message first")),
        "{:?}",
        view.notices
    );
}

#[test]
fn a_pruned_open_member_is_told_so_and_a_plain_non_member_is_not() {
    let f = Fixture::new();
    // Nothing of theirs left in the room and no entry seen here, as the room's cleanup leaves
    // a pruned newcomer: not a link join of this device, so the rejoin wording.
    let bare = open_room(&f, false);
    assert_eq!(
        participation(&bare),
        Err(Blocked::Pruned {
            never_joined: false
        })
    );
    // The room still holds their record: they were in it.
    let mut pruned = open_room(&f, false);
    let record = pruned.stored.self_member_info.clone().unwrap();
    pruned
        .stored
        .room_state
        .member_info
        .member_info
        .push(record);
    let pruned = LiveRoom::new(pruned.stored);
    assert_eq!(
        participation(&pruned),
        Err(Blocked::Pruned {
            never_joined: false
        })
    );
    let why = Blocked::Pruned {
        never_joined: false,
    }
    .reason();
    assert!(why.contains("pushed yours out"), "{why}");
    assert!(!why.contains("not a member"), "{why}");
    assert!(!why.contains("browser"), "{why}");
    // They can post: the composer says what their next message does (the web UI's words), and
    // sends nobody to another app.
    let view = outbox().view(&pruned, &minutes);
    assert!(view.send_block.is_none(), "{:?}", view.send_block);
    let rejoin = view.rejoin.expect("the rejoin note");
    assert_eq!(
        rejoin.note,
        "The room keeps a limited number of newcomers and their recent messages, and newer \
         activity pushed yours out. Your next message rejoins after a short proof of work."
    );
    assert_eq!(rejoin.proof, None);
    assert!(view.not_member);

    // Never admitted (no stored record): the plain refusal, as before.
    let stranger = f.stored(open_state(&f, false));
    assert_eq!(
        participation(&LiveRoom::new(stranger)),
        Err(Blocked::NotMember)
    );
    // An invite-only room: the same.
    let mut closed = f.stored(public_state(&f));
    closed.room_state.members.members.clear();
    closed.self_member_info = pruned.stored.self_member_info.clone();
    assert_eq!(
        participation(&LiveRoom::new(closed)),
        Err(Blocked::NotMember)
    );
}

#[test]
fn a_newcomers_message_carries_their_entry_so_a_node_that_pruned_it_keeps_the_message() {
    let f = Fixture::new();
    let room = open_room(&f, true);
    let m = sent(&mut outbox(), &room, say("after the prune"));
    let d = delta(&room, &m);
    assert_eq!(d.provisional.as_ref().map(|p| p.entries.len()), Some(1));

    // The node's copy: the entry (and the newcomer's old message) already pruned.
    let mut node = open_room(&f, false);
    node.stored.self_member_info = None;
    assert!(node.stored.room_state.provisional.entries.is_empty());

    let mut with = node.clone();
    with.apply_delta(d.clone()).unwrap();
    assert!(holds(&with, "after the prune"));
    // Their record travels with it, so the message shows under the nickname, not an id.
    assert!(
        with.stored
            .room_state
            .member_info
            .canonical(f.me_id())
            .is_some(),
        "the nickname resolves"
    );

    let mut without = node.clone();
    without
        .apply_delta(ChatRoomStateV1Delta {
            provisional: None,
            ..d
        })
        .unwrap();
    assert!(
        !holds(&without, "after the prune"),
        "no author key without the entry"
    );

    // A listed member's message carries none.
    let member = public_room(&f);
    let m = sent(&mut outbox(), &member, say("hi"));
    assert!(delta(&member, &m).provisional.is_none());
}

// Rejoining an open room after a prune (freenet/river#1171) ---------------------------------------

/// `room` with its proof of work raised to `bits`, signed by the owner as a new configuration.
fn raise_difficulty(f: &Fixture, room: &mut LiveRoom, bits: u8) {
    room.apply_delta(ChatRoomStateV1Delta {
        configuration: Some(
            with_config(f, room.stored.room_state.clone(), |c| {
                c.public_admission
                    .as_mut()
                    .unwrap()
                    .pow
                    .as_mut()
                    .unwrap()
                    .difficulty_bits = bits;
            })
            .configuration,
        ),
        ..Default::default()
    })
    .unwrap();
}

/// `open_room(f, true)` (the room held `me`'s entry, so this app has seen it), with the pool cut
/// to 2 authors and then two other newcomers posting at `others_at`: newer than `me`'s message,
/// so the room prunes `me` (entry, message and record).
fn pruned_after_holding(f: &Fixture, others_at: u64) -> LiveRoom {
    prune_newcomer(f, open_room(f, true), others_at)
}

/// `room` (which holds `me`'s entry and message) with the pool cut to 2 authors and then two
/// other newcomers posting at `others_at`: the room's own cleanup prunes `me`.
fn prune_newcomer(f: &Fixture, mut room: LiveRoom, others_at: u64) -> LiveRoom {
    use river_core::room_state::provisional::{
        AdmissionEvidence, AuthorizedProvisionalMember, ProvisionalDelta, ProvisionalMember,
    };
    room.stored.room_state = with_config(f, room.stored.room_state.clone(), |c| {
        c.public_admission.as_mut().unwrap().max_provisional = 2;
    });
    let mut room = LiveRoom::new(room.stored);
    let others: Vec<SigningKey> = (0u8..2)
        .map(|i| SigningKey::from_bytes(&[90 + i; 32]))
        .collect();
    let entries = others
        .iter()
        .map(|k| {
            AuthorizedProvisionalMember::new(
                &f.owner.verifying_key(),
                ProvisionalMember {
                    member_vk: k.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                k,
            )
        })
        .collect();
    let messages = others
        .iter()
        .enumerate()
        .map(|(n, k)| {
            f.message(
                k,
                others_at + n as u64,
                RoomMessageBody::public(format!("newer {n}")),
            )
        })
        .collect();
    room.apply_delta(ChatRoomStateV1Delta {
        recent_messages: Some(messages),
        provisional: Some(ProvisionalDelta {
            entries,
            bans: Vec::new(),
        }),
        ..Default::default()
    })
    .unwrap();
    assert!(
        room.stored
            .room_state
            .provisional
            .entries
            .iter()
            .all(|e| e.provisional.member_vk != f.me.verifying_key()),
        "the room pruned me"
    );
    assert!(!holds(&room, "first"), "and my message");
    assert_eq!(
        participation(&room),
        Err(Blocked::Pruned {
            never_joined: false
        })
    );
    room
}

/// The next update for `room`, polling while a proof of work is solved in the background (the
/// session's tick does the same). Fails after 20 s.
fn next_solved(ob: &mut Outbox, room: &LiveRoom) -> ChatRoomStateV1Delta {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(d) = next(ob, room, Instant::now()) {
            return d;
        }
        let failed: Vec<_> = ob
            .view(room, &minutes)
            .notices
            .into_iter()
            .map(|n| n.text)
            .collect();
        assert!(failed.is_empty(), "failed instead: {failed:?}");
        assert!(Instant::now() < until, "nothing went out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `d`'s provisional entry for `me`, checked against `room`'s current policy, and that `room`
/// keeps the message `text` with it.
fn rejoins_with(
    f: &Fixture,
    room: &LiveRoom,
    d: ChatRoomStateV1Delta,
    text: &str,
) -> river_core::room_state::provisional::AuthorizedProvisionalMember {
    let entry = d
        .provisional
        .as_ref()
        .and_then(|p| {
            p.entries
                .iter()
                .find(|e| e.provisional.member_vk == f.me.verifying_key())
        })
        .cloned()
        .expect("the message carries an entry for me");
    river_core::room_state::admission::check_admission(
        &room.stored.room_state,
        &room.params(),
        &entry,
    )
    .expect("the room's current policy accepts it");
    let mut after = room.clone();
    after.apply_delta(d).unwrap();
    assert!(holds(&after, text), "the room keeps the message");
    assert_eq!(can_post(&after), Ok(()));
    assert_eq!(participation(&after), Err(Blocked::Newcomer), "held again");
    entry
}

#[test]
fn a_pruned_newcomer_rejoins_with_the_entry_the_room_held_when_it_still_passes() {
    let f = Fixture::new();
    let held = open_room(&f, true).stored.room_state.provisional.entries[0].clone();
    let room = pruned_after_holding(&f, BASE - 20);
    let view = outbox().view(&room, &minutes);
    assert!(view.send_block.is_none(), "{:?}", view.send_block);
    assert_eq!(
        view.rejoin.map(|r| r.note).as_deref(),
        Some(
            "The room keeps a limited number of newcomers and their recent messages, and newer \
             activity pushed yours out. Your next message rejoins."
        )
    );
    let mut ob = outbox();
    assert!(ob.command(&room, say("back again")));
    // No proof of work: the stored entry goes out with the message at once.
    let d = next(&mut ob, &room, Instant::now()).expect("goes out at once");
    let entry = rejoins_with(&f, &room, d, "back again");
    assert_eq!(entry, held, "the same entry, not a new proof");
}

#[test]
fn a_pruned_newcomer_whose_entry_the_raised_difficulty_refuses_solves_a_new_one() {
    let f = Fixture::new();
    let mut room = pruned_after_holding(&f, BASE - 20);
    // The owner raises the difficulty: the held entry (no work) no longer passes.
    raise_difficulty(&f, &mut room, 8);
    assert_eq!(
        outbox()
            .view(&room, &minutes)
            .rejoin
            .map(|r| r.note)
            .as_deref(),
        Some("Room security was raised. Your next message rejoins after a short proof of work.")
    );
    let held = open_room(&f, true).stored.room_state.provisional.entries[0].clone();
    assert!(
        river_core::room_state::admission::check_admission(
            &room.stored.room_state,
            &room.params(),
            &held
        )
        .is_err(),
        "the held entry is stale"
    );
    let mut ob = outbox();
    assert!(ob.command(&room, say("after the raise")));
    let d = next_solved(&mut ob, &room);
    let entry = rejoins_with(&f, &room, d, "after the raise");
    assert_ne!(entry, held, "a new proof, not the stale one");
}

#[test]
fn a_pruned_newcomer_this_app_never_saw_held_solves_a_proof_and_rejoins() {
    let f = Fixture::new();
    // The app never saw the room hold the entry (joined in the browser, pruned since).
    let room = open_room(&f, false);
    assert_eq!(
        participation(&room),
        Err(Blocked::Pruned {
            never_joined: false
        })
    );
    let mut ob = outbox();
    assert!(ob.command(&room, say("hello again")));
    let d = next_solved(&mut ob, &room);
    rejoins_with(&f, &room, d, "hello again");
}

#[test]
fn a_pruned_newcomer_is_told_the_room_is_full_and_nothing_goes_out() {
    let f = Fixture::new();
    // The other newcomers' messages are newer than anything sent now: no slot comes free.
    let room = pruned_after_holding(&f, BASE + 100_000);
    let mut ob = outbox();
    assert!(ob.command(&room, say("let me in")));
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "nothing sent"
    );
    let view = ob.view(&room, &minutes);
    let full = "This room has no free spot for a new person right now. Try again later, or ask \
                a member for an invitation.";
    assert!(
        view.notices
            .iter()
            .any(|n| n.text.contains(full) && n.retry),
        "{:?}",
        view.notices
    );
}

#[test]
fn a_rejoin_proof_shows_its_progress_and_cancel_stops_it_without_sending() {
    let f = Fixture::new();
    let mut room = pruned_after_holding(&f, BASE - 20);
    // Far more work than a test waits for.
    raise_difficulty(&f, &mut room, 30);
    let mut ob = outbox();
    assert!(ob.command(&room, say("slow one")));
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "waits for the proof"
    );
    let rejoin = ob.view(&room, &minutes).rejoin.expect("the rejoin note");
    assert!(
        matches!(rejoin.proof, Some(crate::chat::model::Proof::Working(_))),
        "solving shows progress"
    );
    assert_eq!(rejoin.waiting, vec!["slow one".to_owned()]);

    assert!(ob.command(&room, Action::CancelRejoin));
    let view = ob.view(&room, &minutes);
    assert_eq!(view.rejoin.as_ref().and_then(|r| r.proof), None);
    assert!(view.rejoin.unwrap().waiting.is_empty());
    assert!(
        view.notices
            .iter()
            .any(|n| n.text.contains(REJOIN_CANCELLED) && n.retry),
        "{:?}",
        view.notices
    );
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "nothing sent"
    );
}

#[test]
fn a_pruned_newcomer_with_a_provisional_ban_is_told_so_and_cannot_send() {
    use river_core::room_state::provisional::{
        AuthorizedProvisionalBan, ProvisionalBan, ProvisionalDelta,
    };
    let f = Fixture::new();
    let mut room = open_room(&f, false);
    room.stored.room_state = with_config(&f, room.stored.room_state.clone(), |c| {
        c.public_admission.as_mut().unwrap().max_provisional_bans = 4;
    });
    let mut room = LiveRoom::new(room.stored);
    room.apply_delta(ChatRoomStateV1Delta {
        provisional: Some(ProvisionalDelta {
            entries: Vec::new(),
            bans: vec![AuthorizedProvisionalBan::new(
                &f.owner.verifying_key(),
                ProvisionalBan {
                    banned_by: f.owner_id(),
                    banned_at: at(BASE - 10).into(),
                    target: f.me_id(),
                },
                &f.owner,
            )],
        }),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(room.stored.room_state.provisional.bans.len(), 1, "held");
    let view = outbox().view(&room, &minutes);
    assert_eq!(
        view.send_block.as_deref(),
        Some("You are banned from this room.")
    );
    assert!(view.rejoin.is_none());
    let mut ob = outbox();
    ob.command(&room, say("still here?"));
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "nothing sent"
    );
}

#[test]
fn cancel_stops_a_proof_for_a_message_built_with_an_entry_that_went_stale() {
    let f = Fixture::new();
    let built = pruned_after_holding(&f, BASE - 20);
    let mut ob = outbox();
    // Built while the stored entry still passes: it carries it.
    assert!(ob.command(&built, say("written before the raise")));
    let mut room = built.clone();
    raise_difficulty(&f, &mut room, 30);
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "waits for a new proof"
    );
    assert!(ob.solving(&room.stored.owner_vk));
    assert_eq!(
        ob.view(&room, &minutes).rejoin.unwrap().waiting,
        vec!["written before the raise".to_owned()]
    );
    assert!(ob.command(&room, Action::CancelRejoin));
    assert!(!ob.solving(&room.stored.owner_vk));
    assert!(
        ob.view(&room, &minutes)
            .notices
            .iter()
            .any(|n| n.text.contains(REJOIN_CANCELLED)),
        "the message is failed, not left to start another proof"
    );
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    assert!(!ob.solving(&room.stored.owner_vk), "no new proof started");
}

#[test]
fn a_proof_stops_when_its_room_is_left_its_message_discarded_or_river_moves_on() {
    let f = Fixture::new();
    let slow = || {
        let mut room = open_room(&f, false);
        raise_difficulty(&f, &mut room, 30);
        let mut ob = outbox();
        assert!(ob.command(&room, say("waiting")));
        assert!(next(&mut ob, &room, Instant::now()).is_none());
        assert!(ob.solving(&room.stored.owner_vk));
        (room, ob)
    };
    let (room, mut ob) = slow();
    let alive = ob.solve_threads(&room.stored.owner_vk).unwrap();
    ob.purge_room(&room.stored.owner_vk, room.contract_id());
    assert!(!ob.solving(&room.stored.owner_vk), "left");
    threads_end(&alive);

    let (room, mut ob) = slow();
    let alive = ob.solve_threads(&room.stored.owner_vk).unwrap();
    ob.keep_rooms(&HashSet::new());
    assert!(!ob.solving(&room.stored.owner_vk), "no longer shown");
    threads_end(&alive);

    let (room, mut ob) = slow();
    assert!(ob.fail_queued("River moved on."));
    assert!(!ob.solving(&room.stored.owner_vk), "nothing waits any more");

    // Retry starts it again; Cancel stops it, and Discard of the failed message does not start
    // it again.
    let entry = ob.view(&room, &minutes).notices[0].entry;
    assert!(ob.command(&room, Action::Retry { entry }));
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    assert!(ob.solving(&room.stored.owner_vk), "retried");
    assert!(ob.command(&room, Action::CancelRejoin));
    let entry = ob.view(&room, &minutes).notices[0].entry;
    assert!(ob.command(&room, Action::Discard { entry }));
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    assert!(!ob.solving(&room.stored.owner_vk));
}

/// An outbox whose clock reads `secs` (seconds since the epoch), which the test moves.
fn outbox_at(secs: &Arc<AtomicU64>) -> Outbox {
    let secs = secs.clone();
    Outbox::with_clock(Box::new(move || {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs.load(Ordering::Relaxed))
    }))
}

/// Waits until every thread of a proof of work has ended. Fails after 10 s.
fn threads_end(alive: &std::sync::atomic::AtomicUsize) {
    let until = Instant::now() + Duration::from_secs(10);
    while alive.load(Ordering::SeqCst) > 0 {
        assert!(Instant::now() < until, "the solver threads kept running");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn message_times(d: &ChatRoomStateV1Delta) -> Vec<SystemTime> {
    d.recent_messages
        .as_ref()
        .unwrap()
        .iter()
        .map(|m| SystemTime::from(m.message.time))
        .collect()
}

#[test]
fn messages_queued_behind_one_proof_go_out_in_order_stamped_when_it_is_found() {
    let f = Fixture::new();
    let mut room = open_room(&f, false);
    raise_difficulty(&f, &mut room, 10);
    let clock = Arc::new(AtomicU64::new(BASE));
    let mut ob = outbox_at(&clock);
    assert!(ob.command(&room, say("first")));
    clock.store(BASE + 5, Ordering::Relaxed);
    assert!(ob.command(&room, say("second")));
    // Found later: both are stamped then, in the order written.
    clock.store(BASE + 1000, Ordering::Relaxed);
    let d1 = next_solved(&mut ob, &room);
    let t1 = message_times(&d1);
    assert_eq!(t1.len(), 1);
    assert!(t1[0] >= at(BASE + 1000), "{t1:?}");
    rejoins_with(&f, &room, d1, "first");
    assert!(ob.answered(&mut room, Ok(())));
    let d2 = next(&mut ob, &room, Instant::now()).expect("the second follows");
    let t2 = message_times(&d2);
    assert!(
        t2[0] > t1[0],
        "the second is dated after the first: {t1:?} {t2:?}"
    );
    let mut after = room.clone();
    after.apply_delta(d2).unwrap();
    assert!(holds(&after, "first") && holds(&after, "second"));
}

#[test]
fn a_message_stamped_when_its_proof_is_found_is_kept_where_its_writing_time_is_not() {
    let f = Fixture::new();
    // Two newer newcomers hold the pool at BASE + 500. Written at BASE, the message would be
    // older than both, and the room would not keep it.
    let mut room = pruned_after_holding(&f, BASE + 500);
    room.own_entry = None;
    let clock = Arc::new(AtomicU64::new(BASE));
    let mut ob = outbox_at(&clock);
    assert!(ob.command(&room, say("late but kept")));
    clock.store(BASE + 1000, Ordering::Relaxed);
    let d = next_solved(&mut ob, &room);
    rejoins_with(&f, &room, d, "late but kept");
}

#[test]
fn cancel_fails_every_message_waiting_for_the_proof_and_ends_its_threads() {
    let f = Fixture::new();
    let built = pruned_after_holding(&f, BASE - 20);
    let mut ob = outbox();
    // Both built while the stored entry passes, so both carry it.
    assert!(ob.command(&built, say("one")));
    assert!(ob.command(&built, say("two")));
    let mut room = built.clone();
    raise_difficulty(&f, &mut room, 30);
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "waits for a proof"
    );
    let vk = room.stored.owner_vk;
    assert_eq!(
        ob.view(&room, &minutes).rejoin.unwrap().waiting,
        vec!["one".to_owned(), "two".to_owned()]
    );
    let alive = ob.solve_threads(&vk).expect("solving");
    assert!(alive.load(Ordering::SeqCst) > 0);
    assert!(ob.command(&room, Action::CancelRejoin));
    threads_end(&alive);
    let notices = ob.view(&room, &minutes).notices;
    assert_eq!(
        notices
            .iter()
            .filter(|n| n.text.contains(REJOIN_CANCELLED))
            .count(),
        2,
        "{notices:?}"
    );
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    assert!(!ob.solving(&vk), "no new proof started");
}

#[test]
fn a_proof_found_before_cancel_is_kept_so_retry_sends_at_once() {
    let f = Fixture::new();
    let room = open_room(&f, false);
    let mut ob = outbox();
    assert!(ob.command(&room, say("again")));
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "starts the proof"
    );
    let vk = room.stored.owner_vk;
    // No work is needed here: the threads end once a nonce is found.
    threads_end(&ob.solve_threads(&vk).unwrap());
    assert!(ob.command(&room, Action::CancelRejoin));
    let entry = ob.view(&room, &minutes).notices[0].entry;
    assert!(ob.command(&room, Action::Retry { entry }));
    let d = next(&mut ob, &room, Instant::now()).expect("goes out at once");
    rejoins_with(&f, &room, d, "again");
}

/// Newcomers `seeds` join `room` through the network, each with a message at `secs`.
fn push_newcomers(f: &Fixture, room: &mut LiveRoom, seeds: &[u8], secs: u64) {
    use river_core::room_state::provisional::{
        AdmissionEvidence, AuthorizedProvisionalMember, ProvisionalDelta, ProvisionalMember,
    };
    let keys: Vec<SigningKey> = seeds
        .iter()
        .map(|s| SigningKey::from_bytes(&[*s; 32]))
        .collect();
    let entries = keys
        .iter()
        .map(|k| {
            AuthorizedProvisionalMember::new(
                &f.owner.verifying_key(),
                ProvisionalMember {
                    member_vk: k.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                k,
            )
        })
        .collect();
    let messages = keys
        .iter()
        .enumerate()
        .map(|(n, k)| f.message(k, secs + n as u64, RoomMessageBody::public("newer".into())))
        .collect();
    room.apply_delta(ChatRoomStateV1Delta {
        recent_messages: Some(messages),
        provisional: Some(ProvisionalDelta {
            entries,
            bans: Vec::new(),
        }),
        ..Default::default()
    })
    .unwrap();
}

/// A room whose open admission needs `bits` and holds at most `max` newcomers, the user never
/// admitted; their message waits on a proof that `ob` is solving.
fn solving_in(
    f: &Fixture,
    bits: u8,
    max: u32,
) -> (LiveRoom, Outbox, Arc<std::sync::atomic::AtomicUsize>) {
    let mut room = open_room(f, false);
    room.stored.room_state = with_config(f, room.stored.room_state.clone(), |c| {
        let p = c.public_admission.as_mut().unwrap();
        p.max_provisional = max;
        p.max_provisional_bans = 4;
        p.pow.as_mut().unwrap().difficulty_bits = bits;
    });
    let room = LiveRoom::new(room.stored);
    let mut ob = outbox();
    assert!(ob.command(&room, say("waiting")));
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    let alive = ob.solve_threads(&room.stored.owner_vk).expect("solving");
    (room, ob, alive)
}

#[test]
fn a_nickname_queued_before_the_room_pruned_its_newcomer_fails_with_that_reason() {
    let f = Fixture::new();
    let mut room = open_room(&f, true);
    room.stored.room_state = with_config(&f, room.stored.room_state.clone(), |c| {
        c.public_admission.as_mut().unwrap().max_provisional = 1;
    });
    let mut room = LiveRoom::new(room.stored);
    assert_eq!(participation(&room), Err(Blocked::Newcomer));
    let mut ob = outbox();
    assert!(ob.command(
        &room,
        Action::SetNickname {
            nickname: "Mira".into()
        }
    ));
    push_newcomers(&f, &mut room, &[90], BASE + 500);
    assert_eq!(
        participation(&room),
        Err(Blocked::Pruned {
            never_joined: false
        })
    );
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "nothing sent"
    );
    let notices = ob.view(&room, &minutes).notices;
    assert!(
        notices[0].text.contains(
            Blocked::Pruned {
                never_joined: false
            }
            .reason()
        ),
        "{notices:?}"
    );
}

#[test]
fn a_message_written_long_before_it_rejoins_is_stamped_when_it_goes_out() {
    let f = Fixture::new();
    // Pruned, holding an entry the room still accepts.
    let mut room = pruned_after_holding(&f, BASE - 50);
    let clock = Arc::new(AtomicU64::new(BASE));
    let mut ob = outbox_at(&clock);
    assert!(ob.command(&room, say("written offline")));
    // Before it goes out, newer newcomers fill the room past its writing time.
    push_newcomers(&f, &mut room, &[92, 93], BASE + 500);
    clock.store(BASE + 1000, Ordering::Relaxed);
    let d = next(&mut ob, &room, Instant::now()).expect("goes out at once, with the held entry");
    assert!(!ob.solving(&room.stored.owner_vk));
    assert!(message_times(&d)[0] >= at(BASE + 1000));
    rejoins_with(&f, &room, d, "written offline");
}

#[test]
fn a_new_policy_or_identity_mid_proof_starts_a_new_one_and_ends_the_old() {
    let f = Fixture::new();
    let vk = f.owner.verifying_key();
    // Difficulty, then epoch.
    for change in [
        (|p: &mut river_core::room_state::provisional::PowPolicy| p.difficulty_bits += 1)
            as fn(&mut _),
        |p| p.epoch += 1,
    ] {
        let (room, mut ob, old) = solving_in(&f, 30, 4);
        let mut changed = room.clone();
        changed.stored.room_state = with_config(&f, room.stored.room_state.clone(), |c| {
            change(c.public_admission.as_mut().unwrap().pow.as_mut().unwrap())
        });
        let changed = LiveRoom::new(changed.stored);
        assert!(next(&mut ob, &changed, Instant::now()).is_none());
        let new = ob.solve_threads(&vk).expect("a new proof");
        assert!(!Arc::ptr_eq(&old, &new));
        threads_end(&old);
        assert!(new.load(Ordering::SeqCst) > 0);
    }
    // A new identity: the old message cannot go out under it, and a new one gets its own proof.
    let (room, mut ob, old) = solving_in(&f, 30, 4);
    let mut other = room.stored.clone();
    other.self_sk = Some(SigningKey::from_bytes(&[77; 32]));
    let other = LiveRoom::new(other);
    assert!(ob.command(&other, say("as someone new")));
    assert!(next(&mut ob, &other, Instant::now()).is_none());
    let new = ob.solve_threads(&vk).expect("a new proof");
    assert!(!Arc::ptr_eq(&old, &new));
    threads_end(&old);
}

#[test]
fn a_proof_under_way_ends_when_the_room_fills_bans_or_re_adds_the_user() {
    use river_core::room_state::provisional::{
        AuthorizedProvisionalBan, ProvisionalBan, ProvisionalDelta,
    };
    let f = Fixture::new();
    let vk = f.owner.verifying_key();

    // Full: river-core judges capacity only for an entry that passes, so it is the held one
    // passing again (the raise taken back) while newer newcomers hold every place.
    let held = pruned_after_holding(&f, BASE - 50);
    let mut room = held.clone();
    raise_difficulty(&f, &mut room, 30);
    let mut ob = outbox();
    assert!(ob.command(&room, say("waiting")));
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    let alive = ob.solve_threads(&vk).expect("solving");
    let mut room = held;
    push_newcomers(&f, &mut room, &[92, 93], BASE + 1000);
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    threads_end(&alive);
    assert!(!ob.solving(&vk));
    let notices = ob.view(&room, &minutes).notices;
    assert!(
        notices[0]
            .text
            .contains(crate::rooms::readmit::Refusal::RoomFull.text()),
        "{notices:?}"
    );

    // Banned.
    let (mut room, mut ob, alive) = solving_in(&f, 30, 4);
    room.apply_delta(ChatRoomStateV1Delta {
        provisional: Some(ProvisionalDelta {
            entries: Vec::new(),
            bans: vec![AuthorizedProvisionalBan::new(
                &vk,
                ProvisionalBan {
                    banned_by: f.owner_id(),
                    banned_at: at(BASE - 10).into(),
                    target: f.me_id(),
                },
                &f.owner,
            )],
        }),
        ..Default::default()
    })
    .unwrap();
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    threads_end(&alive);
    assert!(!ob.solving(&vk));
    let notices = ob.view(&room, &minutes).notices;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].text.contains("You are banned from this room."),
        "{notices:?}"
    );

    // Re-added as a member: the message goes out without a proof.
    let (mut room, mut ob, alive) = solving_in(&f, 30, 4);
    room.apply_delta(ChatRoomStateV1Delta {
        members: Some(river_core::room_state::member::MembersDelta::new(vec![
            admitted(&f),
        ])),
        // The room keeps a member while they have a message in it.
        recent_messages: Some(vec![f.message(
            &f.me,
            BASE - 5,
            RoomMessageBody::public("from another device".into()),
        )]),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(participation(&room), Ok(()));
    let d = next(&mut ob, &room, Instant::now()).expect("goes out as a member");
    assert!(d.provisional.is_none());
    threads_end(&alive);
    assert!(!ob.solving(&vk));
}

#[test]
fn one_proof_runs_at_a_time_across_rooms() {
    let f = Fixture::new();
    let g = Fixture {
        owner: SigningKey::from_bytes(&[7; 32]),
        me: f.me.clone(),
    };
    let (a, mut ob, alive) = solving_in(&f, 30, 4);
    let (b, _, other) = solving_in(&g, 30, 4);
    threads_end(&other);
    assert!(ob.command(&b, say("in the second room")));
    assert!(next(&mut ob, &b, Instant::now()).is_none());
    assert!(
        !ob.solving(&b.stored.owner_vk),
        "waits for the first room's proof"
    );
    // It says so, with Cancel (`chat::tests` renders each state), and reports nothing new
    // while it waits.
    let rejoin = ob.view(&b, &minutes).rejoin.unwrap();
    assert_eq!(rejoin.waiting, vec!["in the second room".to_owned()]);
    assert_eq!(
        rejoin.proof,
        Some(crate::chat::model::Proof::BehindAnotherRoom)
    );
    let mut changed = false;
    assert!(ob.next_update(&b, Instant::now(), &mut changed).is_none());
    assert!(
        !changed,
        "a room waiting on another's proof reports nothing new"
    );
    assert!(ob.command(&a, Action::CancelRejoin));
    threads_end(&alive);
    assert!(next(&mut ob, &b, Instant::now()).is_none());
    assert!(
        ob.solving(&b.stored.owner_vk),
        "starts once the first has ended"
    );
}

#[test]
fn a_proof_pauses_without_a_connection() {
    let f = Fixture::new();
    let (room, ob, _alive) = solving_in(&f, 30, 4);
    ob.pause_solves(true);
    std::thread::sleep(Duration::from_millis(200));
    let vk = room.stored.owner_vk;
    let tried = ob.solve_tried(&vk).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(ob.solve_tried(&vk), Some(tried), "no work while paused");
    ob.pause_solves(false);
    let until = Instant::now() + Duration::from_secs(10);
    while ob.solve_tried(&vk) == Some(tried) {
        assert!(Instant::now() < until, "resumed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_raise_after_the_entry_was_seen_is_told_as_one_once_pruned() {
    let f = Fixture::new();
    let mut room = open_room(&f, true);
    room.stored.room_state = with_config(&f, room.stored.room_state.clone(), |c| {
        c.public_admission.as_mut().unwrap().max_provisional = 2;
    });
    let mut room = LiveRoom::new(room.stored);
    raise_difficulty(&f, &mut room, 8);
    // The room drops an entry its policy no longer accepts, so the one remembered keeps the
    // difficulty it was seen at.
    assert!(room.stored.room_state.provisional.entries.is_empty());
    push_newcomers(&f, &mut room, &[90, 91], BASE + 500);
    assert_eq!(
        participation(&room),
        Err(Blocked::Pruned {
            never_joined: false
        })
    );
    let note = outbox().view(&room, &minutes).rejoin.expect("a note").note;
    assert!(note.starts_with("Room security was raised."), "{note}");
}

#[test]
fn offline_a_message_an_entry_rejoins_shows_no_proof_and_cancel_leaves_it() {
    let f = Fixture::new();
    let room = pruned_after_holding(&f, BASE - 50);
    let mut ob = outbox();
    ob.pause_solves(true);
    assert!(ob.command(&room, say("back soon")));
    let rejoin = ob.view(&room, &minutes).rejoin.expect("the note");
    assert_eq!(rejoin.proof, None, "no proof is needed");
    assert!(!ob.command(&room, Action::CancelRejoin), "nothing to stop");
    assert!(ob.view(&room, &minutes).notices.is_empty());
    ob.pause_solves(false);
    let d = next(&mut ob, &room, Instant::now()).expect("goes out once connected");
    rejoins_with(&f, &room, d, "back soon");
}

#[test]
fn offline_a_message_that_needs_a_proof_waits_for_a_connection() {
    let f = Fixture::new();
    let mut room = open_room(&f, false);
    raise_difficulty(&f, &mut room, 30);
    let mut ob = outbox();
    ob.pause_solves(true);
    assert!(ob.command(&room, say("later")));
    assert!(ob.waits_on_proof(), "reported when the connection drops");
    let rejoin = ob.view(&room, &minutes).rejoin.expect("the note");
    assert_eq!(
        rejoin.proof,
        Some(crate::chat::model::Proof::WaitingForConnection)
    );
    assert_eq!(rejoin.waiting, vec!["later".to_owned()]);
    ob.pause_solves(false);
    assert_eq!(
        ob.view(&room, &minutes).rejoin.unwrap().proof,
        Some(crate::chat::model::Proof::Starting)
    );
}

#[test]
fn a_refused_rejoin_retried_after_a_raise_waits_for_a_proof_and_cancel_stops_it() {
    let f = Fixture::new();
    let mut room = pruned_after_holding(&f, BASE - 50);
    let mut ob = outbox();
    assert!(ob.command(&room, say("bounced")));
    let d = next(&mut ob, &room, Instant::now()).expect("goes out with the held entry");
    assert!(d.provisional.is_some());
    assert!(ob.answered(&mut room, Err("the room refused it".into())));
    // The room now asks for more, and River is offline when the user tries again.
    raise_difficulty(&f, &mut room, 30);
    ob.pause_solves(true);
    let entry = ob.view(&room, &minutes).notices[0].entry;
    assert!(ob.command(&room, Action::Retry { entry }));
    let rejoin = ob.view(&room, &minutes).rejoin.expect("the note");
    assert_eq!(
        rejoin.proof,
        Some(crate::chat::model::Proof::WaitingForConnection)
    );
    assert_eq!(rejoin.waiting, vec!["bounced".to_owned()]);
    assert!(ob.command(&room, Action::CancelRejoin));
    let notices = ob.view(&room, &minutes).notices;
    assert!(notices[0].text.contains(REJOIN_CANCELLED), "{notices:?}");
    ob.pause_solves(false);
    assert!(next(&mut ob, &room, Instant::now()).is_none());
    assert!(
        !ob.solving(&room.stored.owner_vk),
        "cancelled stays cancelled"
    );
}

/// "Anyone can join" from the room details: opening signs the web UI's default policy into the
/// owner's next configuration (the contract takes it), opening again keeps the policy and its
/// epoch, and closing takes it out.
#[test]
fn the_owner_opens_a_public_room_to_anyone_and_closes_it() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let held = room.stored.room_state.configuration.configuration.clone();
    assert!(held.public_admission.is_none());
    let mut outbox = outbox();
    let admission = |on| Action::SetRoomDetails {
        edit: ConfigEdit {
            admission: Some(on),
            ..ConfigEdit::default()
        },
    };
    assert!(outbox.command(&room, admission(true)));
    let delta = next(&mut outbox, &room, Instant::now()).expect("an update goes out");
    let config = the_config(&delta);
    let c = &config.configuration;
    assert_eq!(c.configuration_version, held.configuration_version + 1);
    let policy = c.public_admission.as_ref().expect("a policy");
    assert_eq!(
        policy.max_provisional,
        crate::rooms::open_admission::DEFAULT_MAX_PROVISIONAL
    );
    assert_eq!(
        policy.pow.as_ref().map(|p| p.difficulty_bits),
        Some(crate::rooms::open_admission::DEFAULT_DIFFICULTY_BITS)
    );
    assert!(c.max_user_bans >= crate::rooms::open_admission::MIN_USER_BANS_WHEN_OPEN);
    // Nothing else moved.
    assert_eq!(c.display, held.display);
    assert_eq!(c.max_members, held.max_members);
    let state = through_the_contract(&room, &delta);
    assert_eq!(state.configuration, config);
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.view(&room, &minutes).details.open);

    // Opening an open room again keeps its policy (the epoch of proofs in progress).
    let before = room
        .stored
        .room_state
        .configuration
        .configuration
        .public_admission
        .clone();
    // It is already open, so nothing is signed (the web UI's `held_after_edit`): a version bump
    // with no change could win the tie against a real change from another device.
    let version = room
        .stored
        .room_state
        .configuration
        .configuration
        .configuration_version;
    assert!(outbox.command(&room, admission(true)));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert!(outbox.view(&room, &minutes).details.pending.is_none());
    assert!(outbox.is_empty());
    let held = &room.stored.room_state.configuration.configuration;
    assert_eq!(held.configuration_version, version);
    assert_eq!(held.public_admission, before);

    // Closing.
    assert!(outbox.command(&room, admission(false)));
    let delta = next(&mut outbox, &room, Instant::now()).expect("an update goes out");
    let config = the_config(&delta);
    assert!(config.configuration.public_admission.is_none());
    through_the_contract(&room, &delta);
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(!outbox.view(&room, &minutes).details.open);
}

/// A private room is never opened from here, even by a queued change; it can always be closed.
#[test]
fn a_private_room_is_not_opened() {
    let f = Fixture::new();
    let room = owner_private(&f);
    let mut outbox = outbox();
    outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                admission: Some(true),
                ..ConfigEdit::default()
            },
        },
    );
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    let view = outbox.view(&room, &minutes);
    assert!(
        view.details
            .pending
            .as_ref()
            .and_then(|p| p.failed.as_deref())
            .is_some_and(|w| w.ends_with(crate::rooms::open_admission::ONLY_PUBLIC)),
        "{:?}",
        view.details.pending
    );
}

fn admission(on: bool) -> Action {
    Action::SetRoomDetails {
        edit: ConfigEdit {
            admission: Some(on),
            ..ConfigEdit::default()
        },
    }
}

/// A change to the details that changes nothing is not signed, whichever field it names.
#[test]
fn a_change_to_the_details_that_changes_nothing_is_not_signed() {
    let f = Fixture::new();
    let room = owner_public(&f);
    let mut outbox = outbox();
    assert_eq!(room.name(), "Town");
    outbox.command(&room, rename("Town"));
    outbox.command(&room, admission(false));
    assert!(next(&mut outbox, &room, Instant::now()).is_none());
    assert!(outbox.is_empty());
    assert!(outbox.view(&room, &minutes).details.pending.is_none());
}

/// An open sent while the owner's other device opened the room too, and outranked by it: the
/// room is open as asked, so it is done, not "replaced" (the web UI's
/// `settle_admission_refusal`). A Retry would only sign a needless version over theirs.
#[test]
fn an_open_outranked_by_the_same_open_from_another_device_is_done() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, admission(true)));
    let mine = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    let version = mine.configuration.configuration_version;
    let theirs = other_device(&f, &room, version + 1, |c| {
        crate::rooms::open_admission::apply_admission(c, true)
    });
    room.apply_delta(theirs).unwrap();
    assert!(outbox.reconcile(&mut room));
    assert!(outbox.view(&room, &minutes).details.pending.is_none());
    assert!(outbox.view(&room, &minutes).details.open);
    // The node's answer finds nothing left to settle.
    assert!(!outbox.answered(&mut room, Ok(())));
    assert!(outbox.is_empty());

    // Closed elsewhere while a close of ours is refused: done as well.
    assert!(outbox.command(&room, admission(false)));
    let mine = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    let version = mine.configuration.configuration_version;
    let theirs = other_device(&f, &room, version + 1, |c| {
        crate::rooms::open_admission::apply_admission(c, false)
    });
    room.apply_delta(theirs).unwrap();
    // The node refuses ours because the room moved past it (its words are the contract's; what
    // settles it is that the room holds a later configuration, the web UI's CHANGED_ELSEWHERE).
    assert!(config_outdated(&room, &mine));
    assert!(outbox.answered(&mut room, Err("a newer configuration is held".into())));
    assert!(outbox.is_empty());
    assert!(!outbox.view(&room, &minutes).details.open);
}

/// A refusal for any other reason stands even when the room happens to show what was asked:
/// only a room that changed elsewhere settles an open or close.
#[test]
fn an_open_refused_for_another_reason_fails_even_if_the_room_matches() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, admission(true)));
    let mine = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    // The room shows a policy without having moved past ours (not another device's change).
    room.stored
        .room_state
        .configuration
        .configuration
        .public_admission = Some(crate::rooms::open_admission::default_policy(100, 7));
    assert!(!config_outdated(&room, &mine));
    assert!(outbox.answered(&mut room, Err("too large".into())));
    let pending = outbox.view(&room, &minutes).details.pending.expect("kept");
    assert!(
        pending
            .failed
            .as_deref()
            .is_some_and(|w| w.contains("too large"))
    );
}

/// A refused open, retried once the room is open (another device), is built into nothing to
/// sign: it goes, rather than staying as a row with nothing to send.
#[test]
fn a_retry_that_finds_the_room_as_asked_is_done() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, admission(true)));
    next(&mut outbox, &room, Instant::now()).unwrap();
    assert!(outbox.answered(&mut room, Err("no".into())));
    let entry = outbox.view(&room, &minutes).details.pending.unwrap().entry;
    let version = room
        .stored
        .room_state
        .configuration
        .configuration
        .configuration_version;
    let theirs = other_device(&f, &room, version + 5, |c| {
        crate::rooms::open_admission::apply_admission(c, true)
    });
    room.apply_delta(theirs).unwrap();
    // Retried while disconnected: nothing goes out to drop it later.
    assert!(outbox.command(&room, Action::Retry { entry }));
    assert!(outbox.is_empty());
    assert!(outbox.view(&room, &minutes).details.pending.is_none());
}

/// Without the room's secret, a change that seals nothing (a limit, removing a policy) goes out;
/// a name or description, which would be sealed, is still refused.
#[test]
fn without_the_secret_only_a_change_that_seals_nothing_goes() {
    let f = Fixture::new();
    let no_secret = || {
        let mut stored = f.stored(f.private_state());
        stored.self_sk = Some(f.owner.clone());
        LiveRoom::new(stored)
    };
    for (edit, goes) in [
        (
            ConfigEdit {
                max_members: Some(37),
                ..ConfigEdit::default()
            },
            true,
        ),
        (
            ConfigEdit {
                name: Some("Hidden".into()),
                ..ConfigEdit::default()
            },
            false,
        ),
        (
            ConfigEdit {
                description: Some("About".into()),
                ..ConfigEdit::default()
            },
            false,
        ),
    ] {
        let room = no_secret();
        assert!(room.current_secret().is_none());
        let mut outbox = outbox();
        outbox.command(&room, Action::SetRoomDetails { edit: edit.clone() });
        let out = next(&mut outbox, &room, Instant::now());
        assert_eq!(out.is_some(), goes, "{edit:?}");
        if let Some(delta) = out {
            assert_eq!(the_config(&delta).configuration.max_members, 37);
            through_the_contract(&room, &delta);
        } else {
            let pending = outbox
                .view(&room, &minutes)
                .details
                .pending
                .expect("refused");
            assert!(pending.failed.is_some(), "{edit:?}");
        }
    }
}

/// An open refused while the room is still closed fails as any refusal does: the room is not as
/// asked, so it is not counted as done.
#[test]
fn an_open_refused_while_the_room_stays_closed_fails() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, admission(true)));
    next(&mut outbox, &room, Instant::now()).unwrap();
    assert!(outbox.answered(&mut room, Err("no".into())));
    let pending = outbox.view(&room, &minutes).details.pending.expect("kept");
    assert!(pending.failed.is_some());
}

/// A private room with an open-admission policy (River ignores it there) shows it as unused,
/// and the owner can remove it, with or without the room's secret: removing it seals nothing.
#[test]
fn a_private_rooms_unused_policy_is_removed() {
    let f = Fixture::new();
    for with_secret in [true, false] {
        let mut room = if with_secret {
            owner_private(&f)
        } else {
            let mut stored = f.stored(f.private_state());
            stored.self_sk = Some(f.owner.clone());
            LiveRoom::new(stored)
        };
        assert_eq!(room.current_secret().is_some(), with_secret);
        let version = room
            .stored
            .room_state
            .configuration
            .configuration
            .configuration_version;
        let policy = other_device(&f, &room, version + 1, |c| {
            c.public_admission = Some(crate::rooms::open_admission::default_policy(100, 7));
        });
        room.apply_delta(policy).unwrap();
        let mut outbox = outbox();
        let view = outbox.view(&room, &minutes);
        assert!(
            view.details.open && view.details.open_unused,
            "{with_secret}"
        );
        assert!(outbox.command(&room, admission(false)));
        let delta = next(&mut outbox, &room, Instant::now());
        let delta = delta.unwrap_or_else(|| {
            panic!(
                "{with_secret}: {:?}",
                outbox.view(&room, &minutes).details.pending
            )
        });
        let config = the_config(&delta);
        assert!(config.configuration.public_admission.is_none());
        assert_eq!(
            config.configuration.display,
            room.stored.room_state.configuration.configuration.display,
            "the sealed name is kept as it is"
        );
        through_the_contract(&room, &delta);
        assert!(outbox.answered(&mut room, Ok(())));
        let view = outbox.view(&room, &minutes);
        assert!(!view.details.open && !view.details.open_unused);
        assert!(view.details.pending.is_none());
    }
}

/// The gate for a change that seals nothing lets only the missing secret through. No other
/// refusal is reachable for the owner's own details change through the outbox (an owner is
/// never banned, pruned or a newcomer, and losing the key fails it as another identity first),
/// so the mapping is pinned here, and the arm is pinned to use it.
#[test]
fn only_the_missing_secret_is_let_through_for_a_change_that_seals_nothing() {
    assert_eq!(seal_free_gate(Ok(())), Ok(()));
    assert_eq!(seal_free_gate(Err(Blocked::NoSecret)), Ok(()));
    for b in [
        Blocked::NoKey,
        Blocked::Banned,
        Blocked::NotMember,
        Blocked::Pruned {
            never_joined: false,
        },
        Blocked::Newcomer,
    ] {
        assert_eq!(seal_free_gate(Err(b)), Err(b));
    }
    let src = include_str!("outbox.rs");
    let arm = src
        .split("else if entry.config.is_some() && seals_nothing(entry) {")
        .nth(1)
        .expect("the arm for a change that seals nothing");
    let body = &arm[..arm.find("} else {").unwrap()];
    assert!(
        body.contains("seal_free_gate(can_post(room))"),
        "the arm must go through seal_free_gate: {body}"
    );
}

/// An entry found to need nothing signed is dropped at the top of `next_update`, even while the
/// room owes an answer and nothing else of it can go out.
#[test]
fn nothing_to_sign_is_dropped_while_an_answer_is_owed() {
    let f = Fixture::new();
    let room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, admission(true)));
    next(&mut outbox, &room, Instant::now()).expect("in flight, its answer owed");
    assert!(outbox.command(&room, rename("Later")));
    let later = outbox.entries.last_mut().unwrap();
    assert_eq!(later.status, Status::Queued);
    later.status = Status::Failed(NOTHING_TO_SIGN.into());
    let mut changed = false;
    assert!(
        outbox
            .next_update(&room, Instant::now(), &mut changed)
            .is_none()
    );
    assert!(changed);
    assert_eq!(outbox.entries.len(), 1, "only the open in flight is left");
    assert!(!nothing_to_sign(&outbox.entries[0]));
}

/// A room joined from its link (`create::link_join`, the web UI's join from the room viewer) is
/// a newcomer the room does not hold yet: its first message solves the proof of work and goes
/// with the entry and the join's record in one delta, as the web UI's `build_submission` does.
#[test]
fn a_room_joined_from_its_link_is_joined_by_its_first_message() {
    let f = Fixture::new();
    let owner = f.owner.verifying_key();
    let plan = crate::rooms::create::link_join(
        owner,
        f.me.clone(),
        "Mia",
        &open_state(&f, false),
        crate::rooms::create::contract_key(&owner),
        SystemTime::now(),
    )
    .expect("an open room is joined");
    assert!(plan.delta.is_none(), "nothing is sent before a message");
    let mut room = LiveRoom::new(crate::rooms::work::stored(&plan.room));
    // A difficulty the proof has to work for, so the room contract checks a real one.
    raise_difficulty(&f, &mut room, 8);
    let mut ob = outbox();
    mark_link_joined(&mut ob, &mut room);
    assert_eq!(
        participation(&room),
        Err(Blocked::Pruned { never_joined: true })
    );
    assert_eq!(can_post(&room), Ok(()));
    assert!(ob.command(&room, say("hello")));
    let d = next_solved(&mut ob, &room);
    let record = plan.room.self_member_info.clone().unwrap();
    assert_eq!(
        d.member_info.as_deref(),
        Some(&[record.clone()][..]),
        "the join's record goes with the first message"
    );
    // The room contract's own apply and verify take it: entry, record and message.
    let after = through_the_contract(&room, &d);
    let me = MemberId::from(&f.me.verifying_key());
    assert_eq!(after.member_info.canonical(me), Some(&record));
    assert!(
        after
            .provisional
            .entries
            .iter()
            .any(|e| e.provisional.member_vk == f.me.verifying_key())
    );
    rejoins_with(&f, &room, d, "hello");
}

/// Record `room` as joined from its link by this device, as `Work` does when the join ends, and
/// let the outbox read the record into the room.
fn mark_link_joined(ob: &mut Outbox, room: &mut LiveRoom) {
    ob.work.link_pending.insert(room.stored.owner_vk);
    ob.reconcile(room);
}

/// A room joined from its link (`create::link_join`), before the room holds anything of the
/// user's, as this device stored it.
fn link_joined(f: &Fixture) -> LiveRoom {
    let owner = f.owner.verifying_key();
    let plan = crate::rooms::create::link_join(
        owner,
        f.me.clone(),
        "Mia",
        &open_state(f, false),
        crate::rooms::create::contract_key(&owner),
        SystemTime::now(),
    )
    .unwrap();
    LiveRoom::new(crate::rooms::work::stored(&plan.room))
}

/// What the composer of `room` says about the first message: its note and whether it is a first
/// join. `None` when it says nothing.
fn first_note(ob: &mut Outbox, room: &LiveRoom) -> Option<(String, bool)> {
    ob.view(room, &minutes).rejoin.map(|r| (r.note, r.first))
}

fn first_message_joins() -> Option<(String, bool)> {
    Some((crate::rooms::readmit::FIRST_MESSAGE_JOINS.to_owned(), true))
}

/// An outbox as a new run of the app makes it, reading this device's records from `dir`.
fn outbox_in(dir: &std::path::Path) -> Outbox {
    let mut ob = outbox();
    ob.work.link_pending.open(Some(dir));
    ob
}

/// Until the room takes the first message, a room joined from its link says what the web UI's
/// composer says to a visitor, never that newer activity pushed the user out. The record is this
/// device's, kept on disk, so it holds with a proof found and in flight, after that send fails,
/// and in a new run; it is cleared once the room holds the user's entry.
#[test]
fn a_room_joined_from_its_link_says_the_first_message_joins() {
    let dir = std::env::temp_dir().join(format!("link-first-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let f = Fixture::new();
    let mut room = link_joined(&f);
    let mut ob = outbox_in(&dir);
    // Not recorded as a link join: the rejoin wording, as for a pruned newcomer.
    assert_eq!(
        first_note(&mut ob, &room).map(|(_, first)| first),
        Some(false)
    );
    mark_link_joined(&mut ob, &mut room);
    assert_eq!(first_note(&mut ob, &room), first_message_joins());
    let view = ob.view(&room, &minutes);
    assert_eq!(view.send_block, None);
    assert_eq!(
        Blocked::Pruned { never_joined: true }.reason(),
        "You haven't joined this room yet. Your first message joins you; direct messages, \
         invitations and bans need full membership."
    );
    assert!(ob.command(&room, say("hello")));
    // The proof is found and held: the message goes out with it, and the room has not taken it.
    let d = next_solved(&mut ob, &room);
    assert!(d.provisional.is_some());
    assert!(matches!(
        crate::rooms::readmit::decide(
            &room,
            ob.stored_entry(&room).as_ref().map(|(e, _)| e),
            SystemTime::now()
        ),
        Readmit::Attach(_)
    ));
    assert_eq!(
        first_note(&mut ob, &room),
        first_message_joins(),
        "in flight"
    );
    assert!(ob.answered(&mut room, Err("no".into())));
    assert_eq!(
        first_note(&mut ob, &room),
        first_message_joins(),
        "after a failed send"
    );
    // A new run: a fresh copy of the stored room, the record read back from disk.
    let mut again = LiveRoom::new(room.stored.clone());
    let mut ob2 = outbox_in(&dir);
    ob2.reconcile(&mut again);
    assert_eq!(
        first_note(&mut ob2, &again),
        first_message_joins(),
        "after a restart"
    );
    // Once the room takes the message it is a newcomer, nothing is said, and the record is gone.
    room.apply_delta(d).unwrap();
    assert_eq!(participation(&room), Err(Blocked::Newcomer));
    ob.reconcile(&mut room);
    assert!(!ob.work.link_pending.contains(&room.stored.owner_vk));
    assert!(!room.joined_by_link);
    assert_eq!(first_note(&mut ob, &room), None);
    assert!(
        !outbox_in(&dir)
            .work
            .link_pending
            .contains(&room.stored.owner_vk),
        "on disk too"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Cancelling the proof of a first message leaves it a first message, and says it in its words.
#[test]
fn a_cancelled_first_message_is_still_a_first_join() {
    let f = Fixture::new();
    let mut room = link_joined(&f);
    raise_difficulty(&f, &mut room, 30);
    let mut ob = outbox();
    mark_link_joined(&mut ob, &mut room);
    assert_eq!(
        participation(&room),
        Err(Blocked::Pruned { never_joined: true })
    );
    assert!(ob.command(&room, say("hello")));
    assert!(
        next(&mut ob, &room, Instant::now()).is_none(),
        "waits for a proof"
    );
    assert!(ob.solving(&room.stored.owner_vk));
    let rejoin = ob.view(&room, &minutes).rejoin.unwrap();
    assert!(rejoin.first);
    assert_eq!(rejoin.waiting, vec!["hello".to_owned()]);
    assert!(ob.command(&room, Action::CancelRejoin));
    assert!(!ob.solving(&room.stored.owner_vk));
    let notices = ob.view(&room, &minutes).notices;
    assert!(
        notices.iter().any(|n| n.text.contains(JOIN_CANCELLED)),
        "{notices:?}"
    );
    assert!(
        !notices.iter().any(|n| n.text.contains("rejoins")),
        "{notices:?}"
    );
    assert_eq!(first_note(&mut ob, &room), first_message_joins());
}

/// A link joiner whose room stopped admitting before the first message is told how to get in.
#[test]
fn a_link_join_whose_room_closed_says_so() {
    let f = Fixture::new();
    let mut room = link_joined(&f);
    let mut ob = outbox();
    mark_link_joined(&mut ob, &mut room);
    let closed = with_config(&f, room.stored.room_state.clone(), |c| {
        c.public_admission = None;
    });
    room.apply_delta(ChatRoomStateV1Delta {
        configuration: Some(closed.configuration),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(participation(&room), Err(Blocked::LinkClosed));
    let view = ob.view(&room, &minutes);
    let why = view.send_block.clone().expect("blocked");
    assert!(
        why.contains("stopped letting people join from its link"),
        "{why}"
    );
    assert!(
        why.contains("leave this room, then use the invitation"),
        "{why}"
    );
    assert!(view.not_member);
    // Without the record, the plain refusal, which also says how to use an invitation here.
    room.joined_by_link = false;
    assert_eq!(participation(&room), Err(Blocked::NotMember));
    assert_eq!(
        Blocked::NotMember.reason(),
        "You're not a member of this room. To join again, ask a member for an invitation, \
         leave this room, then use the invitation."
    );
}

/// The record is the device's, not the room's: a room that is gone from a complete read of the
/// stored list (left from another device or the web UI) loses it, in memory and on disk.
#[test]
fn a_room_gone_from_the_stored_list_loses_its_link_record() {
    let dir = std::env::temp_dir().join(format!("link-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let f = Fixture::new();
    let mut room = link_joined(&f);
    let mut ob = outbox_in(&dir);
    mark_link_joined(&mut ob, &mut room);
    let owner = room.stored.owner_vk;
    ob.keep_rooms(&HashSet::from([owner]));
    assert!(ob.work.link_pending.contains(&owner), "still shown");
    ob.keep_rooms(&HashSet::new());
    assert!(!ob.work.link_pending.contains(&owner));
    assert!(
        !outbox_in(&dir).work.link_pending.contains(&owner),
        "on disk"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An invitation makes the user a member: the record of a first-message join is cleared.
#[test]
fn an_invitation_clears_the_link_record() {
    let f = Fixture::new();
    let mut room = link_joined(&f);
    let mut ob = outbox();
    mark_link_joined(&mut ob, &mut room);
    assert!(room.joined_by_link);
    room.stored.self_authorized_member = Some(admitted(&f));
    ob.reconcile(&mut room);
    assert!(!ob.work.link_pending.contains(&room.stored.owner_vk));
    assert!(!room.joined_by_link);
}

/// Leaving a room clears its record, so a later pruned state is not worded as a first join.
#[test]
fn leaving_a_room_clears_its_link_record() {
    let dir = std::env::temp_dir().join(format!("link-left-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let f = Fixture::new();
    let mut room = link_joined(&f);
    let mut ob = outbox_in(&dir);
    mark_link_joined(&mut ob, &mut room);
    ob.purge_room(&room.stored.owner_vk, room.contract_id());
    assert!(!ob.work.link_pending.contains(&room.stored.owner_vk));
    assert!(
        !outbox_in(&dir)
            .work
            .link_pending
            .contains(&room.stored.owner_vk),
        "on disk too"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The sequence behind the marker: joined from the link, the first message accepted (the record
/// cleared), then the room's own cleanup prunes the entry, record and message. In a new run the
/// room is a newcomer it pushed out, with the rejoin wording, not a first join.
#[test]
fn a_link_joined_room_that_took_the_first_message_and_then_pruned_it_is_not_a_first_join() {
    let dir = std::env::temp_dir().join(format!("link-pruned-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let f = Fixture::new();
    let mut room = link_joined(&f);
    let mut ob = outbox_in(&dir);
    mark_link_joined(&mut ob, &mut room);
    assert!(ob.command(&room, say("first")));
    let d = next_solved(&mut ob, &room);
    room.apply_delta(d).unwrap();
    ob.reconcile(&mut room);
    assert!(!room.joined_by_link, "the room holds the entry");
    let room = prune_newcomer(&f, room, BASE + 1000);
    assert_eq!(
        participation(&room),
        Err(Blocked::Pruned {
            never_joined: false
        })
    );
    // A new run, reading the record from the same directory.
    let mut again = LiveRoom::new(room.stored.clone());
    let mut ob2 = outbox_in(&dir);
    ob2.reconcile(&mut again);
    assert_eq!(
        participation(&again),
        Err(Blocked::Pruned {
            never_joined: false
        })
    );
    let (note, first) = first_note(&mut ob2, &again).unwrap();
    assert!(!first && note.contains("pushed yours out"), "{note}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A newcomer the room really pruned (its own cleanup dropped their entry, record and message)
/// gets the rejoin wording, in this run and in a new one, where nothing of theirs is left in the
/// room: only this device's record of a link join gives the first-message wording.
#[test]
fn a_really_pruned_newcomer_is_told_newer_activity_pushed_them_out_after_a_restart() {
    let f = Fixture::new();
    let room = pruned_after_holding(&f, BASE - 20);
    let me = MemberId::from(&f.me.verifying_key());
    let state = &room.stored.room_state;
    assert!(
        state.member_info.canonical(me).is_none(),
        "the cleanup dropped the record"
    );
    assert!(
        !state
            .recent_messages
            .messages
            .iter()
            .any(|m| m.message.author == me)
    );
    for (copy, run) in [
        (room.clone(), "this run"),
        (LiveRoom::new(room.stored.clone()), "a new run"),
    ] {
        let mut ob = outbox();
        let mut copy = copy;
        ob.reconcile(&mut copy);
        assert_eq!(
            participation(&copy),
            Err(Blocked::Pruned {
                never_joined: false
            }),
            "{run}"
        );
        let (note, first) = first_note(&mut ob, &copy).unwrap();
        assert!(!first, "{run}");
        assert!(note.contains("pushed yours out"), "{run}: {note}");
    }
}

/// A public room whose owner has a message dated `ahead` seconds after the outbox's clock
/// starts, and that message's key.
fn room_with_future_message(f: &Fixture, ahead: u64) -> (LiveRoom, String) {
    let mut state = public_state(f);
    let future = f.message(
        &f.owner,
        BASE + ahead,
        RoomMessageBody::public("from a fast clock".into()),
    );
    let key = message_key(&future.id());
    state.recent_messages.messages.push(future);
    (LiveRoom::new(f.stored(state)), key)
}

/// freenet/river#1253: a reply to a message dated ahead of this clock is stamped after it, so
/// the room's `(time, id)` order puts it below what it answers. The same for a reaction.
#[test]
fn a_reply_to_a_future_dated_message_is_stamped_after_it() {
    let f = Fixture::new();
    let (room, target) = room_with_future_message(&f, 15);
    let future_time = at(BASE + 15);
    let mut outbox = outbox();
    let messages = sent(
        &mut outbox,
        &room,
        Action::Send {
            text: "answering".into(),
            reply_to: Some(target),
        },
    );
    let reply_time: SystemTime = messages[0].message.time.into();
    assert_eq!(reply_time, future_time + Duration::from_millis(1));

    let mut ordered = room.stored.room_state.recent_messages.messages.clone();
    ordered.push(messages[0].clone());
    ordered.sort_by_key(|m| m.order_key());
    assert_eq!(
        ordered.last().unwrap().id(),
        messages[0].id(),
        "the reply sorts last"
    );
}

/// A message beyond `SEND_FUTURE_CAP` is ignored so it cannot drag later sends into the future.
#[test]
fn a_message_far_ahead_is_ignored_and_stamped_by_the_clock() {
    let f = Fixture::new();
    let (room, target) = room_with_future_message(&f, 3600);
    let mut outbox = outbox();
    let messages = sent(
        &mut outbox,
        &room,
        Action::Send {
            text: "answering".into(),
            reply_to: Some(target),
        },
    );
    let t: SystemTime = messages[0].message.time.into();
    assert!(
        t >= at(BASE) && t < at(BASE + 10),
        "stamped by this clock, not pulled to the future outlier: {t:?}"
    );
}

/// A far-future queued outbox entry beyond `SEND_FUTURE_CAP` (e.g. after a backward clock
/// correction) is ignored by `send_stamp` so it neither pulls later sends ahead nor masks a
/// valid near-future room message.
#[test]
fn a_far_future_queued_entry_is_ignored_in_favor_of_near_future_room_message() {
    let f = Fixture::new();
    let (room, _) = room_with_future_message(&f, 10);
    let clock = Arc::new(AtomicU64::new(BASE + 3600));
    let mut ob = outbox_at(&clock);
    // Queue an entry while our clock is 1h fast.
    assert!(ob.command(&room, say("queued while clock was fast")));
    // Clock corrects back to BASE; next send should follow the +10s room message, not the +1h queued entry.
    clock.store(BASE, Ordering::Relaxed);
    assert!(ob.command(&room, say("after clock correction")));
    let _first = next(&mut ob, &room, Instant::now()).expect("first delta");
    assert!(ob.answered(&mut room.clone(), Ok(())));
    let second = next(&mut ob, &room, Instant::now()).expect("second delta");
    let times = message_times(&second);
    assert_eq!(times, vec![at(BASE + 10) + Duration::from_millis(1)]);
}

/// Behind nobody: a message in a room with nothing ahead is stamped by the clock.
#[test]
fn an_ordinary_send_is_stamped_by_the_clock() {
    let f = Fixture::new();
    let room = public_room(&f);
    let mut outbox = outbox();
    let messages = sent(&mut outbox, &room, say("hello"));
    let t: SystemTime = messages[0].message.time.into();
    assert!(t >= at(BASE) && t < at(BASE + 60), "{t:?}");
}

/// freenet/river#1253: with this clock behind the room, two sends queued before the first lands
/// do not tie: the second is stamped after the first, which the room does not hold yet.
#[test]
fn back_to_back_sends_against_one_state_are_stamped_in_order() {
    let f = Fixture::new();
    let (room, _) = room_with_future_message(&f, 15);
    let mut outbox = outbox();
    assert!(outbox.command(&room, say("first")));
    assert!(outbox.command(&room, say("second")));
    let times: Vec<_> = outbox
        .entries
        .iter()
        .flat_map(|e| e.messages.iter().map(|m| m.message.time))
        .collect();
    assert_eq!(times.len(), 2);
    assert!(
        times[1] > times[0],
        "the second send ties or precedes the first: {times:?}"
    );
}

/// Toggling `listed` updates an open public room, refuses closed/private rooms, and settles
/// when another device already made the room match the requested `listed` state.
#[test]
fn listed_edit_requires_open_public_room_and_settles_elsewhere() {
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    let list_cmd = |on: bool| Action::SetRoomDetails {
        edit: ConfigEdit {
            listed: Some(on),
            ..ConfigEdit::default()
        },
    };
    // Closed room refuses listed=true.
    assert!(outbox.command(&room, list_cmd(true)));
    let view = outbox.view(&room, &minutes);
    assert!(
        view.details
            .pending
            .as_ref()
            .and_then(|p| p.failed.as_ref())
            .is_some()
    );
    let entry = view.details.pending.unwrap().entry;
    assert!(outbox.command(&room, Action::Discard { entry }));

    // Open the room first, then list it.
    assert!(outbox.command(&room, admission(true)));
    let open_delta = next(&mut outbox, &room, Instant::now()).unwrap();
    room.apply_delta(open_delta).unwrap();
    assert!(outbox.answered(&mut room, Ok(())));
    assert!(outbox.view(&room, &minutes).details.open);
    assert!(!outbox.view(&room, &minutes).details.listed);

    assert!(outbox.command(&room, list_cmd(true)));
    let mine = the_config(&next(&mut outbox, &room, Instant::now()).unwrap());
    assert!(mine.configuration.public_admission.as_ref().unwrap().listed);
    let version = mine.configuration.configuration_version;
    let theirs = other_device(&f, &room, version + 1, |c| {
        crate::rooms::open_admission::apply_listed(c, true)
    });
    room.apply_delta(theirs).unwrap();
    assert!(outbox.reconcile(&mut room));
    assert!(outbox.is_empty());
    assert!(outbox.view(&room, &minutes).details.listed);
}

#[test]
fn config_edit_over_merges_listed_and_supersedes_on_close() {
    let open_and_list = ConfigEdit {
        listed: Some(true),
        ..ConfigEdit::default()
    }
    .over(&ConfigEdit {
        admission: Some(true),
        ..ConfigEdit::default()
    });
    assert_eq!(open_and_list.admission, Some(true));
    assert_eq!(open_and_list.listed, Some(true));

    // A later close drops an earlier queued `listed` edit so closing is not refused.
    let close_over_listed = ConfigEdit {
        admission: Some(false),
        ..ConfigEdit::default()
    }
    .over(&ConfigEdit {
        listed: Some(true),
        ..ConfigEdit::default()
    });
    assert_eq!(close_over_listed.admission, Some(false));
    assert_eq!(close_over_listed.listed, None);

    // Build check: closing an open room after coalescing leaves `public_admission` None.
    let f = Fixture::new();
    let mut room = owner_public(&f);
    let mut outbox = outbox();
    assert!(outbox.command(&room, admission(true)));
    let open_delta = next(&mut outbox, &room, Instant::now()).unwrap();
    room.apply_delta(open_delta).unwrap();
    assert!(outbox.answered(&mut room, Ok(())));

    let cfg = &room.stored.room_state.configuration.configuration;
    assert!(cfg.public_admission.is_some());
    let version = cfg.configuration_version + 1;
    let delta = other_device(&f, &room, version, |c| {
        crate::rooms::open_admission::apply_listed(c, true);
    });
    room.apply_delta(delta).unwrap();
    assert!(
        room.stored
            .room_state
            .configuration
            .configuration
            .public_admission
            .as_ref()
            .unwrap()
            .listed
    );

    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: close_over_listed
        }
    ));
    let closed_delta = next(&mut outbox, &room, Instant::now()).unwrap();
    assert!(
        the_config(&closed_delta)
            .configuration
            .public_admission
            .is_none()
    );
}

#[test]
fn listed_edit_refuses_private_room() {
    let f = Fixture::new();
    let room = owner_private(&f);
    let mut outbox = outbox();
    assert!(outbox.command(
        &room,
        Action::SetRoomDetails {
            edit: ConfigEdit {
                listed: Some(true),
                ..ConfigEdit::default()
            },
        }
    ));
    let view = outbox.view(&room, &minutes);
    let expected = format!(
        "Not saved. {}",
        crate::rooms::open_admission::LISTED_REQUIRES_OPEN
    );
    assert_eq!(
        view.details
            .pending
            .as_ref()
            .and_then(|p| p.failed.as_deref()),
        Some(expected.as_str())
    );
    // Debug includes `listed` (non-secret).
    let dbg = format!(
        "{:?}",
        ConfigEdit {
            listed: Some(true),
            ..ConfigEdit::default()
        }
    );
    assert!(dbg.contains("listed: Some(true)"), "{dbg}");
}

/// Every message time of the outbox's entries, in the order they were written.
fn entry_times(ob: &Outbox) -> Vec<Vec<SystemTime>> {
    ob.entries
        .iter()
        .map(|e| e.messages.iter().map(|m| m.message.time.into()).collect())
        .collect()
}

/// A newcomer at the message limit who changes a reaction keeps the new one, also after their
/// next message pushes out the older of the two records the change made.
#[test]
fn a_reaction_changed_at_the_newcomer_limit_keeps_the_new_one() {
    let f = Fixture::new();
    for allowance in [1, 2] {
        for (old, new) in [
            ("👍", "😂"),
            ("😂", "👍"),
            ("🎉", "👍"),
            ("👍", "🎉"),
            ("😂", "🎉"),
        ] {
            let mut room = open_room(&f, true);
            room.apply_delta(ChatRoomStateV1Delta {
                configuration: Some(
                    with_config(&f, room.stored.room_state.clone(), |c| {
                        c.public_admission
                            .as_mut()
                            .unwrap()
                            .max_provisional_messages = allowance;
                    })
                    .configuration,
                ),
                ..Default::default()
            })
            .unwrap();
            let target = key_of(&room, &f.owner);
            let mut ob = outbox();
            let mut send = |action: Action| {
                assert!(ob.command(&room, action));
                let d = next(&mut ob, &room, Instant::now()).expect("goes out");
                assert!(ob.answered(&mut room, Ok(())));
                assert!(ob.is_empty(), "the room took it");
                message_times(&d)
            };
            let react = |emoji: &str| Action::React {
                target: target.clone(),
                emoji: emoji.into(),
            };
            send(react(old));
            let times = send(react(new));
            assert_eq!(times.len(), 2, "the removal and the new reaction");
            assert!(times[0] < times[1], "{times:?}");
            if allowance == 2 {
                send(say("and a message"));
            }
            assert_eq!(
                reactions_by_me(&ob, &room, &target),
                [new],
                "{old} to {new}, {allowance} kept"
            );
        }
    }
}

/// A send queued behind a reaction swap is dated after both of its messages, also when all are
/// stamped again once a proof of work is found.
#[test]
fn messages_stamped_after_a_proof_follow_every_message_of_a_reaction_swap() {
    let f = Fixture::new();
    let mut room = open_room(&f, false);
    raise_difficulty(&f, &mut room, 10);
    let target = key_of(&room, &f.owner);
    let clock = Arc::new(AtomicU64::new(BASE));
    let mut ob = outbox_at(&clock);
    assert!(ob.command(&room, say("before")));
    assert!(ob.command(
        &room,
        Action::React {
            target,
            emoji: "😂".into(),
        }
    ));
    // As it was made before the room dropped this newcomer, with the reaction it replaces.
    let Some(Intent::Actions { actions, .. }) = &mut ob.entries[1].intent else {
        panic!("a reaction is an action");
    };
    let replaced = actions[0].target.clone();
    actions.insert(0, ActionContentV1::remove_reaction(replaced, "👍".into()));
    assert!(ob.command(&room, say("after the swap")));
    clock.store(BASE + 1000, Ordering::Relaxed);
    next_solved(&mut ob, &room);
    let times = entry_times(&ob);
    assert_eq!(times.iter().map(Vec::len).collect::<Vec<_>>(), [1, 2, 1]);
    let all = times.concat();
    assert!(all[0] >= at(BASE + 1000), "{all:?}");
    assert!(all.is_sorted_by(|a, b| a < b), "{all:?}");
}

/// An entry that will never land (refused, or written as an identity since replaced) does not
/// push the time of what is sent after it.
#[test]
fn entries_that_never_land_do_not_date_later_sends() {
    let f = Fixture::new();
    let mut room = public_room(&f);
    let clock = Arc::new(AtomicU64::new(BASE + 20));
    let mut ob = outbox_at(&clock);
    assert!(ob.command(&room, say("refused")));
    next(&mut ob, &room, Instant::now()).unwrap();
    ob.answered(&mut room, Err("no".into()));
    clock.store(BASE, Ordering::Relaxed);
    assert_eq!(ob.send_stamp(&room, &[]), at(BASE), "refused");

    clock.store(BASE + 20, Ordering::Relaxed);
    assert!(ob.command(&room, say("waiting")));
    clock.store(BASE, Ordering::Relaxed);
    assert!(ob.send_stamp(&room, &[]) > at(BASE + 20), "still to land");
    ob.entries.last_mut().unwrap().author = Some(f.owner.verifying_key());
    assert_eq!(ob.send_stamp(&room, &[]), at(BASE), "another identity's");
}
