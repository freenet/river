//! The inbox: what is recorded as a mention, when it counts as read, and the page, driven as a
//! person drives it.

use rune::{Key, KeyEvent, Mods, Runtime};

use super::*;
use crate::chat::model::{Message, mention_scheme};
use crate::chat::overview::Tab;
use crate::chat::{LinkStatus, dm_view_tests as dm, example, tests};
use crate::{RiverApp, WINDOW_SIZE, spec};

const NOW: u32 = 29_000_000;
/// The room that is open, and another one.
const OPEN: &str = "town-square";
const OTHER: &str = "rust-help";

fn message(room: &Room, key: &str, time: u32, for_me: bool) -> Message {
    let mut m = room
        .messages
        .iter()
        .rev()
        .find(|m| m.author != room.me)
        .expect("a message from someone else")
        .clone();
    m.id = room.messages.iter().map(|m| m.id).max().unwrap_or(0) + 1;
    m.key = key.to_owned();
    m.time = time;
    m.text = format!("text of {key}");
    m.md = if for_me {
        format!("[@Sam]({}:self) text of {key}", mention_scheme())
    } else {
        m.text.clone()
    };
    m.source.clone_from(&m.text);
    m.reply_to = None;
    m.reply_gone = false;
    m.edited = false;
    m
}

/// The example rooms, with nothing in them that is for the user, after `edit` changed `key`'s.
fn rooms(key: &str, edit: impl FnOnce(&mut Room)) -> Vec<Room> {
    let mut rooms = example::data().rooms;
    for r in &mut rooms {
        r.unread = 0;
        for m in &mut r.messages {
            m.md.clone_from(&m.text);
            m.reply_to = None;
        }
    }
    edit(rooms.iter_mut().find(|r| r.key == key).expect("room"));
    rooms
}

/// `rooms` with messages `(key, time after NOW - 1000, for the user)` added to `key`'s.
fn with(key: &str, add: &[(&str, u32, bool)]) -> Vec<Room> {
    rooms(key, |r| {
        for (k, t, me) in add {
            r.messages.push(message(r, k, NOW - 1000 + t, *me));
        }
    })
}

/// `rooms` with [`OTHER`] read up to its message `key`.
fn read_to(mut rooms: Vec<Room>, key: &str) -> Vec<Room> {
    let room = rooms.iter_mut().find(|r| r.key == OTHER).expect("room");
    let at = room.messages.iter().position(|m| m.key == key);
    room.read_to = Some(model::ReadTo {
        key: key.to_owned(),
        shown: at.expect("message") + 1,
    });
    rooms
}

fn show(chat: &mut Chat, rooms: Vec<Room>) {
    chat.notify_all_in(&rooms);
    chat.show_node_rooms(rooms, None, LinkStatus::Live, NOW);
}

fn node_chat() -> Chat {
    tests::node_chat().chat
}

/// `(message, read)` of every item, newest first.
fn log(chat: &Chat) -> Vec<(&str, bool)> {
    chat.inbox
        .items()
        .iter()
        .map(|i| (i.message.as_str(), i.read))
        .collect()
}

// What is recorded -------------------------------------------------------------------------

#[test]
fn the_first_look_at_a_room_goes_by_its_read_position() {
    let mut chat = node_chat();
    let all = with(
        OTHER,
        &[("old", 1, true), ("plain", 2, false), ("new", 3, true)],
    );
    show(&mut chat, read_to(all, "plain"));
    assert_eq!(log(&chat), [("new", false), ("old", true)]);
    let item = &chat.inbox.items()[0];
    assert_eq!(
        (item.room.as_str(), item.snippet.as_str()),
        (OTHER, "text of new")
    );
    assert!(!item.reply && !item.author_name.is_empty());
}

#[test]
fn a_reply_without_a_mention_is_recorded_as_a_reply() {
    let mut chat = node_chat();
    let all = rooms(OTHER, |r| {
        let mut m = message(r, "reply", NOW - 5, false);
        m.reply_to = Some(model::ReplyTo {
            message: 1,
            author: r.me,
            preview: String::new(),
        });
        r.messages.push(m);
        let mut own = message(r, "own", NOW - 4, true);
        own.author = r.me;
        r.messages.push(own);
    });
    show(&mut chat, all);
    assert_eq!(log(&chat), [("reply", false)], "not a message of your own");
    assert!(chat.inbox.items()[0].reply);
}

