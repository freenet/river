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
//! `river_core::room_state::admission::sponsor`, the same code riverctl's
//! `member sponsor` and the desktop app call.
//!
//! The record is applied to the local room at once, as every other room change
//! is, and synced in the background. The marker then shows "sponsoring" until
//! the room's next UPDATE reply, an UPDATE error, or the 20 s cap of
//! `user_waits`, whichever comes first, and a toast says which. That reply is
//! not an acknowledgment of this record (see `user_waits`): it is the same
//! best-effort feedback the room's wait dots give.

use crate::components::app::{mark_needs_sync, CURRENT_ROOM, ROOMS};
use crate::components::toast::show_toast;
use dioxus::logger::tracing::{info, warn};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_scaffold::ComposableState;
use river_core::room_state::admission::sponsor::{self, SponsorOffer};
use river_core::room_state::member::MemberId;
use river_core::room_state::ChatRoomParametersV1;
use std::cell::RefCell;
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
    format!(
        "New. The room is nearly full ({held} of {max} members), so new members can't be sponsored."
    )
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
        MarkerMode::Sponsor => format!("Sponsor {name}. {INERT_TOOLTIP}"),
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

/// Sponsorships applied here and waiting for the room's next UPDATE reply, by
/// room and newcomer, with the name the toast uses. Local UI state only.
pub(crate) static SPONSORING: GlobalSignal<HashMap<(VerifyingKey, MemberId), String>> =
    Global::new(HashMap::new);

thread_local! {
    /// Sponsorships clicked and not finished, checked synchronously in the
    /// click handler, so a double click (two clicks before the first deferred
    /// closure runs) sends one record.
    static IN_FLIGHT: RefCell<HashSet<(VerifyingKey, MemberId)>> = RefCell::new(HashSet::new());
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

/// Sponsor `target` in `room`, from a click or key handler. No dialog: the
/// marker is offered only where the shared preflight allows it, and the action
/// checks again before it signs.
pub(crate) fn request_sponsor(room: VerifyingKey, target: MemberId, name: String) {
    if !claim(room, target) {
        return;
    }
    crate::util::defer(move || execute(room, target, name));
}

/// Sign and apply the sponsorship to `room_data`. `Err` is the reason shown.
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
    .map_err(|why| refusal_text(&why))?;
    let delta = sponsor::sponsor_delta(room, &sk, target_vk);
    let before = room_data.room_state.clone();
    room_data
        .room_state
        .apply_delta(
            &before,
            &ChatRoomParametersV1 { owner: *room },
            &Some(delta),
        )
        .map_err(|e| {
            warn!("The room did not take the sponsorship: {e}");
            "The room did not accept it.".to_string()
        })?;
    // The room keeps the record unless something removed it on the way in.
    if room_data
        .room_state
        .members
        .members_by_member_id()
        .get(&target)
        .is_some_and(|m| m.member.member_vk == target_vk)
    {
        Ok(())
    } else {
        room_data.room_state = before;
        Err("The room did not keep the new member.".into())
    }
}

/// The reason shown for a refusal, in the UI's words.
fn refusal_text(why: &sponsor::SponsorRefusal) -> String {
    use sponsor::SponsorRefusal::*;
    match why {
        NotASponsor => "Only the room owner or a member can sponsor a newcomer.".into(),
        NotANewcomer(_) => "They are no longer a newcomer.".into(),
        Banned(_) => "They are banned.".into(),
        NoSingleKey(_) | KeyMismatch(_) => "Their newcomer entry is ambiguous.".into(),
        RoomNearlyFull { held, max } => format!(
            "The room is nearly full ({held} of {max} members), so new members can't be sponsored."
        ),
    }
}

