//! A notice for the owner (and owner deputies who can ban newcomers) of an OPEN
//! room when it is under pressure from newcomers (launch gate 2):
//!
//! * the newcomer slots are full: the room holds as many newcomers as the policy
//!   allows (`max_provisional`), or they hold the whole newcomer message quota;
//! * newcomer bans spike: [`BAN_SPIKE_COUNT`] or more within
//!   [`BAN_SPIKE_WINDOW`].
//!
//! It sits above the conversation, is not a room message, and can be dismissed
//! for one condition until that condition clears and comes back. The owner is
//! pointed at the room settings, where "Make joining harder", "New puzzle round"
//! and closing the room to anyone are.
//!
//! The limits are the contract's own: `PublicRoomPolicy::pool_cap` and
//! `PublicRoomPolicy::quota`, and the per-author message limit the contract
//! applies when it picks which newcomer messages the room keeps
//! (`PROVISIONAL_MESSAGES_PER_AUTHOR`). What the room holds is read from the
//! state the contract already cleaned: the newcomers with a message in the
//! window are its pool, and their messages are what the quota counts.
//!
//! Bans are counted from the room's held provisional bans, by the ban's own
//! digest (`ban_digest`) so the same ban, merged again, counts once. A room whose
//! policy keeps fewer than [`BAN_SPIKE_COUNT`] bans cannot show a spike.

use crate::components::app::{CURRENT_ROOM, EDIT_ROOM_MODAL, ROOMS};
use crate::components::conversation::newcomer_ban::ban_context_for;
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::member::MemberId;
use river_core::room_state::provisional::{
    active_policy, ban_digest, AuthorizedProvisionalBan, PublicRoomPolicy,
};
use river_core::room_state::ChatRoomStateV1;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

/// Newcomer bans within the window that make a spike.
pub(crate) const BAN_SPIKE_COUNT: usize = 3;
/// The window a spike is counted in.
pub(crate) const BAN_SPIKE_WINDOW: Duration = Duration::from_secs(10 * 60);
/// How often the notice looks again, so a spike that has aged out goes away
/// without anything else changing in the room.
const REFRESH: Duration = Duration::from_secs(15);

/// What the notice can say. One dismissal per condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Condition {
    /// The room holds as many newcomers as its policy allows.
    PoolFull,
    /// Newcomer messages fill the whole newcomer message quota.
    QuotaUsed,
    /// Newcomer bans came faster than [`BAN_SPIKE_COUNT`] in [`BAN_SPIKE_WINDOW`].
    BanSpike,
}

/// How much of its newcomer allowance the room is using, and the allowance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlotUse {
    /// Newcomers (no member record) with a message in the room.
    pub(crate) authors: usize,
    /// Messages those newcomers hold, actions included, as the contract counts.
    pub(crate) messages: usize,
    /// `PublicRoomPolicy::pool_cap`.
    pub(crate) pool_cap: usize,
    /// `PublicRoomPolicy::quota` for the room's window.
    pub(crate) quota: usize,
}

/// What the room's newcomers use under `policy`. The newcomers are the
/// provisional entries' keys that have no member record and are not the owner.
pub(crate) fn slot_use(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    policy: &PublicRoomPolicy,
) -> SlotUse {
    let owner = MemberId::from(owner_vk);
    let members = state.members.members_by_member_id();
    let newcomers: HashSet<MemberId> = state
        .provisional
        .entries
        .iter()
        .map(|e| MemberId::from(&e.provisional.member_vk))
        .filter(|id| *id != owner && !members.contains_key(id))
        .collect();
    let mut authors = HashSet::new();
    let mut messages = 0;
    for m in &state.recent_messages.messages {
        if newcomers.contains(&m.message.author) {
            authors.insert(m.message.author);
            messages += 1;
        }
    }
    SlotUse {
        authors: authors.len(),
        messages,
        pool_cap: policy.pool_cap(),
        quota: policy.quota(state.configuration.configuration.max_recent_messages),
    }
}

