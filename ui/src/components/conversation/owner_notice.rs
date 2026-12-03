//! A notice for the owner (and owner deputies who can ban newcomers) of an OPEN
//! room when it is under pressure from newcomers (launch gate 2):
//!
//! * newcomers are being turned away: the room would refuse the next newcomer as
//!   "room full" (see [`would_turn_away`]);
//! * newcomer bans spike: [`BAN_SPIKE_COUNT`] distinct newcomers banned within
//!   [`BAN_SPIKE_WINDOW`];
//! * newcomer turnover: more newcomers pushed out of the newcomer slots within
//!   [`TURNOVER_WINDOW`] than [`turnover_limit`] allows (see "Turnover" below).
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
//! newer oldest message; more messages from the same newcomers do not change it
//! until a newcomer passes its cap of `PROVISIONAL_MESSAGES_PER_AUTHOR` (2)
//! messages, when its oldest message drops and the instance moves, so messages
//! past the cap can bring the notice back), a spike by its newest ban.
//!
//! A flood of newcomers whose messages are dated at the current time is not
//! refused: each new message pushes the oldest newcomer out (the contract answers
//! `Pruned`, not `RoomFull`), so real newcomers can vanish before anyone reads
//! them. That is the turnover condition. Slots held by MEMBERS' future-dated
//! messages refuse newcomers (they are not newcomers' slots, but the quota is
//! shared) without a notice here unless the counts of newcomers' own messages
//! also reach the limits.
//!
//! **Turnover.** The UI only sees snapshots of the room, so it counts what it
//! observes change between them ([`TurnoverLog`]): a newcomer who was in the
//! slots at one snapshot and is gone at the next, and was neither banned nor
//! made a member, was pushed out. What is counted is DISTINCT newcomers pushed
//! out within [`TURNOVER_WINDOW`], per room, in memory, not departures: a
//! pushed-out newcomer rejoins with the entry it already holds, without a new
//! puzzle, so a few newcomers chatting in turn leave and rejoin many times, and
//! counting each departure would call six chatting newcomers a flood. Each new
//! key in a flood costs a solved puzzle; a rejoin does not.
//!
//! The condition starts when the count exceeds [`turnover_limit`] (twice the
//! room's newcomer capacity, at least [`TURNOVER_FLOOR`]) and lasts until the
//! count falls to half the limit, so a flood hovering at the limit does not keep
//! starting new instances. Its instance is the time it started. The capacity
//! ([`turnover_capacity`]) is the most newcomers the room can hold at once, each
//! with one message: `min(pool cap, message quota)`. Newcomers who each post
//! the two messages the contract lets one newcomer hold
//! (`PROVISIONAL_MESSAGES_PER_AUTHOR`) fill the quota at half that many, so the
//! room may hold fewer; taking the larger figure makes the limit higher, never
//! lower. With the defaults (8 newcomer slots, 10 newcomer message slots in a
//! 100-message window) the capacity is 8 (5 when each posts twice) and the
//! notice needs 17 different newcomers pushed out in 10 minutes: 17 keys, each
//! solving the puzzle, arriving within 10 minutes in a room that holds 5 to 8.
//! A newcomer also leaves when members' messages push their last message out of
//! the room's message window; that is still one newcomer, however often it
//! happens, so ordinary traffic stays far below the limit.
//!
//! The count is a lower bound. A newcomer who joins and is pushed out between
//! two snapshots is not seen. Snapshots are only taken while the notice renders,
//! that is while a conversation is on screen (every room is observed then, not
//! just the one shown): a hidden tab, a closed app or a screen with no room open
//! takes none, and what changed meanwhile arrives as one jump. Phantom
//! departures from such jumps are held down two ways: the first change after a
//! room's log starts (usually the network replacing the locally stored state at
//! startup) only sets the baseline, and one snapshot adds at most
//! [`MAX_PER_SNAPSHOT`] newcomers, so a tab returning from the background to a
//! changed pool does not see a flood on its own. A change to the room's
//! configuration (a new puzzle round, new limits) removes newcomers by the
//! owner's choice, so departures across it are not counted either. A flood that
//! holds the slots with the SAME keys, each posting again before it is pushed
//! out, only pushes out the real newcomers it displaces, and is seen only
//! through them.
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
    active_policy, AuthorizedProvisionalBan, PublicRoomPolicy, MAX_PROVISIONAL_CEILING,
};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};
use std::cell::RefCell;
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
    /// More newcomers were pushed out of the slots in [`TURNOVER_WINDOW`] than
    /// [`turnover_limit`].
    Turnover,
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
    /// full pool. More messages from the same newcomers leave it unchanged, until
    /// a newcomer passes its 2-message cap: its oldest message then drops, the
    /// oldest time changes, and the instance moves.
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

