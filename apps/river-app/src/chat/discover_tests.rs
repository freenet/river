//! The Discover rooms dialog driven headlessly: the button, a list read by the real reader from
//! a signed fixture index, the empty and failed states, and joining from a card.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use freenet_stdlib::prelude::ContractInstanceId;
use rune::{Env, Key, KeyEvent, Mods, Runtime};

use river_discover::atlas::fixtures::{build, params, pointer_record, room, sk};
use river_discover::view::{EMPTY_TITLE, ERROR_MESSAGE, HIDDEN_TITLE, NO_MATCH};
use river_discover::{DiscoverIndex, POINTER_APP_ID, Session, Unavailable, index_id};

use super::discover::{DiscoverHost, card_link};
use super::{DialogKind, JoinPreview};
use crate::discover::{Incoming, Transport, Worker};
use crate::rooms::Action;
use crate::{RiverApp, Setup, WINDOW_SIZE, view};

const INDEX_HASH: [u8; 32] = [7; 32];

// ---- a node scripted from fixtures ---------------------------------------------------------

/// Answers the pointer with a record signed by fixture key 5 naming [`INDEX_HASH`], and the
/// index it names with `index` (`None`: the index is not found). `down`: nothing is sent or
/// answered at all.
struct Scripted {
    index: Option<Vec<u8>>,
    down: bool,
    queue: Vec<Incoming>,
    gets: Arc<Mutex<Vec<(ContractInstanceId, bool)>>>,
}

fn pointer_id() -> ContractInstanceId {
    freenet_migrate::PointerResolver::new(
        &sk(5).verifying_key(),
        POINTER_APP_ID,
        freenet_migrate::PointerFloor::never_resolved(),
    )
    .unwrap()
    .pointer_id()
}

fn fixture_index_id() -> ContractInstanceId {
    index_id(&INDEX_HASH, &params())
}

impl Transport for Scripted {
    fn get(&mut self, id: ContractInstanceId, subscribe: bool) -> bool {
        self.gets.lock().unwrap().push((id, subscribe));
        if self.down {
            return false;
        }
        if id == pointer_id() {
            self.queue.push(Incoming::State(
                id,
                pointer_record(&sk(5), POINTER_APP_ID, 1, INDEX_HASH),
            ));
        } else if id == fixture_index_id() {
            self.queue.push(match &self.index {
                Some(b) => Incoming::State(id, b.clone()),
                None => Incoming::NotFound(id),
            });
        }
        true
    }
    fn recv(&mut self, wait: Duration) -> Option<Incoming> {
        if self.queue.is_empty() {
            // As a socket waits: the reader thread must not spin on an idle transport.
            std::thread::sleep(wait);
            return None;
        }
        Some(self.queue.remove(0))
    }
    fn close(&mut self) {
        self.queue.clear();
    }
}

type Views = Arc<Mutex<Vec<DiscoverIndex>>>;

fn worker(index: Option<Vec<u8>>, down: bool) -> (Worker, Views) {
    let views: Views = Arc::default();
    let seen = views.clone();
    let session = Session::new(sk(5).verifying_key(), POINTER_APP_ID, params()).unwrap();
    let t = Scripted {
        index,
        down,
        queue: Vec::new(),
        gets: Arc::default(),
    };
    let w = Worker::new(
        session,
        Box::new(t),
        Arc::new(move |v| seen.lock().unwrap().push(v)),
    );
    (w, views)
}

/// Open, then answer and run timers until nothing changes, over `secs` of simulated time.
fn run(w: &mut Worker, secs: u64) {
    let start = Instant::now();
    w.open_for_test(start);
    for tick in 0..=secs * 10 {
        let now = start + Duration::from_millis(tick * 100);
        w.fire(now);
        for _ in 0..4 {
            w.receive(Duration::ZERO, now);
        }
    }
}

fn last(views: &Views) -> DiscoverIndex {
    views
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap_or(DiscoverIndex::Loading)
}