/// A clock running behind puts a new message before the read position, which was set before it
/// came and says nothing about it.
#[test]
fn a_backdated_message_that_arrives_later_is_unread() {
    let mut chat = node_chat();
    show(&mut chat, read_to(with(OTHER, &[("b", 9, false)]), "b"));
    let late = [("late", 1, true), ("b", 9, false)];
    show(&mut chat, read_to(with(OTHER, &late), "b"));
    assert_eq!(log(&chat), [("late", false)]);
    // One that came together with a position past it was read on another device.
    let more = [late[0], late[1], ("c", 10, true), ("d", 11, false)];
    show(&mut chat, read_to(with(OTHER, &more), "d"));
    assert_eq!(log(&chat), [("c", true), ("late", false)]);
}

#[test]
fn a_mention_outlives_the_room_dropping_it_but_not_its_author_deleting_it() {
    let mut chat = node_chat();
    show(&mut chat, with(OTHER, &[("a", 1, true), ("b", 2, true)]));
    show(&mut chat, rooms(OTHER, |_| {}));
    assert_eq!(log(&chat), [("b", false), ("a", false)], "rolled out");
    show(
        &mut chat,
        rooms(OTHER, |r| {
            r.deleted.insert("a".into());
        }),
    );
    assert_eq!(log(&chat), [("b", false)]);
}

#[test]
fn an_edit_updates_the_text_and_can_make_a_message_a_mention() {
    let mut chat = node_chat();
    show(&mut chat, with(OTHER, &[("a", 1, true), ("b", 2, false)]));
    chat.inbox.mark_read(|_| true);
    // The edit of "a" takes the mention out of it.
    let mut all = with(OTHER, &[("a", 1, false), ("b", 2, true)]);
    let room = all.iter_mut().find(|r| r.key == OTHER).unwrap();
    for m in room.messages.iter_mut().rev().take(2) {
        m.edited = true;
        m.text = format!("edited {}", m.key);
    }
    show(&mut chat, all);
    assert_eq!(log(&chat), [("b", false), ("a", true)]);
    assert_eq!(chat.inbox.items()[1].snippet, "edited a");
}

#[test]
fn the_log_keeps_the_newest_and_settles() {
    let mut chat = node_chat();
    let all = rooms(OTHER, |r| {
        for i in 0..MAX_ITEMS as u32 + 30 {
            r.messages
                .push(message(r, &format!("m{i}"), NOW - 1000 + i, true));
        }
    });
    show(&mut chat, all.clone());
    assert_eq!(chat.inbox.items().len(), MAX_ITEMS);
    assert_eq!(chat.inbox.items()[MAX_ITEMS - 1].message, "m30");
    assert!(chat.inbox.take_dirty().is_some());
    show(&mut chat, all);
    assert!(chat.inbox.take_dirty().is_none(), "nothing changed");
}

#[test]
fn a_clock_running_ahead_does_not_pin_a_mention_to_the_top() {
    let mut chat = node_chat();
    let all = rooms(OTHER, |r| {
        r.messages.push(message(r, "future", NOW + 500_000, true));
    });
    show(&mut chat, all);
    assert_eq!(chat.inbox.items()[0].time, NOW);
}

#[test]
fn leaving_a_room_forgets_its_mentions_until_it_is_joined_again() {
    let mut chat = node_chat();
    let all = with(OPEN, &[("a", 1, true)]);
    show(&mut chat, all.clone());
    chat.open_details();
    chat.ask_leave();
    chat.confirm_leave();
    assert!(log(&chat).is_empty());
    // Still listed while the node works on it.
    show(&mut chat, all.clone());
    assert!(log(&chat).is_empty());
    let rest: Vec<Room> = all.iter().filter(|r| r.key != OPEN).cloned().collect();
    show(&mut chat, rest);
    show(&mut chat, all);
    assert_eq!(log(&chat), [("a", false)], "joined again");
}

