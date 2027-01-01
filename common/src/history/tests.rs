use super::*;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

fn run<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

/// Run two clients against one store, switching at every request.
fn run_both(a: impl Future<Output = ()>, b: impl Future<Output = ()>, mut pattern: u64) {
    let (mut a, mut b) = (pin!(a), pin!(b));
    let mut cx = Context::from_waker(Waker::noop());
    let (mut a_done, mut b_done) = (false, false);
    while !(a_done && b_done) {
        // xorshift: a different interleaving per seed.
        pattern ^= pattern << 13;
        pattern ^= pattern >> 7;
        pattern ^= pattern << 17;
        if (pattern & 1 == 0 && !a_done) || b_done {
            a_done = a.as_mut().poll(&mut cx).is_ready();
        } else {
            b_done = b.as_mut().poll(&mut cx).is_ready();
        }
    }
}

async fn switch() {
    let mut first = true;
    std::future::poll_fn(|_| {
        if std::mem::take(&mut first) {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await
}

/// Stored values and their generations, by key.
type Values = BTreeMap<Vec<u8>, (Vec<u8>, u64)>;

/// The chat delegate's key-value store, with a quota. Like a node, it refuses
/// a write only when that grows what is stored past the quota. Like the
/// delegate, it adds a key by writing the value and then its list of keys, and
/// answers nothing more if that list does not fit.
struct Node {
    values: RefCell<Values>,
    quota: Cell<usize>,
    reads: Cell<usize>,
    writes: Cell<usize>,
    /// Lose the connection after this many more requests.
    fail_after: Cell<Option<usize>>,
    /// What the delegate itself writes to note a deletion.
    delete_needs: Cell<usize>,
    jammed: Cell<bool>,
    /// Writes of the trial value fail, as over a damaged one.
    no_trial: Cell<bool>,
}

/// What a stored value takes besides its bytes, and what the list of keys does.
const VALUE_COST: usize = 41;

impl Node {
    fn new() -> Node {
        Node {
            values: RefCell::default(),
            quota: Cell::new(usize::MAX),
            reads: Cell::new(0),
            writes: Cell::new(0),
            fail_after: Cell::new(None),
            delete_needs: Cell::new(0),
            jammed: Cell::new(false),
            no_trial: Cell::new(false),
        }
    }

    fn used(&self) -> usize {
        let values = self.values.borrow();
        let cost = |(k, (v, _)): (&Vec<u8>, &(Vec<u8>, u64))| v.len() + VALUE_COST + k.len() + 4;
        values.iter().map(cost).sum()
    }

    fn history(&self) -> usize {
        let values = self.values.borrow();
        let of = |(k, _): &(&Vec<u8>, &(Vec<u8>, u64))| is_history_key(k);
        values.iter().filter(of).map(|(_, (v, _))| v.len()).sum()
    }

    fn count(&self, prefix: &str) -> usize {
        let values = self.values.borrow();
        values
            .keys()
            .filter(|k| k.starts_with(prefix.as_bytes()))
            .count()
    }

    fn holds(&self, text: &str) -> bool {
        let values = self.values.borrow();
        let found = values
            .values()
            .any(|(v, _)| v.windows(text.len()).any(|w| w == text.as_bytes()));
        found
    }

    async fn request(&self) -> Result<(), String> {
        switch().await;
        if self.jammed.get() {
            return Err("Failed to store key index".into());
        }
        match self.fail_after.get() {
            Some(0) => Err("connection lost".into()),
            Some(n) => {
                self.fail_after.set(Some(n - 1));
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// A write by River that is not history.
    fn put(&self, key: &str, len: usize) -> bool {
        let old = self.values.borrow().get(key.as_bytes()).map(|v| v.0.len());
        let new_key = if old.is_none() {
            VALUE_COST + key.len() + 4
        } else {
            0
        };
        let old = old.unwrap_or(0);
        if len + new_key > old && self.used() - old + len + new_key > self.quota.get() {
            return false;
        }
        let mut values = self.values.borrow_mut();
        values.insert(key.as_bytes().to_vec(), (vec![1; len], 1));
        true
    }
}

impl Store for Node {
    async fn get(&self, key: &[u8]) -> Result<(Option<Vec<u8>>, u64), String> {
        self.request().await?;
        self.reads.set(self.reads.get() + 1);
        Ok(match self.values.borrow().get(key) {
            Some((value, generation)) => (Some(value.clone()), *generation),
            None => (None, 0),
        })
    }

    async fn cas(
        &self,
        key: &[u8],
        value: Vec<u8>,
        expected: u64,
    ) -> Result<CasStoreResult, String> {
        if self.no_trial.get() && key == TRIAL_KEY {
            return Ok(CasStoreResult::Failed("damaged".into()));
        }
        self.request().await?;
        let (old, generation) = match self.values.borrow().get(key) {
            Some((value, generation)) => (Some(value.clone()), *generation),
            None => (None, 0),
        };
        if generation != expected {
            return Ok(CasStoreResult::Conflict {
                current_generation: generation,
                current_value: old,
            });
        }
        let new_key = old.is_none();
        let old = old.map_or(0, |v| v.len());
        let after = self.used() - old + value.len() + if new_key { VALUE_COST } else { 0 };
        if (new_key || value.len() > old) && after > self.quota.get() {
            return Ok(CasStoreResult::Failed("quota".into()));
        }
        if new_key && after + key.len() + 4 > self.quota.get() {
            self.jammed.set(true);
            return Ok(CasStoreResult::Failed("key index".into()));
        }
        self.writes.set(self.writes.get() + 1);
        self.values
            .borrow_mut()
            .insert(key.to_vec(), (value, generation + 1));
        Ok(CasStoreResult::Stored {
            generation: generation + 1,
        })
    }

    async fn delete(&self, key: &[u8]) -> Result<(), String> {
        self.request().await?;
        if self.used() + self.delete_needs.get() > self.quota.get() {
            return Err("quota".into());
        }
        self.values.borrow_mut().remove(key);
        Ok(())
    }
}

const SMALL: Limits = Limits {
    cap: 200_000,
    chunk: 4_000,
    spare: 8_000,
};
const ROOM: &[u8] = b"room";

fn message(n: i64) -> Record {
    Record {
        id: format!("m{n}").into_bytes(),
        author: format!("author{}", n % 3).into_bytes(),
        nickname: format!("Nick{}", n % 3),
        inviters: Vec::new(),
        time: n * 1000,
        text: format!("message number {n:05} {}", "x".repeat(60)),
        reply_to: (n % 5 == 0).then(|| format!("m{}", n - 1).into_bytes()),
        edited: None,
        deleted: false,
    }
}

fn act(id: &str, target: i64, time: i64, kind: ActionKind) -> Action {
    let target = message(target);
    Action {
        id: id.as_bytes().to_vec(),
        author: target.author,
        target: target.id,
        time,
        kind,
    }
}

/// A ban on `member` by the owner (`by` empty) or for these members.
fn ban(member: &str, by: &[&str]) -> Ban {
    Ban {
        member: member.into(),
        by: by.iter().map(|id| id.as_bytes().to_vec()).collect(),
    }
}

/// The room while it holds messages `from..to`.
fn window(from: i64, to: i64) -> Observed {
    Observed {
        room: ROOM.to_vec(),
        messages: (from..to).map(message).collect(),
        ..Observed::default()
    }
}

/// A client that saw the room move on, 20 messages at a time.
fn watch(store: &Node, archive: &mut Archive, to: i64) {
    for end in (20..=to).step_by(20) {
        run(archive.save(store, &window((end - 50).max(0), end), end)).unwrap();
    }
}

fn all_of(store: &Node, room: &[u8]) -> Vec<Record> {
    let mut reader = Reader::new(room);
    let mut out = Vec::new();
    while !reader.done() {
        out.extend(run(reader.older(store, 37)).unwrap());
    }
    out
}

fn numbers(records: &[Record]) -> Vec<i64> {
    records.iter().map(|m| m.time / 1000).collect()
}

#[test]
fn messages_the_room_dropped_are_still_read_back_in_order() {
    let store = Node::new();
    watch(&store, &mut Archive::new(SMALL), 400);
    assert!(store.count("history:chunk:") > 5, "chunks were sealed");
    let read = all_of(&store, ROOM);
    assert_eq!(numbers(&read), (0..400).rev().collect::<Vec<_>>());
    let mut expected = message(395);
    expected.reply_to = Some(b"m394".to_vec());
    assert_eq!(read[4], expected);
}

#[test]
fn scrolling_back_loads_only_the_chunks_it_needs() {
    let store = Node::new();
    watch(&store, &mut Archive::new(SMALL), 400);
    store.reads.set(0);
    let mut reader = Reader::new(ROOM);
    let page = run(reader.older(&store, 40)).unwrap();
    assert_eq!(numbers(&page), (360..400).rev().collect::<Vec<_>>());
    assert!(store.reads.get() <= 6, "{} reads", store.reads.get());
    assert!(!reader.done());
}

#[test]
fn a_room_update_with_nothing_new_makes_no_request() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    let mut seen = window(0, 30);
    seen.actions
        .push(act("e", 3, 40_000, ActionKind::Edit("edited".into())));
    seen.banned.push(ban("someone", &[]));
    run(archive.save(&store, &seen, 1)).unwrap();
    store.reads.set(0);
    run(archive.save(&store, &seen, 2)).unwrap();
    assert_eq!(store.reads.get(), 0);
    // A new session saves nothing twice.
    let writes = store.writes.get();
    run(Archive::new(SMALL).save(&store, &seen, 3)).unwrap();
    assert_eq!(store.writes.get(), writes);
    assert_eq!(all_of(&store, ROOM).len(), 30);
}

#[test]
fn a_new_session_does_not_save_sealed_messages_again() {
    let store = Node::new();
    watch(&store, &mut Archive::new(SMALL), 200);
    run(Archive::new(SMALL).save(&store, &window(120, 200), 999)).unwrap();
    let values = store.values.borrow();
    let stored: usize = values
        .iter()
        .filter(|(k, _)| *k != INDEX_KEY && *k != TRIAL_KEY)
        .map(|(_, (v, _))| decode::<Block>(Some(v)).unwrap().unwrap().records.len())
        .sum();
    assert_eq!(stored, 200);
}

#[test]
fn edits_and_deletions_reach_the_tail_and_sealed_chunks() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    watch(&store, &mut archive, 200);
    // 5 and 6 left the room long ago; 170 and 171 are still in it.
    let mut seen = window(150, 201);
    seen.actions = vec![
        act("a", 5, 300_000, ActionKind::Edit("new five".into())),
        act("b", 6, 300_001, ActionKind::Delete),
        act("c", 170, 300_002, ActionKind::Edit("new 170".into())),
        act("d", 171, 300_003, ActionKind::Delete),
        act("e", 200, 300_004, ActionKind::Delete),
    ];
    run(archive.save(&store, &seen, 300)).unwrap();
    let read = all_of(&store, ROOM);
    let text = |n: i64| {
        read.iter()
            .find(|m| m.time == n * 1000)
            .map(|m| m.text.as_str())
    };
    assert_eq!(text(5), Some("new five"));
    assert_eq!(text(170), Some("new 170"));
    for gone in [6, 171, 200] {
        assert_eq!(text(gone), None);
        assert!(
            !store.holds(&format!("number {gone:05}")),
            "{gone} is still stored"
        );
    }
    assert_eq!(read.len(), 198);
}

#[test]
fn only_the_author_can_edit_or_delete() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    watch(&store, &mut archive, 200);
    let mut seen = window(150, 200);
    for (id, target) in [("a", 5), ("b", 190)] {
        let mut forged = act(id, target, 300_000, ActionKind::Delete);
        forged.author = b"mallory".to_vec();
        seen.actions.push(forged);
    }
    run(archive.save(&store, &seen, 300)).unwrap();
    assert_eq!(all_of(&store, ROOM).len(), 200);
}

#[test]
fn an_older_edit_does_not_undo_a_later_one_and_a_deletion_is_final() {
    let mut m = message(1);
    assert!(m.apply(&act("b", 1, 20, ActionKind::Edit("second".into()))));
    assert!(!m.apply(&act("a", 1, 10, ActionKind::Edit("first".into()))));
    assert_eq!(m.text, "second");
    assert!(m.apply(&act("c", 1, 30, ActionKind::Delete)));
    assert!(!m.apply(&act("d", 1, 40, ActionKind::Edit("back".into()))));
    assert!(!m.merge(&message(1)));
    assert!(m.deleted && m.text.is_empty());
}

#[test]
fn an_action_on_an_unknown_message_searches_the_history_once() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    watch(&store, &mut archive, 400);
    let mut seen = window(350, 400);
    seen.actions = vec![act("a", 9_999, 1, ActionKind::Delete)];
    store.reads.set(0);
    run(archive.save(&store, &seen, 500)).unwrap();
    assert!(store.reads.get() > 10, "every chunk was searched");
    store.reads.set(0);
    run(Archive::new(SMALL).save(&store, &seen, 501)).unwrap();
    assert!(store.reads.get() < 10, "{} reads", store.reads.get());
}

#[test]
fn two_clients_writing_at_once_lose_and_repeat_nothing() {
    for seed in 1..200u64 {
        let store = Node::new();
        let client = |offset: i64| {
            let store = &store;
            async move {
                let mut archive = Archive::new(SMALL);
                for end in (20..=160).step_by(20) {
                    let mut seen = window((end - 60).max(0), end + offset);
                    // Message 30 is edited at 60 and deleted at 80.
                    if end >= 60 {
                        seen.actions
                            .push(act("e", 30, 60_500, ActionKind::Edit("edited".into())));
                    }
                    if end >= 80 {
                        seen.actions.push(act("d", 30, 80_500, ActionKind::Delete));
                    }
                    while let Err(e) = archive.save(store, &seen, end).await {
                        assert!(matches!(e, Error::Unavailable(_)), "{e}");
                    }
                }
            }
        };
        run_both(
            client(0),
            client(7),
            seed.wrapping_mul(0x9e37_79b9_7f4a_7c15),
        );
        let read = all_of(&store, ROOM);
        let expected: Vec<i64> = (0..167).rev().filter(|n| *n != 30).collect();
        assert_eq!(numbers(&read), expected, "seed {seed}");
        assert!(
            !store.holds("number 00030"),
            "seed {seed}: deleted text is stored"
        );
        assert!(
            !store.holds("edited"),
            "seed {seed}: deleted text is stored"
        );
    }
}

#[test]
fn a_connection_lost_at_any_request_loses_nothing() {
    for fail_after in 0..120 {
        let store = Node::new();
        watch(&store, &mut Archive::new(SMALL), 40);
        store.fail_after.set(Some(fail_after));
        let mut seen = window(20, 140);
        seen.actions.push(act("d", 10, 1, ActionKind::Delete));
        let mut archive = Archive::new(SMALL);
        let first = run(archive.save(&store, &seen, 1));
        store.fail_after.set(None);
        // The same client tries again, or the app was restarted.
        if fail_after % 2 == 0 {
            archive = Archive::new(SMALL);
        }
        run(archive.save(&store, &seen, 2)).unwrap();
        let expected: Vec<i64> = (0..140).rev().filter(|n| *n != 10).collect();
        assert_eq!(
            numbers(&all_of(&store, ROOM)),
            expected,
            "{fail_after} {first:?}"
        );
        assert!(!store.holds("number 00010"));
    }
}

#[test]
fn the_oldest_messages_go_first_at_the_cap() {
    let store = Node::new();
    let limits = Limits {
        cap: 20_000,
        ..SMALL
    };
    watch(&store, &mut Archive::new(limits), 1000);
    assert!(store.history() < 24_000, "{}", store.history());
    let read = numbers(&all_of(&store, ROOM));
    assert!(read.len() > 80, "{}", read.len());
    let oldest = 1000 - read.len() as i64;
    assert_eq!(read, (oldest..1000).rev().collect::<Vec<_>>());
    let values = store.values.borrow();
    let index = decode_index(Some(&values[INDEX_KEY].0)).unwrap();
    assert!(index.trash.is_empty());
    assert_eq!(
        index.rooms[0].chunks.len() + 3,
        values.len(),
        "nothing unlisted"
    );
}

/// A store that River's other data leaves `free` bytes in.
fn store_with(free: usize) -> Node {
    let store = Node::new();
    assert!(store.put("room:old", 50_000));
    store.quota.set(store.used() + free);
    store
}

/// The delegate answers nothing once its list of keys does not fit. The history
/// must never bring that about, and leaves space for what River stores next.
#[test]
fn history_never_fills_the_store() {
    let mut saved = 0;
    for free in (0..40_000).step_by(311) {
        let store = store_with(free);
        let mut archive = Archive::new(SMALL);
        for room in 0..3u8 {
            for end in (20..=160).step_by(20) {
                let mut seen = window((end - 50).max(0), end);
                seen.room = vec![room];
                let result = run(archive.save(&store, &seen, end));
                assert!(!store.jammed.get(), "{free}");
                assert!(matches!(result, Ok(()) | Err(Error::Refused(_))));
            }
        }
        if store.history() > 10 {
            saved += 1;
            let left = store.quota.get() - store.used();
            assert!(left >= SMALL.spare as usize, "{free}: {left} left");
        }
    }
    assert!(saved > 80, "{saved}");
}

/// A full store keeps the newest messages that fit, and never stops for good.
#[test]
fn history_rolls_on_in_a_nearly_full_store() {
    let store = store_with(40_000);
    let mut archive = Archive::new(SMALL);
    for end in (20..=2_000).step_by(20) {
        run(archive.save(&store, &window((end - 50).max(0), end), end * 60_000)).unwrap();
    }
    let read = numbers(&all_of(&store, ROOM));
    assert!(read.len() > 30, "{}", read.len());
    let oldest = 2_000 - read.len() as i64;
    assert_eq!(read, (oldest..2_000).rev().collect::<Vec<_>>());
}

#[test]
fn without_space_deletions_still_apply_and_saving_resumes_later() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    run(archive.save(&store, &window(0, 20), 0)).unwrap();
    // Something else takes all the space, more than the history can give up.
    assert!(store.put("room:big", 60_000));
    store.quota.set(store.used());
    let mut seen = window(0, 40);
    seen.actions = vec![
        act("a", 19, 50_000, ActionKind::Delete),
        act("b", 18, 50_001, ActionKind::Edit("y".into())),
    ];
    for mut archive in [archive, Archive::new(SMALL)] {
        let result = run(archive.save(&store, &seen, 1));
        assert!(matches!(result, Err(Error::Refused(_))));
        assert!(!store.holds("number 00019") && !store.holds("number 00018"));
        // Paused: new messages cost nothing, and a later deletion still applies.
        let (reads, writes) = (store.reads.get(), store.writes.get());
        assert!(run(archive.save(&store, &seen, 2)).is_err());
        assert_eq!((store.reads.get(), store.writes.get()), (reads, writes));
    }
    store.quota.set(usize::MAX);
    run(archive_after(&store, &seen)).unwrap();
    assert!(all_of(&store, ROOM).len() >= 20);
}

/// Steady edits while there is no space do not keep saving off once there is.
#[test]
fn edits_do_not_make_a_pause_longer() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    run(archive.save(&store, &window(0, 20), 0)).unwrap();
    assert!(store.put("room:big", 60_000));
    store.quota.set(store.used());
    assert!(run(archive.save(&store, &window(0, 40), 1)).is_err());
    store.quota.set(usize::MAX);
    let minute = 60_000;
    for n in 1..=12 {
        let mut seen = window(0, 40);
        let id = format!("edit{n}");
        seen.actions = vec![act(&id, 39, 50_000 + n, ActionKind::Edit(id.clone()))];
        let result = run(archive.save(&store, &seen, n * minute));
        assert_eq!(result.is_ok(), n > 10, "minute {n}");
    }
    assert!(all_of(&store, ROOM).len() >= 20);
}