fn signed_index() -> Vec<u8> {
    let mut a = room(1, 1, "Freenet Official", owner(11));
    a.snippet = "Questions and help.".into();
    a.tags = vec!["help".into(), "freenet".into()];
    a.featured = true;
    let mut b = room(2, 1, "Slow Gardening", owner(12));
    b.tags = vec!["hobby".into()];
    let mut hidden = room(3, 1, "Hidden Unclassified", owner(13));
    hidden.class = None;
    river_discover::atlas::fixtures::encode(&build(vec![a, b, hidden]).state)
}

fn owner(n: u8) -> String {
    bs58::encode(sk(n).verifying_key().to_bytes()).into_string()
}

// ---- the window ----------------------------------------------------------------------------

#[derive(Default)]
struct Host {
    calls: Mutex<Vec<&'static str>>,
}

impl DiscoverHost for Arc<Host> {
    fn open(&self) {
        self.calls.lock().unwrap().push("open");
    }
    fn close(&self) {
        self.calls.lock().unwrap().push("close");
    }
    fn retry(&self) {
        self.calls.lock().unwrap().push("retry");
    }
}

fn node_app(index: DiscoverIndex) -> (RiverApp, Arc<Host>) {
    let mut s = RiverApp::detached();
    s.setup = Setup::Connected {
        version: "0.2.155".into(),
    };
    let mut chat = super::Chat::new(
        super::Source::Node(super::LinkStatus::Live),
        Vec::new(),
        0,
        0,
        0,
    );
    chat.show_node_rooms(
        super::example::data().rooms,
        None,
        super::LinkStatus::Live,
        29_000_000,
    );
    s.chat = chat;
    let host = Arc::new(Host::default());
    s.chat.discover.set_host(Box::new(host.clone()));
    s.chat.discover.index = index;
    (s, host)
}

fn render(state: RiverApp) -> Runtime<RiverApp> {
    let env = Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = Runtime::new(state, view, WINDOW_SIZE, env);
    rt.on_key = crate::spec().on_key;
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    rt
}

fn settle(rt: &mut Runtime<RiverApp>) {
    for i in 0..6 {
        rt.frame(1.0 + f64::from(i) / 60.0);
    }
}

fn press(rt: &mut Runtime<RiverApp>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

fn shows(rt: &Runtime<RiverApp>, needle: &str) -> bool {
    rt.elements()
        .into_iter()
        .filter_map(|e| e.text)
        .any(|t| t.contains(needle))
}

fn open(index: DiscoverIndex) -> (Runtime<RiverApp>, Arc<Host>) {
    let (s, host) = node_app(index);
    let mut rt = render(s);
    press(&mut rt, "discover-rooms");
    (rt, host)
}

// ---- tests ---------------------------------------------------------------------------------

#[test]
fn the_reader_resolves_the_pointer_and_lists_the_verified_index() {
    let (mut w, views) = worker(Some(signed_index()), false);
    run(&mut w, 1);
    let DiscoverIndex::Ready(hits) = last(&views) else {
        panic!("not a list: {:?}", last(&views));
    };
    let titles: Vec<_> = hits.iter().map(|h| h.title.as_str()).collect();
    // Safe search leaves the unclassified listing out, as the web UI's reader does.
    assert_eq!(titles, ["Freenet Official", "Slow Gardening"]);
}

#[test]
fn the_button_opens_the_dialog_reading_the_index_and_close_stops_it() {
    let (s, host) = node_app(DiscoverIndex::Loading);
    let mut rt = render(s);
    let button = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("discover-rooms"))
        .expect("the Discover rooms button");
    assert_eq!(button.role, "button");
    assert_eq!(button.label.as_deref(), Some("Discover rooms"));
    assert!(
        host.calls.lock().unwrap().is_empty(),
        "nothing read before it opens"
    );
    press(&mut rt, "discover-rooms");
    assert!(rt.find("discover-dialog").is_some());
    assert!(rt.find("discover-loading").is_some());
    press(&mut rt, "discover-close");
    assert!(rt.find("discover-dialog").is_none());
    assert_eq!(*host.calls.lock().unwrap(), ["open", "close"]);
    // Escape closes it too.
    press(&mut rt, "discover-rooms");
    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    settle(&mut rt);
    assert!(!rt.state.chat.discover.open);
}