#[test]
fn a_muted_room_is_listed_and_not_counted_and_one_not_in_the_list_is_neither() {
    let mut chat = node_chat();
    let all = with(OTHER, &[("a", 1, true)]);
    show(&mut chat, all.clone());
    assert_eq!((chat.mentions().count(), chat.unread_mentions()), (1, 1));
    chat.set_mode(OTHER, NotificationMode::Muted);
    assert_eq!((chat.mentions().count(), chat.unread_mentions()), (1, 0));
    chat.set_mode(OTHER, NotificationMode::All);
    show(
        &mut chat,
        all.into_iter().filter(|r| r.key != OTHER).collect(),
    );
    assert_eq!((chat.mentions().count(), chat.unread_mentions()), (0, 0));
    assert_eq!(log(&chat).len(), 1, "a partial list loses nothing");
}

/// The room is the same one, but the person in it is not: what was for the old identity goes, and
/// what is behind the read position is not news to the new one.
#[test]
fn replacing_the_identity_drops_what_was_for_the_old_one() {
    let mut chat = node_chat();
    show(
        &mut chat,
        read_to(with(OTHER, &[("a", 1, true), ("b", 2, false)]), "b"),
    );
    assert_eq!(log(&chat).len(), 1);
    let mut all = read_to(with(OTHER, &[("a", 1, false), ("b", 2, true)]), "b");
    all.iter_mut().find(|r| r.key == OTHER).unwrap().me_full_id += 1;
    show(&mut chat, all);
    assert_eq!(log(&chat), [("b", true)]);
}

#[test]
fn a_notifications_mark_as_read_reads_the_mention_and_tells_the_node() {
    let mut s = tests::node_chat();
    show(
        &mut s.chat,
        with(OTHER, &[("a", 1, true), ("b", 2, true), ("c", 3, true)]),
    );
    s.chat.reported.clear();
    s.mark_read_through(OTHER, "b");
    assert_eq!(log(&s.chat), [("c", false), ("b", true), ("a", true)]);
    let told: Vec<_> = s.chat.reported.iter().map(|c| &c.action).collect();
    assert!(
        matches!(told[..], [crate::rooms::Action::MarkRead { up_to }] if up_to == "b"),
        "{told:?}"
    );
    // Marked again, or an older one after it: the position does not move.
    s.mark_read_through(OTHER, "b");
    s.mark_read_through(OTHER, "a");
    assert_eq!(s.chat.reported.len(), 1);
}

/// The open room counts as read here as soon as a message lands, whatever the window shows.
#[test]
fn a_notifications_mark_as_read_for_the_open_room_tells_the_node() {
    let mut s = tests::node_chat();
    s.focus_changed(true);
    show(&mut s.chat, with(OPEN, &[("a", 1, false)]));
    s.focus_changed(false);
    show(
        &mut s.chat,
        with(OPEN, &[("a", 1, false), ("b", 2, true), ("c", 3, true)]),
    );
    s.chat.reported.clear();
    // The notification was about "b", and "c" came after it.
    s.mark_read_through(OPEN, "b");
    assert_eq!(log(&s.chat), [("c", false), ("b", true)]);
    let told: Vec<_> = s.chat.reported.iter().map(|c| &c.action).collect();
    assert!(
        matches!(told[..], [crate::rooms::Action::MarkRead { up_to }] if up_to == "b"),
        "{told:?}"
    );
}

#[test]
fn mark_all_read_on_the_mentions_tab_reads_what_it_lists() {
    let mut rt = app(rooms(OPEN, |_| {}));
    rt.update(|s, _| {
        let mut all = with(OTHER, &[("a", 1, true)]);
        let design = all.iter_mut().find(|r| r.key == "design-crew").unwrap();
        let m = message(design, "m", NOW - 1, true);
        design.messages.push(m);
        show(&mut s.chat, all.clone());
        s.chat.set_mode("design-crew", NotificationMode::Muted);
        // Reconnecting: one of the rooms is not back yet.
        all.retain(|r| r.key != OTHER);
        s.chat
            .show_node_rooms(all, None, LinkStatus::Reconnecting, NOW);
    });
    chord(&mut rt, 'i');
    press(&mut rt, "inbox-tab-mentions");
    // The only one listed is in a muted room, which the count leaves out.
    assert!(
        tests::texts(&rt)
            .iter()
            .any(|t| t == "Unread only in muted rooms.")
    );
    press(&mut rt, "inbox-mentions-mark-all");
    assert_eq!(log(&rt.state.chat), [("m", true), ("a", false)]);
}