/// In a store with no space at all, history gives way to its own deletions.
#[test]
fn a_growing_edit_does_not_hold_up_a_deletion() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    watch(&store, &mut archive, 200);
    store.quota.set(store.used());
    for now in [300, 301] {
        let mut seen = window(150, 200 + (now - 300) * 20);
        seen.actions = vec![
            act(
                &format!("e{now}"),
                199,
                now,
                ActionKind::Edit("y".repeat(900)),
            ),
            act(
                &format!("d{now}"),
                198 - (now - 300),
                now,
                ActionKind::Delete,
            ),
        ];
        let _ = run(archive.save(&store, &seen, now));
        let gone = format!("number {:05}", 198 - (now - 300));
        assert!(!store.holds(&gone), "{gone}");
    }
}

/// Making space takes little more than is needed, and always the oldest.
#[test]
fn a_nearly_full_hosted_store_keeps_most_of_its_history() {
    for free in [360_000, 400_000, 500_000, 650_000, 700_000] {
        let store = store_with(free);
        let mut archive = Archive::new(Limits::HOSTED);
        let of = |n| {
            let mut m = message(n);
            m.text.push_str(&"y".repeat(150));
            m
        };
        let mut fewest = usize::MAX;
        for end in (20..=6_000).step_by(20) {
            let mut seen = window(0, 0);
            seen.messages = ((end - 100).max(0)..end).map(of).collect();
            run(archive.save(&store, &seen, end)).unwrap();
            if end % 100 == 0 {
                let read = numbers(&all_of(&store, ROOM));
                let oldest = end - read.len() as i64;
                assert_eq!(read, (oldest..end).rev().collect::<Vec<_>>(), "{free}");
                if end >= 4_000 {
                    fewest = fewest.min(store.history());
                }
            }
        }
        // Beside the spare, the trial's credit and a chunk or two.
        let most = (free - Limits::HOSTED.spare as usize).min(512 * 1024);
        assert!(fewest + 100_000 > most, "{free}: {fewest} of {most}");
    }
}

