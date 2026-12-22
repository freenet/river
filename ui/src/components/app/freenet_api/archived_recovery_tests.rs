//! Tests of `archived_recovery`: which generations are asked, when, how often,
//! and what is recorded.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use futures::executor::block_on;

use super::*;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// A scripted node: `installed` generations answer, `silent` ones never do (or
/// not for the first `quiet_rounds` rounds), every other one is missing.
#[derive(Default)]
struct FakeIo {
    rooms_empty: Option<bool>,
    installed: HashSet<[u8; 32]>,
    silent: HashMap<[u8; 32], u32>,
    down: bool,
    store_fails: bool,
    now: u64,
    asked: RefCell<Vec<[u8; 32]>>,
    waves: RefCell<Vec<usize>>,
    stored: RefCell<Vec<Record>>,
}

impl ArchiveIo for FakeIo {
    async fn settled(&self, _forced: bool) -> Option<bool> {
        self.rooms_empty
    }
    async fn probe(&self, targets: &[DelegateKey]) -> Result<Vec<Answer>, String> {
        if self.down {
            return Err("down".into());
        }
        self.waves.borrow_mut().push(targets.len());
        Ok(targets
            .iter()
            .map(|t| {
                let key = <[u8; 32]>::try_from(t.bytes()).unwrap();
                self.asked.borrow_mut().push(key);
                let times = self.asked.borrow().iter().filter(|k| **k == key).count() as u32;
                if self.silent.get(&key).is_some_and(|quiet| times <= *quiet) {
                    Answer::Silent
                } else if self.installed.contains(&key) {
                    Answer::Installed
                } else {
                    Answer::Missing
                }
            })
            .collect())
    }
    async fn store(&self, record: &Record) -> Result<(), String> {
        if self.store_fails {
            return Err("refused".into());
        }
        self.stored.borrow_mut().push(record.clone());
        Ok(())
    }
    async fn sleep(&self, _ms: u64) {}
    fn now_ms(&self) -> u64 {
        self.now
    }
}

fn new_user() -> FakeIo {
    FakeIo {
        rooms_empty: Some(true),
        now: 1_000 * DAY_MS,
        ..Default::default()
    }
}

/// The archived generations with a runnable WASM, oldest first.
fn askable() -> Vec<[u8; 32]> {
    let mut keys: Vec<[u8; 32]> = probe_targets(legacy_delegate_pairs(), &[])
        .iter()
        .map(|k| <[u8; 32]>::try_from(k.bytes()).unwrap())
        .collect();
    keys.reverse();
    keys
}

#[test]
fn the_registry_holds_every_archived_generation_and_the_boundary() {
    let table = legacy_delegate_pairs();
    assert_eq!(table[archive_boundary()].0, OLDEST_STARTUP_GENERATION);
    // V1-V3 and V7-V41: 38 rows, 4 of them dead.
    assert_eq!(archive_boundary(), 38);
    assert_eq!(askable().len(), 34);
    for dead in KNOWN_DEAD {
        assert!(table[..archive_boundary()].iter().any(|(k, _)| *k == dead));
    }
}

/// The release gate and this module must agree on which generations are dead:
/// one that the gate proves working but is listed here would never be asked.
#[test]
fn the_dead_generations_are_the_release_gates() {
    let registry = include_str!("../../../../../legacy_delegates.toml");
    let manifest = include_str!("../../../../../scripts/legacy-delegate-gate/manifest.txt");
    let mut dead: Vec<String> = Vec::new();
    for line in manifest.lines().filter(|l| !l.starts_with('#')) {
        let mut words = line.split_whitespace();
        if let (Some(version), Some("dead")) = (words.next(), words.next()) {
            let row = &registry[registry
                .find(&format!("version = \"{version}\""))
                .expect("a manifest version is registered")..];
            let key = row.split("delegate_key = \"").nth(1).unwrap();
            dead.push(key[..64].to_owned());
        }
    }
    dead.sort();
    let mut known: Vec<String> = KNOWN_DEAD
        .iter()
        .map(|k| k.iter().map(|b| format!("{b:02x}")).collect())
        .collect();
    known.sort();
    assert_eq!(dead, known);
}

