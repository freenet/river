//! Sponsoring a newcomer (freenet/river#1222), as the web UI's
//! `conversation/newcomer_sponsor.rs` does.
//!
//! A newcomer (admitted by proof of work, not invited) carries a "NEW" marker on their name in
//! the member list and on their messages. For a viewer who can sponsor (the owner or a full
//! member, holding their key here) the marker is the Sponsor control: one press signs an
//! ordinary member record for the newcomer's key, invited by the viewer, and the outbox sends
//! it ([`super::outbox::Action::Sponsor`]). Who may sponsor whom and the delta are
//! `river_core::room_state::admission::sponsor`, the code riverctl and the web UI call.

use super::room::LiveRoom;
use crate::chat::model::{Newcomer, NewcomerMark};
use river_core::room_state::ChatRoomStateV1Delta;
use river_core::room_state::admission::sponsor::{self, SponsorOffer, SponsorRefusal};
use river_core::room_state::member::{AuthorizedMember, MemberId, MembersDelta};

/// The room's newcomers in its order, each with what its marker does for this viewer.
/// `name` gives each one's shown name.
pub fn newcomers(room: &LiveRoom, name: impl Fn(MemberId) -> String) -> Vec<Newcomer> {
    let state = &room.stored.room_state;
    let owner = &room.stored.owner_vk;
    // A viewer without the private half of their key here cannot sign one.
    let reader = room.stored.self_sk.as_ref().map(|sk| sk.verifying_key());
    let offer = sponsor::sponsor_offer(state, owner, reader.as_ref());
    let (sponsorable, full): (Vec<MemberId>, Option<(usize, usize)>) = match &offer {
        SponsorOffer::Sponsor(n) => (n.iter().map(|n| n.id).collect(), None),
        SponsorOffer::RoomNearlyFull { held, max } => (Vec::new(), Some((*held, *max))),
        SponsorOffer::NotASponsor => (Vec::new(), None),
    };
    let owner_id = MemberId::from(owner);
    let members = state.members.members_by_member_id();
    let banned: std::collections::HashSet<MemberId> = state
        .provisional
        .bans
        .iter()
        .map(|b| b.ban.target)
        .collect();
    let mut seen = std::collections::HashSet::new();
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
            mark: if sponsorable.contains(&id) {
                NewcomerMark::Sponsor
            } else if let Some((held, max)) = full {
                NewcomerMark::NearlyFull { held, max }
            } else {
                NewcomerMark::Inert
            },
        })
        .collect()
}

/// Why a sponsorship is not sent, in the app's words.
pub fn refusal_text(why: &SponsorRefusal) -> String {
    match why {
        SponsorRefusal::NotASponsor => {
            "Only the room's owner or a member can sponsor a newcomer.".into()
        }
        SponsorRefusal::NotANewcomer(_) => "They are no longer a newcomer.".into(),
        SponsorRefusal::Banned(_) => "They are banned.".into(),
        SponsorRefusal::NoSingleKey(_) | SponsorRefusal::KeyMismatch(_) => {
            "Their newcomer entry is ambiguous.".into()
        }
        SponsorRefusal::RoomNearlyFull { held, max } => nearly_full(*held, *max),
    }
}

/// Why nobody can be sponsored in a room this full.
pub fn nearly_full(held: usize, max: usize) -> String {
    format!("The room is nearly full ({held} of {max} members), so new members can't be sponsored.")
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
    .map_err(|why| refusal_text(&why))?;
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