async fn archive_after(store: &Node, seen: &Observed) -> Result<(), Error> {
    let mut archive = Archive::new(SMALL);
    archive.save(store, seen, FULL_PAUSE_MS + 3).await
}

#[test]
fn history_gives_way_to_a_refused_room_key() {
    for (messages, delete_needs) in [(600, 0), (600, 80), (20, 0), (20, 80)] {
        // The client that wrote the history, and one that has not looked at it.
        for new_session in [false, true] {
            let store = Node::new();
            let mut archive = Archive::new(SMALL);
            watch(&store, &mut archive, messages);
            let sealed = store.count("history:chunk:") > 0;
            assert_eq!(sealed, messages > 20);
            store.quota.set(store.used() + 10);
            store.delete_needs.set(delete_needs);
            if new_session {
                archive = Archive::new(SMALL);
            }
            let len = if sealed { 5_000 } else { 1_000 };
            assert!(!store.put("room:new", len));
            assert!(run(archive.make_room(&store, len)).unwrap());
            assert!(store.put("room:new", len), "once is enough");
            assert!(!sealed || store.history() > 10_000, "no more than needed");
            // All it held, if that is what rooms need.
            let rest = store.quota.get() - len - 1_000;
            let mut tries = 0;
            while !store.put("room:big", rest) {
                assert!(run(archive.make_room(&store, 100_000)).unwrap());
                tries += 1;
                assert!(tries < 5, "{} left", store.history());
            }
        }
    }
}