#[test]
fn the_list_renders_from_a_fixture_index_and_search_and_chips_narrow_it() {
    let (mut w, views) = worker(Some(signed_index()), false);
    run(&mut w, 1);
    let (mut rt, _) = open(last(&views));
    let (a, b) = (owner(11), owner(12));
    assert!(rt.find(&format!("discover-card-{a}")).is_some());
    assert!(rt.find(&format!("discover-card-{b}")).is_some());
    assert!(rt.find(&format!("discover-card-featured-{a}")).is_some());
    assert!(shows(&rt, "Questions and help."));
    // No snippet source in the record: attributed to Atlas, never to the owner.
    assert!(shows(&rt, "From Atlas"));
    assert!(!shows(&rt, "Hidden Unclassified"));
    // A chip narrows to the rooms carrying it, and again shows all when switched off.
    press(&mut rt, "discover-tag-hobby");
    assert!(rt.find(&format!("discover-card-{a}")).is_none());
    assert!(rt.find(&format!("discover-card-{b}")).is_some());
    press(&mut rt, "discover-tag-hobby");
    assert!(rt.find(&format!("discover-card-{a}")).is_some());
    // The search box narrows by title; nothing matching says so.
    rt.state.chat.discover.query.replace_text("garden");
    rt.invalidate();
    settle(&mut rt);
    assert!(rt.find(&format!("discover-card-{a}")).is_none());
    assert!(rt.find(&format!("discover-card-{b}")).is_some());
    rt.state.chat.discover.query.replace_text("zzz");
    rt.invalidate();
    settle(&mut rt);
    assert!(rt.find("discover-no-match").is_some());
    assert!(shows(&rt, NO_MATCH));
}

#[test]
fn cards_say_how_active_rooms_are_and_list_the_most_active_first() {
    let now = super::node_status::now_secs();
    let listing = |n: u8, title: &str, reading: Option<(u64, u32)>| {
        let mut e = room(n, 1, title, owner(10 + n));
        e.ext = reading.map(|(ago, people)| {
            let value = format!("{now}.{}.{people}", now - ago);
            [("ac".to_string(), value)].into()
        });
        e
    };
    let index = build(vec![
        listing(1, "Quiet", Some((20 * 86_400, 0))),
        listing(2, "Unmeasured", None),
        listing(3, "Lively", Some((600, 20))),
    ]);
    let (mut w, views) = worker(
        Some(river_discover::atlas::fixtures::encode(&index.state)),
        false,
    );
    run(&mut w, 1);
    let (rt, _) = open(last(&views));
    let top = |n: u8| {
        let (_, y) = rt.find(&format!("discover-card-{}", owner(n))).unwrap();
        y
    };
    assert!(top(13) < top(12) && top(12) < top(11));
    assert!(shows(&rt, "Active today · 20+ people this week"));
    assert!(shows(&rt, "Quiet this week"));
    assert!(
        rt.find(&format!("discover-card-activity-{}", owner(12)))
            .is_none()
    );
}

#[test]
fn an_empty_or_never_published_index_shows_no_rooms_yet_not_a_failure() {
    // Verified, with nothing listed.
    let (mut w, views) = worker(
        Some(river_discover::atlas::fixtures::encode(
            &build(vec![]).state,
        )),
        false,
    );
    run(&mut w, 1);
    assert_eq!(last(&views), DiscoverIndex::Empty);
    for index in [
        last(&views),
        DiscoverIndex::Unavailable(Unavailable::PointerNeverPublished),
    ] {
        let (rt, _) = open(index.clone());
        assert!(rt.find("discover-empty").is_some(), "{index:?}");
        assert!(shows(&rt, EMPTY_TITLE), "{index:?}");
        assert!(rt.find("discover-error").is_none(), "{index:?}");
        assert!(rt.find("discover-enter-link").is_some());
    }
    // Listed, but all hidden by safe search: said so, not "no rooms".
    let (rt, _) = open(DiscoverIndex::Hidden);
    assert!(shows(&rt, HIDDEN_TITLE));
}

