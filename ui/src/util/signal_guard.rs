//! Keeping a fallible-read memo reactive (freenet/river#555).
//!
//! ## The defect this exists to prevent
//!
//! A `use_memo` whose closure early-returns on a contended `try_read()` can lose
//! the subscription to the very signal it depends on, and then never re-evaluate.
//! Two facts from the Dioxus 0.7.9 source combine to cause it:
//!
//! 1. **A memo rebuilds its dependency set on every pass.** `Memo` recomputes via
//!    `rc.reset_and_run_in(&mut f)` (`dioxus-signals-0.7.9/src/memo.rs:62`), and
//!    `reset_and_run_in` is `clear_subscribers()` followed by `run_in(f)`
//!    (`dioxus-core-0.7.9/src/reactive_context.rs:195-198`). Whatever the closure
//!    does not read on a given pass is not a dependency after that pass.
//!
//! 2. **`try_read()` does not subscribe when it fails.**
//!    `Signal::try_read_unchecked` propagates the borrow error with `?` *before*
//!    reaching `reactive_context.subscribe(...)`
//!    (`dioxus-signals-0.7.9/src/signal.rs:409` vs `:413`).
//!
//! So a pass that hits `Err` and returns early ends up subscribed only to
//! whatever it *did* read successfully — and if that is nothing, to nothing at
//! all. The memo is then permanently stuck: no write to the signal can wake it.
//!
//! What actually holds the borrow across a recompute is NOT established, and the
//! explanation in `.claude/rules/dioxus-signal-safety.md` ("a write's Drop fires
//! subscriber notifications synchronously, and those notifications poll memos
//! that `try_read()` the signal still being written") does not hold in 0.7.9:
//! `WriteLock`'s borrow field drops before its `SignalSubscriberDrop`
//! (`write.rs:164`), `update_subscribers` takes a fresh read
//! (`signal.rs:260`, which would panic on every write otherwise), and
//! `mark_dirty` for a memo only sets a flag and sends on a channel
//! (`memo.rs:53`) — the recompute happens later in a task. So the notification
//! path is not the contending writer.
//!
//! Contention is nonetheless real and observed: `signal.rs:262` notes outright
//! that "mark_dirty can run user code", and this repo has a recorded instance
//! (`sync_info.rs`'s `rooms_awaiting_subscription` bails on a contended `ROOMS`
//! because `process_rooms()` gets driven during a write-guard drop). river#499
//! (DM rail collapsed to empty) and river#555 (conversation showed "No messages
//! yet" in a full room until reload) are the two user-visible instances.
//!
//! Treat the trigger as INFERRED, not diagnosed. A single `Err` is enough to
//! latch a memo permanently, so this guard is worth having either way — but
//! naming the contending writer is still open work, and until it is named the
//! nudge frequency in the field is unknown.
//!
//! ## The pattern
//!
//! Generalised from the per-file version `dm_rail_section.rs` grew for #499:
//!
//! ```ignore
//! let thing = use_memo(move || {
//!     crate::util::signal_guard::anchor();          // FIRST, before any try_read
//!     let Ok(rooms) = ROOMS.try_read() else {
//!         crate::util::signal_guard::schedule_nudge();
//!         return None;                              // or a last-good value
//!     };
//!     ...
//! });
//! ```
//!
//! [`anchor`] is an infallible read of a signal nothing contends, so the memo
//! always retains at least one dependency. [`schedule_nudge`] bumps that signal
//! one macrotask later, so the memo re-polls in a borrow-free context instead of
//! waiting for some unrelated user action to happen to write a signal it reads.
//!
//! The tick is deliberately **shared** across call sites. A nudge from one memo
//! re-evaluates every anchored memo, which costs one cheap pass each and makes
//! recovery global; per-site ticks would buy nothing but duplication.
//!
//! `dm_rail_section.rs` keeps its own `RAIL_REBUILD_TICK` and is left alone: it
//! works, it is covered by its own pin tests, and rewiring it would put a
//! working recovery path at risk for tidiness alone.

use dioxus::prelude::*;