#[test]
fn a_refusal_that_is_not_about_space_costs_no_history() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    watch(&store, &mut archive, 200);
    let before = store.history();
    assert!(run(archive.make_room(&store, 5_000)).unwrap(), "try again");
    assert_eq!(store.history(), before);
    assert!(!run(Archive::new(SMALL).make_room(&Node::new(), 5_000)).unwrap());
}

#[test]
fn a_flood_in_one_room_does_not_push_out_the_others() {
    let store = Node::new();
    let limits = Limits {
        cap: 60_000,
        ..SMALL
    };
    let mut archive = Archive::new(limits);
    watch(&store, &mut archive, 100);
    for end in (20..=4_000).step_by(20) {
        let mut flood = window(end - 20, end);
        flood.room = b"flooded".to_vec();
        run(archive.save(&store, &flood, end)).unwrap();
    }
    assert!(store.history() < 66_000, "{}", store.history());
    assert_eq!(all_of(&store, ROOM).len(), 100);
}

/// A client that takes the user's own node for a hosted one must not shrink what
/// the desktop app saved there.
#[test]
fn the_largest_cap_counts() {
    let store = Node::new();
    watch(&store, &mut Archive::new(SMALL), 600);
    let before = store.history();
    let small = Limits {
        cap: 20_000,
        ..SMALL
    };
    run(Archive::new(small).save(&store, &window(580, 640), 1)).unwrap();
    assert!(store.history() > before);
}

