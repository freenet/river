//! The inbox as a page: every row can be reached, it covers the room without reading it, and it
//! is left and come back to where it was.

use rune::{Env, Key, KeyEvent, Mods, Runtime};

use super::dm_view_tests as dm;
use super::mentions::MentionItem;
use super::overview::Tab;
use super::reply_jump_tests::settle;
use super::{LinkStatus, example};
use crate::rooms::modes::NotificationMode;
use crate::{Access, RiverApp, RoomsUpdate, Setup, spec, view};

const ROOMS: usize = 30;
const MENTIONS: usize = 40;
const SMALL: (f32, f32) = (640.0, 480.0);
const USUAL: (f32, f32) = (1280.0, 800.0);

/// Rooms from the node: Town Square open and read, and [`ROOMS`] more with two unread messages
/// each, and [`MENTIONS`] mentions, all but the oldest unread: one of a message each of those
/// rooms holds, then some of messages room-00 no longer does. Far more than a window holds.
fn many(size: (f32, f32)) -> Runtime<RiverApp> {
    let mut state = RiverApp::detached();
    state.setup = Setup::Connected {
        version: "0.2.156".into(),
    };
    state.access = Access::Ready;
    state.focus_changed(true);
    let env = Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = Runtime::new(state, view, size, env);
    rt.on_key = spec().on_key;
    rt.poll = spec().poll;
    rt.frame(0.0);
    let rooms = many_rooms();
    let modes = rooms
        .iter()
        .map(|r| (r.key.clone(), NotificationMode::All))
        .collect();
    rt.update(move |s, tx| {
        s.apply_rooms(
            RoomsUpdate::Rooms {
                rooms,
                open: Some(OPEN.into()),
                modes,
                settled: Vec::new(),
                status: LinkStatus::Live,
                now: 29_000_000,
                issues: Default::default(),
                work: Vec::new(),
            },
            tx,
        );
        let item = |i: usize| MentionItem {
            room: format!("room-{i:02}"),
            me: 0,
            message: if i < ROOMS {
                held_message()
            } else {
                format!("m{i:02}")
            },
            author: 0,
            author_name: "Priya".into(),
            time: 28_999_000 - i as u32,
            snippet: format!("@Sam mention number {i}"),
            reply: false,
            read: i + 1 == MENTIONS,
        };
        let mut items: Vec<MentionItem> = (0..MENTIONS).map(item).collect();
        for i in &mut items {
            if i.message.starts_with('m') {
                i.room = "room-00".into();
            }
        }
        s.chat.inbox.load(items);
    });
    settle(&mut rt);
    rt
}

const OPEN: &str = "town-square";

fn many_rooms() -> Vec<super::Room> {
    let open = example::data()
        .rooms
        .into_iter()
        .find(|r| r.key == OPEN)
        .expect("room");
    let mut rooms = vec![open.clone()];
    rooms[0].unread = 0;
    for i in 0..ROOMS {
        let mut r = open.clone();
        r.key = format!("room-{i:02}");
        r.name = format!("Room number {i}");
        r.unread = 2;
        rooms.push(r);
    }
    rooms
}

/// The key of a message every one of [`many_rooms`] holds.
fn held_message() -> String {
    let rooms = many_rooms();
    rooms[0].messages[0].key.clone()
}

fn rect(rt: &Runtime<RiverApp>, key: &str) -> Option<[f32; 4]> {
    rt.presented(key).map(|(r, _)| r)
}

#[test]
fn the_last_row_of_both_tabs_can_be_scrolled_to() {
    let held = mention_row(0);
    for size in [SMALL, USUAL] {
        for (tab, first, last) in [
            (Tab::Unread, "overview-row-room-00", "overview-row-room-29"),
            (Tab::Mentions, &held, "inbox-mention-room-00-m39"),
        ] {
            let mut rt = many(size);
            rt.update(move |s, _| {
                assert!(s.chat.open_overview());
                s.chat.overview_tab = tab;
            });
            settle(&mut rt);
            let inside = |rt: &Runtime<RiverApp>, key: &str| {
                let r = rect(rt, key).unwrap_or_else(|| panic!("{size:?} {tab:?}: no {key}"));
                r[1] >= 0.0 && r[1] + r[3] <= size.1
            };
            assert!(inside(&rt, first), "{size:?} {tab:?}: starts at the top");
            assert!(!inside(&rt, last), "{size:?} {tab:?}: more than fits");
            let tabs = rect(&rt, "inbox-tabs");
            assert!(tabs.is_some());
            for _ in 0..40 {
                rt.wheel(size.0 * 0.6, size.1 * 0.7, -200.0);
                settle(&mut rt);
            }
            assert_eq!(rect(&rt, "inbox-tabs"), tabs, "the tabs stay put");
            assert!(
                inside(&rt, last),
                "{size:?} {tab:?}: the last row is at {:?}",
                rect(&rt, last)
            );
        }
    }
}

