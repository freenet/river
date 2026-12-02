//! A notice for the owner (and owner deputies who can ban newcomers) of an OPEN
//! room when it is under pressure from newcomers (launch gate 2):
//!
//! * newcomers are being turned away: the room would refuse the next newcomer as
//!   "room full" (see [`would_turn_away`]);
//! * newcomer bans spike: [`BAN_SPIKE_COUNT`] distinct newcomers banned within
//!   [`BAN_SPIKE_WINDOW`].
//!
//! It sits above the conversation, is not a room message, and can be dismissed
//! for one condition until that condition clears or a NEW instance of it arrives.
//! The owner is pointed at the room settings, where "Make joining harder", "New
//! puzzle round" and closing the room to anyone are.
//!
//! **What "turned away" means.** The room does not refuse a newcomer just because
//! its newcomer slots are in use: the pool and the quota are taken from the
//! newest messages down, so a new newcomer's message displaces older ones. The
//! contract refuses (`NeedsAdmissionReason::RoomFull`, `JoinFailure::RoomFull`)
//! only when the slots are held by messages NEWER than the one the newcomer
//! would send, which means messages dated ahead of now. [`would_turn_away`] asks
//! the contract itself, with a stand-in newcomer, and a cheap count of the
//! contract's own limits (`PublicRoomPolicy::pool_cap` and `::quota`) gates the
//! question so a busy room does not pay for it on every render.
//!
//! A dismissal is for one instance of a condition: a full pool is identified by
//! its newcomers and the time of their OLDEST message (a pool that refills has a
//! newer oldest message; more messages from the same newcomers do not change it,
//! so a flood cannot keep bringing the notice back), a spike by its newest ban.
//!
//! What this does NOT cover, because the contract does not refuse there: a flood
//! of newcomers whose messages are dated at the current time only displaces
//! older ones (the contract answers `Pruned`, not `RoomFull`), so only the ban
//! spike tells the owner about that; and slots held by MEMBERS' future-dated
//! messages refuse newcomers (they are not newcomers' slots, but the quota is
//! shared) without a notice here unless the counts of newcomers' own messages
//! also reach the limits.
//!
//! The stand-in newcomer is a fresh random key each time (a fixed key could be
//! held in the room or banned, and `admission_status` would then answer
//! `Provisional` or `Banned` before it ever says `RoomFull`) and its message is
//! dated [`BAN_SKEW`] ahead of now, so an owner whose clock runs a little slow
//! does not see ordinary messages as future-dated.
//!
//! Bans are counted from the room's held provisional bans, by distinct target
//! (two bans of one newcomer by the owner and a deputy are one newcomer), within
//! the window and not dated after now plus [`BAN_SKEW`]. A room whose policy
//! keeps fewer than [`BAN_SPIKE_COUNT`] bans cannot show a spike, and the
//! contract keeps the owner's bans ahead of deputies' when it cuts the list, so a
//! cut deputy ban never counts. A policy without proof of work admits nobody but
//! still counts as open here.

use crate::components::app::{CURRENT_ROOM, EDIT_ROOM_MODAL, ROOMS};
use crate::components::conversation::newcomer_ban::ban_context_for;
use dioxus::prelude::*;
use ed25519_dalek::{SigningKey, VerifyingKey};
use river_core::room_state::admission::{admission_status, AdmissionStatus, NeedsAdmissionReason};
use river_core::room_state::member::MemberId;
use river_core::room_state::provisional::{
    active_policy, AuthorizedProvisionalBan, PublicRoomPolicy,
};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::time::{Duration, SystemTime};

/// Distinct newcomers banned within the window that make a spike.
pub(crate) const BAN_SPIKE_COUNT: usize = 3;
/// The window a spike is counted in.
pub(crate) const BAN_SPIKE_WINDOW: Duration = Duration::from_secs(10 * 60);
/// How far ahead of now a ban's date may be and still count: clocks differ. A ban
/// dated beyond this is ignored, so a far-future date cannot keep a spike alive.
pub(crate) const BAN_SKEW: Duration = Duration::from_secs(2 * 60);
/// How often the notice looks again, so a spike that has aged out goes away
/// without anything else changing in the room.
const REFRESH: Duration = Duration::from_secs(15);

/// What the notice can say. One dismissal per condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Condition {
    /// New newcomers are turned away: the pool is held by newer messages.
    PoolFull,
    /// New newcomers are turned away: the message quota is held by newer messages.
    QuotaUsed,
    /// Newcomer bans came faster than [`BAN_SPIKE_COUNT`] in [`BAN_SPIKE_WINDOW`].
    BanSpike,
}