#[test]
fn a_client_told_of_more_bans_than_it_keeps_comes_to_rest() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    let mut seen = window(0, 10);
    seen.banned = (0..1_500).map(|n| ban(&n.to_string(), &["x"])).collect();
    seen.banned.push(ban("author1", &[]));
    run(archive.save(&store, &seen, 1)).unwrap();
    store.reads.set(0);
    run(archive.save(&store, &seen, 2)).unwrap();
    assert_eq!(store.reads.get(), 0);
    assert_eq!(all_of(&store, ROOM).len(), 7, "the owner's ban counts");
}

/// A ban removes everyone who came in through the banned member.
#[test]
fn a_ban_hides_those_invited_through_the_banned_member() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    let mut seen = window(0, 9);
    for m in seen.messages.iter_mut().filter(|m| m.author != b"author2") {
        m.inviters = vec![b"friend".to_vec(), b"root".to_vec()];
    }
    run(archive.save(&store, &seen, 1)).unwrap();
    // Banned while River was closed, and nothing is left in the room.
    let mut after = window(0, 0);
    after.banned = vec![ban("root", &[])];
    run(Archive::new(SMALL).save(&store, &after, 2)).unwrap();
    assert_eq!(numbers(&all_of(&store, ROOM)), [8, 5, 2]);

    // One of them is invited again by someone else, and writes.
    let mut back = window(9, 10);
    back.messages[0].inviters = vec![b"other".to_vec()];
    back.banned = after.banned;
    run(archive.save(&store, &back, 3)).unwrap();
    assert_eq!(
        numbers(&all_of(&store, ROOM)),
        [9, 8, 6, 5, 3, 2, 0],
        "author0 is back, author1 is not"
    );
}

/// Owner's bans past the limit: one the room has dropped makes way.
#[test]
fn a_new_ban_counts_when_the_list_is_full() {
    for by in [&[][..], &["root"]] {
        let store = Node::new();
        let mut archive = Archive::new(SMALL);
        let mut seen = window(0, 9);
        for m in &mut seen.messages {
            m.inviters = vec![b"root".to_vec()];
        }
        seen.banned = (0..1_000).map(|n| ban(&n.to_string(), by)).collect();
        run(archive.save(&store, &seen, 1)).unwrap();
        seen.banned = vec![ban("author1", by)];
        run(archive.save(&store, &seen, 2)).unwrap();
        assert_eq!(all_of(&store, ROOM).len(), 6, "{by:?}");
        // A member's ban takes no place from the owner's.
        seen.banned = (0..1_000).map(|n| ban(&format!("x{n}"), &["x"])).collect();
        run(archive.save(&store, &seen, 3)).unwrap();
        let left = if by.is_empty() { 6 } else { 9 };
        assert_eq!(all_of(&store, ROOM).len(), left, "{by:?}");
        store.reads.set(0);
        run(archive.save(&store, &seen, 4)).unwrap();
        assert_eq!(store.reads.get(), 0);
    }
}

#[test]
fn a_ban_counts_in_the_rooms_a_room_continues() {
    for (first, second) in [(&[][..], &["x"][..]), (&["x"], &[])] {
        let store = Node::new();
        let mut archive = Archive::new(SMALL);
        let mut old = window(0, 9);
        old.banned = vec![ban("author0", first)];
        let mut new = window(9, 18);
        new.room = b"new".to_vec();
        new.banned = vec![ban("author0", second)];
        run(archive.save(&store, &old, 1)).unwrap();
        run(archive.save(&store, &new, 2)).unwrap();
        run(archive.link(&store, b"new", ROOM)).unwrap();
        assert_eq!(all_of(&store, b"new").len(), 12);
    }
}