#[test]
fn mark_all_read_leaves_muted_rooms_alone() {
    let mut s = tests::node_chat();
    let mut all = with(OTHER, &[("a", 1, true)]);
    let design = all.iter_mut().find(|r| r.key == "design-crew").unwrap();
    let m = message(design, "m", NOW - 1, true);
    design.messages.push(m);
    show(&mut s.chat, all);
    s.chat.set_mode("design-crew", NotificationMode::Muted);
    s.mark_everything_read();
    assert_eq!(log(&s.chat), [("m", false), ("a", true)]);
}

// On screen --------------------------------------------------------------------------------

fn app(first: Vec<Room>) -> Runtime<RiverApp> {
    let mut s = tests::node_chat();
    s.focus_changed(true);
    show(&mut s.chat, first);
    let mut rt = tests::render(s, WINDOW_SIZE);
    rt.on_key = spec().on_key;
    rt.poll = spec().poll;
    settle(&mut rt);
    rt
}

fn settle(rt: &mut Runtime<RiverApp>) {
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
}

fn press(rt: &mut Runtime<RiverApp>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

fn chord(rt: &mut Runtime<RiverApp>, c: char) {
    rt.key(KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    settle(rt);
}

/// `n` messages after `keys`' ones, enough to push them off the screen.
fn buried(keys: &[&str], n: u32) -> Vec<Room> {
    rooms(OPEN, |r| {
        for (i, k) in keys.iter().enumerate() {
            r.messages.push(message(r, k, NOW - 1000 + i as u32, true));
        }
        for i in 0..n {
            // Ten minutes apart, so each is a row of its own.
            let m = message(r, &format!("filler-{i}"), NOW - 900 + i * 10, false);
            r.messages.push(m);
        }
    })
}

#[test]
fn a_mention_in_the_open_room_waits_for_the_window_to_come_back() {
    let mut rt = app(rooms(OPEN, |_| {}));
    rt.update(|s, _| s.focus_changed(false));
    rt.update(|s, _| show(&mut s.chat, with(OPEN, &[("a", 1, true)])));
    settle(&mut rt);
    assert_eq!(log(&rt.state.chat), [("a", false)], "nobody has seen it");
    rt.update(|s, _| s.focus_changed(true));
    settle(&mut rt);
    assert_eq!(log(&rt.state.chat), [("a", true)], "seen, and still listed");
}

#[test]
fn a_mention_seen_as_it_arrives_is_read() {
    let mut rt = app(rooms(OPEN, |_| {}));
    rt.update(|s, _| show(&mut s.chat, with(OPEN, &[("a", 1, true)])));
    settle(&mut rt);
    assert_eq!(log(&rt.state.chat), [("a", true)]);
}

#[test]
fn a_mention_glimpsed_on_the_way_through_a_room_stays_unread() {
    let mut rt = app(with(OTHER, &[("a", 1, true)]));
    rt.update(|s, _| s.chat.select(OTHER));
    for _ in 0..15 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("msg-a").is_some(), "it was drawn");
    rt.update(|s, _| s.chat.select(OPEN));
    settle(&mut rt);
    assert_eq!(log(&rt.state.chat), [("a", false)]);
    rt.update(|s, _| s.chat.select(OTHER));
    settle(&mut rt);
    assert_eq!(log(&rt.state.chat), [("a", true)]);
}

/// In a short room every row stays drawn; in a long one the history drops rows out of view, which
/// says nothing when it happens. The mention was in view when the window went away, and what came
/// then pushed it out.
#[test]
fn a_mention_pushed_off_the_screen_while_away_stays_unread() {
    for fillers in [30, 200] {
        // Drawn at each step while away, or not until the window is back (hidden in the tray).
        for drawn_away in [true, false] {
            let mut rt = app(rooms(OPEN, |_| {}));
            rt.update(|s, _| s.focus_changed(false));
            rt.update(|s, _| show(&mut s.chat, buried(&["a"], 0)));
            settle(&mut rt);
            rt.update(move |s, _| show(&mut s.chat, buried(&["a"], fillers)));
            if drawn_away {
                settle(&mut rt);
            }
            rt.update(|s, _| s.focus_changed(true));
            settle(&mut rt);
            assert_eq!(
                log(&rt.state.chat),
                [("a", false)],
                "{fillers} after it, drawn away: {drawn_away}"
            );
        }
    }
}

/// The room has been in view for long, and the mention for a frame or two.
#[test]
fn a_mention_pushed_out_as_soon_as_it_came_stays_unread() {
    for fillers in [30, 200] {
        let mut rt = app(rooms(OPEN, |_| {}));
        rt.update(|s, _| show(&mut s.chat, buried(&["a"], 0)));
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        rt.update(move |s, _| show(&mut s.chat, buried(&["a"], fillers)));
        settle(&mut rt);
        assert_eq!(log(&rt.state.chat), [("a", false)], "{fillers}");
    }
}

/// A message just past the history's end is still inside the window, behind the composer.
#[test]
fn a_mention_behind_the_composer_is_not_seen() {
    let mut behind = 0;
    for up in (0..160).step_by(20) {
        let mut rt = app(buried(&[], 30));
        let scroll = format!("history-scroll-{OPEN}");
        let end = rt.state.chat.history_pos.borrow().offset_for_test();
        let to = scroll.clone();
        rt.update(move |_, tx| tx.scroll_to_y(to, end - 5.0 - up as f32));
        settle(&mut rt);
        rt.update(|s, _| {
            let mut all = buried(&[], 30);
            let r = all.iter_mut().find(|r| r.key == OPEN).unwrap();
            r.messages.push(message(r, "end", NOW - 10, true));
            show(&mut s.chat, all);
        });
        settle(&mut rt);
        settle(&mut rt);
        let (m, _) = rt.presented("msg-end").expect("drawn");
        let (view, _) = rt.presented(&scroll).expect("drawn");
        let bottom = view[1] + view[3];
        if m[1] >= bottom {
            behind += u32::from(m[1] + m[3] <= WINDOW_SIZE.1);
            assert_eq!(
                log(&rt.state.chat),
                [("end", false)],
                "{up}: {m:?} {view:?}"
            );
        }
        rt.update(move |_, tx| tx.scroll_to_bottom(scroll));
        settle(&mut rt);
        settle(&mut rt);
        assert_eq!(log(&rt.state.chat), [("end", true)], "{up}: scrolled to it");
    }
    assert!(
        behind > 0,
        "no try put it between the history and the window's edge"
    );
}

/// Where a message is drawn is known only after the frame, so a frame or two that took long do not
/// make up the time it has to be in view.
#[test]
fn slow_frames_alone_do_not_read_a_mention() {
    let mut rt = app(rooms(OPEN, |_| {}));
    rt.update(|s, _| s.focus_changed(false));
    rt.update(|s, _| show(&mut s.chat, with(OPEN, &[("a", 1, true)])));
    settle(&mut rt);
    // Asked directly: `Runtime::frame` cuts a long frame at the wakes the app asked for.
    let chat = &mut rt.state.chat;
    for now in [100.0, 101.0, 101.0, 101.0, 102.0] {
        assert_eq!(chat.read_mentions_on_screen(true, now), (false, true));
    }
    assert_eq!(log(chat), [("a", false)]);
    assert!(chat.read_mentions_on_screen(true, 103.0).0);
    assert_eq!(log(chat), [("a", true)]);
}

/// The mention was drawn while the window was away, and another screen took the chat's place.
#[test]
fn a_mention_behind_a_setup_screen_is_not_seen() {
    let mut rt = app(rooms(OPEN, |_| {}));
    rt.update(|s, _| s.focus_changed(false));
    rt.update(|s, _| show(&mut s.chat, with(OPEN, &[("a", 1, true)])));
    settle(&mut rt);
    rt.update(|s, _| s.access = crate::Access::Connecting);
    settle(&mut rt);
    rt.update(|s, _| s.focus_changed(true));
    settle(&mut rt);
    assert_eq!(log(&rt.state.chat), [("a", false)]);
    rt.update(|s, _| s.access = crate::Access::Ready);
    settle(&mut rt);
    assert_eq!(log(&rt.state.chat), [("a", true)]);
}

/// Open `OPEN` scrolled to its top, with an unread mention at its end that was never in view.
fn reading_further_up(fillers: u32) -> Runtime<RiverApp> {
    let mut rt = app(buried(&[], fillers));
    rt.update(|_, tx| tx.scroll_to_y(format!("history-scroll-{OPEN}"), 0.0));
    settle(&mut rt);
    rt.update(move |s, _| {
        let mut all = buried(&[], fillers);
        let r = all.iter_mut().find(|r| r.key == OPEN).unwrap();
        r.messages.insert(0, message(r, "top", NOW - 9000, true));
        r.messages.push(message(r, "end", NOW - 10, true));
        show(&mut s.chat, all);
        s.chat.inbox.mark_read(|i| i.message == "top");
    });
    settle(&mut rt);
    assert_eq!(log(&rt.state.chat)[0], ("end", false), "further down");
    rt
}

/// A room is drawn at its end before it is scrolled to where it was left.
#[test]
fn coming_back_to_a_place_further_up_does_not_read_the_mention_at_the_end() {
    for fillers in [30, 200] {
        let mut rt = reading_further_up(fillers);
        rt.update(|s, _| s.chat.select(OTHER));
        settle(&mut rt);
        rt.update(|s, _| s.chat.select(OPEN));
        settle(&mut rt);
        assert_eq!(log(&rt.state.chat)[0], ("end", false), "room, {fillers}");

        let mut rt = reading_further_up(fillers);
        let mut f = dm::Fixture::new();
        f.compose(dm::PEER, dm::ME, dm::T0, b"lunch?");
        let snapshot = f.snapshot(true);
        rt.update(move |s, _| {
            s.chat.apply_dms(snapshot);
            assert!(s.chat.open_dm(OPEN, &dm::peer_key()));
        });
        settle(&mut rt);
        rt.update(|s, _| s.chat.close_dm());
        settle(&mut rt);
        assert_eq!(log(&rt.state.chat)[0], ("end", false), "thread, {fillers}");
    }
}

#[test]
fn going_to_a_mention_in_another_room_does_not_read_the_one_at_its_end() {
    for fillers in [30, 200] {
        for unread in [0, 5] {
            let mut rt = reading_further_up(fillers);
            rt.update(move |s, _| {
                s.chat.select(OTHER);
                s.chat.scroll_memory = Default::default();
                s.chat.edit_rooms(|rooms| {
                    rooms.iter_mut().find(|r| r.key == OPEN).unwrap().unread = unread;
                });
            });
            settle(&mut rt);
            rt.update(|s, _| s.chat.open_mention(OPEN, "top", std::time::Instant::now()));
            settle(&mut rt);
            assert_eq!(
                log(&rt.state.chat)[0],
                ("end", false),
                "{fillers} between, {unread} unread"
            );
        }
    }
}

// The page ---------------------------------------------------------------------------------

#[test]
fn what_arrives_in_the_covered_room_is_read_only_once_the_inbox_closes() {
    let mut rt = app(rooms(OPEN, |_| {}));
    chord(&mut rt, 'i');
    let mut news = with(OPEN, &[("a", 1, true)]);
    news.iter_mut().find(|r| r.key == OPEN).unwrap().unread = 1;
    rt.update(move |s, _| show(&mut s.chat, news));
    settle(&mut rt);
    let unread = |rt: &Runtime<RiverApp>| rt.state.chat.room().unwrap().unread;
    assert_eq!(rt.state.chat.room().unwrap().key, OPEN);
    assert_eq!(unread(&rt), 1, "the inbox covers it");
    assert_eq!(log(&rt.state.chat), [("a", false)]);
    assert!(
        rt.find(&format!("overview-row-{OPEN}")).is_some(),
        "the inbox lists it"
    );
    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    settle(&mut rt);
    assert_eq!(unread(&rt), 0);
    assert_eq!(log(&rt.state.chat), [("a", true)]);
}

#[test]
fn a_mention_covered_before_it_was_seen_stays_unread() {
    let mut rt = app(rooms(OPEN, |_| {}));
    rt.update(|s, _| show(&mut s.chat, with(OPEN, &[("a", 1, true)])));
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
    }
    assert!(rt.presented("msg-a").is_some(), "on screen");
    assert_eq!(log(&rt.state.chat), [("a", false)], "for a moment");
    chord(&mut rt, 'i');
    // Even while the history is still held as drawn.
    rt.update(|s, _| {
        for now in [100.0, 101.0, 102.0] {
            s.chat.read_mentions_on_screen(true, now);
        }
    });
    settle(&mut rt);
    assert_eq!(log(&rt.state.chat), [("a", false)]);
}

