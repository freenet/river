//! The Message history dialog driven headlessly, with a reader that only records what it is
//! asked. Reading from the node is tested in `rooms/session_tests.rs`.

use std::sync::{Arc, Mutex};

use river_core::history::Record;
use rune::{Key, KeyEvent, Mods, Runtime};

use super::message_history::HistoryHost;
use super::tests::{node_rooms, texts};
use crate::RiverApp;
use crate::rooms::history::{Page, PageState};

#[derive(Default)]
struct Host {
    calls: Mutex<Vec<String>>,
}

impl Host {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }
}

impl HistoryHost for Arc<Host> {
    fn open(&self, room: &str, words: &str, until: Option<&str>) -> u64 {
        let mut calls = self.calls.lock().unwrap();
        calls.push(format!("open {room} [{words}] {until:?}"));
        // Any number that grows.
        RUN.with(|r| {
            r.set(r.get() + 1);
            r.get()
        })
    }
    fn more(&self, _: u64) {
        self.calls.lock().unwrap().push("more".into());
    }
    fn close(&self) {
        self.calls.lock().unwrap().push("close".into());
    }
}

thread_local! {
    static CLOCK: std::cell::Cell<f64> = const { std::cell::Cell::new(1.0) };
    static RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn app() -> (Runtime<RiverApp>, Arc<Host>) {
    let host = Arc::new(Host::default());
    let reader = host.clone();
    let mut rt = node_rooms(|_| ());
    rt.update(move |s, _| s.chat.history.set_host(Box::new(reader)));
    settle(&mut rt);
    (rt, host)
}

fn settle(rt: &mut Runtime<RiverApp>) {
    for _ in 0..30 {
        let now = CLOCK.get() + 1.0 / 60.0;
        CLOCK.set(now);
        rt.frame(now);
    }
}

fn press(rt: &mut Runtime<RiverApp>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

/// Messages `from..to`, counted back in time from the newest, which is 0.
fn records(from: u32, to: u32) -> Vec<Record> {
    (from..to)
        .map(|n| Record {
            id: n.to_be_bytes().to_vec(),
            author: vec![1],
            nickname: "Mara".into(),
            inviters: Vec::new(),
            time: 1_798_000_000_000 - i64::from(n) * 60_000,
            text: format!("saved number {n}."),
            reply_to: None,
            edited: None,
            deleted: false,
        })
        .collect()
}

fn key_of(n: u32) -> String {
    bs58::encode(n.to_be_bytes()).into_string()
}

fn page(rt: &mut Runtime<RiverApp>, records: Vec<Record>, state: PageState) {
    let run = RUN.with(std::cell::Cell::get);
    rt.update(|s, tx| {
        s.chat.message_history_page(
            Page {
                run,
                records,
                state,
            },
            tx,
        )
    });
    settle(rt);
}

fn listed(rt: &Runtime<RiverApp>) -> usize {
    let panel = rt.state.chat.history.panel().expect("open");
    panel.listed().count()
}

fn on_screen(rt: &Runtime<RiverApp>, n: u32) -> bool {
    let text = format!("saved number {n}.");
    texts(rt).contains(&text)
}

#[test]
fn it_opens_at_the_newest_message_and_reads_on_near_the_oldest() {
    let (mut rt, host) = app();
    press(&mut rt, "message-history-button");
    let room = rt.state.chat.room().unwrap().key.clone();
    assert_eq!(host.take(), [format!("open {room} [] None")]);
    page(&mut rt, records(0, 60), PageState::More);
    assert!(on_screen(&rt, 0), "the newest message is shown");
    assert!(!on_screen(&rt, 59));
    assert!(host.take().is_empty(), "nothing more is read yet");

    let (x, y) = rt.find("message-history-list").expect("the list");
    for _ in 0..60 {
        rt.wheel(x, y.clamp(300.0, 500.0), 200.0);
        settle(&mut rt);
        if !host.calls.lock().unwrap().is_empty() {
            break;
        }
    }
    assert_eq!(host.take(), ["more"], "asked for once");
    // What the reader looks at stays where it is while older messages come in above it.
    let n = (40..60).find(|n| on_screen(&rt, *n)).expect("old rows");
    let row = format!("saved-{}", key_of(n));
    let before = rt.find(&row).unwrap();
    page(&mut rt, records(60, 120), PageState::Done);
    assert_eq!(listed(&rt), 120);
    let after = rt.find(&row).unwrap();
    assert!((before.1 - after.1).abs() < 2.0, "{before:?} {after:?}");
}

#[test]
fn a_search_result_is_shown_among_its_neighbours() {
    let (mut rt, host) = app();
    press(&mut rt, "message-history-button");
    page(&mut rt, records(0, 60), PageState::More);
    let old_run = RUN.with(std::cell::Cell::get);
    host.take();
    rt.key(KeyEvent {
        key: Key::Text("75".into()),
        mods: Mods::default(),
    });
    settle(&mut rt);
    let calls = host.take();
    assert!(calls.last().unwrap().contains("[75]"), "{calls:?}");
    // A page of the read before it, which had not stopped yet.
    rt.update(|s, tx| {
        s.chat.message_history_page(
            Page {
                run: old_run,
                records: records(60, 120),
                state: PageState::Done,
            },
            tx,
        )
    });
    assert_eq!(listed(&rt), 0);
    page(&mut rt, records(75, 76), PageState::Done);
    assert!(texts(&rt).contains(&"1 match".to_owned()));

    press(&mut rt, &format!("saved-match-{}", key_of(75)));
    let calls = host.take();
    assert!(
        calls[0].ends_with(&format!("[] Some(\"{}\")", key_of(75))),
        "{calls:?}"
    );
    page(&mut rt, records(0, 60), PageState::Loading);
    page(&mut rt, records(60, 120), PageState::More);
    assert!(on_screen(&rt, 75), "scrolled to the match");
    assert!(on_screen(&rt, 74) && on_screen(&rt, 76));
}

#[test]
fn a_failed_read_says_so_and_can_be_tried_again() {
    let (mut rt, host) = app();
    press(&mut rt, "message-history-button");
    page(&mut rt, Vec::new(), PageState::Failed);
    host.take();
    press(&mut rt, "message-history-retry");
    assert_eq!(host.take(), ["more"]);
    page(&mut rt, records(0, 1), PageState::Done);
    assert!(rt.find("message-history-retry").is_none());
    assert!(on_screen(&rt, 0));
    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    settle(&mut rt);
    assert!(rt.state.chat.history.panel().is_none());
    assert_eq!(host.take(), ["close"]);
}

#[test]
fn a_full_room_and_the_search_panel_lead_to_the_history() {
    let host = Arc::new(Host::default());
    let mut rt = node_rooms(|rooms| rooms[0].full = true);
    assert!(rt.find("older-messages").is_none(), "no history to open");
    let reader = host.clone();
    rt.update(move |s, _| s.chat.history.set_host(Box::new(reader)));
    settle(&mut rt);
    assert!(rt.find("older-messages").is_some());
    rt.update(|s, _| {
        s.chat.search_chord();
        s.chat.search.as_mut().unwrap().query.replace_text("map");
    });
    settle(&mut rt);
    press(&mut rt, "search-saved");
    assert!(rt.state.chat.search.is_none());
    assert!(host.take()[0].contains("[map]"));
}

/// Two people under one name are told apart, also when one of them is only in the room now.
#[test]
fn authors_whose_names_look_alike_are_tagged() {
    let (mut rt, _host) = app();
    let (key, member) = {
        let room = rt.state.chat.room().unwrap();
        let member = room
            .members
            .iter()
            .find(|m| m.named)
            .expect("a named member");
        (room.key.clone(), member.clone())
    };
    assert!(!key.is_empty());
    press(&mut rt, "message-history-button");
    let mut saved = records(0, 5);
    saved[1].author = vec![2];
    saved[2].nickname = "Solo".into();
    saved[3].nickname = member.nickname.clone();
    saved[4].nickname = member.nickname.clone();
    saved[4].author = member.full_id.to_be_bytes().to_vec();
    page(&mut rt, saved, PageState::Done);
    let panel = rt.state.chat.history.panel().unwrap();
    let tags: Vec<_> = panel.listed().map(|m| m.tag.clone()).collect();
    // Oldest first.
    assert!(tags[0].is_some() && tags[1].is_some(), "{tags:?}");
    assert_eq!(tags[2], None);
    assert!(tags[3].is_some() && tags[4].is_some(), "{tags:?}");
    assert_ne!(tags[3], tags[4]);
}

/// A badge in a name would pass for one River gives, in the name and in a mention alike.
#[test]
fn names_are_shown_without_badges() {
    let (mut rt, _host) = app();
    press(&mut rt, "message-history-button");
    let mut saved = records(0, 2);
    saved[0].nickname = "Mara \u{1F451}".into();
    let id = river_core::room_state::member::MemberId(freenet_scaffold::util::FastHash(7));
    saved[0].text = river_core::mention::encode_mention(id, "Ann \u{1F451}");
    saved[1].nickname = " ".into();
    page(&mut rt, saved, PageState::Done);
    let panel = rt.state.chat.history.panel().unwrap();
    let shown: Vec<_> = panel
        .listed()
        .map(|m| (m.author.as_str(), m.text.as_str()))
        .collect();
    // Oldest first.
    assert_eq!(shown, [("Member", "saved number 1."), ("Mara", "@Ann")]);
}

/// The note is one sentence of prose: a line broken in the source must not leave a gap in it.
#[test]
fn the_note_has_no_runs_of_spaces() {
    assert!(!super::message_history::NOTE.contains("  "));
}

/// A search result and a quote are drawn as plain text, so markdown marks would show as typed.
#[test]
fn a_search_result_shows_no_markdown_marks() {
    let (mut rt, _host) = app();
    press(&mut rt, "message-history-button");
    rt.key(KeyEvent {
        key: Key::Text("steps".into()),
        mods: Mods::default(),
    });
    settle(&mut rt);
    let mut found = records(0, 1);
    found[0].text = "the steps: `freenet update`, **then** open River".into();
    page(&mut rt, found, PageState::Done);
    let shown = texts(&rt);
    assert!(
        shown.contains(&"the steps: freenet update, then open River".to_owned()),
        "{shown:?}"
    );
}
