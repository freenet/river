//! Mints a fresh, signed invitation to a room, for the invite modal and the invite-via-DM picker.
use crate::components::members::{collect_invitation_secrets, Invitation};
use crate::room_data::RoomData;
use ed25519_dalek::SigningKey;
use river_core::room_state::member::{AuthorizedMember, Member};

/// Why a newcomer is offered no invitation. The desktop app says the same
/// (`apps/river-app/src/rooms/create.rs`).
pub(crate) const NEWCOMER_CANNOT_INVITE: &str =
    "Newcomers can't invite people yet. Once a member sponsors you, you can.";

/// What the dimmed Invite someone button says to a newcomer. The desktop app
/// says the same (`apps/river-app/src/chat/view.rs`).
pub(crate) const INVITE_AFTER_SPONSOR: &str = "Invite someone once a member sponsors you.";

/// Whether the Invite someone button is dimmed for the reader: a newcomer's
/// invitation would be signed by a key the room does not list as a member, so
/// the room would never accept the person who uses it. The same test refuses
/// the invitation itself ([`create_invitation`]).
pub(crate) fn invite_disabled(room: &RoomData) -> bool {
    room.is_self_newcomer()
}

pub(crate) async fn create_invitation(room: &RoomData) -> Result<Invitation, String> {
    let Some(inviter) = room.signing_key() else {
        return Err(
            "The local signing key for this room is unavailable, so an invitation cannot be created."
                .into(),
        );
    };
    // A newcomer's invitation would be signed by a key the room does not list
    // as a member, so the room would never accept the person who uses it.
    if invite_disabled(room) {
        return Err(NEWCOMER_CANNOT_INVITE.into());
    }
    let invitee_signing_key = SigningKey::generate(&mut rand::thread_rng());
    let member = Member {
        owner_member_id: room.owner_vk.into(),
        invited_by: inviter.verifying_key().into(),
        member_vk: invitee_signing_key.verifying_key(),
    };
    let mut member_bytes = Vec::new();
    ciborium::ser::into_writer(&member, &mut member_bytes)
        .map_err(|_| "Couldn't serialize membership claim. Try again.".to_string())?;
    let signature =
        crate::signing::sign_member_with_fallback(room.room_key(), member_bytes, inviter).await;
    // A private room carries the inviter's secrets so the invitee can read on join.
    let room_secrets = if room.is_private() {
        collect_invitation_secrets(&room.secrets)
    } else {
        Vec::new()
    };
    Ok(Invitation {
        room: room.owner_vk,
        invitee_signing_key,
        invitee: AuthorizedMember::with_signature(member, signature),
        room_secrets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room_data::test_minimal_room_data;
    use dioxus::prelude::*;
    use river_core::room_state::member::MemberId;
    use river_core::room_state::privacy::PrivacyMode;
    use river_core::room_state::provisional::{
        AdmissionEvidence, AuthorizedProvisionalMember, ProvisionalMember,
    };

    // Natively the delegate send fails at once, so the room's own key signs (the same bytes).
    fn mint(room: &RoomData) -> Result<Invitation, String> {
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            futures::executor::block_on(create_invitation(room))
        })
    }

    const OWNER: [u8; 32] = [3; 32];

    // `inviter` holds an invitation from the owner: a member who may invite.
    fn room(inviter: &SigningKey, private: bool) -> RoomData {
        let owner = SigningKey::from_bytes(&OWNER);
        let mut room = test_minimal_room_data(owner.verifying_key());
        room.self_sk = Some(inviter.clone());
        room.self_authorized_member = Some(AuthorizedMember::new(
            Member {
                owner_member_id: owner.verifying_key().into(),
                invited_by: owner.verifying_key().into(),
                member_vk: inviter.verifying_key(),
            },
            &owner,
        ));
        if private {
            room.room_state.configuration.configuration.privacy_mode = PrivacyMode::Private;
        }
        room
    }

    #[test]
    fn the_invitee_is_signed_by_the_inviter_for_the_candidate_room() {
        let inviter = SigningKey::from_bytes(&[7; 32]);
        let mut candidate = room(&inviter, false);
        candidate.secrets.insert(0, [1; 32]); // a stray secret in a public room must not travel
        let inv = mint(&candidate).expect("a room with a key mints");
        assert_eq!(inv.room, candidate.owner_vk);
        assert_eq!(
            inv.invitee.member.owner_member_id,
            MemberId::from(candidate.owner_vk)
        );
        assert_eq!(
            inv.invitee.member.invited_by,
            MemberId::from(inviter.verifying_key())
        );
        assert_eq!(
            inv.invitee.member.member_vk,
            inv.invitee_signing_key.verifying_key()
        );
        inv.invitee
            .verify_signature(&inviter.verifying_key())
            .expect("the contract accepts it");
        assert!(inv.room_secrets.is_empty());
    }

    #[test]
    fn a_private_room_carries_its_secrets() {
        let inviter = SigningKey::from_bytes(&[7; 32]);
        let mut candidate = room(&inviter, true);
        candidate
            .secrets
            .extend([(9, [9; 32]), (0, [1; 32]), (4, [4; 32])]);
        let inv = mint(&candidate).unwrap();
        assert_eq!(
            inv.room_secrets,
            vec![(0, [1; 32]), (4, [4; 32]), (9, [9; 32])]
        );
    }

    #[test]
    fn a_newcomer_is_told_why_and_gets_no_invitation() {
        // Admitted by proof of work: no member record and no stored invitation.
        let newcomer = SigningKey::from_bytes(&[7; 32]);
        let mut candidate = room(&newcomer, false);
        candidate.self_authorized_member = None;
        candidate
            .room_state
            .provisional
            .entries
            .push(AuthorizedProvisionalMember::new(
                &candidate.owner_vk,
                ProvisionalMember {
                    member_vk: newcomer.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 1 },
                },
                &newcomer,
            ));
        assert_eq!(
            mint(&candidate).err().as_deref(),
            Some(NEWCOMER_CANNOT_INVITE)
        );
        // Sponsored: listed as a member, the entry superseded. Now they may.
        let owner = SigningKey::from_bytes(&OWNER);
        candidate
            .room_state
            .members
            .members
            .push(AuthorizedMember::new(
                Member {
                    owner_member_id: owner.verifying_key().into(),
                    invited_by: owner.verifying_key().into(),
                    member_vk: newcomer.verifying_key(),
                },
                &owner,
            ));
        assert!(mint(&candidate).is_ok());
    }

    /// The desktop app refuses a newcomer's invitation in the same words. This
    /// side runs on every pull request, so a change to either copy fails here.
    #[test]
    fn the_desktop_app_says_the_same() {
        let desktop = include_str!("../../../../apps/river-app/src/rooms/create.rs");
        assert!(
            desktop.contains(&format!("\"{NEWCOMER_CANNOT_INVITE}\"")),
            "apps/river-app/src/rooms/create.rs no longer says {NEWCOMER_CANNOT_INVITE:?}"
        );
    }

    #[test]
    fn the_desktop_app_says_the_same_on_its_dimmed_invite_button() {
        let desktop = include_str!("../../../../apps/river-app/src/chat/view.rs");
        assert!(
            desktop.contains(&format!("\"{INVITE_AFTER_SPONSOR}\"")),
            "apps/river-app/src/chat/view.rs no longer says {INVITE_AFTER_SPONSOR:?}"
        );
        assert_eq!(
            INVITE_AFTER_SPONSOR,
            "Invite someone once a member sponsors you."
        );
    }

    /// The button is dimmed for a newcomer and for nobody else, and exactly
    /// when the invitation itself would be refused.
    #[test]
    fn the_invite_button_is_dimmed_for_a_newcomer_only() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let owner = SigningKey::from_bytes(&OWNER);
        let is_refused = |r: &RoomData| mint(r).err().as_deref() == Some(NEWCOMER_CANNOT_INVITE);

        // Invited member: enabled.
        let member = room(&key, false);
        assert!(!invite_disabled(&member));
        assert!(!is_refused(&member));

        // The owner: enabled.
        let mut as_owner = room(&owner, false);
        as_owner.self_authorized_member = None;
        assert!(!invite_disabled(&as_owner));
        assert!(!is_refused(&as_owner));

        // Newcomer: no member record, a provisional entry.
        let mut newcomer = room(&key, false);
        newcomer.self_authorized_member = None;
        newcomer
            .room_state
            .provisional
            .entries
            .push(AuthorizedProvisionalMember::new(
                &newcomer.owner_vk,
                ProvisionalMember {
                    member_vk: key.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 1 },
                },
                &key,
            ));
        assert!(invite_disabled(&newcomer));
        assert!(is_refused(&newcomer));
    }

    #[test]
    fn the_owner_and_a_listed_member_may_invite() {
        let owner = SigningKey::from_bytes(&OWNER);
        let mut as_owner = room(&owner, false);
        as_owner.self_authorized_member = None;
        assert!(mint(&as_owner).is_ok());

        let member = SigningKey::from_bytes(&[8; 32]);
        let mut listed = room(&member, false);
        let record = listed.self_authorized_member.take().unwrap();
        listed.room_state.members.members.push(record);
        assert!(mint(&listed).is_ok());
    }
}