#[test]
fn a_node_that_cannot_be_reached_surfaces_unavailable_with_retry() {
    let (mut w, views) = worker(None, true);
    let start = Instant::now();
    w.open_for_test(start);
    for tick in 0..=450u64 {
        let now = start + Duration::from_millis(tick * 100);
        w.fire(now);
        w.receive(Duration::ZERO, now);
        if tick == 300 {
            // Nothing but Loading while the first attempts fail quietly.
            assert!(
                views.lock().unwrap().is_empty(),
                "{:?}",
                views.lock().unwrap()
            );
        }
    }
    // A GET that could not be sent is not waited on for the node's 20 s: the error shows
    // after the retries (4 + 4 + 8 + 8 + 16 s), not after minutes.
    assert_eq!(
        last(&views),
        DiscoverIndex::Unavailable(Unavailable::PointerUnreachable)
    );
    let (mut rt, host) = open(last(&views));
    assert!(shows(&rt, ERROR_MESSAGE));
    press(&mut rt, "discover-retry");
    assert_eq!(*host.calls.lock().unwrap(), ["open", "retry"]);
    assert!(
        rt.find("discover-loading").is_some(),
        "Retry shows Loading again"
    );
}

#[test]
fn an_index_nobody_has_is_unavailable_not_empty() {
    let (mut w, views) = worker(None, false);
    run(&mut w, 400);
    assert_eq!(
        last(&views),
        DiscoverIndex::Unavailable(Unavailable::IndexNotFound)
    );
}

#[test]
fn a_card_opens_the_join_dialog_with_its_link_and_joins_the_room_by_link() {
    let (mut w, views) = worker(Some(signed_index()), false);
    run(&mut w, 1);
    let (mut rt, host) = open(last(&views));
    let a = owner(11);
    press(&mut rt, &format!("discover-card-{a}"));
    assert!(
        !rt.state.chat.discover.open,
        "Discover gives way to the join dialog"
    );
    assert_eq!(*host.calls.lock().unwrap(), ["open", "close"]);
    let form = &rt.state.chat.form;
    assert_eq!(form.open, Some(DialogKind::Join));
    assert_eq!(form.code.text, card_link(&a));
    assert_eq!(form.from_discover.as_deref(), Some(card_link(&a).as_str()));
    assert!(
        matches!(&form.join, JoinPreview::RoomLink { name: None, target, .. } if *target == a),
        "{:?}",
        form.join
    );
    assert!(shows(&rt, "the room you picked in Discover"));
    press(&mut rt, "form-submit");
    let sent: Vec<Action> = std::mem::take(&mut rt.state.chat.outgoing)
        .into_iter()
        .map(|c| c.action)
        .collect();
    assert!(
        sent.iter()
            .any(|act| matches!(act, Action::JoinByLink { room, .. }
            if bs58::encode(room.to_bytes()).into_string() == a)),
        "{sent:?}"
    );
}

#[test]
fn a_card_for_a_room_already_in_the_list_opens_it() {
    let hits = super::discover::example_hits("rust-help");
    let (mut rt, _) = open(DiscoverIndex::Ready(hits));
    assert!(shows(&rt, "In your list"));
    press(&mut rt, "discover-card-rust-help");
    assert!(!rt.state.chat.discover.open);
    assert!(
        rt.state.chat.form.open.is_none(),
        "no join dialog for a room you have"
    );
    assert_eq!(
        rt.state.chat.room().map(|r| r.key.as_str()),
        Some("rust-help")
    );
}

