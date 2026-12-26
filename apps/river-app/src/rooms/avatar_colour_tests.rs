//! Avatar colours of a room read from the node, as the window draws them (freenet/river#1295):
//! a member's colour is theirs, whoever else joins or leaves, and the same on every surface.

use ed25519_dalek::SigningKey;
use river_core::room_state::ChatRoomStateV1;
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
use river_core::room_state::message::RoomMessageBody;
use river_core::room_state::privacy::SealedBytes;
use rune::{Env, Runtime};

use super::room::{LiveRoom, local_minutes};
use super::room_tests::Fixture;
use crate::chat::avatar_hue::AvatarSeed;
use crate::chat::dm_model::{DmBody, DmMessage, DmSnapshot, DmThread};
use crate::chat::{Chat, LinkStatus, Room, Source, model};
use crate::{RiverApp, Setup, WINDOW_SIZE, view};

/// Names whose initials appear nowhere else on screen.
const OWNER: &str = "Olive Quist";
const ME: &str = "Mia Xu";
const NAMES: [&str; 6] = [
    "Ann Zed", "Bob Zed", "Cat Zed", "Dan Zed", "Eve Zed", "Fay Zed",
];

/// Six members besides the owner and the user, in the order the room lists them (by id).
fn people() -> Vec<(SigningKey, &'static str)> {
    let mut keys: Vec<SigningKey> = (10u8..16)
        .map(|n| SigningKey::from_bytes(&[n; 32]))
        .collect();
    keys.sort_by_key(|k| MemberId::from(&k.verifying_key()));
    keys.into_iter().zip(NAMES).collect()
}

/// A public room of the owner, the user and `people`, each of whom wrote one message.
fn room(f: &Fixture, people: &[(SigningKey, &str)]) -> Room {
    room_of(f, state(f, people))
}

fn room_of(f: &Fixture, state: ChatRoomStateV1) -> Room {
    LiveRoom::new(f.stored(state)).view(&local_minutes)
}

fn state(f: &Fixture, people: &[(SigningKey, &str)]) -> ChatRoomStateV1 {
    let mut state = ChatRoomStateV1 {
        configuration: AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: f.owner_id(),
                ..Configuration::default()
            },
            &f.owner,
        ),
        ..Default::default()
    };
    let mut everyone = vec![(f.owner.clone(), OWNER), (f.me.clone(), ME)];
    everyone.extend(people.iter().cloned());
    for (i, (key, name)) in everyone.iter().enumerate() {
        if i > 0 {
            state.members.members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: f.owner_id(),
                    invited_by: f.owner_id(),
                    member_vk: key.verifying_key(),
                },
                &f.owner,
            ));
        }
        state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: MemberId::from(&key.verifying_key()),
                    version: 0,
                    preferred_nickname: SealedBytes::public(name.as_bytes().to_vec()),
                    deputies: Vec::new(),
                    kem_public_key: None,
                },
                key,
            ));
        state.recent_messages.messages.push(f.message(
            key,
            1_700_000_000 + 60 * i as u64,
            RoomMessageBody::public("hello".into()),
        ));
    }
    // As the contract keeps the list.
    state.members.members.sort_by_key(|m| m.member.id());
    state
}

fn show(rt: &mut Runtime<RiverApp>, room: Room) {
    rt.update(move |s, _| {
        s.chat
            .show_node_rooms(vec![room], None, LinkStatus::Live, 29_000_000);
    });
    settle(rt);
}

fn settle(rt: &mut Runtime<RiverApp>) {
    for i in 1..=15 {
        rt.frame(f64::from(i) * 0.1);
    }
}