/// Shared anchor signal. Read infallibly by [`anchor`]; bumped by
/// [`schedule_nudge`]. Only ever written from inside `crate::util::defer`, so a
/// reader never meets a live write guard.
static REBUILD_TICK: GlobalSignal<u64> = Global::new(|| 0);

thread_local! {
    /// One queued bump at a time. Without this, every degraded memo in a render
    /// would queue its own bump and each bump would re-evaluate every anchored
    /// memo.
    static NUDGE_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Register an infallible dependency for the calling memo.
///
/// Call this **before the first fallible read** in any memo that `try_read()`s a
/// signal. It guarantees the memo cannot come out of a contended pass with zero
/// subscriptions, and it is the channel [`schedule_nudge`] uses to wake it.
///
/// Uses `read()`, not `peek()`: `peek` deliberately does not subscribe, which
/// would make this a no-op.
pub fn anchor() {
    let _ = *REBUILD_TICK.read();
}

/// Schedule a deferred re-evaluation of every anchored memo.
///
/// Call from each degraded (contended-read) branch. The bump runs inside
/// `crate::util::defer` — the clean execution context the signal-safety rules
/// require for a signal mutation — so the retried pass reads in a borrow-free
/// context and schedules no further nudge. If contention somehow persists, that
/// pass queues exactly one more; the loop ends as soon as a pass reads cleanly.
pub fn schedule_nudge() {
    if NUDGE_PENDING.with(|c| c.replace(true)) {
        return; // a bump is already queued
    }
    crate::util::defer(|| {
        NUDGE_PENDING.with(|c| c.set(false));
        REBUILD_TICK.with_mut(|t| *t = t.wrapping_add(1));
    });
}

#[cfg(test)]
mod tests {
    use crate::util::source_scan::production_only;

    /// Every call site that `try_read()`s a signal inside a `use_memo` must read
    /// the anchor before its first fallible read, and must nudge on every
    /// degraded branch. Source-scraped rather than run, because exercising the
    /// real behaviour needs a Dioxus runtime and a rendered component tree; this
    /// mirrors `dm_rail_section.rs`'s
    /// `rail_builders_read_infallible_guard_before_first_fallible_read`.
    ///
    /// Anchored on the API surface (`signal_guard::anchor`, `try_read(`) rather
    /// than on variable names, so a rename cannot silently disarm it.
    const GUARDED_MEMO_SITES: &[(&str, &str)] = &[
        (
            "connection_activity.rs",
            include_str!("../components/connection_activity.rs"),
        ),
        (
            "conversation.rs message_groups",
            include_str!("../components/conversation.rs"),
        ),
        (
            "members.rs members",
            include_str!("../components/members.rs"),
        ),
        (
            "member_info_modal.rs",
            include_str!("../components/members/member_info_modal.rs"),
        ),
        (
            "ban_button.rs",
            include_str!("../components/members/member_info_modal/ban_button.rs"),
        ),
        (
            "invite_member_modal.rs",
            include_str!("../components/members/invite_member_modal.rs"),
        ),
        (
            "room_list.rs room_items",
            include_str!("../components/room_list.rs"),
        ),
        (
            "edit_room_modal.rs editing_room",
            include_str!("../components/room_list/edit_room_modal.rs"),
        ),
        (
            "dm_thread_modal.rs view",
            include_str!("../components/direct_messages/dm_thread_modal.rs"),
        ),
        (
            "user_wait_dots.rs reason",
            include_str!("../components/user_wait_dots.rs"),
        ),
    ];

    /// Same requirement as [`GUARDED_MEMO_SITES`], for `use_effect(...)`
    /// bodies (freenet/river#559). `use_effect` rebuilds its dependency set
    /// on every pass via the same `reset_and_run_in` primitive `Memo` uses
    /// (`dioxus-hooks-0.7.9/src/use_effect.rs:34`), so an effect that
    /// early-returns on a contended `try_read()` and reads nothing else is
    /// subscribed to nothing and dead for the rest of the session.
    const GUARDED_EFFECT_SITES: &[(&str, &str)] = &[
        ("app.rs", include_str!("../components/app.rs")),
        (
            "members.rs ExportIdentityModal and ImportIdentityModal",
            include_str!("../components/members.rs"),
        ),
        (
            "dm_thread_modal.rs DM_DRAFT merge",
            include_str!("../components/direct_messages/dm_thread_modal.rs"),
        ),
        (
            "conversation.rs tab visibility",
            include_str!("../components/conversation.rs"),
        ),
        (
            "mention_jump.rs",
            include_str!("../components/conversation/mention_jump.rs"),
        ),
        (
            "toast.rs banner clearance",
            include_str!("../components/toast.rs"),
        ),
        (
            "message_input.rs failed send taken back",
            include_str!("../components/conversation/message_input.rs"),
        ),
        (
            "receive_invitation_modal.rs room lookup",
            include_str!("../components/room_list/receive_invitation_modal.rs"),
        ),
    ];

    /// Body of each `<prefix>(...)` call (e.g. `use_memo(` or `use_effect(`),
    /// delimited by balancing the parenthesis the call opens. Whole-file
    /// scanning is not good enough: these files also `try_read()` from event
    /// handlers, which is legitimate and unrelated, and a naive "first
    /// try_read in the file" check flags it.
    /// Scans BYTES, not chars: these files contain non-ASCII (em dashes and the
    /// like), so char indices and byte offsets diverge, and mixing them silently
    /// slices the wrong region — which made an earlier version of this pin report
    /// "no memo reads fallibly" for a file with four of them. `(` and `)` are
    /// ASCII, so byte scanning is exact here.
    fn hook_bodies<'a>(src: &'a str, prefix: &str) -> Vec<(usize, &'a str)> {
        let bytes = src.as_bytes();
        let mut out = Vec::new();
        let mut search = 0usize;
        while let Some(rel) = src[search..].find(prefix) {
            let open = search + rel + prefix.len() - 1; // byte offset of '('
            let start_line = src[..open].matches('\n').count() + 1;
            let mut depth = 0i32;
            let mut end = None;
            for (i, b) in bytes.iter().enumerate().skip(open) {
                match b {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(end) = end {
                out.push((start_line, &src[open..=end]));
            }
            search = open + 1;
        }
        out
    }

    /// Every `hook` body in `sites` that reads a signal fallibly must read the
    /// anchor FIRST and nudge once per fallible read. Checked per body, not per
    /// file: each memo or effect rebuilds its own dependency set, so an anchor in
    /// a sibling protects nothing.
    ///
    /// `expected` is an EXACT count, not a floor. A floor left exactly the slack
    /// this assertion exists to remove: the matcher could stop finding some of
    /// conversation.rs's memo bodies -- the file that caused #555 -- and still
    /// pass.
    fn assert_fallible_hooks_are_guarded(
        sites: &[(&str, &str)],
        hook: &str,
        issue: &str,
        expected: usize,
    ) {
        let kind = hook.trim_end_matches('(');
        let mut checked = 0usize;
        for (name, src) in sites {
            let prod = production_only(src);
            let bodies = hook_bodies(&prod, hook);
            assert!(
                !bodies.is_empty(),
                "{name}: no {kind} found; the brace matcher or the file changed \
                 shape. Fix the pin rather than deleting it."
            );
            let mut fallible_in_file = 0usize;
            for (line, body) in bodies {
                let Some(first_try) = body.find("try_read(") else {
                    continue;
                };
                fallible_in_file += 1;
                checked += 1;
                let anchor = body.find("signal_guard::anchor").unwrap_or_else(|| {
                    panic!(
                        "{name}: {kind} at line {line} reads a signal with \
                         try_read() but never calls signal_guard::anchor(). A \
                         contended pass can leave it with zero subscriptions and \
                         it will never re-run ({issue})."
                    )
                });
                assert!(
                    anchor < first_try,
                    "{name}: {kind} at line {line} calls \
                     signal_guard::anchor() AFTER its first try_read( — on the \
                     Err path the anchor is never reached, so it registers \
                     nothing ({issue})."
                );
                // One nudge per fallible read, not one per body. The anchor keeps
                // the hook alive, but a contended read still drops THAT signal's
                // subscription, so each fallible read needs its own retry. A
                // per-body `contains` check passed happily while two secondary
                // reads (OUTBOUND_DMS, SYNC_INFO) had no nudge at all -- human
                // review caught those, which is precisely what this pin is for.
                let reads = body.matches("try_read(").count();
                let nudges = body.matches("signal_guard::schedule_nudge").count();
                assert!(
                    nudges >= reads,
                    "{name}: {kind} at line {line} has {reads} fallible \
                     read(s) but only {nudges} schedule_nudge() call(s). Every \
                     read that can fail needs a nudge on its own failure \
                     branch, or that signal's subscription is dropped with \
                     nothing to restore it ({issue})."
                );
            }
            assert!(
                fallible_in_file > 0,
                "{name}: listed as a guarded site but no {kind} reads fallibly. \
                 Remove the entry rather than leaving a vacuous pin."
            );
        }
        assert_eq!(
            checked, expected,
            "expected to check exactly the {expected} known fallible {kind} \
             bodies, checked {checked}. If you added or removed one, update this \
             number deliberately; if you did not, the matcher has stopped \
             finding {kind} bodies and this pin has gone vacuous."
        );
    }

    #[test]
    fn every_fallible_memo_anchors_before_its_first_try_read_and_nudges() {
        // 16 across the 10 files; conversation.rs alone has 5 (the held-message
        // marks among them), member_info_modal.rs 2, members.rs 2 (the member
        // rows and the Newcomers group, #1120), user_wait_dots.rs 1.
        assert_fallible_hooks_are_guarded(GUARDED_MEMO_SITES, "use_memo(", "freenet/river#555", 16);
    }

    #[test]
    fn every_fallible_effect_anchors_before_its_first_try_read_and_nudges() {
        // 18 effects across eight files; mention_jump.rs has 1
        // (the log subscription), app.rs has 5, dm_thread_modal.rs 2 (the
        // DM_DRAFT merge and the DM read rule), members.rs 2 (ExportIdentityModal,
        // and ImportIdentityModal's stall clock, freenet/river#1219), conversation.rs 5
        // (the room read rule's foreground re-check, the two description
        // overflow effects from freenet/river#718, the member-panel toggle's
        // reading-row restore, and the waiting-list newcomer jump), toast.rs 1
        // (the banner-clearance effect), message_input.rs 1 (a failed send
        // taken back as the draft), receive_invitation_modal.rs 1 (the
        // invitation dialog's room lookup).
        assert_fallible_hooks_are_guarded(
            GUARDED_EFFECT_SITES,
            "use_effect(",
            "freenet/river#559",
            18,
        );
    }

    /// The anchor and the nudge must reference the SAME signal, or the guard is
    /// decorative: every anchored memo keeps a subscription that nothing ever
    /// writes, which is exactly the permanent latch of #555. Deleting the
    /// `with_mut` line left the whole suite green before this test existed.
    #[test]
    fn schedule_nudge_writes_the_signal_anchor_reads() {
        let src = production_only(include_str!("signal_guard.rs"));
        let nudge = src
            .split("pub fn schedule_nudge()")
            .nth(1)
            .expect("schedule_nudge() should be defined");
        // Body of the fn: up to the start of the next item.
        let body = &nudge[..nudge.find("\n}").unwrap_or(nudge.len())];
        assert!(
            body.contains("REBUILD_TICK.with_mut"),
            "schedule_nudge() must write REBUILD_TICK -- the very signal \
             anchor() subscribes to. Without that write the anchor keeps a \
             subscription nothing ever fires, so a contended memo stays latched \
             forever (freenet/river#555)."
        );
    }

    #[test]
    fn anchor_uses_read_not_peek() {
        // `peek()` explicitly does not subscribe, so an anchor built on it would
        // compile, look right, and protect nothing.
        let src = production_only(include_str!("signal_guard.rs"));
        let anchor_fn = src
            .split("pub fn anchor()")
            .nth(1)
            .expect("anchor() should be defined");
        let body = &anchor_fn[..anchor_fn.find('}').unwrap_or(anchor_fn.len())];
        assert!(
            body.contains("REBUILD_TICK.read()"),
            "anchor() must read() the tick to register a subscription"
        );
        assert!(
            !body.contains("peek"),
            "anchor() must not use peek(): peek does not subscribe, which would \
             make the guard silently useless"
        );
    }
}
