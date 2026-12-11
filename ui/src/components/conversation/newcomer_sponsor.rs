//! Sponsoring a newcomer with one click (freenet/river#1222).
//!
//! A newcomer (a provisional member, admitted by proof of work and not invited)
//! carries a "new" marker on their name in the members panel and on their
//! messages. For a reader who can sponsor (the owner or a full member, with a
//! key on this device) that marker IS the Sponsor control: one click or tap, or
//! Enter or Space on it, signs an ordinary member record for the newcomer's
//! key and applies it, with no dialog. For anyone else it stays a plain label.
//!
//! Who may sponsor whom, and the delta, come from
//! `river_core::room_state::admission::sponsor`, the same code the desktop
//! app calls (riverctl's `member sponsor` has a copy pinned to it by a test).
//!
//! The record is applied to the local room at once, as every other room change
//! is, and synced in the background. The marker then shows "sponsoring" until
//! the first UPDATE reply or UPDATE error for the room after an UPDATE that
//! carried the record went out, or [`SPONSOR_CAP_MS`], whichever comes first,
//! and a toast says which (the toast host is a polite live region). A reply
//! names a contract, not a request, so it is not an acknowledgment of this
//! record (see `user_waits`), and the contract may still have skipped it: the
//! toast says "Sponsored X." and no more. After an error or the cap the toast
//! offers Retry, which sends the record again.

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
    "New: joined without an invitation, limited until a member sponsors them";
/// What it says when one click sponsors.
pub(crate) const SPONSOR_TOOLTIP: &str = "New: click to sponsor them as a full member";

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

/// A sponsorship applied here and not finished.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pending {
    /// The name the toast uses.
    name: String,
    /// Which attempt this is ([`next_token`]), so an older attempt's timer
    /// cannot end a newer one.
    token: u64,
    /// An UPDATE carrying the record has gone out since it was applied.
    sent: bool,
    /// Still in its Undo window: nothing signed or applied yet.
    held: bool,
}

/// Sponsorships applied here and waiting for an answer, by room and
/// newcomer. Local UI state only, never a contract summary.
#[derive(Default, Debug, PartialEq)]
pub(crate) struct Sponsorings {
    map: HashMap<(VerifyingKey, MemberId), Pending>,
}

impl Sponsorings {
    fn start(&mut self, room: VerifyingKey, id: MemberId, name: String, token: u64) {
        self.map.insert(
            (room, id),
            Pending {
                name,
                token,
                sent: false,
                held: false,
            },
        );
    }

    /// A click, held for its Undo window: nothing is signed yet.
    fn hold(&mut self, room: VerifyingKey, id: MemberId, name: String, token: u64) {
        self.map.insert(
            (room, id),
            Pending {
                name,
                token,
                sent: false,
                held: true,
            },
        );
    }

    /// Attempt `token` of `id` leaves its Undo window (Undo, or the window
    /// ended): removed, with its name, if it is still that held attempt.
    fn take_held(&mut self, room: &VerifyingKey, id: MemberId, token: u64) -> Option<String> {
        match self.map.get(&(*room, id)) {
            Some(p) if p.held && p.token == token => self.map.remove(&(*room, id)).map(|p| p.name),
            _ => None,
        }
    }

    /// Whether an UPDATE built from a snapshot taken at `mark` carries a
    /// sponsorship of `room` not yet marked sent.
    fn unsent_before(&self, room: &VerifyingKey, mark: u64) -> bool {
        self.map
            .iter()
            .any(|((r, _), p)| r == room && !p.held && !p.sent && p.token < mark)
    }

    /// An UPDATE of `room` built from a snapshot taken at `mark` went out: the
    /// sponsorships applied before it are on their way.
    fn mark_sent(&mut self, room: &VerifyingKey, mark: u64) {
        for ((r, _), p) in self.map.iter_mut() {
            if r == room && !p.held && p.token < mark {
                p.sent = true;
            }
        }
    }

    /// The sponsorships `end` finishes in `room`, removed. A reply or an error
    /// finishes only those already sent (one for an earlier UPDATE says
    /// nothing about a record not yet out); leaving finishes them all.
    fn take(&mut self, room: &VerifyingKey, end: WaitEnd) -> Vec<(MemberId, String)> {
        let finishes = |p: &Pending| match end {
            WaitEnd::Reply | WaitEnd::Failed => p.sent,
            WaitEnd::Expired | WaitEnd::Left => true,
        };
        let mut done: Vec<(MemberId, String)> = self
            .map
            .iter()
            .filter(|((r, _), p)| r == room && finishes(p))
            .map(|((_, id), p)| (*id, p.name.clone()))
            .collect();
        for (id, _) in &done {
            self.map.remove(&(*room, *id));
        }
        done.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        done
    }