/// How many sponsorships this page has tried to sign (a test hook reads it).
pub(crate) static ATTEMPTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn execute(room: VerifyingKey, target: MemberId, name: String) {
    ATTEMPTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut result: Result<(), String> = Err("That room is no longer open.".into());
    ROOMS.with_mut(|rooms| {
        if let Some(room_data) = rooms.map.get_mut(&room) {
            result = sponsor_in(room_data, &room, target);
        }
    });
    match result {
        Ok(()) => {
            info!("Sponsored newcomer {target:?}");
            SPONSORING.with_mut(|s| {
                s.insert((room, target), name);
            });
            mark_needs_sync(room);
            crate::components::app::user_waits::mark_user_change(room);
        }
        Err(why) => {
            release(&room, target);
            show_toast(format!("Could not sponsor {name}. {why}"), None);
        }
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

/// The toast for a sponsorship whose room's wait ended this way, if any.
pub(crate) fn outcome_text(name: &str, end: WaitEnd) -> Option<String> {
    match end {
        WaitEnd::Reply => Some(format!("Sponsored {name}. They are now a member.")),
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

/// `room`'s wait ended: finish its sponsorships and say how. From a deferred
/// closure only.
pub(crate) fn note_wait_end(room: &VerifyingKey, end: WaitEnd) {
    let done: Vec<(MemberId, String)> = match SPONSORING.try_peek() {
        Ok(s) => s
            .iter()
            .filter(|((r, _), _)| r == room)
            .map(|((_, id), name)| (*id, name.clone()))
            .collect(),
        Err(_) => return,
    };
    if done.is_empty() {
        return;
    }
    SPONSORING.with_mut(|s| s.retain(|(r, _), _| r != room));
    for (id, name) in done {
        release(room, id);
        if let Some(text) = outcome_text(&name, end) {
            show_toast(text, None);
        }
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
        Ok(s) => s.contains_key(&(room, id)) || is_in_flight(&room, id),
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
        Ok(s) => {
            let mut v: Vec<(MemberId, String)> = s
                .iter()
                .filter(|((r, _), _)| r == room)
                .map(|((_, id), name)| (*id, name.clone()))
                .collect();
            v.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
            v
        }
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            Vec::new()
        }
    }
}

const CHIP: &str = "self-center inline-flex items-center gap-[3px] px-[5px] leading-4 text-[10.5px] font-bold uppercase tracking-[0.03em] rounded border";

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
    let room = room.or_else(|| CURRENT_ROOM.try_read().ok().and_then(|c| c.owner_key));
    let is_pending = pending(room, id);
    if !shown && !is_pending {
        return rsx! {};
    }
    if is_pending {
        let label = aria_label(mode, &name, true);
        return rsx! {
            button {
                "data-testid": testid,
                "data-sponsor-state": "pending",
                r#type: "button",
                disabled: true,
                "aria-busy": "true",
                "aria-label": "{label}",
                title: "{label}",
                class: "{CHIP} border-border-hover text-text-muted cursor-progress",
                "new · sponsoring…"
            }
        };
    }
    match (mode, room) {
        (MarkerMode::Sponsor, Some(room)) => {
            let label = aria_label(mode, &name, false);
            rsx! {
                // A native button: Enter and Space fire its click, and a tap is
                // a click, so no key or touch handler.
                button {
                    "data-testid": testid,
                    "data-sponsor-state": "sponsor",
                    r#type: "button",
                    "aria-label": "{label}",
                    title: "{SPONSOR_TOOLTIP}",
                    class: "{CHIP} border-[var(--color-link)] text-[var(--color-link)] cursor-pointer underline decoration-dotted underline-offset-2 hover:bg-surface focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--color-link)]",
                    onclick: {
                        let name = name.clone();
                        move |e: MouseEvent| {
                            // Inside a clickable row, the click is the marker's only.
                            e.stop_propagation();
                            request_sponsor(room, id, name.clone());
                        }
                    },
                    "new · sponsor"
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
            format!("Sponsor Ann. {INERT_TOOLTIP}")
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
        assert!(outcome_text("Ann", WaitEnd::Reply)
            .unwrap()
            .contains("now a member"));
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