/// Which occurrence of a condition: what a dismissal is for. A pool is the set
/// of newcomers in it, a spike is the newest ban it covers, so a new occurrence
/// is not hidden by the dismissal of an earlier one.
pub(crate) type Instance = u128;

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
    /// The newcomers in the pool and their OLDEST message's time, as one number
    /// (an order-free sum of their ids' hashes plus the time): the instance of a
    /// full pool.
    pub(crate) who: u64,
}

fn hash_of(id: MemberId) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    h.finish()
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
    let mut oldest = u64::MAX;
    for m in &state.recent_messages.messages {
        if newcomers.contains(&m.message.author) {
            authors.insert(m.message.author);
            messages += 1;
            let at: SystemTime = m.message.time.into();
            let nanos = at
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64);
            oldest = oldest.min(nanos);
        }
    }
    SlotUse {
        authors: authors.len(),
        messages,
        pool_cap: policy.pool_cap(),
        quota: policy.quota(state.configuration.configuration.max_recent_messages),
        // Who is in the pool and when the OLDEST of their messages was sent: a
        // pool that empties and refills with the same keys is a new instance (its
        // oldest message is newer), while more messages from the same newcomers
        // do not change it, so a flood cannot keep un-dismissing the notice.
        who: authors
            .iter()
            .fold(if oldest == u64::MAX { 0 } else { oldest }, |acc, id| {
                acc.wrapping_add(hash_of(*id))
            }),
    }
}

/// Which slot condition the counts allow: the pool is at its limit, or the
/// quota is. Necessary for a newcomer to be turned away, not sufficient (see
/// [`would_turn_away`]). A quota of 0 (a tiny history window, which the room
/// settings already say admits no newcomer messages at all) is not "used up".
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

/// Whether the room would turn a newcomer who solved the puzzle now away as
/// "room full": the contract's own `admission_status` for a stand-in newcomer
/// holding a valid entry, on a copy of the room. The copy's puzzle is set to 0
/// bits so the stand-in needs no work; the entries the room already holds were
/// valid at more bits, so they stay valid and the cleanup the contract runs
/// treats the room as it is.
pub(crate) fn would_turn_away(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    now: SystemTime,
) -> bool {
    would_turn_away_as(
        state,
        owner_vk,
        now,
        &SigningKey::from_bytes(&rand::random()),
    )
}

/// [`would_turn_away`] for a given stand-in key: a key the room already holds or
/// has banned gets `Provisional` or `Banned` from the contract, not `RoomFull`,
/// which is why the real thing never uses a fixed key.
pub(crate) fn would_turn_away_as(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    now: SystemTime,
    stand_in: &SigningKey,
) -> bool {
    let mut copy = state.clone();
    match copy
        .configuration
        .configuration
        .public_admission
        .as_mut()
        .and_then(|p| p.pow.as_mut())
    {
        Some(pow) => pow.difficulty_bits = 0,
        None => return false,
    }
    let entry = crate::public_join::entry_for_nonce(owner_vk, stand_in, 0);
    let params = ChatRoomParametersV1 { owner: *owner_vk };
    matches!(
        admission_status(
            &copy,
            &params,
            &stand_in.verifying_key(),
            Some(&entry),
            now + BAN_SKEW
        ),
        AdmissionStatus::NeedsAdmission {
            reason: NeedsAdmissionReason::RoomFull,
            ..
        }
    )
}

/// The distinct newcomers banned within the window ending `now` (a ban dated
/// more than [`BAN_SKEW`] ahead is ignored), each with the time of their newest
/// ban in nanoseconds since the epoch.
pub(crate) fn recent_bans(
    bans: &[AuthorizedProvisionalBan],
    now: SystemTime,
) -> HashMap<MemberId, u128> {
    let mut newest: HashMap<MemberId, u128> = HashMap::new();
    for b in bans {
        let at: SystemTime = b.ban.banned_at.into();
        let counts = match now.duration_since(at) {
            Ok(age) => age <= BAN_SPIKE_WINDOW,
            Err(ahead) => ahead.duration() <= BAN_SKEW,
        };
        if !counts {
            continue;
        }
        let nanos = at
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let slot = newest.entry(b.ban.target).or_insert(0);
        *slot = (*slot).max(nanos);
    }
    newest
}

/// The newest of the [`recent_bans`] if [`BAN_SPIKE_COUNT`] or more DISTINCT
/// newcomers were banned in the window: the instance of the spike.
pub(crate) fn ban_spike(bans: &[AuthorizedProvisionalBan], now: SystemTime) -> Option<Instance> {
    let newest = recent_bans(bans, now);
    (newest.len() >= BAN_SPIKE_COUNT).then(|| newest.values().copied().max().unwrap_or(0))
}