/// The window newcomers pushed out of the slots are counted in.
pub(crate) const TURNOVER_WINDOW: Duration = Duration::from_secs(10 * 60);
/// The least [`turnover_limit`]: a room with one or two newcomer slots would
/// otherwise call three or five ordinary newcomers in ten minutes a flood.
pub(crate) const TURNOVER_FLOOR: usize = 8;
/// Pushed-out newcomers kept per room: more than the largest limit (a capacity
/// of [`MAX_PROVISIONAL_CEILING`]), so the count can always pass it.
const MAX_DEPARTURES: usize = 64;
/// The most newcomers one snapshot may add to the count. A real flood arrives
/// one join per network update (an assumption about how updates arrive, not
/// something the UI can verify); a jump of several at once is treated as a
/// returning tab or a state replaced by the network, not evidence of a flood.
pub(crate) const MAX_PER_SNAPSHOT: usize = 2;
/// Newcomers remembered per room as in the slots. The contract holds at most
/// [`MAX_PROVISIONAL_CEILING`]; this only bounds memory if a state holds more.
const MAX_PRESENT: usize = 64;
const _: () = assert!(MAX_DEPARTURES > 2 * MAX_PROVISIONAL_CEILING as usize);
const _: () = assert!(MAX_PRESENT >= MAX_PROVISIONAL_CEILING as usize);

/// Newcomers the room can hold at once: the pool cap, and no more than the
/// message quota (each newcomer holds at least one message), at least 1. An
/// upper figure: newcomers who each hold the two messages one newcomer may hold
/// fill the quota at half as many (see the module docs).
pub(crate) fn turnover_capacity(state: &ChatRoomStateV1, policy: &PublicRoomPolicy) -> usize {
    policy
        .pool_cap()
        .min(policy.quota(state.configuration.configuration.max_recent_messages))
        .max(1)
}

/// Distinct newcomers pushed out within [`TURNOVER_WINDOW`] that the room may
/// see before the notice: twice its capacity, at least [`TURNOVER_FLOOR`]. The notice needs
/// MORE than this. Twice the capacity means the slots were emptied and refilled
/// by newcomers more than twice over in ten minutes.
pub(crate) fn turnover_limit(capacity: usize) -> usize {
    (2 * capacity).max(TURNOVER_FLOOR)
}

/// What [`TurnoverLog`] found at its last snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TurnoverStatus {
    /// Distinct newcomers seen pushed out within the window.
    pub(crate) pushed_out: usize,
    /// [`turnover_limit`] for the room.
    pub(crate) limit: usize,
    /// [`turnover_capacity`] for the room.
    pub(crate) capacity: usize,
    /// When the condition started, while it holds: its instance.
    pub(crate) onset: Option<Instance>,
}

/// One room's newcomer turnover, from the snapshots this client has seen.
#[derive(Clone, Debug, Default)]
pub(crate) struct TurnoverLog {
    /// The newcomers in the slots at the last snapshot.
    present: HashSet<MemberId>,
    /// The configuration version of the last snapshot; `None` before the first.
    config_version: Option<u32>,
    /// Each newcomer pushed out, with when its latest departure was seen.
    departures: HashMap<MemberId, SystemTime>,
    /// Whether the present set has changed once since the log started: that
    /// first change only sets the baseline.
    settled: bool,
    status: TurnoverStatus,
}

