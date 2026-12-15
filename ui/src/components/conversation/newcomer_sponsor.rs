//! Sponsoring a newcomer with one click (freenet/river#1222).
//!
//! A newcomer (a provisional member, admitted by proof of work and not invited)
//! carries a "new" marker on their name in the members panel and on their
//! messages. For a reader who can sponsor (the owner or a full member, with a
//! key on this device) that marker IS the Sponsor control: one click or tap, or
//! Enter or Space on it, signs an ordinary member record for the newcomer's
//! key and applies it, with no dialog. For anyone else it stays a plain label.
//!
//! In the members panel's waiting list (`explicit: true`), each sponsorable
//! newcomer instead gets an explicit "Sponsor" button (switching to
//! "Sponsoring…" and "Retry" as the sponsorship settles), and when the room is
//! nearly full (90%+) or the row is inert the explicit button is omitted so the
//! waiting-list help line explains why nobody can be sponsored.
//!
//! Who may sponsor whom, and the delta, come from
//! `river_core::room_state::admission::sponsor`, the same code the desktop
//! app calls (riverctl's `member sponsor` has a copy pinned to it by a test).
//!
//! A click signs and applies the record at once, with no Undo: Ian decided the
//! old 5 s Undo window was over-cautious. A toast "Sponsoring NAME..." shows
//! while the click is taken; a second click or a repeated Enter on the marker
//! while the first is under way does nothing (`claim`).
//!
//! The record is applied to the local room, as every other room change is, and
//! synced in the background. The marker then shows
//! "sending…". A sponsorship's wait may end only after the UPDATE carrying its
//! record went out (the entry is marked "sent"); from then on any UPDATE reply
//! or error for the room, leaving the room, or [`SPONSOR_CAP_MS`] ends it. A
//! reply names a contract, not a request, so it is not an acknowledgment of
//! this record (it may answer another UPDATE of the room, and the contract may
//! have skipped the record): the toast says "Sponsored X." and no more. If the
//! mark arrives after the reply (a contended read delays it), the entry ends at
//! the next reply or at the cap, which is acceptable.
//!
//! After an error or the cap the marker stays a "new · retry" control until it
//! is retried, the retry succeeds, or the reader leaves the room, so a later
//! toast cannot hide the failure; the toast offers Retry too. The page cannot
//! tell from the room that the person stopped being a newcomer (our own local
//! apply already made them a member), so a Retry for someone banned since is
//! refused by the preflight, says why, and clears the marker. Several outcomes
//! close together are one toast.
//!
//! Retry is a second action, not a continuation of the first: when the room
//! still holds the record it sends that record again at once; when the room no
//! longer holds it, Retry sponsors again from the start and signs at once.

use crate::components::app::{mark_needs_sync, CURRENT_ROOM, ROOMS};
use crate::components::toast::{show_toast, ToastAction};
use dioxus::logger::tracing::{info, warn};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_scaffold::ComposableState;
use river_core::room_state::admission::sponsor::{self, SponsorOffer};
use river_core::room_state::member::MemberId;
use river_core::room_state::ChatRoomParametersV1;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

/// What a newcomer's marker is for this reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum MarkerMode {
    /// A label only: the reader cannot sponsor (a newcomer, a reader with no
    /// key here), or this newcomer cannot be sponsored (more than one entry for
    /// the id, banned).
    #[default]
    Inert,
    /// The reader could sponsor, but the room holds 90% or more of
    /// `max_members`: a label whose tooltip says why.
    NearlyFull { held: usize, max: usize },
    /// One click sponsors.
    Sponsor,
}

/// What the "new" marker says when it is a plain label.
pub(crate) const INERT_TOOLTIP: &str =
    "New member: joined without an invitation, so they're limited until a member sponsors them.";
/// What it says when one click sponsors.
pub(crate) const SPONSOR_TOOLTIP: &str = "New member: joined without an invitation, so they're limited until a member sponsors them. Click this tag to sponsor them.";
/// What the explicit Sponsor button in the waiting list says.
pub(crate) const WAITING_SPONSOR_TOOLTIP: &str = "New member: joined without an invitation, so they're limited until a member sponsors them. Click to sponsor them.";

/// The tooltip of a marker the room is too full to act on.
pub(crate) fn nearly_full_tooltip(held: usize, max: usize) -> String {
    format!("New. {}", sponsor::nearly_full_text(held, max))
}

/// The marker's tooltip (`title`) for `mode`.
pub(crate) fn tooltip(mode: MarkerMode) -> String {
    match mode {
        MarkerMode::Inert => INERT_TOOLTIP.to_string(),
        MarkerMode::NearlyFull { held, max } => nearly_full_tooltip(held, max),
        MarkerMode::Sponsor => SPONSOR_TOOLTIP.to_string(),
    }
}

/// The marker's accessible name: what it is and, when it acts, what it does.
pub(crate) fn aria_label(mode: MarkerMode, name: &str, pending: bool) -> String {
    if pending {
        return format!("Sponsoring {name}");
    }
    match mode {
        MarkerMode::Sponsor => format!("Sponsor {name} as a full member"),
        other => tooltip(other),
    }
}

/// What the reader is offered in one room. Built once per pass, so the member
/// map is not rebuilt for every message group.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SponsorContext {
    nearly_full: Option<(usize, usize)>,
    sponsorable: HashSet<MemberId>,
}

impl SponsorContext {
    /// From the shared offer. A reader with no signing key on this device is
    /// offered nothing: a sponsorship it cannot sign would always fail.
    pub(crate) fn for_room(
        room_data: &crate::room_data::RoomData,
        owner_vk: &VerifyingKey,
    ) -> Self {
        let reader = room_data.signing_key().map(|sk| sk.verifying_key());
        Self::from_offer(sponsor::sponsor_offer(
            &room_data.room_state,
            owner_vk,
            reader.as_ref(),
        ))
    }

    fn from_offer(offer: SponsorOffer) -> Self {
        match offer {
            SponsorOffer::NotASponsor => Self {
                nearly_full: None,
                sponsorable: HashSet::new(),
            },
            SponsorOffer::RoomNearlyFull { held, max } => Self {
                nearly_full: Some((held, max)),
                sponsorable: HashSet::new(),
            },
            SponsorOffer::Sponsor(newcomers) => Self {
                nearly_full: None,
                sponsorable: newcomers.into_iter().map(|n| n.id).collect(),
            },
        }
    }

    /// How many newcomers one click would sponsor: the count the phone's
    /// Members button shows. Zero for a reader who cannot sponsor.
    pub(crate) fn waiting(&self) -> usize {
        self.sponsorable.len()
    }

