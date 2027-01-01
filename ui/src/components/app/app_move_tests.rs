use super::*;
use crate::components::app::chat_delegate::{self, legacy_delegate_pairs};
use crate::components::app::freenet_api::archived_recovery::{
    asked_generations, asked_lineage, drive, is_unasked_archived, look_again, Answer, Outcome,
    Record,
};
use crate::components::app::freenet_api::delegate_migration::tests_support::{
    all_absent_status, successor_key, DelegateSim, MockChannel,
};
use futures::executor::block_on;

thread_local! {
    /// The address this test's page is at.
    pub(super) static HERE: std::cell::Cell<Address> = const { std::cell::Cell::new(Address::First) };
}

fn at<R>(address: Address, f: impl FnOnce() -> R) -> R {
    HERE.set(address);
    let result = f();
    HERE.set(Address::First);
    result
}

/// The delegate, the web UI and the desktop app each hold River's addresses
/// (sharing them through river-core would re-key the room contract).
#[test]
fn every_copy_of_rivers_addresses_agrees() {
    let delegate = include_str!("../../../../delegates/chat-delegate/src/app_address.rs");
    let desktop = include_str!("../../../../apps/river-app/src/rooms/grant.rs");
    let gate = include_str!("../../../../scripts/legacy-delegate-gate/legacy_gate.rs");
    for (name, source, first, next) in [
        ("delegate", delegate, "RIVER_APP", "RIVER_APP_NEXT"),
        ("desktop", desktop, "RIVER_WEB_APP", "RIVER_WEB_APP_NEXT"),
        ("gate", gate, "RIVER_APP", "RIVER_APP_NEXT"),
    ] {
        for (constant, value) in [(first, RIVER_APP), (next, RIVER_APP_NEXT)] {
            let line = format!("const {constant}: &str = \"{value}\";");
            assert!(source.contains(&line), "{name} must have: {line}");
        }
    }
}

/// The delegate this build ships is the one that knows the new address.
#[test]
fn the_committed_delegate_knows_the_new_address() {
    let wasm = include_bytes!("../../../public/contracts/chat_delegate.wasm");
    let holds = |id: &str| wasm.windows(id.len()).any(|w| w == id.as_bytes());
    assert!(holds(RIVER_APP_NEXT) && holds(RIVER_APP));
}

#[test]
fn the_page_path_says_which_address_it_is() {
    for v in ["v1", "v2"] {
        let at = |id: &str| address_of(&format!("/{v}/contract/web/{id}/"));
        assert_eq!(at(RIVER_APP_NEXT), Address::Next);
        assert_eq!(at(RIVER_APP), Address::First);
        assert_eq!(at(&format!("{RIVER_APP_NEXT}x")), Address::First);
    }
    assert_eq!(address_of("/"), Address::First, "a development server");
    assert_eq!(contract_id_in("/v1/contract/web//x"), None);
}

/// The last generation before the move is the one the real-bytes gate names.
#[test]
fn the_gate_and_the_page_agree_on_the_last_generation_before_the_move() {
    let registry = include_str!("../../../../legacy_delegates.toml");
    let key: String = LAST_GENERATION_BEFORE_MOVE
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let before = registry.split(&key).next().expect("V44 is registered");
    let version = before.rsplit("version = \"V").next().unwrap();
    let version = version.split('"').next().unwrap();
    let gate = include_str!("../../../../scripts/legacy-delegate-gate/legacy_gate.rs");
    assert!(gate.contains(&format!("const LAST_BEFORE_MOVE: u32 = {version};")));
}

#[test]
fn a_later_generation_is_asked_at_both_addresses() {
    let mut table = legacy_delegate_pairs().to_vec();
    let last = table
        .iter()
        .position(|(k, _)| *k == LAST_GENERATION_BEFORE_MOVE)
        .expect("V44 is registered");
    table.truncate(last + 1);
    table.push(([1; 32], [2; 32]));
    let all: Vec<usize> = (0..table.len()).collect();
    assert_eq!(answering(Address::First, &table, all.clone()), all);
    assert_eq!(answering(Address::Next, &table, all), [last + 1]);
    // Without the row nothing is known to answer.
    assert!(answering(Address::Next, &[([1; 32], [2; 32])], vec![0]).is_empty());
}