/// The desktop app has its own copy of the boundary and the dead list.
#[test]
fn the_desktop_app_has_the_same_boundary() {
    let carry = include_str!("../../../../../apps/river-app/src/rooms/carry.rs");
    for key in KNOWN_DEAD.iter().chain([&OLDEST_STARTUP_GENERATION]) {
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        assert!(carry.contains(&hex), "{hex} is not in carry.rs");
    }
    let prefix = std::str::from_utf8(DESKTOP_ARCHIVED_PREFIX).unwrap();
    assert_eq!(carry.matches(&format!("b\"{prefix}")).count(), 2);
}

#[test]
fn only_startup_generations_are_asked_until_an_archived_one_is_active() {
    let table = legacy_delegate_pairs();
    let boundary = archive_boundary();
    let startup: Vec<usize> = (boundary..table.len()).collect();
    assert_eq!(asked_in(table, boundary, &[]), startup);
    let mut with_two = vec![3, 30];
    with_two.extend(&startup);
    assert_eq!(
        asked_in(table, boundary, &[table[30].0, table[3].0]),
        with_two,
        "registry order, whatever order they were found in"
    );
    // A registry without the boundary row archives nothing.
    assert_eq!(boundary_in(&table[..5]), 0);
}

#[test]
fn a_new_user_is_asked_once_and_never_again_on_the_next_load() {
    let io = new_user();
    let (outcome, record) = block_on(drive(&io, None, false));
    assert_eq!(outcome, Outcome::Asked { found: 0 });
    assert_eq!(io.asked.borrow().len(), 34, "one request each");
    assert!(io.waves.borrow().iter().all(|n| *n <= PROBE_WAVE));
    let record = record.unwrap();
    assert!(record.done && record.active.is_empty());
    assert_eq!(io.stored.borrow().as_slice(), [record.clone()]);

    let next = FakeIo {
        now: io.now + DAY_MS,
        ..new_user()
    };
    let (outcome, after) = block_on(drive(&next, Some(record.clone()), false));
    assert_eq!(outcome, Outcome::NotNeeded);
    assert_eq!(after, Some(record));
    assert!(next.asked.borrow().is_empty() && next.stored.borrow().is_empty());
}

#[test]
fn every_askable_generation_is_found_when_installed() {
    for key in askable() {
        let io = FakeIo {
            installed: HashSet::from([key]),
            ..new_user()
        };
        let (outcome, record) = block_on(drive(&io, None, false));
        assert_eq!(outcome, Outcome::Asked { found: 1 });
        assert_eq!(record.unwrap().active, [key]);
    }
}

#[test]
fn a_user_with_rooms_is_not_asked_unless_they_ask() {
    let io = FakeIo {
        rooms_empty: Some(false),
        installed: HashSet::from([askable()[5]]),
        ..new_user()
    };
    assert_eq!(
        block_on(drive(&io, None, false)),
        (Outcome::NotNeeded, None)
    );
    assert!(io.asked.borrow().is_empty());
    let (outcome, record) = block_on(drive(&io, None, true));
    assert_eq!(outcome, Outcome::Asked { found: 1 });
    assert_eq!(record.unwrap().active, [askable()[5]]);
}

#[test]
fn an_unsettled_load_asks_nothing() {
    let io = FakeIo {
        rooms_empty: None,
        ..new_user()
    };
    for forced in [false, true] {
        assert_eq!(block_on(drive(&io, None, forced)), (Outcome::Failed, None));
    }
    assert!(io.asked.borrow().is_empty());
}

/// A slow generation is waited for before anything older is activated.
#[test]
fn a_generation_silent_at_first_is_asked_again() {
    let (slow, older) = (askable()[30], askable()[2]);
    let io = FakeIo {
        installed: HashSet::from([slow, older]),
        silent: HashMap::from([(slow, 2)]),
        ..new_user()
    };
    let (outcome, record) = block_on(drive(&io, None, false));
    assert_eq!(outcome, Outcome::Asked { found: 2 });
    let record = record.unwrap();
    assert!(record.done);
    assert_eq!(io.stored.borrow().len(), 1, "recorded once, with both");
    assert_eq!(
        HashSet::from_iter(record.active),
        HashSet::from([slow, older])
    );
}