    /// The marker for newcomer `id`.
    pub(crate) fn mode(&self, id: MemberId) -> MarkerMode {
        if self.sponsorable.contains(&id) {
            MarkerMode::Sponsor
        } else if let Some((held, max)) = self.nearly_full {
            MarkerMode::NearlyFull { held, max }
        } else {
            MarkerMode::Inert
        }
    }
}

/// How long a sponsorship shows "sponsoring" without an answer.
pub(crate) const SPONSOR_CAP_MS: u64 = 20_000;

/// Where a sponsorship is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Applied, waiting for an answer; `sent` once the UPDATE carrying the
    /// record went out.
    Waiting { sent: bool },
    /// Ended in an error or at the cap: the marker offers Retry.
    Retry,
}

/// A sponsorship applied here and not finished.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pending {
    /// The name the toast uses.
    name: String,
    /// Which attempt this is ([`next_token`]), so an older attempt's timer
    /// cannot end a newer one.
    token: u64,
    phase: Phase,
}

/// Which UPDATE carried a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Carried {
    /// A sync UPDATE built from a snapshot taken at this mark ([`sync_mark`]):
    /// every sponsorship applied before it.
    Snapshot(u64),
    /// A Retry's UPDATE: the one record, of this newcomer's attempt.
    Record(MemberId, u64),
}

/// What a newcomer's entry in [`Sponsorings`] is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryState {
    /// Applied, waiting for an answer.
    Sending,
    /// Failed or unconfirmed: the marker is the Retry control.
    Retry,
}

/// Sponsorships applied here and waiting for an answer, by room and
/// newcomer. Local UI state only, never a contract summary.
#[derive(Default, Debug, PartialEq)]
pub(crate) struct Sponsorings {
    map: HashMap<(VerifyingKey, MemberId), Pending>,
}

impl Sponsorings {
    fn insert(&mut self, room: VerifyingKey, id: MemberId, name: String, token: u64, phase: Phase) {
        self.map.insert((room, id), Pending { name, token, phase });
    }

    fn start(&mut self, room: VerifyingKey, id: MemberId, name: String, token: u64) {
        self.insert(room, id, name, token, Phase::Waiting { sent: false });
    }

    /// What `id`'s entry in `room` is doing, if it has one.
    fn state(&self, room: &VerifyingKey, id: MemberId) -> Option<EntryState> {
        self.map.get(&(*room, id)).map(|p| match p.phase {
            Phase::Waiting { .. } => EntryState::Sending,
            Phase::Retry => EntryState::Retry,
        })
    }

    /// Whether `carried` covers this entry: applied, not yet marked sent.
    fn covers(carried: Carried, id: MemberId, p: &Pending) -> bool {
        p.phase == (Phase::Waiting { sent: false })
            && match carried {
                Carried::Snapshot(mark) => p.token < mark,
                Carried::Record(rid, token) => rid == id && p.token == token,
            }
    }

    /// Whether `carried` covers a sponsorship of `room` not yet marked sent.
    fn unsent_in(&self, room: &VerifyingKey, carried: Carried) -> bool {
        self.map
            .iter()
            .any(|((r, id), p)| r == room && Self::covers(carried, *id, p))
    }

    /// An UPDATE of `room` which carried `carried` went out: the sponsorships
    /// it covers are on their way in it. A retry covers only its own record.
    fn mark_sent(&mut self, room: &VerifyingKey, carried: Carried) {
        for ((r, id), p) in self.map.iter_mut() {
            if r == room && Self::covers(carried, *id, p) {
                p.phase = Phase::Waiting { sent: true };
            }
        }
    }

    /// The sponsorships `end` finishes in `room`. A reply finishes those
    /// already sent (it is no acknowledgment of the record, only the room's
    /// UPDATE answered) and removes them. An error finishes those already sent
    /// and leaves them as Retry. Leaving finishes them all, Retry included, and
    /// removes them.
    fn take(&mut self, room: &VerifyingKey, end: WaitEnd) -> Vec<(MemberId, String)> {
        let finishes = |p: &Pending| match end {
            WaitEnd::Reply | WaitEnd::Failed => p.phase == (Phase::Waiting { sent: true }),
            WaitEnd::Expired => matches!(p.phase, Phase::Waiting { .. }),
            WaitEnd::Left => true,
        };
        let mut done: Vec<(MemberId, String)> = Vec::new();
        for ((r, id), p) in self.map.iter_mut() {
            if r == room && finishes(p) {
                done.push((*id, p.name.clone()));
                if matches!(end, WaitEnd::Failed | WaitEnd::Expired) {
                    p.phase = Phase::Retry;
                }
            }
        }
        if matches!(end, WaitEnd::Reply | WaitEnd::Left) {
            for (id, _) in &done {
                self.map.remove(&(*room, *id));
            }
        }
        done.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        done
    }

    /// Attempt `token` of `id` reached its cap: left as Retry, with its name, if
    /// it is still the attempt waiting.
    fn take_expired(&mut self, room: &VerifyingKey, id: MemberId, token: u64) -> Option<String> {
        match self.map.get_mut(&(*room, id)) {
            Some(p) if p.token == token && matches!(p.phase, Phase::Waiting { .. }) => {
                p.phase = Phase::Retry;
                Some(p.name.clone())
            }
            _ => None,
        }
    }

    fn contains(&self, room: &VerifyingKey, id: MemberId) -> bool {
        self.map.contains_key(&(*room, id))
    }

    fn any_in(&self, room: &VerifyingKey) -> bool {
        self.map.keys().any(|(r, _)| r == room)
    }

    /// The names held, being sent or waiting for Retry in `room`.
    fn names_in(&self, room: &VerifyingKey) -> Vec<(MemberId, String)> {
        let mut v: Vec<(MemberId, String)> = self
            .map
            .iter()
            .filter(|((r, _), _)| r == room)
            .map(|((_, id), p)| (*id, p.name.clone()))
            .collect();
        v.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        v
    }
}

/// The sponsorships waiting, for rendering.
pub(crate) static SPONSORING: GlobalSignal<Sponsorings> = Global::new(Sponsorings::default);

thread_local! {
    /// Sponsorships clicked and not finished, checked synchronously in the
    /// click handler, so a double click (two clicks before the first deferred
    /// closure runs) sends one record. Every end of a sponsorship releases it.
    static IN_FLIGHT: RefCell<HashSet<(VerifyingKey, MemberId)>> = RefCell::new(HashSet::new());
    /// The next attempt's token. Tokens only grow.
    static NEXT_TOKEN: Cell<u64> = const { Cell::new(1) };
    /// Outcomes waiting to be shown as one toast.
    static REPORTS: RefCell<Vec<Report>> = const { RefCell::new(Vec::new()) };
    static REPORT_ARMED: Cell<bool> = const { Cell::new(false) };
}