#[test]
fn a_click_on_a_mention_goes_to_it_and_leaves_the_others() {
    for fillers in [30, 200] {
        // Far enough apart that going to one does not show the other.
        let all = rooms(OPEN, |r| {
            r.messages.push(message(r, "a", NOW - 9000, true));
            for i in 0..fillers {
                let m = message(r, &format!("filler-{i}"), NOW - 8900 + i * 10, false);
                r.messages.push(m);
                if i == fillers / 2 {
                    r.messages.push(message(r, "b", NOW - 8899 + i * 10, true));
                }
            }
        });
        let mut rt = app(all);
        assert_eq!(log(&rt.state.chat), [("b", false), ("a", false)]);
        chord(&mut rt, 'i');
        assert_eq!(
            rt.state.chat.overview_tab,
            Tab::Mentions,
            "only that is new"
        );
        press(&mut rt, "inbox-mention-town-square-a");
        assert!(!rt.state.chat.overview);
        assert_eq!(log(&rt.state.chat), [("b", false), ("a", true)]);
        let (r, _) = rt.presented("msg-a").expect("the message is drawn");
        assert!(r[1] > 0.0 && r[1] < WINDOW_SIZE.1, "{fillers}: at {r:?}");
        chord(&mut rt, 'i');
        assert!(
            rt.find("inbox-mention-town-square-a").is_some(),
            "still listed"
        );
        assert!(rt.find("inbox-mention-town-square-b").is_some());
    }
}