/// The live paths, not only the rule: at the new address no generation that
/// cannot answer is swept, journaled or walked, and none of their late replies
/// starts a sweep.
#[test]
fn the_new_address_never_asks_a_generation_that_cannot_answer() {
    let blind = blind_generations();
    assert!(blind.iter().any(|(k, _)| *k == LAST_GENERATION_BEFORE_MOVE));
    let first = at(Address::First, || (asked_generations(), asked_lineage()));
    assert!(!first.0.is_empty() && first.0.len() == first.1.len());
    assert!(!is_unasked_archived(&LAST_GENERATION_BEFORE_MOVE));
    at(Address::Next, || {
        let blind_end = first_to_answer_next(legacy_delegate_pairs());
        assert!(asked_generations().iter().all(|&i| i >= blind_end));
        for entry in asked_lineage() {
            assert!(entry.generation as usize >= blind_end);
        }
        for (key, _) in &blind {
            assert!(is_unasked_archived(key));
        }
        if asked_generations().is_empty() {
            assert!(!block_on(chat_delegate::fire_legacy_migration_request()));
        }
    });
}

/// Only the old address can search the archived generations, so the button that
/// asks for it goes there, and leaves no search running here.
#[test]
fn looking_for_older_rooms_goes_to_the_old_address() {
    assert!(!at(Address::First, look_at_first_address));
    let source = include_str!("freenet_api/archived_recovery.rs");
    let body = |name: &str| {
        let from = source.find(name).expect(name);
        &source[from..from + source[from..].find("\n}\n").unwrap()]
    };
    let look = body("pub(crate) fn look_again() {");
    assert!(look.find("look_at_first_address()").unwrap() < look.find("s.forced = true").unwrap());
    let _ = look_again;
}

/// At the new address the archived search neither asks nor records anything,
/// pressed or not: every answer would be empty, and the old page shares the
/// record.
#[test]
fn the_new_address_runs_no_archived_search() {
    struct Settled;
    impl ArchiveIo for Settled {
        async fn settled(&self, _forced: bool) -> Option<bool> {
            Some(true)
        }
        async fn probe(&self, _: &[DelegateKey]) -> Result<Vec<Answer>, String> {
            panic!("asked")
        }
        fn record(&self) -> Option<Record> {
            None
        }
        async fn update(&self, _: impl FnOnce(Option<Record>) -> Record) -> Result<(), String> {
            panic!("recorded")
        }
        async fn sleep(&self, _ms: u64) {}
        fn now_ms(&self) -> u64 {
            0
        }
    }
    for forced in [false, true] {
        let outcome = at(Address::Next, || block_on(drive(&Settled, forced)));
        assert_eq!(outcome, Outcome::NotNeeded);
    }
}

/// A node that answers each probe as told; nothing else is asked of it.
struct Probe(Result<Vec<(DelegateKey, Answer)>, String>);

impl ArchiveIo for Probe {
    async fn settled(&self, _forced: bool) -> Option<bool> {
        unreachable!()
    }
    async fn probe(&self, targets: &[DelegateKey]) -> Result<Vec<Answer>, String> {
        let known = self.0.clone()?;
        let answer = |t: &DelegateKey| known.iter().find(|(k, _)| k == t).map(|(_, a)| *a);
        Ok(targets
            .iter()
            .map(|t| answer(t).unwrap_or(Answer::Missing))
            .collect())
    }
    fn record(&self) -> Option<Record> {
        unreachable!()
    }
    async fn update(&self, _: impl FnOnce(Option<Record>) -> Record) -> Result<(), String> {
        unreachable!("the new address must not write the archived record")
    }
    async fn sleep(&self, _ms: u64) {}
    fn now_ms(&self) -> u64 {
        0
    }
}

fn key(n: u8) -> DelegateKey {
    DelegateKey::new([n; 32], CodeHash::new([n; 32]))
}

fn node() -> MockChannel {
    MockChannel::default().with_delegate(&successor_key(), DelegateSim::default())
}