/// Whether `id` in `room` is being sponsored from this device.
pub(crate) fn is_in_flight(room: &VerifyingKey, id: MemberId) -> bool {
    IN_FLIGHT.with(|f| f.borrow().contains(&(*room, id)))
}

/// Take the click: at most one sponsorship of a newcomer at a time. Returns
/// false when one is already under way.
fn claim(room: VerifyingKey, id: MemberId) -> bool {
    IN_FLIGHT.with(|f| f.borrow_mut().insert((room, id)))
}

fn release(room: &VerifyingKey, id: MemberId) {
    IN_FLIGHT.with(|f| {
        f.borrow_mut().remove(&(*room, id));
    });
}

fn next_token() -> u64 {
    NEXT_TOKEN.with(|t| {
        let token = t.get();
        t.set(token + 1);
        token
    })
}

/// Taken by the room synchronizer just before it snapshots the rooms it
/// sends: every sponsorship applied before then has a lower token.
pub(crate) fn sync_mark() -> u64 {
    NEXT_TOKEN.with(Cell::get)
}

/// Sponsor `target` in `room`, from a click or key handler. No dialog and no
/// Undo: the marker is offered only where the shared preflight allows it, and
/// `execute` checks again before it signs. The toast says what is under way.
pub(crate) fn request_sponsor(room: VerifyingKey, target: MemberId, name: String) {
    if !claim(room, target) {
        return;
    }
    show_toast(format!("Sponsoring {name}…"), None);
    crate::util::defer(move || {
        let _ = execute(room, target, name);
    });
}

/// Sign and apply the sponsorship to `room_data`. `Err` is the reason shown;
/// the room is then as it was.
pub(crate) fn sponsor_in(
    room_data: &mut crate::room_data::RoomData,
    room: &VerifyingKey,
    target: MemberId,
) -> Result<(), String> {
    let Some(sk) = room_data.signing_key().cloned() else {
        return Err("This device has no signing key for the room.".into());
    };
    let target_vk = sponsor::sponsor_preflight(
        &room_data.room_state,
        room,
        &sk.verifying_key(),
        target,
        None,
    )
    .map_err(|why| why.to_string())?;
    let delta = sponsor::sponsor_delta(room, &sk, target_vk);
    // Applied to a copy, which replaces the room only once it holds the new
    // member: on every refusal the room is untouched, whatever `apply_delta`
    // changed before it failed.
    let mut next = room_data.room_state.clone();
    if let Err(e) = next.apply_delta(
        &room_data.room_state,
        &ChatRoomParametersV1 { owner: *room },
        &Some(delta),
    ) {
        warn!("The room did not take the sponsorship: {e}");
        return Err("The room did not accept it.".to_string());
    }
    // The room keeps the record unless something removed it on the way in.
    if !next
        .members
        .members_by_member_id()
        .get(&target)
        .is_some_and(|m| m.member.member_vk == target_vk)
    {
        return Err("The room did not keep the new member.".into());
    }
    room_data.room_state = next;
    Ok(())
}

/// How many sponsorships this page has tried to sign (a test hook reads it).
#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
pub(crate) static ATTEMPTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// What an attempt to apply a sponsorship leaves behind: a waiting entry, or a
/// released claim and the refusal to show.
fn conclude_attempt(
    s: &mut Sponsorings,
    room: VerifyingKey,
    target: MemberId,
    name: String,
    result: Result<(), String>,
    token: u64,
) -> Option<String> {
    match result {
        Ok(()) => {
            s.start(room, target, name, token);
            None
        }
        Err(why) => {
            // A refused Retry is over: the toast says why, and nothing lingers.
            s.map.remove(&(room, target));
            release(&room, target);
            Some(format!("Could not sponsor {name}. {why}"))
        }
    }
}

/// Sign and apply, then wait for the answer. `Err` is why the room refused
/// (shown as a toast here too).
fn execute(room: VerifyingKey, target: MemberId, name: String) -> Result<(), String> {
    #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
    ATTEMPTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut result: Result<(), String> = Err("That room is no longer open.".into());
    ROOMS.with_mut(|rooms| {
        if let Some(room_data) = rooms.map.get_mut(&room) {
            result = sponsor_in(room_data, &room, target);
        }
    });
    // Taken after the record is in the room, so a sync snapshot taken later
    // carries it (`sync_mark`).
    let token = next_token();
    let outcome = result.clone();
    let mut refusal = None;
    SPONSORING.with_mut(|s| refusal = conclude_attempt(s, room, target, name, result, token));
    if outcome.is_ok() {
        info!("Sponsored newcomer {target:?}");
        mark_needs_sync(room);
        crate::components::app::user_waits::mark_user_change(room);
        arm_cap(room, target, token);
    } else if let Some(text) = refusal {
        show_toast(text, None);
    }
    outcome
}

/// Retry after an error or the cap: send the record again when the room still
/// holds it, else sponsor again from the start (which says why not, when the
/// newcomer is gone).
fn request_retry(room: VerifyingKey, target: MemberId, name: String) {
    if !claim(room, target) {
        return;
    }
    crate::util::defer(move || retry_now(room, target, name, 0));
}

/// Retry, from a deferred closure, with the claim held. A contended read of
/// [`ROOMS`] is tried again, not taken as "the room has no record".
fn retry_now(room: VerifyingKey, target: MemberId, name: String, tries: u32) {
    let record = match ROOMS.try_peek() {
        Ok(rooms) => rooms.map.get(&room).and_then(|r| {
            r.room_state
                .members
                .members_by_member_id()
                .get(&target)
                .map(|m| (*m).clone())
        }),
        Err(_) => {
            retry_contended(tries, move |t| retry_now(room, target, name, t));
            return;
        }
    };
    let Some(record) = record else {
        let _ = execute(room, target, name);
        return;
    };
    let token = next_token();
    SPONSORING.with_mut(|s| s.start(room, target, name, token));
    crate::components::app::user_waits::mark_user_change(room);
    arm_cap(room, target, token);
    // Marks only this entry as sent: another sponsorship of the room is not
    // in this UPDATE.
    crate::components::app::freenet_api::room_synchronizer::send_sponsor_record_update(
        room, record, target, token,
    );
}

/// End attempt `token` of `target` at [`SPONSOR_CAP_MS`] if nothing ended it
/// first. Its own timer, so it ends whatever happens to the room's wait dots.
fn arm_cap(room: VerifyingKey, target: MemberId, token: u64) {
    crate::util::safe_spawn_local(async move {
        crate::util::sleep(std::time::Duration::from_millis(SPONSOR_CAP_MS)).await;
        crate::util::defer(move || expire(room, target, token, 0));
    });
}

/// How often a contended read of [`SPONSORING`] is tried again at once (one
/// `defer` later each) before the tries slow to one per [`CONTENDED_BACKOFF_MS`].
/// The event is never dropped: a dropped end would leave the marker pending and
/// the newcomer claimed for good.
const CONTENDED_TRIES: u32 = 20;
const CONTENDED_BACKOFF_MS: u64 = 250;