#[test]
fn a_mention_its_room_dropped_is_shown_whole_in_the_list() {
    let mut rt = app(with(OTHER, &[("a", 1, true)]));
    rt.update(|s, _| show(&mut s.chat, rooms(OTHER, |_| {})));
    chord(&mut rt, 'i');
    press(&mut rt, "inbox-mention-rust-help-a");
    let chat = &rt.state.chat;
    assert!(chat.overview, "there is nowhere to go");
    assert_eq!(chat.overview_expanded, Some((OTHER.into(), "a".into())));
    assert_eq!(chat.room().unwrap().key, OPEN);
    assert_eq!(log(chat), [("a", true)]);
    press(&mut rt, "inbox-mention-rust-help-a");
    assert_eq!(rt.state.chat.overview_expanded, None);
}

#[test]
fn opening_a_room_from_the_unread_tab_keeps_its_other_mentions() {
    let mut all = buried(&["a", "b"], 30);
    let i = all.iter().position(|r| r.key == OPEN).unwrap();
    // The room with the mentions is not the open one.
    all[i].unread = 32;
    all.swap(0, 1);
    let mut rt = app(all);
    assert_ne!(rt.state.chat.room().unwrap().key, OPEN);
    rt.update(|s, _| s.chat.select(OPEN));
    settle(&mut rt);
    assert_eq!(rt.state.chat.unread_total(), 0, "the room is read");
    assert_eq!(
        rt.state.chat.unread_mentions(),
        2,
        "the mentions are further up"
    );
    chord(&mut rt, 'i');
    press(&mut rt, "inbox-mentions-mark-all");
    assert_eq!(log(&rt.state.chat), [("b", true), ("a", true)]);
}