    /// Attempt `token` of `id` reached its cap: removed, with its name, if it is
    /// still the attempt waiting.
    fn take_expired(&mut self, room: &VerifyingKey, id: MemberId, token: u64) -> Option<String> {
        match self.map.get(&(*room, id)) {
            Some(p) if p.token == token => self.map.remove(&(*room, id)).map(|p| p.name),
            _ => None,
        }
    }

    fn contains(&self, room: &VerifyingKey, id: MemberId) -> bool {
        self.map.contains_key(&(*room, id))
    }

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
    /// A test's Undo window in place of [`sponsor::SPONSOR_UNDO_WINDOW_MS`].
    static UNDO_WINDOW_OVERRIDE: Cell<Option<u64>> = const { Cell::new(None) };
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

/// The Undo window: [`sponsor::SPONSOR_UNDO_WINDOW_MS`], shared with the
/// desktop app, unless a test set another.
pub(crate) fn undo_window_ms() -> u64 {
    UNDO_WINDOW_OVERRIDE
        .with(Cell::get)
        .unwrap_or(sponsor::SPONSOR_UNDO_WINDOW_MS)
}

/// A test's Undo window (`None`: the shared one).
#[cfg_attr(
    not(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync")),
    allow(dead_code)
)]
pub(crate) fn set_undo_window_ms(ms: Option<u64>) {
    UNDO_WINDOW_OVERRIDE.with(|w| w.set(ms));
}

/// Sponsor `target` in `room`, from a click or key handler. No dialog: the
/// marker is offered only where the shared preflight allows it, and the action
/// checks again before it signs. With an Undo window, the click is held and a
/// toast offers Undo; nothing is signed until the window ends (`send_held`).
pub(crate) fn request_sponsor(room: VerifyingKey, target: MemberId, name: String) {
    if !claim(room, target) {
        return;
    }
    match undo_window_ms() {
        0 => crate::util::defer(move || execute(room, target, name)),
        window => crate::util::defer(move || hold(room, target, name, window)),
    }
}

/// Hold a click for its Undo window. Leaving the room in the window cancels it
/// (`note_wait_end` with [`WaitEnd::Left`]), and so does closing the page:
/// nothing was signed, so nothing can go out later. That is the safer side for
/// an action that cannot be taken back.
fn hold(room: VerifyingKey, target: MemberId, name: String, window: u64) {
    let token = next_token();
    SPONSORING.with_mut(|s| s.hold(room, target, name.clone(), token));
    let undo = ToastAction::new("Undo", move || {
        crate::util::defer(move || undo(room, target, token));
    });
    show_toast(format!("Sponsoring {name}…"), Some(undo));
    crate::util::safe_spawn_local(async move {
        crate::util::sleep(std::time::Duration::from_millis(window)).await;
        crate::util::defer(move || send_held(room, target, token));
    });
}

/// Undo pressed: cancel attempt `token` if it is still held.
fn undo(room: VerifyingKey, target: MemberId, token: u64) {
    let mut name = None;
    SPONSORING.with_mut(|s| name = settle_held(s, &room, target, token));
    match name {
        Some(name) => show_toast(format!("Not sponsored: {name}."), None),
        None => show_toast(
            "Too late to undo: the sponsorship was already signed.",
            None,
        ),
    }
}

/// The window ended: sign and apply attempt `token`, unless Undo or leaving
/// the room took it back first.
fn send_held(room: VerifyingKey, target: MemberId, token: u64) {
    let mut name = None;
    SPONSORING.with_mut(|s| name = s.take_held(&room, target, token));
    // Still claimed: `execute` concludes or releases it.
    if let Some(name) = name {
        execute(room, target, name);
    }
}

/// Undo of attempt `token`: removed from `s` and released, if still held.
fn settle_held(
    s: &mut Sponsorings,
    room: &VerifyingKey,
    id: MemberId,
    token: u64,
) -> Option<String> {
    let name = s.take_held(room, id, token)?;
    release(room, id);
    Some(name)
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
            release(&room, target);
            Some(format!("Could not sponsor {name}. {why}"))
        }
    }
}