fn mention_row(room: usize) -> String {
    format!("inbox-mention-room-{room:02}-{}", held_message())
}

fn press(rt: &mut Runtime<RiverApp>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

fn key(rt: &mut Runtime<RiverApp>, key: Key) {
    rt.key(KeyEvent {
        key,
        mods: Mods::default(),
    });
    settle(rt);
}

/// Ctrl+I, pressed anew.
fn chord(rt: &mut Runtime<RiverApp>) {
    rt.update(|s, _| s.chat.inbox_chord_at = None);
    held_chord(rt);
}

/// Ctrl+I right after another.
fn held_chord(rt: &mut Runtime<RiverApp>) {
    rt.key(KeyEvent {
        key: Key::Command('i'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    settle(rt);
}

fn focused(rt: &Runtime<RiverApp>) -> Option<String> {
    let focused = rt.elements().into_iter().find(|e| e.focused);
    focused.and_then(|e| e.key)
}

fn open_room(rt: &Runtime<RiverApp>) -> Option<&str> {
    rt.state.chat.visible_room().map(|r| r.key.as_str())
}

/// How far the scroll view keyed `key`, which has to be the one in front, is scrolled.
fn scrolled(rt: &Runtime<RiverApp>, key: &str) -> f32 {
    let pos = rt.state.chat.history_pos.borrow();
    assert_eq!(pos.key, key);
    pos.offset
}

#[test]
fn the_page_takes_the_conversations_place_and_its_entry_stays_above_the_rooms() {
    let mut rt = many(SMALL);
    let entry = rect(&rt, "overview-open").expect("the entry");
    assert!(entry[1] + entry[3] <= rect(&rt, "room-list").expect("the rooms")[1]);
    rt.wheel(entry[0] + 40.0, SMALL.1 * 0.7, -400.0);
    settle(&mut rt);
    assert_eq!(rect(&rt, "overview-open"), Some(entry), "always in view");

    press(&mut rt, "overview-open");
    let page = rect(&rt, "inbox-page").expect("the page");
    assert!(page[0] >= entry[0] + entry[2], "beside the room list");
    assert!((page[0] + page[2] - SMALL.0).abs() < 1.0 && (page[3] - SMALL.1).abs() < 1.0);
    assert!(rt.find("composer-field").is_none());
    assert_eq!(open_room(&rt), None, "no room is selected");
    press(&mut rt, "overview-open");
    assert!(rt.state.chat.overview, "a place to go to, not a toggle");
}

#[test]
fn an_item_leads_back_to_the_same_tab_and_place() {
    for (tab, row) in [
        (Tab::Unread, "overview-row-room-20".to_owned()),
        (Tab::Mentions, mention_row(20)),
    ] {
        let mut rt = many(USUAL);
        press(&mut rt, "overview-open");
        if tab == Tab::Mentions {
            press(&mut rt, "inbox-tab-mentions");
        }
        for _ in 0..3 {
            rt.wheel(USUAL.0 * 0.6, USUAL.1 * 0.7, -200.0);
            settle(&mut rt);
        }
        let list = super::overview::scroll_key(tab);
        let before = scrolled(&rt, list);
        assert!(before > 100.0, "{tab:?}: scrolled to {before}");
        press(&mut rt, &row);
        assert_eq!(open_room(&rt), Some("room-20"), "{tab:?}");
        press(&mut rt, "inbox-back");
        assert!(rt.state.chat.overview);
        assert_eq!(rt.state.chat.overview_tab, tab);
        assert!(
            (scrolled(&rt, list) - before).abs() < 1.0,
            "{tab:?}: {} not {before}",
            scrolled(&rt, list)
        );

        // The chord does the same, and pressed again goes back to the item.
        press(&mut rt, &row.replace("20", "21"));
        assert_eq!(open_room(&rt), Some("room-21"), "{tab:?}");
        chord(&mut rt);
        assert_eq!(rt.state.chat.overview_tab, tab);
        assert!((scrolled(&rt, list) - before).abs() < 1.0, "{tab:?}");
        chord(&mut rt);
        assert_eq!(open_room(&rt), Some("room-21"), "{tab:?}");
    }
}

#[test]
fn each_tab_keeps_its_place() {
    let mut rt = many(USUAL);
    press(&mut rt, "overview-open");
    rt.wheel(USUAL.0 * 0.6, USUAL.1 * 0.7, -300.0);
    settle(&mut rt);
    let before = scrolled(&rt, "overview-rows");
    assert!(before > 0.0);
    press(&mut rt, "inbox-tab-mentions");
    assert_eq!(scrolled(&rt, "inbox-mentions"), 0.0);
    press(&mut rt, "inbox-tab-unread");
    assert!((scrolled(&rt, "overview-rows") - before).abs() < 1.0);
}

#[test]
fn choosing_a_room_leaves_the_inbox_for_good() {
    let mut rt = many(USUAL);
    press(&mut rt, "overview-open");
    // The room under the page, then another.
    press(&mut rt, &format!("room-{OPEN}"));
    assert_eq!(open_room(&rt), Some(OPEN));
    assert!(rt.find("inbox-back").is_none());
    press(&mut rt, "overview-open");
    press(&mut rt, "overview-row-room-01");
    assert!(rt.find("inbox-back").is_some());
    press(&mut rt, "room-room-02");
    assert_eq!(open_room(&rt), Some("room-02"));
    assert!(rt.find("inbox-back").is_none(), "not opened from the inbox");
}

#[test]
fn the_keyboard_works_through_the_list() {
    let mut rt = many(USUAL);
    chord(&mut rt);
    held_chord(&mut rt);
    assert!(rt.state.chat.overview, "a held key does not close it again");
    assert_eq!(focused(&rt).as_deref(), Some("overview-row-room-00"));
    key(&mut rt, Key::Down);
    assert_eq!(focused(&rt).as_deref(), Some("overview-row-room-01"));
    key(&mut rt, Key::Enter);
    assert_eq!(open_room(&rt), Some("room-01"));
    chord(&mut rt);
    assert!(rt.state.chat.overview);
    key(&mut rt, Key::Escape);
    assert_eq!(open_room(&rt), Some("room-01"));

    // With nothing focused, the arrows scroll the page.
    press(&mut rt, "overview-open");
    assert_eq!(focused(&rt), None);
    for _ in 0..5 {
        key(&mut rt, Key::Down);
    }
    assert!(scrolled(&rt, "overview-rows") > 100.0);
}

#[test]
fn the_inbox_over_a_thread_goes_back_to_it_and_nothing_in_it_is_read_meanwhile() {
    let mut rt = many(USUAL);
    dm::make_peer_a_member(&mut rt);
    dm::give(&mut rt, dm::empty_rooms());
    let mut f = dm::conversation();
    dm::give(&mut rt, f.snapshot(true));
    let peer = dm::peer_key();
    let uid = peer.clone();
    rt.update(move |s, _| assert!(s.chat.open_dm(OPEN, &uid)));
    settle(&mut rt);
    assert!(rt.state.chat.unread_dms().is_empty());

    chord(&mut rt);
    assert!(rt.find("inbox-page").is_some() && rt.find("dm-thread").is_none());
    f.compose(dm::PEER, dm::ME, dm::T0 + 7200, b"are you there?");
    dm::give(&mut rt, f.snapshot(true));
    settle(&mut rt);
    assert_eq!(rt.state.chat.unread_dms().len(), 1, "nobody saw it");
    key(&mut rt, Key::Escape);
    assert_eq!(rt.state.chat.dm.open_key(), Some((OPEN, peer.as_str())));
    assert!(rt.state.chat.unread_dms().is_empty());

    // Opened from the inbox, its Back button and Escape lead there.
    for back in [true, false] {
        f.compose(dm::PEER, dm::ME, dm::T0 + 9000 + u64::from(back), b"hello?");
        rt.update(|s, _| s.chat.close_dm());
        dm::give(&mut rt, f.snapshot(true));
        press(&mut rt, "overview-open");
        press(&mut rt, &format!("overview-dm-{OPEN}-{peer}"));
        assert!(rt.state.chat.dm.is_open() && rt.state.chat.inbox_return);
        if back {
            press(&mut rt, "dm-back");
        } else {
            key(&mut rt, Key::Escape);
        }
        let chat = &rt.state.chat;
        assert!(
            chat.overview && !chat.dm.is_open(),
            "back button {back}: inbox {}, thread {}, return {}",
            chat.overview,
            chat.dm.is_open(),
            chat.inbox_return
        );
        key(&mut rt, Key::Escape);
    }
}