/// Every condition that holds for an open room, with its instance, and the
/// newcomer slot use; `None` for a room that is not open (private, or without a
/// policy).
pub(crate) fn conditions_and_use(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    now: SystemTime,
) -> Option<(Vec<(Condition, Instance)>, SlotUse)> {
    let policy = active_policy(&state.configuration.configuration)?;
    let u = slot_use(state, owner_vk, policy);
    let mut out = Vec::new();
    let slots = slots_full(&u);
    if !slots.is_empty() && would_turn_away(state, owner_vk, now) {
        out.extend(slots.into_iter().map(|c| (c, u.who as Instance)));
    }
    if let Some(instance) = ban_spike(&state.provisional.bans, now) {
        out.push((Condition::BanSpike, instance));
    }
    Some((out, u))
}

/// [`conditions_and_use`] without the use; empty for a room that is not open.
pub(crate) fn conditions(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    now: SystemTime,
) -> Vec<(Condition, Instance)> {
    conditions_and_use(state, owner_vk, now).map_or_else(Vec::new, |(c, _)| c)
}

/// The conditions dismissed per room, each with the instance dismissed, until it
/// clears. Memory only.
pub(crate) static DISMISSED: GlobalSignal<HashMap<VerifyingKey, HashMap<Condition, Instance>>> =
    Global::new(HashMap::new);

/// What `all` holds dismissed for `room`.
pub(crate) fn dismissed_for(
    all: &HashMap<VerifyingKey, HashMap<Condition, Instance>>,
    room: &VerifyingKey,
) -> HashMap<Condition, Instance> {
    all.get(room).cloned().unwrap_or_default()
}

/// Record that `condition`'s `instance` was dismissed in `room`.
pub(crate) fn dismiss(
    all: &mut HashMap<VerifyingKey, HashMap<Condition, Instance>>,
    room: VerifyingKey,
    condition: Condition,
    instance: Instance,
) {
    all.entry(room).or_default().insert(condition, instance);
}

/// The conditions still to show: those that hold and whose current instance was
/// not the one dismissed.
pub(crate) fn to_show(
    active: &[(Condition, Instance)],
    dismissed: &HashMap<Condition, Instance>,
) -> Vec<Condition> {
    active
        .iter()
        .filter(|(c, i)| dismissed.get(c) != Some(i))
        .map(|(c, _)| *c)
        .collect()
}

/// A dismissal outlives only its condition: those no longer holding are forgotten
/// (a changed instance is replaced when it is dismissed again).
pub(crate) fn forget_cleared(
    dismissed: &mut HashMap<Condition, Instance>,
    active: &[(Condition, Instance)],
) -> bool {
    let before = dismissed.len();
    dismissed.retain(|c, _| active.iter().any(|(a, _)| a == c));
    dismissed.len() != before
}

