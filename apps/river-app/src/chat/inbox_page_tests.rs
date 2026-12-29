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

/// Press what `on` keys with the key `with`.
fn press_with(rt: &mut Runtime<RiverApp>, on: &str, with: Key) {
    let on = on.to_owned();
    rt.update({
        let on = on.clone();
        move |_, tx| tx.focus(on, true)
    });
    settle(rt);
    assert_eq!(focused(rt), Some(on));
    key(rt, with);
}

/// Ctrl+I, pressed anew.
fn chord(rt: &mut Runtime<RiverApp>) {
    rt.update(|s, _| s.chat.inbox_chord_at = None);
    send_chord(rt);
}

/// Ctrl+I right after another, however slow the frames between them were.
fn held_chord(rt: &mut Runtime<RiverApp>) {
    rt.update(|s, _| s.chat.inbox_chord_at = Some(std::time::Instant::now()));
    send_chord(rt);
}

fn send_chord(rt: &mut Runtime<RiverApp>) {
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
        assert_eq!(open_room(&rt), Some(OPEN), "not the thread again");
        assert_eq!(focused(&rt), None);
    }
}

#[test]
fn the_chord_does_nothing_behind_a_dialog_or_the_switcher() {
    type Open = fn(&mut super::Chat);
    let over: [(&str, Open); 2] = [
        ("settings", |c| {
            c.open_settings();
        }),
        ("switcher", |c| {
            c.toggle_switcher();
        }),
    ];
    for (name, open) in over {
        let mut rt = many(USUAL);
        press(&mut rt, "overview-open");
        rt.update(move |s, _| open(&mut s.chat));
        settle(&mut rt);
        chord(&mut rt);
        assert!(rt.state.chat.overview, "{name}: the page is still there");
        assert!(rt.state.chat.settings.open || rt.state.chat.switcher.is_some());
    }
}

#[test]
fn the_keyboard_never_lands_outside_the_page() {
    // From the composer to an empty inbox: nothing to focus, so Enter does nothing.
    let mut rt = many(USUAL);
    rt.update(|s, _| s.mark_everything_read());
    for tab in [Tab::Unread, Tab::Mentions] {
        if tab == Tab::Mentions {
            rt.update(|s, _| s.chat.inbox.load(Vec::new()));
        }
        press(&mut rt, "composer-field");
        assert!(rt.state.chat.composer.focused);
        chord(&mut rt);
        rt.update(move |s, _| s.chat.overview_tab = tab);
        assert_eq!(focused(&rt), None, "{tab:?}");
        key(&mut rt, Key::Escape);
        assert!(rt.state.chat.composer.focused, "{tab:?}");
    }

    // Back to a list left scrolled: the arrows scroll it on.
    let mut rt = many(USUAL);
    press(&mut rt, "overview-open");
    rt.wheel(USUAL.0 * 0.6, USUAL.1 * 0.7, -400.0);
    settle(&mut rt);
    press(&mut rt, "overview-row-room-12");
    press(&mut rt, "composer-field");
    chord(&mut rt);
    assert_eq!(focused(&rt), None);
    let before = scrolled(&rt, "overview-rows");
    key(&mut rt, Key::Down);
    assert!(scrolled(&rt, "overview-rows") > before);

    // Leaving with a row focused.
    let mut rt = many(USUAL);
    chord(&mut rt);
    key(&mut rt, Key::Escape);
    assert_eq!(focused(&rt), None, "back to how it was");
    chord(&mut rt);
    key(&mut rt, Key::Enter);
    assert_eq!(open_room(&rt), Some("room-00"));
    assert_eq!(focused(&rt), None, "the row is gone");
    // The back button by keyboard: on to the next row.
    press_with(&mut rt, "inbox-back", Key::Enter);
    assert_eq!(focused(&rt).as_deref(), Some("overview-row-room-01"));
    // And by a click: nothing has it, so the arrows scroll.
    key(&mut rt, Key::Enter);
    press(&mut rt, "inbox-back");
    assert!(rt.state.chat.overview);
    assert_eq!(focused(&rt), None);
    // From a mention, and back to the same one.
    press_with(&mut rt, "inbox-tab-mentions", Key::Enter);
    assert_eq!(rt.state.chat.overview_tab, Tab::Mentions);
    press_with(&mut rt, &mention_row(3), Key::Enter);
    assert_eq!(open_room(&rt), Some("room-03"));
    assert_eq!(focused(&rt), None);
    chord(&mut rt);
    assert_eq!(focused(&rt), Some(mention_row(3)));
    // The entry keeps it when it is pressed by keyboard.
    key(&mut rt, Key::Escape);
    press_with(&mut rt, "overview-open", Key::Enter);
    assert!(rt.state.chat.overview);
    assert_eq!(focused(&rt).as_deref(), Some("overview-open"));
}

#[test]
fn the_arrows_scroll_after_a_click_on_a_tab() {
    let mut rt = many(USUAL);
    press(&mut rt, "overview-open");
    press(&mut rt, "inbox-tab-mentions");
    key(&mut rt, Key::Down);
    assert!(scrolled(&rt, "inbox-mentions") > 0.0);
}