#[test]
fn a_generation_that_stays_silent_is_asked_on_a_few_loads_only() {
    let mute = askable()[10];
    let io = FakeIo {
        // Rooms were found meanwhile: an open record is still settled.
        rooms_empty: Some(false),
        silent: HashMap::from([(mute, u32::MAX)]),
        ..new_user()
    };
    let mut record = Some(Record {
        active: vec![askable()[2]],
        ..Default::default()
    });
    let mut loads = 0;
    loop {
        let (outcome, after) = block_on(drive(&io, record, false));
        record = after;
        if outcome == Outcome::NotNeeded {
            break;
        }
        loads += 1;
    }
    assert_eq!(loads, MAX_OPEN_LOADS);
    let record = record.unwrap();
    assert!(record.done);
    assert_eq!(record.active, [askable()[2]], "what was found stays");
}

/// The record is durable before anything is imported.
#[test]
fn nothing_is_activated_when_the_answer_cannot_be_recorded() {
    for io in [
        FakeIo {
            store_fails: true,
            installed: HashSet::from([askable()[7]]),
            ..new_user()
        },
        FakeIo {
            down: true,
            ..new_user()
        },
    ] {
        assert_eq!(block_on(drive(&io, None, false)), (Outcome::Failed, None));
    }
}

#[test]
fn a_user_without_rooms_is_asked_again_after_a_month() {
    let record = Record {
        done: true,
        checked_at_ms: DAY_MS,
        ..Default::default()
    };
    let at = |now| probe_wanted(Some(&record), true, false, now);
    assert!(!at(DAY_MS + RECHECK_AFTER_MS - 1));
    assert!(at(DAY_MS + RECHECK_AFTER_MS));
    // A clock set back does not ask on every load.
    assert!(!at(0));
    assert!(!probe_wanted(Some(&record), false, false, u64::MAX));
}

#[test]
fn looking_again_offers_what_was_turned_down_and_keeps_what_was_found() {
    let before = Record {
        done: true,
        open_loads: MAX_OPEN_LOADS,
        active: vec![[1; 32]],
        declined: vec![[9; 32]],
        ..Default::default()
    };
    let after = record_after(Some(before.clone()), &[[2; 32]], 0, true, 5);
    assert_eq!(after.active, [[1; 32], [2; 32]]);
    assert!(after.declined.is_empty() && after.done);
    assert_eq!(after.open_loads, 0);
    let after = record_after(Some(before), &[], 0, false, 5);
    assert_eq!(after.declined, [[9; 32]]);
}

#[test]
fn the_record_survives_a_round_trip_and_a_missing_field() {
    let record = Record {
        done: true,
        active: vec![[3; 32]],
        review: true,
        ..Default::default()
    };
    let bytes = encode(&record).unwrap();
    assert_eq!(
        ciborium::from_reader::<Record, _>(&bytes[..]).unwrap(),
        record
    );
    let mut empty = Vec::new();
    ciborium::into_writer(&HashMap::<String, bool>::new(), &mut empty).unwrap();
    assert_eq!(
        ciborium::from_reader::<Record, _>(&empty[..]).unwrap(),
        Record::default()
    );
}

/// Only an identity from before the pruning, replaced by one from after it, is
/// a loss the user did not choose.
#[test]
fn only_an_archived_identity_that_a_newer_one_replaced_is_offered() {
    assert!(worth_offering(37, 38, 38));
    assert!(worth_offering(0, u32::MAX, 38));
    assert!(!worth_offering(3, 37, 38), "both archived");
    assert!(!worth_offering(38, 39, 38), "both current");
}

/// The bookkeeping stays in its own store across a re-key; an identity the user
/// set aside is carried.
#[test]
fn a_rekey_carries_kept_identities_and_not_the_record() {
    use crate::components::app::freenet_api::delegate_migration::{
        classify_recovered, RecoveredItem,
    };
    let vk = ed25519_dalek::SigningKey::from_bytes(&[7; 32]).verifying_key();
    assert!(matches!(
        classify_recovered(&kept_identity_key(&vk, &vk), b"any"),
        RecoveredItem::KeptIdentity
    ));
    for key in [
        ARCHIVED_RECORD_KEY,
        b"__river_app_archived_walk__:pending",
        b"__river_app_archived_walk__:done",
    ] {
        assert!(matches!(
            classify_recovered(key, b"any"),
            RecoveredItem::MigrationMarker
        ));
    }
}