fn line(c: Condition, u: &SlotUse) -> String {
    match c {
        Condition::PoolFull => "The room's newcomer slots are full, and new people are being \
             turned away as \"room full\"."
            .to_string(),
        Condition::QuotaUsed => format!(
            "Newcomers' messages fill all {} of the room's newcomer message slots, and new \
             people are being turned away as \"room full\".",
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
pub(crate) struct NoticeView {
    pub(crate) active: Vec<(Condition, Instance)>,
    pub(crate) slots: SlotUse,
    /// The reader holds the owner key: the one who can change the settings.
    pub(crate) is_owner: bool,
}

/// The view for a reader: `None` unless the reader is the owner with a key on this
/// device, or an owner deputy who can sign newcomer bans from it.
pub(crate) fn view_of(
    room: &crate::room_data::RoomData,
    owner_vk: &VerifyingKey,
    now: SystemTime,
) -> Option<NoticeView> {
    ban_context_for(room, owner_vk)?;
    let (active, slots) = conditions_and_use(&room.room_state, owner_vk, now)?;
    Some(NoticeView {
        active,
        slots,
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

    let key = match CURRENT_ROOM.try_read() {
        Ok(current) => current.owner_key,
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            None
        }
    };
    let Some(key) = key else {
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

    // A dismissal that cannot be read is not guessed at: show nothing this
    // render and try again, rather than flash a dismissed notice.
    let dismissed = match DISMISSED.try_read() {
        Ok(d) => dismissed_for(&d, &key),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            return rsx! {};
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
    let held_bans = ROOMS
        .try_read()
        .ok()
        .and_then(|rooms| {
            rooms.map.get(&key).map(|r| {
                (
                    recent_bans(&r.room_state.provisional.bans, now).len(),
                    r.room_state.provisional.bans.len(),
                )
            })
        })
        .unwrap_or((0, 0));
    let slot_numbers = format!(
        "{}/{} {}/{}",
        view.slots.authors, view.slots.pool_cap, view.slots.messages, view.slots.quota
    );
    let active_names = view
        .active
        .iter()
        .map(|(c, _)| testid(*c))
        .collect::<Vec<_>>()
        .join(" ");
    let slots = view.slots;
    let is_owner = view.is_owner;
    let instances: HashMap<Condition, Instance> = view.active.iter().copied().collect();

    rsx! {
        // What holds right now, dismissed or not: lets a test (and a reader of the
        // DOM) tell "nothing holds" from "not rendered yet".
        div {
            hidden: true,
            "data-testid": "owner-notice-probe",
            "data-active": "{active_names}",
            "data-slots": "{slot_numbers}",
            "data-bans": "{held_bans.0}/{held_bans.1}",
        }
        if !shown.is_empty() {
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
                            onclick: {
                                let instance = instances.get(&c).copied().unwrap_or(0);
                                move |_| {
                                    crate::util::defer(move || {
                                        DISMISSED.with_mut(|all| {
                                            dismiss(all, key, c, instance);
                                        });
                                    });
                                }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::conversation::newcomer_ban::build_ban;
    use crate::public_join::{build_submission, check_admission_status};
    use dioxus::dioxus_core::{ScopeId, VirtualDom};
    use river_core::room_state::admission::{PowSolver, PowStep};
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::{AuthorizedMember, Member};
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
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

    fn newcomer_key(i: u8) -> SigningKey {
        SigningKey::from_bytes(&[40 + i; 32])
    }

    /// Newcomer `i` joins through the UI's own path with `texts` as messages
    /// stamped `at`, so the state is what the contract keeps.
    fn join(state: ChatRoomStateV1, i: u8, texts: &[&str], at: SystemTime) -> ChatRoomStateV1 {
        let owner_vk = owner().verifying_key();
        let sk = newcomer_key(i);
        let req = check_admission_status(&state, &owner_vk, &sk.verifying_key(), None, at)
            .expect("the room admits");
        let mut solver = PowSolver::new(&owner_vk, &sk.verifying_key(), &req, req.difficulty_bits);
        let entry = loop {
            if let PowStep::Found { nonce, .. } = solver.step(5_000) {
                break crate::public_join::entry_for_nonce(&owner_vk, &sk, nonce);
            }
        };
        let texts: Vec<String> = texts.iter().map(|t| t.to_string()).collect();
        crate::public_join::build_submission_many(
            &state, &owner_vk, &sk, &entry, &texts, "Visitor", at,
        )
        .expect("the newcomer is kept")
        .state_after
    }

    /// `n` newcomers with one message each, `ahead` from now.
    fn with_newcomers(mut state: ChatRoomStateV1, n: u8, ahead: u64) -> ChatRoomStateV1 {
        for i in 0..n {
            state = join(
                state,
                i,
                &["hello"],
                SystemTime::now() + Duration::from_secs(ahead + i as u64),
            );
        }
        state
    }

    fn use_of(state: &ChatRoomStateV1, p: &PublicRoomPolicy) -> SlotUse {
        slot_use(state, &owner().verifying_key(), p)
    }

    #[test]
    fn the_counts_gate_on_the_contracts_limits() {
        // Plenty of message quota (20), so only the pool can be at its limit.
        let p = policy(2, 20);
        let two = with_newcomers(room(PrivacyMode::Public, Some(p.clone()), 40), 2, 0);
        let u = use_of(&two, &p);
        assert_eq!((u.authors, u.pool_cap, u.quota), (2, 2, 20));
        assert_eq!(slots_full(&u), vec![Condition::PoolFull]);
        let one = with_newcomers(room(PrivacyMode::Public, Some(p.clone()), 40), 1, 0);
        assert_eq!(
            slots_full(&use_of(&one, &p)),
            vec![],
            "one short of the cap"
        );
        let none = room(PrivacyMode::Public, Some(p.clone()), 40);
        assert_eq!(slots_full(&use_of(&none, &p)), vec![]);
        // The quota: room for 10 newcomers but only 2 message slots.
        let q = policy(10, 2);
        let state = with_newcomers(room(PrivacyMode::Public, Some(q.clone()), 10), 2, 0);
        let u = use_of(&state, &q);
        assert_eq!((u.messages, u.quota, u.authors), (2, 2, 2));
        assert_eq!(slots_full(&u), vec![Condition::QuotaUsed]);
        let one = with_newcomers(room(PrivacyMode::Public, Some(q.clone()), 10), 1, 0);
        assert_eq!(slots_full(&use_of(&one, &q)), vec![], "one of two slots");
    }

    /// The point of the second question: slots in use by ordinary, recent
    /// messages do not turn a newcomer away (they push older messages out), so a
    /// busy room is not a notice. Slots held by messages dated ahead do.
    #[test]
    fn a_newcomer_is_turned_away_only_when_newer_messages_hold_the_slots() {
        let owner_vk = owner().verifying_key();
        let now = SystemTime::now();
        // Pool of 1, held by an ordinary newcomer's message sent a minute ago.
        let p = policy(1, 20);
        let busy = join(
            room(PrivacyMode::Public, Some(p.clone()), 40),
            0,
            &["hi"],
            now - Duration::from_secs(60),
        );
        assert_eq!(slots_full(&use_of(&busy, &p)), vec![Condition::PoolFull]);
        assert!(
            !would_turn_away(&busy, &owner_vk, now),
            "a newcomer's message is the newest: it displaces the old one"
        );
        assert_eq!(conditions(&busy, &owner_vk, now), vec![]);
        // The same pool held by a message dated an hour ahead: turned away.
        let held = join(
            room(PrivacyMode::Public, Some(p.clone()), 40),
            0,
            &["hi"],
            now + Duration::from_secs(3600),
        );
        assert!(would_turn_away(&held, &owner_vk, now));
        let found = conditions(&held, &owner_vk, now);
        assert_eq!(
            found.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
            vec![Condition::PoolFull]
        );
        // The quota in the same way: one message slot, held ahead / not.
        let q = policy(10, 1);
        let q_busy = join(
            room(PrivacyMode::Public, Some(q.clone()), 10),
            0,
            &["hi"],
            now - Duration::from_secs(60),
        );
        assert!(!would_turn_away(&q_busy, &owner_vk, now));
        let q_held = join(
            room(PrivacyMode::Public, Some(q), 10),
            0,
            &["hi"],
            now + Duration::from_secs(3600),
        );
        assert!(would_turn_away(&q_held, &owner_vk, now));
        assert_eq!(
            conditions(&q_held, &owner_vk, now)
                .iter()
                .map(|(c, _)| *c)
                .collect::<Vec<_>>(),
            vec![Condition::QuotaUsed]
        );
    }

    /// The answer is the contract's: it is the same `RoomFull` a real newcomer
    /// with a solved puzzle is given by `check_admission_status`.
    #[test]
    fn the_stand_in_agrees_with_a_real_newcomers_answer() {
        let owner_vk = owner().verifying_key();
        let now = SystemTime::now();
        let p = policy(1, 20);
        for (at, expected) in [
            (now - Duration::from_secs(60), false),
            (now + Duration::from_secs(3600), true),
        ] {
            let state = join(
                room(PrivacyMode::Public, Some(p.clone()), 40),
                0,
                &["hi"],
                at,
            );
            assert_eq!(would_turn_away(&state, &owner_vk, now), expected);
            // A real newcomer, with a real proof, joining at `now`.
            let sk = newcomer_key(9);
            let req =
                check_admission_status(&state, &owner_vk, &sk.verifying_key(), None, now).unwrap();
            let mut solver =
                PowSolver::new(&owner_vk, &sk.verifying_key(), &req, req.difficulty_bits);
            let entry = loop {
                if let PowStep::Found { nonce, .. } = solver.step(5_000) {
                    break crate::public_join::entry_for_nonce(&owner_vk, &sk, nonce);
                }
            };
            let real = build_submission(&state, &owner_vk, &sk, &entry, "me", "Real", now);
            assert_eq!(
                real.is_err(),
                expected,
                "the real join is refused exactly when the stand-in is"
            );
        }
    }

    #[test]
    fn one_newcomer_with_several_messages_is_one_author_and_many_messages() {
        let p = policy(2, 20);
        let now = SystemTime::now();
        let state = join(
            room(PrivacyMode::Public, Some(p.clone()), 40),
            0,
            &["a", "b"],
            now,
        );
        let u = use_of(&state, &p);
        assert_eq!((u.authors, u.messages), (1, 2), "not two authors");
    }

    #[test]
    fn members_and_the_owner_with_entries_are_not_newcomers() {
        let p = policy(2, 20);
        let owner = owner();
        let mut state = with_newcomers(room(PrivacyMode::Public, Some(p.clone()), 40), 2, 0);
        assert_eq!(use_of(&state, &p).authors, 2);
        // Newcomer 0 is invited (promoted): a member record, no longer a newcomer.
        state.members.members.push(AuthorizedMember::new(
            Member {
                owner_member_id: MemberId::from(&owner.verifying_key()),
                invited_by: MemberId::from(&owner.verifying_key()),
                member_vk: newcomer_key(0).verifying_key(),
            },
            &owner,
        ));
        let u = use_of(&state, &p);
        assert_eq!((u.authors, u.messages), (1, 1));
        // An entry under the owner's own key is not a newcomer either.
        let mut owned = state.clone();
        owned
            .provisional
            .entries
            .push(crate::public_join::entry_for_nonce(
                &owner.verifying_key(),
                &owner,
                0,
            ));
        // ... even when the owner has a message in the room.
        owned.recent_messages.messages.push(
            river_core::room_state::message::AuthorizedMessageV1::new(
                river_core::room_state::message::MessageV1 {
                    room_owner: MemberId::from(&owner.verifying_key()),
                    author: MemberId::from(&owner.verifying_key()),
                    time: SystemTime::now().into(),
                    content: river_core::room_state::message::RoomMessageBody::public(
                        "owner".to_string(),
                    ),
                },
                &owner,
            ),
        );
        assert_eq!(use_of(&owned, &p).authors, 1);
    }

    fn ban_of(target: u8, banner: &SigningKey, at: SystemTime) -> AuthorizedProvisionalBan {
        build_ban(
            &owner().verifying_key(),
            banner,
            MemberId::from(&SigningKey::from_bytes(&[70 + target; 32]).verifying_key()),
            at,
        )
    }

    /// One ban per target, `ago` seconds old (negative: ahead).
    fn bans(agos: &[i64], now: SystemTime) -> Vec<AuthorizedProvisionalBan> {
        let owner = owner();
        agos.iter()
            .enumerate()
            .map(|(i, ago)| {
                let at = if *ago >= 0 {
                    now - Duration::from_secs(*ago as u64)
                } else {
                    now + Duration::from_secs((-*ago) as u64)
                };
                ban_of(i as u8, &owner, at)
            })
            .collect()
    }

    #[test]
    fn a_ban_spike_is_three_in_ten_minutes() {
        let now = SystemTime::now();
        assert!(ban_spike(&bans(&[10, 60], now), now).is_none(), "N - 1");
        assert!(ban_spike(&bans(&[10, 60, 120], now), now).is_some(), "N");
        assert!(ban_spike(&bans(&[10, 60, 120, 300], now), now).is_some());
        assert!(ban_spike(&bans(&[0, 1, 599], now), now).is_some());
        assert!(
            ban_spike(&bans(&[10, 60, 600], now), now).is_some(),
            "exactly ten minutes old is inside"
        );
        assert!(ban_spike(&bans(&[10, 60, 601], now), now).is_none());
        assert!(ban_spike(&bans(&[700, 800, 900], now), now).is_none());
        assert_eq!(BAN_SPIKE_COUNT, 3);
        assert_eq!(BAN_SPIKE_WINDOW, Duration::from_secs(600));
    }

    /// Two bans of one newcomer (the owner's and a deputy's) are one newcomer.
    #[test]
    fn a_spike_counts_distinct_newcomers() {
        let now = SystemTime::now();
        let owner = owner();
        let deputy = SigningKey::from_bytes(&[60u8; 32]);
        let at = now - Duration::from_secs(30);
        let doubled = vec![
            ban_of(0, &owner, at),
            ban_of(0, &deputy, at), // the same target, another banner
            ban_of(1, &owner, at),
        ];
        assert_eq!(doubled.len(), 3);
        assert!(
            ban_spike(&doubled, now).is_none(),
            "two newcomers, not three"
        );
        let mut three = doubled;
        three.push(ban_of(2, &deputy, at));
        assert!(ban_spike(&three, now).is_some());
    }

    #[test]
    fn a_ban_dated_far_ahead_is_ignored() {
        let now = SystemTime::now();
        let skew = BAN_SKEW.as_secs() as i64;
        // Two recent and one an hour ahead: not a spike (it used to count forever).
        assert!(ban_spike(&bans(&[10, 60, -3600], now), now).is_none());
        // Within the skew allowance counts; beyond it does not.
        assert!(ban_spike(&bans(&[10, 60, -(skew - 1)], now), now).is_some());
        assert!(
            ban_spike(&bans(&[10, 60, -skew], now), now).is_some(),
            "exactly the allowance is inside"
        );
        assert!(ban_spike(&bans(&[10, 60, -(skew + 1)], now), now).is_none());
    }

    #[test]
    fn a_new_wave_is_a_new_instance_of_the_spike() {
        let now = SystemTime::now();
        let first = ban_spike(&bans(&[300, 301, 302], now), now).unwrap();
        // Another ban lands later: the spike is the same condition, a new instance.
        let mut more = bans(&[300, 301, 302], now);
        more.push(ban_of(7, &owner(), now - Duration::from_secs(5)));
        let second = ban_spike(&more, now).unwrap();
        assert_ne!(first, second);
        // The same bans, a moment later: the same instance.
        let later = now + Duration::from_secs(20);
        assert_eq!(Some(first), ban_spike(&bans(&[300, 301, 302], now), later));
    }

    #[test]
    fn nothing_holds_for_a_room_that_is_not_open() {
        let owner_vk = owner().verifying_key();
        let now = SystemTime::now();
        let closed = room(PrivacyMode::Public, None, 40);
        assert_eq!(conditions(&closed, &owner_vk, now), vec![]);
        // A policy on a private room is inert (the contract's `active_policy`).
        let p = policy(1, 20);
        let mut private = join(
            room(PrivacyMode::Public, Some(p.clone()), 40),
            0,
            &["hi"],
            now + Duration::from_secs(3600),
        );
        // The same room, open, does hold the condition (the positive control).
        assert_eq!(conditions(&private, &owner_vk, now).len(), 1);
        private.configuration = AuthorizedConfigurationV1::new(
            Configuration {
                privacy_mode: PrivacyMode::Private,
                ..private.configuration.configuration.clone()
            },
            &owner(),
        );
        assert_eq!(conditions(&private, &owner_vk, now), vec![]);
    }

    #[test]
    fn a_dismissal_is_for_one_instance_of_one_condition() {
        let mut dismissed = HashMap::new();
        dismissed.insert(Condition::PoolFull, 5u128);
        let both = [(Condition::PoolFull, 5), (Condition::BanSpike, 9)];
        assert_eq!(to_show(&both, &dismissed), vec![Condition::BanSpike]);
        // A new instance of the same condition is shown again, with no clearing.
        let again = [(Condition::PoolFull, 6)];
        assert_eq!(to_show(&again, &dismissed), vec![Condition::PoolFull]);
        // It still holds as dismissed: kept; it clears: forgotten.
        assert!(!forget_cleared(&mut dismissed, &both));
        assert!(forget_cleared(&mut dismissed, &[(Condition::BanSpike, 9)]));
        assert_eq!(
            to_show(&[(Condition::PoolFull, 5)], &dismissed),
            vec![Condition::PoolFull],
            "back after it cleared"
        );
    }

    /// Dismissals are kept per room: one room's does not hide another's. Through
    /// the real `DISMISSED` signal and the helpers the component reads and writes
    /// it with.
    #[test]
    fn dismissals_are_per_room() {
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            DISMISSED.with_mut(|all| all.clear());
            let a = owner().verifying_key();
            let b = SigningKey::from_bytes(&[4u8; 32]).verifying_key();
            DISMISSED.with_mut(|all| dismiss(all, a, Condition::PoolFull, 1));
            let active = [(Condition::PoolFull, 1)];
            let held = |k: &VerifyingKey| dismissed_for(&DISMISSED.read(), k);
            assert!(to_show(&active, &held(&a)).is_empty());
            assert_eq!(to_show(&active, &held(&b)), vec![Condition::PoolFull]);
            DISMISSED.with_mut(|all| all.clear());
        });
    }

    /// The pool's instance is who is in it AND when they last wrote: the same keys
    /// refilling the pool later (while the room was off screen) is a new instance.
    #[test]
    fn a_full_pool_has_an_instance_that_changes_when_it_refills() {
        let p = policy(1, 20);
        let now = SystemTime::now();
        let first = join(
            room(PrivacyMode::Public, Some(p.clone()), 40),
            0,
            &["hi"],
            now + Duration::from_secs(3600),
        );
        let again = use_of(&first, &p);
        assert_ne!(again.who, 0, "an instance is recorded");
        assert_eq!(use_of(&first, &p).who, again.who, "stable for one state");
        // The same newcomer, a later message: a refilled pool.
        let refilled = join(
            room(PrivacyMode::Public, Some(p.clone()), 40),
            0,
            &["hi"],
            now + Duration::from_secs(7200),
        );
        assert_ne!(use_of(&refilled, &p).who, again.who);
        // More messages from the same newcomer (a flood): the SAME instance, so it
        // cannot keep un-dismissing the notice.
        let flooded = join(
            room(PrivacyMode::Public, Some(p.clone()), 40),
            0,
            &["hi", "and again"],
            now + Duration::from_secs(3600),
        );
        let single = join(
            room(PrivacyMode::Public, Some(p.clone()), 40),
            0,
            &["hi"],
            now + Duration::from_secs(3600),
        );
        assert_eq!(use_of(&flooded, &p).who, use_of(&single, &p).who);
        // Someone else in the pool: another instance too.
        let other = join(
            room(PrivacyMode::Public, Some(p.clone()), 40),
            1,
            &["hi"],
            now + Duration::from_secs(3600),
        );
        assert_ne!(use_of(&other, &p).who, again.who);
    }

    /// A fixed stand-in key could be in the room or banned, and the contract then
    /// says `Provisional` or `Banned`, never `RoomFull`: the notice would stay
    /// hidden. The real check uses a fresh random key.
    #[test]
    fn a_stand_in_the_room_holds_or_has_banned_would_hide_the_notice() {
        let owner_vk = owner().verifying_key();
        let now = SystemTime::now();
        let p = policy(1, 20);
        let state = join(
            room(PrivacyMode::Public, Some(p), 40),
            0,
            &["hi"],
            now + Duration::from_secs(3600),
        );
        assert!(would_turn_away(&state, &owner_vk, now));
        // A key already in the room, and another already banned.
        let held = newcomer_key(0);
        let banned = SigningKey::from_bytes(&[0xee; 32]);
        let mut with_ban = state.clone();
        with_ban.provisional.bans.push(build_ban(
            &owner_vk,
            &owner(),
            MemberId::from(&banned.verifying_key()),
            now,
        ));
        assert!(
            !would_turn_away_as(&state, &owner_vk, now, &held),
            "held: Provisional"
        );
        assert!(
            !would_turn_away_as(&with_ban, &owner_vk, now, &banned),
            "banned: Banned"
        );
        // So the real check, with its own fresh key, is not fooled by either.
        assert!(would_turn_away(&with_ban, &owner_vk, now));
    }

    /// A slow clock puts ordinary messages a little ahead of "now": that is not a
    /// flood. The stand-in is dated `BAN_SKEW` ahead, so only messages beyond that
    /// turn a newcomer away.
    #[test]
    fn a_message_within_the_clock_skew_does_not_turn_a_newcomer_away() {
        let owner_vk = owner().verifying_key();
        let now = SystemTime::now();
        let p = policy(1, 20);
        let at = |ahead: Duration| {
            join(
                room(PrivacyMode::Public, Some(p.clone()), 40),
                0,
                &["hi"],
                now + ahead,
            )
        };
        assert!(!would_turn_away(
            &at(BAN_SKEW - Duration::from_secs(30)),
            &owner_vk,
            now
        ));
        assert!(would_turn_away(
            &at(BAN_SKEW + Duration::from_secs(30)),
            &owner_vk,
            now
        ));
    }

    fn room_data_for(
        state: ChatRoomStateV1,
        sk: Option<SigningKey>,
        vk: Option<VerifyingKey>,
    ) -> crate::room_data::RoomData {
        let owner_vk = owner().verifying_key();
        let mut data = crate::room_data::test_minimal_room_data(owner_vk);
        data.room_state = state;
        data.self_sk = sk;
        data.self_vk = vk;
        data
    }

    /// Owner with a key: the notice and the settings link. A deputy: the notice,
    /// no link. A key-less owner device, and an ordinary member: nothing.
    #[test]
    fn only_the_owner_with_a_key_and_a_deputy_get_a_view() {
        let owner = owner();
        let owner_vk = owner.verifying_key();
        let now = SystemTime::now();
        let p = policy(1, 20);
        let mut state = join(
            room(PrivacyMode::Public, Some(p), 40),
            0,
            &["hi"],
            now + Duration::from_secs(3600),
        );
        let deputy = SigningKey::from_bytes(&[61u8; 32]);
        let plain = SigningKey::from_bytes(&[62u8; 32]);
        for sk in [&deputy, &plain] {
            state.members.members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: MemberId::from(&owner_vk),
                    invited_by: MemberId::from(&owner_vk),
                    member_vk: sk.verifying_key(),
                },
                &owner,
            ));
        }
        let mut info = MemberInfo::new_public(MemberId::from(&owner_vk), 1, "o".into());
        info.deputies = vec![MemberId::from(&deputy.verifying_key())];
        state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new(info, &owner));

        let as_owner = view_of(
            &room_data_for(state.clone(), Some(owner.clone()), None),
            &owner_vk,
            now,
        )
        .expect("the owner");
        assert!(as_owner.is_owner);
        assert_eq!(as_owner.active.len(), 1);

        let as_deputy = view_of(
            &room_data_for(state.clone(), Some(deputy), None),
            &owner_vk,
            now,
        )
        .expect("a deputy who can sign");
        assert!(!as_deputy.is_owner, "a deputy gets no settings link");
        assert_eq!(as_deputy.active.len(), 1, "but sees the same condition");

        assert!(
            view_of(
                &room_data_for(state.clone(), None, Some(owner_vk)),
                &owner_vk,
                now
            )
            .is_none(),
            "an owner device with no key"
        );
        assert!(
            view_of(&room_data_for(state, Some(plain), None), &owner_vk, now).is_none(),
            "an ordinary member"
        );
    }

    /// The notice is mounted above the conversation, outside the message list, and
    /// the instance a dismissal records is the one on screen.
    #[test]
    fn the_notice_is_mounted_above_the_history_and_dismisses_the_instance_shown() {
        let conv = crate::util::strip_comments(include_str!("../conversation.rs"));
        let at_notice = conv.find("OwnerNewcomerNotice {}").expect("mounted");
        let at_history = conv.find("flex-1 min-h-0 relative").expect("history");
        assert!(at_notice < at_history, "above the message area");
        let src = crate::util::strip_comments(include_str!("owner_notice.rs"));
        let body = src
            .split("pub(crate) fn OwnerNewcomerNotice")
            .nth(1)
            .unwrap();
        let body = body.split("#[cfg(test)]").next().unwrap();
        let squashed: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(squashed.contains("dismiss(all, key, c, instance);"));
        assert!(
            squashed.contains("CURRENT_ROOM.try_read()"),
            "signal-safe read"
        );
    }
}