/// Which slot condition holds. Pool by count first: it is the more direct
/// reading. A quota of 0 (a tiny history window, which the room settings already
/// say admits no newcomer messages at all) is not "used up".
pub(crate) fn slots_full(u: &SlotUse) -> Vec<Condition> {
    let mut out = Vec::new();
    if u.pool_cap > 0 && u.authors >= u.pool_cap {
        out.push(Condition::PoolFull);
    }
    if u.quota > 0 && u.messages >= u.quota {
        out.push(Condition::QuotaUsed);
    }
    out
}

/// Whether [`BAN_SPIKE_COUNT`] or more distinct bans were made within the window
/// ending `now`. Bans are identified by the contract's digest, so a ban present
/// twice (merged again) counts once. A ban stamped in the future counts as now.
pub(crate) fn ban_spike(bans: &[AuthorizedProvisionalBan], now: SystemTime) -> bool {
    let mut seen = HashSet::new();
    let recent = bans
        .iter()
        .filter(|b| {
            let at: SystemTime = b.ban.banned_at.into();
            match now.duration_since(at) {
                Ok(age) => age <= BAN_SPIKE_WINDOW,
                Err(_) => true,
            }
        })
        .filter(|b| seen.insert(ban_digest(b)))
        .count();
    recent >= BAN_SPIKE_COUNT
}

/// Every condition that holds for an open room, `Vec::new()` for a room that is
/// not open (private, or without a policy).
pub(crate) fn conditions(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    now: SystemTime,
) -> (Vec<Condition>, Option<SlotUse>) {
    let Some(policy) = active_policy(&state.configuration.configuration) else {
        return (Vec::new(), None);
    };
    let use_ = slot_use(state, owner_vk, policy);
    let mut out = slots_full(&use_);
    if ban_spike(&state.provisional.bans, now) {
        out.push(Condition::BanSpike);
    }
    (out, Some(use_))
}

/// The conditions dismissed per room, until each clears. Memory only.
pub(crate) static DISMISSED: GlobalSignal<HashMap<VerifyingKey, HashSet<Condition>>> =
    Global::new(HashMap::new);

/// The conditions still to show: those that hold and were not dismissed.
pub(crate) fn to_show(active: &[Condition], dismissed: &HashSet<Condition>) -> Vec<Condition> {
    active
        .iter()
        .copied()
        .filter(|c| !dismissed.contains(c))
        .collect()
}

/// A dismissal outlives only its condition: those no longer holding are forgotten,
/// so the notice comes back when the condition recurs.
pub(crate) fn forget_cleared(dismissed: &mut HashSet<Condition>, active: &[Condition]) -> bool {
    let before = dismissed.len();
    dismissed.retain(|c| active.contains(c));
    dismissed.len() != before
}

fn line(c: Condition, u: &SlotUse) -> String {
    match c {
        Condition::PoolFull => format!(
            "The room's newcomer slots are full: {} of {} newcomers are in. New people may be \
             turned away, or push earlier newcomers out.",
            u.authors, u.pool_cap
        ),
        Condition::QuotaUsed => format!(
            "Newcomers' messages fill all {} of the room's newcomer message slots, so a new \
             newcomer's messages may be turned away or push earlier ones out.",
            u.quota
        ),
        Condition::BanSpike => format!(
            "{BAN_SPIKE_COUNT} or more newcomers were banned in the last {} minutes. The room \
             may be under attack.",
            BAN_SPIKE_WINDOW.as_secs() / 60
        ),
    }
}

fn testid(c: Condition) -> &'static str {
    match c {
        Condition::PoolFull => "owner-notice-pool-full",
        Condition::QuotaUsed => "owner-notice-quota-used",
        Condition::BanSpike => "owner-notice-ban-spike",
    }
}

/// What the notice needs to draw itself.
#[derive(Clone, PartialEq)]
struct NoticeView {
    active: Vec<Condition>,
    slots: SlotUse,
    /// The reader holds the owner key: the one who can change the settings.
    is_owner: bool,
}

fn view_of(
    room: &crate::room_data::RoomData,
    owner_vk: &VerifyingKey,
    now: SystemTime,
) -> Option<NoticeView> {
    // Owner, or a deputy who can sign newcomer bans from this device.
    ban_context_for(room, owner_vk)?;
    let (active, slots) = conditions(&room.room_state, owner_vk, now);
    Some(NoticeView {
        active,
        slots: slots?,
        is_owner: room.self_verifying_key().as_ref() == Some(owner_vk),
    })
}