#[test]
fn the_chord_opens_the_inbox_and_escape_gives_the_keyboard_back() {
    let mut rt = app(rooms(OPEN, |_| {}));
    rt.update(|s, _| s.chat.composer.focused = true);
    settle(&mut rt);
    chord(&mut rt, 'i');
    assert!(rt.state.chat.overview && !rt.state.chat.composer.focused);
    assert_eq!(rt.state.chat.overview_tab, Tab::Unread);
    // A held key repeats the chord.
    rt.update(|s, _| s.chat.inbox_chord_at = Some(std::time::Instant::now()));
    chord(&mut rt, 'i');
    assert!(rt.state.chat.overview);
    press(&mut rt, "inbox-tab-mentions");
    assert_eq!(rt.state.chat.overview_tab, Tab::Mentions);
    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    settle(&mut rt);
    assert!(!rt.state.chat.overview && rt.state.chat.composer.focused);
}

#[test]
fn unread_direct_messages_are_listed_and_open_their_thread() {
    let mut rt = app(rooms(OPEN, |_| {}));
    dm::make_peer_a_member(&mut rt);
    rt.update(|s, _| s.chat.apply_dms(dm::empty_rooms()));
    let mut f = dm::Fixture::new();
    f.compose(dm::PEER, dm::ME, dm::T0, b"lunch?");
    let snapshot = f.snapshot(true);
    rt.update(move |s, _| s.chat.apply_dms(snapshot));
    settle(&mut rt);
    chord(&mut rt, 'i');
    assert_eq!(rt.state.chat.overview_tab, Tab::Unread);
    let row = format!("overview-dm-{OPEN}-{}", dm::peer_key());
    press(&mut rt, &row);
    assert!(!rt.state.chat.overview);
    let peer = dm::peer_key();
    assert_eq!(rt.state.chat.dm.open_key(), Some((OPEN, peer.as_str())));
    assert!(rt.state.chat.unread_dms().is_empty(), "on screen, so read");
    // Muting its room takes a thread off the list.
    f.compose(dm::PEER, dm::ME, dm::T0 + 60, b"hello?");
    let snapshot = f.snapshot(true);
    rt.update(move |s, _| {
        s.chat.close_dm();
        s.chat.apply_dms(snapshot);
    });
    assert_eq!(rt.state.chat.unread_dms().len(), 1);
    rt.update(|s, _| s.chat.set_mode(OPEN, NotificationMode::Muted));
    assert!(rt.state.chat.unread_dms().is_empty());
}