fn gate(channel: &MockChannel, probe: &Probe, earlier: &[DelegateKey]) -> Result<Gate, String> {
    let blind: Vec<DelegateKey> = (1..=30).map(key).collect();
    block_on(gate_for(channel, probe, &successor_key(), earlier, &blind))
}

/// Someone who skipped the release that copies their rooms: whichever older
/// generation they have, and even if it does not answer, the new page stays
/// closed, until the old page has written the record.
#[test]
fn the_new_page_stays_closed_over_an_uncopied_generation() {
    for answer in [Answer::Installed, Answer::Silent] {
        for n in [1, 13, 30] {
            let channel = node();
            let probe = Probe(Ok(vec![(key(n), answer)]));
            assert_eq!(
                gate(&channel, &probe, &[]),
                Ok(Gate::Fetch),
                "{n} {answer:?}"
            );
            assert_eq!(channel.stored(&successor_key(), MOVE_RECORD_KEY), None);
            channel.put(&successor_key(), MOVE_RECORD_KEY, COPIED);
            assert_eq!(gate(&channel, &probe, &[]), Ok(Gate::Open));
        }
    }
}

#[test]
fn a_newcomer_enters_the_new_page_directly() {
    let channel = node();
    assert_eq!(gate(&channel, &Probe(Ok(vec![])), &[]), Ok(Gate::Open));
    let stored = channel.stored(&successor_key(), MOVE_RECORD_KEY);
    assert_eq!(stored.as_deref(), Some(NOTHING_INSTALLED));
}

/// A node that does not answer proves nothing.
#[test]
fn the_new_page_stays_closed_when_the_node_is_silent() {
    let channel = node();
    assert!(gate(&channel, &Probe(Err("down".into())), &[]).is_err());
    channel.silence(&successor_key(), true);
    assert!(gate(&channel, &Probe(Ok(vec![])), &[]).is_err());
}

/// A later re-key starts with an empty store: the record comes from the
/// generation before it, so nobody is sent to the old address twice.
#[test]
fn the_record_survives_a_re_key() {
    let (older, newer) = (key(101), key(102));
    let channel = node().with_delegate(&newer, DelegateSim::default());
    channel.put(&older, MOVE_RECORD_KEY, COPIED);
    let installed = Probe(Ok(vec![(key(30), Answer::Installed)]));
    let earlier = [newer.clone(), older.clone()];
    assert_eq!(gate(&channel, &installed, &earlier), Ok(Gate::Open));
    let stored = channel.stored(&successor_key(), MOVE_RECORD_KEY);
    assert_eq!(stored.as_deref(), Some(COPIED));
    // One that is silent does not stand in the way of the next.
    let channel = node();
    channel.put(&older, MOVE_RECORD_KEY, COPIED);
    channel.silence(&newer, true);
    assert_eq!(gate(&channel, &installed, &earlier), Ok(Gate::Open));
}

/// A page load on which everything ended, with this journal status.
fn ended(status: Option<&JournalStatus>) -> PageLoad {
    PageLoad {
        walk_decided: true,
        search_ended: true,
        rooms_read: true,
        load_workers: 0,
        sweep_pacing: false,
        driver_busy: false,
        archived_unread: false,
        journal: JournalSession {
            begun: true,
            status: status.cloned(),
            ..Default::default()
        },
    }
}

pub(crate) fn copying_ended(status: Option<&JournalStatus>) -> Copying {
    copying(&ended(status))
}

#[test]
fn copying_is_done_only_when_nothing_can_be_left_behind() {
    let complete = JournalStatus::Complete { rejected_items: 0 };
    assert_eq!(copying_ended(Some(&complete)), Copying::Done);
    assert_eq!(copying_ended(Some(&all_absent_status(1))), Copying::Done);
    assert_eq!(
        copying_ended(Some(&JournalStatus::NotStarted)),
        Copying::Incomplete
    );
    assert_eq!(
        copying_ended(Some(&JournalStatus::Complete { rejected_items: 1 })),
        Copying::Incomplete
    );
    assert_eq!(copying_ended(None), Copying::Running);
}