/// The notice, above the conversation. Renders nothing for a reader who is not
/// the owner or a deputy, a room that is not open, or when nothing holds.
#[component]
pub(crate) fn OwnerNewcomerNotice() -> Element {
    // A contended read below nudges a re-render; this keeps the subscription.
    crate::util::signal_guard::anchor();
    let tick = use_signal(|| 0u32);
    use_hook(move || {
        spawn(async move {
            loop {
                crate::util::sleep(REFRESH).await;
                crate::util::defer(move || {
                    let next = tick.try_peek().map(|t| t.wrapping_add(1));
                    if let Ok(next) = next {
                        crate::util::try_set(tick, next);
                    }
                });
            }
        });
    });
    let _ = tick();

    let Some(key) = CURRENT_ROOM.read().owner_key else {
        return rsx! {};
    };
    let now = crate::util::get_current_system_time();
    let view = match ROOMS.try_read() {
        Ok(rooms) => rooms
            .map
            .get(&key)
            .and_then(|room| view_of(room, &key, now)),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            None
        }
    };
    let Some(view) = view else {
        return rsx! {};
    };

    let dismissed = match DISMISSED.try_read() {
        Ok(d) => d.get(&key).cloned().unwrap_or_default(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            HashSet::new()
        }
    };
    // Forget a dismissal whose condition has cleared (a write: deferred).
    {
        let mut probe = dismissed.clone();
        if forget_cleared(&mut probe, &view.active) {
            let active = view.active.clone();
            crate::util::defer(move || {
                DISMISSED.with_mut(|all| {
                    if let Some(set) = all.get_mut(&key) {
                        forget_cleared(set, &active);
                    }
                });
            });
        }
    }
    let shown = to_show(&view.active, &dismissed);
    if shown.is_empty() {
        return rsx! {};
    }
    let slots = view.slots;
    let is_owner = view.is_owner;

    rsx! {
        div {
            "data-testid": "owner-newcomer-notice",
            role: "status",
            class: "mx-3 mt-2 p-3 rounded-xl border border-border bg-surface text-sm text-text",
            for c in shown {
                div { key: "{testid(c)}", class: "flex items-start gap-2 mb-1",
                    p { "data-testid": testid(c), class: "flex-1", {line(c, &slots)} }
                    button {
                        r#type: "button",
                        "data-testid": "owner-notice-dismiss",
                        "aria-label": "Dismiss this notice",
                        class: "px-2 text-text-muted hover:text-text",
                        onclick: move |_| {
                            crate::util::defer(move || {
                                DISMISSED.with_mut(|all| {
                                    all.entry(key).or_default().insert(c);
                                });
                            });
                        },
                        "Dismiss"
                    }
                }
            }
            if is_owner {
                button {
                    r#type: "button",
                    "data-testid": "owner-notice-settings-link",
                    class: "mt-1 text-sm font-semibold underline text-accent",
                    onclick: move |_| {
                        crate::util::defer(move || {
                            EDIT_ROOM_MODAL.with_mut(|modal| modal.room = Some(key));
                        });
                    },
                    "Open room settings: make joining harder, start a new puzzle round, or close the room to anyone"
                }
            } else {
                p { class: "mt-1 text-xs text-text-muted",
                    "The room owner can make joining harder, start a new puzzle round, or close the room to anyone."
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::conversation::newcomer_ban::build_ban;
    use crate::public_join::{build_submission, check_admission_status};
    use ed25519_dalek::SigningKey;
    use river_core::room_state::admission::{PowSolver, PowStep};
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::privacy::PrivacyMode;
    use river_core::room_state::provisional::PowPolicy;

    fn owner() -> SigningKey {
        SigningKey::from_bytes(&[3u8; 32])
    }

    fn policy(max_provisional: u32, max_provisional_messages: u32) -> PublicRoomPolicy {
        PublicRoomPolicy {
            listed: false,
            max_provisional,
            max_provisional_messages,
            max_provisional_bans: 16,
            pow: Some(PowPolicy {
                difficulty_bits: 4,
                epoch: 9,
            }),
        }
    }

    fn room(privacy: PrivacyMode, p: Option<PublicRoomPolicy>, window: usize) -> ChatRoomStateV1 {
        let owner = owner();
        let config = Configuration {
            owner_member_id: MemberId::from(&owner.verifying_key()),
            privacy_mode: privacy,
            max_recent_messages: window,
            public_admission: p,
            ..Default::default()
        };
        ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, &owner),
            ..Default::default()
        }
    }

    /// `n` real newcomers join the room, each with one message, through the
    /// UI's own join path, so the state is what the contract keeps.
    fn with_newcomers(mut state: ChatRoomStateV1, n: u8) -> ChatRoomStateV1 {
        let owner_vk = owner().verifying_key();
        for i in 0..n {
            let sk = SigningKey::from_bytes(&[40 + i; 32]);
            let req = check_admission_status(
                &state,
                &owner_vk,
                &sk.verifying_key(),
                None,
                SystemTime::now(),
            )
            .expect("the room admits");
            let mut solver =
                PowSolver::new(&owner_vk, &sk.verifying_key(), &req, req.difficulty_bits);
            let entry = loop {
                if let PowStep::Found { nonce, .. } = solver.step(5_000) {
                    break crate::public_join::entry_for_nonce(&owner_vk, &sk, nonce);
                }
            };
            let sub = build_submission(
                &state,
                &owner_vk,
                &sk,
                &entry,
                &format!("hello {i}"),
                "Visitor",
                SystemTime::now() + Duration::from_secs(i as u64),
            )
            .expect("the newcomer is kept");
            state = sub.state_after;
        }
        state
    }

    fn use_of(state: &ChatRoomStateV1, p: &PublicRoomPolicy) -> SlotUse {
        slot_use(state, &owner().verifying_key(), p)
    }

    #[test]
    fn the_pool_is_full_when_the_room_holds_as_many_newcomers_as_the_policy_allows() {
        // Plenty of message quota (20), so only the pool can be full.
        let p = policy(2, 20);
        let two = with_newcomers(room(PrivacyMode::Public, Some(p.clone()), 40), 2);
        let u = use_of(&two, &p);
        assert_eq!((u.authors, u.pool_cap, u.quota), (2, 2, 20));
        assert_eq!(slots_full(&u), vec![Condition::PoolFull]);
        // One short of the cap: not full.
        let one = with_newcomers(room(PrivacyMode::Public, Some(p.clone()), 40), 1);
        assert_eq!(slots_full(&use_of(&one, &p)), vec![]);
        // And none.
        let none = room(PrivacyMode::Public, Some(p.clone()), 40);
        assert_eq!(slots_full(&use_of(&none, &p)), vec![]);
    }

    #[test]
    fn the_quota_is_used_up_when_newcomer_messages_fill_the_contracts_quota() {
        // Room for 10 newcomers but only 2 message slots (half of a window of 10
        // is 5, so the policy's 2 is the quota).
        let p = policy(10, 2);
        let state = with_newcomers(room(PrivacyMode::Public, Some(p.clone()), 10), 2);
        let u = use_of(&state, &p);
        assert_eq!((u.messages, u.quota, u.authors), (2, 2, 2));
        assert_eq!(slots_full(&u), vec![Condition::QuotaUsed]);
        let one = with_newcomers(room(PrivacyMode::Public, Some(p.clone()), 10), 1);
        assert_eq!(slots_full(&use_of(&one, &p)), vec![], "one of two slots");
    }

    #[test]
    fn a_quota_of_zero_is_not_used_up_and_both_can_hold_at_once() {
        // A window of 1 has a quota of 0: nobody posts as a newcomer.
        let tiny = SlotUse {
            authors: 0,
            messages: 0,
            pool_cap: 4,
            quota: 0,
        };
        assert_eq!(slots_full(&tiny), vec![]);
        let both = SlotUse {
            authors: 4,
            messages: 8,
            pool_cap: 4,
            quota: 8,
        };
        assert_eq!(
            slots_full(&both),
            vec![Condition::PoolFull, Condition::QuotaUsed]
        );
    }

    fn bans(times: &[u64], now: SystemTime) -> Vec<AuthorizedProvisionalBan> {
        let owner = owner();
        times
            .iter()
            .enumerate()
            .map(|(i, ago)| {
                build_ban(
                    &owner.verifying_key(),
                    &owner,
                    MemberId::from(&SigningKey::from_bytes(&[70 + i as u8; 32]).verifying_key()),
                    now - Duration::from_secs(*ago),
                )
            })
            .collect()
    }

    #[test]
    fn a_ban_spike_is_three_in_ten_minutes() {
        let now = SystemTime::now();
        assert!(!ban_spike(&bans(&[10, 60], now), now), "N - 1");
        assert!(ban_spike(&bans(&[10, 60, 120], now), now), "N");
        assert!(ban_spike(&bans(&[10, 60, 120, 300], now), now), "above N");
        assert!(
            ban_spike(&bans(&[0, 1, 599], now), now),
            "inside the window"
        );
        assert!(!ban_spike(&bans(&[10, 60, 601], now), now), "one outside");
        assert!(!ban_spike(&bans(&[700, 800, 900], now), now), "all outside");
        assert_eq!(BAN_SPIKE_COUNT, 3);
        assert_eq!(BAN_SPIKE_WINDOW, Duration::from_secs(600));
    }

    #[test]
    fn a_ban_present_twice_counts_once() {
        let now = SystemTime::now();
        let two = bans(&[10, 60], now);
        let mut merged = two.clone();
        merged.extend(two.iter().cloned()); // the same two bans merged again
        assert_eq!(merged.len(), 4);
        assert!(!ban_spike(&merged, now), "two distinct bans, not four");
        let mut three = bans(&[10, 60, 120], now);
        three.push(three[0].clone());
        assert!(ban_spike(&three, now));
    }

    #[test]
    fn nothing_holds_for_a_room_that_is_not_open() {
        let owner_vk = owner().verifying_key();
        let now = SystemTime::now();
        let closed = room(PrivacyMode::Public, None, 40);
        assert_eq!(conditions(&closed, &owner_vk, now).0, vec![]);
        // A policy on a private room is inert (the contract's `active_policy`).
        let p = policy(1, 20);
        let mut private = with_newcomers(room(PrivacyMode::Public, Some(p.clone()), 40), 1);
        private.configuration = AuthorizedConfigurationV1::new(
            Configuration {
                privacy_mode: PrivacyMode::Private,
                ..private.configuration.configuration.clone()
            },
            &owner(),
        );
        assert_eq!(conditions(&private, &owner_vk, now).0, vec![]);
        // The same room, open, does hold the condition (the positive control).
        let open = with_newcomers(room(PrivacyMode::Public, Some(p), 40), 1);
        assert_eq!(
            conditions(&open, &owner_vk, now).0,
            vec![Condition::PoolFull]
        );
    }

    #[test]
    fn a_dismissal_lasts_until_the_condition_clears_and_comes_back() {
        let mut dismissed = HashSet::new();
        dismissed.insert(Condition::PoolFull);
        let both = [Condition::PoolFull, Condition::BanSpike];
        assert_eq!(to_show(&both, &dismissed), vec![Condition::BanSpike]);
        assert!(!forget_cleared(&mut dismissed, &both), "still holds: kept");
        assert!(to_show(&[Condition::PoolFull], &dismissed).is_empty());
        // It clears: the dismissal is forgotten ...
        assert!(forget_cleared(&mut dismissed, &[Condition::BanSpike]));
        // ... so when it recurs it is shown again.
        assert_eq!(
            to_show(&[Condition::PoolFull], &dismissed),
            vec![Condition::PoolFull]
        );
    }

    /// The notice reaches only readers who can act on it, and is mounted above
    /// the conversation, outside the message list.
    #[test]
    fn the_notice_is_gated_on_the_ban_context_and_mounted_above_the_history() {
        let src = include_str!("owner_notice.rs");
        let body = src.split("fn view_of(").nth(1).expect("view_of");
        let squashed: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            squashed.contains("ban_context_for(room, owner_vk)?;"),
            "owner or signing deputy only"
        );
        let conv = include_str!("../conversation.rs");
        let at_notice = conv.find("OwnerNewcomerNotice {}").expect("mounted");
        let at_history = conv
            .find("Message area with constrained width")
            .expect("history");
        assert!(at_notice < at_history, "above the message area");
    }
}