#[test]
fn the_covered_room_comes_back_scrolled_as_it_was() {
    let mut rt = many(SMALL);
    rt.wheel(SMALL.0 * 0.6, SMALL.1 * 0.4, 150.0);
    settle(&mut rt);
    let history = format!("history-scroll-{OPEN}");
    let before = scrolled(&rt, &history);
    let end = rt.state.chat.history_pos.borrow().max;
    assert!(before > 0.0 && before < end - 50.0, "{before} of {end}");
    chord(&mut rt);
    key(&mut rt, Key::Escape);
    assert!((scrolled(&rt, &history) - before).abs() < 1.0);
}

#[test]
fn the_covered_room_going_away_keeps_the_inbox_and_reads_nothing() {
    let mut rt = many(USUAL);
    press(&mut rt, "overview-open");
    let rooms = many_rooms().split_off(1);
    rt.update(move |s, _| {
        s.chat
            .show_node_rooms(rooms, None, LinkStatus::Live, 29_000_001);
    });
    settle(&mut rt);
    assert!(rt.state.chat.overview);
    let under = rt.state.chat.room().expect("another room");
    assert_eq!((under.key.as_str(), under.unread), ("room-00", 2));
    key(&mut rt, Key::Escape);
    assert_eq!(rt.state.chat.room().unwrap().unread, 0);
}

#[test]
fn searching_the_room_leaves_the_inbox() {
    let mut rt = many(USUAL);
    press(&mut rt, "overview-open");
    rt.update(|s, _| assert!(s.chat.search_chord()));
    settle(&mut rt);
    assert_eq!(open_room(&rt), Some(OPEN));
    assert!(rt.state.chat.search.is_some());
}

/// A thread opened from the room's composer, and the inbox over it.
fn inbox_over_a_thread() -> (Runtime<RiverApp>, String) {
    let mut rt = many(USUAL);
    dm::make_peer_a_member(&mut rt);
    dm::give(&mut rt, dm::empty_rooms());
    dm::give(&mut rt, dm::conversation().snapshot(true));
    let peer = dm::peer_key();
    let uid = peer.clone();
    press(&mut rt, "composer-field");
    rt.update(move |s, _| assert!(s.chat.open_dm(OPEN, &uid)));
    settle(&mut rt);
    chord(&mut rt);
    assert!(rt.state.chat.overview);
    (rt, peer)
}

#[test]
fn a_thread_archived_under_the_inbox_does_not_come_back() {
    let (mut rt, peer) = inbox_over_a_thread();
    rt.update(move |s, _| {
        assert!(s.chat.dm_archive(OPEN, &peer));
    });
    settle(&mut rt);
    key(&mut rt, Key::Escape);
    assert_eq!(open_room(&rt), Some(OPEN));
    assert!(rt.state.chat.composer.focused, "it had the keyboard before");
}

#[test]
fn the_composers_keyboard_survives_a_thread_the_inbox_and_the_thread_again() {
    let (mut rt, peer) = inbox_over_a_thread();
    // As from the rail, so it does not lead back to the inbox.
    rt.update(move |s, _| assert!(s.chat.open_dm(OPEN, &peer)));
    settle(&mut rt);
    assert!(rt.state.chat.dm.is_open() && !rt.state.chat.leads_to_inbox());
    key(&mut rt, Key::Escape);
    assert_eq!(open_room(&rt), Some(OPEN));
    assert!(rt.state.chat.composer.focused);
}

/// The inbox with one unread thread, and that thread opened from it.
fn thread_from_the_inbox() -> (Runtime<RiverApp>, String) {
    let mut rt = many(USUAL);
    dm::make_peer_a_member(&mut rt);
    dm::give(&mut rt, dm::empty_rooms());
    dm::give(&mut rt, dm::conversation().snapshot(true));
    let peer = dm::peer_key();
    press(&mut rt, "overview-open");
    press(&mut rt, &format!("overview-dm-{OPEN}-{peer}"));
    assert!(rt.state.chat.dm.is_open() && rt.state.chat.leads_to_inbox());
    (rt, peer)
}

