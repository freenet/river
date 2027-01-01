//! The chat screen driven headlessly, as a person would: pressing rows and buttons, typing.

use rune::{Env, Key, KeyEvent, Runtime};

use super::example::{EMPTY_ROOM, PRIVATE_ROOM};
use crate::rooms::{Action, Command};
use crate::{NARROW_SCENE_SIZE, RiverApp, SCENES, Setup, WINDOW_SIZE, scene_size, view};

fn connected() -> RiverApp {
    let mut s = RiverApp::detached();
    s.setup = Setup::Connected {
        version: "0.2.155".into(),
    };
    s
}

/// `connected`, with every example room an explicit `All`, for tests that count every unread
/// message (a room with no entry is mentions and replies only).
fn connected_all() -> RiverApp {
    let mut s = connected();
    let rooms = s.chat.rooms().to_vec();
    s.chat.notify_all_in(&rooms);
    s
}

pub(super) fn render(state: RiverApp, size: (f32, f32)) -> Runtime<RiverApp> {
    let env = Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = Runtime::new(state, view, size, env);
    rt.on_key = crate::spec().on_key;
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    rt
}

fn press(rt: &mut Runtime<RiverApp>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.1);
    rt.frame(0.2);
}

/// Press a control that shows only while the pointer is over its message: hover first, as a
/// person does.
fn hover_press(rt: &mut Runtime<RiverApp>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key}"));
    rt.pointer_move(x, y);
    for i in 1..30 {
        rt.frame(f64::from(i) * 0.05);
    }
    press(rt, key);
}

fn key(rt: &mut Runtime<RiverApp>, key: Key) {
    rt.key(KeyEvent {
        key,
        mods: Default::default(),
    });
    rt.frame(0.3);
}

/// Every piece of text on screen, in tree order.
pub(super) fn texts(rt: &Runtime<RiverApp>) -> Vec<String> {
    rt.elements().into_iter().filter_map(|e| e.text).collect()
}

fn shows(rt: &Runtime<RiverApp>, needle: &str) -> bool {
    texts(rt).iter().any(|t| t.contains(needle))
}

/// Whether the element keyed `key` shows at least partly inside its scroll viewport.
fn visible(rt: &Runtime<RiverApp>, key: &str) -> bool {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key))
        .is_some_and(|e| e.visible[2] > 0.0 && e.visible[3] > 0.0)
}

#[test]
fn connecting_shows_the_chat_screen() {
    let rt = render(connected(), WINDOW_SIZE);
    for part in ["rooms", "room-header", "history", "composer", "members"] {
        assert!(rt.find(part).is_some(), "missing {part}");
    }
    assert!(shows(&rt, "Town Square"));
    // Example rooms say so, and do not claim a connection.
    assert!(shows(&rt, "Example rooms, not connected to Freenet"));
    assert!(!shows(&rt, "Connected"));
    assert!(
        rt.find("notifications").is_none(),
        "the footer has no notifications switch"
    );
}

#[test]
fn the_connection_dot_follows_the_link_status() {
    use super::view::connection_pill;
    use super::{LinkStatus::*, Source};
    let p = super::style::palette();
    let words = |s| connection_pill(s, false, &p).text;
    assert_eq!(words(Source::Node(Live)), "Connected");
    assert_eq!(words(Source::Node(Loading)), "Connecting...");
    assert_eq!(words(Source::Node(Reconnecting)), "Disconnected");
    assert_eq!(
        connection_pill(Source::Node(Live), false, &p).dot,
        p.success
    );
    assert_eq!(
        connection_pill(Source::Node(Loading), false, &p).dot,
        p.warning
    );
    assert_eq!(
        connection_pill(Source::Node(Reconnecting), false, &p).dot,
        p.error
    );
    assert_eq!(
        connection_pill(Source::Example, false, &p).dot,
        p.text_muted
    );
    // Each state is on screen, with its dot and a tooltip.
    for (status, text) in [
        (Live, "Connected"),
        (Loading, "Connecting..."),
        (Reconnecting, "Disconnected"),
    ] {
        let mut s = connected();
        s.chat.source = Source::Node(status);
        let rt = render(s, WINDOW_SIZE);
        assert!(shows(&rt, text), "{text}");
        assert!(rt.find("connection-dot").is_some());
    }
}

#[test]
fn selecting_a_room_opens_its_conversation() {
    let mut rt = render(connected(), WINDOW_SIZE);
    assert!(!shows(&rt, "pushed the new mockups"));
    press(&mut rt, &format!("room-{PRIVATE_ROOM}"));
    assert_eq!(rt.state.chat.room().unwrap().key, PRIVATE_ROOM);
    assert_eq!(rt.state.chat.room().unwrap().unread, 0);
    assert!(shows(&rt, "pushed the new mockups"));
    assert!(rt.find("private-badge").is_some());
    assert!(!shows(&rt, "Release notes are at"));
    // Two days back is written as a date, so the example's calendar reaches the view.
    assert!(shows(&rt, "Wednesday, November 4"));
}

#[test]
fn ordinary_unreads_badge_a_default_room_without_raising_the_alert_total() {
    let s = connected();
    let room = s
        .chat
        .rooms()
        .iter()
        .find(|r| r.key == PRIVATE_ROOM)
        .unwrap();
    assert!(room.unread > 0);
    assert_eq!(s.chat.unread_of(room), 0, "ordinary messages do not alert");
    let badge = s.chat.badge_of(room);
    assert_eq!(
        badge.count, room.unread,
        "the badge counts every unread message"
    );
    assert!(!badge.alerts, "with no mention the badge is quiet");
    // The alerting surfaces stay with the mode: the overview leaves the room out.
    assert!(s.chat.overview_rows().iter().all(|r| r.key != PRIVATE_ROOM));
    let rt = render(s, WINDOW_SIZE);
    assert!(rt.find(&format!("room-{PRIVATE_ROOM}/unread")).is_some());
    // In All the same messages alert, so the badge is loud.
    let mut s = connected();
    s.chat
        .set_mode(PRIVATE_ROOM, crate::rooms::modes::NotificationMode::All);
    let room = s
        .chat
        .rooms()
        .iter()
        .find(|r| r.key == PRIVATE_ROOM)
        .unwrap();
    assert_eq!(s.chat.badge_of(room).count, room.unread);
    assert!(s.chat.badge_of(room).alerts);
    // A muted room still shows nothing.
    let mut s = connected();
    s.chat
        .set_mode(PRIVATE_ROOM, crate::rooms::modes::NotificationMode::Muted);
    let rt = render(s, WINDOW_SIZE);
    assert!(rt.find(&format!("room-{PRIVATE_ROOM}/unread")).is_none());
}

#[test]
fn only_the_open_room_loses_its_unread_badge() {
    let mut rt = render(connected_all(), WINDOW_SIZE);
    let badge = |room: &str| format!("room-{room}/unread");
    assert!(rt.find(&badge(PRIVATE_ROOM)).is_some());
    assert!(rt.find(&badge("rust-help")).is_some());
    press(&mut rt, &format!("room-{PRIVATE_ROOM}"));
    assert!(rt.find(&badge(PRIVATE_ROOM)).is_none());
    assert!(rt.find(&badge("rust-help")).is_some());
}

#[test]
fn the_empty_room_invites_a_first_message() {
    let mut rt = render(connected(), WINDOW_SIZE);
    press(&mut rt, &format!("room-{EMPTY_ROOM}"));
    assert!(rt.find("history-empty").is_some());
    assert!(shows(&rt, "No messages yet"));
}

#[test]
fn typing_and_pressing_return_sends_and_clears_the_composer() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let before = rt.state.chat.room().unwrap().messages.len();
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Text("Hello from the desktop".into()));
    assert_eq!(rt.state.chat.composer.text, "Hello from the desktop");
    key(&mut rt, Key::Enter);
    let room = rt.state.chat.room().unwrap();
    assert_eq!(room.messages.len(), before + 1);
    let last = room.last_message().unwrap();
    assert_eq!(last.text, "Hello from the desktop");
    assert_eq!(last.author, room.me);
    assert_eq!(rt.state.chat.composer.text, "");
    assert!(shows(&rt, "Hello from the desktop"));
}

#[test]
fn shift_return_adds_a_line_and_only_return_sends() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let before = rt.state.chat.room().unwrap().messages.len();
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Text("first".into()));
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: rune::Mods {
            shift: true,
            ..rune::Mods::default()
        },
    });
    rt.frame(0.0);
    key(&mut rt, Key::Text("second".into()));
    assert_eq!(rt.state.chat.composer.text, "first\nsecond");
    assert_eq!(
        rt.state.chat.room().unwrap().messages.len(),
        before,
        "nothing sent yet"
    );
    key(&mut rt, Key::Enter);
    let room = rt.state.chat.room().unwrap();
    assert_eq!(room.messages.len(), before + 1);
    assert_eq!(room.last_message().unwrap().text, "first\nsecond");
    assert_eq!(rt.state.chat.composer.text, "");
}

#[test]
fn a_press_on_the_composer_boxs_padding_focuses_the_editor() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let boxed = rt.find("composer-input").expect("the input row");
    // The row's own top-left padding, outside the one-line editor.
    let el = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("composer-input"))
        .unwrap();
    let (x, y) = (el.rect[0] + 3.0, el.rect[1] + 2.0);
    let _ = boxed;
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.1);
    rt.frame(0.2);
    key(&mut rt, Key::Text("hi".into()));
    assert_eq!(rt.state.chat.composer.text, "hi");
}

#[test]
fn a_long_unbroken_word_wraps_inside_the_composer() {
    // A pasted URL wider than the box: it used to run past the right edge and the caret
    // went with it, out of sight, since the box only scrolls up and down.
    for size in [WINDOW_SIZE, NARROW_SCENE_SIZE] {
        let mut rt = render(connected(), size);
        press(&mut rt, "composer-field");
        let url = format!("https://example.com/{}", "a1b2c3d4".repeat(40));
        key(&mut rt, Key::Text(url.clone()));
        for i in 1..20 {
            rt.frame(0.3 + f64::from(i) * 0.05);
        }
        assert_eq!(rt.state.chat.composer.text, url);
        let boxed = rect_of(&rt, "composer-input");
        let field = rect_of(&rt, "composer-field");
        // The field is as wide as the box whether or not its text fits, so the width check only
        // guards the layout; the height is what shows the word wrapped. Unwrapped, it stays one
        // 24-point line and the caret runs off the right edge with it.
        assert!(
            field[0] + field[2] <= boxed[0] + boxed[2] + 0.5,
            "{size:?}: the field is no wider than the box ({field:?} in {boxed:?})"
        );
        assert!(
            field[3] > 24.0 * 1.5,
            "{size:?}: the word wraps onto more lines ({field:?})"
        );
    }
}

#[test]
fn a_draft_stays_in_the_room_it_was_typed_in() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let texts_in = |rt: &Runtime<RiverApp>, key: &str| {
        rt.state
            .chat
            .rooms()
            .iter()
            .find(|r| r.key == key)
            .unwrap()
            .messages
            .iter()
            .map(|m| m.text.clone())
            .collect::<Vec<_>>()
    };
    let town_before = texts_in(&rt, "town-square");
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Text("for Town Square only".into()));
    press(&mut rt, &format!("room-{PRIVATE_ROOM}"));
    assert_eq!(rt.state.chat.composer.text, "");
    assert!(!shows(&rt, "for Town Square only"));
    // Type and send in the other room: only its own text goes, and only to it. A leaked
    // draft would arrive here as "for Town Square onlyfor Design Crew", or in Town Square.
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Text("for Design Crew".into()));
    key(&mut rt, Key::Enter);
    assert_eq!(
        texts_in(&rt, PRIVATE_ROOM).last().map(String::as_str),
        Some("for Design Crew")
    );
    assert_eq!(texts_in(&rt, "town-square"), town_before);
    press(&mut rt, "room-town-square");
    assert_eq!(rt.state.chat.composer.text, "for Town Square only");
    assert!(shows(&rt, "for Town Square only"));
}

#[test]
fn the_send_button_sends_too() {
    let mut state = connected();
    state.chat.composer.replace_text("Pressed, not typed");
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "send");
    assert_eq!(
        rt.state.chat.room().unwrap().last_message().unwrap().text,
        "Pressed, not typed"
    );
    assert!(rt.state.chat.composer.text.is_empty());
}

#[test]
fn controls_that_do_nothing_yet_say_so() {
    let rt = render(connected(), WINDOW_SIZE);
    for key in ["create-room", "enter-invite", "invite"] {
        let e = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no {key}"));
        assert_eq!(e.help.as_deref(), Some(super::view::NOT_YET), "{key}");
    }
}

#[test]
fn each_room_opens_at_its_newest_message() {
    // Two long rooms: Town Square and a copy of it.
    let mut state = connected();
    let mut copy = state.chat.rooms()[0].clone();
    copy.key = "town-square-copy".into();
    copy.name = "Town Square copy".into();
    state.chat.edit_rooms(|rooms| rooms.push(copy));
    let town = &state.chat.rooms()[0];
    let first = format!("msg-{}", town.messages[0].key);
    let last = format!("msg-{}", town.last_message().unwrap().key);
    let mut rt = render(state, WINDOW_SIZE);
    assert!(visible(&rt, &last) && !visible(&rt, &first));
    // Scroll Town Square to its top.
    let (x, y) = rt.find("history").unwrap();
    let mut t = 1.0;
    for _ in 0..40 {
        rt.wheel(x, y, 200.0);
        t += 1.0 / 60.0;
        rt.frame(t);
    }
    for _ in 0..120 {
        t += 1.0 / 60.0;
        rt.frame(t);
    }
    assert!(visible(&rt, &first), "the wheel scrolled the history up");
    // The other long room opens at its end, not at Town Square's offset.
    let (x, y) = rt.find("room-town-square-copy").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    for _ in 0..30 {
        t += 1.0 / 60.0;
        rt.frame(t);
    }
    assert_eq!(rt.state.chat.room().unwrap().key, "town-square-copy");
    assert!(visible(&rt, &last), "the newest message shows");
    assert!(!visible(&rt, &first));
}

#[test]
fn the_members_panel_toggles() {
    let mut rt = render(connected(), WINDOW_SIZE);
    assert!(rt.find("members").is_some());
    press(&mut rt, "toggle-members");
    assert!(!rt.state.chat.members_open);
    assert!(rt.find("members").is_none());
    press(&mut rt, "toggle-members");
    assert!(rt.find("members").is_some());
}

#[test]
fn a_narrow_window_leaves_out_the_members_panel() {
    let rt = render(connected(), NARROW_SCENE_SIZE);
    assert!(rt.state.chat.members_open);
    assert!(rt.find("members").is_none());
    assert!(rt.find("composer").is_some());
}

#[test]
fn a_narrow_window_opens_members_over_the_conversation() {
    let mut rt = render(connected(), NARROW_SCENE_SIZE);
    press(&mut rt, "toggle-members");
    assert!(rt.state.chat.members_overlay);
    assert!(rt.find("members-overlay").is_some());
    // The wide layout's choice is untouched.
    assert!(rt.state.chat.members_open);
    // The overlay covers the header's toggle, so it has its own close button.
    press(&mut rt, "close-members");
    assert!(!rt.state.chat.members_overlay);
    assert!(rt.find("members").is_none());
    // Pressing the dimmed conversation closes it too.
    press(&mut rt, "toggle-members");
    press(&mut rt, "members-scrim");
    assert!(!rt.state.chat.members_overlay);
    // Tab stays inside it, and Escape closes it.
    press(&mut rt, "toggle-members");
    assert!(rt.state.chat.members_overlay);
    for i in 0..8 {
        key(&mut rt, Key::Tab);
        let focused: Vec<_> = rt.elements().into_iter().filter(|e| e.focused).collect();
        if i == 0 {
            assert!(!focused.is_empty(), "Tab focuses something in the panel");
        }
        for e in focused {
            assert!(e.path.contains("members-overlay"), "Tab reached {}", e.path);
        }
    }
    key(&mut rt, Key::Escape);
    assert!(!rt.state.chat.members_overlay);
    // The room list is behind it too: a press there closes the panel and opens nothing.
    press(&mut rt, "toggle-members");
    press(&mut rt, &format!("room-{PRIVATE_ROOM}"));
    assert!(!rt.state.chat.members_overlay);
    assert_eq!(rt.state.chat.room().unwrap().key, "town-square");
}

#[test]
fn every_scene_renders() {
    for (name, apply) in SCENES {
        let mut state = RiverApp::detached();
        apply(&mut state);
        let rt = render(state, scene_size(name));
        assert!(
            rt.find("root").is_some() || rt.find("chat").is_some(),
            "{name}"
        );
        assert!(!texts(&rt).is_empty(), "{name} shows no text");
    }
}

/// The narrow scenes are rendered at the narrow size only because their names say "narrow"
/// (`scene_size`, and the matching glob in CI's render step). Check that names and layouts
/// agree, so a renamed scene cannot quietly render in the wrong layout.
#[test]
fn narrow_scenes_are_named_narrow() {
    let mut narrow = 0;
    for (name, apply) in SCENES {
        let mut state = RiverApp::detached();
        apply(&mut state);
        if !matches!(state.setup, Setup::Connected { .. }) {
            continue;
        }
        // A zoomed scene lays out at the window's size divided by the zoom, so it goes narrow
        // at a window size that is not (`zoom_makes_the_layout_narrow_like_a_smaller_window`).
        if state.chat.zoom.percent() != 100 {
            continue;
        }
        // The members overlay only exists in a narrow window.
        if state.chat.members_overlay {
            assert!(name.contains("narrow"), "{name} needs the narrow size");
        }
        let rt = render(state, scene_size(name));
        // A narrow window never puts the members panel beside the conversation.
        let beside = rt.find("members").is_some() && rt.find("members-overlay").is_none();
        let is_narrow = name.contains("narrow");
        // Only a chat screen with a room's conversation in front has a members panel: not one
        // with a direct-message thread open.
        let room_open = matches!(
            rt.state.access,
            crate::Access::Example | crate::Access::Ready
        ) && rt.state.chat.visible_room().is_some();
        assert_eq!(
            beside,
            !is_narrow && room_open && rt.state.chat.members_open,
            "{name}"
        );
        narrow += usize::from(is_narrow);
    }
    assert!(narrow > 0, "no scene shows the narrow layout");
}

#[test]
fn the_town_square_history_renders_its_parts() {
    let rt = render(connected(), WINDOW_SIZE);
    assert!(shows(&rt, "Yesterday"));
    assert!(shows(&rt, "Today"));
    // The release notes message's address is a link (`find` also finds link boxes).
    assert!(rt.find("https://freenet.org/news").is_some());
    assert!(rt.find("reply").is_some());
    assert!(rt.elements().iter().any(|e| {
        e.key
            .as_deref()
            .is_some_and(|k| k.starts_with("reaction-") && k.ends_with("-🎉"))
    }));
    assert!(rt.find("tag-owner").is_some());
}

#[test]
fn removing_the_open_room_shows_another_not_an_empty_screen() {
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.state
        .chat
        .edit_rooms(|rooms| rooms.retain(|r| r.key != "town-square"));
    // State changed outside a handler, so ask for the view to run again.
    rt.invalidate();
    rt.frame(0.5);
    rt.frame(0.6);
    assert!(rt.find("no-rooms").is_none());
    assert!(rt.find("room-header").is_some());
    let open = rt.state.chat.room().expect("a room is open").key.clone();
    assert_eq!(open, PRIVATE_ROOM);
    assert_eq!(rt.state.chat.room().unwrap().unread, 0);
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Text("still here".into()));
    key(&mut rt, Key::Enter);
    let last = rt.state.chat.room().unwrap().last_message().unwrap();
    assert_eq!(last.text, "still here");
    // With no rooms at all, the empty screen shows.
    rt.state.chat.set_rooms(Vec::new());
    rt.invalidate();
    rt.frame(0.7);
    rt.frame(0.8);
    assert!(rt.find("no-rooms").is_some());
}

/// Opening members in a narrow window, widening, typing, then narrowing again must not bring
/// the modal panel back and take the keyboard from the composer.
#[test]
fn widening_closes_the_narrow_members_panel() {
    let mut rt = render(connected(), NARROW_SCENE_SIZE);
    press(&mut rt, "toggle-members");
    assert!(rt.find("members-overlay").is_some());
    let mut t = 1.0;
    let mut settle = |rt: &mut Runtime<RiverApp>| {
        for _ in 0..4 {
            t += 1.0 / 60.0;
            rt.frame(t);
        }
    };
    rt.set_viewport(WINDOW_SIZE, 1.0);
    settle(&mut rt);
    assert!(!rt.state.chat.members_overlay);
    let (x, y) = rt.find("composer-field").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(&mut rt);
    assert!(rt.state.chat.composer.focused);
    rt.set_viewport(NARROW_SCENE_SIZE, 1.0);
    settle(&mut rt);
    assert!(rt.find("members-overlay").is_none());
    assert!(rt.state.chat.composer.focused);
    rt.key(KeyEvent {
        key: Key::Text("still typing".into()),
        mods: Default::default(),
    });
    settle(&mut rt);
    assert_eq!(rt.state.chat.composer.text, "still typing");
}

// Rooms read from the node ------------------------------------------------------------------

pub(super) fn node_chat() -> RiverApp {
    let mut s = connected();
    s.chat = super::Chat::new(
        super::Source::Node(super::LinkStatus::Live),
        Vec::new(),
        0,
        0,
        0,
    );
    s
}

pub(super) fn node_rooms(edit: impl FnOnce(&mut Vec<super::Room>)) -> Runtime<RiverApp> {
    let mut s = node_chat();
    // A window the shell has reported in front, as most tests mean.
    s.chat.set_window_front(true);
    let mut rooms = super::example::data().rooms;
    edit(&mut rooms);
    // Explicit `All`: a room with no entry is mentions and replies only, and these tests
    // look at unread badges and counts of every message.
    s.chat.notify_all_in(&rooms);
    s.chat
        .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_000);
    render(s, WINDOW_SIZE)
}

fn sent(rt: &mut Runtime<RiverApp>) -> Vec<Action> {
    sent_all(rt)
        .into_iter()
        .filter(|a| !matches!(a, Action::PreviewBan { .. }))
        .collect()
}

/// Everything the screen asked for, including what a ban confirmation asks the room.
fn sent_all(rt: &mut Runtime<RiverApp>) -> Vec<Action> {
    std::mem::take(&mut rt.state.chat.outgoing)
        .into_iter()
        .map(|c| c.action)
        .collect()
}

/// A message in the open room by its author: (key, is it mine).
fn message_of(rt: &Runtime<RiverApp>, mine: bool) -> String {
    let room = rt.state.chat.room().unwrap();
    room.messages
        .iter()
        .rev()
        .find(|m| (m.author == room.me) == mine)
        .unwrap()
        .key
        .clone()
}

#[test]
fn a_message_typed_in_a_node_room_goes_to_the_node_and_is_not_added_here() {
    let mut rt = node_rooms(|_| {});
    let room = rt.state.chat.room().unwrap().key.clone();
    let before = rt.state.chat.room().unwrap().messages.len();
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Text("hello node".into()));
    key(&mut rt, Key::Enter);
    let commands = std::mem::take(&mut rt.state.chat.outgoing);
    assert_eq!(
        commands,
        [Command {
            room,
            action: Action::Send {
                text: "hello node".into(),
                reply_to: None
            }
        }]
    );
    // The node's next update shows it; nothing is made up here meanwhile.
    assert_eq!(rt.state.chat.room().unwrap().messages.len(), before);
    assert_eq!(rt.state.chat.composer.text, "");
}

#[test]
fn a_room_the_user_cannot_send_in_says_why_and_takes_nothing() {
    let reason = "You have been banned from sending messages in this room.";
    let mut rt = node_rooms(|rooms| {
        for r in rooms {
            r.send_block = Some(reason.into());
        }
    });
    assert!(shows(&rt, reason));
    // freenet/river#1238: the reason replaces the composer; no greyed box is left.
    assert!(rt.find("composer-field").is_none());
    assert!(rt.find("composer-box").is_none());
    assert!(rt.find("send").is_none());
    assert!(rt.find("emoji").is_none());
    let notice = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("send-block"))
        .expect("the notice");
    assert_eq!(notice.opacity, 1.0, "the notice is not dimmed");
    rt.state.chat.composer.replace_text("hello");
    assert!(!rt.state.chat.send());
    let target = message_of(&rt, false);
    // No action bar either, and the actions do nothing if reached another way.
    assert!(rt.find(&format!("reply-{target}")).is_none());
    rt.state.chat.start_reply(&target);
    rt.state.chat.react(&target, "👍");
    assert!(rt.state.chat.outgoing.is_empty());
}

/// A newcomer is told above the composer what the room keeps of their messages, as the web UI
/// tells them; a member, or a newcomer who cannot send, is not.
#[test]
fn a_newcomer_is_told_the_limit_above_the_composer() {
    let note = "Newcomers keep their 2 latest messages until a member sponsors them.";
    let mut rt = node_rooms(|rooms| {
        for r in rooms {
            r.newcomer_note = Some(note.into());
        }
    });
    assert!(rt.find("newcomer-note").is_some());
    assert!(shows(&rt, note));
    for r in &mut rt.state.chat.rooms {
        r.send_block = Some("You have been banned.".into());
    }
    rt.invalidate();
    for i in 0..10 {
        rt.frame(1.0 + f64::from(i) * 0.1);
    }
    assert!(rt.find("newcomer-note").is_none());
    let members = node_rooms(|_| {});
    assert!(members.find("newcomer-note").is_none());
}

/// The newcomer's composer also says how sponsoring works, and warns before the send that
/// would drop a message; both only for a newcomer.
#[test]
fn a_newcomer_is_told_how_sponsoring_works_and_warned_before_a_drop() {
    let note = "Newcomers keep their 2 latest messages until a member sponsors them.";
    let warning = crate::rooms::outbox::SEND_WARNING;
    let mut rt = node_rooms(|rooms| {
        for r in rooms {
            r.newcomer_note = Some(note.into());
        }
    });
    assert!(rt.find("newcomer-sponsor-explainer").is_some());
    assert!(shows(&rt, crate::rooms::outbox::SPONSOR_EXPLAINER));
    assert!(
        rt.find("newcomer-send-warning").is_none(),
        "nothing to warn of yet"
    );
    for r in &mut rt.state.chat.rooms {
        r.newcomer_send_warning = Some(warning.into());
    }
    rt.invalidate();
    for i in 0..10 {
        rt.frame(1.0 + f64::from(i) * 0.1);
    }
    assert!(rt.find("newcomer-send-warning").is_some());
    assert!(shows(&rt, warning));
    // A member sees none of it.
    let members = node_rooms(|_| {});
    assert!(members.find("newcomer-sponsor-explainer").is_none());
    assert!(members.find("newcomer-send-warning").is_none());
}

#[test]
fn reply_edit_delete_and_react_become_commands() {
    let mut rt = node_rooms(|_| {});
    let theirs = message_of(&rt, false);
    let mine = message_of(&rt, true);
    // Only your own messages offer Edit and Delete.
    assert!(rt.find(&format!("edit-{theirs}")).is_none());
    assert!(rt.find(&format!("delete-{theirs}")).is_none());

    hover_press(&mut rt, &format!("reply-{theirs}"));
    assert!(rt.find("replying").is_some());
    key(&mut rt, Key::Text("agreed".into()));
    key(&mut rt, Key::Enter);
    assert_eq!(
        sent(&mut rt),
        [Action::Send {
            text: "agreed".into(),
            reply_to: Some(theirs.clone())
        }]
    );
    assert!(rt.find("replying").is_none());

    // Editing takes the composer and gives the draft back afterwards.
    rt.state.chat.composer.replace_text("my draft");
    let old = rt
        .state
        .chat
        .room()
        .unwrap()
        .message_by_key(&mine)
        .unwrap()
        .text
        .clone();
    hover_press(&mut rt, &format!("edit-{mine}"));
    assert_eq!(rt.state.chat.composer.text, old);
    rt.state.chat.composer.replace_text("fixed text");
    key(&mut rt, Key::Enter);
    assert_eq!(
        sent(&mut rt),
        [Action::Edit {
            target: mine.clone(),
            text: "fixed text".into()
        }]
    );
    assert_eq!(rt.state.chat.composer.text, "my draft");

    hover_press(&mut rt, &format!("delete-{mine}"));
    assert!(sent(&mut rt).is_empty(), "deleting asks first");
    press(&mut rt, "confirm-delete");
    assert_eq!(
        sent(&mut rt),
        [Action::Delete {
            target: mine.clone()
        }]
    );

    hover_press(&mut rt, &format!("react-{theirs}"));
    press(&mut rt, &format!("pick-{theirs}-0"));
    assert_eq!(
        sent(&mut rt),
        [Action::React {
            target: theirs.clone(),
            emoji: "👍".into()
        }]
    );
    assert!(rt.state.chat.picker.is_none());
}

fn two_message_ids(rt: &Runtime<RiverApp>) -> (String, String) {
    let ms = &rt.state.chat.room().unwrap().messages;
    (ms[ms.len() - 2].key.clone(), ms[ms.len() - 1].key.clone())
}

#[test]
fn a_press_outside_the_reaction_picker_closes_it_and_reacts_to_nothing() {
    let mut rt = node_rooms(|_| {});
    let (_, last) = two_message_ids(&rt);
    hover_press(&mut rt, &format!("react-{last}"));
    assert!(rt.state.chat.picker.is_some());
    press(&mut rt, "composer");
    assert!(rt.state.chat.picker.is_none());
    assert!(sent(&mut rt).is_empty());
    assert!(rt.find(&format!("picker-{last}")).is_none());
}

#[test]
fn escape_closes_the_reaction_picker() {
    let mut rt = node_rooms(|_| {});
    let (_, last) = two_message_ids(&rt);
    hover_press(&mut rt, &format!("react-{last}"));
    assert!(rt.state.chat.picker.is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.state.chat.picker.is_none());
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn the_react_button_of_another_message_opens_its_picker_after_the_outside_press() {
    let mut rt = node_rooms(|_| {});
    let (prev, last) = two_message_ids(&rt);
    hover_press(&mut rt, &format!("react-{last}"));
    // The press outside only closes; a second press opens the other message's picker.
    hover_press(&mut rt, &format!("react-{prev}"));
    assert!(rt.state.chat.picker.is_none());
    hover_press(&mut rt, &format!("react-{prev}"));
    assert_eq!(rt.state.chat.picker.as_deref(), Some(prev.as_str()));
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn pressing_a_reaction_toggles_it() {
    let mut rt = node_rooms(|rooms| {
        let room = &mut rooms[0];
        let me = room.me;
        let last = room.messages.len() - 1;
        room.messages[last].reactions = vec![super::Reaction {
            emoji: "🎉".into(),
            by: vec![me],
        }];
    });
    let target = rt
        .state
        .chat
        .room()
        .unwrap()
        .last_message()
        .unwrap()
        .key
        .clone();
    press(&mut rt, &format!("reaction-{target}-🎉"));
    assert_eq!(
        sent(&mut rt),
        [Action::React {
            target,
            emoji: "🎉".into()
        }]
    );
}

#[test]
fn a_message_on_its_way_and_one_that_failed_say_so() {
    let mut rt = node_rooms(|rooms| {
        let room = &mut rooms[0];
        let n = room.messages.len();
        room.messages[n - 1].author = room.me;
        room.messages[n - 1].pending = Some(super::model::Pending {
            entry: 7,
            failed: Some("Freenet refused it: too big".into()),
            retry: true,
        });
        room.messages[n - 2].author = room.me;
        room.messages[n - 2].pending = Some(super::model::Pending {
            entry: 6,
            failed: None,
            retry: false,
        });
        room.notices = vec![super::model::Notice {
            entry: 9,
            text: "Your reaction couldn't be sent. Freenet refused it: no".into(),
            retry: true,
        }];
    });
    assert!(shows(&rt, "Sending…"));
    assert!(shows(&rt, "Not sent. Freenet refused it: too big"));
    assert!(shows(&rt, "Your reaction couldn't be sent."));
    // A message on its way can't be acted on yet.
    let pending = rt
        .state
        .chat
        .room()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .key
        .clone();
    assert!(rt.find(&format!("actions-{pending}")).is_none());
    press(&mut rt, "retry-7");
    press(&mut rt, "discard-7");
    press(&mut rt, "retry-9");
    press(&mut rt, "dismiss-9");
    assert_eq!(
        sent(&mut rt),
        [
            Action::Retry { entry: 7 },
            Action::Discard { entry: 7 },
            Action::Retry { entry: 9 },
            Action::Discard { entry: 9 },
        ]
    );
}

#[test]
fn an_edit_starts_from_the_text_as_written_so_mentions_survive() {
    let token = "@[Ada](rv:0011223344556677)";
    let mut rt = node_rooms(|rooms| {
        let room = &mut rooms[0];
        let me = room.me;
        let m = room
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.author == me)
            .unwrap();
        m.text = "hi @Ada".into();
        m.source = format!("hi {token}");
    });
    let mine = message_of(&rt, true);
    rt.state.chat.start_edit(&mine);
    assert_eq!(rt.state.chat.composer.text, format!("hi {token}"));
}

#[test]
fn switching_rooms_ends_a_reply_or_edit() {
    let mut rt = node_rooms(|_| {});
    let mine = message_of(&rt, true);
    rt.state.chat.composer.replace_text("draft A");
    rt.state.chat.start_edit(&mine);
    press(&mut rt, &format!("room-{PRIVATE_ROOM}"));
    assert!(matches!(rt.state.chat.mode, super::Mode::Write));
    press(
        &mut rt,
        &format!("room-{}", super::example::data().rooms[0].key),
    );
    assert_eq!(rt.state.chat.composer.text, "draft A");
}

#[test]
fn example_rooms_reply_edit_delete_and_react_in_memory() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let theirs = message_of(&rt, false);
    let mine = message_of(&rt, true);
    rt.state.chat.start_reply(&theirs);
    rt.state.chat.composer.replace_text("a reply");
    assert!(rt.state.chat.send());
    let room = rt.state.chat.room().unwrap();
    let reply = room.last_message().unwrap();
    assert_eq!(reply.text, "a reply");
    assert_eq!(
        reply.reply_to.as_ref().map(|r| r.message),
        room.message_by_key(&theirs).map(|m| m.id)
    );
    rt.state.chat.start_edit(&mine);
    rt.state.chat.composer.replace_text("edited");
    assert!(rt.state.chat.send());
    let m = rt.state.chat.room().unwrap().message_by_key(&mine).unwrap();
    assert!(m.edited && m.text == "edited");
    rt.state.chat.react(&theirs, "👍");
    assert_eq!(
        rt.state.chat.room().unwrap().own_reaction(&theirs),
        Some("👍")
    );
    rt.state.chat.react(&theirs, "👍");
    assert_eq!(rt.state.chat.room().unwrap().own_reaction(&theirs), None);
    rt.state.chat.ask_delete(&mine);
    rt.state.chat.confirm_delete();
    assert!(
        rt.state
            .chat
            .room()
            .unwrap()
            .message_by_key(&mine)
            .is_none()
    );
    assert!(rt.state.chat.outgoing.is_empty());
}

#[test]
fn node_rooms_open_the_web_uis_room_once_and_use_the_clock() {
    let mut chat = node_chat().chat;
    let rooms = super::example::data().rooms;
    chat.show_node_rooms(
        rooms.clone(),
        Some(PRIVATE_ROOM),
        super::LinkStatus::Loading,
        3 * 1440 + 5,
    );
    assert_eq!(chat.room().unwrap().key, PRIVATE_ROOM);
    assert_eq!((chat.today, chat.day_zero, chat.now), (3, 0, 3 * 1440 + 5));
    assert_eq!(chat.source, super::Source::Node(super::LinkStatus::Loading));
    // The user moves on; a later update does not pull them back.
    let other = rooms[0].key.clone();
    chat.select(&other);
    chat.show_node_rooms(
        rooms,
        Some(PRIVATE_ROOM),
        super::LinkStatus::Live,
        3 * 1440 + 6,
    );
    assert_eq!(chat.room().unwrap().key, other);
}

#[test]
fn a_room_read_here_counts_unread_from_where_it_was_read() {
    let mut chat = node_chat().chat;
    let mut rooms = super::example::data().rooms;
    let key = PRIVATE_ROOM.to_owned();
    let i = rooms.iter().position(|r| r.key == key).unwrap();
    // The node says 2 unread; reading the room here clears them.
    rooms[i].unread = 2;
    chat.show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, 0);
    chat.select(&key);
    let other = rooms.iter().find(|r| r.key != key).unwrap().key.clone();
    chat.select(&other);
    // The next update still carries the node's stale count of 2: it is not shown again.
    chat.show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, 0);
    let unread = |c: &super::Chat| c.rooms().iter().find(|r| r.key == key).unwrap().unread;
    assert_eq!(unread(&chat), 0);
    // Two new messages from someone else, one in the same minute as the last read one.
    let room = &mut rooms[i];
    let last = room.last_message().unwrap().clone();
    let someone = room.members.iter().find(|m| m.id != room.me).unwrap().id;
    for (n, time) in [(1, last.time), (2, last.time + 1)] {
        room.messages.push(super::Message {
            id: last.id + n,
            key: format!("k{n}"),
            author: someone,
            time,
            text: "new".into(),
            source: "new".into(),
            md: String::new(),
            reply_to: None,
            reply_gone: false,
            reactions: vec![],
            edited: false,
            pending: None,
            delay_secs: None,
        });
    }
    // And one of this user's own, which is never unread.
    room.messages.push(super::Message {
        id: last.id + 3,
        key: "k3".into(),
        author: room.me,
        time: last.time + 2,
        text: "mine".into(),
        source: "mine".into(),
        md: String::new(),
        reply_to: None,
        reply_gone: false,
        reactions: vec![],
        edited: false,
        pending: None,
        delay_secs: None,
    });
    chat.show_node_rooms(rooms, None, super::LinkStatus::Live, 0);
    assert_eq!(unread(&chat), 2);
}

/// Backlog 1286. Six hours in message time.
const AHEAD: u32 = 6 * 60;

/// The example rooms with the private one ending in a message `AHEAD` of the returned clock, and
/// that room's index. Everything else in it is older than the clock.
fn rooms_with_a_future_message() -> (Vec<super::Room>, usize, u32) {
    let mut rooms = super::example::data().rooms;
    let i = rooms.iter().position(|r| r.key == PRIVATE_ROOM).unwrap();
    let now = rooms[i].messages.iter().map(|m| m.time).max().unwrap() + 10;
    add_from_other(&mut rooms[i], "future", now + AHEAD);
    rooms[i].ahead.insert("future".into());
    (rooms, i, now)
}

/// A message by someone else at `time`, put where the room's order puts it.
fn add_from_other(room: &mut super::Room, key: &str, time: u32) {
    let mut m = room
        .messages
        .iter()
        .find(|m| m.author != room.me)
        .unwrap()
        .clone();
    m.id = 9_000 + room.messages.len() as u32;
    m.key = key.into();
    m.time = time;
    let at = room.messages.partition_point(|x| x.time <= time);
    room.messages.insert(at, m);
}

#[test]
fn a_message_after_a_read_future_dated_one_counts_as_unread() {
    let mut chat = node_chat().chat;
    chat.set_window_front(true);
    let (mut rooms, i, now) = rooms_with_a_future_message();
    let newest_honest = rooms[i].messages[rooms[i].messages.len() - 2].key.clone();
    chat.show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, now);
    chat.set_at_bottom(true);
    chat.select(PRIVATE_ROOM);
    // The node is told of the newest message that is not dated ahead.
    let told: Vec<Action> = chat
        .reported
        .iter()
        .filter(|c| c.room == PRIVATE_ROOM)
        .map(|c| c.action.clone())
        .collect();
    assert_eq!(
        told,
        vec![Action::MarkRead {
            up_to: newest_honest
        }]
    );
    let other = rooms
        .iter()
        .find(|r| r.key != PRIVATE_ROOM)
        .unwrap()
        .key
        .clone();
    chat.select(&other);
    let unread = |c: &super::Chat| {
        let room = c.rooms().iter().find(|r| r.key == PRIVATE_ROOM).unwrap();
        let keys: Vec<String> = room
            .newest_unread(room.unread)
            .map(|m| m.key.clone())
            .collect();
        assert_eq!(keys.len(), room.unread);
        keys
    };
    // The node still counts the future one, which it was not told of: it was read here.
    rooms[i].unread = 1;
    chat.show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, now + 1);
    assert_eq!(unread(&chat), Vec::<String>::new());
    // Arrivals sort before it, and count.
    add_from_other(&mut rooms[i], "a1", now + 1);
    chat.show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, now + 1);
    assert_eq!(unread(&chat), ["a1"]);
    add_from_other(&mut rooms[i], "a2", now + 2);
    chat.show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, now + 2);
    assert_eq!(unread(&chat), ["a2", "a1"]);
    // Its time coming changes nothing.
    rooms[i].ahead.clear();
    chat.show_node_rooms(rooms, None, super::LinkStatus::Live, now + AHEAD + 1);
    assert_eq!(unread(&chat), ["a2", "a1"]);
}

/// A sender's clock a few seconds fast can put a message in the next minute. The room says it is
/// not dated ahead, so it is read and reported as any other.
#[test]
fn a_message_in_the_next_minute_is_reported_read_like_any_other() {
    let mut chat = node_chat().chat;
    chat.set_window_front(true);
    let (mut rooms, i, now) = rooms_with_a_future_message();
    rooms[i].messages.pop();
    rooms[i].ahead.clear();
    add_from_other(&mut rooms[i], "fast", now + 1);
    chat.show_node_rooms(rooms, None, super::LinkStatus::Live, now);
    chat.set_at_bottom(true);
    chat.select(PRIVATE_ROOM);
    let told = chat.reported.iter().rfind(|c| c.room == PRIVATE_ROOM);
    assert_eq!(
        told.map(|c| c.action.clone()),
        Some(Action::MarkRead {
            up_to: "fast".into()
        })
    );
}

/// The open room in a window that is away: what was missed stays counted when "Mark as read" is
/// pressed on a future-dated message, which is last in the room whatever came after it.
#[test]
fn mark_as_read_on_a_future_dated_message_keeps_what_the_window_missed() {
    let (mut rooms, i, now) = rooms_with_a_future_message();
    let mut s = node_chat();
    s.chat.show_node_rooms(
        rooms.clone(),
        Some(PRIVATE_ROOM),
        super::LinkStatus::Live,
        now,
    );
    add_from_other(&mut rooms[i], "a1", now);
    s.chat
        .show_node_rooms(rooms, None, super::LinkStatus::Live, now);
    s.missed = (PRIVATE_ROOM.to_owned(), 2);
    s.mark_read_through(PRIVATE_ROOM, "future");
    assert_eq!(s.missed.1, 2);
    // The newest of the others does say that nothing is left.
    s.mark_read_through(PRIVATE_ROOM, "a1");
    assert_eq!(s.missed.1, 0);
}

/// The tolerance ends inside a minute, so a message within it and one dated ahead can share that
/// minute, with an arrival between them.
#[test]
fn an_arrival_in_the_minute_of_a_future_dated_message_counts() {
    let mut chat = node_chat().chat;
    let (mut rooms, i, now) = rooms_with_a_future_message();
    let at = rooms[i].messages.len() - 1;
    rooms[i].messages[at].time = now + 1;
    let mut fast = rooms[i].messages[at].clone();
    fast.key = "fast".into();
    rooms[i].messages.insert(at, fast);
    chat.show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, now);
    chat.select(PRIVATE_ROOM);
    let other = rooms.iter().find(|r| r.key != PRIVATE_ROOM).unwrap();
    chat.select(&other.key.clone());
    let mut arrival = rooms[i].messages[at].clone();
    arrival.key = "a1".into();
    rooms[i].messages.insert(at + 1, arrival);
    chat.show_node_rooms(rooms, None, super::LinkStatus::Live, now + 1);
    let room = chat.rooms().iter().find(|r| r.key == PRIVATE_ROOM).unwrap();
    assert_eq!(room.unread, 1);
}

#[test]
fn mark_as_read_on_a_future_dated_message_reads_only_that_one() {
    let mut chat = node_chat().chat;
    let (mut rooms, i, now) = rooms_with_a_future_message();
    // The notification showed the future-dated message; `a1` arrived after it.
    add_from_other(&mut rooms[i], "a1", now);
    let shown = rooms[i].messages.len() - 2;
    rooms[i].read_to = Some(super::model::ReadTo {
        key: rooms[i].messages[shown - 1].key.clone(),
        shown,
    });
    rooms[i].unread = 2;
    let other = rooms
        .iter()
        .find(|r| r.key != PRIVATE_ROOM)
        .unwrap()
        .key
        .clone();
    chat.show_node_rooms(rooms.clone(), Some(&other), super::LinkStatus::Live, now);
    let unread = |c: &super::Chat| {
        let room = c.rooms().iter().find(|r| r.key == PRIVATE_ROOM).unwrap();
        room.newest_unread(room.unread)
            .map(|m| m.key.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(unread(&chat), ["future", "a1"]);
    assert!(chat.mark_read_through(PRIVATE_ROOM, "future"));
    assert_eq!(unread(&chat), ["a1"]);
    assert!(!chat.mark_read_through(PRIVATE_ROOM, "future"), "once");
    // The node, not told, still counts it.
    chat.show_node_rooms(rooms, None, super::LinkStatus::Live, now);
    assert_eq!(unread(&chat), ["a1"]);
    assert!(chat.mark_read_through(PRIVATE_ROOM, "a1"));
    assert_eq!(unread(&chat), Vec::<String>::new());
}

#[test]
fn no_node_rooms_says_where_rooms_come_from() {
    let rt = render(node_chat(), WINDOW_SIZE);
    assert!(rt.find("no-rooms").is_some());
    assert!(rt.find("composer").is_none());
}

#[test]
fn a_newcomer_is_offered_river_lobby_first() {
    use river_discover::start;
    let mut rt = render(node_chat(), WINDOW_SIZE);
    assert!(shows(&rt, start::WHAT_RIVER_IS));
    press(&mut rt, "no-rooms-official");
    assert_eq!(rt.take_url_requests(), [start::INVITE_FORM_URL]);
    press(&mut rt, "no-rooms-lobby");
    assert_eq!(rt.state.chat.form.open, Some(super::DialogKind::Join));
    assert_eq!(
        rt.state.chat.form.code.text,
        super::discover::card_link(start::LOBBY_OWNER_KEY)
    );
    assert!(shows(&rt, "This is River Lobby"));
    press(&mut rt, "form-submit");
    assert!(rt.state.chat.outgoing.iter().any(|c| matches!(
        &c.action,
        crate::rooms::Action::JoinByLink { room, .. }
            if bs58::encode(room.to_bytes()).into_string() == start::LOBBY_OWNER_KEY
    )));
}

#[test]
fn the_first_screens_other_ways_in_open_their_dialogs() {
    for (key, kind) in [
        ("no-rooms-create", super::DialogKind::Create),
        ("no-rooms-code", super::DialogKind::Join),
    ] {
        let mut rt = render(node_chat(), WINDOW_SIZE);
        press(&mut rt, key);
        assert_eq!(rt.state.chat.form.open, Some(kind), "{key}");
        assert_eq!(rt.state.chat.form.code.text, "");
    }
    let mut rt = render(node_chat(), WINDOW_SIZE);
    press(&mut rt, "no-rooms-discover");
    assert!(rt.state.chat.discover.open);
}

/// Nothing is offered that cannot be done yet.
#[test]
fn the_first_screen_offers_no_room_while_none_can_be_joined() {
    type Set = fn(&mut crate::rooms::Issues);
    let states: [Set; 3] = [
        |i| i.setting_up = true,
        |i| i.store_missing = true,
        |i| i.update_required = true,
    ];
    for set in states {
        let mut s = node_chat();
        set(&mut s.chat.issues);
        let rt = render(s, WINDOW_SIZE);
        assert!(rt.find("no-rooms-hint").is_some());
        for key in [
            "no-rooms-lobby",
            "no-rooms-official",
            "no-rooms-create",
            "no-rooms-code",
        ] {
            assert!(rt.find(key).is_none(), "{key}");
        }
    }
}

/// Someone who has rooms is not greeted as a newcomer while they are on their way, or when they
/// could not be read: a room joined then could be one they are already in.
#[test]
fn a_returning_user_is_not_offered_the_first_screen_before_their_rooms_are_read() {
    use crate::rooms::{Issues, OlderRooms};
    let none_offered = |rt: &Runtime<RiverApp>, title: &str| {
        assert!(shows(rt, title), "{title}");
        for key in [
            "no-rooms-lobby",
            "no-rooms-official",
            "no-rooms-create",
            "no-rooms-code",
        ] {
            assert!(rt.find(key).is_none(), "{title}: {key}");
        }
    };
    // As the app starts: nothing has come from the node, connected or not.
    for status in [super::LinkStatus::Loading, super::LinkStatus::Reconnecting] {
        let mut s = connected();
        s.chat = super::Chat::new(super::Source::Node(status), Vec::new(), 0, 0, 0);
        let mut rt = render(s, WINDOW_SIZE);
        none_offered(&rt, "Looking for your rooms");
        assert!(rt.find("no-rooms-discover").is_none());
        // An empty list arrives: a newcomer, also if the connection is then lost.
        for status in [super::LinkStatus::Loading, super::LinkStatus::Reconnecting] {
            rt.update(|s, _| {
                s.chat.show_node_rooms(Vec::new(), None, status, 29_000_000);
            });
            rt.frame(1.0 / 60.0);
            assert!(rt.find("no-rooms-lobby").is_some());
        }
    }
    for (issues, title) in [
        (
            Issues {
                older_rooms: OlderRooms::Looking,
                ..Default::default()
            },
            "Looking for your rooms",
        ),
        (
            Issues {
                older_rooms: OlderRooms::Failed,
                ..Default::default()
            },
            "Some of your rooms are missing",
        ),
        (
            Issues {
                unreadable: 1,
                ..Default::default()
            },
            "Some of your rooms are missing",
        ),
    ] {
        let mut s = node_chat();
        s.chat.issues = issues;
        assert!(!super::view::no_rooms_hint(&s.chat).contains("  "));
        none_offered(&render(s, WINDOW_SIZE), title);
    }
}

#[test]
fn what_the_node_rooms_are_missing_is_said_in_the_room_list() {
    let mut s = node_chat();
    s.chat.show_node_rooms(
        super::example::data().rooms,
        None,
        super::LinkStatus::Live,
        29_000_000,
    );
    let rt = render(s, WINDOW_SIZE);
    for key in ["not-updated", "not-following", "unreadable"] {
        assert!(rt.find(key).is_none(), "{key} with nothing to say");
    }
    let mut s = node_chat();
    s.chat.show_node_rooms(
        super::example::data().rooms,
        None,
        super::LinkStatus::Live,
        29_000_000,
    );
    s.chat.issues = crate::rooms::Issues {
        store_missing: false,
        not_updated: vec!["Town Square".into()],
        not_following: vec!["Family".into()],
        unreadable: 2,
        update_required: true,
        setting_up: false,
        older_rooms: Default::default(),
    };
    let rt = render(s, WINDOW_SIZE);
    for key in [
        "update-required",
        "not-updated",
        "not-following",
        "unreadable",
    ] {
        assert!(rt.find(key).is_some(), "{key}");
    }
}

/// An app River has moved past says so before anything else, even with no store.
#[test]
fn an_empty_list_asks_for_an_update_when_river_has_moved_on() {
    let mut chat = node_chat().chat;
    chat.issues.store_missing = true;
    chat.issues.update_required = true;
    let hint = super::view::no_rooms_hint(&chat);
    assert!(hint.contains("newer version of River"), "{hint}");
    assert!(hint.contains("Update this app"), "{hint}");
}

#[test]
fn an_empty_list_says_why_when_the_store_is_missing() {
    let mut chat = node_chat().chat;
    let usual = super::view::no_rooms_hint(&chat);
    chat.issues.store_missing = true;
    let missing = super::view::no_rooms_hint(&chat);
    assert_ne!(usual, missing);
    assert!(missing.contains("couldn't set up its storage"), "{missing}");
    // Nothing tells a new user to open River in the browser first: the app sets up the store.
    for hint in [usual, missing] {
        assert!(!hint.contains("browser first"), "{hint}");
    }
    let rt = render(
        {
            let mut s = node_chat();
            s.chat.issues.store_missing = true;
            s
        },
        WINDOW_SIZE,
    );
    assert!(rt.find("no-rooms-hint").is_some());
}

/// Markdown that `links::prepare` gives up on is shown as the plain text, end to end: the
/// message's own words, `[label](url)` brackets and all, not the unprepared markdown.
#[test]
fn a_message_that_cannot_be_made_safe_is_shown_as_plain_text() {
    let id = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    // More than the rewrite cap of links, then a spoofed one.
    let text = format!(
        "{}[freenet:{id}](https://evil.example/)",
        "<ab:c> ".repeat(60)
    );
    let rt = node_rooms(|rooms| {
        let m = rooms[0].messages.last_mut().unwrap();
        m.text = text.clone();
        m.md = text.clone();
    });
    assert!(shows(&rt, "](https://evil.example/)"), "{:?}", texts(&rt));
    // The same text, within the cap, is drawn as markdown: the label only, no brackets.
    let ok = format!("see [freenet:{id}](https://evil.example/)");
    let rt = node_rooms(|rooms| {
        let m = rooms[0].messages.last_mut().unwrap();
        m.text = ok.clone();
        m.md = ok.clone();
    });
    assert!(!shows(&rt, "](https://evil.example/)"), "{:?}", texts(&rt));
}

/// A message that is cheap as written but not once its line breaks are made hard breaks is
/// shown as plain text, never as unprepared markdown.
#[test]
fn a_message_that_stops_being_cheap_after_its_line_breaks_is_plain_text() {
    let id = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    let text = format!(
        "{}[freenet:{id}](https://evil.example/)",
        "a\n".repeat(1400)
    );
    assert!(super::markdown::is_cheap(&text));
    let rt = node_rooms(|rooms| {
        let m = rooms[0].messages.last_mut().unwrap();
        m.text = text.clone();
        m.md = text.clone();
    });
    assert!(shows(&rt, "](https://evil.example/)"), "{:?}", texts(&rt));
}

/// Images are not displayed in messages or room descriptions: every way of writing one is
/// drawn as words, never as an image (nothing is fetched, and no placeholder stands in).
#[test]
fn no_image_is_drawn_in_a_message_or_description() {
    for src in super::markdown::IMAGE_VARIANTS {
        let mut rt = node_rooms(|rooms| {
            rooms[0].description = (*src).to_owned();
            let m = rooms[0].messages.last_mut().unwrap();
            m.text = (*src).to_owned();
            m.md = (*src).to_owned();
        });
        // The room details dialog draws the whole description.
        rt.update(|s, _| s.chat.open_details());
        rt.frame(0.5);
        assert!(rt.state.chat.details.is_some(), "details open");
        let images: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| e.role == "image")
            .map(|e| e.label)
            .collect();
        assert!(images.is_empty(), "{src:?} drew {images:?}");
        // The message alone, so its words cannot come from the description: it is on screen,
        // as words.
        let rt = node_rooms(|rooms| {
            let m = rooms[0].messages.last_mut().unwrap();
            m.text = (*src).to_owned();
            m.md = (*src).to_owned();
        });
        assert!(
            !rt.elements().iter().any(|e| e.role == "image"),
            "{src:?} drew an image in the message"
        );
        if src.contains("[alt text]") && !src.contains("<![") {
            assert!(shows(&rt, "alt text"), "{src:?}: {:?}", texts(&rt));
        }
    }
    let rt = node_rooms(|rooms| {
        let m = rooms[0].messages.last_mut().unwrap();
        m.text = "see ![a cat](https://example.com/cat.png) here".into();
        m.md = m.text.clone();
    });
    // The address is drawn isolated from the text around it, as any URL in prose is.
    let drawn: Vec<String> = texts(&rt)
        .iter()
        .map(|t| t.replace(['\u{2066}', '\u{2069}'], ""))
        .collect();
    assert!(
        drawn
            .iter()
            .any(|t| t == "see a cat (https://example.com/cat.png) here"),
        "{drawn:?}"
    );
}

#[test]
fn dragging_over_a_message_selects_it_and_copy_takes_the_text() {
    let board = rune::clipboard::memory();
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.use_clipboard(&board);
    rt.frame(0.1);
    let room = rt.state.chat.room().unwrap();
    let m = room
        .messages
        .iter()
        .find(|m| m.text.contains("Updated, and the room list"))
        .unwrap();
    let key_name = format!("md-{}", m.key);
    let el = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key_name.as_str()))
        .unwrap_or_else(|| panic!("no {key_name}"));
    let (x0, y0) = (el.rect[0] + 1.0, el.rect[1] + 8.0);
    let (x1, y1) = (el.rect[0] + el.rect[2] - 1.0, el.rect[1] + el.rect[3] - 4.0);
    rt.pointer_down(x0, y0);
    rt.pointer_move((x0 + x1) / 2.0, y1);
    rt.pointer_move(x1, y1);
    rt.pointer_up(x1, y1);
    rt.frame(0.2);
    rt.key(KeyEvent {
        key: Key::Command('c'),
        mods: rune::Mods {
            cmd: true,
            ctrl: !cfg!(target_os = "macos"),
            ..rune::Mods::default()
        },
    });
    rt.frame(0.3);
    assert_eq!(
        board.text().as_deref().map(String::as_str),
        Some("Updated, and the room list loads noticeably faster for me.")
    );
}

#[test]
fn a_message_with_links_and_chips_can_be_selected() {
    let board = rune::clipboard::memory();
    let mut state = connected();
    let scene = SCENES
        .iter()
        .find(|(n, _)| *n == "chat-markdown")
        .unwrap()
        .1;
    scene(&mut state);
    let mut rt = render(state, WINDOW_SIZE);
    rt.use_clipboard(&board);
    rt.frame(0.1);
    let el = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("md-md-sample-0"))
        .expect("the sample message");
    eprintln!("rect {:?}", el.rect);
    let (x0, y0) = (el.rect[0] + 1.0, el.rect[1] + 8.0);
    let (x1, y1) = (el.rect[0] + el.rect[2] - 1.0, el.rect[1] + el.rect[3] - 4.0);
    rt.pointer_down(x0, y0);
    rt.pointer_move((x0 + x1) / 2.0, y1);
    rt.pointer_move(x1, y1);
    rt.pointer_up(x1, y1);
    rt.frame(0.2);
    rt.key(KeyEvent {
        key: Key::Command('c'),
        mods: rune::Mods {
            cmd: true,
            ctrl: !cfg!(target_os = "macos"),
            ..rune::Mods::default()
        },
    });
    rt.frame(0.3);
    let got = board.text().map(|s| s.to_string()).unwrap_or_default();
    eprintln!("copied: {got:?}");
    assert!(
        got.contains("Release notes") && got.contains("freenet.org"),
        "{got:?}"
    );
}

#[test]
fn dragging_across_messages_selects_across_them() {
    let board = rune::clipboard::memory();
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.use_clipboard(&board);
    rt.frame(0.1);
    let find = |rt: &Runtime<RiverApp>, text: &str| {
        let room = rt.state.chat.room().unwrap();
        let m = room
            .messages
            .iter()
            .find(|m| m.text.contains(text))
            .unwrap();
        let k = format!("md-{}", m.key);
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(k.as_str()))
            .unwrap()
            .rect
    };
    let a = find(&rt, "Updated, and the room list");
    let b = find(&rt, "Small thing I noticed");
    rt.pointer_down(a[0] + 2.0, a[1] + 8.0);
    rt.pointer_move(b[0] + 50.0, b[1] + 8.0);
    rt.pointer_move(b[0] + b[2] - 2.0, b[1] + b[3] - 4.0);
    rt.pointer_up(b[0] + b[2] - 2.0, b[1] + b[3] - 4.0);
    rt.frame(0.2);
    rt.key(KeyEvent {
        key: Key::Command('c'),
        mods: rune::Mods {
            cmd: true,
            ctrl: !cfg!(target_os = "macos"),
            ..rune::Mods::default()
        },
    });
    rt.frame(0.3);
    let got = board.text().map(|s| s.to_string()).unwrap_or_default();
    eprintln!("copied: {got:?}");
    assert!(
        got.contains("Updated, and the room list") && got.contains("Small thing I noticed"),
        "{got:?}"
    );
}

/// What winit gives off macOS for Ctrl+<key>: rune's `cmd` and `ctrl` both set.
#[cfg(not(target_os = "macos"))]
fn ctrl(rt: &mut Runtime<RiverApp>, key: Key, shift: bool) {
    rt.key(KeyEvent {
        key,
        mods: rune::Mods {
            shift,
            cmd: true,
            ctrl: true,
            ..rune::Mods::default()
        },
    });
    rt.frame(0.3);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn ctrl_arrows_and_ctrl_backspace_work_by_word_in_the_composer() {
    let mut rt = render(connected(), WINDOW_SIZE);
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Text("one two three".into()));
    ctrl(&mut rt, Key::Left, false);
    key(&mut rt, Key::Text("X".into()));
    assert_eq!(rt.state.chat.composer.text, "one two Xthree");
    ctrl(&mut rt, Key::Left, false);
    ctrl(&mut rt, Key::Left, false);
    ctrl(&mut rt, Key::Left, false);
    key(&mut rt, Key::Text("Y".into()));
    assert_eq!(rt.state.chat.composer.text, "Yone two Xthree");
    ctrl(&mut rt, Key::Right, false);
    key(&mut rt, Key::Text("Z".into()));
    // Forward by word goes to the start of the next word off macOS (see
    // `rune_bump::FORWARD_STOPS`), so Z lands before "two". macOS is excluded above.
    assert_eq!(rt.state.chat.composer.text, "Yone Ztwo Xthree");
    // Ctrl+Backspace deletes the word before the caret, not the line before it.
    ctrl(&mut rt, Key::Backspace, false);
    assert_eq!(rt.state.chat.composer.text, "Yone two Xthree");
    ctrl(&mut rt, Key::Backspace, false);
    assert_eq!(rt.state.chat.composer.text, "two Xthree");
    // Ctrl+Shift+Right selects by word, up to the next word's start.
    ctrl(&mut rt, Key::Right, true);
    key(&mut rt, Key::Text("!".into()));
    assert_eq!(rt.state.chat.composer.text, "!Xthree");
}

#[test]
fn the_emoji_button_opens_a_picker_that_types_into_the_composer() {
    let mut rt = render(connected(), WINDOW_SIZE);
    assert!(rt.find("emoji-panel").is_none());
    press(&mut rt, "emoji");
    assert!(rt.find("emoji-panel").is_some());
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Text("hi ".into()));
    press(&mut rt, "emoji-0-1");
    assert!(
        rt.elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some("composer-field") && e.focused),
        "the composer has the focus again"
    );
    let text = rt.state.chat.composer.text.clone();
    assert!(
        text.starts_with("hi ") && text.chars().count() == 4,
        "{text:?}"
    );
    // Another category, and the button closes the picker.
    press(&mut rt, "emoji-tab-hearts");
    press(&mut rt, "emoji");
    assert!(rt.find("emoji-panel").is_none());
}

/// The example room with `desc` as its description, drawn at `size`.
fn described(desc: &str, size: (f32, f32)) -> Runtime<RiverApp> {
    let mut state = connected();
    state
        .chat
        .edit_rooms(|rooms| rooms[0].description = desc.into());
    let mut rt = render(state, size);
    // The control follows a measurement of the line, so it may take a frame more.
    rt.frame(0.1);
    rt
}

/// The window sizes the header's description is checked at.
const DESCRIPTION_SIZES: [(f32, f32); 3] = [WINDOW_SIZE, NARROW_SCENE_SIZE, (640.0, 480.0)];

/// One line too long for any of `DESCRIPTION_SIZES`.
fn long_line() -> String {
    format!(
        "{}and the last words.",
        "Talk about anything here. ".repeat(20)
    )
}

fn description_toggle(rt: &Runtime<RiverApp>) -> Option<rune::ElementInfo> {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("description-toggle") && !e.exiting)
}

#[test]
fn a_description_of_several_lines_shows_its_first_and_a_control_for_the_rest() {
    for size in DESCRIPTION_SIZES {
        let mut rt = described(
            "[Freenet](https://freenet.org) is the place.\n\nSecond line, with `code`.",
            size,
        );
        let key = format!("description-{}", rt.state.chat.room().unwrap().key);
        assert!(rt.find(&key).is_some(), "the first line is markdown");
        assert!(!shows(&rt, "Second line"));
        let tops = |rt: &Runtime<RiverApp>| {
            ["room-title", "notification-bell", "toggle-members"].map(|key| rect_of(rt, key)[1])
        };
        let (closed, closed_tops) = (rect_of(&rt, "room-header")[3], tops(&rt));
        assert_eq!(
            closed,
            rect_of(&described("Fits.", size), "room-header")[3],
            "{size:?}: the control does not make the header taller"
        );
        let toggle = description_toggle(&rt).expect("a control");
        assert_eq!(toggle.role, "button");
        assert_eq!(toggle.label.as_deref(), Some("Show the whole description"));
        assert!(toggle.rect[2] >= 24.0 && toggle.rect[3] >= 24.0);
        press(&mut rt, "description-toggle");
        assert!(rt.find("room-details-dialog").is_none(), "{size:?}");
        assert!(shows(&rt, "Second line"), "{size:?}");
        settle(&mut rt);
        assert!(rect_of(&rt, "room-header")[3] > closed, "{size:?}");
        for (was, is) in closed_tops.into_iter().zip(tops(&rt)) {
            assert!(
                (was - is).abs() < 1.0,
                "{size:?}: the name and buttons stay put ({closed_tops:?}, {:?})",
                tops(&rt)
            );
        }
        let toggle = description_toggle(&rt).expect("a control to close it");
        assert_eq!(
            toggle.label.as_deref(),
            Some("Show less of the description")
        );
        press(&mut rt, "description-toggle");
        assert!(!shows(&rt, "Second line"), "{size:?}");
        settle(&mut rt);
        assert_eq!(rect_of(&rt, "room-header")[3], closed, "{size:?}");
    }
}

#[test]
fn one_long_line_has_the_control_and_expands_to_all_of_it() {
    let word = format!("https://freenet.org/{}", "a".repeat(400));
    // The last is drawn as plain words: a line that opens with code is not header markdown.
    let code = format!("`code` {}", long_line());
    for desc in [long_line(), word, "W".repeat(400), code] {
        for size in DESCRIPTION_SIZES {
            let mut rt = described(&desc, size);
            let shown = &desc[..12];
            assert!(description_toggle(&rt).is_some(), "{size:?} {shown}");
            let closed = rect_of(&rt, "description-open")[3];
            assert!(closed <= 24.5, "{size:?} {shown}: one line, {closed}");
            press(&mut rt, "description-toggle");
            let open = rect_of(&rt, "description-open");
            assert!(open[3] > closed + 10.0, "{size:?} {shown}: {open:?}");
            let bell = rect_of(&rt, "notification-bell");
            assert!(open[0] + open[2] <= bell[0], "{size:?} {shown}");
        }
    }
}

#[test]
fn a_description_that_fits_has_no_control() {
    for desc in [
        "",
        "Be kind.",
        "# Welcome",
        "- one item",
        "Use `code` and \u{1f600} here",
        "See [Freenet](https://freenet.org).",
        "\n\n  Padded with blank lines  \n\n",
        "Welcome\n=======",
        "`code` first",
    ] {
        for size in DESCRIPTION_SIZES {
            let rt = described(desc, size);
            assert!(description_toggle(&rt).is_none(), "{size:?} {desc:?}");
        }
    }
}

#[test]
fn the_control_follows_the_window_width() {
    let desc = "Talk about anything here, as long as it is kind. ".repeat(2);
    let mut rt = described(&desc, (1600.0, 800.0));
    assert!(description_toggle(&rt).is_none(), "it fits a wide window");
    for (size, cut) in [
        ((640.0, 480.0), true),
        ((1600.0, 800.0), false),
        ((640.0, 480.0), true),
    ] {
        rt.set_viewport(size, 1.0);
        for i in 0..4 {
            rt.frame(1.0 + f64::from(i) * 0.1);
        }
        assert_eq!(description_toggle(&rt).is_some(), cut, "{size:?}");
    }
}

#[test]
fn the_control_is_right_at_every_zoom() {
    for percent in super::zoom::STEPS {
        for (desc, cut) in [("Be kind.".to_owned(), false), (long_line(), true)] {
            let mut state = connected();
            state.chat.zoom.set(percent);
            state
                .chat
                .edit_rooms(|rooms| rooms[0].description = desc.clone());
            let mut rt = render(state, (1600.0, 1200.0));
            settle(&mut rt);
            assert_eq!(description_toggle(&rt).is_some(), cut, "{percent}% {desc}");
        }
    }
}

#[test]
fn the_whole_description_scrolls_and_leaves_room_for_the_messages() {
    let desc = format!("{}The very end.", "A paragraph of rules.\n\n".repeat(60));
    for size in [
        WINDOW_SIZE,
        NARROW_SCENE_SIZE,
        (640.0, 480.0),
        (640.0, 300.0),
    ] {
        let mut rt = described(&desc, size);
        press(&mut rt, "description-toggle");
        let header = rect_of(&rt, "room-header");
        assert!(
            header[3] <= size.1 / 2.0,
            "{size:?}: the header {header:?} leaves half the window"
        );
        let end = |rt: &Runtime<RiverApp>| {
            rt.elements().into_iter().any(|e| {
                e.text.as_deref() == Some("The very end.")
                    && e.visible[2] > 0.0
                    && e.visible[3] > 0.0
            })
        };
        assert!(!end(&rt), "{size:?}: it is longer than the header shows");
        // From the keyboard: the text is a stop of its own while it scrolls.
        assert!(tab_to(&mut rt, "description-scroll"), "{size:?}");
        key(&mut rt, Key::End);
        for i in 0..60 {
            rt.frame(1.0 + f64::from(i) * 0.05);
        }
        assert!(end(&rt), "{size:?}: End scrolls to the last line");
    }
}

/// The height of the open room's history.
fn history_h(rt: &Runtime<RiverApp>) -> f32 {
    let key = format!("history-scroll-{}", rt.state.chat.room().unwrap().key);
    rect_of(rt, &key)[3]
}

#[test]
fn the_whole_description_leaves_room_beside_a_long_draft_and_name() {
    for size in DESCRIPTION_SIZES {
        let mut rt = described(super::example::LONG_DESCRIPTION, size);
        rt.update(|s, _| {
            super::example::long_title_room(&mut s.chat, super::example::LONG_TITLE);
        });
        rt.update(|s, _| s.chat.composer.replace_text(["line"; 8].join("\n")));
        settle(&mut rt);
        press(&mut rt, "description-toggle");
        for i in 0..60 {
            rt.frame(20.0 + f64::from(i) * 0.05);
        }
        let left = history_h(&rt);
        assert!(
            left >= super::search::HISTORY_MIN_H - 1.0,
            "{size:?}: {left}"
        );
        assert!(rect_of(&rt, "description-scroll")[3] >= 50.0, "{size:?}");
    }
}

#[test]
fn the_whole_description_leaves_room_beside_the_composers_notes() {
    for (size, lines) in [
        ((640.0, 480.0), 1),
        (NARROW_SCENE_SIZE, 8),
        (WINDOW_SIZE, 8),
    ] {
        let mut state = connected();
        state.chat.edit_rooms(|rooms| {
            rooms[0].description = super::example::LONG_DESCRIPTION.into();
            rooms[0].newcomer_note = Some("A note to a newcomer. ".repeat(12));
        });
        state
            .chat
            .composer
            .replace_text(vec!["line"; lines].join("\n"));
        let mut rt = render(state, size);
        settle(&mut rt);
        assert!(rt.find("newcomer-note").is_some());
        press(&mut rt, "description-toggle");
        for i in 0..60 {
            rt.frame(20.0 + f64::from(i) * 0.05);
        }
        let left = history_h(&rt);
        assert!(
            left >= super::search::HISTORY_MIN_H - 1.0,
            "{size:?}: {left}"
        );
    }
}

#[test]
fn the_whole_description_and_the_search_panel_take_turns() {
    let mut rt = described(super::example::LONG_DESCRIPTION, (640.0, 480.0));
    press(&mut rt, "description-toggle");
    assert!(rt.find("description-scroll").is_some());
    rt.update(|s, _| assert!(s.chat.search_chord()));
    settle(&mut rt);
    assert!(rt.find("search-input").is_some());
    assert!(rt.find("description-scroll").is_none());
    assert!(history_h(&rt) >= super::search::HISTORY_MIN_H);
    press(&mut rt, "description-toggle");
    assert!(rt.state.chat.search.is_none());
    assert!(rt.find("description-scroll").is_some());
}

#[test]
fn a_press_on_the_whole_description_does_not_open_the_details() {
    // One that fits and one that scrolls.
    for desc in ["First.\n\nSecond line.", super::example::LONG_DESCRIPTION] {
        let mut rt = described(desc, WINDOW_SIZE);
        press(&mut rt, "description-toggle");
        settle(&mut rt);
        let r = rect_of(&rt, "description-scroll");
        rt.pointer_down(r[0] + 6.0, r[1] + 8.0);
        rt.pointer_up(r[0] + 6.0, r[1] + 8.0);
        rt.frame(20.0);
        assert!(rt.find("room-details-dialog").is_none(), "{desc}");
    }
}

#[test]
fn html_in_a_description_can_be_read() {
    for desc in [
        "Welcome\n\n<div>the rules</div>",
        "Welcome\n\n<!-- the rules -->",
        "Welcome\n\n</p>\nthe rules",
        "Welcome\n\n- <div>the rules</div>",
        "Welcome\n\n> <!-- the rules -->",
        "Welcome\n\nUse <the rules> here",
    ] {
        let mut rt = described(desc, WINDOW_SIZE);
        press(&mut rt, "description-toggle");
        // Words that look like addresses are drawn between invisible direction marks.
        let drawn = texts(&rt).join("\n").replace(['\u{2066}', '\u{2069}'], "");
        assert!(drawn.contains("the rules"), "{desc}");
    }
    // The room details show it too.
    let mut rt = described("Type /nick <name> to begin", WINDOW_SIZE);
    press(&mut rt, "description-open");
    let shown = texts(&rt).iter().filter(|t| t.contains("<name>")).count();
    assert_eq!(shown, 2, "in the header and in the dialog");
    // In one line that fits there is no control, so the line itself has to show it.
    let rt = described("Type /nick <name> to begin", WINDOW_SIZE);
    assert!(shows(&rt, "<name>"));
    assert!(description_toggle(&rt).is_none());
    // Links beside it still work, and an address in angle brackets is a link, not HTML.
    let mut rt = described("I <3 this\n\n<https://freenet.org/only-here>", WINDOW_SIZE);
    press(&mut rt, "description-toggle");
    press(&mut rt, "https://freenet.org/only-here");
    assert_eq!(rt.take_url_requests(), ["https://freenet.org/only-here"]);
}

#[test]
fn a_link_definition_in_a_description_can_be_read() {
    for desc in [
        "[Website]: https://river.example\nTalk here.",
        "[Website]: https://river.example",
        "`code` first\n\n[Website]: https://river.example",
        "Talk here.\n\n[Website]: https://river.example",
    ] {
        let mut rt = described(desc, WINDOW_SIZE);
        if description_toggle(&rt).is_some() {
            press(&mut rt, "description-toggle");
        }
        let drawn = texts(&rt).join("\n").replace(['\u{2066}', '\u{2069}'], "");
        assert!(drawn.contains("[Website]: https://river.example"), "{desc}");
    }
}

/// What is drawn, without the invisible direction marks put around words that look like addresses.
fn drawn(rt: &Runtime<RiverApp>) -> String {
    texts(rt).join("\n").replace(['\u{2066}', '\u{2069}'], "")
}

#[test]
fn an_indented_first_line_is_code_in_the_header() {
    let code = "**not bold** [a](https://freenet.org/only-here)";
    for indent in [
        "    ",
        "\t",
        "  \t",
        "\n\n    ",
        "\r\n     ",
        "\r    ",
        " \n\t",
    ] {
        let desc = format!("{indent}{code}");
        let rt = described(&desc, WINDOW_SIZE);
        assert!(drawn(&rt).contains(code), "{desc:?}");
        assert!(
            rt.find("https://freenet.org/only-here").is_none(),
            "{desc:?}"
        );
        assert!(description_toggle(&rt).is_none(), "{desc:?}");
    }
    // Less of an indent is only space.
    for indent in [" ", "   ", "\n   "] {
        let desc = format!("{indent}{code}");
        let rt = described(&desc, WINDOW_SIZE);
        assert!(
            rt.find("https://freenet.org/only-here").is_some(),
            "{desc:?}"
        );
    }
}

/// A description whose first line is not header markdown is drawn as the words of all its lines,
/// where links do not work: the control leads to the ones that do.
#[test]
fn a_short_description_drawn_as_words_has_the_control_for_its_links() {
    for first in [
        "```\ncode\n```",
        "| a | b |\n|---|---|\n| c | d |",
        "<b>Hi</b>",
        "![a cat](https://freenet.org/cat.png)",
        "`code` first",
        "    indented",
    ] {
        for size in DESCRIPTION_SIZES {
            let desc = format!("{first}\n\n[a](https://freenet.org/only-here)");
            let mut rt = described(&desc, size);
            assert!(description_toggle(&rt).is_some(), "{size:?} {desc:?}");
            press(&mut rt, "description-toggle");
            press(&mut rt, "https://freenet.org/only-here");
            assert_eq!(
                rt.take_url_requests(),
                ["https://freenet.org/only-here"],
                "{size:?} {desc:?}"
            );
        }
    }
}

#[test]
fn a_hidden_line_of_symbols_has_the_control() {
    for (hidden, shown) in [
        ("+++", "+++"),
        ("===", "==="),
        (r"\#", "#"),
        ("    ***", "***"),
        (r"\*\*\*", "***"),
    ] {
        let desc = format!("Welcome\n\n{hidden}");
        let mut rt = described(&desc, WINDOW_SIZE);
        assert!(description_toggle(&rt).is_some(), "{desc:?}");
        press(&mut rt, "description-toggle");
        assert!(texts(&rt).iter().any(|t| t.trim() == shown), "{desc:?}");
    }
    // Marks that draw no words hide none.
    for marks in ["---", "***", "- - -", "#", "-", ">"] {
        let desc = format!("Welcome\n\n{marks}");
        let rt = described(&desc, WINDOW_SIZE);
        assert!(description_toggle(&rt).is_none(), "{desc:?}");
    }
}

/// Markdown draws nothing for these, so the one line shows them as they are written.
#[test]
fn a_description_markdown_leaves_out_is_shown_as_written() {
    for desc in [
        "[![cat](cat.png)]: https://river.example",
        "``` the rules",
        "~~~ the rules",
        "---",
    ] {
        let rt = described(desc, WINDOW_SIZE);
        assert!(drawn(&rt).lines().any(|t| t == desc), "{desc:?}");
    }
}

/// A block marker is dropped from the one line, but only one markdown reads as a marker, and never
/// a number: a line may start with a year, a date or a telephone number.
#[test]
fn a_number_that_starts_a_description_is_shown() {
    for desc in [
        "1. Be kind",
        "2025. godina",
        "24. 12. 2025 Weihnachtsfeier",
        "5551234567. call",
        "7) seven",
        "####### seven",
    ] {
        let rt = described(desc, WINDOW_SIZE);
        assert!(drawn(&rt).lines().any(|t| t == desc), "{desc:?}");
        assert!(description_toggle(&rt).is_none(), "{desc:?}");
    }
    // Its links work.
    let mut rt = described("1. Read [a](https://freenet.org/only-here)", WINDOW_SIZE);
    press(&mut rt, "https://freenet.org/only-here");
    assert_eq!(rt.take_url_requests(), ["https://freenet.org/only-here"]);
}

/// The words of code that opens with a blank line are on the one line that shows.
#[test]
fn the_words_of_several_lines_are_one_line() {
    let costly = format!("\n\n    code\n{}", "[a] ".repeat(101));
    for desc in ["```\n\ncode\nmore\n```", "`code`\rmore", costly.as_str()] {
        let rt = described(desc, WINDOW_SIZE);
        assert!(
            drawn(&rt).lines().any(|t| t.starts_with("code ")),
            "{desc:?}"
        );
        assert!(description_toggle(&rt).is_some(), "{desc:?}");
    }
}

/// Words that markdown leaves out of a description of several lines never take the control away.
#[test]
fn words_markdown_leaves_out_have_the_control() {
    for desc in [
        "``` the rules\ncode\n```",
        "Welcome\n\n``` the rules\n```",
        "a | b\n--|--\n1 | 2 | 3",
        "| a |\n|---|\n| 1 | 2 |",
        "`code`\n\n[![cat](cat.png)]: https://river.example",
        "Welcome\n\n[![cat](cat.png)]: https://river.example",
    ] {
        let rt = described(desc, WINDOW_SIZE);
        assert!(description_toggle(&rt).is_some(), "{desc:?}");
    }
}

/// A message drawn without its HTML shows the address a tag splits, so it is no link to
/// another site.
#[test]
fn a_message_cannot_name_one_site_and_open_another_with_html() {
    for label in ["paypal.com<b></b>/login", "https:<!---->//paypal.com/login"] {
        let mut state = connected();
        state.chat.edit_rooms(|rooms| {
            if let Some(m) = rooms[0].messages.last_mut() {
                m.md = format!("Go to [{label}](https://evil.example/)");
            }
        });
        let rt = render(state, WINDOW_SIZE);
        assert!(rt.find("https://evil.example/").is_none(), "{label}");
        let drawn = texts(&rt).join("\n").replace(['\u{2066}', '\u{2069}'], "");
        assert!(drawn.contains("paypal.com/login"), "{label}");
    }
}

/// A description drawn with its HTML as text shows the address inside a comment or tag, so
/// `prepare_showing_html` must be used and the link is removed (in the header and details).
#[test]
fn a_description_cannot_name_one_site_and_open_another_with_html() {
    for label in [
        "<!-- https://paypal.com/login -->",
        "paypal.com<b></b>/login",
    ] {
        let desc = format!("Welcome\n\n[{label}](https://evil.example/)");
        let mut rt = described(&desc, WINDOW_SIZE);
        press(&mut rt, "description-toggle");
        assert!(
            rt.find("https://evil.example/").is_none(),
            "header: {label}"
        );
        let drawn = texts(&rt).join("\n").replace(['\u{2066}', '\u{2069}'], "");
        assert!(drawn.contains(label), "header: {label}");

        let mut rt = described(&desc, WINDOW_SIZE);
        press(&mut rt, "description-open");
        assert!(
            rt.find("https://evil.example/").is_none(),
            "details: {label}"
        );
        let drawn = texts(&rt).join("\n").replace(['\u{2066}', '\u{2069}'], "");
        assert!(drawn.contains(label), "details: {label}");
    }
}

#[test]
fn the_control_follows_the_room_and_its_edits() {
    let mut rt = described(&long_line(), WINDOW_SIZE);
    let rooms: Vec<String> = rt
        .state
        .chat
        .rooms()
        .iter()
        .map(|r| r.key.clone())
        .collect();
    let mut now = 1.0;
    let mut check = |rt: &mut Runtime<RiverApp>, cut: bool, what: &str| {
        for _ in 0..4 {
            now += 0.1;
            rt.frame(now);
        }
        assert_eq!(description_toggle(rt).is_some(), cut, "{what}");
    };
    check(&mut rt, true, "long");
    rt.update(|s, _| s.chat.select(&rooms[1]));
    check(&mut rt, false, "another room, short");
    rt.update(|s, _| s.chat.select(&rooms[0]));
    check(&mut rt, true, "back");
    rt.update(|s, _| {
        s.chat
            .edit_rooms(|rooms| rooms[0].description = "Short.".into())
    });
    check(&mut rt, false, "edited to a short one");
    rt.update(|s, _| {
        s.chat
            .edit_rooms(|rooms| rooms[0].description = long_line())
    });
    check(&mut rt, true, "edited to a long one");
}

#[test]
fn the_control_is_reached_and_pressed_from_the_keyboard() {
    let mut rt = described("First.\n\nSecond line.", WINDOW_SIZE);
    assert!(tab_to(&mut rt, "description-toggle"));
    key(&mut rt, Key::Text(" ".into()));
    rt.frame(0.4);
    assert!(shows(&rt, "Second line."));
    assert!(description_toggle(&rt).unwrap().focused, "it keeps focus");
    key(&mut rt, Key::Text(" ".into()));
    rt.frame(0.5);
    assert!(!shows(&rt, "Second line."));
}

#[test]
fn links_open_in_the_whole_description() {
    let mut rt = described(
        "First.\n\n- Read [Freenet](https://freenet.org/only-here) first.",
        WINDOW_SIZE,
    );
    press(&mut rt, "description-toggle");
    press(&mut rt, "https://freenet.org/only-here");
    assert_eq!(rt.take_url_requests(), ["https://freenet.org/only-here"]);
    assert!(rt.find("room-details-dialog").is_none());
}

#[test]
fn the_whole_description_closes_with_the_room_and_makes_way_for_the_emoji_picker() {
    let mut rt = described("First.\n\nSecond line.", WINDOW_SIZE);
    let rooms: Vec<String> = rt
        .state
        .chat
        .rooms()
        .iter()
        .map(|r| r.key.clone())
        .collect();
    press(&mut rt, "description-toggle");
    assert!(shows(&rt, "Second line."));
    rt.update(|s, _| s.chat.select(&rooms[1]));
    rt.frame(0.5);
    rt.update(|s, _| s.chat.select(&rooms[0]));
    rt.frame(0.6);
    rt.frame(0.7);
    assert!(!shows(&rt, "Second line."), "one line again on return");
    press(&mut rt, "description-toggle");
    assert!(shows(&rt, "Second line."));
    press(&mut rt, "emoji");
    assert!(rt.find("emoji-panel").is_some());
    assert!(!shows(&rt, "Second line."), "the picker needs the height");
    press(&mut rt, "description-toggle");
    assert!(shows(&rt, "Second line."));
    assert!(rt.find("emoji-panel").is_none());
}

#[test]
fn a_description_that_starts_with_a_blank_line_still_shows() {
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        rooms[0].description = "\n\nThe actual description".into();
    });
    let rt = render(state, WINDOW_SIZE);
    assert!(shows(&rt, "The actual description"));
}

#[test]
fn escape_closes_the_emoji_picker() {
    let mut rt = render(connected(), WINDOW_SIZE);
    press(&mut rt, "emoji");
    assert!(rt.find("emoji-panel").is_some());
    press(&mut rt, "emoji-0-0");
    key(&mut rt, Key::Escape);
    assert!(rt.find("emoji-panel").is_none());
}

#[test]
fn the_reaction_picker_goes_when_the_room_stops_taking_reactions() {
    let mut rt = node_rooms(|_| {});
    let (_, last) = two_message_ids(&rt);
    hover_press(&mut rt, &format!("react-{last}"));
    assert!(rt.find(&format!("picker-{last}")).is_some());
    // The tests module is a child of `chat`, so it reaches the private room list.
    for r in &mut rt.state.chat.rooms {
        r.send_block = Some("You have been banned.".into());
    }
    // State changed outside an event: tell the runtime to build the view again.
    rt.invalidate();
    for i in 0..10 {
        rt.frame(1.0 + f64::from(i) * 0.1);
    }
    assert!(rt.find(&format!("picker-{last}")).is_none());
}

fn rect_of(rt: &Runtime<RiverApp>, key: &str) -> [f32; 4] {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
        .unwrap_or_else(|| panic!("no element {key}"))
        .rect
}

#[test]
fn the_reaction_picker_stays_in_the_window_and_off_its_own_toolbar() {
    for size in [WINDOW_SIZE, NARROW_SCENE_SIZE, (480.0, 720.0)] {
        let mut s = node_chat();
        let rooms = super::example::data().rooms;
        s.chat
            .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_000);
        let mut rt = render(s, size);
        let (_, last) = two_message_ids(&rt);
        hover_press(&mut rt, &format!("react-{last}"));
        let pk = rect_of(&rt, &format!("picker-{last}"));
        let bar = rect_of(&rt, &format!("actions-{last}"));
        eprintln!("{size:?} picker {pk:?} bar {bar:?}");
        assert!(pk[0] >= 0.0 && pk[1] >= 0.0, "{size:?} {pk:?}");
        assert!(
            pk[0] + pk[2] <= size.0 + 0.5 && pk[1] + pk[3] <= size.1 + 0.5,
            "{size:?} {pk:?}"
        );
        let overlap = pk[0] < bar[0] + bar[2]
            && bar[0] < pk[0] + pk[2]
            && pk[1] < bar[1] + bar[3]
            && bar[1] < pk[1] + pk[3];
        assert!(!overlap, "{size:?} picker {pk:?} covers toolbar {bar:?}");
    }
}

// The member info dialog ----------------------------------------------------------------------

/// Run frames long enough for a dialog's opening or closing motion to finish.
fn settle(rt: &mut Runtime<RiverApp>) {
    for i in 1..=30 {
        rt.frame(10.0 + f64::from(i) * 0.05);
    }
}

/// CI draws a scene until it settles, by when the history has said where it stands: the scene of
/// the Latest button has to be scrolled away from the newest message, not only say so.
#[test]
fn the_latest_scene_still_shows_the_button_once_it_settles() {
    let (name, apply) = SCENES
        .iter()
        .find(|(name, _)| *name == "chat-latest")
        .expect("the scene");
    let mut state = RiverApp::detached();
    apply(&mut state);
    let mut rt = render(state, scene_size(name));
    for i in 1..=10 {
        rt.update(|s, tx| {
            s.sync_unread(tx);
        });
        rt.frame(f64::from(i) * 0.05);
    }
    assert!(rt.find("latest").is_some());
}

/// The `uid` of the open room's member called `name`.
fn uid_of(rt: &Runtime<RiverApp>, name: &str) -> String {
    let room = rt.state.chat.room().unwrap();
    room.members
        .iter()
        .find(|m| m.nickname == name)
        .unwrap_or_else(|| panic!("no member {name}"))
        .uid
        .clone()
}

fn open_member(rt: &mut Runtime<RiverApp>, name: &str) {
    let id = rt
        .state
        .chat
        .room()
        .unwrap()
        .member_by_uid(&uid_of(rt, name))
        .unwrap()
        .id;
    press(rt, &format!("member-{id}"));
}

#[test]
fn clicking_a_member_opens_their_info() {
    let mut rt = render(connected(), WINDOW_SIZE);
    assert!(rt.find("member-info-dialog").is_none());
    open_member(&mut rt, "Jonas");
    assert!(rt.find("member-info-dialog").is_some());
    assert_eq!(rt.state.chat.member_modal, Some(uid_of(&rt, "Jonas")));
    assert!(shows(&rt, "Member info"));
    assert!(shows(&rt, "Jonas"));
    assert!(shows(&rt, "Member ID"));
    // Jonas was invited by the owner, whose name opens the owner's own dialog.
    assert!(shows(&rt, "Invited by"));
    assert!(rt.find("member-inviter").is_some());
    assert!(rt.find("member-tag-owner").is_none());
    assert!(rt.find("member-tag-you").is_none());
    assert!(rt.find("member-tag-impersonation").is_none());
    press(&mut rt, "member-inviter");
    assert_eq!(rt.state.chat.member_modal, Some(uid_of(&rt, "Maya Chen")));
    assert!(rt.find("member-tag-owner").is_some());
}

#[test]
fn a_member_row_opens_from_the_keyboard() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let id = rt
        .state
        .chat
        .room()
        .unwrap()
        .member_by_uid(&uid_of(&rt, "Jonas"))
        .unwrap()
        .id;
    let want = format!("member-{id}");
    let mut reached = false;
    for _ in 0..80 {
        key(&mut rt, Key::Tab);
        if rt
            .elements()
            .into_iter()
            .any(|e| e.focused && e.key.as_deref() == Some(want.as_str()))
        {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab never reached {want}");
    // Space presses a focused button, as it does every button in the app.
    key(&mut rt, Key::Text(" ".into()));
    assert_eq!(rt.state.chat.member_modal, Some(uid_of(&rt, "Jonas")));
}

#[test]
fn escape_closes_the_member_dialog() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_member(&mut rt, "Jonas");
    assert!(rt.find("member-info-dialog").is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.find("member-info-dialog").is_none());
    assert!(rt.state.chat.member_modal.is_none());
}

#[test]
fn the_owner_and_you_are_tagged() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_member(&mut rt, "Maya Chen");
    assert!(rt.find("member-tag-owner").is_some());
    assert!(shows(&rt, "Room Owner"));
    assert!(shows(&rt, "N/A (Room Owner)"));
    assert!(rt.find("member-tag-impersonation").is_none());
    key(&mut rt, Key::Escape);
    open_member(&mut rt, "Sam Rivers");
    assert!(rt.find("member-tag-you").is_some());
    assert!(rt.find("member-tag-owner").is_none());
    // Nothing to message or moderate in yourself.
    assert!(rt.find("member-dm").is_none());
}

#[test]
fn the_members_dialog_offers_message_and_leaves_moderation_to_the_rooms_own_gate() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_member(&mut rt, "Jonas");
    let e = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("member-dm"))
        .expect("no member-dm");
    // The Message button opens the member's conversation, so it is not shown unavailable.
    assert_ne!(e.help.as_deref(), Some(super::view::NOT_YET));
    // The web dialog has no Mention button; mentions come from the composer.
    assert!(rt.find("member-mention").is_none());
    // Sam did not invite Jonas, so Sam has no say over him.
    assert!(rt.find("member-ban").is_none());
    key(&mut rt, Key::Escape);
    // The owner moderates everyone but themselves.
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let me = rooms[0].me;
        for m in &mut rooms[0].members {
            m.role = if m.id == me {
                super::model::Role::Owner
            } else {
                super::model::Role::Member
            };
        }
    });
    let mut rt = render(state, WINDOW_SIZE);
    open_member(&mut rt, "Jonas");
    // The room offers no Ban here (example rooms carry no authority), so none is shown.
    assert!(rt.find("member-ban").is_none());
    // Deputize is real: it works, so it does not say it is not available yet.
    let e = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("member-deputize"))
        .expect("no member-deputize");
    assert_ne!(e.help.as_deref(), Some(super::view::NOT_YET));
    assert!(!dimmed(&rt, "member-deputize"), "Deputize is usable");
    assert!(rt.find("member-tag-invited-by-you").is_some());
}

#[test]
fn the_dialog_closes_when_the_room_changes() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_member(&mut rt, "Jonas");
    assert!(rt.find("member-info-dialog").is_some());
    rt.update(|s, _| s.chat.select(PRIVATE_ROOM));
    settle(&mut rt);
    assert!(rt.state.chat.member_modal.is_none());
    assert!(rt.find("member-info-dialog").is_none());
    assert_eq!(rt.state.chat.room().unwrap().key, PRIVATE_ROOM);
}

#[test]
fn a_name_that_imitates_the_owner_is_warned_about() {
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let owner = room
            .members
            .iter()
            .find(|m| m.role == super::model::Role::Owner)
            .unwrap()
            .id;
        // Cyrillic "а" for the first "a", and an invisible character.
        for (id, name) in [
            (91, "M\u{0430}ya Chen"),
            (92, "Maya\u{200B} Chen"),
            (93, "Maya Chen2"),
        ] {
            let mut m = super::model::Member::new(id, name, super::model::Role::Member);
            m.invited_by = Some(owner);
            room.members.push(m);
        }
    });
    let mut rt = render(state, WINDOW_SIZE);
    for (uid, warned) in [("91", true), ("92", true), ("93", false)] {
        rt.state.chat.open_member(uid);
        rt.invalidate();
        settle(&mut rt);
        assert_eq!(
            rt.find("member-tag-impersonation").is_some(),
            warned,
            "member {uid}"
        );
        assert_eq!(
            rt.find("member-impersonation").is_some(),
            warned,
            "member {uid}"
        );
        if warned {
            assert!(shows(&rt, "NOT the room owner"));
            assert!(shows(&rt, "Resembles:"));
        }
        key(&mut rt, Key::Escape);
        settle(&mut rt);
    }
    // The real owner is not accused of imitating themselves.
    open_member(&mut rt, "Maya Chen");
    assert!(rt.find("member-tag-impersonation").is_none());
}

/// The web UI's `member-list-impersonation-warning` and `message-author-impersonation-warning`:
/// the member list row and the author line of a member whose name imitates the owner's.
#[test]
fn a_look_alike_name_is_warned_about_in_the_list_and_on_their_messages() {
    let mut state = connected();
    let mut impostor = 0;
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let owner = room
            .members
            .iter()
            .find(|m| m.role == super::model::Role::Owner)
            .unwrap()
            .id;
        // Cyrillic "а" for the first "a".
        let mut m = super::model::Member::new(91, "M\u{0430}ya Chen", super::model::Role::Member);
        m.invited_by = Some(owner);
        impostor = m.id;
        room.members.push(m);
        let mid = room.messages.last().map_or(0, |m| m.id) + 1;
        room.messages.push(super::model::Message {
            id: mid,
            key: "impostor-msg".into(),
            author: impostor,
            time: room.messages.last().map_or(0, |m| m.time) + 1,
            text: "hello".into(),
            source: String::new(),
            md: String::new(),
            reply_to: None,
            reply_gone: false,
            reactions: Vec::new(),
            edited: false,
            pending: None,
            delay_secs: None,
        });
    });
    let rt = render(state, WINDOW_SIZE);
    let info = |rt: &Runtime<RiverApp>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} is not drawn"))
    };
    // The list row and the author line carry the web UI's sentence as tooltip and as the sign's
    // accessible label.
    for key in [
        format!("member-impersonation-{impostor}"),
        "author-impersonation-sign-impostor-msg".to_owned(),
    ] {
        let e = info(&rt, &key);
        assert_eq!(e.help.as_deref(), Some(super::member_modal::IMPERSONATION));
        assert_eq!(e.label.as_deref(), Some(super::member_modal::IMPERSONATION));
    }
    // A screen reader reads the row's label, so the warning is in it.
    let row = info(&rt, &format!("member-{impostor}"));
    assert_eq!(
        row.label.as_deref(),
        Some("Member info: M\u{0430}ya Chen, Impersonation warning")
    );
    assert!(shows(&rt, "Similar name"));
    // Nobody else is accused: not the real owner, not their other members.
    let room = rt.state.chat.room().unwrap();
    for m in room.members.iter().filter(|m| m.id != impostor) {
        assert!(
            rt.find(&format!("member-impersonation-{}", m.id)).is_none(),
            "{}",
            m.nickname
        );
    }
    let warned = rt
        .elements()
        .into_iter()
        .filter(|e| {
            e.key
                .as_deref()
                .is_some_and(|k| k.starts_with("author-impersonation-sign-"))
        })
        .count();
    assert_eq!(warned, 1, "only the impostor's message group");
}

/// A member imitating a deputy gets the deputy sentence on the row, and the deputy is not
/// accused. `Role::Deputy` is only set for a member with a badge (`rooms/room.rs`), the set the
/// web UI protects.
#[test]
fn a_name_that_imitates_a_deputy_is_warned_about_in_the_list() {
    use super::model::{Appointer, Member, Role};
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let mut d = Member::new(91, "Zed", Role::Deputy);
        d.invited_by = Some(12);
        d.deputized_by = vec![Appointer::Owner];
        d.can_ban_you = Some(true);
        room.members.push(d);
        let mut imp = Member::new(92, "Z\u{0435}d", Role::Member);
        imp.invited_by = Some(12);
        room.members.push(imp);
    });
    let rt = render(state, WINDOW_SIZE);
    let tip = |id: u32| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(format!("member-impersonation-{id}").as_str()))
            .and_then(|e| e.help)
    };
    assert_eq!(
        tip(92).as_deref(),
        Some(super::member_modal::IMPERSONATION_DEPUTY)
    );
    // The deputy and the imitator are both Zed to the fold, but a deputy is not the imitator of
    // a plain member.
    assert_eq!(tip(91).as_deref(), None);
}

#[test]
fn a_member_who_leaves_closes_the_dialog_for_good() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_member(&mut rt, "Jonas");
    let jonas = rt
        .state
        .chat
        .room()
        .unwrap()
        .member_by_uid(&uid_of(&rt, "Jonas"))
        .unwrap()
        .clone();
    rt.update(|s, _| {
        s.chat
            .edit_rooms(|rooms| rooms[0].members.retain(|m| m.nickname != "Jonas"));
    });
    settle(&mut rt);
    assert!(rt.state.chat.member_modal.is_none());
    assert!(rt.find("member-info-dialog").is_none());
    // They come back, and the dialog does not.
    rt.update(|s, _| {
        s.chat.edit_rooms(|rooms| rooms[0].members.push(jonas));
    });
    settle(&mut rt);
    assert!(rt.state.chat.member_modal.is_none());
    assert!(rt.find("member-info-dialog").is_none());
}

#[test]
fn an_invite_cycle_or_a_missing_inviter_still_renders() {
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let owner = room
            .members
            .iter()
            .find(|m| m.role == super::model::Role::Owner)
            .unwrap()
            .id;
        let mut a = super::model::Member::new(81, "Ann", super::model::Role::Member);
        let mut b = super::model::Member::new(82, "Bo", super::model::Role::Member);
        let mut c = super::model::Member::new(83, "Cy", super::model::Role::Member);
        a.invited_by = Some(82);
        b.invited_by = Some(81);
        c.invited_by = Some(83);
        let mut d = super::model::Member::new(84, "Di", super::model::Role::Member);
        d.invited_by = Some(9999);
        room.members.extend([a, b, c, d]);
        // The viewer is invited through the cycle, so the walk must end.
        room.members
            .iter_mut()
            .find(|m| m.id == room.me)
            .unwrap()
            .invited_by = Some(81);
        let _ = owner;
    });
    let mut rt = render(state, WINDOW_SIZE);
    for name in ["Ann", "Bo", "Cy", "Di"] {
        open_member(&mut rt, name);
        assert!(rt.find("member-info-dialog").is_some(), "{name}");
        key(&mut rt, Key::Escape);
        settle(&mut rt);
    }
    open_member(&mut rt, "Di");
    assert!(shows(&rt, "Unknown"), "a missing inviter is Unknown");
}

#[test]
fn the_copy_buttons_copy_the_id_and_the_key() {
    let board = rune::clipboard::memory();
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        for m in &mut rooms[0].members {
            m.key = format!("key-of-{}", m.uid);
        }
    });
    let env = Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = Runtime::new(state, view, WINDOW_SIZE, env);
    rt.use_clipboard(&board);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    open_member(&mut rt, "Jonas");
    let uid = uid_of(&rt, "Jonas");
    press(&mut rt, "member-id-copy");
    assert_eq!(
        board.text().as_deref().map(String::as_str),
        Some(uid.as_str())
    );
    press(&mut rt, "member-vk-copy");
    assert_eq!(
        board.text().as_deref().map(String::as_str),
        Some(format!("key-of-{uid}").as_str())
    );
}

#[test]
fn a_long_unbroken_name_stays_inside_the_dialog() {
    let long = "W".repeat(48);
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let owner = room
            .members
            .iter()
            .find(|m| m.role == super::model::Role::Owner)
            .unwrap()
            .id;
        let mut m = super::model::Member::new(85, long.clone(), super::model::Role::Member);
        m.invited_by = Some(owner);
        m.key = "k".repeat(60);
        let mut kid = super::model::Member::new(86, "Kid", super::model::Role::Member);
        kid.invited_by = Some(85);
        kid.key = "k".repeat(60);
        room.members.extend([m, kid]);
    });
    let mut rt = render(state, WINDOW_SIZE);
    open_member(&mut rt, "Kid");
    let dialog = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("member-info-dialog"))
        .unwrap();
    let [dx, _, dw, _] = dialog.rect;
    for k in ["member-inviter", "member-vk-value"] {
        let e = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(k))
            .unwrap_or_else(|| panic!("no {k}"));
        assert!(
            e.rect[0] >= dx - 0.5 && e.rect[0] + e.rect[2] <= dx + dw + 0.5,
            "{k} {:?} outside {:?}",
            e.rect,
            dialog.rect
        );
    }
    key(&mut rt, Key::Escape);
    settle(&mut rt);
    open_member(&mut rt, &long);
    let name = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("member-name"))
        .unwrap();
    assert!(
        name.rect[0] + name.rect[2] <= dx + dw + 0.5,
        "{:?} outside {:?}",
        name.rect,
        dialog.rect
    );
}

#[test]
fn a_departed_member_is_not_one_you_invited() {
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let me = room.me;
        for m in &mut room.members {
            m.role = if m.id == me {
                super::model::Role::Owner
            } else {
                super::model::Role::Member
            };
        }
        // Someone who wrote but is no longer a member: no inviter, no key, a stand-in name.
        let mut gone = super::model::Member::new(87, "Member 87", super::model::Role::Member);
        gone.claimed = false;
        room.members.push(gone);
    });
    let mut rt = render(state, WINDOW_SIZE);
    open_member(&mut rt, "Member 87");
    assert!(rt.find("member-info-dialog").is_some());
    assert!(rt.find("member-tag-invited-by-you").is_none());
    assert!(rt.find("member-ban").is_none());
    assert!(rt.find("member-vk").is_none());
}

#[test]
fn only_a_name_the_owner_chose_is_protected() {
    let imitate = |owner_name: &str, claimed: bool, copy: &str| {
        let mut state = connected();
        state.chat.edit_rooms(|rooms| {
            let room = &mut rooms[0];
            let owner = room
                .members
                .iter_mut()
                .find(|m| m.role == super::model::Role::Owner)
                .unwrap();
            owner.nickname = owner_name.into();
            owner.claimed = claimed;
            let oid = owner.id;
            let mut m = super::model::Member::new(88, copy, super::model::Role::Member);
            m.invited_by = Some(oid);
            room.members.push(m);
        });
        let mut rt = render(state, WINDOW_SIZE);
        open_member(&mut rt, copy);
        rt.find("member-tag-impersonation").is_some()
    };
    // The control: a chosen name is protected.
    assert!(imitate("Maya Chen", true, "M\u{0430}ya Chen"));
    // Not one the owner chose (shown as a stand-in), nor a placeholder or a generated handle.
    assert!(!imitate("Member 12", false, "Member 12 "));
    assert!(!imitate("Unknown", true, "Unkn0wn"));
    assert!(!imitate("Unnamed", true, "unnamed"));
    assert!(!imitate("Amber Worm", true, "AmberWorm"));
}

#[test]
fn following_the_inviter_keeps_the_keyboard_inside_the_dialog() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_member(&mut rt, "Jonas");
    press(&mut rt, "member-inviter");
    // The owner has no inviter, so the pressed button is gone.
    assert!(rt.find("member-inviter").is_none());
    key(&mut rt, Key::Tab);
    let focused: Vec<_> = rt.elements().into_iter().filter(|e| e.focused).collect();
    assert!(!focused.is_empty(), "Tab finds something to focus");
    for e in focused {
        assert!(
            e.path.contains("member-info-layer"),
            "focus left the dialog: {}",
            e.path
        );
    }
}

// Editing your own nickname -----------------------------------------------------------------

/// The node's rooms, with your own member info dialog open, opened by pressing your row.
fn own_dialog(edit: impl FnOnce(&mut Vec<super::Room>)) -> Runtime<RiverApp> {
    let mut rt = node_rooms(edit);
    let me = rt.state.chat.room().map(|r| r.me).unwrap();
    press(&mut rt, &format!("member-{me}"));
    settle(&mut rt);
    rt
}

/// Draw again after the test changed the state directly (the app does it through events).
fn redraw(rt: &mut Runtime<RiverApp>) {
    // A press on the dialog's own text changes nothing but draws again.
    press(rt, "member-name");
    settle(rt);
}

fn type_nickname(rt: &mut Runtime<RiverApp>, text: &str) {
    rt.state.chat.nickname.replace_text(text);
    redraw(rt);
}

#[test]
fn your_own_dialog_has_an_editable_nickname_with_save_and_cancel() {
    let rt = own_dialog(|_| {});

    for part in ["member-nickname-input", "nickname-save", "nickname-cancel"] {
        assert!(rt.find(part).is_some(), "no {part}");
    }
    assert_eq!(rt.state.chat.nickname.text, "Sam Rivers");
    assert!(rt.state.chat.nickname.focused);
    assert!(!shows(&rt, "Sending"));
}

#[test]
fn someone_elses_dialog_has_no_nickname_field() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_member(&mut rt, "Jonas");
    assert!(rt.find("member-nickname-input").is_none());
    assert!(rt.find("nickname-save").is_none());
    // And saving cannot reach their record from there.
    rt.state.chat.submit_nickname();
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn saving_sends_the_trimmed_nickname_and_the_dialog_waits_for_the_node() {
    let mut rt = own_dialog(|_| {});
    type_nickname(&mut rt, "  Sam the Second  ");
    press(&mut rt, "nickname-save");
    assert_eq!(
        sent(&mut rt),
        [Action::SetNickname {
            nickname: "Sam the Second".into()
        }]
    );
    assert!(
        rt.state.chat.member_modal.is_some(),
        "stays to show its state"
    );

    // The background work reports it on its way: Sending, and Save waits for it.
    rt.state.chat.edit_rooms(|r| {
        r[0].own_nickname = Some(super::model::Pending {
            entry: 4,
            failed: None,
            retry: false,
        })
    });
    redraw(&mut rt);
    assert!(shows(&rt, "Sending"));
    press(&mut rt, "nickname-save");
    assert!(sent(&mut rt).is_empty(), "one change at a time");
}

#[test]
fn enter_in_the_field_saves() {
    let mut rt = own_dialog(|_| {});
    type_nickname(&mut rt, "Enter Sam");
    press(&mut rt, "member-nickname-input");
    key(&mut rt, Key::Enter);
    assert_eq!(
        sent(&mut rt),
        [Action::SetNickname {
            nickname: "Enter Sam".into()
        }]
    );
}

#[test]
fn a_failed_change_says_why_and_offers_retry_and_discard() {
    let mut rt = own_dialog(|r| {
        r[0].own_nickname = Some(super::model::Pending {
            entry: 7,
            failed: Some("Not saved. Freenet refused it: no room".into()),
            retry: true,
        })
    });
    assert!(shows(&rt, "Not saved. Freenet refused it: no room"));
    press(&mut rt, "nickname-retry");
    press(&mut rt, "nickname-discard");
    assert_eq!(
        sent(&mut rt),
        [Action::Retry { entry: 7 }, Action::Discard { entry: 7 }]
    );
    // A failed change does not stop a new one from being saved.
    type_nickname(&mut rt, "Again");
    press(&mut rt, "nickname-save");
    assert_eq!(
        sent(&mut rt),
        [Action::SetNickname {
            nickname: "Again".into()
        }]
    );
}

#[test]
fn what_the_room_would_refuse_is_said_in_the_dialog_and_not_sent() {
    let mut rt = own_dialog(|r| r[0].nickname_limit = 12);
    // Empty: said when saving.
    type_nickname(&mut rt, "   ");
    press(&mut rt, "nickname-save");
    assert!(shows(&rt, "Nickname can't be empty."));
    // Too long: said as it is typed, with the room's limit.
    type_nickname(&mut rt, "0123456789abc");
    assert!(shows(
        &rt,
        "Nickname is 13 bytes; this room allows at most 12."
    ));
    press(&mut rt, "nickname-save");
    // Characters that don't show.
    type_nickname(&mut rt, "eve\u{202e}");
    assert!(shows(&rt, "Nicknames can't contain emoji"));
    press(&mut rt, "nickname-save");
    assert!(sent(&mut rt).is_empty());
    assert!(
        rt.state.chat.member_modal.is_some(),
        "the dialog stays open"
    );
    // Fixed, it saves and the message goes.
    type_nickname(&mut rt, "ok");
    assert!(!shows(&rt, "characters that don't show"));
    press(&mut rt, "nickname-save");
    assert_eq!(sent(&mut rt).len(), 1);
}

#[test]
fn the_same_nickname_closes_the_dialog_and_sends_nothing() {
    let mut rt = own_dialog(|_| {});
    press(&mut rt, "nickname-save");
    assert!(sent(&mut rt).is_empty());
    assert!(rt.state.chat.member_modal.is_none());
}

#[test]
fn cancel_closes_the_dialog_and_sends_nothing() {
    let mut rt = own_dialog(|_| {});
    type_nickname(&mut rt, "Never Sent");
    press(&mut rt, "nickname-cancel");
    assert!(sent(&mut rt).is_empty());
    assert!(rt.state.chat.member_modal.is_none());
    // Reopened, it starts from the real nickname, not the abandoned one.
    let me = {
        let room = rt.state.chat.room().unwrap();
        room.member(room.me).unwrap().uid.clone()
    };
    rt.state.chat.open_member(&me);
    assert_eq!(rt.state.chat.nickname.text, "Sam Rivers");
}

#[test]
fn without_a_nickname_the_field_starts_empty_and_says_so() {
    let mut rt = own_dialog(|r| {
        let room = &mut r[0];
        let me = room.me;
        let m = room.members.iter_mut().find(|m| m.id == me).unwrap();
        m.nickname = format!("Member {me}");
        m.claimed = false;
    });
    assert_eq!(rt.state.chat.nickname.text, "");
    assert!(rt.find("member-nickname-unset").is_some());
    // The stand-in name is not a nickname to keep: saving nothing is refused.
    press(&mut rt, "nickname-save");
    assert!(shows(&rt, "Nickname can't be empty."));
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn a_room_you_cannot_write_in_says_why_before_save_and_sends_nothing() {
    for (block, mutate) in [
        (
            "You have been banned from sending messages in this room.",
            (|r: &mut super::Room| {
                r.send_block =
                    Some("You have been banned from sending messages in this room.".into())
            }) as fn(&mut super::Room),
        ),
        (
            crate::rooms::outbox::PRUNED_MESSAGE,
            |r: &mut super::Room| {
                r.nickname_block = Some(crate::rooms::outbox::PRUNED_MESSAGE.into())
            },
        ),
    ] {
        let mut rt = own_dialog(|r| mutate(&mut r[0]));
        assert!(shows(&rt, block), "the reason is shown before Save");
        let save = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("nickname-save"))
            .unwrap();
        assert!(save.opacity < 0.9, "Save is drawn disabled");
        type_nickname(&mut rt, "Nope");
        press(&mut rt, "nickname-save");
        rt.state.chat.submit_nickname();
        assert!(sent(&mut rt).is_empty(), "nothing is sent: {block}");
    }
}

#[test]
fn in_the_example_rooms_the_change_is_made_in_memory() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_member(&mut rt, "Sam Rivers");
    type_nickname(&mut rt, "Sam R.");
    press(&mut rt, "nickname-save");
    assert!(rt.state.chat.member_modal.is_none());
    let room = rt.state.chat.room().unwrap();
    assert_eq!(room.nickname(room.me), "Sam R.");
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn a_nickname_change_updates_the_members_list_and_messages() {
    // What the view shows once the room holds the new name: the same member, new name,
    // everywhere it is drawn.
    let mut rt = own_dialog(|_| {});
    rt.state.chat.edit_rooms(|r| {
        let me = r[0].me;
        r[0].members
            .iter_mut()
            .find(|m| m.id == me)
            .unwrap()
            .nickname = "Brand New".into();
    });
    press(&mut rt, "nickname-cancel");
    rt.frame(0.7);
    assert!(
        texts(&rt)
            .iter()
            .filter(|t| t.as_str() == "Brand New")
            .count()
            >= 2
    );
    assert!(!shows(&rt, "Sam Rivers"));
}

#[test]
fn a_rename_shows_in_the_room_list_preview() {
    let mut rt = node_rooms(|r| {
        let room = &mut r[0];
        let who = room.last_message().unwrap().author;
        room.members
            .iter_mut()
            .find(|m| m.id == who)
            .unwrap()
            .nickname = "Renamed Rae".into();
    });
    settle(&mut rt);
    assert!(shows(&rt, "Renamed Rae: "), "{:?}", texts(&rt));
}

#[test]
fn the_same_name_with_other_spacing_is_the_same_name() {
    let mut rt = own_dialog(|r| {
        let room = &mut r[0];
        let me = room.me;
        room.members
            .iter_mut()
            .find(|m| m.id == me)
            .unwrap()
            .nickname = "Bob Smith".into();
    });
    assert_eq!(rt.state.chat.nickname.text, "Bob Smith");
    type_nickname(&mut rt, "  Bob   Smith ");
    press(&mut rt, "nickname-save");
    assert!(sent(&mut rt).is_empty());
    assert!(rt.state.chat.member_modal.is_none());
}

#[test]
fn members_whose_names_are_only_symbols_are_all_unnamed_with_their_id_to_tell_them_apart() {
    // As the web UI: every such member is "Unnamed" in the list; the Member ID in the dialog
    // (and here, the row's hint) is what distinguishes them.
    let rt = node_rooms(|r| {
        let room = &mut r[0];
        for m in room.members.iter_mut().filter(|m| m.id != room.me).take(2) {
            m.nickname = super::visual_fold::UNNAMED.to_owned();
        }
    });
    let hinted: Vec<_> = rt
        .elements()
        .into_iter()
        .filter(|e| {
            e.help
                .as_deref()
                .is_some_and(|h| h.starts_with("Member ID "))
        })
        .collect();
    assert_eq!(hinted.len(), 2);
    assert_ne!(hinted[0].help, hinted[1].help);
}

// Notification modes ---------------------------------------------------------------------------

use crate::rooms::modes::NotificationMode;

fn open_bell(rt: &mut Runtime<RiverApp>) {
    press(rt, "notification-bell");
}

/// The mode radio rows are `item0..item2`, in the web UI's order.
fn pick(rt: &mut Runtime<RiverApp>, mode: NotificationMode) {
    let i = NotificationMode::ALL
        .iter()
        .position(|m| *m == mode)
        .unwrap();
    press(rt, &format!("item{i}"));
}

#[test]
fn the_bell_opens_the_dialog_with_the_three_modes_and_the_current_one_checked() {
    let mut rt = render(connected(), WINDOW_SIZE);
    assert!(rt.find("notify-dialog").is_none());
    open_bell(&mut rt);
    assert!(rt.find("notify-dialog").is_some());
    for m in NotificationMode::ALL {
        assert!(shows(&rt, m.label()), "{}", m.label());
        assert!(shows(&rt, m.help()), "{}", m.help());
    }
    assert!(shows(
        &rt,
        "Applies to this room and syncs across your devices."
    ));
    // The default, mentions and replies only, is checked: exactly the second radio.
    let checked: Vec<bool> = (0..3)
        .map(|i| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(format!("item{i}").as_str()))
                .map(|e| e.item_selected)
                .expect("a radio row")
        })
        .collect();
    assert_eq!(checked, [false, true, false]);
}

#[test]
fn choosing_a_mode_applies_it_closes_the_dialog_and_sends_it_to_be_stored() {
    let mut rt = node_rooms(|_| {});
    let room = rt.state.chat.room().unwrap().key.clone();
    open_bell(&mut rt);
    pick(&mut rt, NotificationMode::MentionsAndReplies);
    assert!(rt.find("notify-dialog").is_none());
    assert_eq!(
        rt.state.chat.mode_of(&room),
        NotificationMode::MentionsAndReplies
    );
    assert_eq!(
        rt.state.chat.outgoing,
        [Command {
            room: room.clone(),
            action: Action::SetNotificationMode {
                mode: NotificationMode::MentionsAndReplies
            }
        }]
    );
    // The bell names the mode, and the dialog shows it checked on the next open.
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.key.as_deref() == Some("notification-bell")
                && e.label.as_deref() == Some("Notifications: Mentions & replies only"))
    );
    open_bell(&mut rt);
    let selected = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("item1"))
        .unwrap()
        .item_selected;
    assert!(selected);
}

#[test]
fn choosing_the_current_mode_stores_nothing() {
    let mut rt = node_rooms(|_| {});
    open_bell(&mut rt);
    pick(&mut rt, NotificationMode::All);
    assert!(rt.find("notify-dialog").is_none());
    assert!(rt.state.chat.outgoing.is_empty());
}

#[test]
fn example_rooms_change_in_memory_and_send_nothing() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_bell(&mut rt);
    pick(&mut rt, NotificationMode::Muted);
    assert!(rt.state.chat.outgoing.is_empty());
    let room = rt.state.chat.room().unwrap().key.clone();
    assert_eq!(rt.state.chat.mode_of(&room), NotificationMode::Muted);
}

#[test]
fn escape_and_a_press_outside_close_the_dialog_without_changing_anything() {
    let mut rt = node_rooms(|_| {});
    open_bell(&mut rt);
    key(&mut rt, Key::Escape);
    assert!(rt.find("notify-dialog").is_none());
    open_bell(&mut rt);
    // The window's corner is the scrim, outside the dialog.
    rt.pointer_down(4.0, 4.0);
    rt.pointer_up(4.0, 4.0);
    rt.frame(0.1);
    rt.frame(0.2);
    assert!(rt.find("notify-dialog").is_none());
    open_bell(&mut rt);
    press(&mut rt, "close");
    assert!(rt.find("notify-dialog").is_none());
    assert!(rt.state.chat.outgoing.is_empty());
    let room = rt.state.chat.room().unwrap().key.clone();
    assert_eq!(rt.state.chat.mode_of(&room), NotificationMode::All);
}

#[test]
fn the_dialog_belongs_to_its_room() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_bell(&mut rt);
    rt.update(|s, _| s.chat.select("rust-help"));
    rt.frame(0.1);
    assert!(rt.find("notify-dialog").is_none());
}

#[test]
fn the_dialog_has_no_master_switch_note() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_bell(&mut rt);
    assert!(rt.find("notify-master-off").is_none());
    assert!(!shows(&rt, "switched off for every room"));
}

#[test]
fn a_muted_room_shows_no_unread_count_in_the_list() {
    let mut rt = render(connected_all(), WINDOW_SIZE);
    // Design Crew and Rust Help each have two unread.
    assert!(rt.find("room-rust-help").is_some());
    let badges = |rt: &Runtime<RiverApp>| {
        rt.elements()
            .into_iter()
            .filter(|e| e.key.as_deref() == Some("unread"))
            .count()
    };
    assert_eq!(badges(&rt), 2);
    rt.update(|s, _| s.chat.set_mode("rust-help", NotificationMode::Muted));
    for i in 1..20 {
        rt.frame(f64::from(i) * 0.1);
    }
    assert_eq!(badges(&rt), 1);
}

#[test]
fn a_mode_picked_here_survives_an_older_update_until_the_node_echoes_it() {
    let mut s = node_chat();
    s.chat.set_mode("rust-help", NotificationMode::Muted);
    // An update the node sent before it took the pick: still the old mode.
    s.chat.apply_modes(Default::default(), &[]);
    assert_eq!(s.chat.mode_of("rust-help"), NotificationMode::Muted);
    // The echo ends the hold; after it the node's word is taken, so a change made in the
    // browser shows here.
    s.chat.apply_modes(
        [("rust-help".to_owned(), NotificationMode::Muted)].into(),
        &[],
    );
    s.chat.apply_modes(
        [("rust-help".to_owned(), NotificationMode::All)].into(),
        &[],
    );
    assert_eq!(s.chat.mode_of("rust-help"), NotificationMode::All);
}

/// The pick is the screen's until the node says it ended; then the node's word is shown.
#[test]
fn a_failed_or_dismissed_save_reverts_the_display_and_a_stored_one_follows_the_store() {
    let room = "rust-help".to_owned();
    let settled = [room.clone()];
    // Failed: the node settles it with the mode the store still holds (none: the default).
    let mut s = node_chat();
    s.chat.set_mode(&room, NotificationMode::Muted);
    s.chat.apply_modes(Default::default(), &settled);
    assert_eq!(s.chat.mode_of(&room), NotificationMode::default());
    // It does not come back with a later update either.
    s.chat.apply_modes(Default::default(), &[]);
    assert_eq!(s.chat.mode_of(&room), NotificationMode::default());

    // Stored, then a web tab reverts the store: the display follows the store.
    s.chat.set_mode(&room, NotificationMode::Muted);
    s.chat
        .apply_modes([(room.clone(), NotificationMode::Muted)].into(), &settled);
    assert_eq!(s.chat.mode_of(&room), NotificationMode::Muted);
    s.chat.apply_modes(Default::default(), &[]);
    assert_eq!(s.chat.mode_of(&room), NotificationMode::default());

    // Stored, and the update that settles it still carries the old mode: the node's word wins.
    s.chat.set_mode(&room, NotificationMode::Muted);
    s.chat.apply_modes(Default::default(), &settled);
    assert_eq!(s.chat.mode_of(&room), NotificationMode::default());
}

// The room details dialog ----------------------------------------------------------------------

use super::LinkStatus;
use super::model::Pending;

/// The example rooms as rooms from the node, with `room` open.
fn from_node(room: &str) -> RiverApp {
    let mut state = connected();
    let rooms = super::example::data().rooms;
    state
        .chat
        .show_node_rooms(rooms, None, LinkStatus::Live, 29_000_000);
    state.chat.select(room);
    state
}

/// The example room the viewer owns.
const OWNED: &str = "book-club";

fn details(rt: &Runtime<RiverApp>) -> &super::details::DetailsForm {
    rt.state.chat.details.as_ref().expect("the dialog is open")
}

/// Draw again after the test changed the state itself, as an event would have.
fn redraw_now(rt: &mut Runtime<RiverApp>) {
    rt.invalidate();
    rt.frame(0.4);
}

fn type_into(rt: &mut Runtime<RiverApp>, field: &str, text: &str) {
    press(rt, field);
    // The field's text is replaced, as a person selects all and types.
    if let Some(form) = rt.state.chat.details.as_mut() {
        match field {
            "details-name-input" => form.name.replace_text(""),
            "details-description-input" => form.description.replace_text(""),
            other => panic!("no field {other}"),
        }
    }
    redraw_now(rt);
    key(rt, Key::Text(text.into()));
}

/// Whether Save is drawn dimmed, as a disabled button is.
fn save_dimmed(rt: &Runtime<RiverApp>) -> bool {
    rt.elements()
        .into_iter()
        .any(|e| e.key.as_deref() == Some("details-save") && e.opacity < 0.9)
}

#[test]
fn clicking_the_room_name_or_description_opens_the_details() {
    for target in ["room-title", "description-open"] {
        let mut rt = render(connected(), WINDOW_SIZE);
        assert!(rt.find("room-details-dialog").is_none());
        press(&mut rt, target);
        assert!(rt.find("room-details-dialog").is_some(), "{target}");
        assert_eq!(details(&rt).room, rt.state.chat.room().unwrap().key);
    }
}

#[test]
fn a_link_in_the_header_description_opens_the_page_not_the_dialog() {
    // Descriptions that start with bold text, a heading or a list item used to be shown as
    // plain words, so their links could not be followed and a press opened the dialog.
    for desc in [
        "Read [Freenet](https://freenet.org/news) first.",
        "**Welcome!** Read [Freenet](https://freenet.org/news) first.",
        "# Welcome to [Freenet](https://freenet.org/news)\n\nMore below.",
        "- [Freenet](https://freenet.org/news) news\n- other",
        "\nRead https://freenet.org/news first.",
        // A pipe in the text (a separator) must not turn the links off.
        "Official room | [Freenet](https://freenet.org/news) | be kind",
        "Official room - https://freenet.org/news | be kind",
        "Docs: <https://freenet.org/news> | Matrix: ask",
    ] {
        let mut state = connected();
        state
            .chat
            .edit_rooms(|rooms| rooms[0].description = desc.into());
        let mut rt = render(state, WINDOW_SIZE);
        let key = format!("description-{}", rt.state.chat.room().unwrap().key);
        assert!(rt.find(&key).is_some(), "{desc:?} is drawn as markdown");
        let link = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("https://freenet.org/news") && e.rect[1] < 60.0)
            .unwrap_or_else(|| panic!("{desc:?}: no link in the header"));
        let (x, y) = (
            link.rect[0] + link.rect[2] / 2.0,
            link.rect[1] + link.rect[3] / 2.0,
        );
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.1);
        rt.frame(0.2);
        assert_eq!(
            rt.take_url_requests(),
            ["https://freenet.org/news"],
            "{desc:?}"
        );
        assert!(rt.find("room-details-dialog").is_none(), "{desc:?}");
        // The words around it still open the dialog.
        press(&mut rt, "description-open");
        assert!(rt.find("room-details-dialog").is_some(), "{desc:?}");
    }
}

#[test]
fn the_room_name_opens_the_details_from_the_keyboard() {
    let mut rt = render(connected(), WINDOW_SIZE);
    // Tab reaches the name (after the Do not disturb row, the connection dot, the inbox and the
    // room list's one stop); Space presses it, as it does any button.
    for _ in 0..6 {
        key(&mut rt, Key::Tab);
        if rt
            .elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some("room-title") && e.focused)
        {
            break;
        }
    }
    assert!(
        rt.elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some("room-title") && e.focused),
        "the name takes the keyboard focus"
    );
    key(&mut rt, Key::Text(" ".into()));
    assert!(rt.find("room-details-dialog").is_some());
}

#[test]
fn escape_and_switching_rooms_close_the_details() {
    let mut rt = render(connected(), WINDOW_SIZE);
    press(&mut rt, "room-title");
    key(&mut rt, Key::Escape);
    assert!(rt.find("room-details-dialog").is_none());
    assert!(rt.state.chat.details.is_none());
    press(&mut rt, "room-title");
    press(&mut rt, &format!("room-{PRIVATE_ROOM}"));
    assert!(rt.state.chat.details.is_none(), "it belongs to its room");
    assert!(rt.find("room-details-dialog").is_none());
}

#[test]
fn a_member_sees_the_room_but_cannot_edit_it() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("room-details-dialog").is_some());
    assert!(shows(&rt, "Town Square"));
    // The description is markdown, shown in full.
    let key = format!("details-description-{}", rt.state.chat.room().unwrap().key);
    assert!(rt.find(&key).is_some() || shows(&rt, "The public room for everyone"));
    assert!(shows(&rt, "Members"));
    assert!(shows(&rt, "Up to 1000 bytes each"));
    assert!(shows(&rt, "Maya Chen"), "the owner is named");
    for edit in [
        "details-name-input",
        "details-description-input",
        "details-save",
    ] {
        assert!(rt.find(edit).is_none(), "a member has no {edit}");
    }
    // Keys can be copied, once the technical details are open.
    press(&mut rt, "details-technical-toggle");
    assert!(rt.find("details-contract-id-copy").is_some());
    assert!(rt.find("details-owner-key-copy").is_some());
    assert!(rt.find("details-private").is_none());
}

#[test]
fn a_private_room_says_so() {
    let mut rt = render(from_node(PRIVATE_ROOM), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("details-private").is_some());
    assert!(rt.find("details-secret").is_some());
}

/// The text of the element keyed `key`.
fn text_of(rt: &Runtime<RiverApp>, key: &str) -> Option<String> {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key))
        .and_then(|e| e.text)
}

#[test]
fn a_public_rooms_details_show_the_web_uis_link_and_a_private_room_shows_none() {
    // The id the web UI's link opens, read from the file the web UI includes.
    let id = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../published-contract/contract-id.txt"
    ))
    .unwrap();
    for room in ["town-square", super::example::EMPTY_ROOM] {
        let mut rt = render(from_node(room), WINDOW_SIZE);
        press(&mut rt, "room-title");
        let owner = rt.state.chat.room().unwrap().details.owner_key.clone();
        let want = format!("https://freenet.org/open#{}/?room={owner}", id.trim());
        assert_eq!(
            text_of(&rt, "details-public-link-value").as_deref(),
            Some(want.as_str()),
            "{room}"
        );
        assert!(rt.find("details-public-link-copy").is_some(), "{room}");
        assert!(shows(&rt, "Anyone with this link can read the room."));
    }
    let mut rt = render(from_node(PRIVATE_ROOM), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("details-public-link").is_none());
    assert!(rt.find("details-public-link-copy").is_none());
}

/// The link is built as the web UI builds it. If the web format changes, this fails.
#[test]
fn the_public_link_format_is_the_web_uis() {
    let web = include_str!("../../../../ui/src/public_room.rs");
    assert!(
        web.contains(r#""https://freenet.org/open#{}/?{ROOM_PARAM}={room_param}""#),
        "ui/src/public_room.rs builds the link differently"
    );
    assert!(web.contains(r#"pub const ROOM_PARAM: &str = "room";"#));
    let id = include_str!("../../../../published-contract/contract-id.txt").trim();
    assert_eq!(
        super::details::public_room_link("KEY"),
        format!("https://freenet.org/open#{id}/?room=KEY")
    );
}

/// The top edge of the element keyed `key`.
fn top(rt: &Runtime<RiverApp>, key: &str) -> f32 {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("no {key}"))
        .rect[1]
}

#[test]
fn a_member_sees_what_matters_first_and_the_rest_is_folded_away() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    // The owner by name, the member count and the message size in plain words.
    assert!(shows(&rt, "Maya Chen"));
    assert!(!shows(&rt, "Room Owner"));
    assert!(shows(&rt, "6 of 200 members (not counting the owner)"));
    assert!(shows(&rt, "Up to 1000 bytes each"));
    // No "Description" label over the description (the fold is closed, so the byte limit's
    // own row is not there to be mistaken for one), and no jargon labels.
    assert!(!rt.state.chat.details.as_ref().unwrap().limits_open);
    assert!(!shows(&rt, "Description"));
    for jargon in ["Max Recent Messages", "Max User Bans", "Max Nickname Size"] {
        assert!(!shows(&rt, jargon), "{jargon}");
    }
    // The limits and the identifiers are folded away.
    for fold in ["details-limits-fold", "details-technical"] {
        assert!(rt.find(&format!("{fold}-toggle")).is_some(), "{fold}");
        assert!(
            rt.find(&format!("{fold}-body")).is_none(),
            "{fold} starts closed"
        );
    }
    assert!(rt.find("details-limit-1").is_none());
    assert!(rt.find("details-contract-id-copy").is_none());
    assert!(!rt.state.chat.details.as_ref().unwrap().limits_open);
    assert!(!rt.state.chat.details.as_ref().unwrap().technical_open);
}

#[test]
fn the_folds_open_and_close_with_a_click_enter_and_space() {
    for fold in ["details-limits-fold", "details-technical"] {
        let mut rt = render(from_node("town-square"), WINDOW_SIZE);
        press(&mut rt, "room-title");
        let body = format!("{fold}-body");
        press(&mut rt, &format!("{fold}-toggle"));
        assert!(rt.find(&body).is_some(), "{fold}: a click opens it");
        // The button keeps the keyboard after the click.
        key(&mut rt, Key::Enter);
        assert!(rt.find(&body).is_none(), "{fold}: Enter closes it");
        key(&mut rt, Key::Text(" ".into()));
        assert!(rt.find(&body).is_some(), "{fold}: Space opens it");
        assert!(rt.find("room-details-dialog").is_some());
    }
}

#[test]
fn the_limits_fold_lists_the_rest_in_plain_words() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-limits-fold-toggle");
    assert!(shows(&rt, "Messages kept"));
    assert!(shows(&rt, "Latest 100 (11 held now)"));
    assert!(shows(&rt, "Ban list"));
    assert!(shows(&rt, "Description length"));
    assert!(shows(&rt, "Nickname"));
    assert!(shows(&rt, "Up to 50 bytes"));
    assert!(shows(&rt, "Up to 100 bytes"));
    assert!(shows(&rt, "Up to 500 bytes"));
}

#[test]
fn technical_details_say_what_each_identifier_is_for_and_can_be_copied() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-technical-toggle");
    assert!(shows(&rt, "Room ID"));
    assert!(shows(&rt, "Contract ID"));
    assert!(shows(
        &rt,
        "give it to anyone who needs to refer to this room"
    ));
    assert!(shows(&rt, "address on the Freenet network"));
    let d = &rt.state.chat.room().unwrap().details;
    assert!(shows(&rt, &d.owner_key.clone()));
    assert!(shows(&rt, &d.contract_id.clone()));
    assert!(rt.find("details-owner-key-copy").is_some());
    assert!(rt.find("details-contract-id-copy").is_some());
}

#[test]
fn a_full_room_and_a_full_ban_list_are_said_up_front() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == "town-square").unwrap();
        r.details.usage.members = r.details.limits.max_members - 1;
        r.details.usage.bans = 0;
    });
    press(&mut rt, "room-title");
    assert!(rt.find("details-room-full").is_none());
    assert!(rt.find("details-bans-full").is_none());
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == "town-square").unwrap();
        r.details.usage.members = r.details.limits.max_members;
        r.details.usage.bans = r.details.limits.max_user_bans;
    });
    redraw_now(&mut rt);
    assert!(rt.find("details-room-full").is_some());
    assert!(rt.find("details-bans-full").is_some());
    assert!(shows(
        &rt,
        "Someone joining may cause the most recently invited member"
    ));
    assert!(!shows(&rt, "no new members can join"));
    // With the fold still closed.
    assert!(rt.find("details-limits-fold-body").is_none());
    assert!(shows(&rt, "200 of 200 members (not counting the owner)"));
}

#[test]
fn the_owner_is_told_when_the_room_or_its_ban_list_is_full() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.details.usage.members = r.details.limits.max_members;
        r.details.usage.bans = r.details.limits.max_user_bans;
    });
    press(&mut rt, "room-title");
    assert!(rt.find("details-room-full").is_some());
    assert!(rt.find("details-bans-full").is_some());
    assert!(shows(&rt, "so it is full"));
    assert!(shows(&rt, "Adding a ban may drop an older one"));
    assert!(shows(&rt, "most recently invited member"));
}

#[test]
fn the_owner_edits_every_limit_with_nothing_folded_away() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    for i in 0..super::details::LIMIT_COUNT {
        assert!(
            rt.find(&format!("details-limit-{i}")).is_some(),
            "limit {i}"
        );
        assert!(
            rt.find(&format!("details-limit-help-{i}")).is_some(),
            "help {i}"
        );
    }
    assert!(rt.find("details-limits-fold-toggle").is_none());
    assert!(rt.find("details-name-input").is_some());
    assert!(shows(&rt, "Largest message, in bytes."));
    // Technical details are not editable, so they may fold.
    assert!(rt.find("details-technical-toggle").is_some());
}

#[test]
fn leave_room_is_set_apart_below_a_rule_and_still_asks_first() {
    for room in ["town-square", OWNED] {
        let mut rt = render(from_node(room), WINDOW_SIZE);
        press(&mut rt, "room-title");
        let leave = top(&rt, "details-leave");
        assert!(
            top(&rt, "details-leave-rule") < leave,
            "{room}: a rule above it"
        );
        if room == OWNED {
            assert!(top(&rt, "details-save") < top(&rt, "details-leave-rule"));
        }
        let before = rt.state.chat.rooms.len();
        press(&mut rt, "details-leave");
        assert!(rt.find("details-leave-ask").is_some(), "{room}");
        assert!(rt.find("details-leave").is_none());
        assert_eq!(rt.state.chat.rooms.len(), before, "nothing left yet");
        press(&mut rt, "details-leave-cancel");
        assert!(rt.find("details-leave").is_some());
    }
}

/// How many times the leave question has been asked, counted by its own state.
fn leave_asked(rt: &Runtime<RiverApp>) -> bool {
    rt.state.chat.details.as_ref().is_some_and(|f| f.leaving)
}

#[test]
fn enter_on_leave_room_asks_once_and_a_fold_toggle_never_does() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    // A fold toggle with the keyboard (Enter and Space) never opens the leave question.
    press(&mut rt, "details-technical-toggle");
    key(&mut rt, Key::Enter);
    key(&mut rt, Key::Text(" ".into()));
    key(&mut rt, Key::Enter);
    assert!(!leave_asked(&rt));
    assert!(rt.find("details-leave-ask").is_none());
    // Enter on the focused Leave Room asks, once: a second Enter would be the confirm button
    // only if it had focus, and it has not.
    press(&mut rt, "details-leave");
    assert!(leave_asked(&rt));
    assert!(rt.find("details-leave-ask").is_some());
    assert!(rt.find("details-leave").is_none());
    assert!(rt.state.chat.details.is_some(), "the room is not left yet");
}

#[test]
fn enter_on_the_focused_leave_button_opens_the_question_exactly_once() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    // Focus it without activating it: Tab until it has the keyboard.
    for _ in 0..80 {
        if rt
            .elements()
            .iter()
            .any(|e| e.focused && e.key.as_deref() == Some("details-leave"))
        {
            break;
        }
        key(&mut rt, Key::Tab);
    }
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.focused && e.key.as_deref() == Some("details-leave")),
        "Tab reaches Leave Room"
    );
    assert!(!leave_asked(&rt));
    key(&mut rt, Key::Enter);
    assert!(leave_asked(&rt));
    assert!(rt.state.chat.details.is_some());
    // The question toggled once, not twice: it is still showing.
    assert!(rt.find("details-leave-ask").is_some());
}

#[test]
fn enter_in_the_name_and_a_limit_field_saves_and_never_reaches_leave() {
    // The name field.
    let mut state = connected();
    state.chat.select(OWNED);
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "room-title");
    type_into(&mut rt, "details-name-input", "Reading Circle");
    key(&mut rt, Key::Enter);
    assert!(!leave_asked(&rt));
    assert!(rt.find("room-details-dialog").is_none(), "Enter saved it");
    assert_eq!(rt.state.chat.room().unwrap().name, "Reading Circle");
    // A limit field.
    let mut state = connected();
    state.chat.select(OWNED);
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-limit-0");
    rt.state.chat.details.as_mut().unwrap().limits[0].replace_text("12");
    redraw_now(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(!leave_asked(&rt));
    assert!(rt.find("room-details-dialog").is_none(), "Enter saved it");
    assert_eq!(rt.state.chat.room().unwrap().details.limits.max_members, 12);
}

#[test]
fn escape_closes_the_dialog_with_a_fold_open() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-limits-fold-toggle");
    press(&mut rt, "details-technical-toggle");
    assert!(rt.find("details-limits-fold-body").is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.find("room-details-dialog").is_none());
    assert!(rt.state.chat.details.is_none());
}

#[test]
fn the_owner_link_opens_the_owner_dialog_once_from_the_keyboard() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    for _ in 0..80 {
        if rt
            .elements()
            .iter()
            .any(|e| e.focused && e.key.as_deref() == Some("details-owner-open"))
        {
            break;
        }
        key(&mut rt, Key::Tab);
    }
    key(&mut rt, Key::Enter);
    assert!(rt.find("room-details-dialog").is_none());
    assert!(
        rt.find("member-info-dialog").is_some(),
        "the owner's dialog is open"
    );
    assert!(rt.state.chat.details.is_none());
}

#[test]
fn a_room_without_its_owner_in_the_member_list_still_has_an_owner_row() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == "town-square").unwrap();
        r.members.retain(|m| m.role != super::model::Role::Owner);
    });
    press(&mut rt, "room-title");
    assert!(rt.find("details-owner").is_some());
    assert!(rt.find("details-owner-open").is_none());
    assert!(rt.find("details-owner-unknown").is_some());
    assert!(shows(&rt, "townsqua"));
}

#[test]
fn the_owner_name_opens_the_owners_dialog() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    // The link is the owner's name, not a generic label.
    assert!(shows(&rt, "Maya Chen"));
    assert!(!shows(&rt, "Room Owner"));
    press(&mut rt, "details-owner-open");
    assert!(rt.find("room-details-dialog").is_none());
    assert!(rt.find("member-info-dialog").is_some());
    assert!(shows(&rt, "Room Owner"));
}

#[test]
fn the_owner_edits_the_room_and_it_shows_everywhere() {
    let mut state = connected();
    state.chat.select(OWNED);
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "room-title");
    for edit in [
        "details-name-input",
        "details-description-edit",
        "details-save",
        "details-cancel",
    ] {
        assert!(rt.find(edit).is_some(), "the owner has {edit}");
    }
    // The description is rendered until the pencil turns it into the text area.
    assert!(rt.find("details-description-input").is_none());
    press(&mut rt, "details-description-edit");
    assert!(rt.find("details-description-input").is_some());
    assert!(rt.find("details-description-edit").is_none());
    type_into(&mut rt, "details-name-input", "Reading Circle");
    assert_eq!(details(&rt).name.text, "Reading Circle");
    rt.state
        .chat
        .details
        .as_mut()
        .unwrap()
        .description
        .replace_text("Now **reading** *Ursula*");
    rt.state.chat.details.as_mut().unwrap().limits[0].replace_text("12");
    redraw_now(&mut rt);
    press(&mut rt, "details-save");
    assert!(rt.find("room-details-dialog").is_none(), "saved, so closed");
    let room = rt.state.chat.room().unwrap();
    assert_eq!(room.name, "Reading Circle");
    assert_eq!(room.description, "Now **reading** *Ursula*");
    assert_eq!(room.details.limits.max_members, 12);
    // The header, the room list and the composer all say the new name.
    assert!(shows(&rt, "Reading Circle"));
    assert!(!shows(&rt, "Book Club"));
    assert!(
        rt.find("room-book-club").is_some(),
        "the room's key is stable"
    );
}

#[test]
fn cancel_changes_nothing() {
    let mut state = connected();
    state.chat.select(OWNED);
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "room-title");
    type_into(&mut rt, "details-name-input", "Scratch");
    press(&mut rt, "details-cancel");
    assert!(rt.find("room-details-dialog").is_none());
    assert_eq!(rt.state.chat.room().unwrap().name, "Book Club");
}

#[test]
fn an_unchanged_dialog_saves_nothing() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-save");
    assert!(rt.find("room-details-dialog").is_none());
    assert!(rt.state.chat.outgoing.is_empty(), "nothing was sent");
}

#[test]
fn only_what_changed_goes_to_the_node() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    type_into(&mut rt, "details-name-input", "  Reading Circle ");
    rt.state.chat.details.as_mut().unwrap().limits[3].replace_text("4");
    redraw_now(&mut rt);
    press(&mut rt, "details-save");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].room, OWNED);
    let Action::SetRoomDetails { edit } = &sent[0].action else {
        panic!("{:?}", sent[0].action);
    };
    assert_eq!(edit.name.as_deref(), Some("Reading Circle"));
    assert_eq!(edit.max_user_bans, Some(4));
    assert_eq!(edit.description, None);
    assert_eq!(edit.max_members, None);
    // Waiting on the node: said, and the dialog stays until the room shows it.
    assert!(rt.find("room-details-dialog").is_some());
}

#[test]
fn the_dialog_shows_a_change_on_its_way_and_closes_when_the_room_has_it() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    type_into(&mut rt, "details-name-input", "Reading Circle");
    press(&mut rt, "details-save");
    let pending = |name: &str, failed: Option<&str>| {
        let (name, failed) = (name.to_owned(), failed.map(str::to_owned));
        move |rooms: &mut Vec<super::model::Room>| {
            let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
            r.name = name.clone();
            r.details.name_source = name.clone();
            r.details.pending = Some(Pending {
                entry: 7,
                failed: failed.clone(),
                retry: true,
            });
        }
    };
    rt.state.chat.edit_rooms(pending("Reading Circle", None));
    redraw_now(&mut rt);
    assert!(rt.find("room-details-dialog").is_some());
    assert!(shows(&rt, "Sending"));
    assert!(save_dimmed(&rt), "one change at a time");
    // The node refuses it: said with Retry and Discard, and the dialog stays.
    rt.state.chat.edit_rooms(pending(
        "Book Club",
        Some("Not saved. Freenet refused it: the room is full."),
    ));
    redraw_now(&mut rt);
    assert!(rt.find("room-details-dialog").is_some());
    assert!(shows(&rt, "the room is full"));
    assert!(rt.find("details-retry").is_some());
    assert!(rt.find("details-discard").is_some());
    press(&mut rt, "details-retry");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    assert!(
        sent.iter().any(|c| c.action == Action::Retry { entry: 7 }),
        "{sent:?}"
    );
    press(&mut rt, "details-discard");
    assert!(
        rt.state
            .chat
            .outgoing
            .iter()
            .any(|c| c.action == Action::Discard { entry: 7 })
    );
    // Taken: the room shows the name and has nothing on its way, so the dialog is done.
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.name = "Reading Circle".into();
        r.details.name_source = "Reading Circle".into();
        r.details.pending = None;
    });
    rt.state.chat.details.as_mut().unwrap().saving = true;
    rt.state.chat.edit_rooms(|_| {});
    redraw_now(&mut rt);
    assert!(rt.find("room-details-dialog").is_none());
}

#[test]
fn values_the_room_would_refuse_are_said_and_not_saved() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    for (typed, said) in [
        ("", "Give the room a name."),
        ("   ", "Give the room a name."),
    ] {
        rt.state
            .chat
            .details
            .as_mut()
            .unwrap()
            .name
            .replace_text(typed);
        redraw_now(&mut rt);
        assert!(shows(&rt, said), "{typed:?}");
        press(&mut rt, "details-save");
        assert!(rt.state.chat.outgoing.is_empty());
        assert!(rt.find("room-details-dialog").is_some());
    }
    rt.state
        .chat
        .details
        .as_mut()
        .unwrap()
        .name
        .replace_text("Book Club");
    for (typed, said) in [
        ("abc", "Members must be a whole number of at least 1."),
        ("0", "Members must be at least 1."),
        ("-3", "Members must be a whole number of at least 1."),
    ] {
        rt.state.chat.details.as_mut().unwrap().limits[0].replace_text(typed);
        redraw_now(&mut rt);
        assert!(shows(&rt, said), "{typed:?}: {:?}", texts(&rt));
        assert!(save_dimmed(&rt), "Save is off while the values are refused");
        press(&mut rt, "details-save");
        assert!(
            rt.state.chat.outgoing.is_empty(),
            "{typed:?} must not be sent"
        );
    }
    // A name longer than the room's limit.
    rt.state.chat.details.as_mut().unwrap().limits[0].replace_text("200");
    rt.state
        .chat
        .details
        .as_mut()
        .unwrap()
        .name
        .replace_text("n".repeat(101));
    redraw_now(&mut rt);
    assert!(shows(&rt, "Max Room Name Size"));
    press(&mut rt, "details-save");
    assert!(rt.state.chat.outgoing.is_empty());
}

#[test]
fn an_owner_who_cannot_sign_here_is_told_why() {
    let mut state = from_node(OWNED);
    state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.details.editable =
            super::model::Editable::Blocked(crate::rooms::room::NO_KEY_TO_EDIT.into());
    });
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("details-blocked").is_some());
    assert!(shows(&rt, "doesn't hold your key"));
    assert!(rt.find("details-name-input").is_none());
}

#[test]
fn the_details_fit_a_narrow_window() {
    let mut state = connected();
    state.chat.select(OWNED);
    let mut rt = render(state, NARROW_SCENE_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("room-details-dialog").is_some());
    assert!(rt.find("details-save").is_some());
}

#[test]
fn return_in_the_name_field_saves() {
    let mut state = connected();
    state.chat.select(OWNED);
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "room-title");
    type_into(&mut rt, "details-name-input", "Reading Circle");
    key(&mut rt, Key::Enter);
    assert!(rt.find("room-details-dialog").is_none());
    assert_eq!(rt.state.chat.room().unwrap().name, "Reading Circle");
}

#[test]
fn a_field_changed_elsewhere_while_the_dialog_is_open_is_not_signed_back() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    // Another device raises the member cap while the dialog is open.
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.details.limits.max_members = 12;
    });
    redraw_now(&mut rt);
    type_into(&mut rt, "details-name-input", "Reading Circle");
    press(&mut rt, "details-save");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    let Some(Action::SetRoomDetails { edit }) = sent.last().map(|c| &c.action) else {
        panic!("{sent:?}");
    };
    assert_eq!(edit.name.as_deref(), Some("Reading Circle"));
    assert_eq!(
        edit.max_members, None,
        "the other device's value is left alone"
    );
}

#[test]
fn an_unrelated_update_does_not_close_the_dialog_and_a_second_save_does_nothing() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    type_into(&mut rt, "details-name-input", "Reading Circle");
    // A new message arrives: the dialog stays, unsaved.
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.send("hello", 1);
    });
    assert!(rt.state.chat.details.is_some());
    // Save twice: one command only, and the dialog waits for the room to show it.
    rt.state.chat.submit_details();
    rt.state.chat.submit_details();
    let sent: Vec<_> = rt
        .state
        .chat
        .outgoing
        .iter()
        .filter(|c| matches!(c.action, Action::SetRoomDetails { .. }))
        .collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    // An update that does not show the change yet does not close it either.
    rt.state.chat.edit_rooms(|_| {});
    assert!(rt.state.chat.details.is_some());
    // Once the room shows the name, it closes.
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.details.name_source = "Reading Circle".into();
    });
    assert!(rt.state.chat.details.is_none());
}

#[test]
fn lowering_a_limit_below_what_is_used_asks_first_in_plain_words() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.details.usage.members = 7;
    });
    press(&mut rt, "room-title");
    rt.state.chat.details.as_mut().unwrap().limits[0].replace_text("3");
    redraw_now(&mut rt);
    press(&mut rt, "details-save");
    assert!(
        rt.state.chat.outgoing.is_empty(),
        "not sent before it is confirmed"
    );
    assert!(shows(
        &rt,
        "Lowering Members to 3 removes 4 members, starting with the longest invite chains. This cannot be undone."
    ));
    // Back returns to the fields, unsent.
    press(&mut rt, "details-back");
    assert!(rt.find("details-confirm").is_none());
    assert!(rt.state.chat.outgoing.is_empty());
    press(&mut rt, "details-save");
    press(&mut rt, "details-confirm-save");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    let Some(Action::SetRoomDetails { edit }) = sent.last().map(|c| &c.action) else {
        panic!("{sent:?}");
    };
    assert_eq!(edit.max_members, Some(3));
}

#[test]
fn the_dialog_shows_the_description_rendered_with_links_that_open() {
    for owner in [false, true] {
        let mut state = from_node(if owner { OWNED } else { "town-square" });
        state.chat.edit_rooms(|rooms| {
            for r in rooms
                .iter_mut()
                .filter(|r| r.key == OWNED || r.key == "town-square")
            {
                r.description =
                    "Some **bold** words and a [link](https://freenet.org/rules).\n\n- one\n- two"
                        .into();
                r.details.description_source = r.description.clone();
            }
        });
        let mut rt = render(state, WINDOW_SIZE);
        press(&mut rt, "room-title");
        let key = format!("details-description-{}", rt.state.chat.room().unwrap().key);
        assert!(
            rt.find(&key).is_some(),
            "rendered as markdown, owner {owner}"
        );
        assert!(!shows(&rt, "**bold**"), "no raw markdown, owner {owner}");
        assert!(rt.find("details-description-input").is_none());
        let link = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("https://freenet.org/rules") && e.rect[1] > 80.0)
            .expect("the link is drawn in the dialog");
        let (x, y) = (
            link.rect[0] + link.rect[2] / 2.0,
            link.rect[1] + link.rect[3] / 2.0,
        );
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.1);
        assert_eq!(rt.take_url_requests(), ["https://freenet.org/rules"]);
        assert_eq!(rt.find("details-description-edit").is_some(), owner);
    }
}

#[test]
fn cancelling_the_description_edit_returns_the_form_to_the_room() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    let before = rt.state.chat.room().unwrap().description.clone();
    press(&mut rt, "room-title");
    press(&mut rt, "details-description-edit");
    assert!(
        !details(&rt).name.focused,
        "only the text area has the keyboard"
    );
    type_into(&mut rt, "details-description-input", "Scratch");
    assert_eq!(details(&rt).description.text, "Scratch");
    press(&mut rt, "details-cancel");
    assert!(rt.find("room-details-dialog").is_none());
    assert_eq!(rt.state.chat.room().unwrap().description, before);
    assert!(rt.state.chat.outgoing.is_empty(), "nothing was queued");
    // Reopened, the form starts from the room again, rendered, not left in the editor.
    press(&mut rt, "room-title");
    assert_eq!(details(&rt).description.text, before);
    assert!(!details(&rt).editing_description);
    assert!(rt.find("details-description-input").is_none());
}

#[test]
fn text_in_the_header_description_opens_the_dialog_and_a_link_follows() {
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        rooms[0].description = "Read the [Freenet](https://freenet.org/news) page first.".into();
    });
    let mut rt = render(state, WINDOW_SIZE);
    let key = format!("description-{}", rt.state.chat.room().unwrap().key);
    let md = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(&key))
        .expect("the header description");
    // A point on the first words of the line, well inside the text and left of the link.
    let (x, y) = (md.rect[0] + 12.0, md.rect[1] + md.rect[3] / 2.0);
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.1);
    rt.frame(0.2);
    assert!(
        rt.find("room-details-dialog").is_some(),
        "text opens the dialog"
    );
    assert!(rt.take_url_requests().is_empty());
    key_escape(&mut rt);
    let link = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("https://freenet.org/news") && e.rect[1] < 60.0)
        .expect("the link");
    let (x, y) = (
        link.rect[0] + link.rect[2] / 2.0,
        link.rect[1] + link.rect[3] / 2.0,
    );
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.1);
    rt.frame(0.2);
    assert_eq!(rt.take_url_requests(), ["https://freenet.org/news"]);
    assert!(rt.find("room-details-dialog").is_none());
}

fn key_escape(rt: &mut Runtime<RiverApp>) {
    key(rt, Key::Escape);
}

#[test]
fn hidden_characters_in_link_labels_never_reach_the_screen() {
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        rooms[0].description = "See [evil\u{202e}gnp](https://freenet.org/a) now".into();
        if let Some(m) = rooms[0].messages.last_mut() {
            m.md = "a [fake\u{202e}txt](https://freenet.org/b) label".into();
        }
    });
    let rt = render(state, WINDOW_SIZE);
    assert!(shows(&rt, "evilgnp"), "the header label is drawn");
    assert!(shows(&rt, "faketxt"), "the message label is drawn");
    assert!(!texts(&rt).iter().any(|t| t.contains('\u{202e}')));
}

/// A room with a long, multi-paragraph description still fits a normal window without
/// scrolling, and a small window scrolls inside the dialog instead of past the screen.
#[test]
fn the_dialog_fits_the_window() {
    let long = "A long description, with [a link](https://freenet.org).\n\n".repeat(12);
    let build = |size: (f32, f32)| {
        let mut state = from_node(OWNED);
        state.chat.edit_rooms(|rooms| {
            for r in rooms.iter_mut().filter(|r| r.key == OWNED) {
                r.description = long.clone();
                r.details.description_source = long.clone();
            }
        });
        let mut rt = render(state, size);
        press(&mut rt, "room-title");
        rt
    };
    let rect = |rt: &Runtime<RiverApp>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no {key}"))
            .rect
    };
    for size in [
        WINDOW_SIZE,
        NARROW_SCENE_SIZE,
        (640.0, 480.0),
        (640.0, 300.0),
    ] {
        let rt = build(size);
        let dialog = rect(&rt, "room-details-dialog");
        assert!(
            dialog[1] >= 0.0 && dialog[1] + dialog[3] <= size.1,
            "{size:?}: the dialog {dialog:?} is inside the window"
        );
        assert!(rt.find("details-save").is_some());
    }
    // The room-size limits are three to a row in a wide window and one to a row in a narrow
    // one; the byte-size limits are two to a row in a wide window.
    let wide = build(WINDOW_SIZE);
    let y = |rt: &Runtime<RiverApp>, i: usize| rect(rt, &format!("details-limit-{i}"))[1];
    assert_eq!(y(&wide, 0), y(&wide, 1));
    assert_eq!(y(&wide, 0), y(&wide, 3));
    assert_ne!(y(&wide, 0), y(&wide, 2));
    assert_eq!(y(&wide, 2), y(&wide, 4));
    let narrow = build(NARROW_SCENE_SIZE);
    assert_ne!(y(&narrow, 0), y(&narrow, 1));
    assert_ne!(y(&narrow, 2), y(&narrow, 4));
}

#[test]
fn the_dialog_shows_how_much_of_a_limit_is_used() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.details.usage.bans = 4;
        r.details.usage.messages = 61;
    });
    press(&mut rt, "room-title");
    assert!(shows(&rt, "61 held now"));
    assert!(shows(&rt, "4 on the list now"));
}

#[test]
fn the_dialog_says_what_the_room_would_refuse() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    let set = |rt: &mut Runtime<RiverApp>, f: &dyn Fn(&mut super::details::DetailsForm)| {
        f(rt.state.chat.details.as_mut().unwrap());
        redraw_now(rt);
    };
    // A nickname limit over the ceiling, a limit over u32, a description over the limit, and a
    // name over a limit lowered in the same edit.
    set(&mut rt, &|f| f.limits[4].replace_text("1001"));
    assert!(shows(&rt, "Max nickname size can be at most"));
    set(&mut rt, &|f| {
        f.limits[4].replace_text("50");
        f.limits[2].replace_text("4294967296");
    });
    assert!(shows(&rt, "at most 4294967295"));
    set(&mut rt, &|f| {
        f.limits[2].replace_text("1000");
        f.description.replace_text("d".repeat(501));
    });
    assert!(shows(&rt, "Max Room Description Size"));
    set(&mut rt, &|f| {
        f.description.replace_text("short");
        f.limits[5].replace_text("3");
    });
    assert!(shows(&rt, "Max Room Name Size"));
    assert!(save_dimmed(&rt));
    assert!(rt.state.chat.outgoing.is_empty());
}

// ---- @mention autocomplete, and opening a member's dialog from a name, avatar or chip ----

fn type_text(rt: &mut Runtime<RiverApp>, text: &str) {
    press(rt, "composer-field");
    key(rt, Key::Text(text.into()));
}

fn mention_names(rt: &Runtime<RiverApp>) -> Vec<String> {
    rt.state
        .chat
        .mention_popup()
        .map(|p| p.candidates.into_iter().map(|c| c.name).collect())
        .unwrap_or_default()
}

#[test]
fn typing_an_at_lists_the_members_and_filters_as_you_type() {
    let mut rt = render(connected(), WINDOW_SIZE);
    assert!(rt.find("mention-popup-content").is_none());
    type_text(&mut rt, "hi @");
    assert!(rt.find("mention-popup-content").is_some());
    let all = mention_names(&rt);
    // Everyone with a name but you (Sam Rivers), by name.
    assert_eq!(
        all,
        [
            "Elena Petrova",
            "Jonas",
            "Kwame Mensah",
            "Maya Chen",
            "Priya Raman",
            "Tomás"
        ]
    );
    key(&mut rt, Key::Text("jo".into()));
    assert_eq!(mention_names(&rt), ["Jonas"]);
    // A name that only contains the query comes after those that start with it.
    key(&mut rt, Key::Backspace);
    key(&mut rt, Key::Backspace);
    key(&mut rt, Key::Text("e".into()));
    let names = mention_names(&rt);
    assert_eq!(names, ["Elena Petrova", "Kwame Mensah", "Maya Chen"]);
    key(&mut rt, Key::Text("zzz".into()));
    assert!(
        rt.find("mention-popup-content").is_none(),
        "no match, no popup"
    );
}

#[test]
fn an_email_address_is_not_a_mention() {
    let mut rt = render(connected(), WINDOW_SIZE);
    type_text(&mut rt, "write to ian@");
    assert!(rt.find("mention-popup-content").is_none());
}

#[test]
fn enter_picks_the_highlighted_member_and_writes_the_token() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let jonas = uid_of(&rt, "Jonas");
    type_text(&mut rt, "hi @jo");
    let before = rt.state.chat.room().unwrap().messages.len();
    key(&mut rt, Key::Enter);
    assert_eq!(
        rt.state.chat.composer.text,
        format!("hi @[Jonas](rv:{jonas}) ")
    );
    assert_eq!(
        rt.state.chat.room().unwrap().messages.len(),
        before,
        "Enter picked, it did not send"
    );
    assert!(rt.find("mention-popup-content").is_none());
}

#[test]
fn arrow_keys_move_the_highlight_and_tab_picks() {
    let mut rt = render(connected(), WINDOW_SIZE);
    type_text(&mut rt, "@");
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Down);
    assert_eq!(rt.state.chat.mention_popup().unwrap().selected, 2);
    key(&mut rt, Key::Up);
    assert_eq!(rt.state.chat.mention_popup().unwrap().selected, 1);
    key(&mut rt, Key::Up);
    key(&mut rt, Key::Up);
    assert_eq!(
        rt.state.chat.mention_popup().unwrap().selected,
        5,
        "wraps to the last"
    );
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Tab);
    let text = rt.state.chat.composer.text.clone();
    assert!(
        text.starts_with("@[Jonas](rv:") && text.ends_with(") "),
        "{text}"
    );
    assert!(rt.find("mention-popup-content").is_none());
}

#[test]
fn clicking_a_row_picks_that_member() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let priya = uid_of(&rt, "Priya Raman");
    type_text(&mut rt, "cc @pr");
    assert!(rt.find(&format!("mention-popup-option-{priya}")).is_some());
    press(&mut rt, &format!("mention-popup-option-{priya}"));
    assert_eq!(
        rt.state.chat.composer.text,
        format!("cc @[Priya Raman](rv:{priya}) ")
    );
    assert!(rt.find("mention-popup-content").is_none());
    assert!(
        rt.elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some("composer-field") && e.focused),
        "the composer keeps the focus"
    );
}

#[test]
fn escape_closes_the_popup_until_the_caret_leaves_the_word() {
    let mut rt = render(connected(), WINDOW_SIZE);
    type_text(&mut rt, "@ma");
    assert!(rt.find("mention-popup-content").is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.find("mention-popup-content").is_none());
    assert_eq!(
        rt.state.chat.composer.text, "@ma",
        "Escape leaves the text alone"
    );
    key(&mut rt, Key::Text("y".into()));
    assert!(
        rt.find("mention-popup-content").is_none(),
        "still closed in the same word"
    );
    // A new word opens it again.
    key(&mut rt, Key::Text(" @".into()));
    assert!(rt.find("mention-popup-content").is_some());
}

#[test]
fn the_popup_closes_when_the_caret_leaves_the_word() {
    let mut rt = render(connected(), WINDOW_SIZE);
    type_text(&mut rt, "@ma");
    assert!(rt.find("mention-popup-content").is_some());
    key(&mut rt, Key::Text(" ".into()));
    assert!(rt.find("mention-popup-content").is_none());
    // Moving the caret back into the word brings it back.
    key(&mut rt, Key::Left);
    assert!(rt.find("mention-popup-content").is_some());
    rt.state.chat.composer.set_caret(0);
    rt.invalidate();
    rt.frame(1.0);
    assert!(rt.find("mention-popup-content").is_none());
}

#[test]
fn there_is_no_popup_in_a_room_you_cannot_write_to() {
    let mut rt = render(connected(), WINDOW_SIZE);
    type_text(&mut rt, "@");
    assert!(rt.find("mention-popup-content").is_some());
    for r in &mut rt.state.chat.rooms {
        r.send_block = Some("You have been banned.".into());
    }
    rt.invalidate();
    settle(&mut rt);
    assert!(rt.find("mention-popup-content").is_none());
    assert!(rt.state.chat.mention_popup().is_none());
}

#[test]
fn unnamed_members_and_you_are_not_offered() {
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let m = rooms[0]
            .members
            .iter_mut()
            .find(|m| m.nickname == "Tomás")
            .unwrap();
        m.claimed = false;
    });
    type_text(&mut rt, "@");
    let names = mention_names(&rt);
    assert!(!names.contains(&"Tomás".to_owned()));
    assert!(!names.contains(&"Sam Rivers".to_owned()));
}

#[test]
fn members_with_one_name_are_told_apart_by_their_id() {
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let m = rooms[0]
            .members
            .iter_mut()
            .find(|m| m.nickname == "Tomás")
            .unwrap();
        m.nickname = "jonas".into();
    });
    type_text(&mut rt, "@jonas");
    let p = rt.state.chat.mention_popup().unwrap();
    assert_eq!(p.candidates.len(), 2);
    assert!(p.candidates.iter().all(|c| c.duplicate));
}

#[test]
fn the_token_is_the_one_the_web_ui_writes() {
    use freenet_scaffold::util::FastHash;
    use river_core::mention::{MentionSegment, encode_mention, parse_segments};
    use river_core::room_state::member::MemberId;
    let id = MemberId(FastHash(0x1234_5678_9abc_def0));
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let m = rooms[0]
            .members
            .iter_mut()
            .find(|m| m.nickname == "Jonas")
            .unwrap();
        m.uid = id.to_string();
        m.nickname = "Jo [x](y)".into();
    });
    type_text(&mut rt, "hey @jo");
    key(&mut rt, Key::Tab);
    let text = rt.state.chat.composer.text.clone();
    let token = encode_mention(id, "Jo [x](y)");
    assert_eq!(text, format!("hey {token} "));
    // It reads back as a real mention of that member.
    let segs = parse_segments(&text);
    let mentions: Vec<_> = segs
        .iter()
        .filter_map(|s| match s {
            MentionSegment::Mention(m) => Some(m),
            _ => None,
        })
        .collect();
    assert_eq!(mentions.len(), 1);
    assert!(mentions[0].member_ref.matches(id));
    // And sending it sends the token as written.
    key(&mut rt, Key::Text("there".into()));
    key(&mut rt, Key::Enter);
    let last = rt.state.chat.room().unwrap().last_message().unwrap();
    assert_eq!(last.text, format!("hey {token} there"));
}

fn chat_with_chip(chip: impl Fn(&str) -> String) -> (Runtime<RiverApp>, String) {
    let mut state = connected();
    let jonas = {
        let rt = render(connected(), WINDOW_SIZE);
        uid_of(&rt, "Jonas")
    };
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let me = room.me;
        let mid = room.messages.last().map_or(0, |m| m.id) + 1;
        let md = chip(&jonas);
        room.messages.push(super::model::Message {
            id: mid,
            key: format!("chip-{mid}"),
            author: me,
            time: room.messages.last().map_or(0, |m| m.time),
            text: "@Jonas".into(),
            source: String::new(),
            md,
            reply_to: None,
            reply_gone: false,
            reactions: Vec::new(),
            edited: false,
            pending: None,
            delay_secs: None,
        });
    });
    (render(state, WINDOW_SIZE), jonas)
}

/// Press on the chip of the last message, which is a message of nothing else.
fn press_chip(rt: &mut Runtime<RiverApp>) {
    let id = rt
        .state
        .chat
        .room()
        .unwrap()
        .last_message()
        .unwrap()
        .key
        .clone();
    let [x, y, _, h] = rect_of(rt, &format!("md-{id}"));
    let (x, y) = (x + 10.0, y + h / 2.0);
    rt.pointer_move(x, y);
    rt.frame(0.1);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

#[test]
fn clicking_a_mention_chip_opens_the_member_dialog() {
    let scheme = super::model::mention_scheme();
    let (mut rt, jonas) = chat_with_chip(|uid| format!("[@Jonas]({scheme}:member:{uid})"));
    assert!(rt.state.chat.member_modal.is_none());
    press_chip(&mut rt);
    assert_eq!(rt.state.chat.member_modal, Some(jonas));
    assert!(rt.find("member-info-dialog").is_some());
}

#[test]
fn a_forged_chip_opens_nothing() {
    let (mut rt, _) = chat_with_chip(|uid| format!("[@Jonas](rvm-0000000000000000:member:{uid})"));
    press_chip(&mut rt);
    assert!(rt.state.chat.member_modal.is_none());
}

#[test]
fn a_chip_of_someone_not_in_the_room_opens_nothing() {
    let scheme = super::model::mention_scheme();
    let (mut rt, _) = chat_with_chip(|_| format!("[@Jonas]({scheme}:member:NOSUCHID)"));
    press_chip(&mut rt);
    assert!(rt.state.chat.member_modal.is_none());
}

#[test]
fn clicking_an_author_name_or_avatar_opens_their_dialog() {
    for part in ["author-name", "author-avatar"] {
        let mut rt = render(connected(), WINDOW_SIZE);
        let room = rt.state.chat.room().unwrap();
        // The newest run of one author's messages, which is on screen.
        let n = room.messages.len();
        let at = (1..n)
            .rev()
            .find(|&i| room.messages[i - 1].author != room.messages[i].author)
            .unwrap();
        let first = &room.messages[at];
        let uid = room.member(first.author).unwrap().uid.clone();
        let key = format!("{part}-{}", first.key);
        assert!(rt.find("member-info-dialog").is_none());
        press(&mut rt, &key);
        assert_eq!(rt.state.chat.member_modal, Some(uid), "{part}");
        assert!(rt.find("member-info-dialog").is_some(), "{part}");
    }
}

fn mods(m: rune::Mods) -> KeyEvent {
    KeyEvent {
        key: Key::Enter,
        mods: m,
    }
}

#[test]
fn escape_then_send_then_a_new_at_sign_opens_the_popup_again() {
    let mut rt = render(connected(), WINDOW_SIZE);
    type_text(&mut rt, "@ma");
    key(&mut rt, Key::Escape);
    assert!(rt.find("mention-popup-content").is_none());
    key(&mut rt, Key::Enter);
    assert_eq!(rt.state.chat.composer.text, "");
    key(&mut rt, Key::Text("@".into()));
    assert!(rt.find("mention-popup-content").is_some());
}

#[test]
fn escape_then_deleting_the_word_then_an_at_sign_opens_the_popup_again() {
    let mut rt = render(connected(), WINDOW_SIZE);
    type_text(&mut rt, "@ma");
    key(&mut rt, Key::Escape);
    for _ in 0..3 {
        key(&mut rt, Key::Backspace);
    }
    key(&mut rt, Key::Text("@".into()));
    assert!(rt.find("mention-popup-content").is_some());
}

#[test]
fn modified_enter_and_word_keys_belong_to_the_composer() {
    let mut rt = render(connected(), WINDOW_SIZE);
    type_text(&mut rt, "@jo");
    for m in [
        rune::Mods {
            alt: true,
            ..Default::default()
        },
        rune::Mods {
            ctrl: true,
            ..Default::default()
        },
        rune::Mods {
            shift: true,
            ..Default::default()
        },
    ] {
        rt.key(mods(m));
        rt.frame(0.3);
        assert!(
            !rt.state.chat.composer.text.contains("rv:"),
            "{m:?} picked a member"
        );
    }
    let before = rt.state.chat.composer.focus;
    rt.key(KeyEvent {
        key: Key::Left,
        mods: rune::Mods {
            ctrl: true,
            ..Default::default()
        },
    });
    rt.frame(0.3);
    assert!(
        rt.state.chat.composer.focus < before,
        "Ctrl+Left moved the caret"
    );
}

#[test]
fn opening_a_member_closes_other_overlays_and_keeps_a_nickname_being_typed() {
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.state.chat.emoji_open = true;
    let me = rt
        .state
        .chat
        .room()
        .unwrap()
        .member(rt.state.chat.room().unwrap().me)
        .unwrap()
        .uid
        .clone();
    rt.state.chat.open_member(&me);
    assert!(!rt.state.chat.emoji_open);
    rt.state.chat.nickname.replace_text("half typed");
    rt.state.chat.open_member(&me);
    assert_eq!(rt.state.chat.nickname.text, "half typed");
}

#[test]
fn a_name_with_hidden_characters_is_listed_cleaned_and_an_empty_one_not_at_all() {
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let ms = &mut rooms[0].members;
        ms.iter_mut()
            .find(|m| m.nickname == "Jonas")
            .unwrap()
            .nickname = "Jo\u{202e}nas".into();
        ms.iter_mut()
            .find(|m| m.nickname == "Tomás")
            .unwrap()
            .nickname = "\u{200b}".into();
    });
    type_text(&mut rt, "@");
    let names = mention_names(&rt);
    assert!(names.contains(&"Jonas".to_owned()), "{names:?}");
    assert!(!names.iter().any(|n| n.is_empty() || n.contains('\u{200b}')));
    assert_eq!(names.len(), 5);
}

#[test]
fn duplicates_are_judged_over_every_match_not_only_the_first_eight() {
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.state.chat.edit_rooms(|rooms| {
        let ms = &mut rooms[0].members;
        for i in 0..9u32 {
            let mut m =
                super::model::Member::new(500 + i, format!("Aaa{i}"), super::model::Role::Member);
            m.uid = format!("U{i}");
            ms.push(m);
        }
        // Ties with the eighth listed and sorts after it, so it is not listed.
        let mut m = super::model::Member::new(600, "aaa7", super::model::Role::Member);
        m.uid = "U600".into();
        ms.push(m);
    });
    type_text(&mut rt, "@aaa");
    let p = rt.state.chat.mention_popup().unwrap();
    assert_eq!(p.candidates.len(), 8);
    assert!(
        p.candidates[7].duplicate,
        "Aaa7 shares its name with a member past the eighth"
    );
}

fn help_of(rt: &Runtime<RiverApp>, key: &str) -> Option<String> {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("no {key}"))
        .help
}

#[test]
fn up_in_an_empty_composer_edits_your_last_message() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let mine = message_of(&rt, true);
    let text = rt
        .state
        .chat
        .room()
        .unwrap()
        .message_by_key(&mine)
        .unwrap()
        .text
        .clone();
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Up);
    assert_eq!(rt.state.chat.composer.text, text);
    assert!(rt.find("editing").is_some());
}

#[test]
fn up_does_nothing_with_text_typed_or_while_replying() {
    let mut rt = render(connected(), WINDOW_SIZE);
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Text("hi".into()));
    key(&mut rt, Key::Up);
    assert!(rt.find("editing").is_none());
    assert_eq!(rt.state.chat.composer.text, "hi");
    rt.state.chat.composer.replace_text("");
    let theirs = message_of(&rt, false);
    rt.state.chat.start_reply(&theirs);
    rt.frame(0.5);
    key(&mut rt, Key::Up);
    assert!(rt.find("editing").is_none());
    assert!(rt.find("replying").is_some());
}

#[test]
fn up_with_no_message_of_yours_does_nothing() {
    let mut rt = render(connected(), WINDOW_SIZE);
    press(&mut rt, &format!("room-{EMPTY_ROOM}"));
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Up);
    assert!(rt.find("editing").is_none());
}

#[test]
fn escape_cancels_an_edit_and_a_reply() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let mine = message_of(&rt, true);
    rt.state.chat.composer.replace_text("my draft");
    hover_press(&mut rt, &format!("edit-{mine}"));
    assert!(rt.find("editing").is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.find("editing").is_none());
    assert_eq!(rt.state.chat.composer.text, "my draft");

    let theirs = message_of(&rt, false);
    hover_press(&mut rt, &format!("reply-{theirs}"));
    assert!(rt.find("replying").is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.find("replying").is_none());
}

fn type_bytes(rt: &mut Runtime<RiverApp>, n: usize) {
    let text = "a".repeat(n);
    rt.update(|s, _| s.chat.composer.replace_text(&text));
    rt.frame(0.5);
}

/// Type 'a's until the draft measures exactly `target` encoded bytes. Fails if the size steps
/// over `target` (it would then not be the size the test claims to check).
fn fit(rt: &mut Runtime<RiverApp>, target: usize) {
    let size_of = |rt: &mut Runtime<RiverApp>, n: usize| {
        rt.state.chat.composer.replace_text("a".repeat(n));
        rt.state.chat.draft_size().unwrap().0
    };
    let mut n = 0;
    while size_of(rt, n) < target {
        n += 1;
    }
    assert_eq!(size_of(rt, n), target, "the size steps over {target}");
    type_bytes(rt, n);
    assert_eq!(rt.state.chat.draft_size().unwrap().0, target);
}

#[test]
fn the_byte_counter_shows_from_eighty_percent_and_blocks_sending_over_the_limit() {
    let mut rt = node_rooms(|_| {});
    assert_eq!(rt.state.chat.draft_size().unwrap().1, 1000);
    fit(&mut rt, 100);
    assert!(rt.find("byte-counter").is_none(), "far from the limit");
    fit(&mut rt, 800);
    assert!(
        rt.find("byte-counter").is_none(),
        "exactly 80% is not past it"
    );
    fit(&mut rt, 801);
    assert!(
        texts(&rt).contains(&"801/1000".to_owned()),
        "{:?}",
        texts(&rt)
    );
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Enter);
    assert_eq!(sent(&mut rt).len(), 1, "near the limit still sends");

    // Over the limit: said in full, and refused with the draft kept.
    rt.update(|s, _| s.chat.composer.replace_text("a".repeat(1000)));
    rt.frame(0.5);
    let size = rt.state.chat.draft_size().unwrap().0;
    assert!(size > 1000, "{size}");
    assert!(shows(
        &rt,
        &format!("Message too long \u{2014} {size}/1000 bytes")
    ));
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Enter);
    assert!(sent(&mut rt).is_empty(), "over the limit is refused");
    assert_eq!(rt.state.chat.composer.text.len(), 1000, "the draft is kept");
    press(&mut rt, "send");
    assert!(sent(&mut rt).is_empty(), "the Send button too");

    fit(&mut rt, 1000);
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Enter);
    assert_eq!(sent(&mut rt).len(), 1, "exactly at the limit sends");
}

#[test]
fn the_byte_counter_counts_utf8_bytes_and_replies_carry_overhead() {
    let mut rt = node_rooms(|_| {});
    let plain = |rt: &Runtime<RiverApp>| rt.state.chat.draft_size().unwrap().0;
    rt.state.chat.composer.replace_text("a");
    let one = plain(&rt);
    rt.state.chat.composer.replace_text("\u{20ac}");
    assert_eq!(plain(&rt), one + 2, "a euro sign is three bytes");
    let theirs = message_of(&rt, false);
    rt.state.chat.start_reply(&theirs);
    assert!(
        plain(&rt) > one + 2,
        "a reply embeds who and what it answers"
    );
}

#[test]
fn a_message_time_shows_the_full_date_on_hover() {
    let rt = render(connected(), WINDOW_SIZE);
    let room = rt.state.chat.room().unwrap();
    let first = &room.messages[0];
    let help = help_of(&rt, &format!("time-{}", first.key)).unwrap();
    assert_eq!(
        help,
        super::model::full_time(rt.state.chat.day_zero, first.time)
    );
    assert!(
        help.contains("2026") && help.contains(&super::model::clock(first.time)),
        "{help}"
    );
    // A continuation row's gutter time says it too.
    let cont = room
        .messages
        .windows(2)
        .find(|w| w[0].author == w[1].author && w[0].time / 1440 == w[1].time / 1440)
        .map(|w| w[1].key.clone())
        .unwrap();
    assert!(help_of(&rt, &format!("time-{cont}")).is_some());
}

/// The delay is in the tooltip of a group's time and of a later row's, and a row already drawn
/// takes a new one, in a short history and in one long enough to be virtualized.
#[test]
fn a_message_time_says_how_long_the_message_took_to_arrive() {
    for count in [2u32, 150] {
        let mut rt = node_rooms(|rooms| {
            let r = &mut rooms[0];
            let template = r.messages.last().unwrap().clone();
            r.messages.clear();
            r.joins.clear();
            for i in 0..count {
                let mut m = template.clone();
                m.key = format!("late-{i}");
                m.id = template.id + i;
                m.author = r.members[0].id;
                m.reply_to = None;
                r.messages.push(m);
            }
        });
        rt.frame(1.0 / 60.0);
        let drawn: Vec<(String, u32)> = {
            let keys: Vec<_> = rt.elements().into_iter().filter_map(|e| e.key).collect();
            let messages = &rt.state.chat.room().unwrap().messages;
            let drawn = messages
                .iter()
                .filter(|m| keys.contains(&format!("time-{}", m.key)));
            drawn.map(|m| (m.key.clone(), m.time)).collect()
        };
        assert!(drawn.len() >= 2, "{count}: {drawn:?}");
        let mut rooms = rt.state.chat.rooms().to_vec();
        for (delay, said) in [
            (None, ""),
            (Some(12), " (received after 12s delay)"),
            (Some(3900), " (received after 1h 5m delay)"),
        ] {
            for m in &mut rooms[0].messages {
                m.delay_secs = delay;
            }
            rt.update(|s, _| {
                let now = s.chat.now;
                s.chat
                    .show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, now);
            });
            rt.frame(1.0 / 60.0);
            for (key, time) in &drawn {
                let full = super::model::full_time(rt.state.chat.day_zero, *time);
                assert_eq!(
                    help_of(&rt, &format!("time-{key}")).unwrap(),
                    format!("{full}{said}"),
                    "{count} messages, {key}"
                );
            }
        }
    }
}

#[test]
fn a_delay_reads_as_in_the_web_ui() {
    let mut chat = node_chat().chat;
    chat.show_node_rooms(
        super::example::data().rooms,
        None,
        super::LinkStatus::Live,
        0,
    );
    let mut m = chat.rooms()[0].messages[0].clone();
    let full = super::model::full_time(0, m.time);
    for (secs, said) in [
        (0, "0s"),
        (59, "59s"),
        (60, "1m"),
        (3599, "59m"),
        (3600, "1h"),
        (3659, "1h"),
        (3660, "1h 1m"),
        (86_399, "23h 59m"),
        (86_400, "1d"),
        (200_000, "2d"),
    ] {
        m.delay_secs = Some(secs);
        assert_eq!(
            super::model::time_help(0, &m),
            format!("{full} (received after {said} delay)")
        );
    }
}

#[test]
fn the_full_time_is_the_web_uis_format() {
    // 2026-11-19 is a Thursday.
    let day = super::model::days_from_civil(2026, 11, 19);
    assert_eq!(
        super::model::full_time(day, 14 * 60 + 5),
        "Thu, Nov 19, 2026 14:05"
    );
    assert_eq!(
        super::model::full_time(day, 1440 + 9),
        "Fri, Nov 20, 2026 00:09"
    );
    assert_eq!(super::model::full_time(day, 0), "Thu, Nov 19, 2026 00:00");
}

#[test]
fn hovering_a_reaction_names_who_reacted() {
    let rt = node_rooms(|rooms| {
        let room = &mut rooms[0];
        let me = room.me;
        let other = room.members.iter().find(|m| m.id != me).unwrap().id;
        let last = room.messages.len() - 1;
        room.messages[last].reactions = vec![
            super::Reaction {
                emoji: "🎉".into(),
                by: vec![other, me],
            },
            super::Reaction {
                emoji: "👍".into(),
                by: vec![other],
            },
        ];
    });
    let room = rt.state.chat.room().unwrap();
    let me = room.nickname(room.me).to_owned();
    let other = room
        .members
        .iter()
        .find(|m| m.id != room.me)
        .unwrap()
        .nickname
        .clone();
    let target = room.last_message().unwrap().key.clone();
    assert_eq!(
        help_of(&rt, &format!("reaction-{target}-🎉")).unwrap(),
        format!("{other}, {me} (click to remove)")
    );
    assert_eq!(
        help_of(&rt, &format!("reaction-{target}-👍")).unwrap(),
        other
    );
}

#[test]
fn latest_shows_when_scrolled_away_and_jumps_to_the_end() {
    let mut rt = render(connected(), WINDOW_SIZE);
    assert!(rt.find("latest").is_none(), "at the newest message");
    let (x, y) = rt.find("history-frame").unwrap();
    rt.wheel(x, y, 2000.0);
    for i in 0..10 {
        rt.frame(1.0 + f64::from(i) * 0.05);
    }
    assert!(rt.find("latest").is_some(), "scrolled up");
    press(&mut rt, "latest");
    for i in 0..60 {
        rt.frame(3.0 + f64::from(i) * 0.05);
    }
    assert!(rt.find("latest").is_none(), "back at the end");
}

#[test]
fn the_apps_title_has_the_room_and_a_count_only_once_known_to_be_unfocused() {
    let mut s = connected();
    s.chat.select(EMPTY_ROOM);
    let name = s.chat.room().unwrap().name.clone();
    // No focus event yet: treated as focused, so no prefix on a window that has focus.
    assert_eq!(s.window_title(4), format!("River - {name}"));
    s.focus_changed(false);
    assert_eq!(s.window_title(4), format!("(4) River - {name}"));
    assert_eq!(s.window_title(0), format!("River - {name}"));
    s.focus_changed(true);
    assert_eq!(s.window_title(4), format!("River - {name}"));
}

/// Mark the open room's newest message of mine as on its way, failed, or unreadable.
fn spoil_newest_of_mine(rt: &mut Runtime<RiverApp>, how: &str) {
    rt.update(|s, _| {
        let how = how.to_owned();
        s.chat.edit_rooms(move |rooms| {
            let room = &mut rooms[0];
            let me = room.me;
            let m = room
                .messages
                .iter_mut()
                .rev()
                .find(|m| m.author == me)
                .unwrap();
            match how.as_str() {
                "pending" => {
                    m.pending = Some(super::model::Pending {
                        entry: 1,
                        failed: None,
                        retry: false,
                    })
                }
                "failed" => {
                    m.pending = Some(super::model::Pending {
                        entry: 1,
                        failed: Some("no".into()),
                        retry: true,
                    })
                }
                _ => m.source.clear(),
            }
        })
    });
    rt.frame(0.5);
}

#[test]
fn up_refuses_when_your_newest_message_cannot_be_edited_and_does_not_pick_an_older_one() {
    for how in ["pending", "failed", "unreadable"] {
        let mut rt = node_rooms(|_| {});
        // An older message of mine that could be edited.
        let room = rt.state.chat.room().unwrap();
        let mine = room.messages.iter().filter(|m| m.author == room.me).count();
        assert!(mine >= 2, "the example room has older messages of mine");
        spoil_newest_of_mine(&mut rt, how);
        press(&mut rt, "composer-field");
        key(&mut rt, Key::Up);
        assert!(rt.find("editing").is_none(), "{how}");
        assert_eq!(rt.state.chat.composer.text, "", "{how}");
        assert!(!rt.state.chat.edit_last(), "{how}");
    }
}

#[test]
fn the_composers_keys_run_in_order_escape_closes_the_picker_before_the_reply() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let theirs = message_of(&rt, false);
    hover_press(&mut rt, &format!("reply-{theirs}"));
    rt.update(|s, _| s.chat.emoji_open = true);
    rt.frame(0.5);
    press(&mut rt, "composer-field");
    key(&mut rt, Key::Escape);
    assert!(!rt.state.chat.emoji_open, "the picker closes first");
    assert!(rt.find("replying").is_some(), "and the reply stays");
    key(&mut rt, Key::Escape);
    assert!(
        rt.find("replying").is_none(),
        "the next Escape abandons the reply"
    );
    // Up comes after Escape and only acts on an empty composer.
    key(&mut rt, Key::Up);
    assert!(rt.find("editing").is_some());
}

#[test]
fn escape_cancels_a_reply_when_the_composer_does_not_have_focus() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let theirs = message_of(&rt, false);
    hover_press(&mut rt, &format!("reply-{theirs}"));
    assert!(rt.find("replying").is_some());
    assert!(
        rt.state.chat.composer.focused,
        "a reply focuses the composer"
    );
    // Focus moves off the composer, onto a control elsewhere in the conversation.
    press(&mut rt, "emoji");
    press(&mut rt, "emoji");
    rt.update(|s, _| s.chat.composer.focused = false);
    rt.frame(0.5);
    key(&mut rt, Key::Escape);
    assert!(rt.find("replying").is_none());
}

#[test]
fn a_blocked_send_says_why_and_a_room_without_a_limit_blocks_nothing() {
    let mut rt = node_rooms(|_| {});
    rt.update(|s, _| s.chat.composer.replace_text("a".repeat(1000)));
    rt.frame(0.5);
    assert_eq!(
        help_of(&rt, "send").as_deref(),
        Some("Message exceeds the 1000 byte limit")
    );
    let mut rt = node_rooms(|rooms| rooms[0].details.limits.max_message_size = 0);
    rt.update(|s, _| s.chat.composer.replace_text("a".repeat(5000)));
    rt.frame(0.5);
    assert!(rt.state.chat.draft_size().is_none() && !rt.state.chat.over_limit());
    assert!(rt.find("byte-counter").is_none());
    // The box, not the field: 5000 letters wrap to far more lines than the box shows, so the
    // field's middle is scrolled out of sight and a press there lands on the history instead.
    press(&mut rt, "composer-input");
    key(&mut rt, Key::Enter);
    assert_eq!(sent(&mut rt).len(), 1, "no known limit, nothing to refuse");
}

#[test]
fn the_mention_popup_gets_escape_and_up_before_the_reply_edit_and_picker_handlers() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let theirs = message_of(&rt, false);
    hover_press(&mut rt, &format!("reply-{theirs}"));
    type_text(&mut rt, "@");
    assert!(rt.state.chat.mention_popup().is_some());
    rt.update(|s, _| s.chat.emoji_open = true);
    rt.frame(0.5);
    key(&mut rt, Key::Escape);
    assert!(
        rt.state.chat.mention_popup().is_none(),
        "the popup took Escape"
    );
    assert!(rt.find("replying").is_some(), "the reply is still there");
    assert!(rt.state.chat.emoji_open, "and so is the picker");
    // Up moves within the popup; it does not start an edit (the composer is not empty).
    rt.state.chat.composer.replace_text("");
    key(&mut rt, Key::Escape);
    assert!(!rt.state.chat.emoji_open, "then the picker");
    key(&mut rt, Key::Escape);
    assert!(rt.find("replying").is_none(), "then the reply");
}

// Deputies, as the web UI shows them. In the example Town Square Jonas is the owner's deputy
// (he can ban you) and Elena is your own.

#[test]
fn a_deputy_has_a_tag_on_their_messages_and_a_shield_in_the_list() {
    let rt = render(connected(), WINDOW_SIZE);
    // Elena's messages carry DEPUTY and the owner's OWNER.
    assert!(rt.find("tag-deputy").is_some());
    assert!(rt.find("tag-owner").is_some());
    assert!(shows(&rt, "DEPUTY"));
    let room = rt.state.chat.room().unwrap();
    let elena = room
        .members
        .iter()
        .find(|m| m.nickname == "Elena Petrova")
        .unwrap();
    let jonas = room.members.iter().find(|m| m.nickname == "Jonas").unwrap();
    let kwame = room
        .members
        .iter()
        .find(|m| m.nickname == "Kwame Mensah")
        .unwrap();
    let (elena, jonas, kwame) = (elena.id, jonas.id, kwame.id);
    assert!(rt.find(&format!("member-deputy-{elena}")).is_some());
    assert!(rt.find(&format!("member-deputy-{jonas}")).is_some());
    assert!(rt.find(&format!("member-deputy-{kwame}")).is_none());
    // The shield says who appointed them and what that means for you.
    let tip = |rt: &Runtime<RiverApp>, id: u32| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(format!("member-deputy-{id}").as_str()))
            .and_then(|e| e.help)
    };
    assert_eq!(
        tip(&rt, jonas).as_deref(),
        Some("Deputy (appointed by the room owner). Can ban you.")
    );
    assert_eq!(
        tip(&rt, elena).as_deref(),
        Some("Deputy (appointed by you). Cannot ban you.")
    );
    // The owner keeps the crown, not a shield.
    let maya = rt
        .state
        .chat
        .room()
        .unwrap()
        .members
        .iter()
        .find(|m| m.role == super::model::Role::Owner)
        .unwrap()
        .id;
    assert!(rt.find(&format!("member-deputy-{maya}")).is_none());
}

#[test]
fn a_deputys_dialog_has_the_tag_and_who_deputized_them() {
    let mut rt = render(connected(), WINDOW_SIZE);
    open_member(&mut rt, "Jonas");
    assert!(rt.find("member-tag-deputy").is_some());
    assert!(shows(&rt, "Deputy"));
    assert!(shows(&rt, "Deputized by:"));
    assert!(shows(&rt, "the room owner"));
    // The appointer opens their own dialog.
    press(&mut rt, "member-appointer-0");
    assert_eq!(rt.state.chat.member_modal, Some(uid_of(&rt, "Maya Chen")));
    assert!(rt.find("member-tag-deputy").is_none());
    assert!(rt.find("member-deputized-by").is_none());
    key(&mut rt, Key::Escape);
    // A plain member has neither.
    open_member(&mut rt, "Kwame Mensah");
    assert!(rt.find("member-tag-deputy").is_none());
    assert!(rt.find("member-deputized-by").is_none());
}

#[test]
fn a_name_that_imitates_a_deputy_is_warned_about() {
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let owner = room
            .members
            .iter()
            .find(|m| m.role == super::model::Role::Owner)
            .unwrap()
            .id;
        // A Cyrillic "о" for Jonas's first "o"; a name of their own; Elena's name with a
        // zero-width character; and the owner's.
        for (id, name) in [
            (91, "J\u{043e}nas"),
            (92, "Jonas2"),
            (93, "Elena\u{200B} Petrova"),
        ] {
            let mut m = super::model::Member::new(id, name, super::model::Role::Member);
            m.invited_by = Some(owner);
            room.members.push(m);
        }
    });
    let mut rt = render(state, WINDOW_SIZE);
    for (uid, warned, text) in [
        ("91", true, "NOT a moderator"),
        ("92", false, ""),
        ("93", true, "NOT a moderator"),
    ] {
        rt.state.chat.open_member(uid);
        rt.invalidate();
        settle(&mut rt);
        assert_eq!(
            rt.find("member-tag-impersonation").is_some(),
            warned,
            "member {uid}"
        );
        if warned {
            assert!(shows(&rt, text), "member {uid}");
            assert!(shows(&rt, "Resembles:"));
        }
        key(&mut rt, Key::Escape);
        settle(&mut rt);
    }
    // The real deputies are not accused of imitating themselves.
    for name in ["Jonas", "Elena Petrova"] {
        open_member(&mut rt, name);
        assert!(rt.find("member-tag-impersonation").is_none(), "{name}");
        key(&mut rt, Key::Escape);
        settle(&mut rt);
    }
}

#[test]
fn deputy_names_with_nothing_chosen_are_not_protected() {
    use super::model::{Member, Role};
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        // A deputy who never chose a name (shown as a stand-in), and one whose name is a
        // placeholder. Neither protects the name it wears.
        let jonas = room
            .members
            .iter_mut()
            .find(|m| m.nickname == "Jonas")
            .unwrap();
        jonas.claimed = false;
        let elena = room
            .members
            .iter_mut()
            .find(|m| m.nickname == "Elena Petrova")
            .unwrap();
        elena.nickname = "Unknown".into();
        for (id, name) in [(91, "Jonas"), (92, "unknown")] {
            let mut m = Member::new(id, name, Role::Member);
            m.invited_by = Some(12);
            room.members.push(m);
        }
    });
    let mut rt = render(state, WINDOW_SIZE);
    for uid in ["91", "92"] {
        rt.state.chat.open_member(uid);
        rt.invalidate();
        settle(&mut rt);
        assert!(
            rt.find("member-tag-impersonation").is_none(),
            "member {uid}"
        );
        key(&mut rt, Key::Escape);
        settle(&mut rt);
    }
}

#[test]
fn two_deputies_with_the_same_name_get_a_sentence_true_of_both() {
    use super::model::{Appointer, Member, Role};
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let mut twin = Member::new(91, "J\u{043e}nas", Role::Deputy);
        twin.invited_by = Some(12);
        twin.deputized_by = vec![Appointer::Owner];
        twin.can_ban_you = Some(true);
        room.members.push(twin);
    });
    let mut rt = render(state, WINDOW_SIZE);
    rt.state.chat.open_member("91");
    rt.invalidate();
    settle(&mut rt);
    assert!(rt.find("member-tag-impersonation").is_some());
    assert!(shows(&rt, "Both are real"));
    assert!(!shows(&rt, "NOT a moderator"));
}

#[test]
fn colliding_deputy_names_are_taken_in_member_id_order_not_list_order() {
    use super::model::{Appointer, Member, Role};
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        // Real uids are truncated base32, which a number parse cannot order. The listed-first
        // twin has the LATER member id, so the other must be the one named.
        for (id, uid, name, order) in [
            (91, "q7xk3m2f", "Zed", 5),
            (92, "b4tn8w6c", "Z\u{0435}d", 1),
        ] {
            let mut m = Member::new(id, name, Role::Deputy);
            m.uid = uid.into();
            m.order = order;
            m.invited_by = Some(12);
            m.deputized_by = vec![Appointer::Owner];
            m.can_ban_you = Some(true);
            room.members.push(m);
        }
        let mut imp = Member::new(93, "ZE\u{0044}", Role::Member);
        imp.uid = "h2p5v9ra".into();
        imp.invited_by = Some(12);
        room.members.push(imp);
    });
    let room = state.chat.room().unwrap();
    let imp = room.member_by_uid("h2p5v9ra").unwrap();
    let hit = super::member_modal::imitation(room, imp).expect("imitation");
    assert_eq!(hit.who.nickname, "Z\u{0435}d");
    // And the dialog shows the warning.
    let mut rt = render(state, WINDOW_SIZE);
    rt.state.chat.open_member("h2p5v9ra");
    rt.invalidate();
    settle(&mut rt);
    assert!(rt.find("member-tag-impersonation").is_some());
}

// Deputize and Revoke deputy -------------------------------------------------------------------

/// Node rooms where Sam (the viewer) is the owner of the first room and every other member is a
/// plain member, after `edit`.
fn as_owner(edit: impl FnOnce(&mut super::Room)) -> Runtime<RiverApp> {
    node_rooms(|rooms| {
        let room = &mut rooms[0];
        let me = room.me;
        for m in &mut room.members {
            m.role = if m.id == me {
                super::model::Role::Owner
            } else {
                super::model::Role::Member
            };
            m.my_deputy = false;
            m.deputized_by.clear();
            m.can_ban_you = None;
        }
        edit(room);
    })
}

fn dialog_of(rt: &mut Runtime<RiverApp>, name: &str) {
    open_member(rt, name);
    settle(rt);
}

#[test]
fn the_owner_is_offered_deputize_for_any_other_member_and_it_asks_first() {
    let mut rt = as_owner(|_| {});
    dialog_of(&mut rt, "Jonas");
    assert!(rt.find("member-deputize").is_some());
    assert!(rt.find("member-revoke-deputy").is_none());
    assert!(shows(&rt, "Let Jonas help moderate people you invited."));
    press(&mut rt, "member-deputize");
    // Nothing is sent by the first press: it asks.
    assert!(sent(&mut rt).is_empty());
    assert!(rt.find("member-deputy-confirm").is_some());
    assert!(shows(&rt, "Deputize this member?"));
    press(&mut rt, "member-deputy-cancel");
    assert!(sent(&mut rt).is_empty());
    assert!(rt.find("member-deputy-confirm").is_none());
    assert!(rt.find("member-deputize").is_some());
    press(&mut rt, "member-deputize");
    press(&mut rt, "member-deputy-confirm");
    assert_eq!(
        sent(&mut rt),
        [Action::SetDeputy {
            target: uid_of(&rt, "Jonas"),
            grant: true
        }]
    );
    assert!(rt.state.chat.deputy_confirm.is_none());
    assert!(
        rt.state.chat.member_modal.is_some(),
        "stays to show its state"
    );
}

#[test]
fn one_of_my_deputies_is_offered_revoke_even_when_i_invited_nobody() {
    // Sam invited nobody in the example, and is not the owner; Elena is Sam's deputy.
    let mut rt = node_rooms(|_| {});
    dialog_of(&mut rt, "Elena Petrova");
    assert!(rt.find("member-deputize").is_none());
    assert!(rt.find("member-revoke-deputy").is_some());
    assert!(shows(
        &rt,
        "Elena Petrova can currently help moderate people you invited."
    ));
    press(&mut rt, "member-revoke-deputy");
    assert!(sent(&mut rt).is_empty());
    assert!(shows(&rt, "Revoke this deputy?"));
    press(&mut rt, "member-deputy-confirm");
    assert_eq!(
        sent(&mut rt),
        [Action::SetDeputy {
            target: uid_of(&rt, "Elena Petrova"),
            grant: false
        }]
    );
}

#[test]
fn a_member_who_invited_nobody_is_not_offered_deputize() {
    let mut rt = node_rooms(|_| {});
    dialog_of(&mut rt, "Jonas");
    assert!(rt.find("member-deputize").is_none());
    assert!(rt.find("member-revoke-deputy").is_none());
}

#[test]
fn a_member_with_someone_in_their_invite_subtree_is_offered_deputize() {
    // Sam did not invite Tomas in the example (Jonas did): make Sam his inviter.
    let mut rt = node_rooms(|rooms| {
        let room = &mut rooms[0];
        let me = room.me;
        let tomas = room
            .members
            .iter_mut()
            .find(|m| m.nickname == "Tomás")
            .unwrap();
        tomas.invited_by = Some(me);
    });
    dialog_of(&mut rt, "Jonas");
    assert!(rt.find("member-deputize").is_some());
}

#[test]
fn nobody_offers_deputize_for_the_owner_or_yourself() {
    let mut rt = as_owner(|_| {});
    dialog_of(&mut rt, "Sam Rivers");
    assert!(rt.find("member-deputize").is_none());
    assert!(rt.find("member-revoke-deputy").is_none());
    key(&mut rt, Key::Escape);
    // A member who is not the owner cannot make the owner a deputy, nor is Revoke shown for them.
    let mut rt = node_rooms(|_| {});
    dialog_of(&mut rt, "Maya Chen");
    assert!(rt.find("member-deputize").is_none());
    assert!(rt.find("member-revoke-deputy").is_none());
}

#[test]
fn a_change_on_its_way_waits_and_a_failed_one_says_why_with_retry_and_discard() {
    let mut rt = as_owner(|room| {
        let uid = room
            .members
            .iter()
            .find(|m| m.nickname == "Jonas")
            .unwrap()
            .uid
            .clone();
        room.members
            .iter_mut()
            .find(|m| m.uid == uid)
            .unwrap()
            .my_deputy = true;
        room.deputy_changes.push(super::model::DeputyChange {
            uid,
            grant: true,
            pending: super::model::Pending {
                entry: 3,
                failed: None,
                retry: false,
            },
        });
    });
    dialog_of(&mut rt, "Jonas");
    assert!(shows(&rt, "Sending"));
    press(&mut rt, "member-revoke-deputy");
    assert!(
        rt.find("member-deputy-confirm").is_none(),
        "one change at a time"
    );
    assert!(sent(&mut rt).is_empty());
    // Failed: why, Retry and Discard; the button is usable again.
    rt.state.chat.edit_rooms(|r| {
        let c = &mut r[0].deputy_changes[0];
        c.pending.failed = Some("Not saved. Freenet refused it: no".into());
        c.pending.retry = true;
        for m in &mut r[0].members {
            m.my_deputy = false;
        }
    });
    redraw(&mut rt);
    assert!(shows(&rt, "Not saved. Freenet refused it: no"));
    press(&mut rt, "deputy-retry");
    press(&mut rt, "deputy-discard");
    assert_eq!(
        sent(&mut rt),
        [Action::Retry { entry: 3 }, Action::Discard { entry: 3 }]
    );
    press(&mut rt, "member-deputize");
    assert!(rt.find("member-deputy-confirm").is_some());
}

#[test]
fn what_the_room_would_not_take_is_said_and_the_button_is_off() {
    let mut rt = as_owner(|room| room.deputy_block = Some("The room says no.".into()));
    dialog_of(&mut rt, "Jonas");
    assert!(shows(&rt, "The room says no."));
    press(&mut rt, "member-deputize");
    assert!(rt.find("member-deputy-confirm").is_none());
    assert!(sent(&mut rt).is_empty());

    // Full: Deputize is off and says so, Revoke is not.
    let mut rt = as_owner(|room| room.deputies_full = true);
    dialog_of(&mut rt, "Jonas");
    assert!(shows(&rt, "most deputies a member can have"));
    press(&mut rt, "member-deputize");
    assert!(rt.find("member-deputy-confirm").is_none());
}

#[test]
fn a_confirmation_does_not_outlive_its_dialog() {
    let mut rt = as_owner(|_| {});
    dialog_of(&mut rt, "Jonas");
    press(&mut rt, "member-deputize");
    assert!(rt.state.chat.deputy_confirm.is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.state.chat.deputy_confirm.is_none());
    dialog_of(&mut rt, "Jonas");
    assert!(rt.find("member-deputy-confirm").is_none());
    // A confirmation made stale (the member is already a deputy by another device) sends nothing.
    press(&mut rt, "member-deputize");
    rt.state.chat.edit_rooms(|r| {
        for m in &mut r[0].members {
            if m.nickname == "Jonas" {
                m.my_deputy = true;
            }
        }
    });
    rt.state.chat.confirm_deputy();
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn in_the_example_rooms_deputizing_changes_only_the_screen() {
    let mut rt = render(connected(), WINDOW_SIZE);
    dialog_of(&mut rt, "Elena Petrova");
    press(&mut rt, "member-revoke-deputy");
    press(&mut rt, "member-deputy-confirm");
    assert!(sent(&mut rt).is_empty());
    let room = rt.state.chat.room().unwrap();
    assert!(
        !room
            .member_by_uid(&uid_of(&rt, "Elena Petrova"))
            .unwrap()
            .my_deputy
    );
}

/// Whether the control keyed `key` is drawn dimmed, as a disabled one is.
fn dimmed(rt: &Runtime<RiverApp>, key: &str) -> bool {
    rt.elements()
        .into_iter()
        .any(|e| e.key.as_deref() == Some(key) && e.opacity < 0.9)
}

#[test]
fn the_offered_buttons_are_usable_and_the_blocked_ones_are_dimmed() {
    let mut rt = as_owner(|_| {});
    dialog_of(&mut rt, "Jonas");
    assert!(!dimmed(&rt, "member-deputize"));
    let mut rt = as_owner(|r| r.deputy_block = Some("no".into()));
    dialog_of(&mut rt, "Jonas");
    assert!(dimmed(&rt, "member-deputize"));
    // A revoke is not held back by what stops a grant.
    let mut rt = node_rooms(|rooms| {
        rooms[0].deputy_grant_block = Some("no nickname".into());
    });
    dialog_of(&mut rt, "Elena Petrova");
    assert!(!dimmed(&rt, "member-revoke-deputy"));
    // Nor is a grant held back by nothing: only by its own block.
    let mut rt = as_owner(|r| r.deputy_grant_block = Some("no nickname".into()));
    dialog_of(&mut rt, "Jonas");
    assert!(dimmed(&rt, "member-deputize"));
    assert!(shows(&rt, "no nickname"));
}

#[test]
fn deputizing_in_a_private_room_sends_to_that_room() {
    let mut rt = node_rooms(|_| {});
    rt.update(|s, _| s.chat.select(PRIVATE_ROOM));
    settle(&mut rt);
    // Sam owns Design Crew.
    dialog_of(&mut rt, "Priya Raman");
    assert!(!dimmed(&rt, "member-deputize"));
    press(&mut rt, "member-deputize");
    press(&mut rt, "member-deputy-confirm");
    let sent: Vec<_> = std::mem::take(&mut rt.state.chat.outgoing);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].room, PRIVATE_ROOM);
    assert_eq!(
        sent[0].action,
        Action::SetDeputy {
            target: uid_of(&rt, "Priya Raman"),
            grant: true
        }
    );
}

// Leaving a room -----------------------------------------------------------------------------------

use crate::rooms::{Action as RoomAction, Command as RoomCommand};

/// The dialog of the room `room` from the node, open.
fn details_open(room: &str) -> Runtime<RiverApp> {
    let mut rt = render(from_node(room), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("room-details-dialog").is_some());
    rt
}

/// An owner's room where the viewer is offered Ban for Jonas.
fn ban_offered(offer: super::model::BanOffer) -> Runtime<RiverApp> {
    let mut rt = as_owner(|_| {});
    let jonas = uid_of(&rt, "Jonas");
    rt.state.chat.edit_rooms(|r| {
        r[0].ban_offers.insert(jonas, offer);
    });
    dialog_of(&mut rt, "Jonas");
    rt
}

#[test]
fn the_details_dialog_offers_leave_room_to_a_member_and_to_the_owner() {
    for room in ["town-square", OWNED] {
        let rt = details_open(room);
        assert!(rt.find("details-leave").is_some(), "{room}");
        assert!(shows(&rt, "Leave room"));
        // Nothing is asked until it is pressed.
        assert!(rt.find("details-leave-confirm").is_none());
    }
}

#[test]
fn pressing_leave_room_asks_with_the_web_uis_wording_and_sends_nothing() {
    let mut rt = details_open("town-square");
    press(&mut rt, "details-leave");
    assert!(details(&rt).leaving);
    assert!(shows(
        &rt,
        "Are you sure you want to leave this room? This action cannot be undone."
    ));
    // The signing key going with the room is said.
    assert!(shows(&rt, "signing key"));
    assert!(rt.find("details-leave-confirm").is_some());
    assert!(rt.find("details-leave-cancel").is_some());
    // The save controls are out of the way while asking.
    assert!(rt.find("details-leave").is_none());
    assert!(rt.state.chat.outgoing.is_empty());
}

#[test]
fn the_owner_is_warned_that_leaving_deletes_the_room_for_them() {
    let mut rt = details_open(OWNED);
    press(&mut rt, "details-leave");
    assert!(shows(
        &rt,
        "Warning: You are the owner of this room. Leaving will permanently delete it for you."
    ));
    assert!(shows(
        &rt,
        "Other members might retain access if they have the contract key, but coordination will be lost."
    ));
    assert!(shows(&rt, "signing key"));
}

#[test]
fn cancelling_leave_changes_nothing() {
    let mut rt = details_open("town-square");
    let before = rt.state.chat.rooms().len();
    press(&mut rt, "details-leave");
    press(&mut rt, "details-leave-cancel");
    assert!(!details(&rt).leaving);
    assert!(rt.find("details-leave").is_some());
    assert!(rt.find("details-leave-confirm").is_none());
    assert!(rt.state.chat.outgoing.is_empty());
    assert_eq!(rt.state.chat.rooms().len(), before);
    // Escape out of the question closes the dialog, and the next time it asks again.
    press(&mut rt, "details-leave");
    key(&mut rt, Key::Escape);
    assert!(rt.state.chat.details.is_none());
    assert!(rt.state.chat.outgoing.is_empty());
    press(&mut rt, "room-title");
    assert!(!details(&rt).leaving);
}

#[test]
fn confirming_leave_sends_it_closes_the_dialogs_and_the_next_room_opens_when_the_list_drops_it() {
    for room in ["town-square", OWNED] {
        let mut rt = details_open(room);
        // Unsent text in the room goes with it.
        rt.state.chat.composer.replace_text("half a thought");
        redraw_now(&mut rt);
        press(&mut rt, "details-leave");
        assert!(details(&rt).leaving, "{room}: asking");
        press(&mut rt, "details-leave-confirm");
        assert_eq!(
            std::mem::take(&mut rt.state.chat.outgoing),
            vec![RoomCommand {
                room: room.to_owned(),
                action: RoomAction::LeaveRoom
            }]
        );
        assert!(rt.state.chat.details.is_none());
        assert!(rt.find("room-details-dialog").is_none());
        assert!(rt.state.chat.composer.text.is_empty());
        // The node side no longer lists it: another room opens, and it is not this one.
        let rest: Vec<super::Room> = rt
            .state
            .chat
            .rooms()
            .iter()
            .filter(|r| r.key != room)
            .cloned()
            .collect();
        rt.state
            .chat
            .show_node_rooms(rest, None, LinkStatus::Live, 29_000_000);
        redraw_now(&mut rt);
        let now = rt.state.chat.room().expect("another room is open");
        assert_ne!(now.key, room);
        assert!(rt.state.chat.rooms().iter().all(|r| r.key != room));
        // Its half-written text did not follow to the next room.
        assert!(rt.state.chat.composer.text.is_empty());
    }
}

#[test]
fn an_owner_whose_details_are_blocked_is_still_warned_as_the_owner() {
    let mut s = from_node(OWNED);
    s.chat.edit_rooms(|rooms| {
        if let Some(r) = rooms.iter_mut().find(|r| r.key == OWNED) {
            r.details.editable = super::model::Editable::Blocked("no secret yet".into());
        }
    });
    let mut rt = render(s, WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-leave");
    assert!(shows(&rt, "You are the owner of this room"));
    assert!(shows(&rt, "owner cannot get ownership back"));
}

#[test]
fn confirming_leave_twice_asks_the_node_once() {
    let mut rt = details_open("town-square");
    press(&mut rt, "details-leave");
    press(&mut rt, "details-leave-confirm");
    // The dialog is closed: a second confirm has nothing to confirm.
    rt.state.chat.confirm_leave();
    assert_eq!(rt.state.chat.outgoing.len(), 1);
}

#[test]
fn leaving_an_example_room_just_removes_it() {
    let mut s = connected();
    s.chat.select("town-square");
    s.chat.open_details();
    s.chat.ask_leave();
    s.chat.confirm_leave();
    assert!(s.chat.outgoing.is_empty(), "nothing goes to a node");
    assert!(s.chat.rooms().iter().all(|r| r.key != "town-square"));
    assert!(s.chat.room().is_some());
}

/// The room answers what banning `uid` does to its other bans.
fn answer_preview(rt: &mut Runtime<RiverApp>, uid: &str, p: super::model::BanPreview) {
    rt.state.chat.edit_rooms(|r| {
        r[0].ban_preview.insert(uid.to_owned(), p);
    });
    redraw(rt);
}

#[test]
fn ban_is_offered_where_the_room_offers_it_asks_first_and_sends_one_command() {
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    assert!(rt.find("member-ban").is_some());
    assert!(!dimmed(&rt, "member-ban"));
    assert_ne!(
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("member-ban"))
            .unwrap()
            .help
            .as_deref(),
        Some(super::view::NOT_YET)
    );
    press(&mut rt, "member-ban");
    // The web UI's words, and nothing has been sent.
    assert!(shows(&rt, "Confirm ban"));
    assert!(shows(&rt, "Are you sure you want to ban Jonas"));
    assert!(shows(&rt, "This action cannot be undone."));
    // Asking asks the room what the ban does; nothing is banned, and Confirm waits for the answer.
    let jonas = uid_of(&rt, "Jonas");
    assert_eq!(
        sent_all(&mut rt),
        [Action::PreviewBan {
            target: jonas.clone()
        }]
    );
    assert!(dimmed(&rt, "member-ban-confirm-yes"));
    press(&mut rt, "member-ban-confirm-yes");
    assert!(sent(&mut rt).is_empty(), "not before the room has answered");
    answer_preview(&mut rt, &jonas, super::model::BanPreview::default());
    assert!(!dimmed(&rt, "member-ban-confirm-yes"));
    // Cancel backs out.
    press(&mut rt, "member-ban-cancel");
    assert!(rt.find("member-ban-confirm").is_none());
    assert!(sent(&mut rt).is_empty());
    press(&mut rt, "member-ban");
    sent(&mut rt);
    answer_preview(&mut rt, &jonas, super::model::BanPreview::default());
    press(&mut rt, "member-ban-confirm-yes");
    assert_eq!(sent(&mut rt), [Action::Ban { target: jonas }]);
    // The dialog closes, as the web UI's does.
    assert!(rt.state.chat.member_modal.is_none());
    assert!(rt.state.chat.ban_confirm.is_none());
}

#[test]
fn a_private_room_ban_says_the_secret_changes() {
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    rt.state.chat.edit_rooms(|r| r[0].private = true);
    redraw(&mut rt);
    press(&mut rt, "member-ban");
    assert!(shows(&rt, "also changes the room's secret"));
}

#[test]
fn a_ban_that_is_withheld_says_why_and_offers_no_button() {
    let rt = ban_offered(super::model::BanOffer::Withheld("Not from here.".into()));
    assert!(rt.find("member-ban").is_none());
    assert!(shows(&rt, "Not from here."));
}

#[test]
fn no_offer_means_no_button_and_nothing_said() {
    let mut rt = as_owner(|_| {});
    dialog_of(&mut rt, "Jonas");
    assert!(rt.find("member-ban").is_none());
    assert!(rt.find("member-ban-withheld").is_none());
}

#[test]
fn a_ban_confirmation_does_not_outlive_its_dialog_or_its_offer() {
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    assert!(rt.state.chat.ban_confirm.is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.state.chat.ban_confirm.is_none());
    dialog_of(&mut rt, "Jonas");
    assert!(rt.find("member-ban-confirm").is_none());
    // The room stopped offering it (the member left, or authority changed): nothing is sent.
    press(&mut rt, "member-ban");
    sent(&mut rt);
    rt.state.chat.edit_rooms(|r| r[0].ban_offers.clear());
    rt.state.chat.confirm_ban();
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn the_confirmation_says_how_many_invitees_go_with_the_member() {
    let mut rt = as_owner(|_| {});
    let jonas = uid_of(&rt, "Jonas");
    rt.state.chat.edit_rooms(|r| {
        r[0].ban_offers
            .insert(jonas.clone(), super::model::BanOffer::Allowed);
        let jid = r[0].member_by_uid(&jonas).unwrap().id;
        for m in &mut r[0].members {
            m.invited_by = None;
        }
        let other = r[0]
            .members
            .iter()
            .position(|m| m.id != jid && m.id != r[0].me)
            .unwrap();
        r[0].members[other].invited_by = Some(jid);
    });
    dialog_of(&mut rt, "Jonas");
    press(&mut rt, "member-ban");
    assert!(shows(&rt, "also removes 1 member they invited"));
}

#[test]
fn the_owner_of_a_private_room_can_rotate_its_secret_and_nobody_else() {
    // Sam owns Design Crew (private).
    let mut rt = render(from_node(PRIVATE_ROOM), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("details-rotate").is_some());
    assert!(!dimmed(&rt, "details-rotate"));
    press(&mut rt, "details-rotate");
    assert_eq!(sent(&mut rt), [Action::RotateSecret]);
    // One at a time: with one on its way the button does nothing more.
    rt.state.chat.edit_rooms(|r| {
        for room in r.iter_mut().filter(|r| r.key == PRIVATE_ROOM) {
            room.details.rotation = Some(super::model::Pending {
                entry: 1,
                failed: None,
                retry: false,
            });
        }
    });
    press(&mut rt, "details-secret");
    assert!(dimmed(&rt, "details-rotate"));
    press(&mut rt, "details-rotate");
    assert!(sent(&mut rt).is_empty());
    assert!(shows(&rt, "Rotating the secret"));
    // Failed: why, Retry and Discard.
    rt.state.chat.edit_rooms(|r| {
        for room in r.iter_mut().filter(|r| r.key == PRIVATE_ROOM) {
            room.details.rotation = Some(super::model::Pending {
                entry: 7,
                failed: Some("Not saved. Freenet refused it: no".into()),
                retry: true,
            });
        }
    });
    press(&mut rt, "details-secret");
    assert!(shows(&rt, "Not saved. Freenet refused it: no"));
    press(&mut rt, "rotation-retry");
    press(&mut rt, "rotation-discard");
    assert_eq!(
        sent(&mut rt),
        [Action::Retry { entry: 7 }, Action::Discard { entry: 7 }]
    );
}

#[test]
fn rotate_is_absent_for_members_and_public_rooms_and_dimmed_without_the_key() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("details-rotate").is_none());
    let mut rt = node_rooms(|rooms| {
        for r in rooms.iter_mut().filter(|r| r.key == PRIVATE_ROOM) {
            r.details.rotate = super::model::RotateOffer::No;
        }
    });
    rt.update(|s, _| s.chat.select(PRIVATE_ROOM));
    settle(&mut rt);
    press(&mut rt, "room-title");
    assert!(rt.find("details-rotate").is_none());
    let mut rt = node_rooms(|rooms| {
        for r in rooms.iter_mut().filter(|r| r.key == PRIVATE_ROOM) {
            r.details.rotate = super::model::RotateOffer::Blocked("no key".into());
        }
    });
    rt.update(|s, _| s.chat.select(PRIVATE_ROOM));
    settle(&mut rt);
    press(&mut rt, "room-title");
    assert!(dimmed(&rt, "details-rotate"));
    press(&mut rt, "details-rotate");
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn the_confirmation_says_whose_ban_the_room_would_lift_and_refuses_one_it_would_drop() {
    let mut rt = as_owner(|_| {});
    let jonas = uid_of(&rt, "Jonas");
    rt.state.chat.edit_rooms(|r| {
        r[0].ban_offers
            .insert(jonas.clone(), super::model::BanOffer::Allowed);
        r[0].details.limits.max_user_bans = 3;
    });
    dialog_of(&mut rt, "Jonas");
    press(&mut rt, "member-ban");
    assert!(shows(&rt, "Checking what this ban does"));
    answer_preview(
        &mut rt,
        &jonas,
        super::model::BanPreview {
            lifts: vec!["Maya".into()],
            refused: false,
        },
    );
    assert!(shows(
        &rt,
        "This will lift the ban on Maya because the room keeps at most 3 bans."
    ));
    // The ban is still allowed.
    sent(&mut rt);
    press(&mut rt, "member-ban-confirm-yes");
    assert_eq!(sent(&mut rt).len(), 1);
    // One the room would not keep is said and cannot be confirmed.
    dialog_of(&mut rt, "Jonas");
    rt.state.chat.edit_rooms(|r| {
        r[0].ban_offers
            .insert(jonas.clone(), super::model::BanOffer::Allowed);
    });
    press(&mut rt, "member-ban");
    sent(&mut rt);
    answer_preview(
        &mut rt,
        &jonas,
        super::model::BanPreview {
            lifts: Vec::new(),
            refused: true,
        },
    );
    assert!(shows(&rt, "it would not keep this ban"));
    assert!(dimmed(&rt, "member-ban-confirm-yes"));
    press(&mut rt, "member-ban-confirm-yes");
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn a_preview_that_changes_before_confirming_cannot_be_confirmed_by_a_double_press() {
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    let jonas = uid_of(&rt, "Jonas");
    press(&mut rt, "member-ban");
    sent(&mut rt);
    answer_preview(&mut rt, &jonas, super::model::BanPreview::default());
    // The room's bans change: now this ban would lift someone's.
    answer_preview(
        &mut rt,
        &jonas,
        super::model::BanPreview {
            lifts: vec!["Maya".into()],
            refused: false,
        },
    );
    assert!(shows(&rt, "This changed while you were looking"));
    assert!(shows(&rt, "lift the ban on Maya"));
    let since = rt.state.chat.ban_changed.expect("flagged");
    // A double click, or a held key, within the reading time sends nothing.
    for ms in [0, 30, 120, 399] {
        rt.state
            .chat
            .confirm_ban_at(since + std::time::Duration::from_millis(ms));
    }
    assert!(sent(&mut rt).is_empty(), "shown again, not sent");
    assert!(rt.state.chat.ban_confirm.is_some());
    // A press after the new text has been on screen long enough confirms it.
    rt.state
        .chat
        .confirm_ban_at(since + std::time::Duration::from_millis(450));
    assert_eq!(sent(&mut rt), [Action::Ban { target: jonas }]);
}

#[test]
fn closing_a_ban_confirmation_tells_the_room_to_stop_working_out_its_effect() {
    // Cancel.
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    sent_all(&mut rt);
    press(&mut rt, "member-ban-cancel");
    assert_eq!(
        sent_all(&mut rt),
        [Action::PreviewBan {
            target: String::new()
        }]
    );
    // Closing the dialog, switching room, and leaving each do the same.
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    sent_all(&mut rt);
    rt.state.chat.close_member();
    assert!(
        sent_all(&mut rt)
            .iter()
            .any(|a| matches!(a, Action::PreviewBan { target } if target.is_empty()))
    );
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    sent_all(&mut rt);
    rt.update(|s, _| s.chat.select(PRIVATE_ROOM));
    assert!(
        sent_all(&mut rt)
            .iter()
            .any(|a| matches!(a, Action::PreviewBan { target } if target.is_empty()))
    );
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    sent_all(&mut rt);
    rt.state.chat.set_rooms(Vec::new());
    assert!(
        sent_all(&mut rt)
            .iter()
            .any(|a| matches!(a, Action::PreviewBan { target } if target.is_empty()))
    );
}

#[test]
fn a_ban_confirmation_is_cleared_whenever_the_dialog_goes() {
    // Changing room, opening the details, and the room losing the member each close the
    // dialog; none may leave a confirmation to come back with the next dialog.
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    assert!(rt.state.chat.ban_confirm.is_some());
    rt.state.chat.open_details();
    assert!(rt.state.chat.member_modal.is_none());
    assert!(rt.state.chat.ban_confirm.is_none());

    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    rt.update(|s, _| s.chat.select(PRIVATE_ROOM));
    assert!(rt.state.chat.ban_confirm.is_none());

    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    let jonas = uid_of(&rt, "Jonas");
    rt.state
        .chat
        .edit_rooms(|r| r[0].members.retain(|m| m.uid != jonas));
    assert!(rt.state.chat.member_modal.is_none());
    assert!(rt.state.chat.ban_confirm.is_none());

    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    rt.state.chat.set_rooms(Vec::new());
    assert!(rt.state.chat.ban_confirm.is_none());
}

#[test]
fn rotate_sits_beside_leave_and_does_nothing_while_leaving_is_being_confirmed() {
    let mut rt = render(from_node(PRIVATE_ROOM), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("details-rotate").is_some());
    assert!(rt.find("details-leave").is_some());
    press(&mut rt, "details-leave");
    assert!(dimmed(&rt, "details-rotate"));
    press(&mut rt, "details-rotate");
    assert!(sent(&mut rt).is_empty());
    rt.state.chat.rotate_secret();
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn a_ban_dialog_open_when_the_room_is_left_goes_with_it() {
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    press(&mut rt, "member-ban");
    sent(&mut rt);
    assert!(rt.state.chat.ban_confirm.is_some());
    // The list no longer has the room (left, here or in another window).
    let key = rt.state.chat.room().unwrap().key.clone();
    rt.state
        .chat
        .edit_rooms(|r| r.retain(|room| room.key != key));
    assert!(rt.state.chat.member_modal.is_none());
    assert!(rt.state.chat.ban_confirm.is_none());
    rt.state.chat.confirm_ban();
    assert!(sent(&mut rt).is_empty());
}

/// Probe: the composer is a Rune editor, so an input method's events reach it. A pre-edit
/// (the underlined text before it is chosen) is not in the text; the commit is. This is the
/// layer River controls; whether the operating system's input method (ibus, fcitx, the macOS
/// and Windows ones) sends these events to a Rune window is Rune's winit layer, which needs
/// a real input method to test.
#[test]
fn an_input_method_can_compose_into_the_composer() {
    let mut rt = render(connected(), WINDOW_SIZE);
    press(&mut rt, "composer-field");
    rt.ime(rune::Ime::Enabled);
    rt.ime(rune::Ime::Preedit("かん".into(), Some((0, 6)), Vec::new()));
    assert_eq!(
        rt.state.chat.composer.text, "",
        "a pre-edit is not yet text"
    );
    rt.ime(rune::Ime::Preedit(String::new(), None, Vec::new()));
    rt.ime(rune::Ime::Commit("漢字".into()));
    rt.frame(0.3);
    assert_eq!(rt.state.chat.composer.text, "漢字");
    // A dead key (é from ' then e) arrives as a commit too.
    rt.ime(rune::Ime::Commit("é".into()));
    rt.frame(0.4);
    assert_eq!(rt.state.chat.composer.text, "漢字é");
}

// Notification actions ------------------------------------------------------------------------

/// Rooms where the second one has a long history, so its oldest message starts far above the
/// newest.
fn with_long_history(rooms: &mut [super::Room]) {
    let base = rooms[1].messages.clone();
    let mut long = Vec::new();
    for i in 0..40 {
        for m in &base {
            let mut m = m.clone();
            m.key = format!("{}-{i}", m.key);
            long.push(m);
        }
    }
    rooms[1].messages = long;
}

fn room_keys(rt: &Runtime<RiverApp>) -> Vec<String> {
    rt.state
        .chat
        .rooms()
        .iter()
        .map(|r| r.key.clone())
        .collect()
}

#[test]
fn a_click_on_a_notification_opens_its_room_and_shows_the_message_in_one_update() {
    let mut rt = node_rooms(|r| with_long_history(r));
    let keys = room_keys(&rt);
    let (a, b) = (keys[0].clone(), keys[1].clone());
    assert_eq!(rt.state.chat.room().unwrap().key, a);
    let oldest = rt.state.chat.rooms()[1].messages[0].key.clone();
    let el = format!("msg-{oldest}");
    // Control: opening room B alone leaves its oldest message off screen, so the check below
    // tells a reveal from a room that is short.
    let plain = b.clone();
    rt.update(move |s, _| {
        s.open_room(&plain);
    });
    settle(&mut rt);
    assert!(!visible(&rt, &el), "room too short for the test");
    // From room A, in ONE update, as the notification's click does.
    let back = a.clone();
    rt.update(move |s, _| {
        s.open_room(&back);
    });
    settle(&mut rt);
    let (room, message) = (b.clone(), oldest.clone());
    rt.update(move |s, _| {
        assert!(s.open_message(&room, &message));
    });
    assert!(rt.state.chat.pending_reveal().is_some());
    // What the per-frame sync does (the test runtime has no poll hook of its own).
    for _ in 0..10 {
        let mut again = false;
        rt.update(|s, tx| again = s.chat.apply_reveal(tx));
        settle(&mut rt);
        if !again {
            break;
        }
    }
    assert_eq!(rt.state.chat.room().unwrap().key, b);
    assert!(visible(&rt, &el), "the message is brought into view");
}

#[test]
fn a_click_on_a_room_that_was_left_or_a_message_that_is_gone() {
    let mut rt = node_rooms(|_| {});
    let b = room_keys(&rt)[1].clone();
    let open = rt.state.chat.room().unwrap().key.clone();
    assert!(!rt.state.open_message("no-such-room", "m"), "room gone");
    assert_eq!(
        rt.state.chat.room().unwrap().key,
        open,
        "nothing else opens"
    );
    assert!(rt.state.open_message(&b, "no-such-message"));
    assert_eq!(rt.state.chat.room().unwrap().key, b);
    assert!(rt.state.chat.pending_reveal().is_none());
}

#[test]
fn a_reply_from_a_notification_sends_what_the_composer_would_and_leaves_the_screen_alone() {
    let mut rt = node_rooms(|_| {});
    let keys = room_keys(&rt);
    rt.state.chat.composer.replace_text("half typed");
    let result = rt
        .state
        .reply_from_notification(&keys[1], "  on my way\u{202e}  ");
    assert_eq!(result, Ok(()));
    assert_eq!(
        std::mem::take(&mut rt.state.chat.outgoing),
        [Command {
            room: keys[1].clone(),
            action: Action::Send {
                text: "on my way".into(),
                reply_to: None
            }
        }]
    );
    assert_eq!(
        rt.state.chat.room().unwrap().key,
        keys[0],
        "the open room stays"
    );
    assert_eq!(rt.state.chat.composer.text, "half typed");
    assert!(rt.state.chat.reply_notices(&keys[1]).is_empty());
}

#[test]
fn a_refused_reply_is_kept_as_that_rooms_draft_and_touches_nothing_else() {
    use super::ReplyRefusal;
    let reason = "You have been banned from sending messages in this room.";
    let mut rt = node_rooms(|rooms| {
        rooms[1].details.limits.max_message_size = 40;
        rooms[2].send_block = Some(reason.into());
    });
    let keys = room_keys(&rt);
    let open = rt.state.chat.room().unwrap().key.clone();
    rt.state.chat.composer.replace_text("typing here");
    let state = &mut rt.state;
    assert_eq!(
        state.reply_from_notification(&keys[1], " \n "),
        Err(ReplyRefusal::Empty)
    );
    assert!(
        state.chat.reply_notices(&keys[1]).is_empty(),
        "blank text needs no word"
    );
    // A room that was left: nothing to keep it in, and the line says so (in any room).
    assert_eq!(
        state.reply_from_notification("nope", "hi"),
        Err(ReplyRefusal::NoRoom)
    );
    assert!(
        state.chat.reply_notices(&open)[0]
            .1
            .contains("could not be kept")
    );
    // A blocked room with a draft: the text follows it, in the stored draft.
    state
        .chat
        .drafts
        .insert(keys[2].clone(), rune::TextEdit::new("earlier"));
    assert_eq!(
        state.reply_from_notification(&keys[2], "hi"),
        Err(ReplyRefusal::Blocked)
    );
    assert_eq!(state.chat.drafts[&keys[2]].text, "earlier\nhi");
    // Too long for another room: kept in its draft; the first room's line is still there.
    let long = "x".repeat(200);
    assert_eq!(
        state.reply_from_notification(&keys[1], &long),
        Err(ReplyRefusal::TooLong)
    );
    assert_eq!(state.chat.drafts[&keys[1]].text, long);
    assert!(
        state.chat.reply_notices(&keys[2])[0]
            .1
            .contains("cannot send")
    );
    assert!(state.chat.reply_notices(&keys[1])[0].1.contains("too long"));
    assert!(
        state.chat.reply_notices(&keys[1])[0]
            .1
            .contains(&state.chat.rooms()[1].name)
    );
    // Nothing else moved: same open room, same composer, nothing sent.
    assert_eq!(state.chat.room().unwrap().key, open);
    assert_eq!(state.chat.composer.text, "typing here");
    assert!(state.chat.outgoing.is_empty());
    // A reply that works in one room does not clear another room's line.
    assert_eq!(state.reply_from_notification(&keys[0], "ok"), Ok(()));
    assert!(!state.chat.reply_notices(&keys[1]).is_empty());
    state.chat.dismiss_reply_notice(&keys[1]);
    assert!(
        state
            .chat
            .reply_notices(&keys[1])
            .iter()
            .all(|(k, _)| *k != keys[1])
    );
    // The draft is there when the room is opened.
    state.open_room(&keys[1]);
    assert_eq!(state.chat.composer.text, long);
}

#[test]
fn a_refused_reply_to_the_open_room_survives_leaving_it_and_never_joins_a_reply_in_progress() {
    let mut rt = node_rooms(|rooms| rooms[0].details.limits.max_message_size = 40);
    let keys = room_keys(&rt);
    let target = message_of(&rt, false);
    rt.state.chat.start_reply(&target);
    rt.state.chat.composer.replace_text("mine");
    assert!(
        rt.state
            .reply_from_notification(&keys[0], &"y".repeat(100))
            .is_err()
    );
    let said = rt.state.chat.reply_notices(&keys[0])[0].1.to_owned();
    assert!(said.contains("leave this room and come back"), "{said}");
    // The reply in progress and its text are untouched.
    assert!(matches!(rt.state.chat.mode, super::Mode::Reply(_)));
    assert_eq!(rt.state.chat.composer.text, "mine");
    // Leaving the room keeps both: what was typed, then the refused text.
    rt.state.open_room(&keys[1]);
    assert_eq!(
        rt.state.chat.drafts[&keys[0]].text,
        format!("mine\n{}", "y".repeat(100))
    );
}

#[test]
fn a_draft_is_never_grown_past_its_cap() {
    let mut rt = node_rooms(|rooms| rooms[1].details.limits.max_message_size = 40);
    let keys = room_keys(&rt);
    let big = "z".repeat(super::quick_reply::MAX_DRAFT_CHARS - 10);
    rt.state
        .chat
        .drafts
        .insert(keys[1].clone(), rune::TextEdit::new(big.clone()));
    assert!(
        rt.state
            .reply_from_notification(&keys[1], &"x".repeat(100))
            .is_err()
    );
    assert_eq!(rt.state.chat.drafts[&keys[1]].text, big, "not grown");
    assert!(
        rt.state.chat.reply_notices(&keys[1])[0]
            .1
            .contains("draft is full")
    );
}

#[test]
fn a_click_when_the_window_is_not_in_front_waits_a_frame_even_for_the_open_room() {
    let mut rt = node_rooms(|r| with_long_history(r));
    let b = room_keys(&rt)[1].clone();
    let oldest = rt.state.chat.rooms()[1].messages[0].key.clone();
    rt.state.open_room(&b);
    settle(&mut rt);
    // In front: as the overview does, the scroll goes out on the first apply.
    rt.state.focus_changed(true);
    assert!(rt.state.open_message(&b, &oldest));
    let mut again = true;
    rt.update(|s, tx| again = s.chat.apply_reveal(tx));
    assert!(!again, "focused: no wait");
    // Not in front (hidden, minimised, another window): it waits one frame first.
    rt.state.focus_changed(false);
    assert!(rt.state.open_message(&b, &oldest));
    rt.update(|s, tx| again = s.chat.apply_reveal(tx));
    assert!(again, "unfocused: waits");
    rt.update(|s, tx| again = s.chat.apply_reveal(tx));
    assert!(!again);
}

#[test]
fn an_example_room_takes_no_reply_from_a_notification() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let key = rt.state.chat.room().unwrap().key.clone();
    assert_eq!(
        rt.state.reply_from_notification(&key, "hi"),
        Err(super::ReplyRefusal::NoRoom)
    );
    assert!(rt.state.chat.outgoing.is_empty());
}

#[test]
fn mark_as_read_reads_only_up_to_the_notifications_message() {
    let mut rt = node_rooms(|rooms| rooms[1].unread = 0);
    let b = room_keys(&rt)[1].clone();
    let me = rt.state.chat.rooms()[1].me;
    let theirs: Vec<(usize, String)> = rt.state.chat.rooms()[1]
        .messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.author != me)
        .map(|(i, m)| (i, m.key.clone()))
        .collect();
    assert!(
        theirs.len() >= 3,
        "the example room has enough to tell apart"
    );
    // The notification showed the first of their messages; the rest arrived after it.
    let (shown_at, shown) = theirs[0].clone();
    let newer = rt.state.chat.rooms()[1].messages[shown_at + 1..]
        .iter()
        .filter(|m| m.author != me)
        .count();
    rt.state.chat.edit_rooms(|r| r[1].unread = newer + 1);
    rt.state.mark_read_through(&b, &shown);
    assert_eq!(
        rt.state.chat.rooms()[1].unread,
        newer,
        "what came after stays unread"
    );
    // The mark moved, and survives the node's next update of the rooms.
    assert!(rt.state.chat.read.contains_key(&b));
    let rooms = rt.state.chat.rooms().to_vec();
    rt.state
        .chat
        .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_000);
    assert_eq!(rt.state.chat.rooms()[1].unread, newer);
    // A stale click on an older message never moves it back.
    let before = rt.state.chat.read[&b];
    let older = rt.state.chat.rooms()[1].messages[0].key.clone();
    rt.state.mark_read_through(&b, &older);
    assert_eq!(rt.state.chat.read[&b], before);
    assert_eq!(rt.state.chat.rooms()[1].unread, newer);
    // A message that is gone marks nothing.
    rt.state.mark_read_through(&b, "gone");
    assert_eq!(rt.state.chat.rooms()[1].unread, newer);
}

#[test]
fn reply_opens_the_room_with_the_composer_ready() {
    let mut rt = node_rooms(|_| {});
    let other = room_keys(&rt)[1].clone();
    rt.state.open_room_to_reply(&other);
    assert_eq!(rt.state.chat.room().unwrap().key, other);
    assert!(rt.state.chat.composer.focused);
}

#[test]
fn the_connection_dot_is_reachable_with_tab_and_enter() {
    let mut s = connected();
    s.chat.source = super::Source::Node(super::LinkStatus::Live);
    let mut rt = render(s, WINDOW_SIZE);
    assert!(!rt.state.chat.status.open);
    let mut reached = false;
    for _ in 0..80 {
        key(&mut rt, Key::Tab);
        if rt
            .elements()
            .into_iter()
            .any(|e| e.focused && e.path.contains("connection-pill"))
        {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab never reached the connection dot");
    key(&mut rt, Key::Enter);
    assert!(rt.state.chat.status.open, "Enter opens the node status");
    assert!(rt.find("node-status-dialog").is_some());
}

#[test]
fn node_status_stacks_with_the_overview_and_escape_leaves_both_alone() {
    let mut chat = super::Chat::new(
        super::Source::Node(super::LinkStatus::Live),
        Vec::new(),
        0,
        0,
        0,
    );
    chat.overview = true;
    chat.status.open();
    // A dialog is open: the window-level Escape does nothing, the dialog takes its own.
    assert!(!chat.escape());
    assert!(chat.overview);
    // The switcher must not open over it.
    assert!(chat.other_dialog_open());
    chat.close_node_status();
    assert!(chat.overview, "closing the status leaves the overview");
}

// The shared dialog scaffold -------------------------------------------------------------------

/// The dialogs built on the scaffold, as a scene opens them: the scene, the dialog's key, the
/// dismiss button (Cancel, Back or Close) and the primary or danger button when it has one.
const KIT_DIALOGS: &[(&str, &str, &str, Option<&str>)] = &[
    (
        "chat-join-invite",
        "join-room",
        "form-cancel",
        Some("form-submit"),
    ),
    (
        "chat-export-id",
        "export-identity",
        "export-close",
        Some("export-copy"),
    ),
    (
        "chat-import-id",
        "import-identity",
        "form-cancel",
        Some("form-submit"),
    ),
    (
        "chat-import-id-replace",
        "import-identity",
        "import-identity-replace-cancel",
        Some("import-identity-replace-confirm"),
    ),
    (
        "chat-node-status",
        "node-status",
        "ns-close",
        Some("ns-copy"),
    ),
    (
        "chat-node-change",
        "node",
        "node-cancel",
        Some("node-connect"),
    ),
    (
        "chat-node-change-confirm-remote",
        "node",
        "node-back",
        Some("node-confirm"),
    ),
    ("chat-shortcuts", "shortcuts", "shortcuts-close", None),
    (
        "chat-dm-purge-confirm",
        "dm-purge",
        "dm-purge-cancel",
        Some("dm-purge-confirm"),
    ),
    (
        "chat-dm-invite-picker",
        "dm-invite-picker",
        "dm-invite-cancel",
        Some("dm-invite-send"),
    ),
    (
        "chat-ban-confirm",
        "member-info",
        "member-ban-cancel",
        Some("member-ban-confirm-yes"),
    ),
    (
        "chat-deputize-confirm",
        "member-info",
        "member-deputy-cancel",
        Some("member-deputy-confirm"),
    ),
    (
        "chat-room-leave-member",
        "room-details",
        "details-leave-cancel",
        Some("details-leave-confirm"),
    ),
    (
        "chat-room-details-owner",
        "room-details",
        "details-cancel",
        Some("details-save"),
    ),
];

/// Dialogs with nothing to press: only the X and Escape close them.
const KIT_DIALOGS_NO_FOOTER: &[(&str, &str)] = &[
    ("chat-notification-modes", "notify"),
    ("chat-switcher", "switcher"),
    ("chat-settings", "settings"),
];

fn scene_runtime(scene: &str) -> Runtime<RiverApp> {
    let (_, apply) = SCENES
        .iter()
        .find(|(name, _)| *name == scene)
        .unwrap_or_else(|| panic!("no scene {scene}"));
    let mut state = RiverApp::detached();
    apply(&mut state);
    render(state, scene_size(scene))
}

/// Rune bounds a dialog by the window (less a 16 pt margin). A room-details footer that grows
/// (the owner's leave warning, the warning before lowering a limit) takes its height from the
/// scrolling fields, so the buttons stay inside the window instead of being cut off at its
/// bottom edge.
#[test]
fn the_room_details_buttons_stay_inside_the_window_when_the_footer_grows() {
    for (scene, keys) in [
        (
            "chat-room-leave-owner",
            ["details-leave-cancel", "details-leave-confirm"],
        ),
        (
            "chat-room-leave-member",
            ["details-leave-cancel", "details-leave-confirm"],
        ),
        (
            "chat-room-details-confirm",
            ["details-back", "details-confirm-save"],
        ),
        (
            "chat-room-details-editing",
            ["details-cancel", "details-save"],
        ),
    ] {
        // The scene window, the narrow layout and a short one.
        for size in [scene_size(scene), NARROW_SCENE_SIZE, (1280.0, 600.0)] {
            let (_, apply) = SCENES
                .iter()
                .find(|(name, _)| *name == scene)
                .expect("scene");
            let mut state = RiverApp::detached();
            apply(&mut state);
            let rt = render(state, size);
            let win_h = size.1;
            for key in keys {
                let [_, y, _, h] = rect_of(&rt, key);
                assert!(
                    y >= 0.0 && y + h <= win_h,
                    "{scene} at {size:?}: {key} spans {y}..{}",
                    y + h
                );
            }
        }
    }
}

/// The window sizes every dialog must fit: the scene window, the narrow layout and the app's
/// minimum size (`min_size` in `lib.rs`).
const DIALOG_FIT_SIZES: [(f32, f32); 3] = [WINDOW_SIZE, NARROW_SCENE_SIZE, (640.0, 480.0)];

fn button_spans_outside(
    rt: &Runtime<RiverApp>,
    what: &str,
    size: (f32, f32),
    keys: &[&str],
    bad: &mut Vec<String>,
) {
    for key in keys {
        let [_, y, _, h] = rect_of(rt, key);
        if !(y >= 0.0 && y + h <= size.1) {
            bad.push(format!("{what} at {size:?}: {key} spans {y}..{}", y + h));
        }
    }
}

/// The footer buttons of the dialogs whose scenes are listed in `FIT_SCENE_PREFIXES`.
const FIT_BUTTON_KEYS: &[&str] = &[
    "ns-close",
    "ns-copy",
    "node-cancel",
    "node-back",
    "node-connect",
    "node-confirm",
    "member-ban-cancel",
    "member-ban-confirm-yes",
    "member-deputy-cancel",
    "member-deputy-confirm",
    "dm-purge-cancel",
    "dm-purge-confirm",
    "dm-invite-cancel",
    "dm-invite-send",
    "discover-close",
    "message-history-close",
];

/// Scenes (by name prefix) showing dialogs that hold variable-length content.
const FIT_SCENE_PREFIXES: &[&str] = &[
    "chat-node-status",
    "chat-node-change",
    "chat-dm-purge",
    "chat-dm-invite-picker",
    "chat-ban",
    "chat-deputy",
    "chat-revoke-deputy",
    "chat-member-modal",
    "chat-discover",
    "chat-history",
    "not-installed-node",
];

/// Rune bounds a dialog by the window, so a dialog whose variable-length part is not in a
/// shrinking scroll view loses its footer buttons off the bottom. Every scaffold dialog's
/// buttons stay inside the window at the three sizes.
#[test]
fn every_scaffold_dialog_keeps_its_buttons_inside_the_window() {
    let mut bad = Vec::new();
    let mut checked = 0;
    let scenes = SCENES
        .iter()
        .filter(|(name, _)| FIT_SCENE_PREFIXES.iter().any(|p| name.starts_with(p)));
    for (scene, apply) in scenes {
        for size in DIALOG_FIT_SIZES {
            let mut state = RiverApp::detached();
            apply(&mut state);
            let rt = render(state, size);
            let present: Vec<&str> = FIT_BUTTON_KEYS
                .iter()
                .copied()
                .filter(|k| {
                    rt.elements()
                        .iter()
                        .any(|e| e.key.as_deref() == Some(k) && !e.exiting)
                })
                .collect();
            checked += present.len();
            button_spans_outside(&rt, scene, size, &present, &mut bad);
        }
    }
    assert!(checked > 100, "only {checked} buttons found");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The invite picker lists one row per candidate room; with 20 of them the note field and the
/// buttons must still be inside the window.
#[test]
fn the_dm_picker_with_many_rooms_keeps_its_buttons_inside_the_window() {
    let mut bad = Vec::new();
    for size in DIALOG_FIT_SIZES {
        let (_, apply) = SCENES
            .iter()
            .find(|(name, _)| *name == "chat-dm-invite-picker")
            .expect("scene");
        let mut state = RiverApp::detached();
        apply(&mut state);
        state.chat.edit_rooms(|rooms| {
            let template = rooms[0].clone();
            for i in 0..20 {
                let mut r = template.clone();
                r.key = format!("extra-room-{i}");
                r.name = format!("Extra room number {i}");
                rooms.push(r);
            }
        });
        let rt = render(state, size);
        button_spans_outside(
            &rt,
            "dm picker with 20 rooms",
            size,
            &["dm-invite-cancel", "dm-invite-send"],
            &mut bad,
        );
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

fn focused_key(rt: &Runtime<RiverApp>) -> Option<String> {
    rt.elements()
        .into_iter()
        .find(|e| e.focused)
        .and_then(|e| e.key)
}

/// Tab until the element keyed `want` has the keyboard.
fn tab_to(rt: &mut Runtime<RiverApp>, want: &str) -> bool {
    for _ in 0..80 {
        if focused_key(rt).as_deref() == Some(want) {
            return true;
        }
        key(rt, Key::Tab);
    }
    focused_key(rt).as_deref() == Some(want)
}

#[test]
fn escape_closes_every_scaffold_dialog() {
    let all = KIT_DIALOGS
        .iter()
        .map(|(scene, dialog, ..)| (*scene, *dialog))
        .chain(KIT_DIALOGS_NO_FOOTER.iter().copied());
    for (scene, dialog) in all {
        let mut rt = scene_runtime(scene);
        let panel = format!("{dialog}-dialog");
        assert!(rt.find(&panel).is_some(), "{scene} shows {panel}");
        key(&mut rt, Key::Escape);
        assert!(
            rt.find(&panel).is_none(),
            "Escape closes {panel} in {scene}"
        );
    }
}

#[test]
fn every_scaffold_dialog_puts_dismiss_left_of_the_primary_button() {
    for (scene, _, dismiss, primary) in KIT_DIALOGS {
        let rt = scene_runtime(scene);
        let (dx, dy) = rt
            .find(dismiss)
            .unwrap_or_else(|| panic!("{scene}: no {dismiss}"));
        let Some(primary) = primary else { continue };
        let (px, py) = rt
            .find(primary)
            .unwrap_or_else(|| panic!("{scene}: no {primary}"));
        assert!(dx < px, "{scene}: {dismiss} is left of {primary}");
        assert!((dy - py).abs() < 4.0, "{scene}: they share a row");
    }
}

/// Quit River is in Settings now, below the switches and drawn as a danger button; it is not a
/// footer button of a dialog of its own any more.
#[test]
fn quit_river_is_apart_below_the_background_switches() {
    let rt = scene_runtime("chat-settings-background");
    let y = |k: &str| rt.find(k).unwrap_or_else(|| panic!("no {k}")).1;
    assert!(y("background-quit") > y("background-start-at-login"));
    assert!(y("background-quit") > y("background-close-to-tray"));
    assert!(rt.find("background-dialog").is_none());
}

/// The dismiss button of every dialog is reachable with Tab, and pressing it closes the dialog.
#[test]
fn tab_reaches_each_dismiss_button_and_space_presses_it() {
    for (scene, dialog, dismiss, _) in KIT_DIALOGS {
        // Escape is tested above; a confirm inside a dialog only goes back a step.
        if ["member-info", "room-details"].contains(dialog)
            || ["chat-import-id-replace", "chat-node-change-confirm-remote"].contains(scene)
        {
            continue;
        }
        let mut rt = scene_runtime(scene);
        assert!(tab_to(&mut rt, dismiss), "{scene}: Tab reaches {dismiss}");
        key(&mut rt, Key::Text(" ".into()));
        let panel = format!("{dialog}-dialog");
        assert!(
            rt.find(&panel).is_none(),
            "{scene}: {dismiss} closes {panel}"
        );
    }
}

/// The primary action is in the Tab order and Space presses it, as every button.
#[test]
fn tab_reaches_the_primary_action_of_the_export_and_node_status_dialogs() {
    let mut rt = scene_runtime("chat-export-id");
    assert!(tab_to(&mut rt, "export-copy"));
    key(&mut rt, Key::Text(" ".into()));
    assert!(rt.state.chat.export.as_ref().is_some_and(|e| e.copied));

    let mut rt = scene_runtime("chat-node-status");
    assert!(tab_to(&mut rt, "ns-copy"));
    key(&mut rt, Key::Text(" ".into()));
    assert!(rt.state.chat.status.copied);

    let mut rt = scene_runtime("chat-import-id");
    assert!(tab_to(&mut rt, "form-submit"));
    key(&mut rt, Key::Text(" ".into()));
    assert!(
        rt.state.chat.form.error.is_some(),
        "Import with nothing pasted says why"
    );
}

#[test]
fn the_danger_buttons_are_in_the_tab_order() {
    for (scene, want) in [
        ("chat-import-id-replace", "import-identity-replace-confirm"),
        ("chat-dm-purge-confirm", "dm-purge-confirm"),
        ("chat-room-leave-member", "details-leave-confirm"),
        ("chat-ban-confirm", "member-ban-confirm-yes"),
    ] {
        let mut rt = scene_runtime(scene);
        assert!(tab_to(&mut rt, want), "{scene}: Tab reaches {want}");
    }
}

/// The Create room description is a wrapped line in the body, so a long one cannot run past
/// the dialog's right edge (it did, in one line under the title).
#[test]
fn the_create_room_description_stays_inside_the_dialog() {
    let mut rt = scene_runtime("chat-connection-live");
    press(&mut rt, "create-room");
    let rects = rt.elements();
    let panel = rects
        .iter()
        .find(|e| e.key.as_deref() == Some("create-room-dialog"))
        .expect("the dialog");
    let sub = rects
        .iter()
        .find(|e| e.key.as_deref() == Some("dialog-subtitle"))
        .expect("the subtitle");
    assert!(
        sub.rect[0] + sub.rect[2] <= panel.rect[0] + panel.rect[2] + 0.5,
        "the subtitle {:?} ends inside the dialog {:?}",
        sub.rect,
        panel.rect
    );
}

// Confirms start safe ---------------------------------------------------------------------------

/// A confirm that has just opened: Return and Space on its first Tab stop must not fire the
/// action it confirms, and the keyboard must not be on the danger button (the opener that had
/// it has just left the tree). `probe` reads what the confirmed action would change.
fn assert_confirm_starts_safe(
    mut rt: Runtime<RiverApp>,
    name: &str,
    danger: &str,
    probe: impl Fn(&mut Runtime<RiverApp>) -> String,
) {
    assert!(rt.find(danger).is_some(), "{name}: the confirm is showing");
    assert_ne!(
        focused_key(&rt).as_deref(),
        Some(danger),
        "{name}: focus starts on the danger button"
    );
    let before = probe(&mut rt);
    key(&mut rt, Key::Enter);
    assert_eq!(probe(&mut rt), before, "{name}: Return fired the action");
    key(&mut rt, Key::Tab);
    assert_ne!(
        focused_key(&rt).as_deref(),
        Some(danger),
        "{name}: the first Tab stop is the danger button"
    );
    key(&mut rt, Key::Text(" ".into()));
    assert_eq!(probe(&mut rt), before, "{name}: Space fired the action");
}

fn actions_probe(rt: &mut Runtime<RiverApp>) -> String {
    format!("{:?}", sent_all(rt))
}

#[test]
fn every_confirm_opens_with_the_danger_button_unfocused_and_unfired() {
    // Ban.
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    let jonas = uid_of(&rt, "Jonas");
    press(&mut rt, "member-ban");
    answer_preview(&mut rt, &jonas, super::model::BanPreview::default());
    let _ = sent_all(&mut rt);
    assert_confirm_starts_safe(rt, "ban", "member-ban-confirm-yes", actions_probe);

    // Leave room.
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-leave");
    let _ = sent_all(&mut rt);
    assert_confirm_starts_safe(rt, "leave", "details-leave-confirm", actions_probe);

    // Replace identity.
    let mut rt = scene_runtime("chat-import-id-replace");
    press(&mut rt, "import-identity-replace-cancel");
    press(&mut rt, "form-submit");
    let _ = sent_all(&mut rt);
    assert_confirm_starts_safe(
        rt,
        "replace identity",
        "import-identity-replace-confirm",
        actions_probe,
    );

    // Delete their messages.
    let mut rt = scene_runtime("chat-dm-purge");
    press(&mut rt, "dm-purge");
    let _ = sent_all(&mut rt);
    assert_confirm_starts_safe(rt, "delete messages", "dm-purge-confirm", actions_probe);

    // Change node (the confirm's primary is not red, but it replaces the rooms showing).
    let mut rt = scene_runtime("chat-node-change");
    rt.state.chat.node.form.as_mut().expect("the form").input =
        rune::TextEdit::new("home.example.org:7509");
    press(&mut rt, "node-connect");
    assert_confirm_starts_safe(rt, "change node", "node-confirm", |rt| {
        rt.state.chat.node.choice.address.to_string()
    });
}

/// Return on a focused "Ban user" asks once: repeated Return does not stack a second ask, and
/// the opener leaves the dialog once the confirmation shows.
#[test]
fn enter_on_ban_user_asks_once_and_the_opener_goes() {
    let mut rt = ban_offered(super::model::BanOffer::Allowed);
    assert!(tab_to(&mut rt, "member-ban"), "Tab reaches Ban user");
    assert!(rt.state.chat.ban_confirm.is_none());
    key(&mut rt, Key::Enter);
    assert!(rt.state.chat.ban_confirm.is_some(), "Return asks");
    assert!(rt.find("member-ban").is_none(), "the opener is gone");
    for _ in 0..3 {
        key(&mut rt, Key::Enter);
    }
    assert!(rt.state.chat.ban_confirm.is_some());
    let previews = sent_all(&mut rt)
        .into_iter()
        .filter(|a| matches!(a, Action::PreviewBan { .. }))
        .count();
    assert_eq!(previews, 1, "the room is asked what the ban does once");
}

// Behaviour a Rune bump can change -------------------------------------------------------------
//
// Each test here pins what the app does through a Rune feature (word motion, input method,
// undo, modal focus, the direction chord), driven with the events a window delivers. They are
// the ratchet for the next bump: a changed line means Rune changed, so read its changelog.
mod rune_bump {
    use super::*;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    use rune::{PhysicalInput, PhysicalKeyCode};

    /// The key of the element Rune says has the keyboard (`Tx::focused`), not River's mirror
    /// of it (`composer.focused`).
    fn rune_focus(rt: &mut Runtime<RiverApp>) -> Option<String> {
        let mut out = None;
        rt.update(|_, tx| out = tx.focused().map(str::to_owned));
        out
    }

    /// River's flag and Rune's focus say the same about the composer.
    fn assert_composer_focus_agrees(rt: &mut Runtime<RiverApp>, what: &str) {
        let rune = rune_focus(rt);
        let flag = rt.state.chat.composer.focused;
        assert_eq!(
            flag,
            rune.as_deref() == Some("composer-field"),
            "{what}: composer.focused={flag} but Rune's focus is {rune:?}"
        );
    }

    /// What a Ctrl+key is off macOS: rune's `cmd` and `ctrl` both set (see `ctrl` above).
    #[cfg(not(target_os = "macos"))]
    fn word_key(rt: &mut Runtime<RiverApp>, key: Key, shift: bool) {
        ctrl(rt, key, shift);
    }

    /// What the same key is on macOS: Option.
    #[cfg(target_os = "macos")]
    fn word_key(rt: &mut Runtime<RiverApp>, key: Key, shift: bool) {
        rt.key(KeyEvent {
            key,
            mods: rune::Mods {
                shift,
                alt: true,
                ..rune::Mods::default()
            },
        });
        rt.frame(0.3);
    }

    fn command(rt: &mut Runtime<RiverApp>, c: char) {
        rt.key(KeyEvent {
            key: Key::Command(c),
            mods: rune::Mods {
                cmd: true,
                ctrl: !cfg!(target_os = "macos"),
                ..rune::Mods::default()
            },
        });
        rt.frame(0.3);
    }

    fn composer(rt: &Runtime<RiverApp>) -> (&str, usize, usize) {
        let c = &rt.state.chat.composer;
        (c.text.as_str(), c.anchor, c.focus)
    }

    const LINE: &str = "see @maya.chen http://x.org/a";

    fn typed_line() -> Runtime<RiverApp> {
        let mut rt = render(connected(), WINDOW_SIZE);
        type_text(&mut rt, LINE);
        rt
    }

    // ---- word motion (Chromium) -----------------------------------------------------------------

    /// Word stops are Chromium's (Rune since 2026-11-22, anomalyco/rune#1423): letters and
    /// digits make a word, a run of punctuation is a stop of its own (`maya.chen` is `maya`, `.`,
    /// `chen`; `://` is one stop), and spaces are stepped over. Backwards is the same on every
    /// platform: to the start of the word or punctuation before the caret.
    const BACK_STOPS: [usize; 12] = [28, 27, 24, 23, 22, 19, 15, 10, 9, 5, 4, 0];

    #[test]
    fn word_left_and_word_backspace_stop_at_chromiums_word_starts() {
        let mut rt = typed_line();
        let mut stops = Vec::new();
        for _ in 0..BACK_STOPS.len() {
            word_key(&mut rt, Key::Left, false);
            stops.push(composer(&rt).2);
        }
        assert_eq!(stops, BACK_STOPS);
        let mut rt = typed_line();
        let mut left = Vec::new();
        for _ in 0..3 {
            word_key(&mut rt, Key::Backspace, false);
            left.push(composer(&rt).0.to_owned());
        }
        assert_eq!(
            left,
            [
                "see @maya.chen http://x.org/",
                "see @maya.chen http://x.org",
                "see @maya.chen http://x."
            ]
        );
    }

    /// Forward word keys: off macOS (Windows and Linux alike, for now) the end of the word or
    /// punctuation run plus the spaces after it (Rune since 2026-11-12, stops since 2026-11-22); on macOS the end
    /// of the next word or punctuation run. Backwards is the start everywhere. Ian wants end-of-word on Linux too (GTK, Qt, Chromium); that
    /// lands in a follow-up change, which will give Linux its own block here.
    #[cfg(target_os = "macos")]
    const FORWARD_STOPS: [usize; 12] = [3, 5, 9, 10, 14, 19, 22, 23, 24, 27, 28, 29];
    #[cfg(not(target_os = "macos"))]
    const FORWARD_STOPS: [usize; 12] = [4, 5, 9, 10, 15, 19, 22, 23, 24, 27, 28, 29];

    fn to_start(rt: &mut Runtime<RiverApp>) {
        for _ in 0..BACK_STOPS.len() {
            word_key(rt, Key::Left, false);
        }
        assert_eq!(composer(rt).2, 0);
    }

    #[test]
    fn ctrl_right_moves_a_word_forward_by_the_platforms_rule() {
        let mut rt = typed_line();
        to_start(&mut rt);
        let mut stops = Vec::new();
        for _ in 0..FORWARD_STOPS.len() {
            word_key(&mut rt, Key::Right, false);
            stops.push(composer(&rt).2);
        }
        assert_eq!(stops, FORWARD_STOPS);
    }

    #[test]
    fn ctrl_shift_right_selects_a_word_forward_by_the_platforms_rule() {
        let mut rt = typed_line();
        to_start(&mut rt);
        let mut ends = Vec::new();
        for _ in 0..FORWARD_STOPS.len() {
            word_key(&mut rt, Key::Right, true);
            ends.push(composer(&rt).2);
        }
        assert_eq!(ends, FORWARD_STOPS);
        assert_eq!(composer(&rt).1, 0, "the anchor stays");
        // Ctrl+Shift+Left shrinks it back to the start of a word, on every platform.
        word_key(&mut rt, Key::Left, true);
        assert_eq!(composer(&rt).2, 28);
    }

    #[test]
    fn ctrl_delete_removes_forward_by_the_platforms_rule() {
        let mut rt = typed_line();
        to_start(&mut rt);
        word_key(&mut rt, Key::Delete, false);
        #[cfg(target_os = "macos")]
        assert_eq!(composer(&rt), (" @maya.chen http://x.org/a", 0, 0));
        #[cfg(not(target_os = "macos"))]
        assert_eq!(composer(&rt), ("@maya.chen http://x.org/a", 0, 0));
    }

    /// With a selection, Ctrl+Delete deletes the selection and nothing more.
    #[test]
    fn ctrl_delete_with_a_selection_deletes_only_the_selection() {
        let mut rt = typed_line();
        to_start(&mut rt);
        word_key(&mut rt, Key::Right, true);
        word_key(&mut rt, Key::Delete, false);
        #[cfg(target_os = "macos")]
        assert_eq!(composer(&rt), (" @maya.chen http://x.org/a", 0, 0));
        #[cfg(not(target_os = "macos"))]
        assert_eq!(composer(&rt), ("@maya.chen http://x.org/a", 0, 0));
    }

    /// A word key edits through the field's own change hook, so a warning about the text before
    /// it goes away.
    #[test]
    fn a_word_key_in_the_import_box_clears_the_warning_about_the_text_before() {
        const BAD: &str =
            "-----BEGIN RIVER IDENTITY-----\n3mJr7AoUXx2Wqd\n-----END RIVER IDENTITY-----";
        for (k, caret) in [(Key::Backspace, BAD.len()), (Key::Delete, 0)] {
            let mut app = connected();
            let rooms = super::super::example::data().rooms;
            app.chat.source = super::super::Source::Node(super::super::LinkStatus::Live);
            app.chat
                .show_node_rooms(rooms, None, super::super::LinkStatus::Live, 29_000_000);
            let mut rt = render(app, WINDOW_SIZE);
            rt.update(|s, _| {
                s.chat.open_import();
                s.chat.form.token.replace_text(BAD);
                s.chat.submit_import();
            });
            rt.frame(0.3);
            assert!(
                rt.state.chat.form.error.is_some(),
                "the bad token is refused"
            );
            press(&mut rt, "import-token");
            rt.update(|s, _| s.chat.form.token.set_caret(caret));
            word_key(&mut rt, k.clone(), false);
            assert_ne!(rt.state.chat.form.token.text, BAD, "{k:?} edited it");
            assert!(rt.state.chat.form.error.is_none(), "{k:?}");
        }
    }

    // ---- input method ------------------------------------------------------------------------

    fn composing(rt: &mut Runtime<RiverApp>) {
        rt.ime(rune::Ime::Enabled);
        rt.ime(rune::Ime::Preedit("かん".into(), Some((0, 6)), Vec::new()));
        rt.frame(0.3);
    }

    fn commit(rt: &mut Runtime<RiverApp>, text: &str) {
        rt.ime(rune::Ime::Preedit(String::new(), None, Vec::new()));
        rt.ime(rune::Ime::Commit(text.into()));
        rt.frame(0.3);
    }

    #[test]
    fn a_composition_hides_the_mention_popup_and_commit_brings_it_back() {
        let mut rt = render(connected(), WINDOW_SIZE);
        type_text(&mut rt, "hi @ma");
        assert!(rt.state.chat.mention_popup().is_some());
        composing(&mut rt);
        assert!(rt.state.chat.mention_popup().is_none());
        assert!(rt.find("mention-popup-content").is_none());
        commit(&mut rt, "y");
        assert_eq!(rt.state.chat.composer.text, "hi @may");
        assert_eq!(mention_names(&rt), ["Maya Chen"]);
        assert!(rt.find("mention-popup-content").is_some());
    }

    #[test]
    fn tab_and_enter_in_a_composition_complete_no_mention_and_send_nothing() {
        for k in [Key::Tab, Key::Enter] {
            let mut rt = render(connected(), WINDOW_SIZE);
            type_text(&mut rt, "hi @ma");
            composing(&mut rt);
            key(&mut rt, k.clone());
            let text = &rt.state.chat.composer.text;
            assert!(!text.contains("rv:"), "{k:?} completed a mention: {text:?}");
            assert!(!text.is_empty(), "{k:?} sent the draft: {text:?}");
            assert!(rt.state.chat.mention_popup().is_none(), "{k:?}");
        }
    }

    #[test]
    fn a_composition_hides_the_shortcode_popup_and_commit_brings_it_back() {
        let mut rt = render(connected(), WINDOW_SIZE);
        type_text(&mut rt, ":smi");
        assert!(rt.state.chat.shortcode_popup().is_some());
        composing(&mut rt);
        assert!(rt.state.chat.shortcode_popup().is_none());
        key(&mut rt, Key::Tab);
        assert!(
            rt.state.chat.composer.text.starts_with(":smi"),
            "Tab did not complete the emoji: {:?}",
            rt.state.chat.composer.text
        );
        let mut rt = render(connected(), WINDOW_SIZE);
        type_text(&mut rt, ":smi");
        composing(&mut rt);
        commit(&mut rt, "l");
        assert_eq!(rt.state.chat.composer.text, ":smil");
        assert!(rt.state.chat.shortcode_popup().is_some());
    }

    // ---- undo --------------------------------------------------------------------------------

    #[test]
    fn undo_restores_a_word_deleted_with_ctrl_backspace() {
        let mut rt = render(connected(), WINDOW_SIZE);
        type_text(&mut rt, "hello big world");
        word_key(&mut rt, Key::Backspace, false);
        assert_eq!(composer(&rt).0, "hello big ");
        command(&mut rt, 'z');
        assert_eq!(composer(&rt), ("hello big world", 15, 15));
    }

    /// Undo after completing a mention puts back what was typed, selected, with no popup left
    /// open; a second undo removes the typing.
    #[test]
    fn undo_after_a_mention_completes_leaves_no_popup_or_stuck_anchor() {
        let mut rt = render(connected(), WINDOW_SIZE);
        type_text(&mut rt, "hello world @ma");
        key(&mut rt, Key::Tab);
        assert_eq!(composer(&rt).0, "hello world @[Maya Chen](rv:12) ");
        command(&mut rt, 'z');
        assert_eq!(composer(&rt), ("hello world @ma", 12, 15));
        assert!(rt.state.chat.mention_popup().is_none());
        // Typing replaces the selection, and the popup works again from the new text.
        key(&mut rt, Key::Text("@pr".into()));
        assert_eq!(composer(&rt).0, "hello world @pr");
        assert_eq!(mention_names(&rt), ["Priya Raman"]);
        command(&mut rt, 'z');
        command(&mut rt, 'z');
        assert!(rt.state.chat.mention_popup().is_none());
    }

    #[test]
    fn undo_after_an_emoji_shortcode_completes_leaves_no_popup() {
        let mut rt = render(connected(), WINDOW_SIZE);
        type_text(&mut rt, "ok :smi");
        key(&mut rt, Key::Tab);
        assert_eq!(composer(&rt).0, "ok \u{1F604}");
        command(&mut rt, 'z');
        assert_eq!(composer(&rt), ("ok :smi", 3, 7));
        assert!(rt.state.chat.shortcode_popup().is_none());
        command(&mut rt, 'z');
        assert_eq!(composer(&rt), ("", 0, 0));
        assert!(rt.state.chat.shortcode_popup().is_none());
    }

    // ---- focus under and after dialogs -------------------------------------------------------

    fn open_dialog(rt: &mut Runtime<RiverApp>, which: &str) {
        match which {
            "room-details" => rt.update(|s, _| s.chat.open_details()),
            "shortcuts" => rt.update(|s, _| {
                s.chat.open_shortcuts();
            }),
            _ => rt.update(|s, _| s.chat.open_member("27")),
        }
        for i in 0..6 {
            rt.frame(1.0 + f64::from(i) / 60.0);
        }
    }

    fn dialog_open(rt: &Runtime<RiverApp>) -> bool {
        rt.find("room-details-dialog").is_some()
            || rt.find("shortcuts-dialog").is_some()
            || rt.state.chat.member_modal.is_some()
    }

    fn settle_frames(rt: &mut Runtime<RiverApp>) {
        for i in 0..6 {
            rt.frame(2.0 + f64::from(i) / 60.0);
        }
    }

    /// Where the keyboard goes when each dialog closes, by each way of closing it. The room
    /// details and member dialogs hand it back to the composer, which had it; the shortcuts
    /// page does not (nothing has it afterwards, as before the Rune bump). In every case Rune's
    /// focus and River's flag agree.
    #[test]
    fn closing_a_dialog_returns_the_keyboard_as_documented_and_rune_agrees() {
        // (dialog, expected landing: composer or nowhere)
        let dialogs = [
            ("room-details", true),
            ("member", true),
            ("shortcuts", false),
        ];
        for (which, to_composer) in dialogs {
            for how in ["escape", "x", "scrim", "button"] {
                if how == "button" && which != "shortcuts" {
                    continue; // the others close with the X (details' Cancel is the owner's)
                }
                let what = format!("{which} closed by {how}");
                let mut rt = render(connected(), WINDOW_SIZE);
                press(&mut rt, "composer-field");
                assert_composer_focus_agrees(&mut rt, "before");
                open_dialog(&mut rt, which);
                assert!(dialog_open(&rt), "{what}: opened");
                assert!(!rt.state.chat.composer.focused, "{what}: not under it");
                assert_composer_focus_agrees(&mut rt, &format!("{what}, open"));
                match how {
                    "escape" => key(&mut rt, Key::Escape),
                    "x" => press(&mut rt, "close"),
                    "scrim" => {
                        rt.pointer_down(2.0, 2.0);
                        rt.pointer_up(2.0, 2.0);
                        rt.frame(0.1);
                        rt.frame(0.2);
                    }
                    _ => press(&mut rt, "shortcuts-close"),
                }
                settle_frames(&mut rt);
                assert!(!dialog_open(&rt), "{what}: closed");
                assert_eq!(rt.state.chat.composer.focused, to_composer, "{what}");
                assert_composer_focus_agrees(&mut rt, &what);
                if !to_composer {
                    assert_eq!(rune_focus(&mut rt), None, "{what}: nothing has it");
                }
            }
        }
    }

    /// The real user path of a click on the panel toggle while a dialog is up: the click is
    /// outside the dialog, so it dismisses the dialog and does not toggle the panel, and the
    /// composer gets the keyboard back from Rune, which agrees with River's flag.
    #[test]
    fn pressing_the_members_toggle_under_a_dialog_only_dismisses_the_dialog() {
        let mut rt = render(connected(), WINDOW_SIZE);
        press(&mut rt, "composer-field");
        open_dialog(&mut rt, "room-details");
        let panel = rt.state.chat.members_open;
        press(&mut rt, "toggle-members");
        settle_frames(&mut rt);
        assert!(!dialog_open(&rt), "the press dismissed the dialog");
        assert_eq!(
            rt.state.chat.members_open, panel,
            "the panel did not toggle"
        );
        assert!(rt.state.chat.composer.focused);
        assert_composer_focus_agrees(&mut rt, "after the dismissal");
    }

    /// A direct-message thread is not a modal: River's own hand-back (`dm.restore_focus`) is the
    /// only one. Opened by a key (the quick switcher, a notification) while the composer has the
    /// keyboard, the thread's box takes it and Escape gives it back to the composer; Rune's
    /// focus agrees at each step. Opened by a click on its row the composer has already lost
    /// the keyboard to the click, so nothing is handed back and nothing has it
    /// (`Cx::no_focus_rescue` in `view`).
    #[test]
    fn a_dm_thread_takes_the_keyboard_and_gives_it_back_as_documented() {
        use super::super::dm_view_tests as dm;
        let thread_app = || {
            let mut rt = dm::app();
            // A member, so the box takes text and with it the keyboard.
            dm::make_peer_a_member(&mut rt);
            dm::give(&mut rt, dm::conversation().snapshot(true));
            rt
        };
        // By key.
        let mut rt = thread_app();
        press(&mut rt, "composer-field");
        assert_composer_focus_agrees(&mut rt, "before");
        let room = rt.state.chat.room().expect("a room").key.clone();
        rt.update(|s, _| {
            assert!(s.chat.open_dm(&room, &dm::peer_key()));
        });
        rt.frame(0.3);
        assert!(rt.find("dm-thread").is_some());
        assert!(!rt.state.chat.composer.focused);
        assert_eq!(rune_focus(&mut rt).as_deref(), Some("dm-composer-field"));
        key(&mut rt, Key::Escape);
        settle_frames(&mut rt);
        assert!(rt.find("dm-thread").is_none());
        assert!(rt.state.chat.composer.focused);
        assert_composer_focus_agrees(&mut rt, "after closing the thread");
        // By a click on the row.
        let mut rt = thread_app();
        press(&mut rt, "composer-field");
        press(&mut rt, &dm::row_key());
        rt.frame(0.3);
        assert_eq!(rune_focus(&mut rt).as_deref(), Some("dm-composer-field"));
        key(&mut rt, Key::Escape);
        settle_frames(&mut rt);
        assert!(rt.find("dm-thread").is_none());
        assert!(!rt.state.chat.composer.focused);
        assert_eq!(rune_focus(&mut rt), None);
        assert_composer_focus_agrees(&mut rt, "after a click-opened thread closes");
    }

    // ---- Ctrl+Shift sets a field's direction ----------------------------------------------------

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    fn chord(rt: &mut Runtime<RiverApp>, shift: PhysicalKeyCode) {
        let mods = |ctrl: bool, shift: bool| rune::Mods {
            ctrl,
            cmd: ctrl,
            shift,
            ..rune::Mods::default()
        };
        let mut phys = |key: PhysicalKeyCode, mods: rune::Mods, pressed: bool| {
            rt.physical_input(PhysicalInput::Key {
                key,
                mods,
                pressed,
                repeat: false,
                text: None,
                consumed_mods: rune::Mods::default(),
            });
            rt.frame(0.3);
        };
        phys(PhysicalKeyCode::ControlLeft, mods(false, false), true);
        phys(shift, mods(true, false), true);
        phys(shift, mods(true, true), false);
        phys(PhysicalKeyCode::ControlLeft, mods(true, false), false);
    }

    /// A direction Ctrl+Shift forced on the composer (Windows with a right-to-left layout
    /// installed) goes with the sent message: the next draft starts in its natural direction.
    /// freenet/river#955.
    #[test]
    fn a_send_drops_a_forced_direction_from_the_composer() {
        let mut rt = render(connected(), WINDOW_SIZE);
        type_text(&mut rt, "abc");
        rt.update(|s, _| s.chat.composer.force_dir(rune::text::Flow::Rtl));
        let dir = |rt: &Runtime<RiverApp>| format!("{:?}", rt.state.chat.composer.forced_dir());
        assert_eq!(dir(&rt), "Some(Rtl)");
        key(&mut rt, Key::Enter);
        assert_eq!(rt.state.chat.composer.text, "", "sent");
        assert_eq!(dir(&rt), "None");
    }

    /// Rune (2026-11-24, anomalyco/rune#1804) runs the Ctrl+Left Shift / Ctrl+Right Shift
    /// direction chord only on Windows with a right-to-left keyboard layout installed, so on
    /// Linux and macOS it does nothing: the composer keeps its natural direction and no text is
    /// typed, and the OS layout-switch chord is left alone (freenet/river#955). Pinned on
    /// Linux only. On Windows the answer depends on an OS query of the installed layouts, which a
    /// River test cannot control (Rune's override is `cfg(test)` inside Rune). macOS was never
    /// pinned.
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    #[test]
    fn the_ctrl_shift_chord_does_not_set_the_composers_direction_on_linux() {
        let mut rt = render(connected(), WINDOW_SIZE);
        type_text(&mut rt, "abc");
        // The direction's type is Rune's internal one, so it is compared by its name.
        let dir = |rt: &Runtime<RiverApp>| format!("{:?}", rt.state.chat.composer.forced_dir());
        assert_eq!(dir(&rt), "None");
        chord(&mut rt, PhysicalKeyCode::ShiftRight);
        assert_eq!(
            dir(&rt),
            "None",
            "Ctrl+Right Shift leaves the direction alone"
        );
        assert_eq!(rt.state.chat.composer.text, "abc", "no text is typed");
        chord(&mut rt, PhysicalKeyCode::ShiftLeft);
        assert_eq!(
            dir(&rt),
            "None",
            "Ctrl+Left Shift leaves the direction alone"
        );
        key(&mut rt, Key::Enter);
        assert_eq!(rt.state.chat.composer.text, "", "sent");
        assert_eq!(
            dir(&rt),
            "None",
            "the next draft keeps its natural direction"
        );
    }

    /// Native pop-up menus stay enabled on macOS and Windows (while Linux routes pop-up menus
    /// through the `App::on_popup_menu` in-window fallback), and River's `app(...)` builder does
    /// not opt into in-window pop-up menus by default.
    #[test]
    fn native_popup_menus_stay_enabled_on_macos_and_windows_by_default() {
        assert_eq!(
            rune::popup_menu_supported(),
            cfg!(any(target_os = "macos", target_os = "windows")),
            "platform native pop-up menu support matches expectation"
        );
        let rt = crate::app(|_| connected()).headless_runtime(
            WINDOW_SIZE,
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        assert!(
            !rt.in_window_popup_menus(),
            "river_app::app must keep in_window_popup_menus false so macOS and Windows use native menus"
        );
    }

    /// Rune `ad167ff67` (anomalyco/rune#2389): a plain click on a link in a selectable chat
    /// message opens it, while dragging across the link or double-clicking it selects text
    /// without opening the link.
    #[test]
    fn dragging_or_double_clicking_a_link_in_selectable_text_selects_without_opening() {
        const URL: &str = "https://freenet.org/example";
        let mut rt = node_rooms(|rooms| {
            let r = &mut rooms[0];
            let mut m = r.messages.last().unwrap().clone();
            m.key = "link-drag-msg".into();
            m.id += 1;
            m.time += 1;
            m.text = format!("visit [Freenet]({URL}) now");
            m.md = m.text.clone();
            m.reactions.clear();
            m.reply_to = None;
            r.messages.push(m);
        });
        let link = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(URL) && e.rect[2] > 1.0 && e.rect[3] > 1.0)
            .expect("rendered link element");
        let (x, y) = (
            link.rect[0] + link.rect[2] / 2.0,
            link.rect[1] + link.rect[3] / 2.0,
        );

        // 1. Plain single click opens the link without selecting text.
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.1);
        assert_eq!(rt.take_url_requests(), vec![URL.to_owned()]);
        assert_eq!(
            rt.selected_text(),
            None,
            "plain single click on a link should not create a selection"
        );

        // 2. Second click within the double-click window selects the word instead of opening again.
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.1);
        assert!(
            rt.take_url_requests().is_empty(),
            "double-click on a selectable link must not open it a second time"
        );
        assert!(
            rt.selected_text().is_some_and(|s| s.contains("Freenet")),
            "double-click on a selectable link selects its word: {:?}",
            rt.selected_text()
        );

        // 3. Clear the prior selection, wait past the double-click window, then drag across the
        // link: the drag itself must create a selection without opening the link.
        rt.update(|_, tx| tx.clear_text_selection());
        rt.frame(rt.double_click_interval + 0.1);
        assert_eq!(
            rt.selected_text(),
            None,
            "selection must be empty before testing link drag"
        );
        let x0 = link.rect[0] + 2.0;
        let x1 = link.rect[0] + link.rect[2] - 2.0;
        rt.pointer_move(x0, y);
        rt.pointer_down(x0, y);
        rt.pointer_move(x1, y);
        rt.pointer_up(x1, y);
        rt.frame(0.1);
        assert!(
            rt.take_url_requests().is_empty(),
            "dragging across a selectable link must not open it"
        );
        let dragged = rt
            .selected_text()
            .expect("dragging across a selectable link selects text");
        assert!(
            !dragged.is_empty() && "Freenet".contains(dragged.trim()),
            "dragged selection should come from the link text: {dragged:?}"
        );
    }
}

// Room order and read position -----------------------------------------------------------------

fn keys_in_order(rt: &Runtime<RiverApp>) -> Vec<String> {
    rt.state
        .chat
        .rooms()
        .iter()
        .map(|r| r.key.clone())
        .collect()
}

fn open_room_menu(rt: &mut Runtime<RiverApp>, key: &str) {
    let key = key.to_owned();
    rt.update(move |s, _| {
        s.chat
            .open_room_menu(&key, rune::PointerPress { x: 100.0, y: 200.0 })
    });
    settle(rt);
}

#[test]
fn the_room_menu_moves_a_room_up_or_down_and_sends_where_to() {
    let mut rt = node_rooms(|_| {});
    let keys = keys_in_order(&rt);
    assert!(keys.len() >= 3, "the example has rooms to move");
    // Down from the top: before the room two below the top one (the room after the next).
    open_room_menu(&mut rt, &keys[0]);
    press(&mut rt, "room-menu-item1");
    let mut want = keys.clone();
    want.swap(0, 1);
    assert_eq!(keys_in_order(&rt), want, "shown at once");
    assert_eq!(
        sent(&mut rt),
        [Action::MoveRoom {
            before: Some(keys[2].clone())
        }]
    );
    assert!(rt.state.chat.room_menu.is_none(), "the menu closes");

    // Up from the third: before the one above it.
    open_room_menu(&mut rt, &keys[2]);
    press(&mut rt, "room-menu-item0");
    assert_eq!(
        sent(&mut rt),
        [Action::MoveRoom {
            before: Some(keys[0].clone())
        }]
    );
    assert_eq!(keys_in_order(&rt)[1], keys[2]);

    // Down from the last goes to the end: there is no room below it, so the item is disabled and
    // pressing it changes nothing.
    let last = keys_in_order(&rt).last().unwrap().clone();
    let before = keys_in_order(&rt);
    rt.update({
        let last = last.clone();
        move |s, _| s.chat.move_room(&last, 1)
    });
    assert_eq!(keys_in_order(&rt), before);
    assert!(sent(&mut rt).is_empty());
    assert_eq!(rt.state.chat.can_move(&last), (true, false));
    assert_eq!(rt.state.chat.can_move(&before[0]), (false, true));
}

/// The room menu's two items as drawn: whether each can be reached (a disabled item cannot).
fn menu_items_reachable(rt: &Runtime<RiverApp>) -> (bool, bool) {
    let reachable = |key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("no element {key}"))
            .focusable
    };
    (reachable("room-menu-item0"), reachable("room-menu-item1"))
}

#[test]
fn the_drawn_menu_disables_move_up_on_the_first_room_and_move_down_on_the_last() {
    let mut rt = node_rooms(|_| {});
    let keys = keys_in_order(&rt);
    open_room_menu(&mut rt, &keys[0]);
    assert_eq!(menu_items_reachable(&rt), (false, true), "first room");
    open_room_menu(&mut rt, &keys[1]);
    assert_eq!(menu_items_reachable(&rt), (true, true), "a room between");
    open_room_menu(&mut rt, keys.last().unwrap());
    assert_eq!(menu_items_reachable(&rt), (true, false), "last room");
}

#[test]
fn the_menu_items_name_their_room_for_a_screen_reader() {
    let mut rt = node_rooms(|_| {});
    let room = rt.state.chat.rooms()[1].clone();
    open_room_menu(&mut rt, &room.key);
    let tree = rt.accessibility_json().to_string();
    let named = tree
        .matches(&format!("\"description\":\"{}\"", room.name))
        .count();
    assert!(named >= 2, "both items name {}: {tree}", room.name);
}

#[test]
fn moving_a_room_down_to_the_end_names_no_room() {
    let mut rt = node_rooms(|_| {});
    let keys = keys_in_order(&rt);
    let n = keys.len();
    rt.update({
        let k = keys[n - 2].clone();
        move |s, _| s.chat.move_room(&k, 1)
    });
    assert_eq!(sent(&mut rt), [Action::MoveRoom { before: None }]);
    assert_eq!(keys_in_order(&rt)[n - 1], keys[n - 2]);
}

#[test]
fn example_rooms_move_on_the_screen_and_send_nothing() {
    let mut rt = render(connected(), WINDOW_SIZE);
    let keys = keys_in_order(&rt);
    rt.update({
        let k = keys[0].clone();
        move |s, _| s.chat.move_room(&k, 1)
    });
    assert_eq!(keys_in_order(&rt)[1], keys[0]);
    assert!(sent(&mut rt).is_empty());
}

fn read_reports(rt: &mut Runtime<RiverApp>) -> Vec<String> {
    std::mem::take(&mut rt.state.chat.reported)
        .into_iter()
        .map(|c| c.action)
        .filter_map(|a| match a {
            Action::MarkRead { up_to } => Some(up_to),
            _ => None,
        })
        .collect()
}

#[test]
fn the_open_room_is_reported_read_up_to_its_newest_message_once() {
    let mut rt = node_rooms(|_| {});
    let newest = rt
        .state
        .chat
        .room()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .key
        .clone();
    assert_eq!(read_reports(&mut rt), [newest]);
    // The same newest message is not reported again, whatever redraws or refreshes the list.
    let rooms = rt.state.chat.rooms().to_vec();
    rt.update(move |s, _| {
        s.chat
            .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_001);
    });
    assert!(read_reports(&mut rt).is_empty());
    // A newer message that arrives while the history is at its end is reported.
    let mut rooms = rt.state.chat.rooms().to_vec();
    let open = rt.state.chat.room().unwrap().key.clone();
    let room = rooms.iter_mut().find(|r| r.key == open).unwrap();
    let mut next = room.messages.last().unwrap().clone();
    next.key = "424242".into();
    next.pending = None;
    room.messages.push(next);
    rt.update(move |s, _| {
        s.chat
            .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_002);
    });
    assert_eq!(read_reports(&mut rt), ["424242".to_owned()]);
}

#[test]
fn a_room_the_inbox_covers_is_not_reported_read_until_it_closes() {
    let mut rt = node_rooms(|_| {});
    read_reports(&mut rt);
    rt.update(|s, _| assert!(s.chat.open_overview()));
    let mut rooms = rt.state.chat.rooms().to_vec();
    let open = rt.state.chat.room().unwrap().key.clone();
    let room = rooms.iter_mut().find(|r| r.key == open).unwrap();
    let mut next = room.messages.last().unwrap().clone();
    next.key = "424242".into();
    next.pending = None;
    room.messages.push(next);
    rt.update(move |s, _| {
        s.chat
            .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_002);
    });
    assert!(read_reports(&mut rt).is_empty(), "nobody saw it");
    rt.update(|s, _| s.chat.close_overview());
    assert_eq!(read_reports(&mut rt), ["424242".to_owned()]);
}

#[test]
fn an_open_room_other_than_the_first_is_the_only_one_reported_on_the_first_load() {
    let mut s = node_chat();
    s.chat.set_window_front(true);
    let rooms = super::example::data().rooms;
    let (first, open) = (rooms[0].key.clone(), rooms[1].key.clone());
    s.chat
        .show_node_rooms(rooms, Some(&open), super::LinkStatus::Live, 29_000_000);
    let reported: Vec<String> = s.chat.reported.iter().map(|c| c.room.clone()).collect();
    assert_eq!(
        reported,
        std::slice::from_ref(&open),
        "only the room finally shown, not {first}"
    );
    assert_eq!(s.chat.room().unwrap().key, open);
}

#[test]
fn nothing_is_reported_read_before_the_window_has_reported_focus() {
    // Started at login there is no window, so no focus event ever arrives: whatever arrives in
    // the open room is not read.
    let mut s = node_chat();
    s.chat.show_node_rooms(
        super::example::data().rooms,
        None,
        super::LinkStatus::Live,
        29_000_000,
    );
    let mut rt = render(s, WINDOW_SIZE);
    assert!(read_reports(&mut rt).is_empty(), "opening the room");
    let mut rooms = rt.state.chat.rooms().to_vec();
    let open = rt.state.chat.room().unwrap().key.clone();
    let room = rooms.iter_mut().find(|r| r.key == open).unwrap();
    let mut next = room.messages.last().unwrap().clone();
    next.key = "555".into();
    next.pending = None;
    room.messages.push(next);
    rt.update(move |s, _| {
        s.chat
            .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_001);
    });
    assert!(read_reports(&mut rt).is_empty(), "an arrival");
    // The window opens and is focused: now it is read.
    rt.update(|s, _| s.focus_changed(true));
    assert_eq!(read_reports(&mut rt), ["555".to_owned()]);
}

#[test]
fn nothing_is_reported_read_while_the_newest_message_is_not_on_screen() {
    let mut rt = node_rooms(|_| {});
    read_reports(&mut rt);
    let mut rooms = rt.state.chat.rooms().to_vec();
    let open = rt.state.chat.room().unwrap().key.clone();
    let room = rooms.iter_mut().find(|r| r.key == open).unwrap();
    let mut next = room.messages.last().unwrap().clone();
    next.key = "777".into();
    room.messages.push(next);
    // Scrolled up, or the window away: the arrival is not read.
    rt.update(|s, _| s.chat.set_at_bottom(false));
    rt.update({
        let rooms = rooms.clone();
        move |s, _| {
            s.chat
                .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_001);
        }
    });
    assert!(read_reports(&mut rt).is_empty(), "scrolled up");
    rt.update(|s, _| s.chat.set_window_front(false));
    rt.update(|s, _| s.chat.set_at_bottom(true));
    assert!(read_reports(&mut rt).is_empty(), "window away");
    // Back in front with the newest message on screen: read.
    rt.update(|s, _| s.chat.set_window_front(true));
    assert_eq!(read_reports(&mut rt), ["777".to_owned()]);
}

#[test]
fn the_window_going_away_asks_for_held_read_positions_to_be_stored() {
    let mut rt = node_rooms(|_| {});
    read_reports(&mut rt);
    let flushes = |rt: &mut Runtime<RiverApp>| {
        std::mem::take(&mut rt.state.chat.reported)
            .into_iter()
            .filter(|c| matches!(c.action, Action::FlushReads))
            .count()
    };
    rt.update(|s, _| s.chat.set_window_front(false));
    assert_eq!(flushes(&mut rt), 1, "away");
    rt.update(|s, _| s.chat.set_window_front(false));
    assert_eq!(flushes(&mut rt), 0, "already away");
    rt.update(|s, _| s.chat.set_window_front(true));
    assert_eq!(flushes(&mut rt), 0, "coming back asks for nothing");
}

#[test]
fn a_message_of_yours_still_on_its_way_and_example_rooms_are_not_reported() {
    let mut rt = node_rooms(|_| {});
    read_reports(&mut rt);
    let mut rooms = rt.state.chat.rooms().to_vec();
    let open = rt.state.chat.room().unwrap().key.clone();
    let before = rooms
        .iter()
        .find(|r| r.key == open)
        .unwrap()
        .messages
        .last()
        .unwrap()
        .key
        .clone();
    let room = rooms.iter_mut().find(|r| r.key == open).unwrap();
    let mut mine = room.messages.last().unwrap().clone();
    mine.key = "999".into();
    mine.pending = Some(super::model::Pending {
        entry: 1,
        failed: None,
        retry: false,
    });
    room.messages.push(mine);
    rt.update(move |s, _| {
        s.chat
            .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_001);
    });
    assert!(
        read_reports(&mut rt).is_empty(),
        "not yet on the node: {before}"
    );
    let mut ex = render(connected(), WINDOW_SIZE);
    ex.update(|s, _| s.chat.set_at_bottom(true));
    assert!(read_reports(&mut ex).is_empty());
}

// Room rows by keyboard ------------------------------------------------------------------------

fn row_key(room: &str) -> String {
    format!("room-{room}")
}

fn key_with(rt: &mut Runtime<RiverApp>, key: Key, mods: rune::Mods) {
    rt.key(KeyEvent { key, mods });
    rt.frame(0.3);
}

/// Tab to the room list's one stop (the open room), then arrow to `want`.
fn focus_room(rt: &mut Runtime<RiverApp>, keys: &[String], want: &str) {
    let at = keys
        .iter()
        .position(|k| *k == rt.state.chat.selected)
        .unwrap();
    let to = keys.iter().position(|k| k == want).unwrap();
    assert!(tab_to(rt, &row_key(&keys[at])));
    for _ in 0..at.abs_diff(to) {
        key(rt, if to > at { Key::Down } else { Key::Up });
    }
    assert_eq!(focused_key(rt), Some(row_key(want)));
}

#[test]
fn tab_reaches_a_room_row_and_enter_or_space_opens_it() {
    for open in [Key::Enter, Key::Text(" ".into())] {
        let mut rt = node_rooms(|_| {});
        let keys = keys_in_order(&rt);
        // The list's one Tab stop is the open room, wherever it is.
        press(&mut rt, &row_key(&keys[2]));
        let at = keys
            .iter()
            .position(|k| *k == rt.state.chat.selected)
            .unwrap();
        assert_eq!(at, 2);
        assert!(
            tab_to(&mut rt, &row_key(&keys[at])),
            "Tab reaches the open room"
        );
        key(&mut rt, Key::Down);
        let target = &keys[at + 1];
        assert_eq!(focused_key(&rt), Some(row_key(target)));
        key(&mut rt, open.clone());
        assert_eq!(&rt.state.chat.selected, target, "{open:?} selects the row");
    }
}

#[test]
fn shift_f10_and_the_menu_key_open_the_menu_of_the_focused_room() {
    for (k, shift) in [(Key::Function(10), true), (Key::ContextMenu, false)] {
        let mut rt = node_rooms(|_| {});
        let keys = keys_in_order(&rt);
        focus_room(&mut rt, &keys, &keys[2]);
        key_with(
            &mut rt,
            k.clone(),
            rune::Mods {
                shift,
                ..Default::default()
            },
        );
        assert_eq!(
            rt.state.chat.room_menu.as_ref().map(|(r, _)| r.clone()),
            Some(keys[2].clone()),
            "{k:?} opens the menu for the focused room"
        );
        press(&mut rt, "room-menu-item0");
        assert_eq!(keys_in_order(&rt)[1], keys[2], "Move up works from it");
    }
}

#[test]
fn clicking_a_room_leaves_focus_where_it_was() {
    let mut rt = node_rooms(|_| {});
    let keys = keys_in_order(&rt);
    let before = focused_key(&rt);
    press(&mut rt, &row_key(&keys[1]));
    assert_eq!(rt.state.chat.selected, keys[1]);
    let after = focused_key(&rt);
    assert!(
        after.as_deref().is_none_or(|k| !k.starts_with("room-")),
        "a click did not focus the row: {before:?} -> {after:?}"
    );
}

#[test]
fn a_global_shortcut_still_works_with_a_room_row_focused() {
    let mut rt = node_rooms(|_| {});
    let keys = keys_in_order(&rt);
    focus_room(&mut rt, &keys, &keys[1]);
    key(&mut rt, Key::Command('k'));
    assert!(
        rt.state.chat.switcher.is_some(),
        "Ctrl+K opens the switcher"
    );
}

#[test]
fn arrows_on_a_focused_room_row_move_focus_without_selecting() {
    let mut rt = node_rooms(|_| {});
    let keys = keys_in_order(&rt);
    let selected = rt.state.chat.selected.clone();
    let at = keys.iter().position(|k| *k == selected).unwrap();
    assert!(tab_to(&mut rt, &row_key(&selected)));
    key(&mut rt, Key::Down);
    assert_eq!(focused_key(&rt), Some(row_key(&keys[at + 1])));
    key(&mut rt, Key::Up);
    assert_eq!(focused_key(&rt), Some(row_key(&keys[at])));
    assert_eq!(rt.state.chat.selected, selected, "arrows do not select");
}

#[test]
fn the_room_menu_opened_by_keyboard_works_by_keyboard_and_returns_focus_to_the_row() {
    let mut rt = node_rooms(|_| {});
    let keys = keys_in_order(&rt);
    focus_room(&mut rt, &keys, &keys[2]);
    key_with(
        &mut rt,
        Key::Function(10),
        rune::Mods {
            shift: true,
            ..Default::default()
        },
    );
    assert!(rt.state.chat.room_menu.is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.state.chat.room_menu.is_none(), "Escape closes the menu");
    assert_eq!(
        focused_key(&rt),
        Some(row_key(&keys[2])),
        "focus returns to the row"
    );

    focus_room(&mut rt, &keys, &keys[2]);
    key_with(&mut rt, Key::ContextMenu, Default::default());
    key(&mut rt, Key::Enter);
    assert_eq!(
        keys_in_order(&rt)[1],
        keys[2],
        "Enter picks the first item, Move up"
    );
}

#[test]
fn a_large_room_virtualizes_history_and_members_without_mounting_every_row() {
    let mut rt = node_rooms(|rooms| {
        let r = &mut rooms[0];
        let member_template = r.members[0].clone();
        let base_member = r.members.iter().map(|m| m.id).max().unwrap_or(0) + 1;
        for i in 0..300u32 {
            let mut m = member_template.clone();
            m.id = base_member + i;
            m.full_id = i64::from(base_member + i);
            m.nickname = format!("Member {i:03}");
            m.role = super::model::Role::Member;
            r.members.push(m);
        }
        let msg_template = r.messages.last().unwrap().clone();
        let base_id = r.messages.iter().map(|m| m.id).max().unwrap_or(0) + 1;
        let base_time = msg_template.time;
        for i in 0..1_000u32 {
            let mut m = msg_template.clone();
            m.key = format!("big-{i}");
            m.id = base_id + i;
            // Alternate single-author bursts and speaker changes.
            m.author = if (i / 10) % 2 == 0 {
                r.members[0].id
            } else {
                r.members[1].id
            };
            m.time = base_time + i + 1;
            m.text = format!("message number {i}");
            m.md = format!("message **number** {i}");
            m.reactions.clear();
            m.reply_to = None;
            r.messages.push(m);
        }
    });
    let mounted_messages = rt
        .elements()
        .into_iter()
        .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with("row-")))
        .count();
    let mounted_members = rt
        .elements()
        .into_iter()
        .filter(|e| {
            e.key.as_deref().is_some_and(|k| {
                k.strip_prefix("member-").is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                })
            })
        })
        .count();
    assert!(
        mounted_messages > 0 && mounted_messages < 160,
        "history should be virtualized, mounted {mounted_messages} message rows out of 1000+"
    );
    assert!(
        mounted_members > 0 && mounted_members < 100,
        "member list should be virtualized, mounted {mounted_members} member rows out of 300+"
    );
    assert!(
        rt.find("row-big-999").is_some(),
        "the newest message is mounted at the bottom"
    );
    assert!(
        rt.find("row-big-0").is_none(),
        "an old offscreen message is not mounted"
    );
    // Typing in the composer keeps history virtualized and updates the draft cleanly.
    let (cx, cy) = rt.find("composer-field").expect("composer");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(1.0 / 60.0);
    key(&mut rt, Key::Text("x".into()));
    assert_eq!(rt.state.chat.composer.text, "x");
    let after_type_messages = rt
        .elements()
        .into_iter()
        .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with("row-")))
        .count();
    assert!(
        after_type_messages < 160,
        "typing should not remount full history: {after_type_messages}"
    );
}

#[test]
fn reply_jump_to_unmounted_message_in_a_large_room_centers_it() {
    let mut rt = node_rooms(|rooms| {
        let r = &mut rooms[0];
        let template = r.messages.last().unwrap().clone();
        let base_id = r.messages.iter().map(|m| m.id).max().unwrap_or(0) + 1;
        let base_time = template.time;
        for i in 0..500u32 {
            let mut m = template.clone();
            m.key = format!("big-{i}");
            m.id = base_id + i;
            m.author = r.members[(i as usize / 3) % 2].id;
            m.time = base_time + i + 1;
            m.text = format!("large room line {i}");
            m.md = m.text.clone();
            m.reactions.clear();
            m.reply_to = None;
            r.messages.push(m);
        }
        // `big-49` is index 1 inside `group-big-48` (`[big-48, big-49]`), so `first != msg`
        // and `apply_reveal` must resolve `history_group_for` to reach the unmounted virtual row.
        let target = r
            .messages
            .iter()
            .find(|m| m.key == "big-49")
            .unwrap()
            .clone();
        let mut reply = template;
        reply.key = "big-reply".into();
        reply.id = base_id + 500;
        reply.time = base_time + 501;
        reply.text = "replying way back".into();
        reply.md = reply.text.clone();
        reply.reactions.clear();
        reply.reply_to = Some(super::ReplyTo {
            message: target.id,
            author: target.author,
            preview: super::model::preview(&target.text, 100),
        });
        r.messages.push(reply);
    });
    assert!(
        rt.find("row-big-49").is_none(),
        "target starts unmounted in the virtualized history"
    );
    let (x, y) = rt.find("msg-big-reply/reply").expect("reply strip");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    for _ in 0..10 {
        let mut again = false;
        rt.update(|s, tx| again = s.chat.apply_reveal(tx));
        for _ in 0..10 {
            rt.frame(1.0 / 60.0);
        }
        if !again {
            break;
        }
    }
    let scope = format!("history-scroll-{}", rt.state.chat.selected);
    let view = rt.presented(&scope).expect("history viewport").0;
    let target = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("row-big-49"))
        .expect("target row is now mounted");
    let center = target.rect[1] + target.rect[3] / 2.0;
    let mid = view[1] + view[3] / 2.0;
    assert!(
        (center - mid).abs() < 6.0,
        "big-49 is centred after jumping from unmounted: centre {center}, mid {mid}"
    );
}

#[test]
fn a_large_dm_thread_virtualizes_and_updates_invite_cards_live() {
    let mut rt = node_rooms(|_| {});
    let room_key = rt.state.chat.room().unwrap().key.clone();
    let peer = rt
        .state
        .chat
        .room()
        .unwrap()
        .members
        .iter()
        .find(|m| m.id != rt.state.chat.room().unwrap().me)
        .unwrap();
    let uid = peer.full_id.to_string();
    let peer_name = peer.nickname.clone();
    let invite_key = "0123456789abcdef0123456789abcdef".to_owned();
    let t0 = 1_700_000_000u64;
    let mut messages = Vec::with_capacity(121);
    for i in 0..120u64 {
        messages.push(super::dm_model::DmMessage {
            key: format!("dm-{i}"),
            outgoing: (i / 4) % 2 == 1,
            timestamp: t0 + i * 60,
            body: super::dm_model::DmBody::Text(format!("dm line {i}")),
            pending: None,
        });
    }
    messages.push(super::dm_model::DmMessage {
        key: invite_key.clone(),
        outgoing: false,
        timestamp: t0 + 120 * 60,
        body: super::dm_model::DmBody::Invite {
            room: "chess-club".into(),
            room_label: "Chess Club".into(),
            note: Some("come play".into()),
        },
        pending: None,
    });
    let thread = super::dm_model::DmThread {
        room: room_key.clone(),
        room_name: "Town Square".into(),
        peer_key: uid.clone(),
        peer: crate::rooms::dm::peer_from_key(&uid).unwrap(),
        peer_name,
        peer_is_member: true,
        messages,
        last_ts: t0 + 120 * 60,
        last_inbound_ts: t0 + 120 * 60,
        last_inbound_signed: t0 + 120 * 60,
    };
    let snap = super::dm_model::DmSnapshot {
        threads: vec![thread.into()],
        room_keys: vec![room_key.clone()],
        hydrated: true,
        ..Default::default()
    };
    rt.update(move |s, _| s.chat.apply_dms(snap));
    let rk = room_key.clone();
    let u = uid.clone();
    rt.update(move |s, _| assert!(s.chat.open_dm(&rk, &u)));
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
    }
    let mounted = rt
        .elements()
        .into_iter()
        .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with("dm-row-")))
        .count();
    assert!(
        mounted > 0 && mounted < 100,
        "DM thread should be virtualized, mounted {mounted} rows out of 121"
    );
    assert!(
        rt.find("dm-row-dm-0").is_none(),
        "oldest DM row is unmounted"
    );
    let accept_key = format!("dm-invite-accept-{invite_key}");
    let (ax, ay) = rt
        .find(&accept_key)
        .expect("invite Accept button is mounted at bottom");
    rt.pointer_down(ax, ay);
    rt.pointer_up(ax, ay);
    rt.frame(0.1);
    rt.frame(0.1);
    assert!(
        rt.elements()
            .into_iter()
            .filter_map(|e| e.text)
            .any(|t| t.contains("Joining")),
        "invite card inside virtualized DM thread updates live without stale memo reuse"
    );
}

/// The dark theme softens message text (#d4d4d8) and keeps names and other text at #f0f0f2; the
/// light theme draws both the same.
#[test]
fn message_text_is_softer_than_names_in_the_dark_theme_only() {
    use super::style::Mode;
    struct RestoreDark;
    impl Drop for RestoreDark {
        fn drop(&mut self) {
            super::style::set_dark(true);
        }
    }
    let _restore_dark = RestoreDark;
    let mut rt = node_rooms(|rooms| {
        let r = &mut rooms[0];
        let template = r.messages.last().unwrap().clone();
        let other = r.members.iter().find(|m| m.id != r.me).unwrap().id;
        r.messages.clear();
        r.joins.clear();
        for (i, (author, text, md)) in [
            (other, "plain from them", ""),
            (r.me, "plain from me", ""),
            (other, "marked from them", "marked from **them**"),
            (r.me, "marked from me", "marked from **me**"),
            (other, "a table", "| table header |\n|---|\n| table cell |"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut m = template.clone();
            m.key = format!("soft-{i}");
            m.id = template.id + 1 + i as u32;
            m.author = author;
            m.time = template.time + i as u32;
            m.text = text.into();
            m.md = md.into();
            m.reactions.clear();
            m.reply_to = None;
            r.messages.push(m);
        }
    });
    let color_of = |rt: &Runtime<RiverApp>, text: &str| {
        let found: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| e.text.as_deref() == Some(text))
            .map(|e| e.text_color.expect("text has a colour"))
            .collect();
        assert_eq!(found.len(), 1, "{text:?} is drawn once");
        found[0]
    };
    let other_name = {
        let r = rt.state.chat.room().unwrap();
        r.members
            .iter()
            .find(|m| m.id != r.me)
            .unwrap()
            .nickname
            .clone()
    };
    for (mode, message, name) in [
        (Mode::Dark, "#d4d4d8", "#f0f0f2"),
        (Mode::Light, "#1a1a1a", "#1a1a1a"),
    ] {
        rt.update(|s, _| s.chat.set_theme(mode));
        // Colours fade from one theme to the other.
        settle(&mut rt);
        let message = rune::color::hex(message).unwrap();
        for text in [
            "plain from them",
            "plain from me",
            "marked from them",
            "marked from me",
            "table header",
            "table cell",
        ] {
            assert_eq!(color_of(&rt, text), message, "{mode:?}: {text}");
        }
        let name_color = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.text.as_deref() == Some(other_name.as_str())
                    && e.text_style
                        .as_ref()
                        .is_some_and(|t| t.size == super::style::NAME.size)
            })
            .and_then(|e| e.text_color)
            .expect("the sender's name is drawn");
        assert_eq!(
            name_color,
            rune::color::hex(name).unwrap(),
            "{mode:?}: name"
        );
    }
}

#[test]
fn theme_toggle_and_authority_switch_invalidate_memoized_and_virtualized_rows() {
    struct RestoreDark;
    impl Drop for RestoreDark {
        fn drop(&mut self) {
            super::style::set_dark(true);
        }
    }
    let _restore_dark = RestoreDark;
    const SAMPLE_ID: &str = "UDzGbcWrKN748tYbhvbPCCCQrZc9r9xkN3tUuun5Rts";
    let _guard = crate::address::use_authority_in_test("127.0.0.1:7509");
    let mut rt = node_rooms(|rooms| {
        let r = &mut rooms[0];
        let template = r.messages.last().unwrap().clone();
        let base_id = r.messages.iter().map(|m| m.id).max().unwrap_or(0) + 1;
        let base_time = template.time;
        r.messages.clear();
        r.joins.clear();
        for i in 0..120u32 {
            let mut m = template.clone();
            m.key = format!("theme-{i}");
            m.id = base_id + i;
            m.author = r.members[0].id;
            m.time = base_time + i + 1;
            m.text = format!("check [Atlas](/v1/contract/web/{SAMPLE_ID}/) line {i}");
            m.md = m.text.clone();
            m.reactions.clear();
            m.reply_to = None;
            r.messages.push(m);
        }
    });
    let text_color_of = |rt: &Runtime<RiverApp>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .and_then(|e| e.text_color)
            .expect("element with text_color")
    };
    let click_link = |rt: &mut Runtime<RiverApp>, url: &str| {
        let link = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.key.as_deref() == Some(url)
                    && e.rect[2] > 1.0
                    && e.rect[3] > 1.0
                    && e.rect[1] >= 120.0
                    && e.rect[1] + e.rect[3] <= 640.0
            })
            .unwrap_or_else(|| panic!("expected on-screen rendered link {url}"));
        let (x, y) = (
            link.rect[0] + link.rect[2] / 2.0,
            link.rect[1] + link.rect[3] / 2.0,
        );
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.1);
        // Advance past Rune's double-click window so a second click on the same link
        // position (after switching authority) is a single click, not a double-click word
        // selection (anomalyco/rune#2389).
        rt.frame(rt.double_click_interval + 0.1);
        rt.take_url_requests()
    };

    // Switch theme dark -> light and verify mounted memoized timestamp updates its palette color.
    let dark_color = text_color_of(&rt, "time-theme-119");
    rt.update(|s, _| s.chat.set_theme(super::style::Mode::Light));
    rt.frame(1.0 / 60.0);
    let light_color = text_color_of(&rt, "time-theme-119");
    assert_ne!(
        dark_color, light_color,
        "memoized history row must repaint with light palette when theme toggles"
    );
    // First scroll slightly off bottom so `on_at_bottom(false)` fires and settles before testing
    // scroll-only remounts; otherwise the first wheel tick would run `view()` and reset `DARK`.
    let scope = format!("history-scroll-{}", rt.state.chat.selected);
    let (hx, hy) = rt.find(&scope).expect("history scroll pane");
    rt.wheel(hx, hy, 200.0);
    settle(&mut rt);
    assert!(
        !rt.state.chat.at_bottom && rt.find("time-theme-0").is_none(),
        "already scrolled off bottom while theme-0 is still unmounted"
    );
    // Now poison thread-local DARK before every wheel tick (which skips `view()`), proving
    // `build_history_row`'s `st::set_dark(dark)` restores the light palette on scroll-only remounts.
    for _ in 0..40 {
        if rt.find("time-theme-0").is_some() {
            break;
        }
        super::style::set_dark(true);
        rt.wheel(hx, hy, 2000.0);
        rt.frame(1.0 / 60.0);
    }
    let top_light_color = text_color_of(&rt, "time-theme-0");
    assert_eq!(
        top_light_color, light_color,
        "scroll-remounted virtual row must use the active light palette without re-running view()"
    );

    // Verify rendered Freenet link targets the initial authority (127.0.0.1:7509).
    let old_url = format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/");
    let new_url = format!("http://127.0.0.1:9999/v1/contract/web/{SAMPLE_ID}/");
    assert_eq!(click_link(&mut rt, &old_url), vec![old_url.clone()]);

    // Switch node authority WITHOUT bumping rooms_rev and verify RENDER_PREP_CACHE + memoized rows
    // rewrite rendered links to the new authority.
    drop(_guard);
    let _guard2 = crate::address::use_authority_in_test("127.0.0.1:9999");
    rt.update(|_, _| {});
    rt.frame(1.0 / 60.0);
    assert!(
        rt.elements()
            .into_iter()
            .all(|e| e.key.as_deref() != Some(old_url.as_str())),
        "stale 127.0.0.1:7509 link target must not remain mounted after authority switch"
    );
    assert_eq!(click_link(&mut rt, &new_url), vec![new_url.clone()]);

    // Scroll back to bottom (remounting unmounted rows) and verify those rows also target 9999.
    rt.update(move |_, tx| tx.scroll_to_bottom(scope));
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(click_link(&mut rt, &new_url), vec![new_url]);
}

#[test]
fn commit_zoom_on_virtualized_room_and_dm_preserves_scroll_and_avoids_motion() {
    let mut rt = node_rooms(|rooms| {
        let r = &mut rooms[0];
        let template = r.messages.last().unwrap().clone();
        let base_id = r.messages.iter().map(|m| m.id).max().unwrap_or(0) + 1;
        let base_time = template.time;
        r.messages.clear();
        r.joins.clear();
        for i in 0..120u32 {
            let mut m = template.clone();
            m.key = format!("zmsg-{i}");
            m.id = base_id + i;
            m.time = base_time + i + 1;
            m.text = format!("zoom virtualized message {i} with enough text to wrap cleanly");
            m.md = m.text.clone();
            m.reactions.clear();
            m.reply_to = None;
            r.messages.push(m);
        }
    });
    let zoom_key = |rt: &mut Runtime<RiverApp>, c: char| {
        rt.key(KeyEvent {
            key: Key::Command(c),
            mods: rune::Mods {
                cmd: true,
                ctrl: !cfg!(target_os = "macos"),
                logo: cfg!(target_os = "macos"),
                ..rune::Mods::default()
            },
        });
        rt.frame(1.0 / 60.0);
    };
    // Measure layout width (`target[2]`, i.e. `local.w`), which is what Rune's `WidthHold::rewrap`
    // compares, rather than zoom-scaled screen `rect[2]`.
    let width_of = |rt: &Runtime<RiverApp>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .map(|e| e.target[2])
            .unwrap_or_else(|| panic!("expected element {key}"))
    };
    let moving_paths = |rt: &Runtime<RiverApp>| -> Vec<String> {
        rt.elements()
            .into_iter()
            .filter(|e| e.moving)
            .map(|e| e.path)
            .collect()
    };

    // Pinned at bottom in a virtualized room: zoom shrinks history layout width and finishes on frame 1.
    settle(&mut rt);
    assert!(rt.state.chat.at_bottom, "starts pinned at bottom");
    let w_before = width_of(&rt, "history");
    zoom_key(&mut rt, '=');
    let w_after = width_of(&rt, "history");
    assert!(
        w_after < w_before - 1.0,
        "room zoom must actually shrink history layout width to exercise WidthHold ({w_before} -> {w_after})"
    );
    let moving = moving_paths(&rt);
    assert!(
        moving.is_empty(),
        "virtualized room zoom while pinned should leave no moving elements after 1 frame: {moving:?}"
    );
    assert!(
        rt.state.chat.at_bottom,
        "virtualized room stays pinned at bottom after zoom"
    );

    // Scrolled up in a virtualized room: zoom shrinks layout width and preserves scroll with zero motion.
    let scope = format!("history-scroll-{}", rt.state.chat.selected);
    rt.update({
        let scope = scope.clone();
        move |_, tx| tx.scroll_to_y(scope, 0.0)
    });
    settle(&mut rt);
    assert!(
        !rt.state.chat.at_bottom,
        "room should report unpinned after scrolling to top"
    );
    let w_before = width_of(&rt, "history");
    zoom_key(&mut rt, '=');
    let w_after = width_of(&rt, "history");
    assert!(
        w_after < w_before - 1.0,
        "scrolled-up room zoom must shrink history layout width ({w_before} -> {w_after})"
    );
    let moving = moving_paths(&rt);
    assert!(
        moving.is_empty(),
        "virtualized room zoom while scrolled up should leave no moving elements after 1 frame: {moving:?}"
    );
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        !rt.state.chat.at_bottom,
        "zoom while scrolled up must not re-pin virtualized room to bottom"
    );
    assert!(
        visible(&rt, "row-zmsg-0"),
        "top message remains visible after zoom while scrolled up"
    );

    // Reset zoom and verify virtualized DM thread zoom both pinned and scrolled up.
    zoom_key(&mut rt, '0');
    let room_key = rt.state.chat.rooms()[0].key.clone();
    let room_name = rt.state.chat.rooms()[0].name.clone();
    let peer = rt.state.chat.rooms()[0]
        .members
        .iter()
        .find(|m| m.id != rt.state.chat.rooms()[0].me)
        .unwrap();
    let uid = peer.full_id.to_string();
    let peer_name = peer.nickname.clone();
    let t0 = 1_700_000_000u64;
    let make_thread = |range: std::ops::Range<u64>| {
        let messages: Vec<super::dm_model::DmMessage> = range
            .clone()
            .map(|i| super::dm_model::DmMessage {
                key: format!("zdm-{i}"),
                outgoing: i % 2 == 0,
                timestamp: t0 + i * 60,
                body: super::dm_model::DmBody::Text(format!("zoom virtualized DM {i}")),
                pending: None,
            })
            .collect();
        let last = range.end.saturating_sub(1);
        super::dm_model::DmThread {
            room: room_key.clone(),
            room_name: room_name.clone(),
            peer_key: uid.clone(),
            peer: crate::rooms::dm::peer_from_key(&uid).unwrap(),
            peer_name: peer_name.clone(),
            peer_is_member: true,
            messages,
            last_ts: t0 + last * 60,
            last_inbound_ts: t0 + last * 60,
            last_inbound_signed: t0 + last * 60,
        }
    };
    let snap = super::dm_model::DmSnapshot {
        threads: vec![make_thread(0..120).into()],
        room_keys: vec![room_key.clone()],
        hydrated: true,
        ..Default::default()
    };
    rt.update(move |s, _| s.chat.apply_dms(snap));
    rt.update({
        let rk = room_key.clone();
        let u = uid.clone();
        move |s, _| assert!(s.chat.open_dm(&rk, &u))
    });
    settle(&mut rt);
    assert!(rt.state.chat.dm.at_bottom, "DM starts pinned at bottom");
    // DM pane has no members sidebar, so zoom past 100% until `dm-history` layout width
    // (`target[2]`) shrinks below `COLUMN_MAX_W` (688px), genuinely exercising `WidthHold::rewrap`.
    let mut dm_shrank = false;
    for _ in 0..8 {
        let w_before = width_of(&rt, "dm-history");
        zoom_key(&mut rt, '=');
        let w_after = width_of(&rt, "dm-history");
        let moving = moving_paths(&rt);
        assert!(
            moving.is_empty(),
            "virtualized DM zoom while pinned should leave no moving elements after 1 frame: {moving:?}"
        );
        if w_after < w_before - 1.0 {
            dm_shrank = true;
            break;
        }
    }
    assert!(
        dm_shrank,
        "DM zoom test must actually shrink dm-history layout width to exercise WidthHold"
    );
    let dm_scope = format!("dm-scroll-{room_key}-{uid}");
    rt.update({
        let dm_scope = dm_scope.clone();
        move |_, tx| tx.scroll_to_y(dm_scope, 0.0)
    });
    settle(&mut rt);
    assert!(!rt.state.chat.dm.at_bottom, "DM scrolled to top");
    // Re-selecting the already-open scrolled-up DM thread must not reset `at_bottom` to `true`.
    rt.update({
        let rk = room_key.clone();
        let u = uid.clone();
        move |s, _| assert!(s.chat.open_dm(&rk, &u))
    });
    assert!(
        !rt.state.chat.dm.at_bottom,
        "re-opening the already-open scrolled-up DM must preserve at_bottom == false"
    );
    let w_before = width_of(&rt, "dm-history");
    zoom_key(&mut rt, '=');
    let w_after = width_of(&rt, "dm-history");
    assert!(
        w_after < w_before - 1.0,
        "scrolled-up DM zoom must shrink dm-history layout width ({w_before} -> {w_after})"
    );
    let moving = moving_paths(&rt);
    assert!(
        moving.is_empty(),
        "virtualized DM zoom while scrolled up should leave no moving elements after 1 frame: {moving:?}"
    );
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        !rt.state.chat.dm.at_bottom,
        "zoom while scrolled up must not re-pin virtualized DM to bottom"
    );
    assert!(
        visible(&rt, "dm-row-zdm-0"),
        "top DM row remains visible after zoom while scrolled up"
    );

    // Constant-length sliding-window DM eviction (evicting zdm-0, appending zdm-120): dropping
    // `history_cache` must advance `virtual_rows_version` monotonically so Rune replaces stale
    // keys rather than colliding on version 1.
    assert!(
        rt.state.chat.dm.has_cached_history(),
        "open DM thread populates history_cache"
    );
    let shifted_snap = super::dm_model::DmSnapshot {
        threads: vec![make_thread(1..121).into()],
        room_keys: vec![room_key.clone()],
        hydrated: true,
        ..Default::default()
    };
    rt.update(move |s, _| s.chat.apply_dms(shifted_snap));
    assert!(
        !rt.state.chat.dm.has_cached_history(),
        "apply_dms drops history_cache immediately when a DM plaintext message is evicted/purged"
    );
    rt.update(move |_, tx| tx.scroll_to_bottom(dm_scope));
    settle(&mut rt);
    assert!(
        visible(&rt, "dm-group-zdm-120") && visible(&rt, "dm-row-zdm-120"),
        "new virtual row key and message mount cleanly after constant-length DM eviction without keys_version collision"
    );

    // Purging all messages in the open DM thread drops `dm.history_cache` immediately on apply.
    assert!(rt.state.chat.dm.has_cached_history());
    let empty_snap = super::dm_model::DmSnapshot {
        threads: Vec::new(),
        room_keys: vec![room_key],
        hydrated: true,
        ..Default::default()
    };
    rt.update(move |s, _| s.chat.apply_dms(empty_snap));
    assert!(
        !rt.state.chat.dm.has_cached_history(),
        "purging DM thread must drop cached DmHistoryPlan plaintext immediately in apply_dms"
    );
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.chat.dm.has_cached_history());
}

#[test]
fn crossing_the_history_virtualization_threshold_preserves_messages() {
    let mut rt = node_rooms(|rooms| {
        let r = &mut rooms[0];
        let template = r.messages.last().unwrap().clone();
        let base_id = r.messages.iter().map(|m| m.id).max().unwrap_or(0) + 1;
        let base_time = template.time;
        for i in 0..65u32 {
            let mut m = template.clone();
            m.key = format!("thr-{i}");
            m.id = base_id + i;
            m.time = base_time + i + 1;
            m.text = format!("threshold line {i}");
            m.md = m.text.clone();
            m.reactions.clear();
            m.reply_to = None;
            r.messages.push(m);
        }
    });
    assert!(
        rt.find("row-thr-0").is_some(),
        "oldest message is eagerly mounted at <= 80 items"
    );
    assert!(rt.find("row-thr-64").is_some());
    // Cross from <= 80 into > 80 (virtualized).
    rt.update(|s, _| {
        s.chat.edit_rooms(|rooms| {
            let r = &mut rooms[0];
            let template = r.messages.last().unwrap().clone();
            let base_id = r.messages.iter().map(|m| m.id).max().unwrap_or(0) + 1;
            let base_time = template.time;
            for i in 65..100u32 {
                let mut m = template.clone();
                m.key = format!("thr-{i}");
                m.id = base_id + i;
                m.time = base_time + i + 1;
                m.text = format!("threshold line {i}");
                m.md = m.text.clone();
                r.messages.push(m);
            }
        });
    });
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        rt.find("row-thr-0").is_none(),
        "oldest message is unmounted once crossing above the virtualization threshold"
    );
    assert!(
        visible(&rt, "row-thr-99"),
        "newest message stays visible after crossing above the virtualization threshold"
    );
    // Shrink back below <= 80 (non-virtualized).
    rt.update(|s, _| {
        s.chat.edit_rooms(|rooms| {
            rooms[0].messages.truncate(50);
        });
    });
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        rt.find("row-thr-0").is_some(),
        "oldest message remounts eagerly after shrinking back below the virtualization threshold"
    );
    let last_key = rt
        .state
        .chat
        .room()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .key
        .clone();
    assert!(
        visible(&rt, &format!("row-{last_key}")),
        "newest message stays visible after shrinking back below the virtualization threshold"
    );
}

#[test]
fn a_pruned_newcomer_sees_what_their_next_message_does_and_can_cancel_the_proof() {
    use super::model::Rejoin;
    let note = "The room keeps a limited number of newcomers and their recent messages, and \
                newer activity pushed yours out. Your next message rejoins after a short proof \
                of work.";
    let mut rt = node_rooms(|rooms| {
        for r in rooms {
            r.rejoin = Some(Rejoin {
                note: note.into(),
                proof: None,
                waiting: Vec::new(),
                first: false,
            });
        }
    });
    assert!(shows(&rt, note));
    assert!(rt.find("rejoin-cancel").is_none(), "nothing to cancel yet");
    // A reply still says what it replies to, under the note.
    let theirs = message_of(&rt, false);
    rt.state.chat.start_reply(&theirs);
    rt.invalidate();
    rt.frame(0.5);
    assert!(rt.find("replying").is_some(), "the reply bar shows");
    assert!(shows(&rt, note));
    // The composer still takes text: the message is what rejoins.
    rt.state.chat.composer.replace_text("back");
    assert!(rt.state.chat.send());
    rt.state.chat.outgoing.clear();

    // Every state of the proof shows what waits for it, what it is doing, and Cancel.
    use super::model::Proof;
    for (i, (proof, says)) in [
        (Proof::Starting, "Rejoining: proving you are not a bot"),
        (
            Proof::Paused(17),
            "paused until River reconnects: about 17% done",
        ),
        (
            Proof::BehindAnotherRoom,
            "Rejoining starts when another room finishes rejoining",
        ),
        (Proof::WaitingForConnection, "starts once River reconnects"),
        (
            Proof::Working(42),
            "Rejoining: proving you are not a bot (about 42%)",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        for r in &mut rt.state.chat.rooms {
            r.rejoin = Some(Rejoin {
                note: note.into(),
                proof: Some(proof),
                waiting: vec!["back".into(), "Your reaction".into()],
                first: false,
            });
        }
        rt.invalidate();
        rt.frame(1.0 + i as f64);
        assert!(shows(&rt, says), "{proof:?}");
        assert!(shows(&rt, "Waiting to send: back"), "{proof:?}");
        assert!(shows(&rt, "Waiting to send: Your reaction"), "{proof:?}");
        assert!(rt.find("rejoin-cancel").is_some(), "{proof:?}");
    }
    press(&mut rt, "rejoin-cancel");
    assert!(
        rt.state
            .chat
            .outgoing
            .iter()
            .any(|c| c.action == Action::CancelRejoin),
        "{:?}",
        rt.state.chat.outgoing
    );
}

#[test]
fn the_owner_of_an_open_public_room_can_toggle_list_in_discover_immediately() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(
        rt.find("details-list-in-discover-checkbox").is_none(),
        "hidden when Anyone can join is off"
    );

    // Open the room as the node would show it.
    show_owned(&mut rt, |r| {
        r.details.open = true;
        r.details.listed = false;
    });
    assert!(rt.find("details-list-in-discover-checkbox").is_some());
    assert!(shows(
        &rt,
        crate::rooms::open_admission::LIST_IN_DISCOVER_NOTE
    ));

    // Clicking toggles immediately without confirmation.
    press(&mut rt, "details-list-in-discover-checkbox");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    assert_eq!(sent.len(), 1);
    let Action::SetRoomDetails { edit } = &sent[0].action else {
        panic!("a details change, not {:?}", sent[0].action);
    };
    assert_eq!(
        *edit,
        crate::rooms::outbox::ConfigEdit {
            listed: Some(true),
            ..Default::default()
        }
    );

    // Room reflects listed=true; clicking again sends listed=false.
    show_owned(&mut rt, |r| r.details.listed = true);
    press(&mut rt, "details-list-in-discover-checkbox");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    let Some(Action::SetRoomDetails { edit }) = sent.last().map(|c| &c.action) else {
        panic!("a details change");
    };
    assert_eq!(edit.listed, Some(false));

    // Closing the room hides List in Discover.
    show_owned(&mut rt, |r| {
        r.details.open = false;
        r.details.listed = false;
    });
    assert!(rt.find("details-list-in-discover-checkbox").is_none());
}

/// The owner of a public room has "Anyone can join" in the room details, as in the web UI;
/// ticking it asks first, and confirming sends the change on its own, with the dialog open.
#[test]
fn the_owner_of_a_public_room_can_open_it_to_anyone_and_close_it_again() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(
        rt.find("details-anyone-can-join-checkbox").is_some(),
        "the owner of a public room has the control"
    );
    press(&mut rt, "details-anyone-can-join-checkbox");
    assert!(rt.find("details-anyone-can-join-confirm").is_some());
    assert!(shows(&rt, "fill the newcomer slots with spam"));
    assert!(rt.state.chat.outgoing.is_empty(), "nothing is signed yet");
    // Cancel withdraws the question.
    press(&mut rt, "details-anyone-can-join-cancel");
    assert!(rt.find("details-anyone-can-join-confirm").is_none());
    assert!(rt.state.chat.outgoing.is_empty());
    press(&mut rt, "details-anyone-can-join-checkbox");
    press(&mut rt, "details-anyone-can-join-confirm-button");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    assert_eq!(sent.len(), 1);
    let Action::SetRoomDetails { edit } = &sent[0].action else {
        panic!("a details change, not {:?}", sent[0].action);
    };
    assert_eq!(
        *edit,
        crate::rooms::outbox::ConfigEdit {
            admission: Some(true),
            ..Default::default()
        },
        "only the admission goes, not the fields Save sends"
    );
    assert!(rt.find("room-details-dialog").is_some(), "the dialog stays");

    // The room shows it open: closing is offered, with the web UI's words.
    rt.state.chat.details = None;
    let mut rooms = rt.state.chat.rooms().to_vec();
    let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
    r.details.open = true;
    rt.state
        .chat
        .show_node_rooms(rooms, None, LinkStatus::Live, 29_000_000);
    rt.state.chat.select(OWNED);
    redraw_now(&mut rt);
    press(&mut rt, "room-title");
    assert!(shows(
        &rt,
        "Anyone can join by solving a small proof-of-work puzzle"
    ));
    press(&mut rt, "details-anyone-can-join-checkbox");
    assert!(shows(&rt, "Turning this off removes the newcomers"));
    press(&mut rt, "details-anyone-can-join-confirm-button");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    let Some(Action::SetRoomDetails { edit }) = sent.last().map(|c| &c.action) else {
        panic!("a details change");
    };
    assert_eq!(edit.admission, Some(false));
}

/// Members never see the control, and the owner of a private room sees it only while the room
/// has a policy, so it can be closed.
#[test]
fn anyone_can_join_is_for_the_owner_of_a_public_room_or_to_close_one() {
    let mut rt = render(from_node("town-square"), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("room-details-dialog").is_some());
    assert!(
        rt.find("details-anyone-can-join-checkbox").is_none(),
        "not to a member"
    );

    for (open, offered) in [(false, false), (true, true)] {
        let mut state = connected();
        let mut rooms = super::example::data().rooms;
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.private = true;
        r.details.open = open;
        r.details.open_unused = open;
        state
            .chat
            .show_node_rooms(rooms, None, LinkStatus::Live, 29_000_000);
        state.chat.select(OWNED);
        let mut rt = render(state, WINDOW_SIZE);
        press(&mut rt, "room-title");
        assert!(rt.find("room-details-dialog").is_some());
        assert!(rt.find("details-anyone-can-join-checkbox").is_none());
        assert_eq!(
            rt.find("details-anyone-can-join-remove").is_some(),
            offered,
            "a private room with a policy: {open}"
        );
    }
}

/// A private room's policy lets nobody in, so it is not described as "Anyone can join": it is
/// said to be unused, and removing it is one click, asked nothing (it changes nobody's access).
#[test]
fn a_private_rooms_unused_policy_is_said_to_be_unused_and_removed() {
    let mut state = connected();
    let mut rooms = super::example::data().rooms;
    let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
    r.private = true;
    r.details.open = true;
    r.details.open_unused = true;
    state
        .chat
        .show_node_rooms(rooms, None, LinkStatus::Live, 29_000_000);
    state.chat.select(OWNED);
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(shows(&rt, super::details::UNUSED_POLICY));
    assert!(!shows(&rt, "Anyone can join by solving"));
    assert!(!shows(&rt, "Turning this off"));
    press(&mut rt, "details-anyone-can-join-remove");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    assert_eq!(sent.len(), 1);
    let Action::SetRoomDetails { edit } = &sent[0].action else {
        panic!("a details change, not {:?}", sent[0].action);
    };
    assert_eq!(edit.admission, Some(false));
    assert!(rt.find("details-anyone-can-join-confirm").is_none());
    // Sent: not again until the room shows it.
    press(&mut rt, "details-anyone-can-join-remove");
    assert!(rt.state.chat.outgoing.is_empty());
    assert!(shows(&rt, super::details::ADMISSION_WAIT));
}

/// The rooms after `edit` to the owned room, shown to the open dialog as the node would.
fn show_owned(rt: &mut Runtime<RiverApp>, edit: impl FnOnce(&mut super::model::Room)) {
    let mut rooms = rt.state.chat.rooms().to_vec();
    edit(rooms.iter_mut().find(|r| r.key == OWNED).unwrap());
    rt.state
        .chat
        .show_node_rooms(rooms, None, LinkStatus::Live, 29_000_000);
    redraw_now(rt);
}

/// A question the room comes to answer (another device opened it) is withdrawn for good: when
/// the room is closed again the question does not come back by itself, one click from undoing
/// what the other device did.
#[test]
fn a_question_the_room_answers_is_withdrawn() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-anyone-can-join-checkbox");
    assert!(rt.find("details-anyone-can-join-confirm").is_some());
    show_owned(&mut rt, |r| r.details.open = true);
    assert_eq!(rt.state.chat.details.as_ref().unwrap().admission_ask, None);
    assert!(rt.find("details-anyone-can-join-confirm").is_none());
    show_owned(&mut rt, |r| r.details.open = false);
    assert_eq!(rt.state.chat.details.as_ref().unwrap().admission_ask, None);
    assert!(rt.find("details-anyone-can-join-confirm").is_none());
    assert!(rt.state.chat.outgoing.is_empty());
}

/// Opening the room raises its ban list: a limit field the owner has not typed in follows the
/// room, so a later Save cannot send the old value back.
#[test]
fn the_limits_follow_an_open_the_owner_did_not_type_over() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    const BANS: usize = 3;
    let bans = rt.state.chat.room().unwrap().details.limits.max_user_bans;
    let members = rt.state.chat.room().unwrap().details.limits.max_members;
    assert_eq!(
        super::details::limit_values(&rt.state.chat.room().unwrap().details.limits)[BANS],
        bans
    );
    // The owner typed over the member cap; the ban list is untouched.
    let typed = (members + 7).to_string();
    rt.state.chat.details.as_mut().unwrap().limits[0] = rune::TextEdit::new(typed.clone());
    let raised = bans.max(crate::rooms::open_admission::MIN_USER_BANS_WHEN_OPEN) + 1;
    show_owned(&mut rt, |r| {
        r.details.open = true;
        r.details.limits.max_user_bans = raised;
        r.details.limits.max_members = members + 1;
    });
    let form = rt.state.chat.details.as_ref().unwrap();
    assert_eq!(
        form.limits[BANS].text,
        raised.to_string(),
        "the ban list follows"
    );
    assert_eq!(form.limits[0].text, typed, "what the owner typed is kept");
}

/// Save with nothing changed closes the dialog and sends nothing.
#[test]
fn save_with_nothing_changed_closes_the_dialog() {
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(rt.find("room-details-dialog").is_some());
    press(&mut rt, "details-save");
    assert!(rt.find("room-details-dialog").is_none());
    assert!(rt.state.chat.outgoing.is_empty());
}

/// The owner of a private room whose secret has not arrived here cannot edit its details, but
/// can still remove an unused open-admission policy: that seals nothing.
#[test]
fn an_unused_policy_is_removed_without_the_rooms_secret() {
    let mut state = connected();
    let mut rooms = super::example::data().rooms;
    let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
    r.private = true;
    r.details.open = true;
    r.details.open_unused = true;
    r.details.editable =
        super::model::Editable::Blocked(crate::rooms::room::NO_SECRET_TO_EDIT.into());
    state
        .chat
        .show_node_rooms(rooms, None, LinkStatus::Live, 29_000_000);
    state.chat.select(OWNED);
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "room-title");
    assert!(
        rt.find("details-save").is_none(),
        "nothing else is editable"
    );
    assert!(rt.find("details-anyone-can-join-blocked").is_none());
    press(&mut rt, "details-anyone-can-join-remove");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    let Some(Action::SetRoomDetails { edit }) = sent.last().map(|c| &c.action) else {
        panic!("a details change");
    };
    assert_eq!(edit.admission, Some(false));

    // Any other block, or a private room with no policy to remove, offers nothing.
    for (policy, why) in [
        (true, crate::rooms::room::NO_KEY_TO_EDIT),
        (false, crate::rooms::room::NO_SECRET_TO_EDIT),
    ] {
        let mut state = connected();
        let mut rooms = super::example::data().rooms;
        let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
        r.private = true;
        r.details.open = policy;
        r.details.open_unused = policy;
        r.details.editable = super::model::Editable::Blocked(why.into());
        state
            .chat
            .show_node_rooms(rooms, None, LinkStatus::Live, 29_000_000);
        state.chat.select(OWNED);
        let mut rt = render(state, WINDOW_SIZE);
        press(&mut rt, "room-title");
        assert!(rt.find("details-anyone-can-join-remove").is_none(), "{why}");
        assert!(
            rt.find("details-anyone-can-join-checkbox").is_none(),
            "{why}"
        );
    }
}

/// The question says why it cannot be confirmed: a change on its way, waiting to be retried,
/// being saved, or an open already sent; or the question about leaving.
#[test]
fn anyone_can_join_says_why_it_waits() {
    type Prep = fn(&mut Runtime<RiverApp>);
    let cases: [(&str, Prep, &str); 5] = [
        (
            "failed",
            |rt| {
                show_owned(rt, |r| {
                    r.details.pending = Some(Pending {
                        entry: 7,
                        failed: Some("refused".into()),
                        retry: true,
                    })
                })
            },
            super::details::ADMISSION_WAIT,
        ),
        (
            "on its way",
            |rt| {
                show_owned(rt, |r| {
                    r.details.pending = Some(Pending {
                        entry: 7,
                        failed: None,
                        retry: false,
                    })
                })
            },
            super::details::ADMISSION_WAIT,
        ),
        (
            "saving",
            |rt| rt.state.chat.details.as_mut().unwrap().saving = true,
            super::details::ADMISSION_WAIT,
        ),
        (
            "sent",
            |rt| rt.state.chat.details.as_mut().unwrap().admission_sent = Some(false),
            super::details::ADMISSION_WAIT,
        ),
        (
            "leaving",
            |rt| rt.state.chat.details.as_mut().unwrap().leaving = true,
            super::details::ADMISSION_LEAVING,
        ),
    ];
    for (what, setup, why) in cases {
        let mut rt = render(from_node(OWNED), WINDOW_SIZE);
        press(&mut rt, "room-title");
        press(&mut rt, "details-anyone-can-join-checkbox");
        setup(&mut rt);
        redraw_now(&mut rt);
        assert!(shows(&rt, why), "{what}");
        assert!(
            rt.find("details-anyone-can-join-confirm").is_some(),
            "{what}"
        );
        press(&mut rt, "details-anyone-can-join-confirm-button");
        assert!(rt.state.chat.outgoing.is_empty(), "{what}: nothing sent");
    }
    // With nothing in the way, no reason is shown.
    let mut rt = render(from_node(OWNED), WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-anyone-can-join-checkbox");
    assert!(rt.find("details-anyone-can-join-blocked").is_none());
}

/// Example rooms change in memory, as the node would show them.
#[test]
fn opening_an_example_room_shows_it_open() {
    let mut rt = render(connected(), WINDOW_SIZE);
    rt.state.chat.select(OWNED);
    redraw_now(&mut rt);
    press(&mut rt, "room-title");
    press(&mut rt, "details-anyone-can-join-checkbox");
    press(&mut rt, "details-anyone-can-join-confirm-button");
    let d = &rt.state.chat.room().unwrap().details;
    assert!(d.open);
    assert!(d.limits.max_user_bans >= crate::rooms::open_admission::MIN_USER_BANS_WHEN_OPEN);
}

/// While a change to the details is on its way or failed, the question cannot be confirmed: a
/// new change would replace a failed Save unseen and the dialog would keep waiting for it.
#[test]
fn anyone_can_join_waits_for_a_pending_change() {
    let mut state = connected();
    let mut rooms = super::example::data().rooms;
    let r = rooms.iter_mut().find(|r| r.key == OWNED).unwrap();
    r.details.pending = Some(Pending {
        entry: 7,
        failed: Some("refused".into()),
        retry: true,
    });
    state
        .chat
        .show_node_rooms(rooms, None, LinkStatus::Live, 29_000_000);
    state.chat.select(OWNED);
    let mut rt = render(state, WINDOW_SIZE);
    press(&mut rt, "room-title");
    press(&mut rt, "details-anyone-can-join-checkbox");
    assert!(rt.find("details-anyone-can-join-confirm").is_some());
    press(&mut rt, "details-anyone-can-join-confirm-button");
    assert!(
        rt.state.chat.outgoing.is_empty(),
        "nothing sent over a failed change"
    );
}

mod context_menu_fallback {
    use super::*;

    fn live_app(board: &rune::clipboard::MemoryClipboard) -> Runtime<RiverApp> {
        let mut rt = crate::app(|_| connected()).headless_runtime(
            WINDOW_SIZE,
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.use_clipboard(board);
        rt.frame(0.0);
        rt.frame(1.0);
        rt
    }

    fn right_click(rt: &mut Runtime<RiverApp>, x: f32, y: f32) {
        rt.pointer_move(x, y);
        rt.frame(1.0 / 60.0);
        rt.secondary_down(x, y);
        rt.frame(1.0 / 60.0);
        rt.secondary_up(x, y);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
    }

    fn click_with_frames(rt: &mut Runtime<RiverApp>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key:?}"));
        rt.pointer_move(x, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_down(x, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_up(x, y);
        // Three frames cover the closing modal commit, deferred field-menu action, and async
        // clipboard read delivery for Paste.
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
    }

    fn cmd_key(rt: &mut Runtime<RiverApp>, c: char) {
        rt.key(KeyEvent {
            key: Key::Command(c),
            mods: rune::Mods {
                cmd: true,
                ctrl: !cfg!(target_os = "macos"),
                logo: cfg!(target_os = "macos"),
                ..rune::Mods::default()
            },
        });
        // Two frames so async clipboard reads (Ctrl/Cmd+V) complete and apply.
        rt.frame(0.1);
        rt.frame(0.1);
    }

    fn press_escape(rt: &mut Runtime<RiverApp>) {
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
    }

    fn board_text(board: &rune::clipboard::MemoryClipboard) -> Option<String> {
        board.text().map(|s| s.to_string())
    }

    fn open_owner_details(rt: &mut Runtime<RiverApp>) {
        rt.update(|s, _| {
            let owned = s
                .chat
                .rooms()
                .iter()
                .find(|r| {
                    r.members
                        .iter()
                        .any(|m| m.id == r.me && m.role == crate::chat::Role::Owner)
                })
                .expect("example data includes a room owned by self")
                .key
                .clone();
            s.chat.select(&owned);
            s.chat.open_details();
            if let Some(form) = s.chat.details.as_mut() {
                form.editing_description = true;
            }
        });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
    }

    /// Right-clicking the composer opens the in-window fallback menu on Linux (Cut/Copy/Paste/
    /// Select All, each acting on the field and closing the menu; Escape dismisses without
    /// altering the draft), while macOS and Windows keep using native pop-up menus.
    #[test]
    fn composer_right_click_menu_cut_copy_paste_select_all_and_escape() {
        let board = rune::clipboard::memory();
        let mut rt = live_app(&board);
        type_text(&mut rt, "hello world");
        rt.update(|s, _| {
            s.chat.composer.anchor = 6;
            s.chat.composer.focus = 11;
        });
        rt.frame(1.0 / 60.0);
        let (cx, cy) = rt.find("composer-field").expect("composer-field");
        right_click(&mut rt, cx, cy);

        if rune::popup_menu_supported() {
            assert!(
                rt.state.popup_menu.is_none(),
                "native platforms must not open the in-window fallback menu"
            );
            assert!(
                rt.popup_menu().is_some(),
                "native platforms still queue Rune's native field menu"
            );
            return;
        }

        // Linux: in-window fallback mounts with Cut, Copy, Paste, Select All.
        assert!(
            rt.state.popup_menu.is_some(),
            "Linux must deliver the field menu to App::on_popup_menu"
        );
        for item in [
            "popup-menu-fallback-item-cut",
            "popup-menu-fallback-item-copy",
            "popup-menu-fallback-item-paste",
            "popup-menu-fallback-item-select-all",
        ] {
            assert!(
                rt.find(item).is_some(),
                "expected fallback menu item {item} to be mounted"
            );
        }

        // Copy selected "world" via mouse click across frames.
        click_with_frames(&mut rt, "popup-menu-fallback-item-copy");
        assert!(rt.state.popup_menu.is_none(), "Copy closes the menu");
        assert!(rt.popup_menu().is_none(), "Copy resolves Rune's popup");
        assert_eq!(board_text(&board).as_deref(), Some("world"));
        assert_eq!(rt.state.chat.composer.text, "hello world");

        // Overwrite clipboard first so Cut's clipboard write is non-vacuous.
        board.set_text("stale");
        right_click(&mut rt, cx, cy);
        assert!(rt.state.popup_menu.is_some());
        click_with_frames(&mut rt, "popup-menu-fallback-item-cut");
        assert!(rt.state.popup_menu.is_none(), "Cut closes the menu");
        assert!(rt.popup_menu().is_none(), "Cut resolves Rune's popup");
        assert_eq!(board_text(&board).as_deref(), Some("world"));
        assert_eq!(rt.state.chat.composer.text, "hello ");

        // Paste inserts clipboard text at the caret.
        board.set_text("river");
        right_click(&mut rt, cx, cy);
        assert!(rt.state.popup_menu.is_some());
        click_with_frames(&mut rt, "popup-menu-fallback-item-paste");
        assert!(rt.state.popup_menu.is_none(), "Paste closes the menu");
        assert!(rt.popup_menu().is_none(), "Paste resolves Rune's popup");
        assert_eq!(rt.state.chat.composer.text, "hello river");

        // Select All selects the whole composer draft.
        right_click(&mut rt, cx, cy);
        assert!(rt.state.popup_menu.is_some());
        click_with_frames(&mut rt, "popup-menu-fallback-item-select-all");
        assert!(rt.state.popup_menu.is_none(), "Select All closes the menu");
        assert!(
            rt.popup_menu().is_none(),
            "Select All resolves Rune's popup"
        );
        assert_eq!(rt.state.chat.composer.selected(), "hello river");

        // Escape dismisses the open context menu without changing the draft.
        right_click(&mut rt, cx, cy);
        assert!(rt.state.popup_menu.is_some());
        press_escape(&mut rt);
        assert!(rt.state.popup_menu.is_none(), "Escape closes the menu");
        assert!(rt.popup_menu().is_none(), "Escape resolves Rune's popup");
        assert_eq!(rt.state.chat.composer.text, "hello river");
    }

    /// Right-clicking a TextInput inside an open modal dialog (Room Details editing) mounts the
    /// Linux fallback menu above the dialog, acts on that field, and Escape closes only the
    /// context menu while keeping the dialog open.
    #[test]
    fn dialog_text_input_right_click_menu_and_escape_keeps_dialog_open() {
        let board = rune::clipboard::memory();
        let mut rt = live_app(&board);
        open_owner_details(&mut rt);
        assert!(rt.state.chat.details.is_some());
        let expected_name = rt.state.chat.details.as_ref().unwrap().name.text.clone();
        let (ix, iy) = rt
            .find("details-name-input")
            .expect("details-name-input inside Room details");
        // Focus the input first, then right-click it.
        rt.pointer_down(ix, iy);
        rt.pointer_up(ix, iy);
        rt.frame(1.0 / 60.0);
        right_click(&mut rt, ix, iy);

        if rune::popup_menu_supported() {
            assert!(rt.state.popup_menu.is_none());
            assert!(rt.popup_menu().is_some());
            return;
        }

        assert!(rt.state.popup_menu.is_some());
        click_with_frames(&mut rt, "popup-menu-fallback-item-select-all");
        assert!(rt.state.popup_menu.is_none());
        assert!(rt.popup_menu().is_none());
        assert!(
            rt.state.chat.details.is_some(),
            "picking from the menu leaves Room details open"
        );

        right_click(&mut rt, ix, iy);
        assert!(rt.state.popup_menu.is_some());
        click_with_frames(&mut rt, "popup-menu-fallback-item-copy");
        assert!(rt.state.popup_menu.is_none());
        assert!(rt.popup_menu().is_none());
        assert_eq!(board_text(&board).as_deref(), Some(expected_name.as_str()));

        // Escape closes ONLY the context menu, leaving Room details open.
        right_click(&mut rt, ix, iy);
        assert!(rt.state.popup_menu.is_some());
        press_escape(&mut rt);
        assert!(rt.state.popup_menu.is_none());
        assert!(rt.popup_menu().is_none());
        assert!(
            rt.state.chat.details.is_some(),
            "Escape on an open context menu must not close the underlying dialog"
        );
    }

    /// Right-clicking selected message text on Linux opens the fallback menu with Copy enabled,
    /// preserves the selection while the menu is open, and copies it to the clipboard on click.
    #[test]
    fn selected_message_text_right_click_copy_preserves_selection_and_copies() {
        let board = rune::clipboard::memory();
        let mut rt = live_app(&board);
        let msg = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.text.as_deref().is_some_and(|t| t.contains("invitation"))
                    && e.rect[2] > 20.0
                    && e.rect[3] > 10.0
            })
            .expect("rendered message text containing 'invitation'");
        let (mx, my) = (
            msg.rect[0] + msg.rect[2] / 3.0,
            msg.rect[1] + msg.rect[3] / 2.0,
        );
        // Double-click to select a word in the message.
        rt.pointer_move(mx, my);
        rt.pointer_down(mx, my);
        rt.pointer_up(mx, my);
        rt.frame(0.1);
        rt.pointer_down(mx, my);
        rt.pointer_up(mx, my);
        rt.frame(0.1);
        let selected = rt
            .selected_text()
            .expect("double-clicking a message selects a word");
        assert!(!selected.trim().is_empty());

        right_click(&mut rt, mx, my);

        if rune::popup_menu_supported() {
            assert!(rt.state.popup_menu.is_none());
            assert!(rt.popup_menu().is_some());
            return;
        }

        assert!(
            rt.state.popup_menu.is_some(),
            "Linux opens the fallback selection menu"
        );
        assert_eq!(
            rt.selected_text().as_deref(),
            Some(selected.as_str()),
            "opening the fallback menu keeps the message selection intact"
        );
        click_with_frames(&mut rt, "popup-menu-fallback-item-copy");
        assert!(rt.state.popup_menu.is_none(), "Copy closes the menu");
        assert!(rt.popup_menu().is_none(), "Copy resolves Rune's popup");
        assert_eq!(board_text(&board).as_deref(), Some(selected.as_str()));

        // Right-clicking unselected message text opens an all-disabled menu (focus is None);
        // Up/Down must not fire `history_arrow` behind it, and plain Escape must still dismiss
        // the menu via Rune's active modal handler without cancelling an active Reply/Edit mode.
        rt.pointer_move(10.0, 10.0);
        rt.pointer_down(10.0, 10.0);
        rt.pointer_up(10.0, 10.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.selected_text().is_none());
        let first_msg = rt
            .state
            .chat
            .room()
            .and_then(|r| r.messages.first().map(|m| m.key.clone()))
            .expect("example room has a message");
        rt.update(move |s, _| {
            s.chat.mode = crate::chat::Mode::Reply(first_msg);
        });
        rt.frame(1.0 / 60.0);
        let before_pending = rt.state.chat.history_pos.borrow().pending;
        right_click(&mut rt, mx, my);
        assert!(
            rt.state.popup_menu.is_some(),
            "right-clicking unselected selectable text still opens the fallback menu"
        );
        rt.key(KeyEvent {
            key: rune::Key::Up,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.chat.history_pos.borrow().pending,
            before_pending,
            "Up arrow must not trigger history_arrow while an all-disabled fallback menu is open"
        );
        press_escape(&mut rt);
        assert!(
            rt.state.popup_menu.is_none(),
            "Escape closes an all-disabled fallback menu even when nothing has focus"
        );
        assert!(rt.popup_menu().is_none());
        assert!(
            matches!(rt.state.chat.mode, crate::chat::Mode::Reply(_)),
            "Escape on an all-disabled fallback menu must not cancel Reply mode behind it"
        );
    }

    /// Non-owner Room Details room name (`details-name`) and `copy_field` values
    /// (`details-public-link-value`) are selectable on every OS and support Copy via the Linux
    /// fallback menu (and native queue on macOS/Windows).
    #[test]
    fn room_details_info_fields_are_selectable_and_copyable() {
        let board = rune::clipboard::memory();
        let mut rt = live_app(&board);
        rt.update(|s, _| {
            let non_owner = s
                .chat
                .rooms()
                .iter()
                .find(|r| r.details.editable != crate::chat::model::Editable::Yes)
                .map(|r| r.key.clone())
                .expect("at least one non-owner example room");
            s.chat.open_room(&non_owner);
            s.chat.open_details();
        });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        for key in ["details-name", "details-public-link-value"] {
            let field = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("expected selectable room-info field `{key}`"));
            let (rx, ry) = (field.rect[0] + 16.0, field.rect[1] + field.rect[3] / 2.0);
            rt.pointer_move(rx, ry);
            rt.pointer_down(rx, ry);
            rt.pointer_up(rx, ry);
            rt.frame(0.1);
            rt.pointer_down(rx, ry);
            rt.pointer_up(rx, ry);
            rt.frame(0.1);
            let sel = rt
                .selected_text()
                .unwrap_or_else(|| panic!("double-clicking `{key}` selects text"));
            assert!(!sel.trim().is_empty());
            board.set_text("overwrite-before-room-info-copy");
            right_click(&mut rt, rx, ry);
            if rune::popup_menu_supported() {
                assert!(rt.state.popup_menu.is_none());
                assert!(rt.popup_menu().is_some());
                rt.resolve_popup(Some("copy"))
                    .expect("resolve native Copy popup");
                rt.frame(1.0 / 60.0);
                assert!(rt.popup_menu().is_none());
                assert_eq!(board_text(&board).as_deref(), Some(sel.as_str()));
            } else {
                assert!(rt.state.popup_menu.is_some());
                click_with_frames(&mut rt, "popup-menu-fallback-item-copy");
                assert!(rt.state.popup_menu.is_none());
                assert_eq!(board_text(&board).as_deref(), Some(sel.as_str()));
            }
        }
    }

    /// Real Rune window blur (`rt.window_focus(false)`) runs `App::on_focus`, clears any mounted
    /// fallback pop-up menu, resolves Rune's popup queue, and allows reopening after refocus.
    /// Direct `RiverApp::focus_changed(false)` calls also resolve Rune's queue on the next frame.
    #[test]
    fn window_blur_clears_open_popup_menu_fallback() {
        let board = rune::clipboard::memory();
        let mut rt = live_app(&board);
        rt.window_focus(true);
        rt.frame(1.0 / 60.0);
        let (cx, cy) = rt.find("composer-field").expect("composer-field");
        right_click(&mut rt, cx, cy);
        if rune::popup_menu_supported() {
            assert!(rt.state.popup_menu.is_none());
            assert!(rt.popup_menu().is_some());
            return;
        }
        assert!(rt.state.popup_menu.is_some());
        rt.window_focus(false);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.popup_menu.is_none(),
            "losing window focus clears the fallback menu"
        );
        assert!(
            rt.popup_menu().is_none(),
            "losing window focus resolves Rune's popup queue"
        );
        // Refocusing and right-clicking opens a fresh menu cleanly.
        rt.window_focus(true);
        rt.frame(1.0 / 60.0);
        right_click(&mut rt, cx, cy);
        assert!(rt.state.popup_menu.is_some());
        // Direct focus_changed(false) clears popup_menu immediately and leaves popup_menu_context
        // for dismiss_stale_popup_menu to resolve Rune's queue on the next frame.
        rt.update(|s, _| s.focus_changed(false));
        assert!(rt.state.popup_menu.is_none());
        rt.frame(1.0 / 60.0);
        assert!(
            rt.popup_menu().is_none(),
            "direct focus_changed(false) must still resolve Rune's popup queue on next frame"
        );
    }

    /// At non-100% zoom (80%, 150%, 200%), the fallback menu mounts on the unscaled `FRAME`
    /// container so its nearest edge stays within 32pt of the click point on both axes, its item
    /// height stays unscaled (`1.0x`), and clicking Paste activates properly.
    #[test]
    fn zoomed_fallback_menu_anchors_near_click_point_without_double_scaling() {
        let mut baseline_item_h: Option<f32> = None;
        for zoom in [100i64, 80i64, 150i64, 200i64] {
            let board = rune::clipboard::memory();
            board.set_text(&format!("z{zoom}"));
            let mut rt = live_app(&board);
            rt.update(move |s, _| s.chat.zoom.load(zoom));
            rt.frame(1.0 / 60.0);
            rt.frame(1.0 / 60.0);
            let (cx, cy) = rt.find("composer-field").expect("composer-field");
            rt.pointer_down(cx, cy);
            rt.pointer_up(cx, cy);
            rt.frame(1.0 / 60.0);
            right_click(&mut rt, cx, cy);
            if rune::popup_menu_supported() {
                assert!(rt.state.popup_menu.is_none());
                assert!(rt.popup_menu().is_some());
                return;
            }
            let menu = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("popup-menu-fallback-menu"))
                .expect("mounted popup-menu-fallback-menu");
            let item = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("popup-menu-fallback-item-paste"))
                .expect("mounted Paste item at non-100% zoom");
            // Nearest edge of the menu box to the click point stays tight on BOTH axes (would
            // jump 120..400pt if double-scaled inside `El::scale`).
            let dx = if cx < menu.rect[0] {
                menu.rect[0] - cx
            } else if cx > menu.rect[0] + menu.rect[2] {
                cx - (menu.rect[0] + menu.rect[2])
            } else {
                0.0
            };
            let dy = if cy < menu.rect[1] {
                menu.rect[1] - cy
            } else if cy > menu.rect[1] + menu.rect[3] {
                cy - (menu.rect[1] + menu.rect[3])
            } else {
                0.0
            };
            assert!(
                dx <= 32.0 && dy <= 32.0,
                "zoom {zoom}%: menu rect {:?} too far from click ({cx}, {cy}) (dx={dx}, dy={dy})",
                menu.rect
            );
            match baseline_item_h {
                None => baseline_item_h = Some(item.rect[3]),
                Some(h) => assert!(
                    (item.rect[3] - h).abs() < 1.0,
                    "zoom {zoom}%: menu item height {} drifted from unscaled baseline {h}",
                    item.rect[3]
                ),
            }
            click_with_frames(&mut rt, "popup-menu-fallback-item-paste");
            assert_eq!(
                rt.state.chat.composer.text,
                format!("z{zoom}"),
                "Paste item must be clickable at {zoom}% zoom"
            );
        }
    }

    /// Surface transitions (room switch, same-frame room switch + stale menu click race,
    /// `DialogKind::Create` -> `DialogKind::Join`, `details` -> `settings`, `Mode::Edit` target
    /// swap, narrow -> wide `members-overlay` close on resize, and wide -> narrow `member-search`
    /// hide on resize) dismiss any open fallback menu and never mutate the new surface.
    #[test]
    fn room_switch_dismisses_stale_popup_menu_before_it_can_mutate_other_room() {
        let board = rune::clipboard::memory();
        board.set_text("WRONG-ROOM-PASTE");
        let mut rt = live_app(&board);
        type_text(&mut rt, "room A draft");
        let (cx, cy) = rt.find("composer-field").expect("composer-field");
        right_click(&mut rt, cx, cy);
        if rune::popup_menu_supported() {
            assert!(rt.state.popup_menu.is_none());
            assert!(rt.popup_menu().is_some());
            return;
        }
        assert!(rt.state.popup_menu.is_some());

        // Same-frame race: room switches AND a click on the previously mounted Paste button
        // lands before the next frame paints. The stale click must be dropped, leaving Room B's
        // composer untouched.
        let (px, py) = rt
            .find("popup-menu-fallback-item-paste")
            .expect("Paste item before room switch");
        let other_key = rt.state.chat.rooms()[1].key.clone();
        rt.update(move |s, _| s.open_room(&other_key));
        rt.pointer_move(px, py);
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        rt.frame(1.0 / 60.0);
        rt.frame(0.1);
        rt.frame(0.1);
        assert!(
            rt.state.popup_menu.is_none(),
            "switching rooms must dismiss the previous room's fallback menu"
        );
        assert!(
            rt.popup_menu().is_none(),
            "switching rooms must resolve Rune's pending popup queue"
        );
        assert_eq!(
            rt.state.chat.composer.text, "",
            "a stale Paste click in the same frame as a room switch must not paste into Room B"
        );

        // `Mode::Edit` target swap (message A -> message B) must dismiss a stale menu so it
        // cannot mutate message B's edit buffer.
        rt.update(|s, _| {
            s.chat.mode = crate::chat::Mode::Edit {
                key: "msg-a".into(),
                draft: Box::default(),
            };
        });
        rt.frame(1.0 / 60.0);
        let (ex, ey) = rt.find("composer-field").expect("composer-field");
        right_click(&mut rt, ex, ey);
        assert!(rt.state.popup_menu.is_some());
        rt.update(|s, _| {
            s.chat.mode = crate::chat::Mode::Edit {
                key: "msg-b".into(),
                draft: Box::default(),
            };
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.popup_menu.is_none(),
            "switching Mode::Edit from msg-a to msg-b must dismiss the fallback menu"
        );
        assert!(rt.popup_menu().is_none());
        rt.update(|s, _| s.chat.mode = crate::chat::Mode::Write);
        rt.frame(1.0 / 60.0);

        // `DialogKind::Create` -> `DialogKind::Join` must dismiss the menu even though
        // `form.open` stays `Some(...)` on both sides.
        rt.update(|s, _| s.chat.form.open = Some(crate::chat::DialogKind::Create));
        rt.frame(1.0 / 60.0);
        let (create_x, create_y) = rt.find("room-name").expect("Create room-name input");
        rt.pointer_down(create_x, create_y);
        rt.pointer_up(create_x, create_y);
        rt.frame(1.0 / 60.0);
        right_click(&mut rt, create_x, create_y);
        assert!(rt.state.popup_menu.is_some());
        rt.update(|s, _| s.chat.form.open = Some(crate::chat::DialogKind::Join));
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.popup_menu.is_none(),
            "switching DialogKind::Create -> Join must dismiss the previous dialog's menu"
        );
        assert!(rt.popup_menu().is_none());
        rt.update(|s, _| s.chat.form.open = None);
        rt.frame(1.0 / 60.0);

        // Dialog-to-dialog transition (`details` -> `settings`) must dismiss the menu.
        open_owner_details(&mut rt);
        let (ix, iy) = rt
            .find("details-name-input")
            .expect("details-name-input inside Room Details");
        rt.pointer_down(ix, iy);
        rt.pointer_up(ix, iy);
        rt.frame(1.0 / 60.0);
        right_click(&mut rt, ix, iy);
        assert!(rt.state.popup_menu.is_some());
        rt.update(|s, _| {
            s.chat.details = None;
            s.chat.settings.open = true;
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.popup_menu.is_none(),
            "replacing one dialog with another must dismiss the previous dialog's fallback menu"
        );
        assert!(rt.popup_menu().is_none());
        rt.update(|s, _| s.chat.settings.open = false);
        rt.frame(1.0 / 60.0);

        // Real wide -> narrow resize hiding the members panel and `member-search` input must
        // dismiss a fallback menu opened on `member-search-input`.
        rt.update(|s, _| {
            s.chat.members_open = true;
            s.chat.member_search.open = true;
        });
        rt.frame(1.0 / 60.0);
        let (msx, msy) = rt
            .find("member-search-input")
            .expect("member-search-input in wide members panel");
        rt.pointer_down(msx, msy);
        rt.pointer_up(msx, msy);
        rt.frame(1.0 / 60.0);
        right_click(&mut rt, msx, msy);
        assert!(rt.state.popup_menu.is_some());
        rt.set_viewport((820.0, 720.0), 1.0);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.popup_menu.is_none(),
            "narrowing the window to hide member-search must dismiss the fallback menu"
        );
        assert!(rt.popup_menu().is_none());

        // Real narrow -> wide resize closing `members-overlay` must dismiss a fallback menu
        // opened inside the narrow members overlay.
        rt.update(|s, _| {
            s.chat.members_overlay = true;
            s.chat.member_search.open = true;
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.find("members-overlay").is_some(),
            "narrow viewport mounts members-overlay"
        );
        let (ox, oy) = rt
            .find("member-search-input")
            .expect("member-search-input inside narrow members-overlay");
        rt.pointer_down(ox, oy);
        rt.pointer_up(ox, oy);
        rt.frame(1.0 / 60.0);
        right_click(&mut rt, ox, oy);
        assert!(rt.state.popup_menu.is_some());
        rt.set_viewport(WINDOW_SIZE, 1.0);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.popup_menu.is_none(),
            "widening the window to close members-overlay must dismiss the fallback menu"
        );
        assert!(rt.popup_menu().is_none());
    }

    /// While the Linux fallback menu is open, global chords (`Ctrl+K`, `Ctrl+F`, `Ctrl+,`) and
    /// modified `Ctrl+Escape` do not fire behind it, disabled Cut/Copy items do nothing when
    /// clicked, keyboard navigation (`Down` + `Enter`) activates items, outside-click dismisses
    /// both River and Rune state, and `Ctrl+Q` with a tray still quits.
    #[test]
    fn open_popup_menu_guards_chords_handles_disabled_items_keyboard_nav_and_outside_click() {
        let board = rune::clipboard::memory();
        let mut rt = live_app(&board);
        type_text(&mut rt, "unchanged");
        // Collapse selection so Cut and Copy are disabled.
        rt.update(|s, _| {
            let end = s.chat.composer.text.len();
            s.chat.composer.anchor = end;
            s.chat.composer.focus = end;
        });
        rt.frame(1.0 / 60.0);
        let (cx, cy) = rt.find("composer-field").expect("composer-field");
        right_click(&mut rt, cx, cy);
        if rune::popup_menu_supported() {
            assert!(rt.state.popup_menu.is_none());
            assert!(rt.popup_menu().is_some());
            return;
        }
        assert!(rt.state.popup_menu.is_some());

        // Global chords must not open switcher, search, or settings behind the menu.
        cmd_key(&mut rt, 'k');
        assert!(
            rt.state.chat.switcher.is_none(),
            "Ctrl+K blocked while menu open"
        );
        cmd_key(&mut rt, 'f');
        assert!(
            rt.state.chat.search.is_none(),
            "Ctrl+F blocked while menu open"
        );
        cmd_key(&mut rt, ',');
        assert!(
            !rt.state.chat.settings.open,
            "Ctrl+, blocked while menu open"
        );
        assert!(rt.state.popup_menu.is_some());

        // Modified Escape (Ctrl+Escape) must NOT dismiss the menu.
        rt.key(KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods {
                ctrl: true,
                ..Default::default()
            },
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.popup_menu.is_some(),
            "Ctrl+Escape must not dismiss the fallback menu"
        );

        // Clicking disabled Cut and Copy with no selection leaves text, clipboard, and menu intact.
        board.set_text("keep-me");
        for item in [
            "popup-menu-fallback-item-cut",
            "popup-menu-fallback-item-copy",
        ] {
            click_with_frames(&mut rt, item);
            assert!(
                rt.state.popup_menu.is_some(),
                "disabled {item} click must not close the menu"
            );
            assert_eq!(rt.state.chat.composer.text, "unchanged");
            assert_eq!(board_text(&board).as_deref(), Some("keep-me"));
        }

        // Outside-click dismisses both River state and Rune's popup queue.
        rt.pointer_move(10.0, 10.0);
        rt.pointer_down(10.0, 10.0);
        rt.pointer_up(10.0, 10.0);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.popup_menu.is_none(), "outside click closes menu");
        assert!(rt.popup_menu().is_none(), "outside click resolves popup");

        // Keyboard navigation in the fallback menu:
        // When spellcheck is on, Rune marks Spellcheck `.checked(true)`, so rune-kit's fallback
        // menu puts initial focus on Spellcheck. Stepping Up twice from Spellcheck (past
        // Select All) reaches Paste with spellcheck still on.
        board.set_text("!");
        assert!(rt.state.chat.spellcheck);
        right_click(&mut rt, cx, cy);
        assert!(rt.state.popup_menu.is_some());
        rt.key(KeyEvent {
            key: rune::Key::Down,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: rune::Key::Up,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: rune::Key::Up,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        rt.frame(0.1);
        rt.frame(0.1);
        assert!(rt.state.popup_menu.is_none());
        assert!(rt.popup_menu().is_none());
        assert!(rt.state.chat.spellcheck);
        assert_eq!(rt.state.chat.composer.text, "unchanged!");
        rt.update(|s, _| s.chat.composer = rune::TextEdit::new("unchanged"));
        rt.frame(1.0 / 60.0);

        // Down + Enter from the default checked Spellcheck item toggles Spellcheck off.
        right_click(&mut rt, cx, cy);
        assert!(rt.state.popup_menu.is_some());
        rt.key(KeyEvent {
            key: rune::Key::Down,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        rt.frame(0.1);
        rt.frame(0.1);
        assert!(rt.state.popup_menu.is_none());
        assert!(rt.popup_menu().is_none());
        assert!(!rt.state.chat.spellcheck);
        assert_eq!(rt.state.chat.composer.text, "unchanged");

        // With spellcheck off (no checked item), Down + Enter selects and triggers Paste without
        // firing history_arrow.
        right_click(&mut rt, cx, cy);
        assert!(rt.state.popup_menu.is_some());
        rt.key(KeyEvent {
            key: rune::Key::Down,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        rt.frame(0.1);
        rt.frame(0.1);
        assert!(rt.state.popup_menu.is_none());
        assert!(rt.popup_menu().is_none());
        assert_eq!(rt.state.chat.composer.text, "unchanged!");
        rt.update(|s, _| s.chat.set_spellcheck(true));
        rt.frame(1.0 / 60.0);

        // Ctrl+Q / Cmd+Q with a tray (`background.is_some()`) is accepted by `spec().on_key`
        // (calling `tx.quit()`) even while the fallback menu is open, whereas without a tray it
        // returns `false`. (Verified on `spec().on_key` directly because Rune's `Runtime::quitted`
        // only tracks `request_quit`, while `Tx::quit()` writes crate-internal `shell_request`.)
        struct TrayStub;
        impl crate::chat::BackgroundHost for TrayStub {
            fn tray_available(&self) -> bool {
                true
            }
            fn close_to_tray(&self) -> bool {
                true
            }
            fn set_close_to_tray(&self, _: bool) -> Result<(), String> {
                Ok(())
            }
            fn start_at_login(&self) -> bool {
                false
            }
            fn set_start_at_login(&self, _: bool) -> Result<(), String> {
                Ok(())
            }
        }
        right_click(&mut rt, cx, cy);
        assert!(rt.state.popup_menu.is_some());
        let ctrl_q = KeyEvent {
            key: Key::Command('q'),
            mods: rune::Mods {
                cmd: true,
                ctrl: !cfg!(target_os = "macos"),
                logo: cfg!(target_os = "macos"),
                ..rune::Mods::default()
            },
        };
        let on_key = crate::spec().on_key.expect("spec().on_key");
        let mut tx = rune::Tx::default();
        assert!(
            !on_key(&mut rt.state, &ctrl_q, &mut tx),
            "Ctrl/Cmd+Q without a tray does not quit while fallback menu is open"
        );
        rt.state.chat.background = Some(crate::chat::BackgroundUi::new(std::sync::Arc::new(
            TrayStub,
        )));
        assert!(
            on_key(&mut rt.state, &ctrl_q, &mut tx),
            "Ctrl/Cmd+Q with a tray still calls tx.quit() while fallback menu is open"
        );
    }

    /// DM composer, empty-rooms dialog input, setup-screen node input, and `self_install_app`
    /// all share the unscaled root fallback menu wiring (and Escape in DM keeps the DM open).
    #[test]
    fn dm_no_rooms_setup_node_input_and_self_install_support_fallback_menu() {
        let board = rune::clipboard::memory();
        let mut rt = live_app(&board);
        // 1. DM view: open a DM thread, right-click dm-composer-field, Escape keeps DM open.
        rt.update(|s, _| {
            assert!(s.chat.open_dm("town-square", crate::chat::example::DM_PEER));
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.chat.dm.is_open());
        let (dx, dy) = rt.find("dm-composer-field").expect("dm-composer-field");
        rt.pointer_down(dx, dy);
        rt.pointer_up(dx, dy);
        rt.frame(1.0 / 60.0);
        right_click(&mut rt, dx, dy);
        if !rune::popup_menu_supported() {
            assert!(rt.state.popup_menu.is_some());
            press_escape(&mut rt);
            assert!(rt.state.popup_menu.is_none());
            assert!(rt.popup_menu().is_none());
            assert!(
                rt.state.chat.dm.is_open(),
                "Escape on DM context menu must keep the DM thread open"
            );
        } else {
            assert!(rt.state.popup_menu.is_none());
            assert!(rt.popup_menu().is_some());
        }

        // 2. Empty-rooms (`no_rooms`) path with Join dialog TextInput.
        let mut rt_empty = crate::app(|_| {
            let mut s = RiverApp::detached();
            s.setup = Setup::Connected {
                version: "0.2.173".into(),
            };
            s.access = crate::Access::Ready;
            s.chat = crate::chat::Chat::new(
                crate::chat::Source::Node(crate::chat::LinkStatus::Live),
                Vec::new(),
                0,
                0,
                0,
            );
            s.chat.form.open = Some(crate::chat::DialogKind::Join);
            s
        })
        .headless_runtime(
            WINDOW_SIZE,
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt_empty.use_clipboard(&board);
        rt_empty.frame(0.0);
        let (jx, jy) = rt_empty.find("invite-code").expect("invite-code input");
        rt_empty.pointer_down(jx, jy);
        rt_empty.pointer_up(jx, jy);
        rt_empty.frame(1.0 / 60.0);
        right_click(&mut rt_empty, jx, jy);
        if !rune::popup_menu_supported() {
            assert!(rt_empty.state.popup_menu.is_some());
            assert!(rt_empty.find("popup-menu-fallback-item-paste").is_some());
        } else {
            assert!(rt_empty.state.popup_menu.is_none());
            assert!(rt_empty.popup_menu().is_some());
        }

        // 3. Setup screen (`node-input`) before rooms show.
        let mut rt_setup = crate::app(|_| {
            let mut s = RiverApp::detached();
            s.setup = Setup::NotInstalled;
            s.chat.node.open();
            s
        })
        .headless_runtime(
            WINDOW_SIZE,
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt_setup.use_clipboard(&board);
        rt_setup.frame(0.0);
        let (nx, ny) = rt_setup.find("node-input").expect("setup node-input");
        rt_setup.pointer_down(nx, ny);
        rt_setup.pointer_up(nx, ny);
        rt_setup.frame(1.0 / 60.0);
        right_click(&mut rt_setup, nx, ny);
        if !rune::popup_menu_supported() {
            assert!(rt_setup.state.popup_menu.is_some());
            assert!(rt_setup.find("popup-menu-fallback-item-paste").is_some());
        } else {
            assert!(rt_setup.state.popup_menu.is_none());
            assert!(rt_setup.popup_menu().is_some());
        }

        // 4. `self_install_app` keeps native menus on macOS/Windows and wires `.on_focus` blur
        //    dismissal + `.on_popup_menu` cleanly.
        struct DummySelfInstall;
        impl crate::self_install::SelfInstallHost for DummySelfInstall {
            fn install(&self) -> Result<crate::self_install::Installed, String> {
                Ok(crate::self_install::Installed::Started)
            }
            fn run_here(&self) {}
        }
        let mut rt_si = crate::self_install_app(
            std::sync::Arc::new(DummySelfInstall),
            crate::self_install::Kind::Fresh,
            "0.1.9",
        )
        .headless_runtime(
            crate::SELF_INSTALL_SIZE,
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        assert!(
            !rt_si.in_window_popup_menus(),
            "self_install_app must not opt into in-window menus on macOS/Windows"
        );
        rt_si.frame(0.0);
        rt_si.window_focus(true);
        rt_si.frame(1.0 / 60.0);
        // Exercise `self_install_app`'s `.on_focus` blur dismissal by opening a menu request via
        // `Tx::popup_menu` (same path as `.on_popup_menu`) and blurring the window.
        rt_si.update(|_, tx| {
            tx.popup_menu::<RiverApp>(
                rune::PopupMenu::new().item(rune::PopupItem::new("copy", "Copy")),
                (40.0, 40.0),
                |_, _, _| {},
            );
        });
        rt_si.frame(1.0 / 60.0);
        if !rune::popup_menu_supported() {
            assert!(
                rt_si.state.popup_menu.is_some(),
                "self_install_app wires .on_popup_menu on Linux"
            );
            rt_si.window_focus(false);
            rt_si.frame(1.0 / 60.0);
            assert!(
                rt_si.state.popup_menu.is_none(),
                "self_install_app blur clears popup_menu"
            );
            assert!(
                rt_si.popup_menu().is_none(),
                "self_install_app blur resolves Rune's popup queue"
            );
        } else {
            assert!(rt_si.state.popup_menu.is_none());
            assert!(rt_si.popup_menu().is_some());
        }

        // 5. `headless_app()` keeps native menus on macOS/Windows, wires `.on_popup_menu` and
        //    blur dismissal, and does NOT call `focus_changed(true)` (preserving unread snapshots).
        let mut rt_hl = crate::headless_app().headless_runtime(
            WINDOW_SIZE,
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        assert!(
            !rt_hl.in_window_popup_menus(),
            "headless_app must not opt into in-window menus on macOS/Windows"
        );
        rt_hl.frame(0.0);
        rt_hl.window_focus(true);
        rt_hl.frame(1.0 / 60.0);
        assert!(
            !rt_hl.state.focus_known && !rt_hl.state.focused,
            "headless_app on_focus(true) must not call focus_changed (would mark unread scenes read)"
        );
        rt_hl.update(|_, tx| {
            tx.popup_menu::<RiverApp>(
                rune::PopupMenu::new().item(rune::PopupItem::new("copy", "Copy")),
                (40.0, 40.0),
                |_, _, _| {},
            );
        });
        rt_hl.frame(1.0 / 60.0);
        if !rune::popup_menu_supported() {
            assert!(
                rt_hl.state.popup_menu.is_some(),
                "headless_app wires .on_popup_menu on Linux"
            );
            rt_hl.window_focus(false);
            rt_hl.frame(1.0 / 60.0);
            assert!(
                rt_hl.state.popup_menu.is_none(),
                "headless_app blur clears popup_menu"
            );
            assert!(
                rt_hl.popup_menu().is_none(),
                "headless_app blur resolves Rune's popup queue"
            );
        } else {
            assert!(rt_hl.state.popup_menu.is_none());
            assert!(rt_hl.popup_menu().is_some());
        }
    }

    /// Right-clicking a link in Room Details opens `link_menu` ABOVE the modal dialog so clicking
    /// "Copy link address" works, and opening `popup_menu` closes any open `link_menu`/`room_menu`.
    #[test]
    fn link_menu_opens_above_details_modal_and_is_mutually_exclusive_with_popup_menu() {
        let board = rune::clipboard::memory();
        let mut rt = live_app(&board);
        rt.update(|s, _| {
            let sel = s.chat.room().expect("selected room").key.clone();
            s.chat.edit_rooms(|rooms| {
                if let Some(r) = rooms.iter_mut().find(|r| r.key == sel) {
                    r.description = "[Freenet docs](https://freenet.org/docs)".into();
                }
            });
            s.chat.open_details();
        });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        let details_box = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("details-description-scroll"))
            .expect("details-description-scroll inside Room Details modal")
            .rect;
        let link = rt
            .elements()
            .into_iter()
            .rfind(|e| {
                e.text.as_deref() == Some("Freenet docs")
                    && e.rect[0] >= details_box[0] - 1.0
                    && e.rect[1] >= details_box[1] - 1.0
                    && e.rect[1] < details_box[1] + details_box[3]
                    && e.rect[2] > 20.0
                    && e.rect[3] > 8.0
            })
            .expect("rendered link inside Room Details description");
        let (lx, ly) = (link.rect[0] + 24.0, link.rect[1] + link.rect[3] / 2.0);
        right_click(&mut rt, lx, ly);
        assert!(
            rt.state.chat.link_menu.is_some(),
            "right-clicking a Room Details link opens River's link_menu"
        );
        // Clicking Copy link address must hit link_menu ABOVE details_modal's scrim.
        let copy_item = rt
            .elements()
            .into_iter()
            .find(|e| e.text.as_deref() == Some("Copy link address"))
            .expect("Copy link address menu item");
        let (ix, iy) = (
            copy_item.rect[0] + copy_item.rect[2] / 2.0,
            copy_item.rect[1] + copy_item.rect[3] / 2.0,
        );
        rt.pointer_move(ix, iy);
        rt.pointer_down(ix, iy);
        rt.pointer_up(ix, iy);
        rt.frame(1.0 / 60.0);
        rt.frame(0.1);
        assert_eq!(
            board_text(&board).as_deref(),
            Some("https://freenet.org/docs"),
            "link_menu must be clickable above details_modal"
        );

        // Mutual exclusion (both directions): opening popup_menu clears link_menu/room_menu, and
        // opening link_menu or interacting with a room row clears an open popup_menu cleanly.
        if !rune::popup_menu_supported() {
            let mut rt2 = live_app(&board);
            let (cx2, cy2) = rt2.find("composer-field").expect("composer-field");
            rt2.pointer_move(cx2, cy2);
            rt2.frame(1.0 / 60.0);
            rt2.update(|s, _| {
                let press = rune::PointerPress { x: 10.0, y: 10.0 };
                s.chat.link_menu = Some(("https://freenet.org".into(), press));
                s.chat.room_menu = Some(("room-0".into(), press));
            });
            rt2.secondary_down(cx2, cy2);
            rt2.secondary_up(cx2, cy2);
            rt2.frame(1.0 / 60.0);
            rt2.frame(1.0 / 60.0);
            assert!(rt2.state.popup_menu.is_some());
            assert!(rt2.state.chat.link_menu.is_none());
            assert!(rt2.state.chat.room_menu.is_none());

            // Reverse: dismissing popup_menu when opening room_menu or selecting another room
            // clears popup_menu and resolves Rune's popup queue.
            rt2.update(|s, tx| {
                s.dismiss_popup_menu(tx);
                s.chat
                    .open_room_menu("town-square", rune::PointerPress { x: 20.0, y: 20.0 });
            });
            rt2.frame(1.0 / 60.0);
            assert!(rt2.state.popup_menu.is_none());
            assert!(rt2.popup_menu().is_none());
            assert!(rt2.state.chat.room_menu.is_some());

            // And opening link_menu via `open_link_menu` while `popup_menu` is open dismisses
            // `popup_menu` via `PopupChatContext` even if invoked outside the click handler.
            rt2.update(|s, _| s.chat.room_menu = None);
            rt2.frame(1.0 / 60.0);
            right_click(&mut rt2, cx2, cy2);
            assert!(rt2.state.popup_menu.is_some());
            rt2.update(|s, _| {
                s.chat.open_link_menu(
                    "https://freenet.org",
                    rune::PointerPress { x: 30.0, y: 30.0 },
                );
            });
            rt2.frame(1.0 / 60.0);
            assert!(rt2.state.popup_menu.is_none());
            assert!(rt2.popup_menu().is_none());
            assert!(rt2.state.chat.link_menu.is_some());
        }
    }

    /// Ctrl+C/V/X/A (Cmd+C/V/X/A on macOS) work in the composer, dialog TextInput, dialog
    /// TextArea, and selected chat messages.
    #[test]
    fn clipboard_shortcuts_work_across_composer_dialog_fields_and_messages() {
        let board = rune::clipboard::memory();
        let mut rt = live_app(&board);

        // 1. Composer: Select All, Copy, Cut, Paste.
        type_text(&mut rt, "alpha beta");
        cmd_key(&mut rt, 'a');
        assert_eq!(rt.state.chat.composer.selected(), "alpha beta");
        cmd_key(&mut rt, 'c');
        assert_eq!(board_text(&board).as_deref(), Some("alpha beta"));
        board.set_text("stale");
        cmd_key(&mut rt, 'x');
        assert_eq!(rt.state.chat.composer.text, "");
        assert_eq!(board_text(&board).as_deref(), Some("alpha beta"));
        board.set_text("gamma");
        cmd_key(&mut rt, 'v');
        assert_eq!(rt.state.chat.composer.text, "gamma");

        // 2. Selectable chat message: Ctrl/Cmd+C copies selected text.
        let msg = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.text.as_deref().is_some_and(|t| t.contains("invitation"))
                    && e.rect[2] > 20.0
                    && e.rect[3] > 10.0
            })
            .expect("rendered message");
        let (mx, my) = (
            msg.rect[0] + msg.rect[2] / 3.0,
            msg.rect[1] + msg.rect[3] / 2.0,
        );
        rt.pointer_move(mx, my);
        rt.pointer_down(mx, my);
        rt.pointer_up(mx, my);
        rt.frame(0.1);
        rt.pointer_down(mx, my);
        rt.pointer_up(mx, my);
        rt.frame(0.1);
        let picked = rt.selected_text().expect("selected message word");
        cmd_key(&mut rt, 'c');
        assert_eq!(board_text(&board).as_deref(), Some(picked.as_str()));

        // 3. Dialog TextInput (details-name-input) and TextArea (details-description-input).
        open_owner_details(&mut rt);

        let (nx, ny) = rt.find("details-name-input").expect("details-name-input");
        rt.pointer_down(nx, ny);
        rt.pointer_up(nx, ny);
        rt.frame(1.0 / 60.0);
        cmd_key(&mut rt, 'a');
        cmd_key(&mut rt, 'c');
        let orig_name = rt.state.chat.details.as_ref().unwrap().name.text.clone();
        assert_eq!(board_text(&board).as_deref(), Some(orig_name.as_str()));
        board.set_text("stale");
        cmd_key(&mut rt, 'x');
        assert_eq!(rt.state.chat.details.as_ref().unwrap().name.text, "");
        assert_eq!(board_text(&board).as_deref(), Some(orig_name.as_str()));
        board.set_text("Renamed Room");
        cmd_key(&mut rt, 'v');
        assert_eq!(
            rt.state.chat.details.as_ref().unwrap().name.text,
            "Renamed Room"
        );

        let (dx, dy) = rt
            .find("details-description-input")
            .expect("details-description-input");
        rt.pointer_down(dx, dy);
        rt.pointer_up(dx, dy);
        rt.frame(1.0 / 60.0);
        let orig_desc = rt
            .state
            .chat
            .details
            .as_ref()
            .unwrap()
            .description
            .text
            .clone();
        assert!(!orig_desc.is_empty());
        board.set_text("stale-before-textarea-cut");
        cmd_key(&mut rt, 'a');
        cmd_key(&mut rt, 'x');
        assert_eq!(rt.state.chat.details.as_ref().unwrap().description.text, "");
        assert_eq!(board_text(&board).as_deref(), Some(orig_desc.as_str()));
        board.set_text("Line one\nLine two");
        cmd_key(&mut rt, 'v');
        assert_eq!(
            rt.state.chat.details.as_ref().unwrap().description.text,
            "Line one\nLine two"
        );
        board.set_text("stale-before-textarea-copy");
        cmd_key(&mut rt, 'a');
        cmd_key(&mut rt, 'c');
        assert_eq!(board_text(&board).as_deref(), Some("Line one\nLine two"));
    }
}

/// A room joined from its link is joined, not rejoined, by its first message: the proof's line
/// says so.
#[test]
fn the_proof_of_a_first_join_is_said_as_joining() {
    use super::model::Proof;
    let line = super::conversation::proof_line;
    assert_eq!(
        line(Proof::Working(42), true),
        "Joining: proving you are not a bot (about 42%)"
    );
    assert_eq!(
        line(Proof::BehindAnotherRoom, true),
        "Joining starts when another room finishes joining"
    );
    assert_eq!(
        line(Proof::Working(42), false),
        "Rejoining: proving you are not a bot (about 42%)"
    );
    // On screen: the note above the composer and the progress line say it.
    let note = "Your first message joins you.";
    let mut rt = node_rooms(|rooms| {
        for r in rooms {
            r.rejoin = Some(super::model::Rejoin {
                note: note.into(),
                proof: Some(Proof::Working(42)),
                waiting: vec!["hello".into()],
                first: true,
            });
        }
    });
    rt.frame(0.5);
    assert!(shows(&rt, note));
    assert!(shows(&rt, "Joining: proving you are not a bot (about 42%)"));
    assert!(!shows(&rt, "Rejoining"));
    assert!(!shows(&rt, "pushed yours out"));
    assert!(rt.find("rejoin-progress-text").is_some());
}

/// freenet/river#1213: one person with two identities (two devices, or two joins) under one
/// name, as the reporter's "Moralchad" was. Both author lines and both member rows carry a
/// quiet member-ID tag, the member dialog says why, and neither identity is marked as an
/// impostor: the ⚠ is for a name that resembles the owner's or a deputy's.
#[test]
fn two_identities_under_one_name_are_tagged_neutrally() {
    use super::model::{Member, Message, Role};
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let owner = room
            .members
            .iter()
            .find(|m| m.role == Role::Owner)
            .unwrap()
            .id;
        let mut time = room.messages.last().map_or(0, |m| m.time);
        for (id, key) in [(91, "moral-laptop"), (92, "moral-phone")] {
            let mut m = Member::new(id, "Moralchad", Role::Member);
            m.invited_by = Some(owner);
            room.members.push(m);
            time += 10;
            let mid = room.messages.last().map_or(0, |m| m.id) + 1;
            room.messages.push(Message {
                id: mid,
                key: key.into(),
                author: id,
                time,
                text: "hi".into(),
                source: String::new(),
                md: String::new(),
                reply_to: None,
                reply_gone: false,
                reactions: Vec::new(),
                edited: false,
                pending: None,
                delay_secs: None,
            });
        }
        super::name_tags::tag_members(&mut room.members);
    });
    let mut rt = render(state, WINDOW_SIZE);
    let room = rt.state.chat.room().unwrap();
    let tag = |id| room.member(id).unwrap().tag.clone().unwrap();
    assert_ne!(tag(91), tag(92), "each identity has its own tag");
    for (id, key) in [(91, "moral-laptop"), (92, "moral-phone")] {
        assert!(
            rt.find(&format!("author-id-tag-{key}")).is_some(),
            "author line of {key}"
        );
        assert!(
            rt.find(&format!("member-id-tag-{id}")).is_some(),
            "member row {id}"
        );
        assert!(
            rt.find(&format!("author-impersonation-{key}")).is_none(),
            "{key} is not marked as an impostor"
        );
    }
    for uid in ["91", "92"] {
        rt.state.chat.open_member(uid);
        rt.invalidate();
        settle(&mut rt);
        assert!(rt.find("member-info-id-tag").is_some(), "dialog of {uid}");
        assert!(
            shows(&rt, "because another member's name looks the same."),
            "the dialog of {uid} says why the tag is there"
        );
        assert!(rt.find("member-impersonation").is_none());
        assert!(rt.find("member-tag-impersonation").is_none());
        key(&mut rt, Key::Escape);
        settle(&mut rt);
    }
    // A unique name gets no tag.
    assert!(rt.find("member-info-id-tag").is_none());
    let jonas = rt
        .state
        .chat
        .room()
        .unwrap()
        .members
        .iter()
        .find(|m| m.nickname == "Jonas")
        .unwrap()
        .id;
    assert!(rt.find(&format!("member-id-tag-{jonas}")).is_none());
}

/// freenet/river#1213: the tag's tooltip says why it is there. A tag cut from a name that
/// itself ends like a tag (forced, on a lone member) says so; a collision tag says what it is.
#[test]
fn the_tag_tooltip_follows_why_the_tag_is_shown() {
    use super::model::{Member, Message, Role};
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        let owner = room
            .members
            .iter()
            .find(|m| m.role == Role::Owner)
            .unwrap()
            .id;
        let mut time = room.messages.last().map_or(0, |m| m.time);
        for (id, name, key) in [
            (91, "Moralchad", "moral-laptop"),
            (92, "Moralchad", "moral-phone"),
            (93, "Ravon \u{b7} Q7AB", "ravon-forced"),
        ] {
            let mut m = Member::new(id, name, Role::Member);
            m.invited_by = Some(owner);
            room.members.push(m);
            time += 10;
            let mid = room.messages.last().map_or(0, |m| m.id) + 1;
            room.messages.push(Message {
                id: mid,
                key: key.into(),
                author: id,
                time,
                text: "hi".into(),
                source: String::new(),
                md: String::new(),
                reply_to: None,
                reply_gone: false,
                reactions: Vec::new(),
                edited: false,
                pending: None,
                delay_secs: None,
            });
        }
        super::name_tags::tag_members(&mut room.members);
    });
    let rt = render(state, WINDOW_SIZE);
    let collision = Some(super::name_tags::NAME_TAG_TOOLTIP.to_owned());
    let forced = Some(super::name_tags::LOOKS_TAGGED_TOOLTIP.to_owned());
    assert_ne!(collision, forced);
    assert_eq!(help_of(&rt, "member-id-tag-91"), collision);
    assert_eq!(help_of(&rt, "author-id-tag-moral-laptop"), collision);
    assert_eq!(help_of(&rt, "member-id-tag-93"), forced);
    assert_eq!(help_of(&rt, "author-id-tag-ravon-forced"), forced);
}

/// freenet/river#1213: the @mention popup tells two members with one name apart by the same
/// tag every other surface shows.
#[test]
fn the_mention_popup_shows_the_tag_of_a_colliding_name() {
    use super::model::{Member, Role};
    let mut state = connected();
    state.chat.edit_rooms(|rooms| {
        let room = &mut rooms[0];
        for id in [91, 92] {
            room.members
                .push(Member::new(id, "Moralchad", Role::Member));
        }
        super::name_tags::tag_members(&mut room.members);
    });
    let mut rt = render(state, WINDOW_SIZE);
    type_text(&mut rt, "@Moral");
    let popup = rt.state.chat.mention_popup().expect("the popup is open");
    assert_eq!(popup.candidates.len(), 2);
    assert!(popup.candidates.iter().all(|c| c.tag.is_some()));
}

/// Renaming yourself to a name another current member uses is refused with the reason, however
/// it is written; keeping your own name, or taking a free one, is not.
#[test]
fn renaming_to_a_name_in_use_is_refused() {
    let mut rt = own_dialog(|_| {});
    assert!(
        rt.find("member-nickname-error").is_none(),
        "your own current name"
    );
    for taken in ["Jonas", "jonas", "J0nas", "Jo nas", "jo_nas"] {
        type_nickname(&mut rt, taken);
        assert!(shows(&rt, super::name_tags::NAME_TAKEN_REFUSAL), "{taken}");
        press(&mut rt, "nickname-save");
        assert_eq!(sent(&mut rt), [], "{taken}");
        assert!(rt.find("nickname-save").is_some(), "the dialog stays open");
    }
    type_nickname(&mut rt, "Jonas 2");
    assert!(rt.find("member-nickname-error").is_none());
    press(&mut rt, "nickname-save");
    assert_eq!(
        sent(&mut rt),
        [Action::SetNickname {
            nickname: "Jonas 2".into()
        }]
    );
}

/// A name is free again once its holder left, and one you share already may be written anew.
#[test]
fn a_freed_name_and_a_shared_one_may_be_saved() {
    let mut rt = own_dialog(|rooms| rooms[0].members.retain(|m| m.nickname != "Jonas"));
    type_nickname(&mut rt, "jonas");
    press(&mut rt, "nickname-save");
    assert_eq!(sent(&mut rt).len(), 1);

    let mut rt = own_dialog(|rooms| own_name(&mut rooms[0], "Jonas"));
    type_nickname(&mut rt, "JONAS");
    press(&mut rt, "nickname-save");
    assert_eq!(sent(&mut rt).len(), 1);
}

/// A join whose nickname is taken goes back to the nickname prompt, once; the join goes on under
/// the one typed there, and its row offers the prompt again when it was closed.
#[test]
fn a_join_under_a_taken_name_asks_for_another() {
    let mut rt = node_rooms(|_| {});
    let work = |state| {
        let mut w = join_done(7, "some room");
        w.state = state;
        vec![w]
    };
    let taken = || super::WorkState::NameTaken {
        why: super::name_tags::NAME_TAKEN_REFUSAL.into(),
        nickname: "scottd".into(),
    };
    let show = |rt: &mut Runtime<RiverApp>, state| {
        rt.state.chat.show_work(work(state));
        rt.invalidate();
        settle(rt);
    };
    show(&mut rt, super::WorkState::Working);
    assert!(rt.find("join-nickname").is_none());
    show(&mut rt, taken());
    assert!(rt.find("join-nickname").is_some());
    assert!(rt.find("invite-code").is_none(), "only the nickname");
    assert_eq!(rt.state.chat.form.nickname.text, "scottd");
    assert!(shows(&rt, super::name_tags::NAME_TAKEN_REFUSAL));

    // Closed: the same news does not open it again, the row's button does.
    rt.state.chat.close_dialog();
    show(&mut rt, taken());
    assert!(rt.find("join-nickname").is_none());
    press(&mut rt, "work-rename-7");
    settle(&mut rt);
    rt.state.chat.form.nickname.replace_text("  ");
    press(&mut rt, "form-submit");
    assert_eq!(sent(&mut rt), [], "a nickname is needed");
    rt.state.chat.form.nickname.replace_text(" Scott E ");
    press(&mut rt, "form-submit");
    assert_eq!(
        sent(&mut rt),
        [Action::JoinAs {
            id: 7,
            nickname: "Scott E".into()
        }]
    );
    assert!(rt.state.chat.form.open.is_none());

    // Taken too: asked again. Not over a dialog that is open; and gone with its join.
    show(&mut rt, super::WorkState::Working);
    show(&mut rt, taken());
    assert_eq!(rt.state.chat.form.rejoin, Some(7));
    show(&mut rt, super::WorkState::Working);
    assert!(rt.state.chat.form.open.is_none());
    rt.state.chat.open_dialog(super::DialogKind::Create);
    show(&mut rt, taken());
    assert_eq!(rt.state.chat.form.open, Some(super::DialogKind::Create));
}

// The notice on join: the name joined with is already in use (freenet/river#1213) -----------------

/// A join of the first example room that finished, where `edit` has set up its members. The
/// window shows the joined room; the room list was refreshed once with the finished join.
fn joined(edit: impl FnOnce(&mut Vec<super::Room>)) -> Runtime<RiverApp> {
    let mut rt = node_rooms(edit);
    let key = rt.state.chat.room().unwrap().key.clone();
    rt.state.chat.show_work(vec![join_done(1, &key)]);
    rt.invalidate();
    settle(&mut rt);
    rt
}

fn join_done(id: u64, room: &str) -> super::WorkView {
    super::WorkView {
        id,
        what: "Joining a room".into(),
        room: Some(room.into()),
        joined_existing: false,
        state: super::WorkState::Done { room: room.into() },
    }
}

/// Rename the user's own member in `room`.
fn own_name(room: &mut super::Room, name: &str) {
    let me = room.me;
    let m = room.members.iter_mut().find(|m| m.id == me).unwrap();
    m.nickname = name.to_owned();
    m.named = true;
}

#[test]
fn a_join_under_a_name_in_use_shows_one_informational_notice() {
    let rt = joined(|rooms| own_name(&mut rooms[0], "jonas"));
    assert!(rt.find("join-name-notice").is_some());
    assert!(shows(&rt, super::name_tags::NAME_TAKEN_ON_JOIN));
    assert!(rt.find("join-name-notice-dismiss").is_some());
}

#[test]
fn a_join_under_a_unique_name_shows_no_notice() {
    let rt = joined(|rooms| own_name(&mut rooms[0], "Sam the Second"));
    assert!(rt.find("join-name-notice").is_none());
    assert!(!shows(&rt, super::name_tags::NAME_TAKEN_ON_JOIN));
}

/// The user's own entry is never "another member", and a member shown under a placeholder has
/// no name to share.
#[test]
fn the_join_notice_ignores_your_own_entry_and_stand_ins() {
    let rt = joined(|rooms| {
        own_name(&mut rooms[0], "jonas");
        for m in &mut rooms[0].members {
            if m.nickname == "Jonas" {
                m.named = false;
            }
        }
    });
    assert!(rt.find("join-name-notice").is_none());
}

/// A newcomer who has not written is a current member the tags count, so the notice does.
#[test]
fn the_join_notice_counts_a_silent_newcomer() {
    let rt = joined(|rooms| {
        own_name(&mut rooms[0], "Kit");
        rooms[0].silent_names.push((777, "KIT".into()));
    });
    assert!(rt.find("join-name-notice").is_some());
}

/// A create finishes the same way a join does, but has no name to check.
#[test]
fn finishing_a_create_shows_no_join_notice() {
    let mut rt = node_rooms(|rooms| own_name(&mut rooms[0], "jonas"));
    let key = rt.state.chat.room().unwrap().key.clone();
    let mut w = join_done(1, &key);
    w.room = None;
    rt.state.chat.show_work(vec![w]);
    rt.invalidate();
    settle(&mut rt);
    assert!(rt.find("join-name-notice").is_none());
}

#[test]
fn a_dismissed_join_notice_stays_dismissed_and_is_not_shown_again_on_a_sync() {
    let mut rt = joined(|rooms| own_name(&mut rooms[0], "jonas"));
    press(&mut rt, "join-name-notice-dismiss");
    settle(&mut rt);
    assert!(rt.find("join-name-notice").is_none());
    // The next syncs: the same rooms again, and the same finished join reported again.
    let key = rt.state.chat.room().unwrap().key.clone();
    let mut rooms = rt.state.chat.rooms().to_vec();
    for _ in 0..2 {
        rt.state
            .chat
            .show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, 29_000_000);
        rt.state.chat.show_work(vec![join_done(1, &key)]);
    }
    rooms.clear();
    rt.invalidate();
    settle(&mut rt);
    assert!(rt.find("join-name-notice").is_none());
    assert!(!rt.state.chat.join_name_notice(&key));
}

/// Decided once, when the user's own record is in the room: a room whose own name has not
/// arrived yet is checked when it does, and is not checked again after that.
#[test]
fn the_join_is_checked_once_the_own_record_arrives_and_only_then() {
    let mut rt = node_rooms(|rooms| {
        own_name(&mut rooms[0], "jonas");
        let me = rooms[0].me;
        rooms[0]
            .members
            .iter_mut()
            .find(|m| m.id == me)
            .unwrap()
            .named = false;
    });
    let key = rt.state.chat.room().unwrap().key.clone();
    rt.state.chat.show_work(vec![join_done(1, &key)]);
    assert!(
        !rt.state.chat.join_name_notice(&key),
        "own name not known yet"
    );
    // The record arrives.
    let mut rooms = rt.state.chat.rooms().to_vec();
    let me = rooms[0].me;
    rooms[0]
        .members
        .iter_mut()
        .find(|m| m.id == me)
        .unwrap()
        .named = true;
    rt.state
        .chat
        .show_node_rooms(rooms.clone(), None, super::LinkStatus::Live, 29_000_000);
    assert!(rt.state.chat.join_name_notice(&key));
    // It was decided: a later rename to a unique name does not take it back.
    let mut renamed = rooms.clone();
    own_name(&mut renamed[0], "Sam the Second");
    rt.state
        .chat
        .show_node_rooms(renamed, None, super::LinkStatus::Live, 29_000_000);
    assert!(rt.state.chat.join_name_notice(&key));
    // And once dismissed, a later collision does not raise a second one.
    rt.state.chat.dismiss_join_name_notice(&key);
    rt.state
        .chat
        .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_000);
    assert!(!rt.state.chat.join_name_notice(&key));
}

/// A member of the first example room other than the user, renamed to `name`.
fn rename_other(rooms: &mut [super::Room], name: &str) {
    let me = rooms[0].me;
    let other = rooms[0].members.iter_mut().find(|m| m.id != me).unwrap();
    other.nickname = name.to_owned();
    other.named = true;
}

/// The user's own record in the first example room, not yet arrived.
fn own_record_pending(rooms: &mut [super::Room], name: &str) {
    own_name(&mut rooms[0], name);
    let me = rooms[0].me;
    rooms[0]
        .members
        .iter_mut()
        .find(|m| m.id == me)
        .unwrap()
        .named = false;
}

/// The list as the node sends it, with the user's own record arrived (named) or not.
fn own_record_arrives(rt: &mut Runtime<RiverApp>) {
    rt.state.chat.edit_rooms(|rooms| {
        let me = rooms[0].me;
        rooms[0]
            .members
            .iter_mut()
            .find(|m| m.id == me)
            .unwrap()
            .named = true;
    });
}

fn live_list(rt: &mut Runtime<RiverApp>, rooms: Vec<super::Room>) {
    rt.state
        .chat
        .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_000);
}

/// Decided once, at the join: another member taking the name later is not a collision at join.
#[test]
fn a_member_taking_your_name_after_the_join_shows_no_notice() {
    let mut rt = joined(|rooms| own_name(&mut rooms[0], "Sam the Second"));
    let key = rt.state.chat.room().unwrap().key.clone();
    let mut rooms = rt.state.chat.rooms().to_vec();
    rename_other(&mut rooms, "Sam the Second");
    live_list(&mut rt, rooms);
    assert!(!rt.state.chat.join_name_notice(&key));
}

/// A complete list without the room takes its notice and its pending mark; a finished join
/// still in the work list keeps its mark while its room is on the way.
#[test]
fn a_full_list_without_the_room_ends_its_join_marks() {
    let mut rt = joined(|rooms| own_name(&mut rooms[0], "jonas"));
    let key = rt.state.chat.room().unwrap().key.clone();
    assert!(rt.state.chat.join_name_notice(&key));
    let all = rt.state.chat.rooms().to_vec();
    let without: Vec<super::Room> = all.iter().filter(|r| r.key != key).cloned().collect();
    live_list(&mut rt, without.clone());
    assert!(!rt.state.chat.join_name_notice(&key), "the notice goes");
    // The room comes back (the same colliding name) with no new join: no notice.
    live_list(&mut rt, all.clone());
    assert!(!rt.state.chat.join_name_notice(&key));

    // A finished join whose room is not in the list yet keeps its mark ...
    let mut rt = node_rooms(|rooms| own_name(&mut rooms[0], "jonas"));
    let key = rt.state.chat.room().unwrap().key.clone();
    let all = rt.state.chat.rooms().to_vec();
    let without: Vec<super::Room> = all.iter().filter(|r| r.key != key).cloned().collect();
    live_list(&mut rt, without.clone());
    rt.state.chat.show_work(vec![join_done(1, &key)]);
    live_list(&mut rt, without.clone());
    live_list(&mut rt, all.clone());
    assert!(rt.state.chat.join_name_notice(&key), "decided on arrival");

    // ... and a finished join that was put away does not: its mark goes with the next full
    // list, so the room arriving later is not judged.
    let mut rt = node_rooms(|rooms| own_name(&mut rooms[0], "jonas"));
    let key = rt.state.chat.room().unwrap().key.clone();
    let all = rt.state.chat.rooms().to_vec();
    let without: Vec<super::Room> = all.iter().filter(|r| r.key != key).cloned().collect();
    live_list(&mut rt, without.clone());
    rt.state.chat.show_work(vec![join_done(1, &key)]);
    rt.state.chat.show_work(Vec::new());
    live_list(&mut rt, without);
    live_list(&mut rt, all);
    assert!(!rt.state.chat.join_name_notice(&key));
}

/// A join of a room that was joined before: the old banner does not stand for the new join.
#[test]
fn a_rejoin_does_not_show_the_old_notice() {
    let mut rt = joined(|rooms| own_name(&mut rooms[0], "jonas"));
    let key = rt.state.chat.room().unwrap().key.clone();
    assert!(rt.state.chat.join_name_notice(&key));
    let mut rooms = rt.state.chat.rooms().to_vec();
    own_name(&mut rooms[0], "Sam the Second");
    live_list(&mut rt, rooms);
    assert!(
        rt.state.chat.join_name_notice(&key),
        "decided at the first join"
    );
    rt.state.chat.show_work(vec![join_done(2, &key)]);
    assert!(!rt.state.chat.join_name_notice(&key));
}

/// An invitation accepted by a member keeps the name the room held: this join chose none.
#[test]
fn a_join_that_found_you_already_a_member_shows_no_notice() {
    let mut rt = node_rooms(|rooms| own_name(&mut rooms[0], "jonas"));
    let key = rt.state.chat.room().unwrap().key.clone();
    let mut w = join_done(1, &key);
    w.joined_existing = true;
    rt.state.chat.show_work(vec![w]);
    assert!(!rt.state.chat.join_name_notice(&key));
    // The control: the same join that did add a member shows it.
    let mut rt = node_rooms(|rooms| own_name(&mut rooms[0], "jonas"));
    rt.state.chat.show_work(vec![join_done(1, &key)]);
    assert!(rt.state.chat.join_name_notice(&key));
}

/// Renaming in the room ends the check and the notice of the name joined with.
#[test]
fn renaming_in_the_room_ends_its_join_marks() {
    // Pending: the own record has not arrived when the user renames.
    let mut rt = own_dialog(|rooms| own_record_pending(rooms, "jonas"));
    let key = rt.state.chat.room().unwrap().key.clone();
    rt.state.chat.show_work(vec![join_done(1, &key)]);
    type_nickname(&mut rt, "Sam the Second");
    press(&mut rt, "nickname-save");
    own_record_arrives(&mut rt);
    assert!(!rt.state.chat.join_name_notice(&key));
    // Notice up.
    let mut rt = own_dialog(|rooms| own_name(&mut rooms[0], "jonas"));
    rt.state.chat.show_work(vec![join_done(1, &key)]);
    assert!(rt.state.chat.join_name_notice(&key));
    type_nickname(&mut rt, "Sam the Second");
    press(&mut rt, "nickname-save");
    assert!(!rt.state.chat.join_name_notice(&key));
}

/// Leaving the room ends its marks too: it may come back under another join.
#[test]
fn leaving_the_room_ends_its_join_marks() {
    let mut rt = node_rooms(|rooms| own_record_pending(rooms, "jonas"));
    let key = rt.state.chat.room().unwrap().key.clone();
    rt.state.chat.show_work(vec![join_done(1, &key)]);
    rt.state.chat.open_details();
    rt.state.chat.ask_leave();
    rt.state.chat.confirm_leave();
    own_record_arrives(&mut rt);
    assert!(!rt.state.chat.join_name_notice(&key), "pending ended");

    let mut rt = joined(|rooms| own_name(&mut rooms[0], "jonas"));
    assert!(rt.state.chat.join_name_notice(&key));
    rt.state.chat.open_details();
    rt.state.chat.ask_leave();
    rt.state.chat.confirm_leave();
    assert!(!rt.state.chat.join_name_notice(&key), "notice ended");
}

/// Every way into the list decides a join, not only a node update: an in-place edit does.
#[test]
fn a_join_is_decided_by_an_edit_of_the_list_too() {
    let mut rt = node_rooms(|rooms| own_record_pending(rooms, "jonas"));
    let key = rt.state.chat.room().unwrap().key.clone();
    rt.state.chat.show_work(vec![join_done(1, &key)]);
    assert!(!rt.state.chat.join_name_notice(&key));
    own_record_arrives(&mut rt);
    assert!(rt.state.chat.join_name_notice(&key));
}

// Surfaces that show a tagged name (freenet/river#1213), checked as drawn -------------------------

/// Two identities called Moralchad in the first example room, tagged, each with a message; the
/// second message is also a reply to the first. Returns each one's tag.
fn two_moralchads(room: &mut super::Room) -> (String, String) {
    use super::model::{Member, Message, ReplyTo, Role};
    let owner = room
        .members
        .iter()
        .find(|m| m.role == Role::Owner)
        .unwrap()
        .id;
    let mut time = room.messages.last().map_or(0, |m| m.time);
    let mut first = 0;
    for (n, (id, key)) in [(91, "moral-laptop"), (92, "moral-phone")]
        .into_iter()
        .enumerate()
    {
        let mut m = Member::new(id, "Moralchad", Role::Member);
        m.invited_by = Some(owner);
        room.members.push(m);
        time += 10;
        let mid = room.messages.last().map_or(0, |m| m.id) + 1;
        if n == 0 {
            first = mid;
        }
        room.messages.push(Message {
            id: mid,
            key: key.into(),
            author: id,
            time,
            text: "hi there".into(),
            source: String::new(),
            md: String::new(),
            reply_to: (n == 1).then(|| ReplyTo {
                message: first,
                author: 91,
                preview: "quoted words".into(),
            }),
            reply_gone: false,
            reactions: Vec::new(),
            edited: false,
            pending: None,
            delay_secs: None,
        });
    }
    super::name_tags::tag_members(&mut room.members);
    let tag = |id| room.member(id).unwrap().tag.clone().unwrap();
    (tag(91), tag(92))
}

#[test]
fn the_mention_popup_draws_each_candidates_own_tag() {
    let mut tags = None;
    let mut rt = node_rooms(|rooms| tags = Some(two_moralchads(&mut rooms[0])));
    let (a, b) = tags.unwrap();
    assert_ne!(a, b, "the two candidates are told apart");
    type_text(&mut rt, "@Moral");
    let popup = rt.state.chat.mention_popup().expect("the popup is open");
    assert_eq!(popup.candidates.len(), 2);
    // Each candidate's own row draws that candidate's own tag.
    let elements = rt.elements();
    for c in &popup.candidates {
        let key = format!("mention-popup-option-{}", c.uid);
        let option = elements
            .iter()
            .find(|e| e.key.as_deref() == Some(key.as_str()))
            .unwrap_or_else(|| panic!("no row {key}"));
        let own: Vec<&str> = elements
            .iter()
            .filter(|e| e.path.starts_with(&option.path) && e.path != option.path)
            .filter_map(|e| e.text.as_deref())
            .collect();
        let tag = c.tag.as_deref().expect("a colliding name has a tag");
        assert!(
            [&a, &b].contains(&&tag.to_owned()),
            "{tag} is one of the two"
        );
        assert!(own.contains(&tag), "row {key} draws {tag}: {own:?}");
    }
    let tags: Vec<_> = popup.candidates.iter().map(|c| c.tag.clone()).collect();
    assert_ne!(tags[0], tags[1], "told apart, row by row");
}

#[test]
fn a_reply_quote_draws_the_quoted_authors_tag() {
    let mut tags = None;
    let rt = node_rooms(|rooms| tags = Some(two_moralchads(&mut rooms[0])));
    let (a, b) = tags.unwrap();
    assert!(
        shows(&rt, &format!("Moralchad \u{b7} {a}  quoted words")),
        "{:?}",
        texts(&rt)
    );
    assert!(
        !shows(&rt, &format!("Moralchad \u{b7} {b}  quoted words")),
        "the quote names the quoted author, not the replier"
    );
}

#[test]
fn a_search_result_draws_the_authors_tag() {
    let mut tags = None;
    let mut rt = node_rooms(|rooms| tags = Some(two_moralchads(&mut rooms[0])));
    let (a, b) = tags.unwrap();
    rt.update(|s, _| assert!(s.chat.search_chord()));
    rt.state
        .chat
        .search
        .as_mut()
        .unwrap()
        .query
        .replace_text("hi there");
    rt.invalidate();
    settle(&mut rt);
    // The rows' own labels: the same names are drawn in the conversation behind the panel.
    let rows: Vec<String> = rt
        .elements()
        .into_iter()
        .filter(|e| {
            e.key
                .as_deref()
                .is_some_and(|k| k.starts_with("search-row-"))
        })
        .filter_map(|e| e.label)
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for tag in [&a, &b] {
        let want = format!("Moralchad \u{b7} {tag}: hi there");
        assert!(rows.contains(&want), "{want}: {rows:?}");
    }
}

/// A newcomer who has not written holds their name too, as for the tags.
#[test]
fn renaming_to_a_silent_newcomers_name_is_refused() {
    let mut rt = own_dialog(|rooms| rooms[0].silent_names.push((777, "Quill".into())));
    type_nickname(&mut rt, "quill");
    assert!(rt.find("member-nickname-error").is_some());
    type_nickname(&mut rt, "Sam the Second");
    assert!(rt.find("member-nickname-error").is_none());
}

/// The screenshot scene for the join notice shows it.
#[test]
fn the_join_notice_scene_draws_the_notice() {
    let apply = crate::SCENES
        .iter()
        .find(|(n, _)| *n == "chat-join-name-taken")
        .expect("the scene")
        .1;
    let mut s = RiverApp::detached();
    apply(&mut s);
    let rt = render(s, WINDOW_SIZE);
    assert!(rt.find("join-name-notice").is_some());
    assert!(shows(&rt, super::name_tags::NAME_TAKEN_ON_JOIN));
}

// Sponsoring a newcomer (freenet/river#1222) ----------------------------------------------------

/// The author of the open room's newest message from someone else (on screen), as a newcomer
/// whose marker does `mark` for the viewer.
fn with_newcomer(mark: super::model::NewcomerMark) -> (Runtime<RiverApp>, i64) {
    let mut rt = node_rooms(|_| {});
    let room = rt.state.chat.room().unwrap();
    let latest_msg = room
        .messages
        .iter()
        .rev()
        .find(|m| m.author != room.me)
        .unwrap();
    let (author, latest_id) = (latest_msg.author, latest_msg.id);
    let jonas = room.member(author).unwrap().clone();
    rt.state.chat.edit_rooms(|r| {
        r[0].newcomers = vec![super::model::Newcomer {
            uid: jonas.uid.clone(),
            full_id: jonas.full_id,
            name: jonas.nickname.clone(),
            mark,
            latest_message: Some(latest_id),
        }];
    });
    if !rt.state.chat.members_open {
        rt.state.chat.toggle_members(false);
    }
    redraw_now(&mut rt);
    settle(&mut rt);
    (rt, jonas.full_id)
}

/// The key of the newcomer's marker in `place`: on their newest message for "message".
fn mark_key(rt: &Runtime<RiverApp>, place: &str, id: i64) -> String {
    if place != "message" {
        return format!("newcomer-mark-{place}-{id}");
    }
    rt.elements()
        .into_iter()
        .filter_map(|e| e.key)
        .rfind(|k| k.starts_with("newcomer-mark-message-") && k.ends_with(&format!("-{id}")))
        .expect("a marker on their message")
}

fn element(rt: &Runtime<RiverApp>, key: &str) -> rune::ElementInfo {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("no element {key}"))
}

/// The members panel's Invite someone is dimmed for a newcomer, with the reason beside it,
/// and left alone for a member (the web UI's disabled button).
#[test]
fn invite_someone_is_dimmed_for_a_newcomer_with_the_reason() {
    let why = super::view::INVITE_AFTER_SPONSOR;
    let open = |newcomer: bool| {
        let mut rt = node_rooms(|rooms| {
            for r in rooms {
                if newcomer {
                    // Only the invite flag, not the note: the button follows the flag.
                    r.newcomer_cannot_invite = true;
                }
            }
        });
        if !rt.state.chat.members_open {
            rt.state.chat.toggle_members(false);
        }
        redraw_now(&mut rt);
        settle(&mut rt);
        rt
    };
    let rt = open(true);
    let invite = element(&rt, "invite");
    assert!(
        invite.opacity < 0.9,
        "drawn dimmed: a newcomer's invitation would never be accepted"
    );
    assert_eq!(invite.help.as_deref(), Some(why));
    assert!(shows(&rt, why));
    assert!(rt.find("invite-newcomer-hint").is_some());
    let rt = open(false);
    assert!(rt.find("invite-newcomer-hint").is_none());
    assert_ne!(element(&rt, "invite").help.as_deref(), Some(why));
}

#[test]
fn a_newcomers_marker_sponsors_them_with_one_press_and_only_once() {
    for place in ["member", "message", "waiting"] {
        let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsor);
        let key = mark_key(&rt, place, id);
        let e = element(&rt, &key);
        assert_eq!(e.role, "button", "{place}");
        let expected_help = if place == "waiting" {
            super::newcomer_sponsor::WAITING_SPONSOR_TOOLTIP
        } else {
            super::newcomer_sponsor::SPONSOR_TOOLTIP
        };
        assert_eq!(e.help.as_deref(), Some(expected_help), "{place}");
        assert!(
            e.label.as_deref().unwrap().starts_with("Sponsor "),
            "{place}: {:?}",
            e.label
        );
        assert!(shows(&rt, "NEW · SPONSOR"));
        assert!(shows(&rt, "1 newcomer waiting for a sponsor"));
        press(&mut rt, &key);
        // No dialog: one command, and the marker is on its way at once.
        assert!(rt.state.chat.member_modal.is_none(), "{place}");
        assert_eq!(sent(&mut rt), [Action::Sponsor { target: id }], "{place}");
        assert!(shows(&rt, super::newcomer_sponsor::SENDING), "{place}");
        assert!(shows(&rt, "Sponsoring"), "{place}");
        // A second press sends nothing.
        if rt.find(&key).is_some() {
            press(&mut rt, &key);
        }
        rt.state.chat.sponsor(id);
        assert!(sent(&mut rt).is_empty(), "{place}");
    }
}

/// One press sends one sponsorship at once: nothing is held, and no Undo is offered anywhere.
#[test]
fn one_press_sponsors_at_once_with_no_undo() {
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsor);
    let key = mark_key(&rt, "member", id);
    press(&mut rt, &key);
    assert_eq!(sent(&mut rt), [Action::Sponsor { target: id }]);
    assert!(shows(&rt, super::newcomer_sponsor::SENDING));
    redraw_now(&mut rt);
    settle(&mut rt);
    assert!(!shows(&rt, "Undo"), "no Undo is offered");
    assert!(rt.find(&format!("sponsor-undo-{id}")).is_none());
    assert!(rt.find(&format!("sponsor-hold-{id}")).is_none());
}

#[test]
fn enter_on_a_focused_marker_sponsors() {
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsor);
    let want = format!("newcomer-mark-member-{id}");
    let mut reached = false;
    for _ in 0..120 {
        key(&mut rt, Key::Tab);
        if rt
            .elements()
            .into_iter()
            .any(|e| e.focused && e.key.as_deref() == Some(want.as_str()))
        {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab never reached {want}");
    key(&mut rt, Key::Enter);
    assert_eq!(sent(&mut rt), [Action::Sponsor { target: id }]);
}

#[test]
fn a_plain_marker_is_no_control_and_a_full_room_says_why() {
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Inert);
    let key = format!("newcomer-mark-member-{id}");
    let e = element(&rt, &key);
    assert_ne!(e.role, "button");
    assert!(!e.focusable);
    assert_eq!(
        e.help.as_deref(),
        Some(super::newcomer_sponsor::INERT_TOOLTIP)
    );
    assert!(rt.find("newcomers-waiting").is_none(), "no prompt");
    press(&mut rt, &key);
    rt.state.chat.sponsor(id);
    assert!(sent(&mut rt).is_empty());

    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::NearlyFull { held: 9, max: 10 });
    let key = mark_key(&rt, "message", id);
    let e = element(&rt, &key);
    assert_ne!(e.role, "button");
    let why = "The room is nearly full (9 of 10 members), so new members can't be sponsored.";
    assert!(e.help.as_deref().unwrap().ends_with(why));
    assert!(e.label.as_deref().unwrap().ends_with(why));
    assert!(shows(&rt, why), "the prompt says it too");
    press(&mut rt, &key);
    rt.state.chat.sponsor(id);
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn a_refused_sponsorship_offers_to_sponsor_again() {
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsoring(
        super::model::Pending {
            entry: 4,
            failed: Some("Freenet refused it: no".into()),
            retry: true,
        },
    ));
    assert!(shows(&rt, "NEW · SPONSOR AGAIN"));
    press(&mut rt, &format!("newcomer-mark-member-{id}"));
    assert_eq!(sent(&mut rt), [Action::Sponsor { target: id }]);
}

/// One that Retry cannot send again is no control, in the marker or in the waiting list: both
/// say so, and name the way to try again.
#[test]
fn an_unconfirmed_sponsorship_is_not_offered_again() {
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsoring(
        super::model::Pending {
            entry: 4,
            failed: Some("Freenet never answered it.".into()),
            retry: false,
        },
    ));
    assert!(shows(&rt, super::newcomer_sponsor::NOT_CONFIRMED));
    assert!(shows(&rt, "Not confirmed"));
    assert!(!shows(&rt, "NEW · SPONSOR AGAIN"));
    assert!(!shows(&rt, super::newcomer_sponsor::SENDING));
    for place in ["member", "waiting"] {
        let key = format!("newcomer-mark-{place}-{id}");
        let help = element(&rt, &key).help.unwrap();
        assert!(help.contains("Freenet never answered it."), "{help}");
        assert!(help.ends_with("dismiss its notice first."), "{help}");
        press(&mut rt, &key);
    }
    rt.state.chat.sponsor(id);
    assert!(sent(&mut rt).is_empty());
}

/// The accessibility node keyed `key` in `tree`, with the names of the nodes above it.
fn a11y_node<'a>(
    tree: &'a serde_json::Value,
    key: &str,
    above: &mut Vec<String>,
) -> Option<&'a serde_json::Value> {
    if tree["key"].as_str() == Some(key) {
        return Some(tree);
    }
    let name = tree["name"].as_str().unwrap_or_default().to_owned();
    for c in tree["children"].as_array().into_iter().flatten() {
        above.push(name.clone());
        if let Some(n) = a11y_node(c, key, above) {
            return Some(n);
        }
        above.pop();
    }
    None
}

#[test]
fn pressing_the_marker_in_a_member_row_sponsors_and_does_not_open_the_dialog() {
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsor);
    let key = format!("newcomer-mark-member-{id}");
    // The marker sits inside the row, which is itself a button opening the member dialog.
    let mark = element(&rt, &key);
    let row = rt
        .elements()
        .into_iter()
        .filter(|e| e.role == "button")
        .filter(|e| {
            e.label
                .as_deref()
                .is_some_and(|l| l.starts_with("Member info: "))
        })
        .find(|e| mark.path.starts_with(&format!("{}/", e.path)))
        .expect("the marker is inside a member row");
    press(&mut rt, &key);
    assert_eq!(sent(&mut rt), [Action::Sponsor { target: id }]);
    assert!(
        rt.state.chat.member_modal.is_none(),
        "a press on the marker only sponsors"
    );
    // The rest of the row still opens the dialog (so the check above can fail).
    let (x, y) = (row.rect[0] + 20.0, row.rect[1] + row.rect[3] / 2.0);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.1);
    rt.frame(0.2);
    assert!(rt.state.chat.member_modal.is_some(), "the row opens it");
}

#[test]
fn a_screen_reader_finds_the_sponsor_marker_inside_the_member_row() {
    let (rt, id) = with_newcomer(super::model::NewcomerMark::Sponsor);
    let tree = rt.accessibility_json();
    let mut above = Vec::new();
    let key = format!("newcomer-mark-member-{id}");
    let node = a11y_node(&tree, &key, &mut above)
        .unwrap_or_else(|| panic!("the marker is not in the accessibility tree: {tree}"));
    assert_eq!(node["role"], "button", "{node}");
    assert!(
        node["name"]
            .as_str()
            .is_some_and(|n| n.starts_with("Sponsor ")),
        "{node}"
    );
    assert!(
        above.iter().any(|n| n.starts_with("Member info: ")),
        "the row is still there around it: {above:?}"
    );
}

#[test]
fn space_on_a_focused_marker_sponsors() {
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsor);
    let want = format!("newcomer-mark-member-{id}");
    let mut reached = false;
    for _ in 0..120 {
        key(&mut rt, Key::Tab);
        if rt
            .elements()
            .into_iter()
            .any(|e| e.focused && e.key.as_deref() == Some(want.as_str()))
        {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab never reached {want}");
    key(&mut rt, Key::Text(" ".into()));
    assert_eq!(sent(&mut rt), [Action::Sponsor { target: id }]);
    assert!(rt.state.chat.member_modal.is_none(), "Space only sponsors");
}

#[test]
fn the_newcomers_prompt_stays_while_the_member_search_is_open() {
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsor);
    assert!(rt.find("newcomers-waiting").is_some());
    rt.update(|s, _| s.chat.toggle_member_search());
    redraw_now(&mut rt);
    settle(&mut rt);
    assert!(rt.state.chat.member_search.open);
    assert!(
        rt.find("newcomers-waiting").is_some(),
        "kept, as on the web"
    );
    let key = format!("newcomer-mark-waiting-{id}");
    press(&mut rt, &key);
    assert_eq!(sent(&mut rt), [Action::Sponsor { target: id }]);
}

#[test]
fn waiting_list_uses_explicit_sponsor_button_and_keeps_compact_tags_elsewhere() {
    let texts_under = |rt: &Runtime<RiverApp>, key: &str| -> Vec<String> {
        let parent = element(rt, key);
        let prefix = format!("{}/", parent.path);
        rt.elements()
            .into_iter()
            .filter(|e| e.path == parent.path || e.path.starts_with(&prefix))
            .filter_map(|e| e.text)
            .collect()
    };
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsor);
    assert_eq!(
        texts_under(&rt, &format!("newcomer-mark-waiting-{id}")),
        vec!["Sponsor"]
    );
    assert_eq!(
        texts_under(&rt, &format!("newcomer-mark-member-{id}")),
        vec!["NEW · SPONSOR"]
    );
    let msg_mark = mark_key(&rt, "message", id);
    assert_eq!(texts_under(&rt, &msg_mark), vec!["NEW · SPONSOR"]);

    press(&mut rt, &format!("newcomer-mark-waiting-{id}"));
    assert_eq!(
        texts_under(&rt, &format!("newcomer-mark-waiting-{id}")),
        vec!["Sponsoring…"]
    );

    let (rt_retry, id_retry) = with_newcomer(super::model::NewcomerMark::Sponsoring(
        super::model::Pending {
            entry: 4,
            failed: Some("Freenet refused it: no".into()),
            retry: true,
        },
    ));
    assert_eq!(
        texts_under(&rt_retry, &format!("newcomer-mark-waiting-{id_retry}")),
        vec!["Retry"]
    );
    assert_eq!(
        texts_under(&rt_retry, &format!("newcomer-mark-member-{id_retry}")),
        vec!["NEW · SPONSOR AGAIN"]
    );

    let (rt_full, id_full) =
        with_newcomer(super::model::NewcomerMark::NearlyFull { held: 9, max: 10 });
    assert!(
        rt_full
            .find(&format!("newcomer-mark-waiting-{id_full}"))
            .is_none(),
        "no disabled NEW tag in the waiting list when the room is nearly full"
    );
}

#[test]
fn waiting_list_surfaces_jump_to_message_or_no_visible_messages_and_clears_overlay() {
    let (mut rt, id) = with_newcomer(super::model::NewcomerMark::Sponsor);
    let jump_key = format!("newcomer-jump-{id}");
    assert!(rt.find(&jump_key).is_some(), "Jump to message offered");
    assert!(shows(&rt, super::newcomer_sponsor::JUMP_TO_MESSAGE));
    assert!(!shows(&rt, super::newcomer_sponsor::NO_VISIBLE_MESSAGES));

    // When members_overlay is open (narrow layout), jumping closes the overlay and highlights.
    let (room_key, target_key) = {
        let r = rt.state.chat.room().unwrap();
        let msg_id = r.newcomers[0].latest_message.unwrap();
        let key = r
            .messages
            .iter()
            .find(|m| m.id == msg_id)
            .unwrap()
            .key
            .clone();
        (r.key.clone(), key)
    };
    rt.state.chat.members_overlay = true;
    redraw_now(&mut rt);
    settle(&mut rt);
    press(&mut rt, &jump_key);
    assert!(!rt.state.chat.members_overlay, "overlay closed on jump");
    assert_eq!(
        rt.state
            .chat
            .flash
            .as_ref()
            .map(|f| (f.room.as_str(), f.message.as_str())),
        Some((room_key.as_str(), target_key.as_str())),
        "jump must flash the newcomer's latest visible message"
    );
    assert_eq!(
        rt.state
            .chat
            .reveal
            .as_ref()
            .map(|r| (r.room.as_str(), r.message.as_str())),
        Some((room_key.as_str(), target_key.as_str())),
        "jump must reveal the newcomer's latest visible message"
    );

    // When latest_message is None, show the no-visible-messages note and no jump button.
    rt.state.chat.edit_rooms(|r| {
        r[0].newcomers[0].latest_message = None;
    });
    redraw_now(&mut rt);
    settle(&mut rt);
    assert!(rt.find(&jump_key).is_none());
    assert!(shows(&rt, super::newcomer_sponsor::NO_VISIBLE_MESSAGES));
}

#[test]
fn newcomer_reaction_and_delete_surfaces_warn_before_eviction() {
    let mut rt = node_rooms(|rooms| {
        let r = &mut rooms[0];
        let mine: Vec<String> = r
            .messages
            .iter()
            .filter(|m| m.author == r.me)
            .map(|m| m.key.clone())
            .collect();
        assert!(mine.len() >= 2);
        let mut key_indices = std::collections::HashMap::new();
        key_indices.insert(mine[0].clone(), 0);
        key_indices.insert(mine[1].clone(), 1);
        r.newcomer_note =
            Some("Newcomers keep their 2 latest messages until a member sponsors them.".into());
        r.newcomer_send_warning = Some(crate::rooms::outbox::SEND_WARNING.to_owned());
        r.newcomer_eviction = Some(super::model::NewcomerEviction {
            allowance: 2,
            records: vec![true, true],
            key_indices,
        });
    });
    let (first_mine, second_mine) = {
        let r = rt.state.chat.room().unwrap();
        let mine: Vec<String> = r
            .messages
            .iter()
            .filter(|m| m.author == r.me)
            .map(|m| m.key.clone())
            .collect();
        (mine[0].clone(), mine[1].clone())
    };
    assert!(rt.find("newcomer-send-warning").is_some());
    // Open picker on first_mine: banner warns that reacting will remove oldest message.
    rt.update(|s, _| s.chat.picker = Some(first_mine.clone()));
    redraw_now(&mut rt);
    settle(&mut rt);
    assert!(shows(&rt, crate::rooms::outbox::REACT_WARNING));
    let pick0 = element(&rt, &format!("pick-{first_mine}-0"));
    assert_eq!(
        pick0.help.as_deref(),
        Some(crate::rooms::outbox::REACT_WARNING)
    );
    rt.update(|s, _| s.chat.picker = None);

    // Deleting the oldest of two held messages does NOT evict the remaining message.
    rt.update(|s, _| s.chat.ask_delete(&first_mine));
    redraw_now(&mut rt);
    settle(&mut rt);
    assert!(!shows(&rt, crate::rooms::outbox::DELETE_WARNING));
    // Nothing can be sent while that is asked, so a send's warning is not shown either.
    assert!(rt.find("newcomer-send-warning").is_none());

    // Deleting the newer of two held messages adds a delete record that evicts the older one too!
    rt.update(|s, _| s.chat.ask_delete(&second_mine));
    redraw_now(&mut rt);
    settle(&mut rt);
    assert!(shows(&rt, crate::rooms::outbox::DELETE_WARNING));

    // Editing the oldest of two held messages warns that editing it removes itself, and hides the
    // generic send warning while Mode::Edit is active.
    rt.update(|s, _| {
        s.chat.mode = super::Mode::Edit {
            key: first_mine.clone(),
            draft: Box::default(),
        };
    });
    redraw_now(&mut rt);
    settle(&mut rt);
    assert!(shows(&rt, crate::rooms::outbox::EDIT_SELF_WARNING));
    assert!(!shows(&rt, crate::rooms::outbox::SEND_WARNING));

    // Editing the newer of two held messages warns that editing it removes the oldest message.
    rt.update(|s, _| {
        s.chat.mode = super::Mode::Edit {
            key: second_mine.clone(),
            draft: Box::default(),
        };
    });
    redraw_now(&mut rt);
    settle(&mut rt);
    assert!(shows(&rt, crate::rooms::outbox::EDIT_WARNING));
    assert!(!shows(&rt, crate::rooms::outbox::SEND_WARNING));
    rt.update(|s, _| s.chat.mode = super::Mode::Write);

    // With an existing reaction on `first_mine`, the picker banner and non-own pills warn about
    // changing/removing or swapping reactions.
    rt.state.chat.edit_rooms(|r| {
        let me = r[0].me;
        let other = r[0].members.iter().find(|m| m.id != me).unwrap().id;
        let msg = r[0]
            .messages
            .iter_mut()
            .find(|m| m.key == first_mine)
            .unwrap();
        msg.reactions = vec![
            super::model::Reaction {
                emoji: "👍".into(),
                by: vec![me],
            },
            super::model::Reaction {
                emoji: "🎉".into(),
                by: vec![other],
            },
        ];
    });
    rt.update(|s, _| s.chat.picker = Some(first_mine.clone()));
    redraw_now(&mut rt);
    settle(&mut rt);
    assert!(shows(
        &rt,
        crate::rooms::outbox::REACT_CHANGE_OR_REMOVE_WARNING
    ));
    let own_pill = element(&rt, &format!("reaction-{first_mine}-👍"));
    assert!(
        own_pill
            .help
            .as_deref()
            .is_some_and(|h| h.contains(crate::rooms::outbox::UNREACT_WARNING))
    );
    let other_pill = element(&rt, &format!("reaction-{first_mine}-🎉"));
    assert!(
        other_pill
            .help
            .as_deref()
            .is_some_and(|h| h.contains(crate::rooms::outbox::REACT_SWAP_WARNING))
    );
}

// The room title in the header (freenet/river#1243) ---------------------------------------------

/// The header of the example room renamed to `name`, drawn at `size`.
fn title_header(name: &str, size: (f32, f32)) -> Runtime<RiverApp> {
    let mut s = connected();
    super::example::long_title_room(&mut s.chat, name);
    render(s, size)
}

fn title_help(rt: &Runtime<RiverApp>) -> Option<String> {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("room-title-text"))
        .and_then(|e| e.help)
}

#[test]
fn a_long_room_title_wraps_to_two_lines_then_ellipsizes_and_hover_has_the_whole_title() {
    let long = super::example::LONG_TITLE;
    let very_long = [long; 4].join(" ");
    for size in [WINDOW_SIZE, (1000.0, 720.0), NARROW_SCENE_SIZE] {
        let one_line = rect_of(&title_header("Town", size), "room-title-text")[3];
        let rt = title_header(long, size);
        let two = rect_of(&rt, "room-title-text")[3];
        assert!(
            two > one_line * 1.8,
            "{size:?}: a long title takes a second line ({two} vs {one_line})"
        );
        // All of it shows on two lines, so there is no cut to explain.
        assert_eq!(title_help(&rt), None, "{size:?}");
        let rt = title_header(&very_long, size);
        let cut = rect_of(&rt, "room-title-text")[3];
        assert!(
            (cut - two).abs() < 1.0 && cut < one_line * 2.2,
            "{size:?}: a very long title stops at two lines ({cut} vs {two})"
        );
        assert_eq!(
            title_help(&rt).as_deref(),
            Some(format!("{very_long} (room details)").as_str()),
            "{size:?}"
        );
        // A title that fits has no cut to explain.
        assert_eq!(title_help(&title_header("Town", size)), None, "{size:?}");
    }
}

/// 100 characters with no break opportunity: what a wrapping title does with one word.
fn no_spaces() -> String {
    "W".repeat(100)
}

#[test]
fn a_title_without_spaces_stays_within_two_lines_and_the_header() {
    let name = no_spaces();
    for size in [WINDOW_SIZE, (1000.0, 720.0), NARROW_SCENE_SIZE] {
        let one_line = rect_of(&title_header("Town", size), "room-title-text")[3];
        let rt = title_header(&name, size);
        let text = rect_of(&rt, "room-title-text");
        let header = rect_of(&rt, "room-header");
        let bell = rect_of(&rt, "notification-bell");
        eprintln!("{size:?} text {text:?} header {header:?} bell {bell:?}");
        assert!(
            text[3] < one_line * 2.2,
            "{size:?}: at most two lines ({text:?})"
        );
        assert!(
            text[0] + text[2] <= bell[0] + 0.5,
            "{size:?}: clear of the bell ({text:?})"
        );
        assert!(
            text[1] + text[3] <= header[1] + header[3] + 0.5,
            "{size:?}: inside the header"
        );
        // Cut short, so the hover names it whole.
        assert_eq!(
            title_help(&rt),
            Some(format!("{name} (room details)")),
            "{size:?}"
        );
    }
}

#[test]
fn a_two_line_title_keeps_the_headers_controls_in_place() {
    for name in [[super::example::LONG_TITLE; 4].join(" "), no_spaces()] {
        for size in [WINDOW_SIZE, (1000.0, 720.0), NARROW_SCENE_SIZE] {
            let rt = title_header(&name, size);
            let header = rect_of(&rt, "room-header");
            let title = rect_of(&rt, "room-title");
            let desc = rect_of(&rt, "description-open");
            let inside = |r: [f32; 4]| {
                r[0] >= header[0] - 0.5
                    && r[1] >= header[1] - 0.5
                    && r[0] + r[2] <= header[0] + header[2] + 0.5
                    && r[1] + r[3] <= header[1] + header[3] + 0.5
            };
            let overlaps = |a: [f32; 4], b: [f32; 4]| {
                a[0] < b[0] + b[2] - 0.5
                    && b[0] < a[0] + a[2] - 0.5
                    && a[1] < b[1] + b[3] - 0.5
                    && b[1] < a[1] + a[3] - 0.5
            };
            for key in ["notification-bell", "toggle-members"] {
                let c = rect_of(&rt, key);
                assert!(
                    inside(c),
                    "{size:?} {key} {c:?} lies inside the header {header:?}"
                );
                assert!(
                    !overlaps(c, title),
                    "{size:?} {key} {c:?} overlaps the title {title:?}"
                );
            }
            assert!(
                inside(title) && inside(desc),
                "{size:?} title and description in the header"
            );
            assert!(
                title[1] + title[3] <= desc[1] + 0.5,
                "{size:?} description below title"
            );
        }
    }
}

/// Clicking River share/node links in chat messages (markdown and plain-text fallback), DM threads,
/// room descriptions, or with `?invitation=` / short handles / malformed `?room=` handles them
/// in-app rather than launching a browser.
#[test]
fn clicking_river_links_in_chat_dms_and_details_opens_in_app() {
    use ed25519_dalek::SigningKey;
    use river_core::room_state::member::MemberId;

    let app = crate::rooms::grant::RIVER_WEB_APP;
    let italiani = "AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA";
    let fora = "D7CBEs6oDj44ZYbiR1SW7XEoVsNkuz1CNpoVyu4Dn1SE";
    let freepinion = "hern9tdsBrixQ9GYTXzgAAXJ8WPFRrKKPqBurEZ1WYV";
    let italiani_vk_bytes: [u8; 32] = bs58::decode(italiani)
        .into_vec()
        .unwrap()
        .try_into()
        .unwrap();
    let italiani_handle_raw = crate::short_handle::ShortHandle::derive(&italiani_vk_bytes);
    let italiani_handle = italiani_handle_raw.to_base58();
    let fora_vk_bytes: [u8; 32] = bs58::decode(fora).into_vec().unwrap().try_into().unwrap();
    let fora_handle_raw = crate::short_handle::ShortHandle::derive(&fora_vk_bytes);
    let fora_handle = fora_handle_raw.to_base58();

    let mut state = from_node("town-square");
    let mut rooms = state.chat.rooms().to_vec();
    // Point rooms[2] to Italiani so clicking its full key or handle switches directly to it.
    let switched_room = italiani.to_owned();
    rooms[2].key = switched_room.clone();
    let base_msg = rooms[0].messages[0].clone();
    // Put all three backlog #161 links plus short handles and a malformed room link in room 0.
    let msg_md_for = |key: &str, text: &str| {
        let mut m = base_msg.clone();
        m.key = key.to_owned();
        m.text = text.to_owned();
        m.source = text.to_owned();
        m.md = text.to_owned();
        m
    };
    let link_existing = format!("https://freenet.org/open#{app}/?room={switched_room}");
    let link_short_existing = format!("https://freenet.org/open#{app}/?room={italiani_handle}");
    let link_new = format!("https://freenet.org/open#{app}/?room={freepinion}");
    let link_short_new = format!("https://freenet.org/open#{app}/?room={fora_handle}");
    let link_bad = format!("https://freenet.org/open#{app}/?room=badkey");
    let inv_plan = crate::rooms::create::new_room(
        SigningKey::from_bytes(&[77; 32]),
        "Invite Room",
        "Olive",
        false,
    )
    .unwrap();
    let inv_live = crate::rooms::room::LiveRoom::new(crate::rooms::work::stored(&inv_plan.room));
    let (_, inv_raw) =
        crate::rooms::create::invitation(&inv_live, &format!("https://freenet.org/open#{app}/"))
            .unwrap();
    let inv_code = inv_raw.split_once("?invitation=").unwrap().1.to_owned();
    let mut plain_only = msg_md_for(
        "m-plain",
        &format!("plain: https://freenet.org/open#{app}/?room={switched_room}"),
    );
    plain_only.md.clear();

    rooms[0].description =
        format!("See https://freenet.org/open#{app}/?room={freepinion} and {link_bad}");
    rooms[0].messages = vec![
        msg_md_for("m-existing", &format!("Join {link_existing}")),
        msg_md_for("m-short-existing", &format!("Have {link_short_existing}")),
        msg_md_for("m-invite", &inv_raw),
        msg_md_for("m-new", &format!("Try {link_new}")),
        msg_md_for("m-short", &format!("Short {link_short_new}")),
        msg_md_for("m-bad", &format!("Bad {link_bad}")),
        plain_only,
    ];
    let peer = MemberId::from(&SigningKey::from_bytes(&[7; 32]).verifying_key());
    let peer_uid = crate::rooms::dm::peer_key(peer);
    let dm_room = rooms[0].key.clone();
    state.chat.show_node_rooms(
        rooms,
        Some("town-square"),
        super::LinkStatus::Live,
        29_000_000,
    );
    state.chat.select("town-square");
    // Add an inbound DM containing a River link so DM thread clicks are covered too.
    state.chat.dm.apply(super::dm_model::DmSnapshot {
        room_keys: vec![dm_room.clone()],
        threads: vec![std::sync::Arc::new(super::dm_model::DmThread {
            room: dm_room.clone(),
            room_name: "Book Club".into(),
            peer_key: peer_uid.clone(),
            peer,
            peer_name: "Bob".into(),
            peer_is_member: true,
            messages: vec![super::dm_model::DmMessage {
                key: "dm-1".into(),
                outgoing: false,
                timestamp: 1000,
                body: super::dm_model::DmBody::Text(format!(
                    "dm room https://freenet.org/open#{app}/?room={switched_room}"
                )),
                pending: None,
            }],
            last_ts: 1000,
            last_inbound_ts: 1000,
            last_inbound_signed: 1000,
        })],
        truncated: Vec::new(),
        hydrated: true,
        purges: Vec::new(),
        archived: Vec::new(),
    });
    let mut rt = render(state, WINDOW_SIZE);

    let click_rendered_link = |rt: &mut Runtime<RiverApp>, param: &str, min_y: f32| {
        let needle = format!("?room={param}");
        let matches: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| e.key.as_deref().is_some_and(|k| k.contains(&needle)) && e.rect[1] >= min_y)
            .collect();
        let link = matches
            .first()
            .cloned()
            .unwrap_or_else(|| panic!("no rendered link containing {needle} >= y={min_y}"));
        let (x, y) = (
            link.rect[0] + link.rect[2] / 2.0,
            link.rect[1] + (link.rect[3] / 2.0).min(11.0),
        );
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.1);
        rt.frame(0.2);
    };

    // 1. Clicking a link (full key or short handle) to a room already in the list opens it directly.
    click_rendered_link(&mut rt, &switched_room, 80.0);
    assert!(rt.take_url_requests().is_empty());
    assert_eq!(rt.state.chat.room().unwrap().key, switched_room);
    assert!(rt.state.chat.form.open.is_none());

    rt.update(|s, _| {
        s.chat.select("town-square");
    });
    rt.frame(0.1);
    let _ = std::mem::take(&mut rt.state.chat.outgoing);
    click_rendered_link(&mut rt, &italiani_handle, 80.0);
    assert!(rt.take_url_requests().is_empty());
    assert_eq!(rt.state.chat.room().unwrap().key, switched_room);
    assert!(rt.state.chat.form.open.is_none());
    assert!(
        !rt.state
            .chat
            .outgoing
            .iter()
            .any(|c| matches!(c.action, Action::ResolveShortLink { .. })),
        "known short handle should open locally without a lookup"
    );

    // Switch back to town-square for remaining message checks.
    rt.update(|s, _| {
        s.chat.select("town-square");
    });
    rt.frame(0.1);

    // 2. Clicking an unjoined room link opens the Join dialog prefilled for LinkJoin.
    click_rendered_link(&mut rt, freepinion, 80.0);
    assert!(rt.take_url_requests().is_empty());
    assert_eq!(rt.state.chat.form.open, Some(super::DialogKind::Join));
    assert!(matches!(
        &rt.state.chat.form.join,
        super::JoinPreview::RoomLink { target, name: None } if target == freepinion
    ));
    press(&mut rt, "form-submit");
    let sent = std::mem::take(&mut rt.state.chat.outgoing);
    assert!(matches!(
        sent.as_slice(),
        [Command {
            action: Action::JoinByLink { .. },
            ..
        }]
    ));

    // 2b. Clicking a rendered invitation link opens the Join dialog prefilled for JoinPreview::New.
    let inv_needle = format!("?invitation={inv_code}");
    let inv_link = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref().is_some_and(|k| k.contains(&inv_needle)) && e.rect[1] >= 80.0)
        .expect("rendered invitation link");
    let (ix, iy) = (
        inv_link.visible[0] + inv_link.visible[2] / 2.0,
        inv_link.visible[1] + 6.0,
    );
    rt.pointer_move(ix, iy);
    rt.pointer_down(ix, iy);
    rt.pointer_up(ix, iy);
    rt.frame(0.1);
    rt.frame(0.2);
    assert!(rt.take_url_requests().is_empty());
    assert_eq!(rt.state.chat.form.open, Some(super::DialogKind::Join));
    assert!(matches!(
        rt.state.chat.form.join,
        super::JoinPreview::New { .. }
    ));
    press(&mut rt, "form-cancel");

    // 3. Clicking a short handle link opens Join dialog, emits ResolveShortLink, and guards stale results.
    click_rendered_link(&mut rt, &fora_handle, 80.0);
    assert!(rt.take_url_requests().is_empty());
    assert_eq!(rt.state.chat.form.open, Some(super::DialogKind::Join));
    assert!(matches!(
        std::mem::take(&mut rt.state.chat.outgoing).as_slice(),
        [Command {
            action: Action::ResolveShortLink { .. },
            ..
        }]
    ));
    // Stale result for another handle does not alter the pending lookup.
    rt.update(move |s, _| {
        s.chat.apply_short_link(
            italiani_handle_raw.0,
            Ok(SigningKey::from_bytes(&[99; 32]).verifying_key()),
        );
    });
    assert!(matches!(
        rt.state.chat.form.short_resolve,
        Some((h, super::ShortLinkState::Resolving)) if h == fora_handle_raw
    ));
    press(&mut rt, "form-cancel");
    let _ = std::mem::take(&mut rt.state.chat.outgoing);
    // Stale result after the dialog closed does nothing even if short_resolve was still set.
    rt.update(move |s, _| {
        s.chat.form.short_resolve = Some((fora_handle_raw, super::ShortLinkState::Resolving));
        s.chat.apply_short_link(
            fora_handle_raw.0,
            Ok(SigningKey::from_bytes(&[98; 32]).verifying_key()),
        );
    });
    assert!(rt.state.chat.form.open.is_none());
    assert!(matches!(
        rt.state.chat.form.short_resolve,
        Some((_, super::ShortLinkState::Resolving))
    ));
    rt.update(|s, _| s.chat.form.short_resolve = None);

    // 4. Clicking a malformed ?room= link shows the link-notice modal instead of opening a browser.
    click_rendered_link(&mut rt, "badkey", 80.0);
    assert!(rt.take_url_requests().is_empty());
    assert!(rt.find("link-notice-dialog").is_some());
    press(&mut rt, "link-notice-ok");
    assert!(rt.find("link-notice-dialog").is_none());

    // 5. In room details: clicking an invalid link layers link-notice over details without closing it;
    // clicking a valid room link closes details and opens the Join dialog.
    press(&mut rt, "room-title");
    assert!(rt.find("room-details-dialog").is_some());
    let desc_box = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("details-description-scroll"))
        .expect("details description scroll box")
        .rect;
    let click_in_details = |rt: &mut Runtime<RiverApp>, param: &str| {
        let needle = format!("?room={param}");
        let link = rt
            .elements()
            .into_iter()
            .rfind(|e| {
                e.key.as_deref().is_some_and(|k| k.contains(&needle))
                    && e.rect[0] >= desc_box[0] - 1.0
                    && e.rect[1] >= desc_box[1] - 1.0
                    && e.rect[1] <= desc_box[1] + desc_box[3] + 1.0
            })
            .unwrap_or_else(|| panic!("no details link containing {needle}"));
        let (x, y) = (
            link.rect[0] + link.rect[2] / 2.0,
            link.rect[1] + (link.rect[3] / 2.0).min(11.0),
        );
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.1);
        rt.frame(0.2);
    };
    click_in_details(&mut rt, "badkey");
    assert!(rt.find("link-notice-dialog").is_some());
    assert!(
        rt.find("room-details-dialog").is_some(),
        "invalid link notice must not destroy room details underneath"
    );
    press(&mut rt, "link-notice-ok");
    assert!(rt.find("link-notice-dialog").is_none());
    click_in_details(&mut rt, freepinion);
    assert!(rt.take_url_requests().is_empty());
    assert!(rt.find("room-details-dialog").is_none());
    assert_eq!(rt.state.chat.form.open, Some(super::DialogKind::Join));
    press(&mut rt, "form-cancel");

    // 6. Plain-text fallback message link opens the existing room directly.
    rt.update(|s, _| {
        s.chat.select("town-square");
        s.chat.edit_rooms(|rooms| {
            rooms[0].messages.retain(|m| m.key == "m-plain");
        });
    });
    rt.settle_all();
    rt.frame(0.1);
    click_rendered_link(&mut rt, &switched_room, 80.0);
    assert!(rt.take_url_requests().is_empty());
    assert_eq!(rt.state.chat.room().unwrap().key, switched_room);

    // 7. Clicking a room link inside a DM thread leaves the DM and opens the target room.
    rt.update(move |s, _| {
        s.chat.open_dm(&dm_room, &peer_uid);
    });
    rt.settle_all();
    rt.frame(0.1);
    assert!(rt.state.chat.dm.is_open());
    assert!(rt.find("dm-thread").is_some());
    let dm_links = rt
        .elements()
        .into_iter()
        .filter(|e| {
            e.key
                .as_deref()
                .is_some_and(|k| k.contains(&format!("?room={switched_room}")))
                && e.rect[1] >= 80.0
        })
        .count();
    assert_eq!(dm_links, 1, "only the DM message link should be mounted");
    click_rendered_link(&mut rt, &switched_room, 80.0);
    assert!(rt.take_url_requests().is_empty());
    assert!(!rt.state.chat.dm.is_open());
    assert_eq!(rt.state.chat.room().unwrap().key, switched_room);

    // 8. Example/offline mode refuses new-room & invitation links in-app with link-notice,
    // preserving open dialogs underneath (clearing only menus).
    let mut offline_rt = render(connected(), WINDOW_SIZE);
    press(&mut offline_rt, "room-title");
    assert!(offline_rt.find("room-details-dialog").is_some());
    offline_rt.update(move |s, _| {
        s.chat.link_menu = Some((link_new.clone(), rune::PointerPress { x: 100.0, y: 100.0 }));
        assert!(s.chat.open_river_link(&link_new));
    });
    offline_rt.frame(0.1);
    assert!(offline_rt.state.chat.link_menu.is_none());
    assert!(offline_rt.find("room-details-dialog").is_some());
    assert_eq!(
        offline_rt.state.chat.link_notice.as_ref().map(|(t, _)| *t),
        Some("Can't join rooms right now")
    );
    press(&mut offline_rt, "link-notice-ok");
    offline_rt.update(|s, _| {
        s.chat.link_menu = Some((
            format!("https://freenet.org/open#{app}/?invitation=abc123"),
            rune::PointerPress { x: 100.0, y: 100.0 },
        ));
        assert!(s.chat.open_river_link(&format!(
            "https://freenet.org/open#{app}/?invitation=abc123"
        )));
    });
    offline_rt.frame(0.1);
    assert!(offline_rt.state.chat.link_menu.is_none());
    assert!(offline_rt.find("room-details-dialog").is_some());
    assert_eq!(
        offline_rt.state.chat.link_notice.as_ref().map(|(t, _)| *t),
        Some("Can't accept invitation right now")
    );
}

/// The members overlay and the invite picker are drawn over the Join dialog, so a link that opens it
/// closes them.
#[test]
fn a_link_that_opens_the_join_dialog_closes_the_members_overlay_and_invite_picker() {
    let app = crate::rooms::grant::RIVER_WEB_APP;
    for query in [
        "invitation=abc123",
        "room=AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA",
    ] {
        let mut s = connected();
        s.chat.source = super::Source::Node(super::LinkStatus::Live);
        let room = s.chat.room().unwrap();
        let key = room.key.clone();
        let peer = room
            .members
            .iter()
            .find(|m| m.nickname == "Jonas")
            .unwrap()
            .full_id
            .to_string();
        assert!(s.chat.open_invite_picker(&key, &peer));
        s.chat.members_overlay = true;
        assert!(
            s.chat
                .open_river_link(&format!("https://freenet.org/open#{app}/?{query}"))
        );
        assert_eq!(s.chat.form.open, Some(super::DialogKind::Join), "{query}");
        assert!(!s.chat.invite_picker_open(), "{query}");
        assert!(!s.chat.members_overlay, "{query}");
    }
}

#[test]
fn join_dialog_restarts_short_link_when_room_leaves_full_list_without_skipping_apply_rooms() {
    let app = crate::rooms::grant::RIVER_WEB_APP;
    let italiani = "AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA";
    let italiani_vk_bytes: [u8; 32] = bs58::decode(italiani)
        .into_vec()
        .unwrap()
        .try_into()
        .unwrap();
    let italiani_handle_raw = crate::short_handle::ShortHandle::derive(&italiani_vk_bytes);
    let italiani_handle = italiani_handle_raw.to_base58();

    let mut state = from_node("town-square");
    let mut rooms = state.chat.rooms().to_vec();
    rooms[2].key = italiani.to_owned();
    let fallback_key = rooms[0].key.clone();
    state.chat.show_node_rooms(
        rooms.clone(),
        Some(italiani),
        super::LinkStatus::Live,
        29_000_000,
    );
    state.chat.select(italiani);
    assert_eq!(state.chat.room().unwrap().key, italiani);

    // Open the Join dialog on the short handle while Italiani is still in the list (as pasted).
    state.chat.open_dialog(super::DialogKind::Join);
    state.chat.form.code.replace_text(format!(
        "https://freenet.org/open#{app}/?room={italiani_handle}"
    ));
    state.chat.join_code_edited();
    assert_eq!(state.chat.form.open, Some(super::DialogKind::Join));
    assert!(state.chat.form.short_resolve.is_none());
    let _ = std::mem::take(&mut state.chat.outgoing);

    // A partial list missing Italiani while reconnecting must NOT trigger a short lookup.
    let without_italiani: Vec<_> = rooms
        .iter()
        .filter(|r| r.key != italiani)
        .cloned()
        .collect();
    state.chat.show_node_rooms(
        without_italiani.clone(),
        None,
        super::LinkStatus::Reconnecting,
        29_000_001,
    );
    assert!(
        state.chat.form.short_resolve.is_none(),
        "partial list must not restart short lookup"
    );
    assert!(state.chat.outgoing.is_empty());

    // First settle back to Live with full list still containing Italiani (clears catching_up),
    // then deliver a Live full list without Italiani.
    state
        .chat
        .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_002);
    let _ = std::mem::take(&mut state.chat.outgoing);
    state
        .chat
        .show_node_rooms(without_italiani, None, super::LinkStatus::Live, 29_000_003);

    assert!(
        matches!(
            state.chat.form.short_resolve,
            Some((h, super::ShortLinkState::Resolving)) if h == italiani_handle_raw
        ),
        "leaving full list should start short handle lookup, got {:?}",
        state.chat.form.short_resolve
    );
    assert!(
        state
            .chat
            .outgoing
            .iter()
            .any(|c| matches!(c.action, Action::ResolveShortLink { handle } if handle == italiani_handle_raw.0)),
        "leaving full list should emit ResolveShortLink"
    );
    assert_eq!(
        state.chat.room().map(|r| r.key.as_str()),
        Some(fallback_key.as_str()),
        "apply_rooms must still reselect another room when the open room leaves"
    );

    // If the lookup fails and then the room returns to the full list, cancel clears the error too.
    state
        .chat
        .apply_short_link(italiani_handle_raw.0, Err("timed out".to_owned()));
    assert!(state.chat.form.error.is_some());
    state.chat.form.short_resolve = Some((italiani_handle_raw, super::ShortLinkState::Resolving));
    let _ = std::mem::take(&mut state.chat.outgoing);
    let mut back = state.chat.rooms().to_vec();
    let mut restored = back[0].clone();
    restored.key = italiani.to_owned();
    back.push(restored);
    state
        .chat
        .show_node_rooms(back, None, super::LinkStatus::Live, 29_000_004);
    assert!(state.chat.form.short_resolve.is_none());
    assert!(state.chat.form.error.is_none());
    assert!(
        state
            .chat
            .outgoing
            .iter()
            .any(|c| matches!(c.action, Action::CancelShortLink)),
        "room rejoining the list should cancel an active lookup"
    );
}

#[test]
fn submit_join_ignores_enter_while_resolving_and_retries_after_failure() {
    let app = crate::rooms::grant::RIVER_WEB_APP;
    let fora = "D7CBEs6oDj44ZYbiR1SW7XEoVsNkuz1CNpoVyu4Dn1SE";
    let fora_vk_bytes: [u8; 32] = bs58::decode(fora).into_vec().unwrap().try_into().unwrap();
    let fora_handle = crate::short_handle::ShortHandle::derive(&fora_vk_bytes);

    let mut state = from_node("town-square");
    state.chat.open_dialog(super::DialogKind::Join);
    state.chat.form.code.replace_text(format!(
        "https://freenet.org/open#{app}/?room={}",
        fora_handle.to_base58()
    ));
    state.chat.join_code_edited();
    assert!(matches!(
        state.chat.form.short_resolve,
        Some((h, super::ShortLinkState::Resolving)) if h == fora_handle
    ));
    let _ = std::mem::take(&mut state.chat.outgoing);

    // Pressing Enter (`submit_join`) while Resolving must not cancel or re-start the lookup.
    state.chat.submit_join();
    assert!(
        state.chat.outgoing.is_empty(),
        "submit_join while Resolving must not emit commands: {:?}",
        state.chat.outgoing
    );

    // Once failed, pressing Enter (`submit_join`) retries the lookup once.
    state
        .chat
        .apply_short_link(fora_handle.0, Err("timed out".to_owned()));
    state.chat.submit_join();
    assert!(matches!(
        std::mem::take(&mut state.chat.outgoing).as_slice(),
        [Command {
            action: Action::ResolveShortLink { handle },
            ..
        }] if *handle == fora_handle.0
    ));
}

#[test]
fn join_dialog_clears_known_name_for_full_key_only_when_room_leaves_full_list() {
    let app = crate::rooms::grant::RIVER_WEB_APP;
    let italiani = "AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA";

    let mut state = from_node("town-square");
    let mut rooms = state.chat.rooms().to_vec();
    rooms[2].key = italiani.to_owned();
    let italiani_name = rooms[2].name.clone();
    state.chat.show_node_rooms(
        rooms.clone(),
        Some("town-square"),
        super::LinkStatus::Live,
        29_000_000,
    );

    state.chat.open_dialog(super::DialogKind::Join);
    state
        .chat
        .form
        .code
        .replace_text(format!("https://freenet.org/open#{app}/?room={italiani}"));
    state.chat.join_code_edited();
    assert!(matches!(
        &state.chat.form.join,
        super::JoinPreview::RoomLink { target, name: Some(n) } if target == italiani && n == &italiani_name
    ));

    // A partial list missing the room keeps its known name.
    let without: Vec<_> = rooms
        .iter()
        .filter(|r| r.key != italiani)
        .cloned()
        .collect();
    state.chat.show_node_rooms(
        without.clone(),
        None,
        super::LinkStatus::Reconnecting,
        29_000_001,
    );
    assert!(matches!(
        &state.chat.form.join,
        super::JoinPreview::RoomLink { name: Some(n), .. } if n == &italiani_name
    ));

    // Settle back to Live with Italiani present (clearing `catching_up`), then deliver a Live
    // full list without it: `name` clears to `None` so Join offers joining it.
    state
        .chat
        .show_node_rooms(rooms, None, super::LinkStatus::Live, 29_000_002);
    state
        .chat
        .show_node_rooms(without, None, super::LinkStatus::Live, 29_000_003);
    assert!(matches!(
        &state.chat.form.join,
        super::JoinPreview::RoomLink { target, name: None } if target == italiani
    ));
}