#[test]
fn the_reader_thread_reads_on_open_and_again_after_a_close() {
    let (tx, rx) = std::sync::mpsc::channel();
    let session = Session::new(sk(5).verifying_key(), POINTER_APP_ID, params()).unwrap();
    let gets: Arc<Mutex<Vec<(ContractInstanceId, bool)>>> = Arc::default();
    let t = Scripted {
        index: Some(signed_index()),
        down: false,
        queue: Vec::new(),
        gets: Arc::clone(&gets),
    };
    let reader = crate::discover::Reader::with_session(session, Box::new(t), move |v| {
        let _ = tx.send(v);
    });
    // Nothing is read, and no thread runs, before the dialog opens; a close first is a no-op.
    reader.close();
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    assert!(gets.lock().unwrap().is_empty());
    let ready = |rx: &std::sync::mpsc::Receiver<DiscoverIndex>| loop {
        match rx
            .recv_timeout(Duration::from_secs(10))
            .expect("a view in time")
        {
            DiscoverIndex::Ready(hits) => return hits.len(),
            DiscoverIndex::Loading => continue,
            other => panic!("{other:?}"),
        }
    };
    reader.open();
    assert_eq!(ready(&rx), 2);
    let after_first = gets.lock().unwrap().len();
    reader.close();
    reader.open();
    // The list showing stays; the index is read again (and re-subscribed) on the new
    // connection. The view is reported only if it changed, so wait on the request.
    let deadline = Instant::now() + Duration::from_secs(10);
    while gets.lock().unwrap().len() == after_first {
        assert!(Instant::now() < deadline, "read again after a reopen");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        gets.lock().unwrap().last().copied(),
        Some((fixture_index_id(), true))
    );
    // Every request it made was a GET of the pointer or of the index.
    let allowed = [pointer_id(), fixture_index_id()];
    assert!(
        gets.lock()
            .unwrap()
            .iter()
            .all(|(id, _)| allowed.contains(id))
    );
}

#[test]
fn the_native_reader_only_ever_sends_gets() {
    // As the web UI's `the_reader_never_writes_rooms_the_delegate_or_storage` pins its reader.
    let src = include_str!("../discover.rs");
    let code: String = src
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        code.matches("ContractRequest::").count(),
        1,
        "one request kind"
    );
    assert!(code.contains("ContractRequest::Get {"));
    assert_eq!(code.matches("ClientRequest::").count(), 1);
    assert!(code.contains("ClientRequest::ContractOp(get)"));
    for forbidden in [
        "DelegateOp",
        "DelegateRequest",
        "Put {",
        "Update {",
        "WriteGate::close",
    ] {
        assert!(!code.contains(forbidden), "{forbidden}");
    }
}

#[test]
fn closing_clears_the_search_and_the_chips() {
    let (mut w, views) = worker(Some(signed_index()), false);
    run(&mut w, 1);
    let (mut rt, _) = open(last(&views));
    press(&mut rt, "discover-tag-hobby");
    rt.state.chat.discover.query.replace_text("garden");
    press(&mut rt, "discover-close");
    press(&mut rt, "discover-rooms");
    assert!(rt.state.chat.discover.tags.is_empty());
    assert!(rt.state.chat.discover.query.text.is_empty());
    assert!(rt.find(&format!("discover-card-{}", owner(11))).is_some());
}

#[test]
fn choosing_a_room_keeps_the_search_and_the_chips_for_the_next_time() {
    let (mut w, views) = worker(Some(signed_index()), false);
    run(&mut w, 1);
    let (mut rt, _) = open(last(&views));
    press(&mut rt, "discover-tag-hobby");
    rt.state.chat.discover.query.replace_text("garden");
    rt.state.chat.discover.all_tags = true;
    rt.state.chat.discover_choose(&owner(11));
    assert!(!rt.state.chat.discover.open);
    rt.state.chat.close_dialog();
    assert!(rt.state.chat.open_discover());
    assert_eq!(rt.state.chat.discover.tags, ["hobby"]);
    assert_eq!(rt.state.chat.discover.query.text, "garden");
    assert!(rt.state.chat.discover.all_tags);
}