impl TurnoverLog {
    /// Take a snapshot of `state` at `now`. A newcomer in the last snapshot who
    /// is not in this one, and is not banned and not a member, was pushed out;
    /// at most [`MAX_PER_SNAPSHOT`] are counted per snapshot. The first
    /// snapshot, the first change after it, and a snapshot under a different
    /// configuration version only set the baseline.
    pub(crate) fn observe(
        &mut self,
        state: &ChatRoomStateV1,
        owner_vk: &VerifyingKey,
        now: SystemTime,
    ) {
        let config = &state.configuration.configuration;
        let Some(policy) = active_policy(config) else {
            *self = TurnoverLog::default();
            return;
        };
        let owner = MemberId::from(owner_vk);
        let members = state.members.members_by_member_id();
        let present: HashSet<MemberId> = state
            .provisional
            .entries
            .iter()
            .map(|e| MemberId::from(&e.provisional.member_vk))
            .filter(|id| *id != owner && !members.contains_key(id))
            .take(MAX_PRESENT)
            .collect();
        if self.config_version == Some(config.configuration_version)
            && present != self.present
            && !std::mem::replace(&mut self.settled, true)
        {
            // The first change since the log started: a baseline, not departures.
        } else if self.config_version == Some(config.configuration_version) {
            let banned: HashSet<MemberId> = state
                .provisional
                .bans
                .iter()
                .map(|b| b.ban.target)
                .chain(state.bans.0.iter().map(|b| b.ban.banned_user))
                .collect();
            let mut gone: Vec<MemberId> = self
                .present
                .iter()
                .filter(|id| {
                    !present.contains(id) && !banned.contains(id) && !members.contains_key(id)
                })
                .copied()
                .collect();
            gone.sort_unstable();
            for id in gone.into_iter().take(MAX_PER_SNAPSHOT) {
                self.departures.insert(id, now);
            }
        }
        self.present = present;
        self.config_version = Some(config.configuration_version);
        self.departures.retain(|_, at| {
            now.duration_since(*at)
                .is_ok_and(|age| age <= TURNOVER_WINDOW)
        });
        while self.departures.len() > MAX_DEPARTURES {
            let oldest = self
                .departures
                .iter()
                .min_by_key(|(id, at)| (**at, **id))
                .map(|(id, _)| *id);
            match oldest {
                Some(id) => self.departures.remove(&id),
                None => break,
            };
        }
        let capacity = turnover_capacity(state, policy);
        let limit = turnover_limit(capacity);
        let pushed_out = self.departures.len();
        let onset = if pushed_out > limit {
            self.status.onset.or_else(|| {
                Some(
                    now.duration_since(SystemTime::UNIX_EPOCH)
                        .map_or(0, |d| d.as_nanos()),
                )
            })
        } else if pushed_out <= limit / 2 {
            None
        } else {
            self.status.onset
        };
        self.status = TurnoverStatus {
            pushed_out,
            limit,
            capacity,
            onset,
        };
    }

    pub(crate) fn status(&self) -> TurnoverStatus {
        self.status
    }
}

/// Every room's [`TurnoverLog`], by owner key.
pub(crate) type TurnoverLogs = HashMap<VerifyingKey, TurnoverLog>;

/// Take a snapshot of every open room in `rooms`; forget the rooms that are gone
/// or not open, so the map holds no more rooms than the client does.
pub(crate) fn observe_rooms<'a>(
    logs: &mut TurnoverLogs,
    rooms: impl IntoIterator<Item = (&'a VerifyingKey, &'a ChatRoomStateV1)>,
    now: SystemTime,
) {
    let mut open = HashSet::new();
    for (key, state) in rooms {
        if active_policy(&state.configuration.configuration).is_some() {
            logs.entry(*key).or_default().observe(state, key, now);
            open.insert(*key);
        }
    }
    logs.retain(|key, _| open.contains(key));
}

thread_local! {
    /// The turnover logs. Not a signal: they are written while the notice
    /// renders, and nothing renders from them but the notice itself, which reads
    /// them right after. Memory only.
    pub(crate) static TURNOVER: RefCell<TurnoverLogs> = RefCell::new(HashMap::new());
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

fn line(c: Condition, u: &SlotUse, t: &TurnoverStatus) -> String {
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
        Condition::Turnover => format!(
            "At least {} different newcomers were pushed out of the room's {} newcomer slots \
             by newer messages in the last {} minutes. A flood of newcomers may be pushing real \
             newcomers out before anyone reads them.",
            t.pushed_out,
            t.capacity,
            TURNOVER_WINDOW.as_secs() / 60
        ),
    }
}

fn testid(c: Condition) -> &'static str {
    match c {
        Condition::PoolFull => "owner-notice-pool-full",
        Condition::QuotaUsed => "owner-notice-quota-used",
        Condition::BanSpike => "owner-notice-ban-spike",
        Condition::Turnover => "owner-notice-turnover",
    }
}

/// What the notice needs to draw itself.
#[derive(Clone, PartialEq)]
pub(crate) struct NoticeView {
    pub(crate) active: Vec<(Condition, Instance)>,
    pub(crate) slots: SlotUse,
    pub(crate) turnover: TurnoverStatus,
    /// The reader holds the owner key: the one who can change the settings.
    pub(crate) is_owner: bool,
}