/// Run `f` with `tries + 1` again later, after a contended read: soon for the
/// first [`CONTENDED_TRIES`], then every [`CONTENDED_BACKOFF_MS`].
fn retry_contended(tries: u32, f: impl FnOnce(u32) + 'static) {
    crate::util::signal_guard::schedule_nudge();
    if tries < CONTENDED_TRIES {
        crate::util::defer(move || f(tries + 1));
    } else {
        crate::util::safe_spawn_local(async move {
            crate::util::sleep(std::time::Duration::from_millis(CONTENDED_BACKOFF_MS)).await;
            crate::util::defer(move || f(tries + 1));
        });
    }
}

fn expire(room: VerifyingKey, target: MemberId, token: u64, tries: u32) {
    let waiting = match SPONSORING.try_peek() {
        Ok(s) => s.contains(&room, target),
        Err(_) => {
            retry_contended(tries, move |t| expire(room, target, token, t));
            return;
        }
    };
    if !waiting {
        return;
    }
    let mut done = None;
    SPONSORING.with_mut(|s| done = settle_expired(s, &room, target, token));
    if let Some(name) = done {
        report(room, target, name, WaitEnd::Expired);
    }
}

/// How a room's wait for its UPDATE reply ended (`user_waits`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitEnd {
    /// The room contract answered an UPDATE.
    Reply,
    /// The node reported an UPDATE error.
    Failed,
    /// No answer within the cap.
    Expired,
    /// The reader left the room.
    Left,
}

/// The toast for a sponsorship that ended this way, if any.
pub(crate) fn outcome_text(name: &str, end: WaitEnd) -> Option<String> {
    group_text(&[name.to_string()], end)
}

/// The sentence for several sponsorships that ended the same way.
fn group_text(names: &[String], end: WaitEnd) -> Option<String> {
    let who = join_names(names);
    let (them, member) = (
        "them",
        if names.len() == 1 {
            "a member"
        } else {
            "members"
        },
    );
    match end {
        WaitEnd::Reply => Some(format!("Sponsored {who}.")),
        WaitEnd::Failed => Some(format!(
            "Freenet reported an error while sending the sponsorship of {who}. Your copy of \
             the room has {them} as {member}; the network may not yet."
        )),
        WaitEnd::Expired => Some(format!(
            "Sponsored {who} here, but the network has not confirmed it yet."
        )),
        WaitEnd::Left => None,
    }
}

/// Finish what `end` finishes in `room`: released, and removed unless it is
/// left to Retry.
fn settle(s: &mut Sponsorings, room: &VerifyingKey, end: WaitEnd) -> Vec<(MemberId, String)> {
    let done = s.take(room, end);
    for (id, _) in &done {
        release(room, *id);
    }
    done
}

/// Finish attempt `token` of `id` at its cap: left to Retry, and released.
fn settle_expired(
    s: &mut Sponsorings,
    room: &VerifyingKey,
    id: MemberId,
    token: u64,
) -> Option<String> {
    let name = s.take_expired(room, id, token)?;
    release(room, id);
    Some(name)
}

/// A sponsorship's outcome, waiting to be shown.
#[derive(Clone, Debug, PartialEq)]
struct Report {
    room: VerifyingKey,
    id: MemberId,
    name: String,
    end: WaitEnd,
}

/// How long outcomes are gathered into one toast: the toast host has one slot,
/// so outcomes shown one by one would replace each other unread.
const REPORT_BATCH_MS: u64 = 250;

fn report(room: VerifyingKey, id: MemberId, name: String, end: WaitEnd) {
    if outcome_text(&name, end).is_none() {
        return;
    }
    REPORTS.with(|r| {
        r.borrow_mut().push(Report {
            room,
            id,
            name,
            end,
        })
    });
    if !REPORT_ARMED.with(|a| a.replace(true)) {
        crate::util::safe_spawn_local(async move {
            crate::util::sleep(std::time::Duration::from_millis(REPORT_BATCH_MS)).await;
            crate::util::defer(flush_reports);
        });
    }
}

fn flush_reports() {
    REPORT_ARMED.with(|a| a.set(false));
    let reports = REPORTS.with(|r| std::mem::take(&mut *r.borrow_mut()));
    let Some((text, retry)) = combine_reports(&reports) else {
        return;
    };
    let action = (!retry.is_empty()).then(|| {
        ToastAction::new("Retry", move || {
            for (room, id, name) in retry {
                request_retry(room, id, name);
            }
        })
    });
    show_toast(text, action);
}

/// "A", "A and B", "A, B and C".
fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// One toast for every outcome in `reports`: a sentence per kind of end, and
/// what Retry would send again (the ones that ended in an error or the cap).
#[allow(clippy::type_complexity)]
fn combine_reports(reports: &[Report]) -> Option<(String, Vec<(VerifyingKey, MemberId, String)>)> {
    let mut sentences = Vec::new();
    let mut retry = Vec::new();
    for end in [WaitEnd::Reply, WaitEnd::Failed, WaitEnd::Expired] {
        let of: Vec<&Report> = reports.iter().filter(|r| r.end == end).collect();
        if of.is_empty() {
            continue;
        }
        let names: Vec<String> = of.iter().map(|r| r.name.clone()).collect();
        sentences.extend(group_text(&names, end));
        if end != WaitEnd::Reply {
            retry.extend(of.iter().map(|r| (r.room, r.id, r.name.clone())));
        }
    }
    (!sentences.is_empty()).then(|| (sentences.join(" "), retry))
}

/// An UPDATE of `room` carrying `carried` went out. From anywhere: the write
/// is deferred. A delay past the reply is acceptable (see the module doc).
pub(crate) fn note_update_sent(room: VerifyingKey, carried: Carried) {
    crate::util::defer(move || mark_sent_now(room, carried, 0));
}

fn mark_sent_now(room: VerifyingKey, carried: Carried, tries: u32) {
    match SPONSORING.try_peek() {
        Ok(s) if !s.unsent_in(&room, carried) => return,
        Ok(_) => {}
        Err(_) => {
            retry_contended(tries, move |t| mark_sent_now(room, carried, t));
            return;
        }
    }
    SPONSORING.with_mut(|s| s.mark_sent(&room, carried));
}

/// `room`'s wait ended: finish its sponsorships that this ends, and say how.
/// From a deferred closure only. A contended read is tried again later, not
/// dropped.
pub(crate) fn note_wait_end(room: &VerifyingKey, end: WaitEnd) {
    wait_end_now(*room, end, 0);
}