#[test]
fn the_app_saves_the_inbox_and_takes_it_up_again_per_node() {
    let dir = std::env::temp_dir().join(format!("river-inbox-app-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let start = || {
        let mut s = tests::node_chat().with_inbox_in(Some(dir.clone()));
        s.focus_changed(false);
        s
    };
    let mut rt = tests::render(start(), WINDOW_SIZE);
    // No frame is drawn after it: the window is hidden.
    rt.update(|s, tx| {
        let update = crate::rooms::RoomsUpdate::Rooms {
            rooms: with(OTHER, &[("a", 1, true)]),
            open: None,
            modes: Default::default(),
            settled: Default::default(),
            status: LinkStatus::Live,
            now: NOW,
            issues: Default::default(),
            work: Default::default(),
        };
        s.apply_rooms(update, tx);
    });
    drop(rt);
    let mut s = start();
    assert_eq!(log(&s.chat), [("a", false)]);
    // Another node has rooms of its own, also one behind a tunnel at the usual address.
    let here = s.chat.node.choice.address.authority();
    s.apply_node(crate::address::NodeChoice::saved(
        crate::address::NodeAddress::parse(&here).unwrap(),
    ));
    assert!(log(&s.chat).is_empty());
    // What is read there is reported as it was here.
    s.focus_changed(true);
    s.apply_node(crate::address::NodeChoice::local());
    s.chat.sink = None;
    show(&mut s.chat, with(OPEN, &[("b", 1, false)]));
    assert!(!s.chat.reported.is_empty());
    drop(s);
    assert_eq!(log(&start().chat), [("a", false)]);
    let _ = std::fs::remove_dir_all(&dir);
}