/// A trial that fails for another reason than space must not cost everything.
#[test]
fn a_trial_that_always_fails_does_not_empty_the_history() {
    for make_room in [false, true] {
        let store = Node::new();
        watch(&store, &mut Archive::new(SMALL), 1_200);
        let before = store.history();
        store.no_trial.set(true);
        let mut archive = Archive::new(SMALL);
        if make_room {
            run(archive.make_room(&store, 5_000)).unwrap();
        } else {
            assert!(run(archive.save(&store, &window(1_160, 1_240), 1)).is_err());
        }
        let left = store.history();
        assert!(
            left + 80_000 > before && left > 50_000,
            "{before} to {left}"
        );
    }
}

/// A ban by a member counts only for those who came in through that member, or
/// through one who made the issuer a deputy.
#[test]
fn a_ban_without_authority_hides_nobody() {
    for (by, left) in [
        (&["mallory"][..], 9),
        (&["friend"], 9),
        (&["author0"], 9),
        (&["mallory", "root"], 6),
        (&["root"], 6),
        (&[], 6),
    ] {
        for member in ["author0", "friend"] {
            let store = Node::new();
            let mut archive = Archive::new(SMALL);
            let mut seen = window(0, 9);
            for m in seen.messages.iter_mut().step_by(3) {
                m.inviters = vec![b"friend".to_vec(), b"root".to_vec()];
            }
            seen.banned = vec![ban(member, by)];
            run(archive.save(&store, &seen, 1)).unwrap();
            let left = if (member, by) == ("author0", &["friend"]) {
                6
            } else {
                left
            };
            assert_eq!(all_of(&store, ROOM).len(), left, "{member} by {by:?}");
            // Another ban on the same member takes nothing from the first.
            seen.banned = vec![ban(member, &["stranger"])];
            run(archive.save(&store, &seen, 2)).unwrap();
            assert_eq!(all_of(&store, ROOM).len(), left, "{member} by {by:?}");
        }
    }
}

#[test]
fn banned_authors_are_hidden_until_they_are_back() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    watch(&store, &mut archive, 90);
    let mut seen = window(40, 90);
    seen.banned = vec![ban("author1", &[])];
    run(archive.save(&store, &seen, 1)).unwrap();
    assert_eq!(all_of(&store, ROOM).len(), 60);
    // The room drops old bans: that alone brings nothing back.
    seen.banned.clear();
    run(archive.save(&store, &seen, 2)).unwrap();
    assert_eq!(all_of(&store, ROOM).len(), 60);
    seen.present = vec![b"author1".to_vec()];
    run(archive.save(&store, &seen, 3)).unwrap();
    assert_eq!(all_of(&store, ROOM).len(), 90);
}

#[test]
fn leaving_a_room_deletes_its_history_and_what_it_continued() {
    let store = Node::new();
    let mut archive = Archive::new(SMALL);
    watch(&store, &mut archive, 200);
    let mut next = window(200, 260);
    next.room = b"a much longer room id of the post-quantum kind".to_vec();
    run(archive.save(&store, &next, 1)).unwrap();
    let mut other = window(300, 320);
    other.room = b"other".to_vec();
    run(archive.save(&store, &other, 1)).unwrap();
    run(archive.link(&store, &next.room, ROOM)).unwrap();
    run(archive.link(&store, ROOM, &next.room)).unwrap();
    assert_eq!(
        numbers(&all_of(&store, &next.room)),
        (0..260).rev().collect::<Vec<_>>(),
        "one history across the move"
    );

    // The old room is gone from the room list, but its history lives on here.
    run(archive.forget(&store, ROOM)).unwrap();
    assert_eq!(all_of(&store, &next.room).len(), 260);

    store.fail_after.set(Some(5));
    assert!(run(archive.forget(&store, &next.room)).is_err());
    store.fail_after.set(None);
    assert!(all_of(&store, &next.room).is_empty());
    // Joined again: the interrupted deletion does not take the new history.
    run(archive.save(&store, &next, 2)).unwrap();
    run(archive.save(&store, &next, 3)).unwrap();
    assert_eq!(all_of(&store, &next.room).len(), 60);
    run(archive.forget(&store, &next.room)).unwrap();
    assert_eq!(all_of(&store, b"other").len(), 20);
    assert_eq!(
        store.values.borrow().len(),
        3,
        "the index, the other tail and the trial value"
    );
}

#[test]
fn a_value_from_a_later_version_is_never_overwritten() {
    for key in [INDEX_KEY.to_vec(), tail_key(ROOM)] {
        for value in [
            encode(&Block {
                v: 2,
                ..Block::default()
            }),
            b"junk".to_vec(),
        ] {
            let store = Node::new();
            let stored = (value.clone(), 7);
            store
                .values
                .borrow_mut()
                .insert(key.clone(), stored.clone());
            let result = run(Archive::new(SMALL).save(&store, &window(0, 10), 1));
            assert_eq!(result, Err(Error::Unreadable));
            assert_eq!(store.values.borrow()[&key], stored);
        }
    }
}

/// A client sees a deletion before the history that holds its target is moved.
#[test]
fn a_deletion_reaches_what_is_carried_over_later() {
    for target in [590, 560] {
        let (old, new) = (Node::new(), Node::new());
        watch(&old, &mut Archive::new(SMALL), 600);
        let mut seen = window(600, 640);
        seen.actions = vec![act("d", target, 700_000, ActionKind::Delete)];
        let mut archive = Archive::new(SMALL);
        run(archive.save(&new, &seen, 1)).unwrap();
        run(archive.carry_from(&old, &new)).unwrap();
        run(archive.save(&new, &seen, 2)).unwrap();
        assert!(!new.holds(&format!("number {target:05}")), "{target}");
        assert_eq!(all_of(&new, ROOM).len(), 639);
    }
}

