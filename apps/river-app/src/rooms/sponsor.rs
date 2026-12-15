//! Sponsoring a newcomer (freenet/river#1222), as the web UI's
//! `conversation/newcomer_sponsor.rs` does.
//!
//! A newcomer (admitted by proof of work, not invited) carries a "NEW" marker on their name in
//! the member list and on their messages. For a viewer who can sponsor (the owner or a full
//! member, holding their key here) the marker is the Sponsor control: one press signs an
//! ordinary member record for the newcomer's key, invited by the viewer, and the outbox sends
//! it ([`super::outbox::Action::Sponsor`]). Who may sponsor whom and the delta are
//! `river_core::room_state::admission::sponsor`, the code the web UI calls.

use super::room::LiveRoom;
use crate::chat::model::{Newcomer, NewcomerMark};
use river_core::room_state::admission::sponsor::{self, SponsorOffer};
use river_core::room_state::member::{AuthorizedMember, MemberId, MembersDelta};
use river_core::room_state::message::AuthorizedMessageV1;
use river_core::room_state::{ChatRoomStateV1, ChatRoomStateV1Delta};
use std::collections::HashSet;

/// The room's newcomers in its order, each with what its marker does for this viewer.
/// `name` gives each one's shown name.
///
/// Listed as the web UI's `newcomers_of` lists them (not the owner, not a member, not banned
/// as a newcomer). Who gets a Sponsor marker is river-core's shared `sponsor_offer` and
/// `sponsorable_newcomers`, the rule the web UI applies: a newcomer it does not offer (banned
/// as a member, or two entries under one id) keeps a plain marker, and a full room makes the
/// marker say why only for those it would otherwise offer.
/// Visible non-event messages in `state` in display order, so room view indexing and
/// newcomer `latest_message` numbering share one definition.
pub(super) fn visible_messages(
    state: &ChatRoomStateV1,
) -> impl Iterator<Item = &AuthorizedMessageV1> {
    state
        .recent_messages
        .display_messages()
        .filter(|m| !m.message.content.is_event())
}

pub fn newcomers(room: &LiveRoom, name: impl Fn(MemberId) -> String) -> Vec<Newcomer> {
    let state = &room.stored.room_state;
    let owner = &room.stored.owner_vk;
    // A viewer without the private half of their key here cannot sign one.
    let reader = room.stored.self_sk.as_ref().map(|sk| sk.verifying_key());
    let offer = sponsor::sponsor_offer(state, owner, reader.as_ref());
    let eligible: HashSet<MemberId> = sponsor::sponsorable_newcomers(state, owner)
        .into_iter()
        .map(|n| n.id)
        .collect();
    let owner_id = MemberId::from(owner);
    let members = state.members.members_by_member_id();
    let banned: HashSet<MemberId> = state
        .provisional
        .bans
        .iter()
        .map(|b| b.ban.target)
        .collect();
    let mut latest_by_author = std::collections::HashMap::new();
    for (i, m) in visible_messages(state).enumerate() {
        latest_by_author.insert(m.message.author, i as crate::chat::model::MessageId + 1);
    }
    let mut seen = HashSet::new();
    state
        .provisional
        .entries
        .iter()
        .map(|e| e.member_id())
        // The web UI's `newcomers_of`: not the owner, not a member, not banned as a newcomer.
        .filter(|id| *id != owner_id && !members.contains_key(id) && !banned.contains(id))
        .filter(|id| seen.insert(*id))
        .map(|id| Newcomer {
            uid: id.to_string(),
            full_id: id.0.0,
            name: name(id),
            mark: match &offer {
                SponsorOffer::Sponsor(_) if eligible.contains(&id) => NewcomerMark::Sponsor,
                SponsorOffer::RoomNearlyFull { held, max } if eligible.contains(&id) => {
                    NewcomerMark::NearlyFull {
                        held: *held,
                        max: *max,
                    }
                }
                _ => NewcomerMark::Inert,
            },
            latest_message: latest_by_author.get(&id).copied(),
        })
        .collect()
}

/// Whether `target` is still a newcomer here that a sponsorship could be about: a provisional
/// entry with no member record, not the owner and banned in neither list.
pub fn still_newcomer(room: &LiveRoom, target: MemberId) -> bool {
    let state = &room.stored.room_state;
    target != MemberId::from(&room.stored.owner_vk)
        && !state.members.members_by_member_id().contains_key(&target)
        && !sponsor::is_banned(state, target)
        && state
            .provisional
            .entries
            .iter()
            .any(|e| e.member_id() == target)
}

/// Whether a sponsorship of `target` has nothing left to do: they are a member now (by our
/// record or another member's) or banned.
pub fn settled(room: &LiveRoom, target: MemberId) -> bool {
    let state = &room.stored.room_state;
    state.members.members_by_member_id().contains_key(&target) || sponsor::is_banned(state, target)
}

/// The signed member record sponsoring `target`, against the room as it is now.
pub fn build(room: &LiveRoom, target: MemberId) -> Result<AuthorizedMember, String> {
    let sk = room
        .stored
        .self_sk
        .as_ref()
        .ok_or_else(|| "This computer doesn't have your key for this room.".to_owned())?;
    let owner = &room.stored.owner_vk;
    let vk = sponsor::sponsor_preflight(
        &room.stored.room_state,
        owner,
        &sk.verifying_key(),
        target,
        None,
    )
    .map_err(|why| why.to_string())?;
    let delta = sponsor::sponsor_delta(owner, sk, vk);
    delta
        .members
        .as_ref()
        .and_then(|m| m.added().first().cloned())
        .ok_or_else(|| "Nothing to sign.".to_owned())
}

/// The update that publishes `record`.
pub fn delta(record: &AuthorizedMember) -> ChatRoomStateV1Delta {
    ChatRoomStateV1Delta {
        members: Some(MembersDelta::new(vec![record.clone()])),
        ..Default::default()
    }
}

/// Whether `room` has the sponsored newcomer as a member under their key, by this record or
/// another member's sponsorship of the same key: either way there is nothing more to send.
pub fn held_in(room: &LiveRoom, record: &AuthorizedMember) -> bool {
    room.stored
        .room_state
        .members
        .members_by_member_id()
        .get(&record.member.id())
        .is_some_and(|m| m.member.member_vk == record.member.member_vk)
}

/// Whether `room` holds `record` itself as the newcomer's member record: our sponsorship, not
/// another member's of the same key.
pub fn ours_in(room: &LiveRoom, record: &AuthorizedMember) -> bool {
    room.stored
        .room_state
        .members
        .members_by_member_id()
        .get(&record.member.id())
        .is_some_and(|m| *m == record)
}

/// `room` with `record` applied, or why the room would not take it.
pub fn applied(room: &LiveRoom, record: &AuthorizedMember) -> Result<LiveRoom, String> {
    let mut next = room.clone();
    next.apply_delta(delta(record))
        .map_err(|e| format!("The room refused it: {e}"))?;
    if held_in(&next, record) {
        Ok(next)
    } else {
        Err(NOT_KEPT.into())
    }
}

/// Said when the room does not keep the new member.
pub const NOT_KEPT: &str = "The room did not keep them as a member.";

#[cfg(test)]
#[path = "sponsor_tests.rs"]
mod tests;
