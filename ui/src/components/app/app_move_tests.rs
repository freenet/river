use super::*;
use crate::components::app::chat_delegate::legacy_delegate_pairs;
use crate::components::app::freenet_api::delegate_migration::tests_support::all_absent_status;

/// The delegate, the web UI and the desktop app each hold River's addresses
/// (sharing them through river-core would re-key the room contract).
#[test]
fn every_copy_of_rivers_addresses_agrees() {
    let delegate = include_str!("../../../../delegates/chat-delegate/src/app_address.rs");
    let desktop = include_str!("../../../../apps/river-app/src/rooms/grant.rs");
    for (name, source, first, next) in [
        ("delegate", delegate, "RIVER_APP", "RIVER_APP_NEXT"),
        ("desktop", desktop, "RIVER_WEB_APP", "RIVER_WEB_APP_NEXT"),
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

/// No generation registered when this was written knows the new address, so the
/// new address asks none of them, and the old one asks exactly what it did.
#[test]
fn the_new_address_never_asks_a_generation_that_cannot_answer() {
    let table = legacy_delegate_pairs();
    let last = table
        .iter()
        .position(|(k, _)| *k == LAST_GENERATION_BEFORE_MOVE);
    let last = last.expect("V44 is registered");
    let all: Vec<usize> = (0..table.len()).collect();
    assert_eq!(answering(Address::First, table, all.clone()), all);
    let asked = answering(Address::Next, table, all);
    assert!(asked.iter().all(|&i| i > last), "{asked:?}");

    // A generation registered after it does know the address.
    let mut later = table.to_vec();
    later.push(([1; 32], [2; 32]));
    let all: Vec<usize> = (0..later.len()).collect();
    assert!(answering(Address::Next, &later, all).contains(&table.len()));
    // Without the row nothing is known to answer.
    assert!(answering(Address::Next, &[([1; 32], [2; 32])], vec![0]).is_empty());
}

#[test]
fn only_a_finished_or_absent_lineage_counts_as_copied() {
    let complete = JournalStatus::Complete { rejected_items: 0 };
    assert_eq!(copied(&complete, false), Copied::ForGood);
    assert_eq!(copied(&JournalStatus::NotStarted, false), Copied::No);
    assert_eq!(copied(&all_absent_status(1), false), Copied::Yes);
    assert_eq!(copied(&all_absent_status(3), false), Copied::ForGood);
}

/// The journal leaves out the archived generations until one is found, so by
/// itself it reads complete for someone whose only rooms are in one of them.
#[test]
fn an_unfinished_search_of_archived_generations_is_not_copied() {
    use crate::components::app::freenet_api::archived_recovery::{search_pending, Record};
    let record = |done| Record {
        done,
        ..Default::default()
    };
    assert!(search_pending(Some(&record(false)), false));
    assert!(!search_pending(Some(&record(true)), true));
    assert!(search_pending(None, true), "no rooms, and nobody looked");
    assert!(!search_pending(None, false), "rooms, as at the old address");
    let complete = JournalStatus::Complete { rejected_items: 0 };
    assert_eq!(copied(&complete, true), Copied::No);
}

/// An empty list at the new address must never look final while older rooms may
/// be at the old one, or while that is not known.
#[test]
fn the_new_address_links_back_until_everything_is_copied() {
    for unsure in [None, Some(Copied::No)] {
        assert!(rooms_may_be_at_first_address(Address::Next, unsure));
        assert!(!rooms_may_be_at_first_address(Address::First, unsure));
    }
    for done in [Copied::Yes, Copied::ForGood] {
        assert!(!rooms_may_be_at_first_address(Address::Next, Some(done)));
    }
    assert_eq!(address_of(&first_address_path()), Address::First);
}

#[test]
fn the_old_page_leaves_by_itself_only_when_all_is_copied_and_settled() {
    let settled = Settled {
        loaded: true,
        copying: false,
        copied: Some(Copied::ForGood),
    };
    assert_eq!(leave(settled), Leave::Go);
    for waiting in [
        Settled {
            loaded: false,
            ..settled
        },
        Settled {
            copying: true,
            ..settled
        },
        Settled {
            copied: None,
            ..settled
        },
    ] {
        assert_eq!(leave(waiting), Leave::Wait, "{waiting:?}");
    }
    for unsure in [Copied::No, Copied::Yes] {
        let s = Settled {
            copied: Some(unsure),
            ..settled
        };
        assert_eq!(leave(s), Leave::Offer(unsure));
    }
}

/// The query and fragment arrive byte for byte, without the node's flag (which
/// would load the app outside its shell) and River's reload marks.
#[test]
fn the_query_and_fragment_survive_the_move() {
    let base = format!("/v1/contract/web/{RIVER_APP_NEXT}/");
    for (search, hash, rest) in [
        ("", "", ""),
        ("?__sandbox=1", "#a=b", "#a=b"),
        (
            "?__sandbox=1&invitation=a%2Bb%3D&_rgen=r1&room=x&_reload=2",
            "#h",
            "?invitation=a%2Bb%3D&room=x#h",
        ),
    ] {
        assert_eq!(next_address_path(search, hash), format!("{base}{rest}"));
    }
}

/// Turning this on belongs to the release that publishes both addresses, which
/// needs Ian's approval (backlog #1449).
#[test]
fn the_move_is_not_switched_on_yet() {
    const { assert!(!MOVED) };
}