#[test]
fn a_new_delegate_takes_over_the_newest_history_that_fits() {
    for fail_after in [None, Some(3), Some(20), Some(45), Some(90)] {
        let (old, new) = (Node::new(), Node::new());
        watch(&old, &mut Archive::new(SMALL), 600);
        let small = Limits {
            cap: 30_000,
            ..SMALL
        };
        let mut archive = Archive::new(small);
        // The new one already has what came since.
        run(archive.save(&new, &window(560, 640), 700)).unwrap();
        if let Some(n) = fail_after {
            old.fail_after.set(Some(n));
            new.fail_after.set(Some(n + 5));
            let _ = run(archive.carry_from(&old, &new));
            old.fail_after.set(None);
            new.fail_after.set(None);
        }
        run(archive.carry_from(&old, &new)).unwrap();
        assert_eq!(old.values.borrow().len(), 0, "the old one is empty");
        let read = numbers(&all_of(&new, ROOM));
        assert!(read.len() > 150, "{}", read.len());
        let oldest = 640 - read.len() as i64;
        assert_eq!(
            read,
            (oldest..640).rev().collect::<Vec<_>>(),
            "{fail_after:?}"
        );
        new.reads.set(0);
        run(archive.carry_from(&old, &new)).unwrap();
        assert_eq!(new.reads.get(), 0);
    }
}

#[test]
fn search_needs_every_word() {
    let mut m = message(1);
    m.text = "The Quick brown fox".into();
    assert!(matches(&m, "quick FOX"));
    assert!(matches(&m, "nick1 brown"));
    assert!(!matches(&m, "quick dog"));
    assert!(!matches(&m, "  "));
}

/// The stored form is what released clients read. Do not change it: add
/// optional fields, or raise `FORMAT`.
#[test]
fn the_stored_form_is_pinned() {
    let mut m = message(5);
    m.text = "hi".into();
    m.edited = Some(7);
    let mut gone = message(8);
    gone.erase();
    gone.inviters = vec![b"q".to_vec()];
    let bytes = encode(&Block::new(&[m, gone], vec![Bytes(b"z".to_vec())]));
    assert_eq!(hex::encode(&bytes), "a461760167617574686f727382a2616947617574686f7232616e654e69636b32a3616947617574686f7232616e654e69636b326162814171677265636f72647382a66169426d35616100617419138861786268696172426d34616507a46169426d386161016174191f406164f5677363616e6e656481417a");
}

mod rooms {
    use super::*;
    use crate::room_state::ban::{AuthorizedUserBan, UserBan};
    use crate::room_state::content::{ActionContentV1, ReplyContentV1, TextContentV1};
    use crate::room_state::member::{AuthorizedMember, Member, MemberId};
    use crate::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use crate::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    use crate::room_state::ChatRoomParametersV1;
    use crate::{ChatRoomStateV1, SignedTime};
    use ed25519_dalek::SigningKey;
    use std::time::Duration;

    fn post(
        author: &SigningKey,
        owner: MemberId,
        at: u64,
        c: RoomMessageBody,
    ) -> AuthorizedMessageV1 {
        let message = MessageV1 {
            room_owner: owner,
            author: (&author.verifying_key()).into(),
            time: SignedTime::UNIX_EPOCH + Duration::from_millis(at),
            content: c,
        };
        AuthorizedMessageV1::new(message, author)
    }