#[test]
fn every_way_back_from_a_thread_leaves_the_keyboard_in_the_inbox() {
    type Leave = fn(&mut Runtime<RiverApp>, &str);
    const ROW: Option<&str> = Some("overview-row-room-00");
    let ways: [(&str, Leave, Option<&str>); 7] = [
        ("Escape in the box", |rt, _| key(rt, Key::Escape), ROW),
        (
            "Escape on a button",
            |rt, _| press_with(rt, "dm-archive", Key::Escape),
            ROW,
        ),
        ("Back, clicked", |rt, _| press(rt, "dm-back"), None),
        (
            "Back, by keyboard",
            |rt, _| press_with(rt, "dm-back", Key::Enter),
            ROW,
        ),
        ("Archive, clicked", |rt, _| press(rt, "dm-archive"), None),
        (
            "Archive, by keyboard",
            |rt, _| press_with(rt, "dm-archive", Key::Text(" ".into())),
            ROW,
        ),
        (
            "Archive on the rail",
            |rt, peer| press_with(rt, &format!("dm-archive-{OPEN}-{peer}"), Key::Enter),
            ROW,
        ),
    ];
    for (way, leave, has_it) in ways {
        let (mut rt, peer) = thread_from_the_inbox();
        leave(&mut rt, &peer);
        assert!(rt.state.chat.overview, "{way}");
        assert_eq!(focused(&rt).as_deref(), has_it, "{way}");
        assert_eq!(
            rt.state.chat.dm_is_archived(OPEN, &peer),
            way.starts_with("Archive"),
            "{way}"
        );
        key(&mut rt, Key::Escape);
        assert_eq!(open_room(&rt), Some(OPEN), "{way}");
        assert_eq!(focused(&rt), None, "{way}");
    }
}

#[test]
fn escape_from_a_thread_to_the_room_leaves_the_keyboard_nowhere_else() {
    let (mut rt, peer) = thread_from_the_inbox();
    rt.update(move |s, _| assert!(s.chat.open_dm(OPEN, &peer)));
    settle(&mut rt);
    key(&mut rt, Key::Escape);
    assert_eq!(open_room(&rt), Some(OPEN));
    assert_eq!(focused(&rt), None);
}

#[test]
fn the_plain_back_button_leaves_the_keyboard_nowhere() {
    let space = Key::Text(" ".into());
    for with in [None, Some(space), Some(Key::Enter), Some(Key::Escape)] {
        let (mut rt, peer) = thread_from_the_inbox();
        rt.update(move |s, _| assert!(s.chat.open_dm(OPEN, &peer)));
        settle(&mut rt);
        assert!(!rt.state.chat.leads_to_inbox());
        match with.clone() {
            None => press(&mut rt, "dm-back"),
            Some(k) => press_with(&mut rt, "dm-back", k),
        }
        assert_eq!(open_room(&rt), Some(OPEN), "{with:?}");
        assert_eq!(focused(&rt), None, "{with:?}");
    }
}

#[test]
fn a_thread_still_sending_holds_no_keyboard_until_the_answer() {
    let (mut rt, peer) = thread_from_the_inbox();
    let uid = peer.clone();
    rt.update(move |s, _| {
        // As from the rail: the inbox then goes back to it.
        assert!(s.chat.open_dm(OPEN, &uid));
        s.chat.dm_write("hello");
    });
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    let ticket = rt.state.chat.dm_waiting_ticket().expect("it is sending");
    assert_eq!(focused(&rt), None, "the box is off");
    key(&mut rt, Key::Enter);
    key(&mut rt, Key::Text(" ".into()));
    assert!(rt.state.chat.dm.is_open());
    assert!(!rt.state.chat.dm_is_archived(OPEN, &peer));

    chord(&mut rt);
    assert_eq!(focused(&rt).as_deref(), Some("overview-row-room-00"));
    key(&mut rt, Key::Escape);
    assert!(rt.state.chat.dm.is_open());
    assert_eq!(focused(&rt), None);
    key(&mut rt, Key::Enter);
    assert!(!rt.state.chat.dialog_open_for_test());
    rt.update(move |s, _| {
        s.chat.dm_sent(OPEN, &peer, ticket, Ok(()));
    });
    settle(&mut rt);
    assert_eq!(focused(&rt).as_deref(), Some("dm-composer-field"));
}

#[test]
fn several_threads_can_be_archived_and_brought_back_in_turn_by_keyboard() {
    let mut rt = dm::app();
    dm::give(&mut rt, dm::empty_rooms());
    let mut snap = dm::conversation().snapshot(true);
    let first: i64 = dm::peer_key().parse().unwrap();
    for n in 1..=2 {
        let mut t = (*snap.threads[0]).clone();
        t.peer_key = (first + n).to_string();
        snap.threads.push(std::sync::Arc::new(t));
    }
    dm::give(&mut rt, snap);
    settle(&mut rt);
    for (prefix, name) in [("dm-archive-", "archive"), ("dm-unarchive-", "un-archive")] {
        if name == "un-archive" {
            rt.update(|s, _| s.chat.dm_archived_toggle());
            settle(&mut rt);
        }
        let rows = dm::keys_with(&rt, prefix);
        assert_eq!(rows.len(), 3, "{name}");
        // The middle one, then the last, so both the next row and the one before are used.
        press_with(&mut rt, &rows[1], Key::Enter);
        assert_eq!(focused(&rt).as_ref(), Some(&rows[2]), "{name}");
        press_with(&mut rt, &rows[2], Key::Enter);
        assert_eq!(focused(&rt).as_ref(), Some(&rows[0]), "{name}");
        press_with(&mut rt, &rows[0], Key::Enter);
        assert_eq!(focused(&rt), None, "{name}: none is left");
        assert!(dm::keys_with(&rt, prefix).is_empty(), "{name}");
    }
}