/// Each thing that still copies keeps the page waiting, and each that failed or
/// was left out keeps it from being recorded as done.
#[test]
fn every_part_of_a_page_load_counts() {
    type Change = fn(&mut PageLoad);
    let after = |change: Change| {
        let mut load = ended(Some(&JournalStatus::Complete { rejected_items: 0 }));
        change(&mut load);
        copying(&load)
    };
    let running: [(&str, Change); 9] = [
        ("walk decision", |l| l.walk_decided = false),
        ("archived search", |l| l.search_ended = false),
        ("room set", |l| l.rooms_read = false),
        ("load worker", |l| l.load_workers = 1),
        ("sweep", |l| l.sweep_pacing = true),
        ("walk or top-up", |l| l.driver_busy = true),
        ("walk", |l| l.journal.walk_in_flight = true),
        ("walk status", |l| l.journal.walk_status_unknown = true),
        ("sweep flag", |l| {
            l.journal.sweep_flagged_since_status = true
        }),
    ];
    for (what, change) in running {
        assert_eq!(after(change), Copying::Running, "{what}");
    }
    let left: [(&str, Change); 2] = [
        ("archived generation", |l| l.archived_unread = true),
        ("top-up", |l| l.journal.topup_failed = true),
    ];
    for (what, change) in left {
        assert_eq!(after(change), Copying::Incomplete, "{what}");
    }
}

#[test]
fn an_open_page_never_closes_again() {
    for found in [Gate::Checking, Gate::Fetch, Gate::Failed, Gate::Open] {
        assert_eq!(gate_after(Gate::Open, found), Gate::Open);
        assert_eq!(gate_after(Gate::Failed, found), found);
    }
}

/// The old page records, and the new one checks, not the other way round.
#[test]
fn each_address_does_its_own_part() {
    let journal = include_str!("freenet_api/migration_journal.rs");
    assert!(journal.contains("app_move::on_journal_begun();"));
    let source = include_str!("app_move.rs");
    assert!(source.contains("Address::Next => check_gate(),"));
    assert!(source.contains("Address::First => settle(),"));
}

/// Nothing that could join, create or import a room is on a closed page.
#[test]
fn the_closed_page_replaces_everything_that_writes_rooms() {
    let app = include_str!("../app.rs");
    let gate = app.find("if app_move::gate_open() {").expect("the gate");
    let closed = app.find("app_move::MoveGate {}").expect("the closed page");
    for part in [
        "RoomList {}",
        "Conversation {}",
        "MemberList {}",
        "ViewedRoomPane {}",
        "DiscoverPane {}",
        "CreateRoomModal {}",
        "DmThreadModal {}",
        "ReceiveInvitationModal {",
    ] {
        let place = app.rfind(part).unwrap_or_else(|| panic!("no {part}"));
        assert!(
            gate < place && place < closed,
            "{part} must be behind the gate"
        );
    }
}

/// The query and fragment arrive byte for byte, without the node's flag (which
/// would load the app outside its shell) and River's own marks.
#[test]
fn the_query_and_fragment_survive_the_way_there_and_back() {
    for id in [RIVER_APP, RIVER_APP_NEXT] {
        let base = format!("/v1/contract/web/{id}/");
        for (search, hash, rest) in [
            ("", "", ""),
            ("?__sandbox=1", "#a=b", "#a=b"),
            (
                "?__sandbox=1&invitation=a%2Bb%3D&_rgen=r1&room=x&_reload=2&_look=1",
                "#h",
                "?invitation=a%2Bb%3D&room=x#h",
            ),
        ] {
            assert_eq!(path_at(id, search, hash), format!("{base}{rest}"));
        }
    }
    assert!(asked_to_look("?__sandbox=1&_look=1"));
    assert!(!asked_to_look("?__sandbox=1&_looks=1") && !asked_to_look(""));
}

/// Turning this on belongs to the release that publishes both addresses, which
/// needs Ian's approval (backlog #1449). Until then an invitation opens here.
#[test]
fn the_move_is_not_switched_on_yet() {
    const { assert!(!MOVED) };
    assert!(!leaves_invitations_to_next());
}