fn wait_end_now(room: VerifyingKey, end: WaitEnd, tries: u32) {
    let any = match SPONSORING.try_peek() {
        Ok(s) => s.any_in(&room),
        Err(_) => {
            retry_contended(tries, move |t| wait_end_now(room, end, t));
            return;
        }
    };
    if !any {
        return;
    }
    let mut done = Vec::new();
    SPONSORING.with_mut(|s| done = settle(s, &room, end));
    for (id, name) in done {
        report(room, id, name, end);
    }
}

/// What `id`'s marker is doing in `room`, for rendering: `None` when nothing
/// is under way. Reads (and so subscribes to) [`SPONSORING`]; on a contended
/// read it reports the synchronous claim and nudges.
fn marker_state(room: Option<VerifyingKey>, id: MemberId) -> Option<EntryState> {
    let room = room?;
    crate::util::signal_guard::anchor();
    match SPONSORING.try_read() {
        Ok(s) => s
            .state(&room, id)
            .or_else(|| is_in_flight(&room, id).then_some(EntryState::Sending)),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            is_in_flight(&room, id).then_some(EntryState::Sending)
        }
    }
}

/// The names being sponsored in `room`, for the members panel's prompt.
pub(crate) fn sponsoring_in(room: &VerifyingKey) -> Vec<(MemberId, String)> {
    crate::util::signal_guard::anchor();
    match SPONSORING.try_read() {
        Ok(s) => s.names_in(room),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            Vec::new()
        }
    }
}

const CHIP: &str = "self-center inline-flex shrink-0 whitespace-nowrap items-center gap-[3px] px-[5px] leading-4 text-[10.5px] font-bold uppercase tracking-[0.03em] rounded border";
const EXPLICIT_BTN: &str = "self-center inline-flex shrink-0 whitespace-nowrap items-center gap-[3px] px-2 leading-4 text-[11px] font-semibold rounded border";

/// On a touch screen, an invisible hit area >=44 px tall (the chip is 18; the
/// inset counts from inside its 1 px border, and also covers the waiting-list
/// `EXPLICIT_BTN`) and a little wider, centred on the control, so a finger can
/// take it without growing the rendered badge or button.
const HIT_AREA: &str = "relative pointer-coarse:before:absolute pointer-coarse:before:content-[''] pointer-coarse:before:-inset-y-[14px] pointer-coarse:before:-inset-x-1.5";

const SPONSOR_LOOK: &str = "border-[var(--color-link)] text-[var(--color-link)] cursor-pointer underline decoration-dotted underline-offset-2 hover:bg-surface focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--color-link)]";

const PENDING_LOOK: &str = "border-border-hover text-text-muted cursor-progress focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--color-link)]";

