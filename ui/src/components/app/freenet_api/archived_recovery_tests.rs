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
    /// The store from this one on (counted from 0) is refused.
    store_fails_from: Option<usize>,
    /// The user turns this identity down while the generations are asked.
    declines_meanwhile: Option<[u8; 32]>,
    now: u64,
    record: RefCell<Option<Record>>,
    asked: RefCell<Vec<[u8; 32]>>,
    waves: RefCell<Vec<usize>>,
    stored: RefCell<Vec<Record>>,
}

impl FakeIo {
    fn with(self, record: Record) -> Self {
        *self.record.borrow_mut() = Some(record);
        self
    }
    fn run(&self, forced: bool) -> Outcome {
        block_on(drive(self, forced))
    }
    fn active(&self) -> HashSet<[u8; 32]> {
        let record = self.record.borrow();
        record.iter().flat_map(|r| r.active.clone()).collect()
    }
}

impl ArchiveIo for FakeIo {
    async fn settled(&self, _forced: bool) -> Option<bool> {
        self.rooms_empty
    }
    async fn probe(&self, targets: &[DelegateKey]) -> Result<Vec<Answer>, String> {
        if self.down {
            return Err("down".into());
        }
        if let (Some(id), Some(r)) = (self.declines_meanwhile, self.record.borrow_mut().as_mut()) {
            if !r.declined.contains(&id) {
                r.declined.push(id);
            }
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
    fn record(&self) -> Option<Record> {
        self.record.borrow().clone()
    }
    async fn update(&self, change: impl FnOnce(Option<Record>) -> Record) -> Result<(), String> {
        if self
            .store_fails_from
            .is_some_and(|n| self.stored.borrow().len() >= n)
        {
            return Err("refused".into());
        }
        let new = change(self.record());
        self.stored.borrow_mut().push(new.clone());
        *self.record.borrow_mut() = Some(new);
        Ok(())
    }
    async fn sleep(&self, _ms: u64) {}
    fn now_ms(&self) -> u64 {
        self.now
    }
}

/// A finished run that made `activated` generations active.
fn finished(activated: usize) -> Outcome {
    Outcome::Asked {
        activated,
        finished: true,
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
    assert_eq!(io.run(false), finished(0));
    assert_eq!(io.asked.borrow().len(), 34, "one request each");
    assert!(io.waves.borrow().iter().all(|n| *n <= PROBE_WAVE));
    let record = io.record().unwrap();
    assert!(record.done && record.active.is_empty());
    // Open first, so a tab closed now is still asked for, then settled.
    assert_eq!(*io.stored.borrow(), [Record::default(), record.clone()]);

    let next = FakeIo {
        now: io.now + DAY_MS,
        ..new_user()
    }
    .with(record.clone());
    assert_eq!(next.run(false), Outcome::NotNeeded);
    assert_eq!(next.record(), Some(record));
    assert!(next.asked.borrow().is_empty() && next.stored.borrow().is_empty());
}

#[test]
fn every_askable_generation_is_found_when_installed() {
    for key in askable() {
        let io = FakeIo {
            installed: HashSet::from([key]),
            ..new_user()
        };
        assert_eq!(io.run(false), finished(1));
        assert_eq!(io.active(), HashSet::from([key]));
    }
}

#[test]
fn a_user_with_rooms_is_not_asked_unless_they_ask() {
    let io = FakeIo {
        rooms_empty: Some(false),
        installed: HashSet::from([askable()[5]]),
        ..new_user()
    };
    assert_eq!(io.run(false), Outcome::NotNeeded);
    assert!(io.asked.borrow().is_empty() && io.record().is_none());
    assert_eq!(io.run(true), finished(1));
    assert_eq!(io.active(), HashSet::from([askable()[5]]));
}

/// The tab closed half way, and the user joined a room before the next load.
#[test]
fn a_run_cut_short_is_finished_although_there_are_rooms_by_now() {
    let cut = FakeIo {
        down: true,
        ..new_user()
    };
    assert_eq!(cut.run(false), Outcome::Failed);
    let next = FakeIo {
        rooms_empty: Some(false),
        installed: HashSet::from([askable()[5]]),
        ..new_user()
    }
    .with(cut.record().expect("an open record"));
    assert_eq!(next.run(false), finished(1));
}

#[test]
fn an_unsettled_load_asks_nothing() {
    let io = FakeIo {
        rooms_empty: None,
        ..new_user()
    };
    for forced in [false, true] {
        assert_eq!(io.run(forced), Outcome::Failed);
    }
    assert!(io.asked.borrow().is_empty() && io.record().is_none());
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
    assert_eq!(io.run(false), finished(2));
    assert_eq!(io.stored.borrow().len(), 2, "recorded once, with both");
    assert_eq!(io.active(), HashSet::from([slow, older]));
}

/// freenet/river#770: the silent one may hold the tombstone of a room an older
/// one still has, so nothing older is read until it answers or is given up on.
#[test]
fn a_silent_generation_withholds_the_older_ones_for_a_few_loads_only() {
    let (newer, mute, older) = (askable()[30], askable()[10], askable()[2]);
    let io = FakeIo {
        installed: HashSet::from([newer, older]),
        silent: HashMap::from([(mute, u32::MAX)]),
        ..new_user()
    };
    for load in 1..MAX_OPEN_LOADS {
        let outcome = io.run(false);
        let activated = usize::from(load == 1);
        assert_eq!(
            outcome,
            Outcome::Asked {
                activated,
                finished: false
            }
        );
        assert_eq!(io.active(), HashSet::from([newer]), "load {load}");
    }
    assert_eq!(io.run(false), finished(1));
    assert_eq!(io.active(), HashSet::from([newer, older]));
    assert_eq!(io.run(false), Outcome::NotNeeded);
}

/// Found and withheld is remembered: the node may be busy again on the load that
/// gives up on the silent one.
#[test]
fn a_withheld_generation_is_not_forgotten() {
    let (mute, older) = (askable()[10], askable()[2]);
    let first = record_after(None, &[older], &[mute], false, 1);
    assert!(first.active.is_empty());
    let second = record_after(Some(first), &[], &[mute, older], false, 2);
    assert!(second.active.is_empty());
    let third = record_after(Some(second), &[], &[mute, older], false, 3);
    assert!(third.done && third.held.is_empty());
    assert_eq!(third.active, [older]);
}

/// Pressing the button does not hurry the give-up, and a later question starts
/// counting afresh.
#[test]
fn only_loads_count_towards_giving_up_on_a_silent_generation() {
    let mute = [askable()[10]];
    let mut record = None;
    for _ in 0..2 * MAX_OPEN_LOADS {
        record = Some(record_after(record, &[], &mute, true, 1));
    }
    assert!(!record.unwrap().done);
    let given_up = Record {
        done: true,
        open_loads: MAX_OPEN_LOADS,
        ..Default::default()
    };
    assert!(!record_after(Some(given_up), &[], &mute, false, 2).done);
}

/// A timeout is not an absence.
#[test]
fn only_a_typed_missing_counts_as_absent() {
    assert_eq!(answer(false, false), Answer::Silent);
    assert_eq!(answer(false, true), Answer::Missing);
    assert_eq!(answer(true, false), Answer::Installed);
    assert_eq!(answer(true, true), Answer::Installed);
}

#[test]
fn a_silent_generation_that_answers_later_is_read_with_the_older_ones() {
    let (slow, older) = (askable()[10], askable()[2]);
    let io = FakeIo {
        // Rooms were found meanwhile: an open record is still settled.
        rooms_empty: Some(false),
        installed: HashSet::from([slow, older]),
        silent: HashMap::from([(slow, PROBE_ROUNDS)]),
        ..new_user()
    }
    .with(Record::default());
    io.run(false);
    assert!(io.active().is_empty());
    assert_eq!(io.run(false), finished(2));
}

/// The record is durable before anything is imported.
#[test]
fn nothing_is_activated_when_the_answer_cannot_be_recorded() {
    for store_fails_from in [0, 1] {
        let io = FakeIo {
            store_fails_from: Some(store_fails_from),
            installed: HashSet::from([askable()[7]]),
            ..new_user()
        };
        assert_eq!(io.run(false), Outcome::Failed);
        assert!(io.active().is_empty());
    }
}

/// "Keep the current one", pressed while a run is still asking.
#[test]
fn a_decision_made_during_a_run_is_kept() {
    let io = FakeIo {
        declines_meanwhile: Some([9; 32]),
        ..new_user()
    }
    .with(Record::default());
    assert_eq!(io.run(false), finished(0));
    assert_eq!(io.record().unwrap().declined, [[9; 32]]);

    // And while the record itself is being stored.
    let before = Record {
        review: true,
        ..Default::default()
    };
    let live = Record {
        review: false,
        declined: vec![[9; 32]],
        ..Default::default()
    };
    let new = Record {
        done: true,
        active: vec![[1; 32]],
        ..before.clone()
    };
    let merged = keep_decisions(Some(before), Some(live), new);
    assert!(merged.done && !merged.review);
    assert_eq!(
        (merged.active, merged.declined),
        (vec![[1; 32]], vec![[9; 32]])
    );
}

/// A failed run must not import: what it found may not be recorded.
#[test]
fn what_a_run_shows_and_whether_it_reads_the_generations() {
    let open = Outcome::Asked {
        activated: 0,
        finished: false,
    };
    assert_eq!(look_result(Outcome::Failed, true), LookStatus::Failed);
    assert_eq!(look_result(open, true), LookStatus::Failed);
    assert_eq!(look_result(finished(0), true), LookStatus::Found);
    assert_eq!(look_result(finished(0), false), LookStatus::Nothing);
    for forced in [false, true] {
        assert!(!reload_after(Outcome::Failed, forced));
        assert!(reload_after(finished(1), forced));
        assert_eq!(reload_after(finished(0), forced), forced);
        assert_eq!(reload_after(Outcome::NotNeeded, forced), forced);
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
    let after = record_after(Some(before.clone()), &[[2; 32]], &[], true, 5);
    assert_eq!(after.active, [[1; 32], [2; 32]]);
    assert!(after.declined.is_empty() && after.done);
    assert_eq!(after.open_loads, 0);
    let after = record_after(Some(before), &[], &[], false, 5);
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

fn carried(live: Option<Record>, old: Record) -> Record {
    record_carried(live, old, legacy_delegate_pairs().last().unwrap().0)
}

/// freenet/river#1276: after a re-key, a user with rooms whose question was
/// still open is asked again by itself, and what it had found is read again.
#[test]
fn an_unfinished_question_survives_a_rekey() {
    let all = askable();
    let old = Record {
        open_loads: 2,
        active: vec![all[5]],
        held: vec![all[1]],
        ..Default::default()
    };
    // The new store has no record, or one made meanwhile that asks nothing.
    let quiet = Record {
        done: true,
        open_loads: MAX_OPEN_LOADS,
        checked_at_ms: 7,
        ..Default::default()
    };
    for live in [None, Some(quiet)] {
        let record = carried(live, old.clone());
        assert!(!record.done);
        assert_eq!(record.open_loads, 0, "this store counts its own loads");
        assert_eq!(
            (&record.active, &record.held),
            (&vec![all[5]], &vec![all[1]])
        );
        let io = FakeIo {
            rooms_empty: Some(false),
            now: 1_000 * DAY_MS,
            ..Default::default()
        }
        .with(record);
        assert_eq!(io.run(false), finished(1), "asked although there are rooms");
        assert_eq!(io.active(), HashSet::from([all[1], all[5]]));
    }
}

#[test]
fn a_finished_question_and_its_decisions_survive_a_rekey() {
    let old = Record {
        done: true,
        checked_at_ms: DAY_MS,
        active: vec![[1; 32]],
        review: true,
        declined: vec![[9; 32]],
        ..Default::default()
    };
    let record = carried(None, old.clone());
    let from = record.carried_from.unwrap();
    assert_eq!(
        record,
        Record {
            carried_from: Some(from),
            ..old.clone()
        }
    );
    assert!(!probe_wanted(Some(&record), true, false, 2 * DAY_MS));

    // What the new store already knows stands beside it.
    let live = Record {
        active: vec![[2; 32]],
        held: vec![[1; 32]],
        declined: vec![[8; 32]],
        ..Default::default()
    };
    let record = carried(Some(live), old);
    assert!(!record.done, "the new store's own question is still open");
    assert_eq!(record.active, [[2; 32], [1; 32]]);
    assert!(record.held.is_empty(), "active, so no longer withheld");
    assert_eq!(record.declined, [[8; 32], [9; 32]]);
}

/// Every load may walk: a record merged on each would undo what the user did
/// since. A newer generation that was silent the first time still counts.
#[test]
fn each_earlier_record_is_merged_once() {
    let table = legacy_delegate_pairs();
    let (older, newer) = (table[table.len() - 2].0, table[table.len() - 1].0);
    let from = |key| Record {
        carried_from: Some(key),
        ..Default::default()
    };
    assert!(carry_wanted(None, &older));
    assert!(carry_wanted(Some(&Record::default()), &older));
    assert!(!carry_wanted(Some(&from(newer)), &newer));
    assert!(!carry_wanted(Some(&from(newer)), &older));
    assert!(carry_wanted(Some(&from(older)), &newer));
}

/// The live carry: stored once, and a store that is refused leaves the record
/// to be carried by a later attempt.
#[test]
fn a_record_is_carried_durably_and_once() {
    let from = legacy_delegate_pairs().last().unwrap().0;
    let found = askable()[5];
    let old = Record {
        active: vec![found],
        declined: vec![[9; 32]],
        ..Default::default()
    };
    let refused = FakeIo {
        store_fails_from: Some(0),
        ..Default::default()
    };
    assert!(block_on(carry_with(&refused, from, old.clone())).is_err());
    assert!(carry_wanted(refused.record().as_ref(), &from));

    let io = FakeIo::default();
    assert_eq!(
        block_on(carry_with(&io, from, old.clone())),
        Ok(vec![found])
    );
    assert_eq!(io.record().unwrap().declined, [[9; 32]]);
    // The user looks again, which clears what they had turned down.
    io.record.borrow_mut().as_mut().unwrap().declined.clear();
    assert_eq!(block_on(carry_with(&io, from, old)), Ok(vec![]));
    assert!(io.record().unwrap().declined.is_empty());
    assert_eq!(io.stored.borrow().len(), 1);
}

/// The old page may only record that everything was copied (`app_move`) when no
/// archived generation can hold anything more.
#[test]
fn nothing_in_an_archived_generation_is_left_unnoticed() {
    let found = askable()[5];
    let with = |record: Option<Record>| State {
        record,
        ..Default::default()
    };
    let done = Record {
        done: true,
        active: vec![found],
        ..Default::default()
    };
    assert!(!left_unread(&with(None)), "the search was not needed");
    assert!(!left_unread(&with(Some(done.clone()))), "found and read");
    for (what, record) in [
        ("unfinished", Record::default()),
        (
            "an identity on offer",
            Record {
                review: true,
                ..done.clone()
            },
        ),
        (
            "silent until given up on",
            Record {
                open_loads: MAX_OPEN_LOADS,
                ..done.clone()
            },
        ),
    ] {
        assert!(left_unread(&with(Some(record))), "{what}");
    }
    let failed = State {
        carry_failed: true,
        ..Default::default()
    };
    assert!(left_unread(&failed), "an earlier record was not carried");
}

/// The earlier delegate found a generation, and its import may have been cut
/// short there. On the page load that carries its record nothing reads that
/// generation, so the load must not count as complete.
#[test]
fn a_carried_generation_is_unread_until_the_next_load() {
    let from = legacy_delegate_pairs().last().unwrap().0;
    let found = askable()[5];
    let old = Record {
        done: true,
        active: vec![found],
        ..Default::default()
    };
    let io = FakeIo::default();
    let carried_now = block_on(carry_with(&io, from, old)).unwrap();
    let mut state = State {
        record: io.record(),
        carried_now,
        ..Default::default()
    };
    assert!(left_unread(&state));
    state.carried_now.clear();
    assert!(!left_unread(&state), "asked from the next load on");
}

/// Giving up on a silent generation is not forgotten by a re-key.
#[test]
fn a_generation_given_up_on_stays_so_across_a_re_key() {
    let from = legacy_delegate_pairs().last().unwrap().0;
    let old = Record {
        done: true,
        open_loads: MAX_OPEN_LOADS,
        ..Default::default()
    };
    let state = State {
        record: Some(record_carried(None, old, from)),
        ..Default::default()
    };
    assert!(left_unread(&state));
}

/// The delegates up to V44 dropped that count when they carried a record, so
/// "done" in a carried one may hide a generation that never answered. It is
/// asked once more.
#[test]
fn a_carried_record_that_may_hide_a_silent_generation_is_asked_again() {
    let from = app_move::LAST_GENERATION_BEFORE_MOVE;
    let carried = |old: Record| record_carried(None, old, from);
    let old = Record {
        done: true,
        carried_from: Some([7; 32]),
        ..Default::default()
    };
    let record = carried(old.clone());
    assert!(!record.done);
    assert!(probe_wanted(Some(&record), false, false, 0));
    // Its own search: the count is there, or every generation answered.
    let own = carried(Record {
        carried_from: None,
        ..old
    });
    assert!(own.done);
}

/// The offer of an older identity comes back by reading its generation again. A
/// load on which that generation stays silent, or is read only in part, must not
/// count as a decision.
#[test]
fn an_offer_stays_open_while_its_generation_was_not_read() {
    let mut state = State {
        record: Some(Record {
            done: true,
            review: true,
            active: vec![[1; 32], [2; 32]],
            ..Default::default()
        }),
        ..Default::default()
    };
    let open = |state: &State| review_after(true, false, offers_unseen(state));
    assert!(open(&state), "both silent");
    for (key, part) in [
        ([1; 32], Part::PerRoom),
        ([1; 32], Part::Blob),
        ([2; 32], Part::Blob),
    ] {
        state.read_now.push((key, part));
        assert!(open(&state), "{state:?}", state = state.read_now);
    }
    state.read_now.push(([2; 32], Part::PerRoom));
    assert!(!open(&state), "read, and nothing is on offer");
}

/// Every end of the sweep's two reads says whether the generation was read, and
/// every failure of the per-room one that it was not.
#[test]
fn the_sweep_says_what_it_read() {
    let src = crate::util::strip_comments(include_str!("response_handler.rs"));
    let src = src.split("mod tests {").next().unwrap();
    let from = src.find("async fn migrate_legacy_per_room(").unwrap();
    let per_room = &src[from..from + src[from..].find("\n}\n").unwrap()];
    let failures = per_room.matches("worker.mark_fetch_failure();").count();
    // The last failure, a refused merge, returns.
    assert_eq!(per_room.matches("all_read = false;").count(), failures - 1);
    assert_eq!(per_room.matches("Part::PerRoom").count(), 3);
    assert_eq!(per_room.matches("if all_read {").count(), 2);
    assert_eq!(src.matches("Part::Blob").count(), 2);
}

/// The sweep under way counts its answers against the generations it asked, so
/// one found in an earlier record waits for the next read.
#[test]
fn a_generation_from_an_earlier_record_is_asked_from_the_next_load_on() {
    let record = Record {
        active: vec![[1; 32], [2; 32]],
        ..Default::default()
    };
    assert_eq!(active_now(Some(&record), &[[2; 32]]), [[1; 32]]);
    assert_eq!(active_now(Some(&record), &[]), [[1; 32], [2; 32]]);
    assert!(active_now(None, &[]).is_empty());
}

/// On the page load that carried an earlier record, its generations are held
/// back from the sweep. The button must not call that "no older storage", and
/// an offer they may hold is still to be reviewed.
#[test]
fn a_generation_held_back_still_counts_as_older_data_and_keeps_the_review_open() {
    let mut state = State::default();
    assert!(!holds_older_data(&state));
    state.record = Some(Record::default());
    assert!(!holds_older_data(&state), "a record that found nothing");
    state.record.as_mut().unwrap().active = vec![[1; 32]];
    state.carried_now = vec![[1; 32]];
    assert!(active_now(state.record.as_ref(), &state.carried_now).is_empty());
    assert!(holds_older_data(&state));

    assert!(review_after(true, false, true), "its offers were not seen");
    assert!(!review_after(false, false, true), "nothing to review");
    assert!(!review_after(true, false, false), "read, and none is left");
    assert!(review_after(false, true, false));
}

/// "Keep the current one" in a store that has no record yet.
#[test]
fn a_decision_is_kept_without_a_record() {
    let identity = vk(9);
    let new = record_changed(true, None, |r| add_declined(r, &identity)).unwrap();
    assert_eq!(new.declined, [identity.to_bytes()]);
    assert!(!probe_wanted(Some(&new), false, false, u64::MAX));
    assert!(
        probe_wanted(Some(&new), true, false, 1_000 * DAY_MS),
        "a user left without rooms is still asked for"
    );
    assert_eq!(record_changed(true, None, |r| r.review = false), None);
    assert_eq!(
        record_changed(false, None, |r| r.review = true),
        None,
        "an unread record is never replaced"
    );
}

/// The bookkeeping is never imported as an item; an identity the user set aside
/// is carried.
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

// ---------------------------------------------------------------------------
// Switching identity
// ---------------------------------------------------------------------------

fn vk(seed: u8) -> VerifyingKey {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32]).verifying_key()
}

const OWNER: u8 = 60;

/// The user's copy of the room, as identity `seed`.
fn room_as(seed: u8) -> RoomData {
    let mut room = crate::room_data::test_minimal_room_data(vk(OWNER));
    room.self_sk = Some(ed25519_dalek::SigningKey::from_bytes(&[seed; 32]));
    room.self_vk = Some(vk(seed));
    room
}

fn sent(text: &str, seed: u8) -> OutboundDmStore {
    let id = river_core::room_state::member::MemberId::from(&vk(seed));
    OutboundDmStore {
        entries: vec![river_core::chat_delegate::OutboundDmEntry {
            room_owner_vk: vk(OWNER).to_bytes(),
            sender: id,
            recipient: id,
            purge_token: river_core::room_state::direct_messages::PurgeToken([seed; 16]),
            timestamp: 1,
            plaintext: text.to_owned(),
        }],
        hidden_threads: vec![],
    }
}

/// A scripted environment for one switch. `fails` names the step that fails.
struct FakeSwitch {
    room: RefCell<RoomData>,
    dms: RefCell<OutboundDmStore>,
    store: RefCell<HashMap<Vec<u8>, Vec<u8>>>,
    fails: &'static str,
    /// Another identity takes the room just before the switch.
    raced_by: Option<u8>,
    log: RefCell<Vec<&'static str>>,
}

impl FakeSwitch {
    fn new(seed: u8, text: &str) -> Self {
        FakeSwitch {
            room: RefCell::new(room_as(seed)),
            dms: RefCell::new(sent(text, seed)),
            store: RefCell::default(),
            fails: "",
            raced_by: None,
            log: RefCell::default(),
        }
    }
    fn step(&self, name: &'static str) -> Result<(), String> {
        self.log.borrow_mut().push(name);
        if self.fails == name {
            return Err(format!("{name} failed"));
        }
        Ok(())
    }
    fn identity(&self) -> VerifyingKey {
        self.room.borrow().self_verifying_key().unwrap()
    }
    /// The identity stored under its kept key, read as a later load would.
    fn kept(&self, seed: u8) -> Option<VerifyingKey> {
        let store = self.store.borrow();
        let bytes = store.get(&kept_identity_key(&vk(OWNER), &vk(seed)))?;
        match ciborium::from_reader::<RoomSlot, _>(&bytes[..]).unwrap() {
            RoomSlot::Present(room) => room.signing_key().map(|k| k.verifying_key()),
            _ => None,
        }
    }
}

impl SwitchIo for FakeSwitch {
    async fn current(&self) -> Option<RoomData> {
        Some(self.room.borrow().clone())
    }
    async fn sent_dms(&self) -> Result<OutboundDmStore, String> {
        self.step("read dms")?;
        Ok(self.dms.borrow().clone())
    }
    async fn get(&self, key: Vec<u8>) -> Result<Option<Vec<u8>>, String> {
        self.step("get")?;
        Ok(self.store.borrow().get(&key).cloned())
    }
    async fn put(&self, key: Vec<u8>, value: Vec<u8>) -> Result<(), String> {
        self.step(if key.starts_with(KEPT_DMS_PREFIX) {
            "keep dms"
        } else {
            "keep identity"
        })?;
        self.store.borrow_mut().insert(key, value);
        Ok(())
    }
    async fn edit(
        &self,
        key: Vec<u8>,
        mut edit: impl FnMut(Option<&[u8]>) -> Result<Option<Vec<u8>>, String>,
    ) -> Result<(), String> {
        self.step("edit")?;
        let mut store = self.store.borrow_mut();
        if let Some(new) = edit(store.get(&key).map(|v| &v[..]))? {
            store.insert(key, new);
        }
        Ok(())
    }
    async fn adopt(&self, replaced: VerifyingKey, old: RoomData) -> Result<(), String> {
        if let Some(seed) = self.raced_by {
            *self.room.borrow_mut() = room_as(seed);
        }
        self.step("adopt")?;
        if self.identity() != replaced {
            return Err("changed meanwhile".into());
        }
        *self.room.borrow_mut() = old;
        // As the live one: a changed identity drops the room's sent messages.
        *self.dms.borrow_mut() = OutboundDmStore::default();
        Ok(())
    }
    async fn restore_dms(&self, sent: OutboundDmStore) -> Result<(), String> {
        self.step("restore dms")?;
        self.dms.borrow_mut().entries.extend(sent.entries);
        Ok(())
    }
    async fn save_rooms(&self) -> Result<(), String> {
        self.step("save rooms")
    }
}

/// The replaced identity and its messages are durable before the switch, and
/// switching back brings both back.
#[test]
fn a_switch_and_back_loses_no_identity_and_no_sent_message() {
    let io = FakeSwitch::new(1, "from new");
    let replaced = block_on(switch_with(&io, vk(OWNER), room_as(2)))
        .unwrap()
        .unwrap();
    assert_eq!(replaced.self_verifying_key(), Some(vk(1)));
    assert_eq!(
        *io.log.borrow(),
        [
            "read dms",
            "get",
            "get",
            "keep dms",
            "keep identity",
            "adopt",
            "restore dms",
            "save rooms"
        ]
    );
    assert_eq!((io.identity(), io.kept(1)), (vk(2), Some(vk(1))));
    assert!(io.dms.borrow().entries.is_empty());

    *io.dms.borrow_mut() = sent("from old", 2);
    block_on(switch_with(&io, vk(OWNER), replaced)).unwrap();
    assert_eq!((io.identity(), io.kept(2)), (vk(1), Some(vk(2))));
    assert_eq!(*io.dms.borrow(), sent("from new", 1));

    block_on(switch_with(&io, vk(OWNER), room_as(2))).unwrap();
    assert_eq!(*io.dms.borrow(), sent("from old", 2));
}

#[test]
fn a_switch_whose_backup_fails_changes_nothing() {
    for fails in ["read dms", "get", "keep dms", "keep identity"] {
        let io = FakeSwitch {
            fails,
            ..FakeSwitch::new(1, "from new")
        };
        assert!(block_on(switch_with(&io, vk(OWNER), room_as(2))).is_err());
        assert_eq!(io.log.borrow().last(), Some(&fails));
        assert_eq!(io.identity(), vk(1), "{fails}");
        assert_eq!(*io.dms.borrow(), sent("from new", 1), "{fails}");
    }
}

#[test]
fn a_switch_is_refused_when_the_identity_changed_meanwhile() {
    let io = FakeSwitch {
        raced_by: Some(3),
        ..FakeSwitch::new(1, "from new")
    };
    assert!(block_on(switch_with(&io, vk(OWNER), room_as(2))).is_err());
    assert_eq!(io.identity(), vk(3), "not overwritten: it is not backed up");
    assert_eq!(io.log.borrow().last(), Some(&"adopt"));
}

impl FakeSwitch {
    /// The next step named `fails` fails; the log starts over.
    fn failing(self, fails: &'static str) -> Self {
        self.log.borrow_mut().clear();
        FakeSwitch { fails, ..self }
    }
    fn switch(&self, seed: u8) -> Result<(), String> {
        block_on(switch_with(self, vk(OWNER), room_as(seed))).map(|_| ())
    }
    /// The texts under `seed`'s kept key.
    fn kept_texts(&self, seed: u8) -> Vec<String> {
        let store = block_on(kept_dms(self, &vk(OWNER), &vk(seed))).unwrap();
        store.entries.into_iter().map(|e| e.plaintext).collect()
    }
    fn texts(&self) -> Vec<String> {
        let dms = self.dms.borrow();
        dms.entries.iter().map(|e| e.plaintext.clone()).collect()
    }
}

/// The kept copy is the only readable one until it is shown and stored again,
/// so no later switch may replace it with less.
#[test]
fn sent_messages_survive_a_switch_back_that_could_not_restore_them() {
    let io = FakeSwitch::new(1, "from new");
    io.switch(2).unwrap();
    let io = io.failing("restore dms");
    io.switch(1).unwrap();
    assert!(io.texts().is_empty(), "the user reloads now");
    let io = io.failing("");
    io.switch(2).unwrap();
    assert_eq!(io.kept_texts(1), ["from new"]);
    io.switch(1).unwrap();
    assert_eq!(io.texts(), ["from new"]);
    assert_eq!(io.kept_texts(1), ["from new"]);
}

/// The switch was not saved, the messages were set aside, and the user reloads
/// as the identity they had.
#[test]
fn messages_kept_under_the_identity_in_use_are_shown_again() {
    let io = FakeSwitch::new(1, "from new").failing("save rooms");
    assert!(io.switch(2).is_err());
    *io.room.borrow_mut() = room_as(1);
    let io = io.failing("");
    block_on(restore_stranded(&io, vk(OWNER), &[]));
    assert_eq!(io.texts(), ["from new"]);
    // The next load finds nothing missing, and stores nothing.
    let io = io.failing("");
    block_on(restore_stranded(&io, vk(OWNER), &[]));
    assert_eq!(*io.log.borrow(), ["get", "read dms"]);
}

impl FakeSwitch {
    /// `seed`, the recipient of `sent(_, seed)`, purges that message.
    fn purge(&self, seed: u8) {
        let envelope = river_core::room_state::direct_messages::advance_recipient_purges(
            &ed25519_dalek::SigningKey::from_bytes(&[seed; 32]),
            &vk(OWNER),
            None,
            [river_core::room_state::direct_messages::PurgeToken(
                [seed; 16],
            )],
        )
        .unwrap();
        let mut room = self.room.borrow_mut();
        room.room_state.direct_messages.purges.push(envelope);
    }
    /// Keep `sent(text, seed)` of each, all under identity `under`.
    fn keep(&self, under: u8, texts: &[(&str, u8)]) {
        let mut all = OutboundDmStore::default();
        for (text, seed) in texts {
            all.entries.extend(sent(text, *seed).entries);
        }
        let key = kept_dms_key(&vk(OWNER), &vk(under));
        self.store.borrow_mut().insert(key, cbor(&all).unwrap());
    }
}

/// A message its recipient purged left the live store, so it looks stranded. It
/// must not be shown again, nor stay in the kept copy. The others must.
#[test]
fn a_purged_message_is_not_restored_and_leaves_the_kept_copy() {
    let io = FakeSwitch::new(1, "live");
    io.keep(1, &[("purged", 7), ("stranded", 8)]);
    io.purge(7);
    block_on(restore_stranded(&io, vk(OWNER), &[vk(1)]));
    assert_eq!(io.texts(), ["live", "stranded"]);
    assert_eq!(io.kept_texts(1), ["stranded"]);
    // The next load has nothing left to do.
    let io = io.failing("");
    block_on(restore_stranded(&io, vk(OWNER), &[vk(1)]));
    assert_eq!(*io.log.borrow(), ["get", "read dms"]);
}

/// The key stays when no message is left: a missing one would be filled again
/// from an older generation.
#[test]
fn a_kept_copy_with_only_purged_messages_is_emptied_not_deleted() {
    let io = FakeSwitch::new(1, "live");
    io.keep(1, &[("purged", 7)]);
    io.purge(7);
    block_on(restore_stranded(&io, vk(OWNER), &[vk(1)]));
    assert_eq!(io.texts(), ["live"]);
    let key = kept_dms_key(&vk(OWNER), &vk(1));
    assert!(io.store.borrow().contains_key(&key));
    assert!(io.kept_texts(1).is_empty());
}

/// Messages kept under an identity not in use are not shown, but a purged one
/// must not wait for a switch back to be forgotten.
#[test]
fn a_purged_message_leaves_the_copies_of_other_identities() {
    let io = FakeSwitch::new(1, "live");
    io.keep(2, &[("purged", 7), ("other identity's", 8)]);
    io.purge(7);
    block_on(restore_stranded(&io, vk(OWNER), &[vk(2)]));
    assert_eq!(io.texts(), ["live"]);
    assert_eq!(io.kept_texts(2), ["other identity's"]);
}

/// A purged message is hidden even when the kept copy cannot be rewritten, and
/// the copy is then untouched.
#[test]
fn a_failed_rewrite_of_the_kept_copy_still_hides_the_purged_message() {
    let io = FakeSwitch::new(1, "live").failing("edit");
    io.keep(1, &[("purged", 7), ("stranded", 8)]);
    io.purge(7);
    block_on(restore_stranded(&io, vk(OWNER), &[vk(1)]));
    assert_eq!(io.texts(), ["live", "stranded"]);
    assert_eq!(io.kept_texts(1), ["purged", "stranded"]);
}

/// A switch neither shows a purged message again nor sets one aside.
#[test]
fn a_switch_carries_no_purged_message() {
    let io = FakeSwitch::new(1, "from new");
    io.keep(1, &[("purged", 7), ("still kept", 9)]);
    io.keep(2, &[("purged", 7), ("from old", 8)]);
    io.purge(7);
    io.switch(2).unwrap();
    assert_eq!(io.texts(), ["from old"]);
    assert_eq!(io.kept_texts(1), ["from new", "still kept"]);
}

/// The offer can still show after the user imported that identity by hand, or
/// after a switch that was not saved: pressing it must not drop messages.
#[test]
fn switching_to_the_identity_in_use_only_saves() {
    let io = FakeSwitch::new(1, "from new");
    assert!(block_on(switch_with(&io, vk(OWNER), room_as(1)))
        .unwrap()
        .is_none());
    assert_eq!(*io.log.borrow(), ["save rooms"]);
    assert_eq!(io.texts(), ["from new"]);
}

/// A switch that could not be stored must not look finished.
#[test]
fn a_switch_that_was_not_saved_says_so() {
    let io = FakeSwitch {
        fails: "save rooms",
        ..FakeSwitch::new(1, "from new")
    };
    let error = block_on(switch_with(&io, vk(OWNER), room_as(2))).err();
    assert!(error.is_some_and(|e| e.contains("could not store")));
    assert_eq!(io.kept(1), Some(vk(1)));
}

// ---------------------------------------------------------------------------
// The hooks
// ---------------------------------------------------------------------------

/// The calls that make all of the above run live in code that needs a browser
/// and a node. Without any one of them the suite would pass and a returning
/// user would see "No rooms yet" again (or a new user the old flood).
#[test]
fn the_hooks_are_in_place() {
    fn body<'a>(src: &'a str, start: &str, end: &str) -> &'a str {
        let from = src.find(start).unwrap_or_else(|| panic!("no {start}"));
        let len = src[from..].find(end).unwrap_or(src.len() - from);
        &src[from..from + len]
    }
    let own = include_str!("archived_recovery.rs");
    let journal = include_str!("migration_journal.rs");
    let handler = include_str!("response_handler.rs");
    let walk = include_str!("delegate_migration.rs");
    let sweep = include_str!("../chat_delegate.rs");
    let marker = include_str!("../legacy_sweep_marker.rs");
    let members = include_str!("../../members.rs");
    let start = body(journal, "pub(crate) fn start_journal_load() {", "\n}\n");
    assert!(
        start.find("archived_recovery::on_load_begun()").unwrap()
            < start.find("LOAD_ARMED").unwrap(),
        "a run that failed must be tried again on a reconnect"
    );
    // `defer` runs at once in a native test but later in a browser, so only the
    // source shows this order.
    let switch = body(own, "async fn switch_live(", "\n}\n");
    assert_eq!(switch.matches("close_offer_after_switch(").count(), 2);
    assert!(
        !switch.contains("read_active_again()"),
        "it lets go of `carried_now` before the deferred decision looks at it"
    );
    for (what, src, needle) in [
        ("asked", own, "archive_boundary(), &active_generations()"),
        ("settled", own, "chat_delegate::room_set_complete("),
        ("offers", own, ".filter(|d| worth_offering("),
        (
            "reload",
            body(own, "async fn run() {", "\n}\n"),
            "read_active_again();",
        ),
        (
            "sweep",
            body(own, "fn read_active_again() {", "\n}\n"),
            "s.sweep_wanted = true",
        ),
        (
            "carried generations",
            body(
                own,
                "fn read_active_again() {",
                "
}
",
            ),
            "s.carried_now.clear();",
        ),
        (
            "held back",
            body(
                own,
                "pub(crate) async fn carry_record(",
                "
}
",
            ),
            "s.carried_now.extend(new)",
        ),
        (
            "older data",
            body(own, "async fn run() {", "\n}\n"),
            "look_result(outcome, with_state(|s| holds_older_data(s)))",
        ),
        (
            "unread offers",
            body(own, "fn refresh_after_decision() {", "\n}\n"),
            "review_after(r.review, undecided, unread)",
        ),
        (
            "decided before the read",
            body(own, "fn close_offer_after_switch(", "\n}\n"),
            "defer(move || { refresh_after_decision(); if read_again { read_active_again(); } });",
        ),
        (
            "kept decision",
            body(
                own,
                "fn set_record(",
                "
}
",
            ),
            "s.record = new;",
        ),
        (
            "rearm",
            body(own, "fn read_active_again() {", "\n}\n"),
            "rearm_for_new_lineage(); chat_delegate::retry_rooms_load();",
        ),
        ("lineage", journal, "archived_recovery::asked_lineage()"),
        (
            "begin",
            journal,
            "if let Err(e) = super::archived_recovery::ensure_loaded().await {",
        ),
        (
            "generations",
            sweep,
            "archived_recovery::asked_generations()",
        ),
        (
            "unread record",
            sweep,
            "if record_read.is_err() { mark_fetch_failure_if_current(",
        ),
        ("unread marker", sweep, "&& record_read.is_ok()"),
        ("marker", marker, "asked_pairs()"),
        (
            "refused switch",
            members,
            "if !may_refuse { crate::components::app::chat_delegate::mark_identity_source",
        ),
        (
            "joined meanwhile",
            own,
            "rooms_empty || wanted_with_rooms()",
        ),
        ("stranded messages", own, "restore_stranded_dms().await;"),
        (
            "late answers",
            handler,
            "archived_recovery::is_unasked_archived(",
        ),
        ("button", handler, "archived_recovery::take_sweep_wanted()"),
        ("desktop", handler, "archived_recovery::note_listed("),
        (
            "swept offers",
            handler,
            "defer(super::archived_recovery::refresh_offers)",
        ),
        ("walked offers", walk, "archived_recovery::refresh_offers()"),
        (
            "carried record",
            walk,
            "super::archived_recovery::carry_record(from, record).await",
        ),
    ] {
        let squeeze = |s: &str| s.split_whitespace().collect::<String>().replace(",)", ")");
        assert!(
            squeeze(src).contains(&squeeze(needle)),
            "{what}: `{needle}` is gone"
        );
    }
}