fn execute(room: VerifyingKey, target: MemberId, name: String) {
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
    let ok = result.is_ok();
    let mut refusal = None;
    SPONSORING.with_mut(|s| refusal = conclude_attempt(s, room, target, name, result, token));
    if ok {
        info!("Sponsored newcomer {target:?}");
        mark_needs_sync(room);
        crate::components::app::user_waits::mark_user_change(room);
        arm_cap(room, target, token);
    } else if let Some(text) = refusal {
        show_toast(text, None);
    }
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
        execute(room, target, name);
        return;
    };
    let token = next_token();
    SPONSORING.with_mut(|s| s.start(room, target, name, token));
    crate::components::app::user_waits::mark_user_change(room);
    arm_cap(room, target, token);
    crate::components::app::freenet_api::room_synchronizer::send_sponsor_record_update(
        room,
        record,
        token + 1,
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
    match end {
        WaitEnd::Reply => Some(format!("Sponsored {name}.")),
        WaitEnd::Failed => Some(format!(
            "Freenet reported an error while sending the sponsorship of {name}. Your copy of \
             the room has them as a member; the network may not yet."
        )),
        WaitEnd::Expired => Some(format!(
            "Sponsored {name} here, but the network has not confirmed it yet."
        )),
        WaitEnd::Left => None,
    }
}

/// Finish what `end` finishes in `room`: removed from `s` and released.
fn settle(s: &mut Sponsorings, room: &VerifyingKey, end: WaitEnd) -> Vec<(MemberId, String)> {
    let done = s.take(room, end);
    for (id, _) in &done {
        release(room, *id);
    }
    done
}

/// Finish attempt `token` of `id` at its cap: removed from `s` and released.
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

fn report(room: VerifyingKey, id: MemberId, name: String, end: WaitEnd) {
    let Some(text) = outcome_text(&name, end) else {
        return;
    };
    let retry = matches!(end, WaitEnd::Failed | WaitEnd::Expired)
        .then(|| ToastAction::new("Retry", move || request_retry(room, id, name)));
    show_toast(text, retry);
}

/// An UPDATE of `room`, built from a snapshot taken at `mark` ([`sync_mark`]),
/// went out. From anywhere: the write is deferred.
pub(crate) fn note_update_sent(room: VerifyingKey, mark: u64) {
    crate::util::defer(move || mark_sent_now(room, mark, 0));
}

fn mark_sent_now(room: VerifyingKey, mark: u64, tries: u32) {
    match SPONSORING.try_peek() {
        Ok(s) if !s.unsent_before(&room, mark) => return,
        Ok(_) => {}
        Err(_) => {
            retry_contended(tries, move |t| mark_sent_now(room, mark, t));
            return;
        }
    }
    SPONSORING.with_mut(|s| s.mark_sent(&room, mark));
}

/// `room`'s wait ended: finish its sponsorships that this ends, and say how.
/// From a deferred closure only. A contended read is tried again later, not
/// dropped.
pub(crate) fn note_wait_end(room: &VerifyingKey, end: WaitEnd) {
    wait_end_now(*room, end, 0);
}