#[test]
fn choosing_a_room_already_in_the_list_keeps_the_search_too() {
    let hits = super::discover::example_hits("rust-help");
    let (mut rt, _) = open(DiscoverIndex::Ready(hits));
    rt.state.chat.discover.query.replace_text("garden");
    rt.state.chat.discover_choose("rust-help");
    assert!(!rt.state.chat.discover.open);
    assert!(rt.state.chat.open_discover());
    assert_eq!(rt.state.chat.discover.query.text, "garden");
}

#[test]
fn a_chip_and_its_filter_fold_case_alike() {
    let mut hit = room(1, 1, "Ödland", owner(11));
    hit.tags = vec!["Ödland/Wild".into()];
    let mut other = room(2, 1, "Other", owner(12));
    other.tags = vec!["chat".into()];
    let state = river_discover::atlas::fixtures::encode(&build(vec![hit, other]).state);
    let (mut w, views) = worker(Some(state), false);
    run(&mut w, 1);
    let (mut rt, _) = open(last(&views));
    // A `/` in a tag does not reach the element key, where it separates a key path.
    assert!(rt.find("discover-tag-Ödland_Wild").is_some());
    // Switched on under another spelling (an index that changed its case since).
    rt.state.chat.discover.tags = vec!["ödland/wild".into()];
    rt.invalidate();
    settle(&mut rt);
    assert!(rt.find(&format!("discover-card-{}", owner(12))).is_none());
    let border = |rt: &Runtime<RiverApp>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .and_then(|e| e.border_color)
    };
    assert_ne!(
        border(&rt, "discover-tag-Ödland_Wild"),
        border(&rt, "discover-tag-chat"),
        "the chip shows as on"
    );
    press(&mut rt, "discover-tag-Ödland_Wild");
    // One press switches it off, not on a second time under the chip's spelling.
    assert!(
        rt.state.chat.discover.tags.is_empty(),
        "{:?}",
        rt.state.chat.discover.tags
    );
    assert!(rt.find(&format!("discover-card-{}", owner(12))).is_some());
}

#[test]
fn editing_the_link_drops_the_discover_note() {
    let (mut w, views) = worker(Some(signed_index()), false);
    run(&mut w, 1);
    let (mut rt, _) = open(last(&views));
    press(&mut rt, &format!("discover-card-{}", owner(11)));
    assert!(shows(&rt, "the room you picked in Discover"));
    rt.state.chat.form.code.replace_text(card_link(&owner(12)));
    rt.state.chat.join_code_edited();
    rt.invalidate();
    settle(&mut rt);
    assert!(!shows(&rt, "the room you picked in Discover"));
}

#[test]
fn with_no_reader_the_dialog_says_discover_is_unavailable() {
    let (mut s, _) = node_app(DiscoverIndex::Loading);
    s.chat.discover = super::discover::DiscoverUi::default();
    let mut rt = render(s);
    press(&mut rt, "discover-rooms");
    assert!(rt.find("discover-error").is_some());
    assert!(rt.find("discover-loading").is_none());
}

#[test]
fn a_long_index_lays_out_a_page_of_cards_and_says_how_to_find_the_rest() {
    let base = super::discover::example_hits("none").remove(0);
    let n = super::discover::MAX_CARDS + 5;
    let hits = (0..n)
        .map(|i| {
            let mut h = base.clone();
            h.owner_key = format!("room{i}");
            h.title = format!("Room {i}");
            h.tags = vec![format!("tag{i}")];
            h
        })
        .collect();
    let (mut rt, _) = open(DiscoverIndex::Ready(hits));
    let count = |rt: &Runtime<RiverApp>| {
        rt.elements()
            .into_iter()
            .filter(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("discover-tag-"))
            })
            .count()
    };
    assert_eq!(
        count(&rt),
        river_discover::view::SHORT_CHIPS,
        "one short row"
    );
    press(&mut rt, "discover-tags-more");
    let cards = rt
        .elements()
        .into_iter()
        .filter(|e| {
            e.key
                .as_deref()
                .is_some_and(|k| k.starts_with("discover-card-room") && !k.contains("-title"))
        })
        .count();
    assert_eq!(cards, super::discover::MAX_CARDS);
    assert_eq!(
        count(&rt),
        super::discover::MAX_CHIPS,
        "one tag per room, capped"
    );
    assert!(rt.find("discover-more").is_some());
    press(&mut rt, "discover-tags-more");
    assert_eq!(count(&rt), river_discover::view::SHORT_CHIPS, "and back");
    assert!(shows(&rt, &format!("of {n} rooms")));
}