/// The newcomer marker: a label, or the Sponsor control.
///
/// `room` is the room the newcomer is in (`None`: the current room). `shown`
/// is false for an author who is not a newcomer: the marker then renders only
/// while a sponsorship of them from this device is pending, so the message
/// keeps its "sponsoring" state after the record lands.
#[component]
pub(crate) fn NewcomerMarker(
    testid: &'static str,
    room: Option<VerifyingKey>,
    id: MemberId,
    name: String,
    mode: MarkerMode,
    #[props(default = true)] shown: bool,
    #[props(default = false)] explicit: bool,
) -> Element {
    // Anchor before the fallible read, and nudge when it fails, so a
    // contended read cannot leave the marker without its room for good
    // (freenet/river#555).
    crate::util::signal_guard::anchor();
    let room = room.or_else(|| match CURRENT_ROOM.try_read() {
        Ok(c) => c.owner_key,
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            None
        }
    });
    let state = marker_state(room, id);
    // Sending or waiting for Retry: all of them show even once the room
    // holds the record (the newcomer is a member here by then).
    let is_pending = state.is_some();
    if !shown && !is_pending {
        return rsx! {};
    }
    match (mode, room) {
        (_, Some(room)) if is_pending || mode == MarkerMode::Sponsor => {
            // One element for both states, so a keyboard user's focus stays on
            // it while it is sending. A native button: Enter and Space fire its
            // click, and a tap is a click, so no key or touch handler. While
            // sending it is `aria-disabled`, not `disabled`, which would drop
            // focus; a click then does nothing (the claim is held).
            let sending = state == Some(EntryState::Sending);
            let retry = state == Some(EntryState::Retry);
            let label = if retry {
                format!("Retry sponsoring {name}")
            } else {
                aria_label(mode, &name, is_pending)
            };
            let (data_state, title, text, look) = if retry {
                (
                    "retry",
                    "Sponsoring was not confirmed: click to send it again".to_string(),
                    if explicit { "Retry" } else { "new · retry" },
                    SPONSOR_LOOK,
                )
            } else if sending {
                (
                    "pending",
                    label.clone(),
                    if explicit {
                        "Sponsoring…"
                    } else {
                        "new · sending…"
                    },
                    PENDING_LOOK,
                )
            } else {
                (
                    "sponsor",
                    if explicit {
                        WAITING_SPONSOR_TOOLTIP.to_string()
                    } else {
                        SPONSOR_TOOLTIP.to_string()
                    },
                    if explicit {
                        "Sponsor"
                    } else {
                        "new · sponsor"
                    },
                    SPONSOR_LOOK,
                )
            };
            let shape = if explicit { EXPLICIT_BTN } else { CHIP };
            rsx! {
                button {
                    "data-testid": testid,
                    "data-sponsor-state": data_state,
                    r#type: "button",
                    "aria-disabled": if sending { "true" } else { "false" },
                    "aria-busy": if sending { "true" } else { "false" },
                    "aria-label": "{label}",
                    title: "{title}",
                    class: "{shape} {HIT_AREA} {look}",
                    onclick: {
                        let name = name.clone();
                        move |e: MouseEvent| {
                            // Inside a clickable row, the click is the marker's only.
                            e.stop_propagation();
                            if retry {
                                request_retry(room, id, name.clone());
                            } else {
                                request_sponsor(room, id, name.clone());
                            }
                        }
                    },
                    "{text}"
                }
            }
        }
        _ if explicit => rsx! {},
        _ => {
            let label = aria_label(mode, &name, false);
            let state = match mode {
                MarkerMode::NearlyFull { .. } => "full",
                _ => "inert",
            };
            rsx! {
                span {
                    "data-testid": testid,
                    "data-sponsor-state": state,
                    role: "img",
                    class: "{CHIP} border-border-hover text-text-secondary cursor-default",
                    title: "{tooltip(mode)}",
                    "aria-label": "{label}",
                    "new"
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room_data::RoomData;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::admission::sponsor::Newcomer;

    fn key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }
    fn id(n: u8) -> MemberId {
        MemberId::from(&key(n).verifying_key())
    }

    #[test]
    fn a_sponsor_gets_the_control_only_on_sponsorable_newcomers() {
        let ctx = SponsorContext::from_offer(SponsorOffer::Sponsor(vec![Newcomer {
            id: id(5),
            vk: key(5).verifying_key(),
        }]));
        assert_eq!(ctx.mode(id(5)), MarkerMode::Sponsor);
        // A newcomer the shared rule does not offer (banned, ambiguous) stays a label.
        assert_eq!(ctx.mode(id(6)), MarkerMode::Inert);
    }

    #[test]
    fn a_reader_who_cannot_sponsor_sees_a_label_and_a_full_room_says_why() {
        let none = SponsorContext::from_offer(SponsorOffer::NotASponsor);
        assert_eq!(none.mode(id(5)), MarkerMode::Inert);
        let full = SponsorContext::from_offer(SponsorOffer::RoomNearlyFull { held: 9, max: 10 });
        assert_eq!(
            full.mode(id(5)),
            MarkerMode::NearlyFull { held: 9, max: 10 }
        );
        assert!(tooltip(full.mode(id(5))).contains("nearly full (9 of 10 members)"));
        assert!(tooltip(full.mode(id(5))).contains("can't be sponsored"));
    }

    #[test]
    fn the_labels_say_what_the_marker_does() {
        assert_eq!(
            aria_label(MarkerMode::Sponsor, "Ann", false),
            "Sponsor Ann as a full member"
        );
        // A full room's reason is in the label as well as the tooltip.
        assert_eq!(
            aria_label(MarkerMode::NearlyFull { held: 9, max: 10 }, "Ann", false),
            nearly_full_tooltip(9, 10)
        );
        assert_eq!(aria_label(MarkerMode::Inert, "Ann", false), INERT_TOOLTIP);
        assert_eq!(
            aria_label(MarkerMode::Sponsor, "Ann", true),
            "Sponsoring Ann"
        );
        // Our copy has no em-dash.
        for s in [
            INERT_TOOLTIP.to_string(),
            SPONSOR_TOOLTIP.to_string(),
            nearly_full_tooltip(1, 2),
        ] {
            assert!(!s.contains('\u{2014}'), "{s}");
        }
    }

    #[test]
    fn every_end_but_leaving_is_reported() {
        // The contract can still skip the record: no more than "Sponsored".
        assert_eq!(
            outcome_text("Ann", WaitEnd::Reply).unwrap(),
            "Sponsored Ann."
        );
        assert!(outcome_text("Ann", WaitEnd::Failed)
            .unwrap()
            .contains("error"));
        assert!(outcome_text("Ann", WaitEnd::Expired)
            .unwrap()
            .contains("not confirmed"));
        assert_eq!(outcome_text("Ann", WaitEnd::Left), None);
    }

    #[test]
    fn a_second_click_before_the_first_finishes_is_not_taken() {
        let room = key(1).verifying_key();
        assert!(claim(room, id(5)));
        assert!(!claim(room, id(5)), "a double click sends once");
        assert!(claim(room, id(6)), "another newcomer is independent");
        release(&room, id(5));
        assert!(claim(room, id(5)), "a finished one can be clicked again");
        release(&room, id(5));
        release(&room, id(6));
    }

    fn room(n: u8) -> VerifyingKey {
        key(n).verifying_key()
    }

    /// A reply or an error ends only a sponsorship whose record already went
    /// out. A reply before it did, or an UPDATE built before the record was
    /// applied, ends nothing.
    #[test]
    fn a_reply_before_the_record_was_sent_does_not_end_the_wait_and_one_after_does() {
        let mut s = Sponsorings::default();
        let r = room(1);
        // The sync snapshot was taken before attempt 7 was applied: it does not
        // carry it.
        s.start(r, id(5), "Ann".into(), 7);
        assert!(!s.unsent_in(&r, Carried::Snapshot(7)));
        s.mark_sent(&r, Carried::Snapshot(7));
        assert!(
            s.take(&r, WaitEnd::Reply).is_empty(),
            "a reply before it went out"
        );
        assert!(
            s.take(&r, WaitEnd::Failed).is_empty(),
            "an error before it went out"
        );
        // The next snapshot carries it.
        assert!(s.unsent_in(&r, Carried::Snapshot(8)));
        s.mark_sent(&r, Carried::Snapshot(8));
        assert!(!s.unsent_in(&r, Carried::Snapshot(8)), "marked once");
        // Another room's reply ends nothing here.
        assert!(s.take(&room(2), WaitEnd::Reply).is_empty());
        assert_eq!(s.take(&r, WaitEnd::Reply), vec![(id(5), "Ann".to_string())]);
        assert_eq!(s, Sponsorings::default());
    }

    /// The Codex P2 scenario: an expiry, then Retry, then a reply must end the
    /// retry's wait, whatever came before.
    #[test]
    fn a_retry_after_an_expiry_is_not_stuck() {
        let mut s = Sponsorings::default();
        let r = room(3);
        s.start(r, id(5), "Ann".into(), 3);
        s.mark_sent(&r, Carried::Snapshot(4));
        assert_eq!(s.take_expired(&r, id(5), 3), Some("Ann".to_string()));
        assert_eq!(s.state(&r, id(5)), Some(EntryState::Retry));
        // Retry: a new attempt, then its UPDATE goes out.
        s.start(r, id(5), "Ann".into(), 6);
        assert_eq!(s.state(&r, id(5)), Some(EntryState::Sending));
        s.mark_sent(&r, Carried::Record(id(5), 6));
        assert_eq!(s.take(&r, WaitEnd::Reply), vec![(id(5), "Ann".to_string())]);
        assert!(!s.contains(&r, id(5)));
        // The old attempt's timer finds nothing.
        assert_eq!(s.take_expired(&r, id(5), 3), None);
    }

    /// Retry sends one record: it marks that attempt sent and nothing else.
    #[test]
    fn a_retry_marks_only_its_own_sponsorship_sent() {
        let mut s = Sponsorings::default();
        let r = room(7);
        s.start(r, id(5), "Ann".into(), 3); // A, being retried
        s.start(r, id(6), "Bo".into(), 5); // B, applied later, not sent
        s.mark_sent(&r, Carried::Record(id(5), 3));
        // A reply finishes A only.
        assert_eq!(s.take(&r, WaitEnd::Reply), vec![(id(5), "Ann".to_string())]);
        assert!(s.contains(&r, id(6)), "B was not in the retry's UPDATE");
        // A stale retry (another attempt's token) marks nothing.
        assert!(!s.unsent_in(&r, Carried::Record(id(6), 4)));
        assert!(s.unsent_in(&r, Carried::Record(id(6), 5)));
    }

    /// An error or the cap leaves the entry as Retry (released, so a click
    /// retries); a later reply or error does not touch it; leaving removes it;
    /// a new attempt replaces it.
    #[test]
    fn a_failed_sponsorship_stays_a_retry_control_until_retried_or_left() {
        let r = room(11);
        for end in [WaitEnd::Failed, WaitEnd::Expired] {
            let mut s = Sponsorings::default();
            assert!(claim(r, id(5)));
            s.start(r, id(5), "Ann".into(), 1);
            s.mark_sent(&r, Carried::Snapshot(2));
            assert_eq!(settle(&mut s, &r, end).len(), 1, "{end:?}");
            assert_eq!(s.state(&r, id(5)), Some(EntryState::Retry), "{end:?}");
            assert!(!is_in_flight(&r, id(5)), "{end:?}: Retry can be clicked");
            assert_eq!(s.names_in(&r).len(), 1, "still listed, for the prompt");
            // Nothing else ends it, or reports it again.
            for later in [WaitEnd::Reply, WaitEnd::Failed, WaitEnd::Expired] {
                assert!(s.take(&r, later).is_empty(), "{later:?}");
            }
            assert_eq!(s.take_expired(&r, id(5), 1), None);
            assert_eq!(s.state(&r, id(5)), Some(EntryState::Retry));
            // Leaving the room drops it.
            assert_eq!(settle(&mut s, &r, WaitEnd::Left).len(), 1);
            assert!(!s.contains(&r, id(5)));
        }
        // Retrying replaces it.
        let mut s = Sponsorings::default();
        s.start(r, id(5), "Ann".into(), 1);
        s.mark_sent(&r, Carried::Snapshot(2));
        s.take(&r, WaitEnd::Failed);
        s.start(r, id(5), "Ann".into(), 4);
        assert_eq!(s.state(&r, id(5)), Some(EntryState::Sending));
    }

    /// A Retry the room refuses (the person was banned since, say) clears the
    /// Retry marker and releases the claim, and says why.
    #[test]
    fn a_refused_retry_clears_the_retry_marker() {
        let r = room(12);
        let mut s = Sponsorings::default();
        s.start(r, id(6), "Bea".into(), 1);
        s.mark_sent(&r, Carried::Snapshot(2));
        s.take(&r, WaitEnd::Failed);
        assert_eq!(s.state(&r, id(6)), Some(EntryState::Retry));
        assert!(claim(r, id(6)), "a Retry press claims it");
        let why = conclude_attempt(
            &mut s,
            r,
            id(6),
            "Bea".into(),
            Err("They are banned.".into()),
            3,
        );
        assert_eq!(
            why.as_deref(),
            Some("Could not sponsor Bea. They are banned.")
        );
        assert!(!s.contains(&r, id(6)), "no marker lingers");
        assert!(!is_in_flight(&r, id(6)), "the claim is released");
    }

    /// Every way a sponsorship ends releases both its entry and its claim.
    #[test]
    fn every_end_releases_the_entry_and_the_claim() {
        let r = room(3);
        for end in [WaitEnd::Reply, WaitEnd::Failed, WaitEnd::Left] {
            let mut s = Sponsorings::default();
            assert!(claim(r, id(5)));
            s.start(r, id(5), "Ann".into(), 1);
            s.mark_sent(&r, Carried::Snapshot(2));
            assert_eq!(settle(&mut s, &r, end).len(), 1, "{end:?}");
            assert!(!is_in_flight(&r, id(5)), "{end:?}");
        }
        // Leaving ends one never sent too.
        let mut s = Sponsorings::default();
        assert!(claim(r, id(5)));
        s.start(r, id(5), "Ann".into(), 1);
        assert_eq!(settle(&mut s, &r, WaitEnd::Left).len(), 1);
        assert!(!is_in_flight(&r, id(5)));
        // The cap ends its own attempt, sent or not, and never a newer one.
        let mut s = Sponsorings::default();
        assert!(claim(r, id(5)));
        s.start(r, id(5), "Ann".into(), 1);
        s.start(r, id(5), "Ann".into(), 2);
        assert_eq!(settle_expired(&mut s, &r, id(5), 1), None, "an older timer");
        assert!(is_in_flight(&r, id(5)));
        assert_eq!(
            settle_expired(&mut s, &r, id(5), 2),
            Some("Ann".to_string())
        );
        assert_eq!(s.state(&r, id(5)), Some(EntryState::Retry));
        assert!(!is_in_flight(&r, id(5)));
        // A refused attempt leaves no entry (a Retry entry included) and
        // releases the claim.
        let mut s = Sponsorings::default();
        s.start(r, id(6), "Bo".into(), 2);
        s.take(&r, WaitEnd::Expired);
        assert_eq!(s.state(&r, id(6)), Some(EntryState::Retry));
        assert!(claim(r, id(6)));
        let toast = conclude_attempt(
            &mut s,
            r,
            id(6),
            "Bo".into(),
            Err("They are banned.".into()),
            3,
        );
        assert_eq!(
            toast.as_deref(),
            Some("Could not sponsor Bo. They are banned.")
        );
        assert!(!s.contains(&r, id(6)));
        assert!(!is_in_flight(&r, id(6)));
        // An applied one waits, still claimed, so a second click does nothing.
        assert!(claim(r, id(6)));
        assert_eq!(
            conclude_attempt(&mut s, r, id(6), "Bo".into(), Ok(()), 4),
            None
        );
        assert!(s.contains(&r, id(6)));
        assert!(!claim(r, id(6)));
        release(&r, id(6));
    }

    /// Several outcomes close together are one toast, and Retry sends again
    /// every one that needs it.
    #[test]
    fn several_outcomes_are_one_toast() {
        let r = room(10);
        let rep = |n: u8, name: &str, end| Report {
            room: r,
            id: id(n),
            name: name.into(),
            end,
        };
        let (text, retry) = combine_reports(&[
            rep(5, "Ann", WaitEnd::Reply),
            rep(6, "Bo", WaitEnd::Reply),
            rep(7, "Cy", WaitEnd::Reply),
        ])
        .unwrap();
        assert_eq!(text, "Sponsored Ann, Bo and Cy.");
        assert!(retry.is_empty());
        let (text, retry) = combine_reports(&[
            rep(5, "Ann", WaitEnd::Expired),
            rep(6, "Bo", WaitEnd::Reply),
            rep(7, "Cy", WaitEnd::Failed),
            rep(8, "Di", WaitEnd::Failed),
        ])
        .unwrap();
        assert!(
            text.starts_with("Sponsored Bo. Freenet reported an error"),
            "{text}"
        );
        assert!(text.contains("sponsorship of Cy and Di"), "{text}");
        assert!(text.contains("has them as members"), "{text}");
        assert!(text.ends_with("Sponsored Ann here, but the network has not confirmed it yet."));
        assert_eq!(retry.len(), 3);
        assert!(combine_reports(&[]).is_none());
    }

    /// The marker's room comes from a fallible read of `CURRENT_ROOM`: the
    /// anchor must come first and the failure must nudge, or one contended
    /// read leaves the marker without its room (freenet/river#555).
    #[test]
    fn the_marker_anchors_before_its_fallible_read_and_nudges() {
        let src = include_str!("newcomer_sponsor.rs");
        let body = src
            .split("pub(crate) fn NewcomerMarker(")
            .nth(1)
            .and_then(|rest| rest.split("\n#[cfg(test)]").next())
            .expect("the component body");
        let anchor = body.find("signal_guard::anchor()").expect("anchor");
        let read = body.find(".try_read()").expect("a fallible read");
        assert!(anchor < read, "anchor before the first try_read");
        assert!(
            body.matches("schedule_nudge()").count() >= body.matches(".try_read()").count(),
            "every fallible read nudges"
        );
    }

    /// The toast text for a refusal is the shared wording.
    #[test]
    fn a_refusal_uses_the_shared_words() {
        use river_core::room_state::admission::sponsor::SponsorRefusal;
        assert_eq!(
            SponsorRefusal::NoSingleKey(id(5)).to_string(),
            "Could not tell which newcomer they are."
        );
        assert_eq!(
            nearly_full_tooltip(9, 10),
            format!("New. {}", sponsor::nearly_full_text(9, 10))
        );
    }

    /// A public room owned by key 200 with full member 1 and newcomer 10, read
    /// by `reader` (holding its signing key).
    fn room_read_by(reader: &SigningKey) -> RoomData {
        use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
        use river_core::room_state::member::{AuthorizedMember, Member, MembersDelta};
        use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
        use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
        use river_core::room_state::provisional::{
            leading_zero_bits, pow_hash, AdmissionEvidence, AuthorizedProvisionalMember, PowPolicy,
            ProvisionalDelta, ProvisionalMember, PublicRoomPolicy,
        };
        use river_core::room_state::{ChatRoomStateV1, ChatRoomStateV1Delta};
        let owner = key(200);
        let owner_vk = owner.verifying_key();
        let member = key(1);
        let newcomer = key(10);
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let msg = |k: &SigningKey, t: u64| {
            AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: MemberId::from(&owner_vk),
                    author: MemberId::from(&k.verifying_key()),
                    time: (std::time::UNIX_EPOCH
                        + std::time::Duration::from_secs(1_800_000_000 + t))
                    .into(),
                    content: RoomMessageBody::public("hi".to_string()),
                },
                k,
            )
        };
        let mut state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: MemberId::from(&owner_vk),
                    max_recent_messages: 40,
                    max_members: 20,
                    public_admission: Some(PublicRoomPolicy {
                        listed: false,
                        max_provisional: 5,
                        max_provisional_messages: 20,
                        max_provisional_bans: 5,
                        pow: Some(PowPolicy {
                            difficulty_bits: 4,
                            epoch: 1,
                        }),
                    }),
                    ..Default::default()
                },
                &owner,
            ),
            ..Default::default()
        };
        let apply = |state: &mut ChatRoomStateV1, d: ChatRoomStateV1Delta| {
            let parent = state.clone();
            state.apply_delta(&parent, &params, &Some(d)).unwrap();
        };
        apply(
            &mut state,
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(vec![AuthorizedMember::new(
                    Member {
                        owner_member_id: MemberId::from(&owner_vk),
                        invited_by: MemberId::from(&owner_vk),
                        member_vk: member.verifying_key(),
                    },
                    &owner,
                )])),
                member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                    MemberInfo::new_public(MemberId::from(&member.verifying_key()), 1, "m".into()),
                    &member,
                )]),
                recent_messages: Some(vec![msg(&member, 1)]),
                ..Default::default()
            },
        );
        let nonce = (0u64..)
            .find(|n| {
                leading_zero_bits(&pow_hash(&owner_vk, &newcomer.verifying_key(), 1, *n)) >= 4
            })
            .unwrap();
        apply(
            &mut state,
            ChatRoomStateV1Delta {
                provisional: Some(ProvisionalDelta {
                    entries: vec![AuthorizedProvisionalMember::new(
                        &owner_vk,
                        ProvisionalMember {
                            member_vk: newcomer.verifying_key(),
                            evidence: AdmissionEvidence::Pow { nonce },
                        },
                        &newcomer,
                    )],
                    bans: vec![],
                }),
                member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                    MemberInfo::new_public(
                        MemberId::from(&newcomer.verifying_key()),
                        1,
                        "n".into(),
                    ),
                    &newcomer,
                )]),
                recent_messages: Some(vec![msg(&newcomer, 5)]),
                ..Default::default()
            },
        );
        assert_eq!(state.provisional.entries.len(), 1);
        let mut room = crate::room_data::test_minimal_room_data(owner_vk);
        room.room_state = state;
        room.self_vk = Some(reader.verifying_key());
        room.self_sk = Some(reader.clone());
        room
    }

    #[test]
    fn a_member_sponsors_and_the_newcomer_becomes_a_member() {
        let owner_vk = key(200).verifying_key();
        let mut room = room_read_by(&key(1));
        let ctx = SponsorContext::for_room(&room, &owner_vk);
        assert_eq!(ctx.mode(id(10)), MarkerMode::Sponsor);
        sponsor_in(&mut room, &owner_vk, id(10)).expect("sponsored");
        let held = room.room_state.members.members_by_member_id();
        let record = held.get(&id(10)).expect("now a member");
        assert_eq!(record.member.invited_by, id(1));
        assert!(room.room_state.provisional.entries.is_empty());
        // Gone from the offer, and a second try is refused before signing.
        assert_eq!(
            SponsorContext::for_room(&room, &owner_vk).mode(id(10)),
            MarkerMode::Inert
        );
        assert!(sponsor_in(&mut room, &owner_vk, id(10)).is_err());
    }

    #[test]
    fn a_newcomer_reader_is_offered_nothing_and_cannot_sponsor() {
        let owner_vk = key(200).verifying_key();
        let mut room = room_read_by(&key(10));
        assert_eq!(
            SponsorContext::for_room(&room, &owner_vk).mode(id(10)),
            MarkerMode::Inert
        );
        let before = room.room_state.clone();
        assert!(sponsor_in(&mut room, &owner_vk, id(10)).is_err());
        assert_eq!(room.room_state, before, "nothing applied");
    }

    #[test]
    fn a_reader_without_a_signing_key_is_offered_nothing() {
        let owner_vk = key(200).verifying_key();
        let mut room = room_read_by(&key(1));
        room.self_sk = None;
        assert_eq!(
            SponsorContext::for_room(&room, &owner_vk).mode(id(10)),
            MarkerMode::Inert
        );
        assert!(sponsor_in(&mut room, &owner_vk, id(10)).is_err());
    }
}