fn wait_end_now(room: VerifyingKey, end: WaitEnd, tries: u32) {
    let any = match SPONSORING.try_peek() {
        Ok(s) => !s.names_in(&room).is_empty(),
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

/// Whether `id` is being sponsored in `room`, for rendering. Reads (and so
/// subscribes to) [`SPONSORING`]; on a contended read it reports the
/// synchronous claim and nudges.
fn pending(room: Option<VerifyingKey>, id: MemberId) -> bool {
    let Some(room) = room else {
        return false;
    };
    crate::util::signal_guard::anchor();
    match SPONSORING.try_read() {
        Ok(s) => s.contains(&room, id) || is_in_flight(&room, id),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            is_in_flight(&room, id)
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

/// On a touch screen, an invisible hit area 44 px tall (the chip is 18; the
/// inset counts from inside its 1 px border) and a little wider, centred on
/// the chip, so a finger can take it; the chip itself does not grow.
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
    let is_pending = pending(room, id);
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
            let label = aria_label(mode, &name, is_pending);
            let (state, title, text, look) = if is_pending {
                ("pending", label.clone(), "new · sending…", PENDING_LOOK)
            } else {
                (
                    "sponsor",
                    SPONSOR_TOOLTIP.to_string(),
                    "new · sponsor",
                    SPONSOR_LOOK,
                )
            };
            rsx! {
                button {
                    "data-testid": testid,
                    "data-sponsor-state": state,
                    r#type: "button",
                    "aria-disabled": if is_pending { "true" } else { "false" },
                    "aria-busy": if is_pending { "true" } else { "false" },
                    "aria-label": "{label}",
                    title: "{title}",
                    class: "{CHIP} {HIT_AREA} {look}",
                    onclick: {
                        let name = name.clone();
                        move |e: MouseEvent| {
                            // Inside a clickable row, the click is the marker's only.
                            e.stop_propagation();
                            request_sponsor(room, id, name.clone());
                        }
                    },
                    "{text}"
                }
            }
        }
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

    /// A reply or an error ends only a sponsorship already sent: one for an
    /// UPDATE built before the record was applied says nothing about it.
    #[test]
    fn only_a_reply_after_the_record_went_out_ends_it() {
        let mut s = Sponsorings::default();
        let r = room(1);
        // The sync snapshot was taken before attempt 7 was applied.
        let mark_before = 7;
        s.start(r, id(5), "Ann".into(), 7);
        assert!(!s.unsent_before(&r, mark_before));
        s.mark_sent(&r, mark_before);
        assert!(
            s.take(&r, WaitEnd::Reply).is_empty(),
            "an earlier UPDATE's reply"
        );
        assert!(
            s.take(&r, WaitEnd::Failed).is_empty(),
            "an earlier UPDATE's error"
        );
        assert!(s.contains(&r, id(5)));
        // The next snapshot carries it.
        assert!(s.unsent_before(&r, 8));
        s.mark_sent(&r, 8);
        // Another room's reply ends nothing here.
        assert!(s.take(&room(2), WaitEnd::Reply).is_empty());
        assert_eq!(s.take(&r, WaitEnd::Reply), vec![(id(5), "Ann".to_string())]);
        assert_eq!(s, Sponsorings::default());
    }

    /// Every way a sponsorship ends releases both its entry and its claim.
    #[test]
    fn every_end_releases_the_entry_and_the_claim() {
        let r = room(3);
        for end in [WaitEnd::Reply, WaitEnd::Failed, WaitEnd::Left] {
            let mut s = Sponsorings::default();
            assert!(claim(r, id(5)));
            s.start(r, id(5), "Ann".into(), 1);
            s.mark_sent(&r, 2);
            assert_eq!(settle(&mut s, &r, end).len(), 1, "{end:?}");
            assert!(!s.contains(&r, id(5)), "{end:?}");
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
        assert!(!s.contains(&r, id(5)));
        assert!(!is_in_flight(&r, id(5)));
        // A refused attempt leaves no entry and releases the claim.
        let mut s = Sponsorings::default();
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

    /// A held click: Undo takes it back with nothing signed, the window's end
    /// takes it once, and a stale timer or a second Undo does nothing.
    #[test]
    fn a_held_sponsorship_is_undone_or_sent_once() {
        let r = room(4);
        // Undo in the window.
        let mut s = Sponsorings::default();
        assert!(claim(r, id(5)));
        s.hold(r, id(5), "Ann".into(), 10);
        assert!(
            !claim(r, id(5)),
            "a second click in the window does nothing"
        );
        // A sync in the window carries nothing of it.
        assert!(!s.unsent_before(&r, 11));
        s.mark_sent(&r, 11);
        assert!(s.take(&r, WaitEnd::Reply).is_empty());
        assert_eq!(settle_held(&mut s, &r, id(5), 10), Some("Ann".to_string()));
        assert!(!is_in_flight(&r, id(5)));
        assert_eq!(s, Sponsorings::default());
        // The window's end then finds nothing to send.
        assert_eq!(s.take_held(&r, id(5), 10), None);
        // The window ends first: taken once, and Undo after it is too late.
        assert!(claim(r, id(5)));
        s.hold(r, id(5), "Ann".into(), 12);
        assert_eq!(s.take_held(&r, id(5), 12), Some("Ann".to_string()));
        assert_eq!(s.take_held(&r, id(5), 12), None, "sent once");
        assert_eq!(settle_held(&mut s, &r, id(5), 12), None);
        assert!(is_in_flight(&r, id(5)), "still claimed until it concludes");
        release(&r, id(5));
        // An older attempt's timer does not take a newer hold.
        s.hold(r, id(5), "Ann".into(), 14);
        assert_eq!(s.take_held(&r, id(5), 13), None);
        // Leaving the room in the window cancels it.
        assert!(claim(r, id(5)));
        assert_eq!(settle(&mut s, &r, WaitEnd::Left).len(), 1);
        assert!(!is_in_flight(&r, id(5)));
    }

    /// One shared window, 0 meaning "send at once", and a test can set it.
    #[test]
    fn the_undo_window_is_the_shared_one_unless_a_test_sets_it() {
        assert_eq!(undo_window_ms(), sponsor::SPONSOR_UNDO_WINDOW_MS);
        set_undo_window_ms(Some(0));
        assert_eq!(undo_window_ms(), 0);
        set_undo_window_ms(None);
        assert_eq!(undo_window_ms(), sponsor::SPONSOR_UNDO_WINDOW_MS);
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