#[test]
fn one_card_per_room_when_atlas_lists_a_room_twice() {
    // The shared reader keeps one listing per room already; the dialog does not rely on it,
    // since a card's element key is its room's.
    let mut hits = super::discover::example_hits("none");
    let mut twice = hits[0].clone();
    twice.owner_key = owner(11);
    let mut again = twice.clone();
    again.title = "Second listing".into();
    hits = vec![twice, again];
    let (rt, _) = open(DiscoverIndex::Ready(hits));
    let key = format!("discover-card-{}", owner(11));
    let cards = rt
        .elements()
        .into_iter()
        .filter(|e| e.key.as_deref() == Some(key.as_str()))
        .count();
    assert_eq!(cards, 1);
}

/// A node connection whose reads fail in a way the reader does not expect.
struct Panicking;

impl Transport for Panicking {
    fn get(&mut self, _: ContractInstanceId, _: bool) -> bool {
        true
    }
    fn recv(&mut self, _: Duration) -> Option<Incoming> {
        panic!("a reader thread that dies (expected by this test)");
    }
    fn close(&mut self) {}
}

#[test]
fn a_reader_thread_that_dies_says_discover_is_unavailable() {
    let (tx, rx) = std::sync::mpsc::channel();
    let session = Session::new(sk(5).verifying_key(), POINTER_APP_ID, params()).unwrap();
    let reader = crate::discover::Reader::with_session(session, Box::new(Panicking), move |v| {
        let _ = tx.send(v);
    });
    let unavailable = DiscoverIndex::Unavailable(Unavailable::PointerUnreachable);
    reader.open();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(10)),
        Ok(unavailable.clone())
    );
    // Its Retry finds no thread, and says so again rather than showing Loading for good.
    reader.retry();
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(unavailable));
}

#[test]
fn with_no_reader_retry_keeps_the_error() {
    let (mut s, _) = node_app(DiscoverIndex::Loading);
    s.chat.discover = super::discover::DiscoverUi::default();
    let mut rt = render(s);
    press(&mut rt, "discover-rooms");
    press(&mut rt, "discover-retry");
    assert!(rt.find("discover-error").is_some());
    assert!(rt.find("discover-loading").is_none());
}

#[test]
fn a_change_of_node_keeps_the_reader_and_its_list() {
    let (mut s, host) = node_app(DiscoverIndex::Ready(super::discover::example_hits("x")));
    assert!(s.chat.open_discover());
    // The app's own path: the chat is replaced for the other node.
    s.apply_node(crate::address::NodeChoice::saved(
        crate::address::NodeAddress::parse("other.example:7509").unwrap(),
    ));
    assert!(!s.chat.discover.open);
    assert!(s.chat.open_discover());
    assert_eq!(*host.calls.lock().unwrap(), ["open", "close", "open"]);
    assert!(matches!(s.chat.discover.index, DiscoverIndex::Ready(_)));
}

#[test]
fn a_tag_switched_on_keeps_its_chip_when_the_index_drops_it() {
    let (mut w, views) = worker(Some(signed_index()), false);
    run(&mut w, 1);
    let (mut rt, _) = open(last(&views));
    press(&mut rt, "discover-tag-hobby");
    // An update arrives without the only room tagged "hobby".
    let DiscoverIndex::Ready(mut hits) = last(&views) else {
        unreachable!()
    };
    hits.retain(|h| !h.tags.iter().any(|t| t == "hobby"));
    rt.state.chat.discover.set_index(DiscoverIndex::Ready(hits));
    rt.invalidate();
    settle(&mut rt);
    assert!(rt.find("discover-no-match").is_some());
    press(&mut rt, "discover-tag-hobby");
    assert!(rt.state.chat.discover.tags.is_empty());
    assert!(rt.find(&format!("discover-card-{}", owner(11))).is_some());
}