    #[test]
    fn a_room_is_read_as_its_messages_edits_deletions_and_bans() {
        let owner = SigningKey::from_bytes(&[1; 32]);
        let guest = SigningKey::from_bytes(&[2; 32]);
        let parameters = ChatRoomParametersV1 {
            owner: owner.verifying_key(),
        };
        let owner_id = MemberId::from(&owner.verifying_key());
        let guest_id = MemberId::from(&guest.verifying_key());
        let mut state = ChatRoomStateV1::default();
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: guest.verifying_key(),
        };
        state
            .members
            .members
            .push(AuthorizedMember::new(member, &owner));
        state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo::new_public(guest_id, 1, "Guest".into()),
                &guest,
            ));

        let secret = [9; 32];
        let hello = post(
            &guest,
            owner_id,
            1_500,
            RoomMessageBody::public("hello".into()),
        );
        let reply = ReplyContentV1::new("yes".into(), hello.id(), "x".into(), "y".into());
        let sealed = |kind: u32, plain: &[u8], version: u32| {
            let (ciphertext, nonce) = crate::ecies::encrypt_with_symmetric_key(&secret, plain);
            RoomMessageBody::Private {
                content_type: kind,
                content_version: 1,
                ciphertext,
                nonce,
                secret_version: version,
            }
        };
        let hidden = TextContentV1::new("in private".into()).encode();
        let edit = ActionContentV1::edit(hello.id(), "hello!".into()).encode();
        let react = ActionContentV1::reaction(hello.id(), "+1".into()).encode();
        state.recent_messages.messages = vec![
            hello.clone(),
            post(&owner, owner_id, 2_000, sealed(3, &reply.encode(), 0)),
            post(&owner, owner_id, 3_000, sealed(1, &hidden, 0)),
            post(&owner, owner_id, 3_500, sealed(1, &hidden, 1)),
            post(&guest, owner_id, 4_000, sealed(2, &edit, 0)),
            post(&owner, owner_id, 5_000, sealed(2, &react, 0)),
            post(&guest, owner_id, 6_000, RoomMessageBody::join_event()),
        ];

        let seen = observe(&state, &parameters, &HashMap::from([(0, secret)]));
        let texts: Vec<_> = seen
            .messages
            .iter()
            .map(|m| {
                (
                    m.time,
                    m.nickname.as_str(),
                    m.text.as_str(),
                    m.reply_to.clone(),
                )
            })
            .collect();
        assert_eq!(
            texts,
            [
                (1_500, "Guest", "hello", None),
                (2_000, "", "yes", Some(message_id(&hello.id()))),
                (3_000, "", "in private", None),
            ]
        );
        assert_eq!(seen.actions.len(), 1);
        assert_eq!(seen.actions[0].kind, ActionKind::Edit("hello!".into()));
        assert_eq!(seen.room, room_id(&parameters));
        assert!(seen.banned.is_empty() && seen.present.contains(&member_id(&guest_id)));

        let ban = UserBan {
            owner_member_id: owner_id,
            banned_at: SignedTime::UNIX_EPOCH,
            banned_user: guest_id,
        };
        state
            .bans
            .0
            .push(AuthorizedUserBan::new(ban, owner_id, &owner));
        // While the target is still a member, the ban has not taken effect.
        assert!(observe(&state, &parameters, &HashMap::new())
            .banned
            .is_empty());
        state.members.members.clear();
        let seen = observe(&state, &parameters, &HashMap::new());
        let by_owner = Ban {
            member: member_id(&guest_id),
            by: Vec::new(),
        };
        assert_eq!(seen.banned, [by_owner]);

        // A ban by someone with no authority over the target has no effect, also
        // when the target is not in the room and the ban stays in its state.
        let mallory = SigningKey::from_bytes(&[3; 32]);
        let mallory_id = MemberId::from(&mallory.verifying_key());
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: mallory.verifying_key(),
        };
        state.members.members = vec![AuthorizedMember::new(member, &owner)];
        let ban = UserBan {
            owner_member_id: owner_id,
            banned_at: SignedTime::UNIX_EPOCH,
            banned_user: guest_id,
        };
        state.bans.0 = vec![AuthorizedUserBan::new(ban, mallory_id, &mallory)];
        let seen = observe(&state, &parameters, &HashMap::new());
        assert!(seen.banned.is_empty(), "{:?}", seen.banned);

        // Who had invited an author is saved with their messages.
        let member = Member {
            owner_member_id: owner_id,
            invited_by: mallory_id,
            member_vk: guest.verifying_key(),
        };
        let guest_member = AuthorizedMember::new(member, &mallory);
        state.members.members.push(guest_member);
        let seen = observe(&state, &parameters, &HashMap::new());
        assert_eq!(seen.messages[0].inviters, [member_id(&mallory_id)]);

        // Mallory invites the key of a member who is not in the room now, and bans
        // it as its inviter. The room takes that, so the ban names its authority.
        let guest_member = state.members.members.pop().unwrap();
        state.ban_evidence.members.push(guest_member);
        let seen = observe(&state, &parameters, &HashMap::new());
        let by_mallory = Ban {
            member: member_id(&guest_id),
            by: vec![member_id(&mallory_id)],
        };
        assert_eq!(seen.banned, [by_mallory]);

        // Being made a deputy by someone else adds nothing; by the owner, all.
        for (principal, by) in [(&guest, vec![member_id(&mallory_id)]), (&owner, Vec::new())] {
            let id = MemberId::from(&principal.verifying_key());
            let mut info = MemberInfo::new_public(id, 2, "P".into());
            info.deputies = vec![mallory_id];
            state.member_info.member_info =
                vec![AuthorizedMemberInfo::new_with_member_key(info, principal)];
            let seen = observe(&state, &parameters, &HashMap::new());
            assert_eq!(seen.banned[0].by, by);
        }
    }

    /// Two deputies ban each other, one by a ban on who had invited the other: the
    /// room removes both of them, and not the target.
    #[test]
    fn a_mutual_ban_hides_whom_it_removes() {
        let key = |n: u8| SigningKey::from_bytes(&[n; 32]);
        let id = |k: &SigningKey| MemberId::from(&k.verifying_key());
        let (owner, first, target, second) = (key(1), key(2), key(3), key(4));
        let parameters = ChatRoomParametersV1 {
            owner: owner.verifying_key(),
        };
        let member = |k: &SigningKey, by: &SigningKey| {
            let member = Member {
                owner_member_id: id(&owner),
                invited_by: id(by),
                member_vk: k.verifying_key(),
            };
            AuthorizedMember::new(member, by)
        };
        let ban = |who: &SigningKey, by: &SigningKey| {
            let ban = UserBan {
                owner_member_id: id(&owner),
                banned_at: SignedTime::UNIX_EPOCH,
                banned_user: id(who),
            };
            AuthorizedUserBan::new(ban, id(by), by)
        };
        let mut state = ChatRoomStateV1::default();
        state.members.members = vec![member(&target, &owner)];
        state.ban_evidence.members = vec![member(&first, &owner), member(&second, &target)];
        let mut info = MemberInfo::new_public(id(&owner), 1, "O".into());
        info.deputies = vec![id(&first), id(&second)];
        state.member_info.member_info =
            vec![AuthorizedMemberInfo::new_with_member_key(info, &owner)];
        state.bans.0 = vec![ban(&target, &first), ban(&first, &second)];
        let seen = observe(&state, &parameters, &HashMap::new());
        let mut banned: Vec<_> = seen.banned.iter().map(|b| b.member.clone()).collect();
        banned.sort();
        let mut both = vec![member_id(&id(&first)), member_id(&id(&second))];
        both.sort();
        assert_eq!(banned, both);
    }
}