/// The view for a reader: `None` unless the reader is the owner with a key on this
/// device, or an owner deputy who can sign newcomer bans from it. `turnover` is
/// the room's [`TurnoverLog`] status, when the client has one.
pub(crate) fn view_of(
    room: &crate::room_data::RoomData,
    owner_vk: &VerifyingKey,
    now: SystemTime,
    turnover: Option<TurnoverStatus>,
) -> Option<NoticeView> {
    ban_context_for(room, owner_vk)?;
    let (mut active, slots) = conditions_and_use(&room.room_state, owner_vk, now)?;
    let turnover = turnover.unwrap_or_default();
    if let Some(instance) = turnover.onset {
        active.push((Condition::Turnover, instance));
    }
    Some(NoticeView {
        active,
        slots,
        turnover,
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
        Ok(rooms) => {
            // A snapshot of every open room for the turnover count (no signal
            // is written), then the status of this one.
            let turnover = TURNOVER.with(|logs| {
                let mut logs = logs.borrow_mut();
                observe_rooms(
                    &mut logs,
                    rooms.map.iter().map(|(k, r)| (k, &r.room_state)),
                    now,
                );
                logs.get(&key).map(TurnoverLog::status)
            });
            rooms
                .map
                .get(&key)
                .and_then(|room| view_of(room, &key, now, turnover))
        }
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
    let turnover = view.turnover;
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
            "data-turnover": "{turnover.pushed_out}/{turnover.limit}",
        }
        if !shown.is_empty() {
            div {
                "data-testid": "owner-newcomer-notice",
                role: "status",
                class: "mx-3 mt-2 p-3 rounded-xl border border-border bg-surface text-sm text-text",
                for c in shown {
                    div { key: "{testid(c)}", class: "flex items-start gap-2 mb-1",
                        p { "data-testid": testid(c), class: "flex-1", {line(c, &slots, &turnover)} }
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
            None,
        )
        .expect("the owner");
        assert!(as_owner.is_owner);
        assert_eq!(as_owner.active.len(), 1);

        let as_deputy = view_of(
            &room_data_for(state.clone(), Some(deputy), None),
            &owner_vk,
            now,
            None,
        )
        .expect("a deputy who can sign");
        assert!(!as_deputy.is_owner, "a deputy gets no settings link");
        assert_eq!(as_deputy.active.len(), 1, "but sees the same condition");

        assert!(
            view_of(
                &room_data_for(state.clone(), None, Some(owner_vk)),
                &owner_vk,
                now,
                None
            )
            .is_none(),
            "an owner device with no key"
        );
        assert!(
            view_of(
                &room_data_for(state, Some(plain), None),
                &owner_vk,
                now,
                None
            )
            .is_none(),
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

    // --- turnover -------------------------------------------------------------

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Newcomers `from..to` join one by one, a second apart from `t0`, and the
    /// log takes a snapshot after each, as the notice does on every room update.
    fn flood(
        log: &mut TurnoverLog,
        mut state: ChatRoomStateV1,
        from: u8,
        to: u8,
        t0: SystemTime,
    ) -> ChatRoomStateV1 {
        let owner_vk = owner().verifying_key();
        for i in from..to {
            let at = t0 + secs((i - from) as u64);
            state = join(state, i, &["hi"], at);
            log.observe(&state, &owner_vk, at);
        }
        state
    }

    /// A room with `pool` newcomer slots and plenty of message slots, and a log
    /// with its first snapshot.
    fn open_room(pool: u32) -> (ChatRoomStateV1, TurnoverLog) {
        let state = room(PrivacyMode::Public, Some(policy(pool, 40)), 100);
        let mut log = TurnoverLog::default();
        log.observe(&state, &owner().verifying_key(), SystemTime::now());
        (state, log)
    }

    #[test]
    fn the_turnover_limit_is_twice_the_capacity_and_at_least_the_floor() {
        assert_eq!(TURNOVER_FLOOR, 8);
        assert_eq!(TURNOVER_WINDOW, secs(600));
        assert_eq!(turnover_limit(8), 16);
        assert_eq!(turnover_limit(24), 48);
        assert_eq!(turnover_limit(4), 8);
        assert_eq!(turnover_limit(1), 8, "the floor");
        // The defaults a room gets when opened: 8 slots, 10 message slots of 100.
        let d = crate::util::open_admission::default_policy(100, 1);
        let state = room(PrivacyMode::Public, Some(d.clone()), 100);
        assert_eq!(turnover_capacity(&state, &d), 8);
        assert_eq!(turnover_limit(turnover_capacity(&state, &d)), 16);
        // Fewer message slots than newcomer slots: the messages bound it.
        let q = policy(8, 3);
        let state = room(PrivacyMode::Public, Some(q.clone()), 100);
        assert_eq!(turnover_capacity(&state, &q), 3);
        // No message slots at all (a window of 1): still a capacity of 1.
        let state = room(PrivacyMode::Public, Some(q.clone()), 1);
        assert_eq!(q.quota(1), 0);
        assert_eq!(turnover_capacity(&state, &q), 1);
    }

    /// Two slots, so a limit of 8 (the floor): eight pushed out is not the
    /// condition, nine is. The first two joins fill the slots and push nobody.
    #[test]
    fn turnover_holds_only_above_the_limit() {
        let (state, mut log) = open_room(2);
        let t0 = SystemTime::now();
        let state = flood(&mut log, state, 0, 2, t0);
        assert_eq!(
            log.status().pushed_out,
            0,
            "filling the slots pushes nobody"
        );
        let state = flood(&mut log, state, 2, 10, t0 + secs(2));
        let s = log.status();
        assert_eq!((s.pushed_out, s.limit, s.capacity), (8, 8, 2));
        assert_eq!(s.onset, None, "at the limit");
        flood(&mut log, state, 10, 11, t0 + secs(10));
        let s = log.status();
        assert_eq!(s.pushed_out, 9);
        assert!(s.onset.is_some(), "one above the limit");
    }

    #[test]
    fn pushed_out_newcomers_age_out_of_the_window() {
        let owner_vk = owner().verifying_key();
        let (state, mut log) = open_room(2);
        let t0 = SystemTime::now();
        let state = flood(&mut log, state, 0, 12, t0);
        assert_eq!(log.status().pushed_out, 10);
        assert!(log.status().onset.is_some());
        // The newest departure was seen at t0 + 11 s, the oldest at t0 + 2 s.
        log.observe(&state, &owner_vk, t0 + secs(2) + TURNOVER_WINDOW);
        assert_eq!(log.status().pushed_out, 10, "exactly the window is inside");
        log.observe(&state, &owner_vk, t0 + secs(3) + TURNOVER_WINDOW);
        assert_eq!(log.status().pushed_out, 9);
        log.observe(&state, &owner_vk, t0 + secs(12) + TURNOVER_WINDOW);
        let s = log.status();
        assert_eq!(s.pushed_out, 0);
        assert_eq!(s.onset, None, "it went away by itself");
    }

    /// One instance per flood: more departures while it holds keep the instance
    /// (so a dismissal stays), a dip that does not reach half the limit keeps it
    /// too, and a new flood after it calmed down is a new one.
    #[test]
    fn a_flood_is_one_instance_until_it_calms_down() {
        let owner_vk = owner().verifying_key();
        let (state, mut log) = open_room(2);
        let t0 = SystemTime::now();
        let state = flood(&mut log, state, 0, 11, t0);
        let first = log.status().onset.expect("a flood");
        let mut dismissed = HashMap::new();
        dismissed.insert(Condition::Turnover, first);
        let state = flood(&mut log, state, 11, 20, t0 + secs(11));
        assert_eq!(log.status().pushed_out, 18);
        assert_eq!(log.status().onset, Some(first), "the same flood");
        let active = [(Condition::Turnover, log.status().onset.unwrap())];
        assert!(to_show(&active, &dismissed).is_empty(), "stays dismissed");
        // Departures seen at t0 + 2..=19 s. At t0 + 13 s + window, 7 remain
        // (13..=19): under the limit of 8 but over half of it, so it still holds.
        log.observe(&state, &owner_vk, t0 + secs(13) + TURNOVER_WINDOW);
        assert_eq!(log.status().pushed_out, 7);
        assert_eq!(log.status().onset, Some(first), "not calm yet");
        // 4 remain (16..=19): half the limit, calm.
        log.observe(&state, &owner_vk, t0 + secs(16) + TURNOVER_WINDOW);
        assert_eq!(log.status().pushed_out, 4);
        assert_eq!(log.status().onset, None, "calm");
        assert!(
            forget_cleared(&mut dismissed, &[]),
            "its dismissal is forgotten"
        );
        // A new flood: a new instance, shown again.
        let t1 = t0 + secs(30) + TURNOVER_WINDOW;
        flood(&mut log, state, 20, 30, t1);
        let second = log.status().onset.expect("a second flood");
        assert_ne!(second, first);
        dismissed.insert(Condition::Turnover, first);
        assert_eq!(
            to_show(&[(Condition::Turnover, second)], &dismissed),
            vec![Condition::Turnover]
        );
    }

    /// A newcomer the owner banned or made a member did not get pushed out.
    #[test]
    fn banned_and_promoted_newcomers_are_not_pushed_out() {
        let owner = owner();
        let owner_vk = owner.verifying_key();
        let now = SystemTime::now();
        let (state, mut log) = open_room(4);
        let state = flood(&mut log, state, 0, 3, now);
        let gone = |state: &ChatRoomStateV1, i: u8| {
            let mut s = state.clone();
            let id = MemberId::from(&newcomer_key(i).verifying_key());
            s.provisional
                .entries
                .retain(|e| MemberId::from(&e.provisional.member_vk) != id);
            (s, id)
        };
        // Positive control: simply gone is pushed out.
        let mut control = log.clone();
        control.observe(&gone(&state, 0).0, &owner_vk, now + secs(5));
        assert_eq!(control.status().pushed_out, 1);
        // Gone with a provisional ban.
        let (mut banned, id) = gone(&state, 0);
        banned
            .provisional
            .bans
            .push(build_ban(&owner_vk, &owner, id, now));
        let mut l = log.clone();
        l.observe(&banned, &owner_vk, now + secs(5));
        assert_eq!(l.status().pushed_out, 0, "provisional ban");
        // Gone with a room ban.
        let (mut room_banned, id) = gone(&state, 1);
        room_banned
            .bans
            .0
            .push(river_core::room_state::ban::AuthorizedUserBan::new(
                river_core::room_state::ban::UserBan {
                    owner_member_id: MemberId::from(&owner_vk),
                    banned_at: now.into(),
                    banned_user: id,
                },
                MemberId::from(&owner_vk),
                &owner,
            ));
        let mut l = log.clone();
        l.observe(&room_banned, &owner_vk, now + secs(5));
        assert_eq!(l.status().pushed_out, 0, "room ban");
        // Made a member (the entry may even stay).
        let mut promoted = state.clone();
        promoted.members.members.push(AuthorizedMember::new(
            Member {
                owner_member_id: MemberId::from(&owner_vk),
                invited_by: MemberId::from(&owner_vk),
                member_vk: newcomer_key(2).verifying_key(),
            },
            &owner,
        ));
        let mut l = log.clone();
        l.observe(&promoted, &owner_vk, now + secs(5));
        assert_eq!(l.status().pushed_out, 0, "promoted");
    }

    /// A new puzzle round or new limits remove newcomers by the owner's choice.
    #[test]
    fn departures_across_a_configuration_change_are_not_counted() {
        let owner = owner();
        let owner_vk = owner.verifying_key();
        let now = SystemTime::now();
        let (state, mut log) = open_room(4);
        let state = flood(&mut log, state, 0, 3, now);
        let bump = |s: &ChatRoomStateV1| {
            let mut s = s.clone();
            let mut config = s.configuration.configuration.clone();
            config.configuration_version += 1;
            s.configuration = AuthorizedConfigurationV1::new(config, &owner);
            s
        };
        let mut emptied = state.clone();
        emptied.provisional.entries.clear();
        // Control: the same emptying, same configuration (two of three: the
        // per-snapshot cap).
        let mut control = log.clone();
        control.observe(&emptied, &owner_vk, now + secs(5));
        assert_eq!(control.status().pushed_out, 2);
        let mut l = log.clone();
        l.observe(&bump(&emptied), &owner_vk, now + secs(5));
        assert_eq!(l.status().pushed_out, 0);
        // Counting resumes under the new version: the same snapshot again adds
        // nothing, and a newcomer leaving afterwards counts.
        let bumped = bump(&state);
        log.observe(&bumped, &owner_vk, now + secs(5));
        log.observe(&bumped, &owner_vk, now + secs(6));
        assert_eq!(log.status().pushed_out, 0, "a second same-version snapshot");
        let mut one_gone = bumped.clone();
        one_gone.provisional.entries.pop();
        log.observe(&one_gone, &owner_vk, now + secs(7));
        assert_eq!(log.status().pushed_out, 1, "counting resumed");
    }

    /// The owner's raid controls, as the room settings apply them: the edited
    /// configuration signed at the next version and merged with the contract's
    /// own `apply_delta`. Whatever newcomers that removes, none counts.
    #[test]
    fn the_raid_controls_push_nobody_out() {
        use crate::util::open_admission::{make_harder_to, new_round};
        use freenet_scaffold::ComposableState;
        use river_core::room_state::ChatRoomStateV1Delta;
        let owner = owner();
        let owner_vk = owner.verifying_key();
        let now = SystemTime::now();
        type Edit = fn(&mut Configuration) -> Result<(), &'static str>;
        let edits: [(&str, Edit); 2] = [
            ("new round", |c| new_round(c, || 77)),
            ("make harder", |c| make_harder_to(c, 12, || 78)),
        ];
        for (name, edit) in edits {
            let (state, mut log) = open_room(4);
            let state = flood(&mut log, state, 0, 4, now);
            let mut config = state.configuration.configuration.clone();
            edit(&mut config).expect(name);
            config.configuration_version += 1;
            let mut after = state.clone();
            ComposableState::apply_delta(
                &mut after,
                &state,
                &ChatRoomParametersV1 { owner: owner_vk },
                &Some(ChatRoomStateV1Delta {
                    configuration: Some(AuthorizedConfigurationV1::new(config, &owner)),
                    ..Default::default()
                }),
            )
            .expect(name);
            assert!(
                after.provisional.entries.len() < state.provisional.entries.len(),
                "{name} removed newcomers (else this test shows nothing)"
            );
            log.observe(&after, &owner_vk, now + secs(10));
            assert_eq!(log.status().pushed_out, 0, "{name}");
        }
    }

    /// One snapshot adds at most `MAX_PER_SNAPSHOT`, and the log holds at most
    /// `MAX_PRESENT` newcomers and `MAX_DEPARTURES` pushed out, whatever a
    /// state holds.
    #[test]
    fn a_log_is_bounded() {
        let owner_vk = owner().verifying_key();
        let now = SystemTime::now();
        let entry = |n: u32| {
            let mut seed = [0x91; 32];
            seed[..4].copy_from_slice(&n.to_le_bytes());
            crate::public_join::entry_for_nonce(&owner_vk, &SigningKey::from_bytes(&seed), 0)
        };
        let (base, mut log) = open_room(4);
        let mut big = base.clone();
        big.provisional.entries = (0..200).map(entry).collect();
        log.observe(&big, &owner_vk, now);
        assert_eq!(log.present.len(), MAX_PRESENT);
        assert_eq!(log.status().pushed_out, 0, "the first change only settles");
        log.observe(&base, &owner_vk, now);
        assert_eq!(
            log.status().pushed_out,
            MAX_PER_SNAPSHOT,
            "64 gone, 2 counted"
        );
        // Many distinct newcomers, two at a time.
        for r in 0..60u32 {
            let mut pair = base.clone();
            pair.provisional.entries = vec![entry(1000 + 2 * r), entry(1001 + 2 * r)];
            log.observe(&pair, &owner_vk, now + secs(1));
            log.observe(&base, &owner_vk, now + secs(1));
            assert!(log.departures.len() <= MAX_DEPARTURES);
        }
        assert_eq!(log.departures.len(), MAX_DEPARTURES, "reached the bound");
    }

    /// At startup the first snapshot is often the locally stored room, which
    /// the network then replaces: that first change is a baseline, not newcomers
    /// pushed out. Counting starts with the change after it.
    #[test]
    fn the_first_change_after_start_is_a_baseline() {
        let owner_vk = owner().verifying_key();
        let now = SystemTime::now();
        let stored = with_newcomers(room(PrivacyMode::Public, Some(policy(4, 40)), 100), 3, 0);
        let drop = |s: &ChatRoomStateV1, n: usize| {
            let mut s = s.clone();
            s.provisional
                .entries
                .truncate(s.provisional.entries.len() - n);
            s
        };
        let mut log = TurnoverLog::default();
        log.observe(&stored, &owner_vk, now);
        log.observe(&drop(&stored, 1), &owner_vk, now + secs(1));
        assert_eq!(
            log.status().pushed_out,
            0,
            "the network's copy replaced ours"
        );
        log.observe(&drop(&stored, 2), &owner_vk, now + secs(2));
        assert_eq!(log.status().pushed_out, 1, "then counting starts");
    }

    /// The review's case: six newcomers chatting in turn, each posting the two
    /// messages one newcomer may hold, so five fit and each post pushes the
    /// oldest out, and a real newcomer rejoins on its next post without a new puzzle
    /// (this test's `join` helper solves one on every call, to build a valid entry). Many
    /// departures, six newcomers: not a flood.
    #[test]
    fn newcomers_chatting_in_turn_are_not_a_flood() {
        let owner_vk = owner().verifying_key();
        let p = policy(8, 10); // the default slots: 8 newcomers, 10 messages
        let mut state = room(PrivacyMode::Public, Some(p.clone()), 100);
        assert_eq!(turnover_capacity(&state, &p), 8);
        let mut log = TurnoverLog::default();
        let t0 = SystemTime::now();
        log.observe(&state, &owner_vk, t0);
        let mut left = 0;
        for r in 0..30u8 {
            let at = t0 + secs(r as u64);
            let before = log.present.len();
            state = join(state, r % 6, &["a", "b"], at);
            log.observe(&state, &owner_vk, at);
            if log.present.len() <= before {
                left += 1;
            }
        }
        assert!(left >= 20, "they kept leaving and rejoining: {left}");
        assert_eq!(log.status().pushed_out, 6, "six newcomers");
        assert_eq!(log.status().onset, None);
    }

    /// Logs are per room; a room that closes or leaves the list is forgotten.
    #[test]
    fn turnover_logs_are_per_room() {
        let owner_vk = owner().verifying_key();
        let other = SigningKey::from_bytes(&[4u8; 32]).verifying_key();
        let t0 = SystemTime::now();
        let quiet = room(PrivacyMode::Public, Some(policy(2, 40)), 100);
        let mut busy = quiet.clone();
        let mut logs = TurnoverLogs::new();
        observe_rooms(&mut logs, [(&owner_vk, &busy), (&other, &quiet)], t0);
        for i in 0..11u8 {
            let at = t0 + secs(i as u64);
            busy = join(busy, i, &["hi"], at);
            observe_rooms(&mut logs, [(&owner_vk, &busy), (&other, &quiet)], at);
        }
        assert!(logs[&owner_vk].status().onset.is_some());
        assert_eq!(
            logs[&other].status(),
            TurnoverStatus {
                pushed_out: 0,
                limit: 8,
                capacity: 2,
                onset: None
            }
        );
        // The busy room closes: forgotten, and the other kept.
        let closed = room(PrivacyMode::Public, None, 100);
        observe_rooms(
            &mut logs,
            [(&owner_vk, &closed), (&other, &quiet)],
            t0 + secs(20),
        );
        assert!(!logs.contains_key(&owner_vk));
        assert!(logs.contains_key(&other));
        // The other leaves the list: forgotten.
        observe_rooms(&mut logs, [(&owner_vk, &closed)], t0 + secs(21));
        assert!(logs.is_empty());
    }

    /// The owner and a deputy get the turnover condition; a member gets no view.
    #[test]
    fn turnover_shows_to_the_owner_and_a_deputy_only() {
        let owner = owner();
        let owner_vk = owner.verifying_key();
        let now = SystemTime::now();
        let mut state = room(PrivacyMode::Public, Some(policy(2, 40)), 100);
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
        let flooding = TurnoverStatus {
            pushed_out: 9,
            limit: 8,
            capacity: 2,
            onset: Some(77),
        };
        let conds = |sk: SigningKey, t: Option<TurnoverStatus>| {
            view_of(
                &room_data_for(state.clone(), Some(sk), None),
                &owner_vk,
                now,
                t,
            )
            .map(|v| v.active)
        };
        let turnover = Some(vec![(Condition::Turnover, 77)]);
        assert_eq!(conds(owner.clone(), Some(flooding)), turnover);
        assert_eq!(conds(deputy.clone(), Some(flooding)), turnover);
        assert_eq!(conds(plain, Some(flooding)), None, "a member");
        let calm = TurnoverStatus {
            onset: None,
            ..flooding
        };
        assert_eq!(conds(owner, Some(calm)), Some(vec![]), "not while calm");
        assert_eq!(conds(deputy, None), Some(vec![]), "no log yet");
        assert!(line(
            Condition::Turnover,
            &use_of(&state, &policy(2, 40)),
            &flooding
        )
        .starts_with(
            "At least 9 different newcomers were pushed out of the room's 2 newcomer slots"
        ));
    }
}