#[test]
fn cards_do_not_repeat_the_atlas_name_label_and_the_view_shows_one_subtitle() {
    let (mut w, views) = worker(Some(signed_index()), false);
    run(&mut w, 1);
    let (rt, _) = open(last(&views));
    let cards = rt
        .elements()
        .into_iter()
        .filter(|e| {
            e.key
                .as_deref()
                .is_some_and(|k| k.starts_with("discover-card-title-"))
        })
        .count();
    assert!(cards >= 2, "expected multiple room cards, got {cards}");
    assert!(
        !shows(&rt, "Name as Atlas listed it"),
        "cards must not repeat the per-card Atlas name label"
    );
    let subtitles: Vec<_> = rt
        .elements()
        .into_iter()
        .filter(|e| e.key.as_deref() == Some("dialog-subtitle"))
        .collect();
    assert_eq!(
        subtitles.len(),
        1,
        "one view-level subtitle under Discover rooms"
    );
    assert_eq!(
        subtitles[0].text.as_deref(),
        Some("Public rooms indexed by Atlas")
    );
    let subtitle_mentions = rt
        .elements()
        .into_iter()
        .filter_map(|e| e.text)
        .filter(|t| t.contains("Public rooms indexed by Atlas"))
        .count();
    assert_eq!(subtitle_mentions, 1, "subtitle appears once, not per card");
}

#[test]
fn discover_dialog_keeps_subtitle_and_close_inside_minimum_window() {
    let rooms: Vec<_> = (1u8..=16)
        .map(|i| {
            let mut r = room(i, 1, &format!("Public Room {i}"), owner(20 + i));
            r.snippet = format!("Room {i} description");
            r.tags = vec![format!("topic-{i}"), format!("category-{i}")];
            r
        })
        .collect();
    let encoded = river_discover::atlas::fixtures::encode(&build(rooms).state);
    let (mut w, views) = worker(Some(encoded), false);
    run(&mut w, 1);
    let (mut s, _) = node_app(last(&views));
    s.chat.open_discover();
    let size = (640.0, 480.0);
    let env = Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = Runtime::new(s, view, size, env);
    rt.on_key = crate::spec().on_key;
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    settle(&mut rt);

    let els = rt.elements();
    let dialog = els
        .iter()
        .find(|e| e.key.as_deref() == Some("discover-dialog") && !e.exiting)
        .expect("discover-dialog");
    let subtitle = els
        .iter()
        .find(|e| e.key.as_deref() == Some("dialog-subtitle") && !e.exiting)
        .expect("dialog-subtitle");
    let list = els
        .iter()
        .find(|e| e.key.as_deref() == Some("discover-list") && !e.exiting)
        .expect("discover-list");
    let close = els
        .iter()
        .find(|e| e.key.as_deref() == Some("discover-close") && !e.exiting)
        .expect("discover-close");

    assert!(
        list.rect[3] >= 60.0,
        "discover-list {:?} collapsed instead of retaining usable height (dialog {:?})",
        list.rect,
        dialog.rect
    );
    assert!(
        list.rect[1] + list.rect[3] <= close.rect[1] + 0.5,
        "discover-list {:?} overlaps discover-close {:?}",
        list.rect,
        close.rect
    );
    assert!(
        subtitle.rect[0] + subtitle.rect[2] <= dialog.rect[0] + dialog.rect[2] + 0.5,
        "subtitle {:?} overflows dialog {:?}",
        subtitle.rect,
        dialog.rect
    );
    assert!(
        close.rect[1] >= 0.0 && close.rect[1] + close.rect[3] <= size.1,
        "discover-close {:?} clipped outside {size:?} (dialog {:?})",
        close.rect,
        dialog.rect
    );
    assert!(
        close.rect[1] + close.rect[3] <= dialog.rect[1] + dialog.rect[3] + 0.5,
        "discover-close {:?} overflows dialog {:?}",
        close.rect,
        dialog.rect
    );
}