fn window(room: Room) -> Runtime<RiverApp> {
    let mut s = RiverApp::detached();
    s.setup = Setup::Connected {
        version: "0.2.155".into(),
    };
    s.chat = Chat::new(Source::Node(LinkStatus::Live), Vec::new(), 0, 0, 0);
    let mut rt = Runtime::new(
        s,
        view,
        (WINDOW_SIZE.0, 1400.0),
        Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    show(&mut rt, room);
    rt
}

/// The colours of the avatar discs with `initials` on screen now, one per disc. The initials are
/// drawn in the disc's hue.
fn discs(rt: &Runtime<RiverApp>, initials: &str) -> Vec<rune::Color> {
    rt.elements()
        .into_iter()
        .filter(|e| e.text.as_deref() == Some(initials))
        .map(|e| e.text_color.expect("initials have a colour"))
        .collect()
}

/// The one colour of `name`'s discs, drawn beside their message and in the members panel.
fn colour(rt: &Runtime<RiverApp>, name: &str) -> rune::Color {
    let all = discs(rt, &model::initials(name));
    assert_eq!(all.len(), 2, "{name}: a message row and a members row");
    assert_eq!(all[0], all[1], "{name}: one colour in both places");
    all[0]
}

/// The colours of `names`, as [`colour`] finds them.
fn colours(rt: &Runtime<RiverApp>, names: &[&'static str]) -> Vec<(&'static str, rune::Color)> {
    names.iter().map(|n| (*n, colour(rt, n))).collect()
}

#[test]
fn everyone_keeps_their_colour_when_someone_joins_or_leaves() {
    let f = Fixture::new();
    let everyone = people();
    // The first of the list joins later, so everyone listed after them moves down one place.
    let (joiner, rest) = everyone.split_first().unwrap();
    let first_listed = MemberId::from(&joiner.0.verifying_key());
    assert!(
        rest.iter()
            .all(|(k, _)| first_listed < MemberId::from(&k.verifying_key())),
        "the joiner sorts before the members already there"
    );
    let stayers: Vec<&'static str> = [OWNER, ME]
        .into_iter()
        .chain(rest.iter().map(|(_, n)| *n))
        .collect();

    let mut rt = window(room(&f, rest));
    let before = colours(&rt, &stayers);
    show(&mut rt, room(&f, &everyone));
    colour(&rt, joiner.1);
    assert_eq!(colours(&rt, &stayers), before, "after someone joined");
    show(&mut rt, room(&f, rest));
    assert!(discs(&rt, &model::initials(joiner.1)).is_empty());
    assert_eq!(colours(&rt, &stayers), before, "after they left");
}

/// Open a direct-message thread with `peer`, holding a message each way.
fn open_thread(rt: &mut Runtime<RiverApp>, room: &str, peer: MemberId, name: &str) {
    let message = |key: &str, outgoing| DmMessage {
        key: key.into(),
        outgoing,
        timestamp: 1_700_000_000,
        body: DmBody::Text("psst".into()),
        pending: None,
    };
    let peer_key = super::dm::peer_key(peer);
    let thread = DmThread {
        room: room.to_owned(),
        room_name: "Room".into(),
        peer_key: peer_key.clone(),
        peer,
        peer_name: name.to_owned(),
        peer_is_member: true,
        messages: vec![message("theirs", false), message("mine", true)],
        last_ts: 1_700_000_000,
        last_inbound_ts: 1_700_000_000,
        last_inbound_signed: 1_700_000_000,
    };
    let snapshot = DmSnapshot {
        threads: vec![std::sync::Arc::new(thread)],
        room_keys: vec![room.to_owned()],
        hydrated: true,
        ..Default::default()
    };
    let open = room.to_owned();
    rt.update(move |s, _| {
        s.chat.apply_dms(snapshot);
        assert!(s.chat.open_dm(&open, &peer_key));
    });
    settle(rt);
}

#[test]
fn a_member_has_one_colour_on_every_surface() {
    let f = Fixture::new();
    let everyone = people();
    let room = room(&f, &everyone);
    let room_key = room.key.clone();
    let mut rt = window(room);
    let own = colour(&rt, ME);
    for (key, name) in &everyone[..2] {
        let want = colour(&rt, name);
        let initials = model::initials(name);
        let peer = MemberId::from(&key.verifying_key());

        // The member dialog, over the room.
        rt.update(move |s, _| s.chat.open_member_full(peer.0.0));
        settle(&mut rt);
        assert_eq!(discs(&rt, &initials), [want; 3], "{name}: dialog");
        rt.update(|s, _| s.chat.close_member());
        settle(&mut rt);

        // The quick switcher.
        let typed = (*name).to_owned();
        rt.update(move |s, _| {
            assert!(s.chat.toggle_switcher());
            s.chat.switcher.as_mut().unwrap().query.replace_text(&typed);
        });
        settle(&mut rt);
        assert_eq!(discs(&rt, &initials), [want; 3], "{name}: switcher");
        rt.update(|s, _| s.chat.close_switcher());
        settle(&mut rt);

        // A direct message thread with them, in place of the room's messages.
        open_thread(&mut rt, &room_key, peer, name);
        let in_thread = discs(&rt, &initials);
        assert!(!in_thread.is_empty(), "{name}: the thread shows them");
        assert!(in_thread.iter().all(|c| *c == want), "{name}: thread");
        assert_eq!(discs(&rt, "Y"), [own], "your own disc in the thread");
        rt.update(|s, _| s.chat.close_dm());
        settle(&mut rt);
    }
}

/// Rows are drawn once and kept until what they show changes. The colour is part of that: with
/// nothing else changed, a new seed repaints the message rows, the members rows and an open
/// thread.
#[test]
fn kept_rows_are_drawn_again_when_only_the_colours_change() {
    let f = Fixture::new();
    let everyone = people();
    let room = room(&f, &everyone);
    let room_key = room.key.clone();
    let (key, name) = &everyone[0];
    let peer = MemberId::from(&key.verifying_key());
    let hue_of = |seed: AvatarSeed, id: MemberId| seed.hue(&room_key, id.0.0);
    // Two seeds that give both the peer and the user different hues.
    let one = AvatarSeed::EXAMPLE;
    let other = std::iter::repeat_with(AvatarSeed::random)
        .find(|s| {
            [peer, f.me_id()]
                .iter()
                .all(|id| hue_of(*s, *id) != hue_of(one, *id))
        })
        .unwrap();

    let mut rt = window(room);
    let paint = |rt: &mut Runtime<RiverApp>, seed| {
        rt.update(move |s, _| s.chat.avatar_seed = seed);
        settle(rt);
    };
    paint(&mut rt, one);
    let before = colour(&rt, name);
    paint(&mut rt, other);
    // `colour` also requires the message row and the members row to agree.
    let after = colour(&rt, name);
    assert_ne!(before, after);

    open_thread(&mut rt, &room_key, peer, name);
    let (theirs, mine) = (discs(&rt, &model::initials(name)), discs(&rt, "Y"));
    paint(&mut rt, one);
    assert_ne!(discs(&rt, "Y"), mine, "your own disc in the thread");
    let now = discs(&rt, &model::initials(name));
    assert_eq!(now.len(), theirs.len());
    assert!(now.iter().all(|c| *c == before), "their disc in the thread");
}

/// The room drops a member it removed or found inactive, which must not change the colour of
/// what they wrote, nor of the user's own face in a direct-message thread when it was the user.
#[test]
fn someone_no_longer_listed_keeps_their_colour() {
    let f = Fixture::new();
    let everyone = people();
    let (key, name) = &everyone[0];
    let peer = MemberId::from(&key.verifying_key());
    let full = state(&f, &everyone);
    let mut rt = window(room_of(&f, full.clone()));
    let (theirs, own) = (colour(&rt, name), colour(&rt, ME));

    // Their message is still there.
    let mut without_them = full.clone();
    without_them
        .members
        .members
        .retain(|m| m.member.id() != peer);
    let room = room_of(&f, without_them);
    let room_key = room.key.clone();
    show(&mut rt, room);
    let left = discs(&rt, &model::initials(name));
    assert!(!left.is_empty(), "their message is shown");
    assert!(left.iter().all(|c| *c == theirs));

    // Nothing of the user's is left in the room.
    let mut without_me = full;
    let me = f.me_id();
    without_me.members.members.retain(|m| m.member.id() != me);
    without_me
        .recent_messages
        .messages
        .retain(|m| m.message.author != me);
    let room = room_of(&f, without_me);
    assert!(
        room.member(room.me).is_none(),
        "the view has no entry for you"
    );
    show(&mut rt, room);
    open_thread(&mut rt, &room_key, peer, name);
    assert_eq!(discs(&rt, "Y"), [own], "your own disc in the thread");
}
