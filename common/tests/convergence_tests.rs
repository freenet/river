//! Convergence tests for River contract state
//!
//! These tests verify that CRDT operations produce the same result regardless
//! of the order in which deltas are applied. For a proper CRDT implementation:
//! - Commutativity: apply(delta_a, apply(delta_b, state)) == apply(delta_b, apply(delta_a, state))
//! - Idempotency: apply(delta, apply(delta, state)) == apply(delta, state)
//!
//! Non-convergence bugs occur when:
//! - Order-dependent truncation (first N items from unordered iteration)
//! - Tie-breaking without deterministic secondary sort keys
//! - Using non-deterministic data structures for selection

use ed25519_dalek::SigningKey;
use freenet_scaffold::ComposableState;
use rand::rngs::OsRng;
use river_core::room_state::ban::{AuthorizedUserBan, BansV1, UserBan};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersDelta, MembersV1};
use river_core::room_state::message::{
    AuthorizedMessageV1, MessageId, MessageV1, MessagesV1, RoomMessageBody,
};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use std::time::SystemTime;

/// Helper to create a test member that's invited by a given inviter
fn create_test_member(owner_id: MemberId, invited_by: MemberId) -> (Member, SigningKey) {
    let signing_key = SigningKey::generate(&mut OsRng);
    let verifying_key = signing_key.verifying_key();
    let member = Member {
        owner_member_id: owner_id,
        invited_by,
        member_vk: verifying_key,
    };
    (member, signing_key)
}

/// Helper to create a properly signed authorized member
fn create_authorized_member(member: Member, inviter_signing_key: &SigningKey) -> AuthorizedMember {
    AuthorizedMember::new(member, inviter_signing_key)
}

/// Helper to create a test message from a member.
/// Members need messages to survive post_apply_cleanup pruning.
fn create_test_msg(
    owner_id: MemberId,
    author_id: MemberId,
    author_sk: &SigningKey,
    time_offset_secs: u64,
) -> AuthorizedMessageV1 {
    AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: owner_id,
            author: author_id,
            time: (SystemTime::now() + std::time::Duration::from_secs(time_offset_secs)).into(),
            content: RoomMessageBody::public(format!("msg from {:?}", author_id)),
        },
        author_sk,
    )
}

/// A room owned by `owner_sk`, holding nothing but an owner-signed
/// configuration: the default one with `edit` applied.
fn room_with_config(
    owner_sk: &SigningKey,
    edit: impl FnOnce(&mut Configuration),
) -> ChatRoomStateV1 {
    let mut config = Configuration {
        owner_member_id: owner_sk.verifying_key().into(),
        ..Default::default()
    };
    edit(&mut config);
    ChatRoomStateV1 {
        configuration: AuthorizedConfigurationV1::new(config, owner_sk),
        ..Default::default()
    }
}

/// Apply `delta` to `room` at ROOM level: every field's `apply_delta`, then
/// `post_apply_cleanup`, which is where the `max_members` cap, owner-ban
/// member removal and the `max_recent_messages` cap are decided.
fn apply_room_delta(
    room: &mut ChatRoomStateV1,
    parameters: &ChatRoomParametersV1,
    delta: ChatRoomStateV1Delta,
) {
    let parent = room.clone();
    room.apply_delta(&parent, parameters, &Some(delta))
        .expect("room apply_delta should succeed");
}

/// Normalize a room's held state: apply an empty-but-present room delta, so
/// every field re-applies its rules on what it holds and
/// `post_apply_cleanup` caps it.
fn normalize_room(room: &mut ChatRoomStateV1, parameters: &ChatRoomParametersV1) {
    apply_room_delta(room, parameters, ChatRoomStateV1Delta::default());
}

/// One message per member, signed by that member, so cleanup's prune has a
/// reason to keep each of them and only the cap decides who goes.
fn one_message_each(
    owner_id: MemberId,
    members: &[(AuthorizedMember, SigningKey)],
) -> Vec<AuthorizedMessageV1> {
    members
        .iter()
        .map(|(m, sk)| create_test_msg(owner_id, m.member.id(), sk, 0))
        .collect()
}

// =============================================================================
// MEMBER TRUNCATION CONVERGENCE TEST
// =============================================================================
//
// BUG LOCATION: member.rs:144-159
//
// The current implementation processes delta.added in iteration order:
//
//     for member in &delta.added {
//         if self.members.len() < max_members {
//             self.members.push(member.clone());
//         } else {
//             break;
//         }
//     }
//
// This means if we have capacity for 1 more member and receive delta [A, B]:
// - We add A, then break because we're at capacity
//
// If another peer receives delta [B, A]:
// - They add B, then break because they're at capacity
//
// Result: Different final states depending on delta order.
//
// FIX: Sort delta.added by MemberId before processing

#[test]
fn test_member_add_order_convergence() {
    // Create owner
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create two members to be added
    let (member_a, sk_a) = create_test_member(owner_id, owner_id);
    let (member_b, sk_b) = create_test_member(owner_id, owner_id);

    let auth_member_a = create_authorized_member(member_a.clone(), &owner_signing_key);
    let auth_member_b = create_authorized_member(member_b.clone(), &owner_signing_key);

    // Each member carries a message, so cleanup's prune keeps both and only
    // the cap decides.
    let msg_a = create_test_msg(owner_id, member_a.id(), &sk_a, 0);
    let msg_b = create_test_msg(owner_id, member_b.id(), &sk_b, 1);

    // Room with max_members = 1 (only room for one new member). The cap is
    // applied by `post_apply_cleanup` when the whole room delta is applied.
    let base = room_with_config(&owner_signing_key, |c| c.max_members = 1);

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // State A: Apply delta with order [member_a, member_b]
    let mut room_a = base.clone();
    apply_room_delta(
        &mut room_a,
        &parameters,
        ChatRoomStateV1Delta {
            members: Some(MembersDelta::new(vec![
                auth_member_a.clone(),
                auth_member_b.clone(),
            ])),
            recent_messages: Some(vec![msg_a.clone(), msg_b.clone()]),
            ..Default::default()
        },
    );
    let state_a = room_a.members;

    // State B: Apply delta with order [member_b, member_a]
    let mut room_b = base.clone();
    apply_room_delta(
        &mut room_b,
        &parameters,
        ChatRoomStateV1Delta {
            members: Some(MembersDelta::new(vec![
                auth_member_b.clone(),
                auth_member_a.clone(),
            ])),
            recent_messages: Some(vec![msg_b.clone(), msg_a.clone()]),
            ..Default::default()
        },
    );
    let state_b = room_b.members;

    // Both states should have exactly 1 member (due to max_members limit)
    assert_eq!(state_a.members.len(), 1, "State A should have 1 member");
    assert_eq!(state_b.members.len(), 1, "State B should have 1 member");

    // CONVERGENCE CHECK: Both states should have the SAME member
    // If this fails, it proves non-convergence due to order-dependent truncation
    let member_a_in_state_a = state_a
        .members
        .iter()
        .any(|m| m.member.id() == member_a.id());
    let member_b_in_state_a = state_a
        .members
        .iter()
        .any(|m| m.member.id() == member_b.id());
    let member_a_in_state_b = state_b
        .members
        .iter()
        .any(|m| m.member.id() == member_a.id());
    let member_b_in_state_b = state_b
        .members
        .iter()
        .any(|m| m.member.id() == member_b.id());

    // For convergence, the same member should be in both states
    assert_eq!(
        member_a_in_state_a, member_a_in_state_b,
        "Member A presence should be the same in both states. \
         State A has member A: {}, State B has member A: {}",
        member_a_in_state_a, member_a_in_state_b
    );
    assert_eq!(
        member_b_in_state_a, member_b_in_state_b,
        "Member B presence should be the same in both states. \
         State A has member B: {}, State B has member B: {}",
        member_b_in_state_a, member_b_in_state_b
    );

    // The actual convergence assertion
    assert_eq!(
        state_a
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        state_b
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        "CONVERGENCE FAILURE: Different delta orders produced different final states!\n\
         State A members: {:?}\n\
         State B members: {:?}",
        state_a
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        state_b
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>()
    );
}

// =============================================================================
// MEMBER EXCESS REMOVAL CONVERGENCE TEST
// =============================================================================
//
// BUG LOCATION: member.rs:256-267
//
// The current implementation uses max_by_key to find the member with the longest
// invite chain to remove:
//
//     let member_to_remove = self.members.iter()
//         .max_by_key(|m| self.get_invite_chain(m, parameters).unwrap().len())
//         .unwrap().member.id();
//
// When multiple members have the same invite chain length, max_by_key returns
// an arbitrary one (the last one encountered during iteration).
//
// FIX: Add secondary sort by member ID for deterministic tie-breaking

#[test]
fn test_member_removal_tiebreak_convergence() {
    // Create owner
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create three members, all invited directly by owner (same invite chain length = 0)
    let (member_a, sk_a) = create_test_member(owner_id, owner_id);
    let (member_b, sk_b) = create_test_member(owner_id, owner_id);
    let (member_c, sk_c) = create_test_member(owner_id, owner_id);

    let auth_member_a = create_authorized_member(member_a.clone(), &owner_signing_key);
    let auth_member_b = create_authorized_member(member_b.clone(), &owner_signing_key);
    let auth_member_c = create_authorized_member(member_c.clone(), &owner_signing_key);

    // One message each, so cleanup's prune keeps all three and only the cap
    // decides.
    let messages = one_message_each(
        owner_id,
        &[
            (auth_member_a.clone(), sk_a),
            (auth_member_b.clone(), sk_b),
            (auth_member_c.clone(), sk_c),
        ],
    );

    // Room with max_members = 2 (need to remove 1 of 3)
    let base = room_with_config(&owner_signing_key, |c| c.max_members = 2);

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // State A: Members in order [A, B, C]
    let mut room_a = base.clone();
    room_a.members = MembersV1 {
        members: vec![
            auth_member_a.clone(),
            auth_member_b.clone(),
            auth_member_c.clone(),
        ],
    };
    room_a.recent_messages.messages = messages.clone();
    normalize_room(&mut room_a, &parameters);
    let state_a = room_a.members;

    // State B: Members in order [C, B, A] (reversed)
    let mut room_b = base.clone();
    room_b.members = MembersV1 {
        members: vec![
            auth_member_c.clone(),
            auth_member_b.clone(),
            auth_member_a.clone(),
        ],
    };
    room_b.recent_messages.messages = messages.iter().rev().cloned().collect();
    normalize_room(&mut room_b, &parameters);
    let state_b = room_b.members;

    // Both should have 2 members after removing excess
    assert_eq!(state_a.members.len(), 2, "State A should have 2 members");
    assert_eq!(state_b.members.len(), 2, "State B should have 2 members");

    // CONVERGENCE CHECK: Both states should have the SAME members
    let mut ids_a: Vec<_> = state_a.members.iter().map(|m| m.member.id()).collect();
    let mut ids_b: Vec<_> = state_b.members.iter().map(|m| m.member.id()).collect();
    ids_a.sort();
    ids_b.sort();

    assert_eq!(
        ids_a, ids_b,
        "CONVERGENCE FAILURE: Different iteration orders produced different member sets!\n\
         State A members: {:?}\n\
         State B members: {:?}\n\
         All members had the same invite chain length, so tie-breaking was needed.",
        ids_a, ids_b
    );
}

// =============================================================================
// BAN EXCESS ORDER CONVERGENCE TEST
// =============================================================================
//
// BUG LOCATION: ban.rs:199-205
//
// When bans exceed the maximum, the code removes the oldest bans:
//
//     let mut extra_bans_vec = self.0.clone();
//     extra_bans_vec.sort_by_key(|ban| ban.ban.banned_at);
//     extra_bans_vec.reverse();
//
//     for ban in extra_bans_vec.iter().take(extra_bans as usize) {
//         invalid_bans.insert(ban.id(), BanValidationError::ExceededMaximumBans);
//     }
//
// (That code, and `BanValidationError`, have since been removed.)
//
// When multiple bans have the same timestamp, their relative order after sorting
// is undefined, leading to non-deterministic behavior.
//
// FIX: Add secondary sort by ban ID for deterministic ordering

#[test]
fn test_ban_excess_order_convergence() {
    // Create owner
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create members to ban
    let (member_a, _) = create_test_member(owner_id, owner_id);
    let (member_b, _) = create_test_member(owner_id, owner_id);
    let (member_c, _) = create_test_member(owner_id, owner_id);

    let auth_member_a = create_authorized_member(member_a.clone(), &owner_signing_key);
    let auth_member_b = create_authorized_member(member_b.clone(), &owner_signing_key);
    let auth_member_c = create_authorized_member(member_c.clone(), &owner_signing_key);

    // Use the SAME timestamp for all bans to trigger the bug
    let same_time = SystemTime::now();

    // Create three bans with identical timestamps
    let ban_a = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: same_time.into(),
            banned_user: member_a.id(),
        },
        owner_id,
        &owner_signing_key,
    );

    let ban_b = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: same_time.into(),
            banned_user: member_b.id(),
        },
        owner_id,
        &owner_signing_key,
    );

    let ban_c = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: same_time.into(),
            banned_user: member_c.id(),
        },
        owner_id,
        &owner_signing_key,
    );

    // Create parent state with max_user_bans = 2 (need to reject 1 of 3)
    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_user_bans = 2;
    parent_state.members = MembersV1 {
        members: vec![auth_member_a, auth_member_b, auth_member_c],
    };

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // State A: Bans in order [A, B, C]
    let bans_a = BansV1(vec![ban_a.clone(), ban_b.clone(), ban_c.clone()]);

    // State B: Bans in order [C, B, A] (reversed)
    let bans_b = BansV1(vec![ban_c.clone(), ban_b.clone(), ban_a.clone()]);

    // Check which bans are considered invalid (excess) in each state
    // We can't directly call get_invalid_bans since it's private, but we can
    // test via verify() which internally calls it
    let result_a = bans_a.verify(&parent_state, &parameters);
    let result_b = bans_b.verify(&parent_state, &parameters);

    // Both should fail verification (too many bans)
    assert!(result_a.is_err(), "State A should fail verification");
    assert!(result_b.is_err(), "State B should fail verification");

    // The error messages should identify the SAME ban as excess
    // If they identify different bans, we have non-convergence
    let err_a = result_a.unwrap_err();
    let err_b = result_b.unwrap_err();

    // Extract the ban IDs from error messages for comparison
    // This is a heuristic check; a proper fix would expose the invalid ban set
    assert_eq!(
        err_a, err_b,
        "CONVERGENCE FAILURE: Different ban orders identified different excess bans!\n\
         Error A: {}\n\
         Error B: {}\n\
         All bans had the same timestamp, so tie-breaking was needed.",
        err_a, err_b
    );
}

// =============================================================================
// MESSAGE PRUNE ORDER CONVERGENCE TEST
// =============================================================================
//
// BUG LOCATION: message.rs:190-197
//
// Messages are sorted by time and oldest are removed when exceeding max:
//
//     self.messages.sort_by(|a, b| a.message.time.cmp(&b.message.time));
//
//     if self.messages.len() > max_recent_messages {
//         self.messages.drain(0..self.messages.len() - max_recent_messages);
//     }
//
// When multiple messages have the same timestamp, their relative order after
// sorting is undefined (sort_by is not stable in the presence of equal keys
// without additional tie-breaking).
//
// FIX: Add secondary sort by message ID for deterministic ordering

#[test]
fn test_message_prune_order_convergence() {
    // Create owner
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Use the SAME timestamp for all messages to trigger the bug
    let same_time = SystemTime::now();

    // Create three messages with identical timestamps
    let msg_a = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: same_time.into(),
            content: RoomMessageBody::public("Message A".to_string()),
        },
        &owner_signing_key,
    );

    let msg_b = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: same_time.into(),
            content: RoomMessageBody::public("Message B".to_string()),
        },
        &owner_signing_key,
    );

    let msg_c = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: same_time.into(),
            content: RoomMessageBody::public("Message C".to_string()),
        },
        &owner_signing_key,
    );

    // Room with max_recent_messages = 2 (need to remove 1 of 3); cleanup
    // applies the cap.
    let base = room_with_config(&owner_signing_key, |c| {
        c.max_recent_messages = 2;
        c.max_message_size = 1000;
    });

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // State A: Messages in order [A, B, C]
    let mut room_a = base.clone();
    room_a.recent_messages = MessagesV1 {
        messages: vec![msg_a.clone(), msg_b.clone(), msg_c.clone()],
        ..Default::default()
    };
    normalize_room(&mut room_a, &parameters);
    let state_a = room_a.recent_messages;

    // State B: Messages in order [C, B, A] (reversed)
    let mut room_b = base.clone();
    room_b.recent_messages = MessagesV1 {
        messages: vec![msg_c.clone(), msg_b.clone(), msg_a.clone()],
        ..Default::default()
    };
    normalize_room(&mut room_b, &parameters);
    let state_b = room_b.recent_messages;

    // Both should have 2 messages after pruning
    assert_eq!(state_a.messages.len(), 2, "State A should have 2 messages");
    assert_eq!(state_b.messages.len(), 2, "State B should have 2 messages");

    // CONVERGENCE CHECK: Both states should have the SAME messages
    let mut ids_a: Vec<_> = state_a.messages.iter().map(|m| m.id()).collect();
    let mut ids_b: Vec<_> = state_b.messages.iter().map(|m| m.id()).collect();
    ids_a.sort();
    ids_b.sort();

    assert_eq!(
        ids_a, ids_b,
        "CONVERGENCE FAILURE: Different message orders produced different message sets!\n\
         State A messages: {:?}\n\
         State B messages: {:?}\n\
         All messages had the same timestamp, so tie-breaking was needed.",
        ids_a, ids_b
    );
}

// =============================================================================
// ADDITIONAL CONVERGENCE TESTS
// =============================================================================

/// Test that applying the same delta multiple times is idempotent
#[test]
fn test_member_delta_idempotency() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    let (member_a, _) = create_test_member(owner_id, owner_id);
    let auth_member_a = create_authorized_member(member_a.clone(), &owner_signing_key);

    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_members = 10;

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    let mut state = MembersV1::default();
    let delta = MembersDelta::new(vec![auth_member_a.clone()]);

    // Apply delta first time
    state
        .apply_delta(&parent_state, &parameters, &Some(delta.clone()))
        .expect("first apply_delta should succeed");

    let state_after_first = state.clone();

    // Apply same delta again
    state
        .apply_delta(&parent_state, &parameters, &Some(delta))
        .expect("second apply_delta should succeed");

    // State should be unchanged (idempotent)
    assert_eq!(
        state.members.len(),
        state_after_first.members.len(),
        "Applying delta twice should be idempotent"
    );
    assert_eq!(
        state
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        state_after_first
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        "Applying delta twice should produce identical state"
    );
}

/// Test that message delta application is idempotent
#[test]
fn test_message_delta_idempotency() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    let msg = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: SystemTime::now().into(),
            content: RoomMessageBody::public("Test message".to_string()),
        },
        &owner_signing_key,
    );

    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_recent_messages = 100;
    parent_state.configuration.configuration.max_message_size = 1000;

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    let mut state = MessagesV1::default();
    let delta = vec![msg.clone()];

    // Apply delta first time
    state
        .apply_delta(&parent_state, &parameters, &Some(delta.clone()))
        .expect("first apply_delta should succeed");

    let state_after_first = state.clone();

    // Apply same delta again
    state
        .apply_delta(&parent_state, &parameters, &Some(delta))
        .expect("second apply_delta should succeed");

    // State should be unchanged (idempotent)
    assert_eq!(
        state.messages.len(),
        state_after_first.messages.len(),
        "Applying delta twice should be idempotent"
    );
}

/// Test convergence with interleaved delta applications
#[test]
fn test_member_interleaved_deltas_convergence() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create four members
    let (member_a, _) = create_test_member(owner_id, owner_id);
    let (member_b, _) = create_test_member(owner_id, owner_id);
    let (member_c, _) = create_test_member(owner_id, owner_id);
    let (member_d, _) = create_test_member(owner_id, owner_id);

    let auth_a = create_authorized_member(member_a.clone(), &owner_signing_key);
    let auth_b = create_authorized_member(member_b.clone(), &owner_signing_key);
    let auth_c = create_authorized_member(member_c.clone(), &owner_signing_key);
    let auth_d = create_authorized_member(member_d.clone(), &owner_signing_key);

    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_members = 2;

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // Peer 1: Apply [A, B] then [C, D]
    let mut state_1 = MembersV1::default();
    let delta_1 = MembersDelta::new(vec![auth_a.clone(), auth_b.clone()]);
    state_1
        .apply_delta(&parent_state, &parameters, &Some(delta_1))
        .expect("apply_delta should succeed");
    let delta_2 = MembersDelta::new(vec![auth_c.clone(), auth_d.clone()]);
    state_1
        .apply_delta(&parent_state, &parameters, &Some(delta_2))
        .expect("apply_delta should succeed");

    // Peer 2: Apply [C, D] then [A, B]
    let mut state_2 = MembersV1::default();
    let delta_1 = MembersDelta::new(vec![auth_c.clone(), auth_d.clone()]);
    state_2
        .apply_delta(&parent_state, &parameters, &Some(delta_1))
        .expect("apply_delta should succeed");
    let delta_2 = MembersDelta::new(vec![auth_a.clone(), auth_b.clone()]);
    state_2
        .apply_delta(&parent_state, &parameters, &Some(delta_2))
        .expect("apply_delta should succeed");

    // Both should converge to the same state
    let mut ids_1: Vec<_> = state_1.members.iter().map(|m| m.member.id()).collect();
    let mut ids_2: Vec<_> = state_2.members.iter().map(|m| m.member.id()).collect();
    ids_1.sort();
    ids_2.sort();

    assert_eq!(
        ids_1, ids_2,
        "CONVERGENCE FAILURE: Different delta application orders produced different states!\n\
         Peer 1 applied [A,B] then [C,D]: {:?}\n\
         Peer 2 applied [C,D] then [A,B]: {:?}",
        ids_1, ids_2
    );
}

// =============================================================================
// STRESS TESTS WITH REALISTIC SIZES
// =============================================================================

/// Stress test: 50+ members with various invite chain depths
/// Tests that convergence holds under realistic member counts
#[test]
fn test_member_convergence_stress_50_members() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create a hierarchy of members with varying invite chain depths
    // Level 0: members invited directly by owner
    // Level 1: members invited by level 0
    // Level 2: members invited by level 1
    // etc.

    let mut all_members: Vec<(AuthorizedMember, SigningKey)> = Vec::new();
    let mut level_0_members: Vec<(AuthorizedMember, SigningKey)> = Vec::new();

    // Create 15 level-0 members (invited by owner)
    for _ in 0..15 {
        let (member, signing_key) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        level_0_members.push((auth_member.clone(), signing_key.clone()));
        all_members.push((auth_member, signing_key));
    }

    // Create 20 level-1 members (invited by level-0 members)
    let mut level_1_members: Vec<(AuthorizedMember, SigningKey)> = Vec::new();
    for i in 0..20 {
        let inviter_idx = i % level_0_members.len();
        let inviter = &level_0_members[inviter_idx];
        let (member, signing_key) = create_test_member(owner_id, inviter.0.member.id());
        let auth_member = create_authorized_member(member, &inviter.1);
        level_1_members.push((auth_member.clone(), signing_key.clone()));
        all_members.push((auth_member, signing_key));
    }

    // Create 15 level-2 members (invited by level-1 members)
    for i in 0..15 {
        let inviter_idx = i % level_1_members.len();
        let inviter = &level_1_members[inviter_idx];
        let (member, signing_key) = create_test_member(owner_id, inviter.0.member.id());
        let auth_member = create_authorized_member(member, &inviter.1);
        all_members.push((auth_member, signing_key));
    }

    assert_eq!(all_members.len(), 50);

    // Set max_members to 30 (need to remove 20). Every member carries a
    // message (max_recent_messages 100 > 50), so cleanup's prune keeps all 50
    // and only the cap decides.
    let base = room_with_config(&owner_signing_key, |c| c.max_members = 30);
    let messages = one_message_each(owner_id, &all_members);

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // Create multiple permutations of the member list
    let auth_members: Vec<AuthorizedMember> = all_members.iter().map(|(m, _)| m.clone()).collect();
    let capped = |members: Vec<AuthorizedMember>| {
        let mut room = base.clone();
        room.members = MembersV1 { members };
        room.recent_messages.messages = messages.clone();
        normalize_room(&mut room, &parameters);
        room.members
    };

    // State A: Original order
    let state_a = capped(auth_members.clone());

    // State B: Reversed order
    let mut reversed = auth_members.clone();
    reversed.reverse();
    let state_b = capped(reversed);

    // State C: Shuffled order (rotate by 17)
    let mut rotated = auth_members.clone();
    rotated.rotate_left(17);
    let state_c = capped(rotated);

    // All states should have exactly 30 members
    assert_eq!(state_a.members.len(), 30, "State A should have 30 members");
    assert_eq!(state_b.members.len(), 30, "State B should have 30 members");
    assert_eq!(state_c.members.len(), 30, "State C should have 30 members");

    // All states should have the SAME members
    let mut ids_a: Vec<_> = state_a.members.iter().map(|m| m.member.id()).collect();
    let mut ids_b: Vec<_> = state_b.members.iter().map(|m| m.member.id()).collect();
    let mut ids_c: Vec<_> = state_c.members.iter().map(|m| m.member.id()).collect();
    ids_a.sort();
    ids_b.sort();
    ids_c.sort();

    assert_eq!(
        ids_a, ids_b,
        "CONVERGENCE FAILURE: State A and B have different members"
    );
    assert_eq!(
        ids_b, ids_c,
        "CONVERGENCE FAILURE: State B and C have different members"
    );
}

/// Stress test: 100+ messages with mixed timestamps
#[test]
fn test_message_convergence_stress_100_messages() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    let base_time = SystemTime::now();
    let mut messages: Vec<AuthorizedMessageV1> = Vec::new();

    // Create 100 messages with various timestamps
    // Some will have the same timestamp to test tie-breaking
    for i in 0..100 {
        // Create groups of messages with same timestamp
        let time_offset = (i / 5) as u64; // 5 messages per timestamp
        let time = base_time + std::time::Duration::from_secs(time_offset);

        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: owner_id,
                time: time.into(),
                content: RoomMessageBody::public(format!("Message {}", i)),
            },
            &owner_signing_key,
        );
        messages.push(msg);
    }

    // Set max_recent_messages to 50; cleanup applies the cap.
    let base = room_with_config(&owner_signing_key, |c| {
        c.max_recent_messages = 50;
        c.max_message_size = 1000;
    });

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };
    let capped = |messages: Vec<AuthorizedMessageV1>| {
        let mut room = base.clone();
        room.recent_messages = MessagesV1 {
            messages,
            ..Default::default()
        };
        normalize_room(&mut room, &parameters);
        room.recent_messages
    };

    // State A: Original order
    let state_a = capped(messages.clone());

    // State B: Reversed order
    let mut reversed = messages.clone();
    reversed.reverse();
    let state_b = capped(reversed);

    // State C: Shuffled (interleaved)
    let mut interleaved: Vec<AuthorizedMessageV1> = Vec::new();
    let half = messages.len() / 2;
    for i in 0..half {
        interleaved.push(messages[i].clone());
        interleaved.push(messages[half + i].clone());
    }
    let state_c = capped(interleaved);

    // All states should have exactly 50 messages
    assert_eq!(state_a.messages.len(), 50);
    assert_eq!(state_b.messages.len(), 50);
    assert_eq!(state_c.messages.len(), 50);

    // All states should have the SAME messages
    let ids_a: Vec<_> = state_a.messages.iter().map(|m| m.id()).collect();
    let ids_b: Vec<_> = state_b.messages.iter().map(|m| m.id()).collect();
    let ids_c: Vec<_> = state_c.messages.iter().map(|m| m.id()).collect();

    // Messages should be in the same order (sorted by time, then by id)
    assert_eq!(
        ids_a, ids_b,
        "CONVERGENCE FAILURE: State A and B have different message order"
    );
    assert_eq!(
        ids_b, ids_c,
        "CONVERGENCE FAILURE: State B and C have different message order"
    );
}

/// Stress test: Multiple bans with same timestamps
#[test]
fn test_ban_convergence_stress_same_timestamps() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create 20 members
    let mut members: Vec<AuthorizedMember> = Vec::new();
    for _ in 0..20 {
        let (member, _) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        members.push(auth_member);
    }

    // Create 15 bans with the SAME timestamp
    let same_time = SystemTime::now();
    let mut bans: Vec<AuthorizedUserBan> = Vec::new();
    for member in members.iter().take(15) {
        let ban = AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: same_time.into(),
                banned_user: member.member.id(),
            },
            owner_id,
            &owner_signing_key,
        );
        bans.push(ban);
    }

    // Set max_user_bans to 10 (need to reject 5)
    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_user_bans = 10;
    parent_state.members = MembersV1 {
        members: members.clone(),
    };

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // The `max_user_bans` cap is now enforced deterministically in
    // `post_apply_cleanup` (sort by (enforcing, banned_at, ban_id); #410 review
    // round 1) instead of by the removed `identify_excess_bans`. Three orderings
    // of the same 15 same-timestamp bans must converge to the SAME capped set of
    // 10 — the same order-independence the original test guarded, now via the
    // deterministic ban-id tie-break in the eviction sort.
    let build = |ordered: Vec<AuthorizedUserBan>| {
        let mut s = parent_state.clone();
        s.bans = BansV1(ordered);
        s.post_apply_cleanup(&parameters).unwrap();
        s.bans
    };

    let bans_a = build(bans.clone());
    let mut reversed = bans.clone();
    reversed.reverse();
    let bans_b = build(reversed);
    let mut rotated = bans.clone();
    rotated.rotate_left(7);
    let bans_c = build(rotated);

    assert_eq!(
        bans_a, bans_b,
        "CONVERGENCE FAILURE: orderings A and B capped to different ban sets"
    );
    assert_eq!(
        bans_b, bans_c,
        "CONVERGENCE FAILURE: orderings B and C capped to different ban sets"
    );
    assert_eq!(
        bans_a.0.len(),
        10,
        "post_apply_cleanup must cap to max_user_bans (10)"
    );
}

// =============================================================================
// PROPERTY-BASED STYLE TESTS
// =============================================================================

/// Property test: Any permutation of member additions should produce the same state
#[test]
fn test_member_permutation_convergence() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create 10 members
    let mut members: Vec<AuthorizedMember> = Vec::new();
    for _ in 0..10 {
        let (member, _) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        members.push(auth_member);
    }

    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_members = 5;

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // Generate multiple permutations
    let permutations: Vec<Vec<AuthorizedMember>> = vec![
        members.clone(),
        members.iter().rev().cloned().collect(),
        {
            let mut p = members.clone();
            p.rotate_left(3);
            p
        },
        {
            let mut p = members.clone();
            p.rotate_right(5);
            p
        },
        {
            // Interleave odd and even indices
            let mut p: Vec<AuthorizedMember> = Vec::new();
            for i in (0..members.len()).step_by(2) {
                p.push(members[i].clone());
            }
            for i in (1..members.len()).step_by(2) {
                p.push(members[i].clone());
            }
            p
        },
    ];

    // Apply each permutation and collect resulting member IDs
    let mut results: Vec<Vec<MemberId>> = Vec::new();
    for perm in permutations {
        let mut state = MembersV1 { members: perm };
        state
            .apply_delta(&parent_state, &parameters, &None)
            .expect("apply_delta should succeed");
        let mut ids: Vec<_> = state.members.iter().map(|m| m.member.id()).collect();
        ids.sort();
        results.push(ids);
    }

    // All results should be identical
    let first = &results[0];
    for (i, result) in results.iter().enumerate().skip(1) {
        assert_eq!(
            first, result,
            "CONVERGENCE FAILURE: Permutation {} produced different result than permutation 0",
            i
        );
    }
}

/// Property test: Random operation sequences should converge
#[test]
fn test_random_operation_sequence_convergence() {
    use rand::seq::SliceRandom;
    use rand::SeedableRng;

    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create a pool of members
    let mut member_pool: Vec<(AuthorizedMember, SigningKey)> = Vec::new();
    for _ in 0..20 {
        let (member, signing_key) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        member_pool.push((auth_member, signing_key));
    }

    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_members = 8;

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // Create operation sequences (add members in different orders)
    let member_refs: Vec<&AuthorizedMember> = member_pool.iter().map(|(m, _)| m).collect();

    // Use a fixed seed for reproducibility
    let mut rng = rand::rngs::StdRng::seed_from_u64(42);

    let mut sequences: Vec<Vec<AuthorizedMember>> = Vec::new();
    for _ in 0..5 {
        let mut seq: Vec<&AuthorizedMember> = member_refs.clone();
        seq.shuffle(&mut rng);
        sequences.push(seq.into_iter().cloned().collect());
    }

    // Apply each sequence via deltas
    let mut final_states: Vec<Vec<MemberId>> = Vec::new();
    for seq in sequences {
        let mut state = MembersV1::default();
        // Apply in batches of 4
        for chunk in seq.chunks(4) {
            let delta = MembersDelta::new(chunk.to_vec());
            state
                .apply_delta(&parent_state, &parameters, &Some(delta))
                .expect("apply_delta should succeed");
        }
        let mut ids: Vec<_> = state.members.iter().map(|m| m.member.id()).collect();
        ids.sort();
        final_states.push(ids);
    }

    // All final states should be identical
    let first = &final_states[0];
    for (i, state) in final_states.iter().enumerate().skip(1) {
        assert_eq!(
            first, state,
            "CONVERGENCE FAILURE: Sequence {} produced different final state",
            i
        );
    }
}

/// Property test: Messages with varying max limits should converge
#[test]
fn test_message_varying_limits_convergence() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create 30 messages with distinct timestamps
    let base_time = SystemTime::now();
    let mut messages: Vec<AuthorizedMessageV1> = Vec::new();
    for i in 0..30 {
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: owner_id,
                time: (base_time + std::time::Duration::from_secs(i as u64)).into(),
                content: RoomMessageBody::public(format!("Message {}", i)),
            },
            &owner_signing_key,
        );
        messages.push(msg);
    }

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // Test with different max_recent_messages limits
    for max_messages in [5, 10, 15, 20, 25] {
        // Cleanup applies the `max_recent_messages` cap.
        let base = room_with_config(&owner_signing_key, |c| {
            c.max_recent_messages = max_messages;
            c.max_message_size = 1000;
        });
        let capped = |messages: Vec<AuthorizedMessageV1>| {
            let mut room = base.clone();
            room.recent_messages = MessagesV1 {
                messages,
                ..Default::default()
            };
            normalize_room(&mut room, &parameters);
            room.recent_messages
        };

        // Apply messages in different orders
        let state_forward = capped(messages.clone());

        let mut reversed = messages.clone();
        reversed.reverse();
        let state_backward = capped(reversed);

        // Verify convergence
        assert_eq!(
            state_forward.messages.len(),
            max_messages,
            "Forward state should have {} messages",
            max_messages
        );
        assert_eq!(
            state_backward.messages.len(),
            max_messages,
            "Backward state should have {} messages",
            max_messages
        );

        let ids_forward: Vec<_> = state_forward.messages.iter().map(|m| m.id()).collect();
        let ids_backward: Vec<_> = state_backward.messages.iter().map(|m| m.id()).collect();

        assert_eq!(
            ids_forward, ids_backward,
            "CONVERGENCE FAILURE: Different orders with max_messages={} produced different states",
            max_messages
        );
    }
}

// =============================================================================
// EDGE CASE TESTS
// =============================================================================

/// Edge case: Exactly at capacity (max_members)
#[test]
fn test_member_exactly_at_capacity() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create exactly 5 members
    let mut members: Vec<AuthorizedMember> = Vec::new();
    for _ in 0..5 {
        let (member, _) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        members.push(auth_member);
    }

    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_members = 5;

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // State A: Original order
    let mut state_a = MembersV1 {
        members: members.clone(),
    };
    state_a
        .apply_delta(&parent_state, &parameters, &None)
        .expect("apply_delta should succeed");

    // State B: Reversed order
    let mut reversed = members.clone();
    reversed.reverse();
    let mut state_b = MembersV1 { members: reversed };
    state_b
        .apply_delta(&parent_state, &parameters, &None)
        .expect("apply_delta should succeed");

    // Both should have exactly 5 members and the same members
    assert_eq!(state_a.members.len(), 5);
    assert_eq!(state_b.members.len(), 5);

    let mut ids_a: Vec<_> = state_a.members.iter().map(|m| m.member.id()).collect();
    let mut ids_b: Vec<_> = state_b.members.iter().map(|m| m.member.id()).collect();
    ids_a.sort();
    ids_b.sort();

    assert_eq!(ids_a, ids_b, "At capacity, all members should be preserved");
}

/// Edge case: One over capacity
#[test]
fn test_member_one_over_capacity() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create 6 members (one over capacity of 5), each with a message so
    // cleanup's prune keeps all six and only the cap decides.
    let mut with_keys: Vec<(AuthorizedMember, SigningKey)> = Vec::new();
    for _ in 0..6 {
        let (member, sk) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        with_keys.push((auth_member, sk));
    }
    let members: Vec<AuthorizedMember> = with_keys.iter().map(|(m, _)| m.clone()).collect();
    let messages = one_message_each(owner_id, &with_keys);

    let base = room_with_config(&owner_signing_key, |c| c.max_members = 5);

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };
    let capped = |members: Vec<AuthorizedMember>| {
        let mut room = base.clone();
        room.members = MembersV1 { members };
        room.recent_messages.messages = messages.clone();
        normalize_room(&mut room, &parameters);
        room.members
    };

    // State A: Original order
    let state_a = capped(members.clone());

    // State B: Reversed order
    let mut reversed = members.clone();
    reversed.reverse();
    let state_b = capped(reversed);

    // Both should have exactly 5 members
    assert_eq!(state_a.members.len(), 5);
    assert_eq!(state_b.members.len(), 5);

    let mut ids_a: Vec<_> = state_a.members.iter().map(|m| m.member.id()).collect();
    let mut ids_b: Vec<_> = state_b.members.iter().map(|m| m.member.id()).collect();
    ids_a.sort();
    ids_b.sort();

    assert_eq!(
        ids_a, ids_b,
        "One over capacity: same member should be removed regardless of order"
    );
}

/// Edge case: All messages with identical timestamps
#[test]
fn test_messages_all_identical_timestamps() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    let same_time = SystemTime::now();

    // Create 10 messages all with the same timestamp
    let mut messages: Vec<AuthorizedMessageV1> = Vec::new();
    for i in 0..10 {
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: owner_id,
                time: same_time.into(),
                content: RoomMessageBody::public(format!("Message {}", i)),
            },
            &owner_signing_key,
        );
        messages.push(msg);
    }

    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_recent_messages = 5;
    parent_state.configuration.configuration.max_message_size = 1000;

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // Multiple orderings
    let orderings: Vec<Vec<AuthorizedMessageV1>> = vec![
        messages.clone(),
        messages.iter().rev().cloned().collect(),
        {
            let mut r = messages.clone();
            r.rotate_left(3);
            r
        },
        {
            let mut r = messages.clone();
            r.rotate_right(7);
            r
        },
    ];

    let mut results: Vec<Vec<MessageId>> = Vec::new();
    for ordering in orderings {
        let mut state = MessagesV1 {
            messages: ordering,
            ..Default::default()
        };
        state
            .apply_delta(&parent_state, &parameters, &None)
            .expect("apply_delta should succeed");

        // Messages should be in deterministic order (by MessageId since timestamps are equal)
        let ids: Vec<_> = state.messages.iter().map(|m| m.id()).collect();
        results.push(ids);
    }

    // All results should be identical
    let first = &results[0];
    for (i, result) in results.iter().enumerate().skip(1) {
        assert_eq!(
            first, result,
            "CONVERGENCE FAILURE: Ordering {} produced different result with identical timestamps",
            i
        );
    }
}

/// Edge case: Deep invite chains (10+ levels)
#[test]
fn test_deep_invite_chains() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create a chain of 12 members, each inviting the next
    let mut chain: Vec<(AuthorizedMember, SigningKey)> = Vec::new();

    // First member invited by owner
    let (first_member, first_sk) = create_test_member(owner_id, owner_id);
    let first_auth = create_authorized_member(first_member.clone(), &owner_signing_key);
    chain.push((first_auth, first_sk));

    // Each subsequent member invited by the previous
    for _ in 1..12 {
        let (prev_auth, prev_sk) = chain.last().unwrap();
        let (member, signing_key) = create_test_member(owner_id, prev_auth.member.id());
        let auth_member = create_authorized_member(member, prev_sk);
        chain.push((auth_member, signing_key));
    }

    // Also create 3 members at depth 0 (invited by owner)
    let mut depth_0_members: Vec<(AuthorizedMember, SigningKey)> = Vec::new();
    for _ in 0..3 {
        let (member, sk) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        depth_0_members.push((auth_member, sk));
    }

    // Combine all members. Each carries a message, so cleanup's prune keeps
    // all 15 and only the cap decides.
    let mut all_with_keys: Vec<(AuthorizedMember, SigningKey)> = chain.clone();
    all_with_keys.extend(depth_0_members);
    let all_members: Vec<AuthorizedMember> = all_with_keys.iter().map(|(m, _)| m.clone()).collect();
    let messages = one_message_each(owner_id, &all_with_keys);

    // Set max_members to 10 (need to remove 5)
    let base = room_with_config(&owner_signing_key, |c| c.max_members = 10);

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };
    let capped = |members: Vec<AuthorizedMember>| {
        let mut room = base.clone();
        room.members = MembersV1 { members };
        room.recent_messages.messages = messages.clone();
        normalize_room(&mut room, &parameters);
        room.members
    };

    // The deepest members (end of chain) should be removed first
    let state_a = capped(all_members.clone());

    let mut reversed = all_members.clone();
    reversed.reverse();
    let state_b = capped(reversed);

    assert_eq!(state_a.members.len(), 10);
    assert_eq!(state_b.members.len(), 10);

    let mut ids_a: Vec<_> = state_a.members.iter().map(|m| m.member.id()).collect();
    let mut ids_b: Vec<_> = state_b.members.iter().map(|m| m.member.id()).collect();
    ids_a.sort();
    ids_b.sort();

    assert_eq!(
        ids_a, ids_b,
        "Deep invite chains: same members should be kept"
    );

    // Verify that the deepest chain members were removed (chain indices 7-11 have depth 8-12)
    let deep_chain_ids: Vec<MemberId> = chain[7..12].iter().map(|(m, _)| m.member.id()).collect();
    for deep_id in &deep_chain_ids {
        assert!(
            !ids_a.contains(deep_id),
            "Deep chain member should have been removed"
        );
    }
}

/// Edge case: Concurrent adds and removals (via bans)
#[test]
fn test_concurrent_adds_and_bans() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create 8 members, each with a message so cleanup's prune keeps every
    // unbanned one and only the bans and the cap decide.
    let mut with_keys: Vec<(AuthorizedMember, SigningKey)> = Vec::new();
    for _ in 0..8 {
        let (member, sk) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        with_keys.push((auth_member, sk));
    }
    let members: Vec<AuthorizedMember> = with_keys.iter().map(|(m, _)| m.clone()).collect();
    let messages = one_message_each(owner_id, &with_keys);

    // Ban 2 of them
    let ban_time = SystemTime::now();
    let bans = BansV1(vec![
        AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: ban_time.into(),
                banned_user: members[0].member.id(),
            },
            owner_id,
            &owner_signing_key,
        ),
        AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: ban_time.into(),
                banned_user: members[1].member.id(),
            },
            owner_id,
            &owner_signing_key,
        ),
    ]);

    // The room holds the bans; cleanup removes the banned members, then caps.
    let mut base = room_with_config(&owner_signing_key, |c| {
        c.max_members = 5;
        c.max_user_bans = 10;
    });
    base.bans = bans;

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };
    let capped = |members: Vec<AuthorizedMember>| {
        let mut room = base.clone();
        room.members = MembersV1 { members };
        room.recent_messages.messages = messages.clone();
        normalize_room(&mut room, &parameters);
        room.members
    };

    // Apply members in different orders
    let state_a = capped(members.clone());

    let mut reversed = members.clone();
    reversed.reverse();
    let state_b = capped(reversed);

    // Both should have 5 members (8 - 2 banned = 6, then capped to 5)
    assert_eq!(state_a.members.len(), 5);
    assert_eq!(state_b.members.len(), 5);

    // Banned members should not be present
    let ids_a: Vec<_> = state_a.members.iter().map(|m| m.member.id()).collect();
    assert!(!ids_a.contains(&members[0].member.id()));
    assert!(!ids_a.contains(&members[1].member.id()));

    let mut ids_a_sorted = ids_a.clone();
    let mut ids_b: Vec<_> = state_b.members.iter().map(|m| m.member.id()).collect();
    ids_a_sorted.sort();
    ids_b.sort();

    assert_eq!(ids_a_sorted, ids_b, "States should converge after bans");
}

// =============================================================================
// REGRESSION TESTS
// =============================================================================

/// Regression test: Member truncation bug
/// Before fix: First N members from delta were added based on iteration order
/// After fix: All members added, then excess removed deterministically
#[test]
fn test_regression_member_truncation_order_dependent() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create 5 members with same invite chain length, each with a message so
    // cleanup's prune keeps all five and only the cap decides.
    let mut with_keys: Vec<(AuthorizedMember, SigningKey)> = Vec::new();
    for _ in 0..5 {
        let (member, sk) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        with_keys.push((auth_member, sk));
    }
    let members: Vec<AuthorizedMember> = with_keys.iter().map(|(m, _)| m.clone()).collect();
    let messages = one_message_each(owner_id, &with_keys);

    let base = room_with_config(&owner_signing_key, |c| c.max_members = 2);

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // OLD BEHAVIOR (before fix):
    // - Delta [A, B, C, D, E] with max_members=2 would add A, B (first 2)
    // - Delta [E, D, C, B, A] with max_members=2 would add E, D (first 2)
    // Result: Different states!

    // NEW BEHAVIOR (after fix):
    // - All members are added first, then `post_apply_cleanup` removes the
    //   excess by longest chain + highest ID
    // - Since all have same chain length, the 2 members with LOWEST MemberIds are kept

    let applied = |members: Vec<AuthorizedMember>, messages: Vec<AuthorizedMessageV1>| {
        let mut room = base.clone();
        apply_room_delta(
            &mut room,
            &parameters,
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(members)),
                recent_messages: Some(messages),
                ..Default::default()
            },
        );
        room.members
    };

    let state_a = applied(members.clone(), messages.clone());

    let mut reversed = members.clone();
    reversed.reverse();
    let state_b = applied(reversed, messages.iter().rev().cloned().collect());

    // Both should have exactly 2 members
    assert_eq!(state_a.members.len(), 2);
    assert_eq!(state_b.members.len(), 2);

    // Both should have the SAME 2 members (the ones with lowest MemberIds)
    let mut ids_a: Vec<_> = state_a.members.iter().map(|m| m.member.id()).collect();
    let mut ids_b: Vec<_> = state_b.members.iter().map(|m| m.member.id()).collect();
    ids_a.sort();
    ids_b.sort();

    assert_eq!(
        ids_a, ids_b,
        "REGRESSION: Member truncation is still order-dependent!\n\
         This would have failed before the fix was applied."
    );

    // Verify the kept members have the lowest IDs among all 5
    let mut all_ids: Vec<_> = members.iter().map(|m| m.member.id()).collect();
    all_ids.sort();
    let expected_kept: Vec<MemberId> = all_ids[0..2].to_vec();

    assert_eq!(
        ids_a, expected_kept,
        "The members with lowest IDs should be kept"
    );
}

/// Regression test: Member excess removal tie-breaking
/// Before fix: max_by_key returned arbitrary member when chain lengths tied
/// After fix: Secondary sort by MemberId provides deterministic tie-breaking
#[test]
fn test_regression_member_excess_removal_tiebreak() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create 10 members all at same depth (invited by owner), each with a
    // message so cleanup's prune keeps all ten and only the cap decides.
    let mut with_keys: Vec<(AuthorizedMember, SigningKey)> = Vec::new();
    for _ in 0..10 {
        let (member, sk) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        with_keys.push((auth_member, sk));
    }
    let members: Vec<AuthorizedMember> = with_keys.iter().map(|(m, _)| m.clone()).collect();
    let messages = one_message_each(owner_id, &with_keys);

    let base = room_with_config(&owner_signing_key, |c| c.max_members = 5);

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // OLD BEHAVIOR (before fix):
    // max_by_key would return "the last element" when multiple had same chain length,
    // which depends on iteration order. Different orderings would remove different members.

    // NEW BEHAVIOR (after fix):
    // When chain lengths are equal, the member with highest MemberId is removed first.
    // This is deterministic regardless of iteration order.

    // Test 50 different orderings to increase confidence
    let mut first_result: Option<Vec<MemberId>> = None;

    for rotation in 0..10 {
        let mut rotated = members.clone();
        rotated.rotate_left(rotation);

        let mut room = base.clone();
        room.members = MembersV1 { members: rotated };
        room.recent_messages.messages = messages.clone();
        normalize_room(&mut room, &parameters);
        let state = room.members;

        let mut ids: Vec<_> = state.members.iter().map(|m| m.member.id()).collect();
        ids.sort();

        if let Some(ref first) = first_result {
            assert_eq!(
                first, &ids,
                "REGRESSION: Member excess removal tie-breaking is non-deterministic!\n\
                 Rotation {} produced different result. This would have failed before the fix.",
                rotation
            );
        } else {
            first_result = Some(ids);
        }
    }

    // Verify the 5 members with lowest IDs are kept
    let mut all_ids: Vec<_> = members.iter().map(|m| m.member.id()).collect();
    all_ids.sort();
    let expected_kept: Vec<MemberId> = all_ids[0..5].to_vec();

    assert_eq!(
        first_result.unwrap(),
        expected_kept,
        "The 5 members with lowest IDs should be kept"
    );
}

/// Regression test: Ban excess identification
/// Before fix: sort_by_key on timestamp was unstable for equal timestamps
/// After fix: Secondary sort by BanId provides deterministic ordering
#[test]
fn test_regression_ban_excess_identification() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create members to ban
    let mut members: Vec<AuthorizedMember> = Vec::new();
    for _ in 0..10 {
        let (member, _) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        members.push(auth_member);
    }

    // Create 8 bans with identical timestamps
    let same_time = SystemTime::now();
    let mut bans: Vec<AuthorizedUserBan> = Vec::new();
    for member in members.iter().take(8) {
        let ban = AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: same_time.into(),
                banned_user: member.member.id(),
            },
            owner_id,
            &owner_signing_key,
        );
        bans.push(ban);
    }

    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_user_bans = 5;
    parent_state.members = MembersV1 {
        members: members.clone(),
    };

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // OLD BEHAVIOR (before fix):
    // sort_by_key with equal timestamps would produce unstable ordering,
    // meaning different orderings of the same bans could identify different
    // bans as "excess".

    // NEW BEHAVIOR (after fix):
    // Secondary sort by BanId ensures deterministic identification of excess bans.

    // Capping now happens deterministically in `post_apply_cleanup` (sort by
    // (enforcing, banned_at, ban_id); #410 review round 1) rather than in the
    // removed `identify_excess_bans`. Every rotation of the same 8 same-timestamp
    // bans must cap to the SAME set of 5 — the ban-id tie-break keeps it
    // deterministic, which is the regression this test guards.
    let mut capped_sets: Vec<BansV1> = Vec::new();
    for rotation in 0..8 {
        let mut rotated = bans.clone();
        rotated.rotate_left(rotation);
        let mut state = parent_state.clone();
        state.bans = BansV1(rotated);
        state.post_apply_cleanup(&parameters).unwrap();
        capped_sets.push(state.bans);
    }

    let first = &capped_sets[0];
    for (i, capped) in capped_sets.iter().enumerate().skip(1) {
        assert_eq!(
            first, capped,
            "REGRESSION: ban capping is non-deterministic!\n\
             Rotation {} capped to a different set. This would have failed before the fix.",
            i
        );
    }

    // 8 bans capped to max_user_bans (5).
    assert_eq!(first.0.len(), 5, "Should cap to exactly 5 bans");
}

/// Regression test: Message pruning order
/// Before fix: sort_by on timestamp without secondary key was order-dependent
/// After fix: Secondary sort by MessageId provides deterministic pruning
#[test]
fn test_regression_message_pruning_order() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create 20 messages in groups of 4 with same timestamp
    let base_time = SystemTime::now();
    let mut messages: Vec<AuthorizedMessageV1> = Vec::new();
    for i in 0..20 {
        let time_offset = (i / 4) as u64; // 4 messages per timestamp
        let time = base_time + std::time::Duration::from_secs(time_offset);
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: owner_id,
                time: time.into(),
                content: RoomMessageBody::public(format!("Message {}", i)),
            },
            &owner_signing_key,
        );
        messages.push(msg);
    }

    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_recent_messages = 10;
    parent_state.configuration.configuration.max_message_size = 1000;

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // OLD BEHAVIOR (before fix):
    // Messages with same timestamp would have undefined relative order after sorting,
    // leading to non-deterministic pruning.

    // NEW BEHAVIOR (after fix):
    // Messages with same timestamp are sorted by MessageId as secondary key,
    // ensuring deterministic pruning.

    let mut first_result: Option<Vec<MessageId>> = None;

    for rotation in 0..10 {
        let mut rotated = messages.clone();
        rotated.rotate_left(rotation * 2);

        let mut state = MessagesV1 {
            messages: rotated,
            ..Default::default()
        };
        state
            .apply_delta(&parent_state, &parameters, &None)
            .expect("apply_delta should succeed");

        let ids: Vec<_> = state.messages.iter().map(|m| m.id()).collect();

        if let Some(ref first) = first_result {
            assert_eq!(
                first,
                &ids,
                "REGRESSION: Message pruning is non-deterministic!\n\
                 Rotation {} produced different message order. This would have failed before the fix.",
                rotation
            );
        } else {
            first_result = Some(ids);
        }
    }
}

// =============================================================================
// SERIALIZED COMMUTATIVITY TEST
// =============================================================================
//
// This test verifies that merge(A,B) == merge(B,A) at the serialized byte level.
// This is the ultimate convergence test: two peers starting from different initial
// states must produce identical serialized output after merging the other's state.

use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};

#[test]
fn test_full_state_merge_commutativity() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // Create members
    let (member_a, member_a_sk) = create_test_member(owner_id, owner_id);
    let (member_b, member_b_sk) = create_test_member(owner_id, owner_id);
    let (member_c, _member_c_sk) = create_test_member(owner_id, owner_id);

    let auth_member_a = create_authorized_member(member_a.clone(), &owner_signing_key);
    let auth_member_b = create_authorized_member(member_b.clone(), &owner_signing_key);
    let auth_member_c = create_authorized_member(member_c.clone(), &owner_signing_key);

    // Create member info
    let info_a = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo::new_public(member_a.id(), 1, "Alice".to_string()),
        &member_a_sk,
    );
    let info_b = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo::new_public(member_b.id(), 1, "Bob".to_string()),
        &member_b_sk,
    );
    let owner_info = AuthorizedMemberInfo::new(
        MemberInfo::new_public(owner_id, 1, "Owner".to_string()),
        &owner_signing_key,
    );

    // Create messages with different timestamps
    let time_1 = SystemTime::now();
    let time_2 = time_1 + std::time::Duration::from_secs(1);
    let time_3 = time_1 + std::time::Duration::from_secs(2);

    let msg_1 = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: time_1.into(),
            content: RoomMessageBody::public("Hello from owner".to_string()),
        },
        &owner_signing_key,
    );
    let msg_2 = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: owner_id,
            author: member_a.id(),
            time: time_2.into(),
            content: RoomMessageBody::public("Hello from Alice".to_string()),
        },
        &member_a_sk,
    );
    let msg_3 = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: owner_id,
            author: member_b.id(),
            time: time_3.into(),
            content: RoomMessageBody::public("Hello from Bob".to_string()),
        },
        &member_b_sk,
    );

    // ---- State A: has members [A, C], messages [1, 2], info [owner, A] ----
    let mut state_a = ChatRoomStateV1::default();
    state_a.configuration.configuration.max_members = 10;
    state_a.configuration.configuration.max_recent_messages = 100;
    state_a.configuration.configuration.max_message_size = 1000;
    state_a.members.members.push(auth_member_a.clone());
    state_a.members.members.push(auth_member_c.clone());
    state_a.recent_messages.messages.push(msg_1.clone());
    state_a.recent_messages.messages.push(msg_2.clone());
    state_a.member_info.member_info.push(owner_info.clone());
    state_a.member_info.member_info.push(info_a.clone());

    // ---- State B: has members [B, C], messages [1, 3], info [owner, B] ----
    let mut state_b = ChatRoomStateV1::default();
    state_b.configuration.configuration.max_members = 10;
    state_b.configuration.configuration.max_recent_messages = 100;
    state_b.configuration.configuration.max_message_size = 1000;
    state_b.members.members.push(auth_member_b.clone());
    state_b.members.members.push(auth_member_c.clone());
    state_b.recent_messages.messages.push(msg_1.clone());
    state_b.recent_messages.messages.push(msg_3.clone());
    state_b.member_info.member_info.push(owner_info.clone());
    state_b.member_info.member_info.push(info_b.clone());

    // ---- merge(A, B): start from A, merge in B ----
    let mut merged_ab = state_a.clone();
    merged_ab
        .merge(&state_a, &parameters, &state_b)
        .expect("merge A+B should succeed");

    // ---- merge(B, A): start from B, merge in A ----
    let mut merged_ba = state_b.clone();
    merged_ba
        .merge(&state_b, &parameters, &state_a)
        .expect("merge B+A should succeed");

    // Serialize both results
    let mut bytes_ab = Vec::new();
    ciborium::ser::into_writer(&merged_ab, &mut bytes_ab).expect("serialize merged_ab");
    let mut bytes_ba = Vec::new();
    ciborium::ser::into_writer(&merged_ba, &mut bytes_ba).expect("serialize merged_ba");

    // The serialized bytes must be identical
    assert_eq!(
        bytes_ab,
        bytes_ba,
        "COMMUTATIVITY FAILURE: merge(A,B) != merge(B,A) at byte level!\n\
         merged_ab members: {:?}\n\
         merged_ba members: {:?}\n\
         merged_ab messages: {:?}\n\
         merged_ba messages: {:?}\n\
         merged_ab member_info: {:?}\n\
         merged_ba member_info: {:?}",
        merged_ab
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        merged_ba
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        merged_ab
            .recent_messages
            .messages
            .iter()
            .map(|m| m.id())
            .collect::<Vec<_>>(),
        merged_ba
            .recent_messages
            .messages
            .iter()
            .map(|m| m.id())
            .collect::<Vec<_>>(),
        merged_ab
            .member_info
            .member_info
            .iter()
            .map(|i| i.member_info.member_id)
            .collect::<Vec<_>>(),
        merged_ba
            .member_info
            .member_info
            .iter()
            .map(|i| i.member_info.member_id)
            .collect::<Vec<_>>(),
    );
}

// =============================================================================
// REGRESSION TESTS
// =============================================================================

/// Regression test: Combined scenario testing all fixes together
/// This test exercises all the convergence fixes in a realistic scenario
#[test]
fn test_regression_combined_scenario() {
    let owner_signing_key = SigningKey::generate(&mut OsRng);
    let owner_verifying_key = owner_signing_key.verifying_key();
    let owner_id: MemberId = owner_verifying_key.into();

    // Create a realistic room state with:
    // - 30 members with varying invite depths
    // - 50 messages with some having same timestamps
    // - 8 bans with some having same timestamps

    // Create member hierarchy
    let mut members: Vec<(AuthorizedMember, SigningKey)> = Vec::new();
    let mut level_0: Vec<(AuthorizedMember, SigningKey)> = Vec::new();

    // 10 level-0 members
    for _ in 0..10 {
        let (member, signing_key) = create_test_member(owner_id, owner_id);
        let auth_member = create_authorized_member(member, &owner_signing_key);
        level_0.push((auth_member.clone(), signing_key.clone()));
        members.push((auth_member, signing_key));
    }

    // 15 level-1 members
    for i in 0..15 {
        let inviter = &level_0[i % level_0.len()];
        let (member, signing_key) = create_test_member(owner_id, inviter.0.member.id());
        let auth_member = create_authorized_member(member, &inviter.1);
        members.push((auth_member, signing_key));
    }

    // 5 level-2 members (these should be removed first when over capacity)
    for i in 0..5 {
        let inviter = &members[10 + (i % 15)]; // Pick from level-1
        let (member, signing_key) = create_test_member(owner_id, inviter.0.member.id());
        let auth_member = create_authorized_member(member, &inviter.1);
        members.push((auth_member, signing_key));
    }

    assert_eq!(members.len(), 30);

    // Create messages
    let base_time = SystemTime::now();
    let mut messages: Vec<AuthorizedMessageV1> = Vec::new();
    for i in 0..50 {
        let time_offset = (i / 3) as u64; // Groups of 3 with same timestamp
        let time = base_time + std::time::Duration::from_secs(time_offset);
        let author_idx = i % members.len();
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: members[author_idx].0.member.id(),
                time: time.into(),
                content: RoomMessageBody::public(format!("Message {}", i)),
            },
            &members[author_idx].1,
        );
        messages.push(msg);
    }

    // Create bans (ban some level-2 members)
    let ban_time = SystemTime::now();
    let mut bans: Vec<AuthorizedUserBan> = Vec::new();
    for i in 0..3 {
        let ban = AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: ban_time.into(), // Same timestamp
                banned_user: members[25 + i].0.member.id(), // Ban level-2 members
            },
            owner_id,
            &owner_signing_key,
        );
        bans.push(ban);
    }

    // Set up parent state with limits
    let mut parent_state = ChatRoomStateV1::default();
    parent_state.configuration.configuration.max_members = 20;
    parent_state.configuration.configuration.max_recent_messages = 30;
    parent_state.configuration.configuration.max_message_size = 1000;
    parent_state.configuration.configuration.max_user_bans = 10;
    parent_state.bans = BansV1(bans);

    let parameters = ChatRoomParametersV1 {
        owner: owner_verifying_key,
    };

    // Test convergence with multiple orderings
    let member_list: Vec<AuthorizedMember> = members.iter().map(|(m, _)| m.clone()).collect();

    let orderings = vec![
        (member_list.clone(), messages.clone()),
        (
            member_list.iter().rev().cloned().collect(),
            messages.iter().rev().cloned().collect(),
        ),
        (
            {
                let mut m = member_list.clone();
                m.rotate_left(11);
                m
            },
            {
                let mut msgs = messages.clone();
                msgs.rotate_left(17);
                msgs
            },
        ),
    ];

    let mut final_states: Vec<(Vec<MemberId>, Vec<MessageId>)> = Vec::new();

    for (member_ordering, msg_ordering) in orderings {
        // Update parent state with ordered members for message validation
        let mut local_parent = parent_state.clone();
        local_parent.members = MembersV1 {
            members: member_ordering.clone(),
        };
        local_parent
            .members
            .apply_delta(&parent_state, &parameters, &None)
            .expect("members apply_delta should succeed");

        // Apply messages
        let mut msg_state = MessagesV1 {
            messages: msg_ordering,
            ..Default::default()
        };
        msg_state
            .apply_delta(&local_parent, &parameters, &None)
            .expect("messages apply_delta should succeed");

        let mut member_ids: Vec<_> = local_parent
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect();
        member_ids.sort();

        let msg_ids: Vec<_> = msg_state.messages.iter().map(|m| m.id()).collect();

        final_states.push((member_ids, msg_ids));
    }

    // All final states should be identical
    let (first_members, first_messages) = &final_states[0];
    for (i, (members_result, messages_result)) in final_states.iter().enumerate().skip(1) {
        assert_eq!(
            first_members, members_result,
            "REGRESSION: Combined scenario - members don't converge for ordering {}",
            i
        );
        assert_eq!(
            first_messages, messages_result,
            "REGRESSION: Combined scenario - messages don't converge for ordering {}",
            i
        );
    }
}

// =============================================================================
// BAN + MEMBER MERGE CONVERGENCE TESTS
// =============================================================================
//
// These tests verify that merging two diverged states with bans and members
// works correctly. The key issue: the #[composable] macro applies field deltas
// in declaration order (bans before members). When state B has a ban from
// member X who doesn't exist in state A, the ban delta is applied before the
// member delta adds X. verify() must tolerate this.
//
// BUG: Before the fix, verify() in ban.rs would fail with
// "Banning member MemberId(...) not found in members list" because it checked
// parent_state.members (pre-merge state A) for a member only present in state B.
//
// FIX: Skip signature verification for banning members not yet in the members
// list during merge. clean_orphaned_bans post-hook removes invalid bans after
// all fields are applied.

use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};

/// Helper to create a signed configuration for tests
fn create_test_config(owner_sk: &SigningKey) -> AuthorizedConfigurationV1 {
    AuthorizedConfigurationV1::new(
        Configuration {
            max_members: 10,
            max_user_bans: 10,
            max_recent_messages: 100,
            max_message_size: 1000,
            ..Default::default()
        },
        owner_sk,
    )
}

/// Regression test: merge two states where state B has bans from a member
/// not present in state A. This is the exact scenario that caused the
/// "Banning member not found" error in production (Feb 2026).
///
/// Scenario: State A is stale (8 hours old). Member X joined after the snapshot,
/// invited Y, then banned Y. State B reflects the current state with X present
/// and Y already removed (ban took effect). When A merges B, the ban delta
/// arrives before the member delta, and verify() must tolerate X not being in
/// A's members list.
#[test]
fn test_merge_with_bans_from_member_not_in_other_state() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let owner_id: MemberId = owner_vk.into();

    let parameters = ChatRoomParametersV1 { owner: owner_vk };
    let config = create_test_config(&owner_sk);

    // Member X (invited by owner)
    let (member_x, member_x_sk) = create_test_member(owner_id, owner_id);
    let member_x_id = member_x.id();
    let auth_member_x = create_authorized_member(member_x.clone(), &owner_sk);

    // Member Y (invited by X — so X can ban Y)
    let (member_y, _) = create_test_member(owner_id, member_x_id);
    let member_y_id = member_y.id();

    // Member Z (invited by owner, present in both states)
    let (member_z, member_z_sk) = create_test_member(owner_id, owner_id);
    let auth_member_z = create_authorized_member(member_z.clone(), &owner_sk);

    // X bans Y (X is in Y's invite chain since X invited Y)
    let ban_y_by_x = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: SystemTime::now().into(),
            banned_user: member_y_id,
        },
        member_x_id,
        &member_x_sk,
    );

    // Messages so members survive post_apply_cleanup
    let msg_x = create_test_msg(owner_id, member_x_id, &member_x_sk, 0);
    let msg_z = create_test_msg(owner_id, member_z.id(), &member_z_sk, 1);

    // ---- State A (stale): has Z only, no bans, never saw X or Y ----
    let state_a = ChatRoomStateV1 {
        configuration: config.clone(),
        members: MembersV1 {
            members: vec![auth_member_z.clone()],
        },
        recent_messages: MessagesV1 {
            messages: vec![msg_z.clone()],
            ..Default::default()
        },
        ..Default::default()
    };

    // ---- State B (current): has X and Z; Y already removed by ban ----
    let state_b = ChatRoomStateV1 {
        configuration: config,
        members: MembersV1 {
            members: vec![auth_member_x.clone(), auth_member_z.clone()],
        },
        bans: BansV1(vec![ban_y_by_x.clone()]),
        recent_messages: MessagesV1 {
            messages: vec![msg_x, msg_z],
            ..Default::default()
        },
        ..Default::default()
    };

    // merge(A, B) — A doesn't have member X, but B's ban references X as banned_by.
    // The ban delta is applied BEFORE the member delta (field order in struct).
    // This is where the old code would fail with "Banning member not found".
    let mut merged_ab = state_a.clone();
    merged_ab
        .merge(&state_a, &parameters, &state_b)
        .expect("merge A+B should succeed — banning member X is added by members delta");

    // X should be in final state, Y was already removed, Z present
    let final_member_ids: Vec<MemberId> = merged_ab
        .members
        .members
        .iter()
        .map(|m| m.member.id())
        .collect();
    assert!(
        final_member_ids.contains(&member_x_id),
        "Member X should be present after merge"
    );
    assert!(
        !final_member_ids.contains(&member_y_id),
        "Member Y should not appear (already removed in state B)"
    );
    assert!(
        final_member_ids.contains(&member_z.id()),
        "Member Z should be present after merge"
    );

    // Ban should be retained since X is in final members
    assert_eq!(merged_ab.bans.0.len(), 1, "Ban should be retained");
    assert_eq!(merged_ab.bans.0[0].banned_by, member_x_id);

    // Final state must pass verification
    assert!(
        merged_ab.verify(&merged_ab, &parameters).is_ok(),
        "Merged state should verify: {:?}",
        merged_ab.verify(&merged_ab, &parameters)
    );
}

/// Commutativity test: merge(A,B) == merge(B,A) when states have diverged
/// with owner-issued bans. Both orderings must produce identical serialized output.
///
/// Uses owner bans to avoid invite chain complications — the key test here is
/// that merge with bans from unknown members is commutative.
#[test]
fn test_merge_commutativity_with_owner_bans() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let owner_id: MemberId = owner_vk.into();

    let parameters = ChatRoomParametersV1 { owner: owner_vk };
    let config = create_test_config(&owner_sk);

    // All members invited by owner
    let (member_a, member_a_sk) = create_test_member(owner_id, owner_id);
    let member_a_id = member_a.id();
    let auth_member_a = create_authorized_member(member_a.clone(), &owner_sk);

    let (member_b, member_b_sk) = create_test_member(owner_id, owner_id);
    let auth_member_b = create_authorized_member(member_b.clone(), &owner_sk);

    let (member_c, member_c_sk) = create_test_member(owner_id, owner_id);
    let auth_member_c = create_authorized_member(member_c.clone(), &owner_sk);

    let (member_d, member_d_sk) = create_test_member(owner_id, owner_id);
    let member_d_id = member_d.id();
    let auth_member_d = create_authorized_member(member_d.clone(), &owner_sk);

    // Owner bans A (in state 2)
    let ban_a = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: SystemTime::now().into(),
            banned_user: member_a_id,
        },
        owner_id,
        &owner_sk,
    );

    // Owner bans D (in state 1)
    let ban_d = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: (SystemTime::now() + std::time::Duration::from_secs(1)).into(),
            banned_user: member_d_id,
        },
        owner_id,
        &owner_sk,
    );

    // Messages so members survive post_apply_cleanup
    let msg_a = create_test_msg(owner_id, member_a_id, &member_a_sk, 0);
    let msg_b = create_test_msg(owner_id, member_b.id(), &member_b_sk, 1);
    let msg_c = create_test_msg(owner_id, member_c.id(), &member_c_sk, 2);
    let msg_d = create_test_msg(owner_id, member_d_id, &member_d_sk, 3);

    // ---- State 1: has A, B, C; owner banned D (D removed) ----
    let state_1 = ChatRoomStateV1 {
        configuration: config.clone(),
        members: MembersV1 {
            members: vec![
                auth_member_a.clone(),
                auth_member_b.clone(),
                auth_member_c.clone(),
            ],
        },
        bans: BansV1(vec![ban_d.clone()]),
        recent_messages: MessagesV1 {
            messages: vec![msg_a.clone(), msg_b.clone(), msg_c.clone()],
            ..Default::default()
        },
        ..Default::default()
    };

    // ---- State 2: has B, C, D; owner banned A (A removed) ----
    let state_2 = ChatRoomStateV1 {
        configuration: config,
        members: MembersV1 {
            members: vec![
                auth_member_b.clone(),
                auth_member_c.clone(),
                auth_member_d.clone(),
            ],
        },
        bans: BansV1(vec![ban_a.clone()]),
        recent_messages: MessagesV1 {
            messages: vec![msg_b, msg_c, msg_d],
            ..Default::default()
        },
        ..Default::default()
    };

    // merge(1, 2)
    let mut merged_12 = state_1.clone();
    merged_12
        .merge(&state_1, &parameters, &state_2)
        .expect("merge 1+2 should succeed");

    // merge(2, 1)
    let mut merged_21 = state_2.clone();
    merged_21
        .merge(&state_2, &parameters, &state_1)
        .expect("merge 2+1 should succeed");

    // Both A and D should be banned, B and C should remain
    for (label, merged) in [("merged_12", &merged_12), ("merged_21", &merged_21)] {
        let ids: Vec<MemberId> = merged
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect();
        assert!(!ids.contains(&member_a_id), "{}: A should be banned", label);
        assert!(ids.contains(&member_b.id()), "{}: B should remain", label);
        assert!(ids.contains(&member_c.id()), "{}: C should remain", label);
        assert!(!ids.contains(&member_d_id), "{}: D should be banned", label);
        assert!(
            merged.verify(merged, &parameters).is_ok(),
            "{} should verify: {:?}",
            label,
            merged.verify(merged, &parameters)
        );
    }

    // Serialized bytes must be identical (commutativity)
    let mut bytes_12 = Vec::new();
    ciborium::ser::into_writer(&merged_12, &mut bytes_12).expect("serialize merged_12");
    let mut bytes_21 = Vec::new();
    ciborium::ser::into_writer(&merged_21, &mut bytes_21).expect("serialize merged_21");

    assert_eq!(
        bytes_12,
        bytes_21,
        "COMMUTATIVITY FAILURE: merge(1,2) != merge(2,1) with diverged owner bans!\n\
         merged_12 members: {:?}\nmerged_21 members: {:?}\n\
         merged_12 bans: {:?}\nmerged_21 bans: {:?}",
        merged_12
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        merged_21
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        merged_12
            .bans
            .0
            .iter()
            .map(|b| (b.banned_by, b.ban.banned_user))
            .collect::<Vec<_>>(),
        merged_21
            .bans
            .0
            .iter()
            .map(|b| (b.banned_by, b.ban.banned_user))
            .collect::<Vec<_>>(),
    );
}

/// Test cascade ban cleanup across merge: member A bans member B, then A
/// gets banned by owner. After merge, A's ban of B should be cleaned by
/// the orphaned bans hook.
#[test]
fn test_merge_cascade_ban_cleanup() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let owner_id: MemberId = owner_vk.into();

    let parameters = ChatRoomParametersV1 { owner: owner_vk };
    let config = create_test_config(&owner_sk);

    // A (invited by owner), B (invited by A)
    let (member_a, member_a_sk) = create_test_member(owner_id, owner_id);
    let member_a_id = member_a.id();
    let auth_member_a = create_authorized_member(member_a.clone(), &owner_sk);

    let (member_b, member_b_sk) = create_test_member(owner_id, member_a_id);
    let member_b_id = member_b.id();
    let auth_member_b = create_authorized_member(member_b.clone(), &member_a_sk);

    let (member_c, member_c_sk) = create_test_member(owner_id, owner_id);
    let auth_member_c = create_authorized_member(member_c.clone(), &owner_sk);

    // A bans B
    let ban_b_by_a = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: SystemTime::now().into(),
            banned_user: member_b_id,
        },
        member_a_id,
        &member_a_sk,
    );

    // Owner bans A
    let ban_a_by_owner = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: (SystemTime::now() + std::time::Duration::from_secs(1)).into(),
            banned_user: member_a_id,
        },
        owner_id,
        &owner_sk,
    );

    // Messages so members survive post_apply_cleanup (A and B will be banned/cascade-removed,
    // but C needs a message to survive pruning)
    let msg_a = create_test_msg(owner_id, member_a_id, &member_a_sk, 0);
    let msg_b = create_test_msg(owner_id, member_b_id, &member_b_sk, 1);
    let msg_c = create_test_msg(owner_id, member_c.id(), &member_c_sk, 2);

    // ---- State old: A, B, C present, A banned B ----
    let state_old = ChatRoomStateV1 {
        configuration: config.clone(),
        members: MembersV1 {
            members: vec![
                auth_member_a.clone(),
                auth_member_b.clone(),
                auth_member_c.clone(),
            ],
        },
        bans: BansV1(vec![ban_b_by_a.clone()]),
        recent_messages: MessagesV1 {
            messages: vec![msg_a.clone(), msg_b.clone(), msg_c.clone()],
            ..Default::default()
        },
        ..Default::default()
    };

    // ---- State new: same members but owner also bans A ----
    let state_new = ChatRoomStateV1 {
        configuration: config,
        members: MembersV1 {
            members: vec![
                auth_member_a.clone(),
                auth_member_b.clone(),
                auth_member_c.clone(),
            ],
        },
        bans: BansV1(vec![ban_b_by_a.clone(), ban_a_by_owner.clone()]),
        recent_messages: MessagesV1 {
            messages: vec![msg_a, msg_b, msg_c],
            ..Default::default()
        },
        ..Default::default()
    };

    // Merge
    let mut merged = state_old.clone();
    merged
        .merge(&state_old, &parameters, &state_new)
        .expect("merge should succeed");

    // A should be removed (banned by owner). B also removed (invited by A, cascade).
    let final_ids: Vec<MemberId> = merged
        .members
        .members
        .iter()
        .map(|m| m.member.id())
        .collect();
    assert!(
        !final_ids.contains(&member_a_id),
        "A should be removed (banned by owner)"
    );
    assert!(
        !final_ids.contains(&member_b_id),
        "B should be cascade-removed (invited by banned A)"
    );
    assert!(
        final_ids.contains(&member_c.id()),
        "C should remain (invited by owner)"
    );

    // A's ban of B should be cleaned (A no longer a member and not owner)
    // Only owner's ban of A should remain
    assert_eq!(
        merged.bans.0.len(),
        1,
        "Only owner's ban should remain after orphan cleanup. Got: {:?}",
        merged
            .bans
            .0
            .iter()
            .map(|b| (b.banned_by, b.ban.banned_user))
            .collect::<Vec<_>>()
    );
    assert_eq!(merged.bans.0[0].banned_by, owner_id);

    // Must verify
    assert!(
        merged.verify(&merged, &parameters).is_ok(),
        "Merged state should verify: {:?}",
        merged.verify(&merged, &parameters)
    );
}

/// Test merge commutativity with cascade: owner bans a member who had
/// invited sub-members and issued bans. Both merge orderings must produce
/// identical results. This tests that verify_member_invite correctly handles
/// inviters that are also in the delta (both inviter and invitee being added
/// in the same merge).
#[test]
fn test_merge_cascade_ban_commutativity() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let owner_id: MemberId = owner_vk.into();

    let parameters = ChatRoomParametersV1 { owner: owner_vk };
    let config = create_test_config(&owner_sk);

    // A (invited by owner), B (invited by A), C (invited by owner)
    let (member_a, member_a_sk) = create_test_member(owner_id, owner_id);
    let member_a_id = member_a.id();
    let auth_member_a = create_authorized_member(member_a.clone(), &owner_sk);

    let (member_b, _) = create_test_member(owner_id, member_a_id);
    let member_b_id = member_b.id();
    let auth_member_b = create_authorized_member(member_b.clone(), &member_a_sk);

    let (member_c, _) = create_test_member(owner_id, owner_id);
    let auth_member_c = create_authorized_member(member_c.clone(), &owner_sk);

    // A bans B
    let ban_b_by_a = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: SystemTime::now().into(),
            banned_user: member_b_id,
        },
        member_a_id,
        &member_a_sk,
    );

    // Owner bans A
    let ban_a_by_owner = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: (SystemTime::now() + std::time::Duration::from_secs(1)).into(),
            banned_user: member_a_id,
        },
        owner_id,
        &owner_sk,
    );

    // ---- State S1: has A, B, C; A banned B ----
    let state_s1 = ChatRoomStateV1 {
        configuration: config.clone(),
        members: MembersV1 {
            members: vec![
                auth_member_a.clone(),
                auth_member_b.clone(),
                auth_member_c.clone(),
            ],
        },
        bans: BansV1(vec![ban_b_by_a.clone()]),
        ..Default::default()
    };

    // ---- State S2: has C only; owner banned A (B cascade-removed, A's ban orphaned) ----
    let state_s2 = ChatRoomStateV1 {
        configuration: config,
        members: MembersV1 {
            members: vec![auth_member_c.clone()],
        },
        bans: BansV1(vec![ban_a_by_owner.clone()]),
        ..Default::default()
    };

    // merge(S1, S2): S1 receives owner's ban of A
    let mut merged_12 = state_s1.clone();
    merged_12
        .merge(&state_s1, &parameters, &state_s2)
        .expect("merge S1+S2 should succeed");

    // merge(S2, S1): S2 receives A, B (where B's inviter A is also in delta)
    // This previously failed with "Inviter not found" because verify_member_invite
    // didn't check the delta for inviters.
    let mut merged_21 = state_s2.clone();
    merged_21
        .merge(&state_s2, &parameters, &state_s1)
        .expect("merge S2+S1 should succeed — inviter A is in same delta as B");

    // Both must verify
    assert!(
        merged_12.verify(&merged_12, &parameters).is_ok(),
        "merged_12 should verify: {:?}",
        merged_12.verify(&merged_12, &parameters)
    );
    assert!(
        merged_21.verify(&merged_21, &parameters).is_ok(),
        "merged_21 should verify: {:?}",
        merged_21.verify(&merged_21, &parameters)
    );

    // Commutativity: serialized bytes must be identical
    let mut bytes_12 = Vec::new();
    ciborium::ser::into_writer(&merged_12, &mut bytes_12).expect("serialize");
    let mut bytes_21 = Vec::new();
    ciborium::ser::into_writer(&merged_21, &mut bytes_21).expect("serialize");

    assert_eq!(
        bytes_12,
        bytes_21,
        "COMMUTATIVITY FAILURE: merge with cascade bans!\n\
         merged_12 members: {:?}\nmerged_21 members: {:?}\n\
         merged_12 bans: {:?}\nmerged_21 bans: {:?}",
        merged_12
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        merged_21
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect::<Vec<_>>(),
        merged_12
            .bans
            .0
            .iter()
            .map(|b| (b.banned_by, b.ban.banned_user))
            .collect::<Vec<_>>(),
        merged_21
            .bans
            .0
            .iter()
            .map(|b| (b.banned_by, b.ban.banned_user))
            .collect::<Vec<_>>(),
    );
}

/// Test that owner bans work correctly across merge even when one state
/// has the banned member and the other doesn't.
#[test]
fn test_merge_owner_ban_across_diverged_states() {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let owner_id: MemberId = owner_vk.into();

    let parameters = ChatRoomParametersV1 { owner: owner_vk };
    let config = create_test_config(&owner_sk);

    let (member_a, member_a_sk) = create_test_member(owner_id, owner_id);
    let member_a_id = member_a.id();
    let auth_member_a = create_authorized_member(member_a.clone(), &owner_sk);

    let (member_b, member_b_sk) = create_test_member(owner_id, owner_id);
    let auth_member_b = create_authorized_member(member_b.clone(), &owner_sk);

    // Owner bans A
    let ban_a = AuthorizedUserBan::new(
        UserBan {
            owner_member_id: owner_id,
            banned_at: SystemTime::now().into(),
            banned_user: member_a_id,
        },
        owner_id,
        &owner_sk,
    );

    // Messages so members survive post_apply_cleanup
    let msg_a = create_test_msg(owner_id, member_a_id, &member_a_sk, 0);
    let msg_b = create_test_msg(owner_id, member_b.id(), &member_b_sk, 1);

    // State 1: has A and B (hasn't seen ban yet)
    let state_1 = ChatRoomStateV1 {
        configuration: config.clone(),
        members: MembersV1 {
            members: vec![auth_member_a.clone(), auth_member_b.clone()],
        },
        recent_messages: MessagesV1 {
            messages: vec![msg_a.clone(), msg_b.clone()],
            ..Default::default()
        },
        ..Default::default()
    };

    // State 2: has B only, owner banned A (A already removed)
    let state_2 = ChatRoomStateV1 {
        configuration: config,
        members: MembersV1 {
            members: vec![auth_member_b.clone()],
        },
        bans: BansV1(vec![ban_a.clone()]),
        recent_messages: MessagesV1 {
            messages: vec![msg_a, msg_b],
            ..Default::default()
        },
        ..Default::default()
    };

    // merge(1, 2)
    let mut merged_12 = state_1.clone();
    merged_12
        .merge(&state_1, &parameters, &state_2)
        .expect("merge 1+2 should succeed");

    // merge(2, 1)
    let mut merged_21 = state_2.clone();
    merged_21
        .merge(&state_2, &parameters, &state_1)
        .expect("merge 2+1 should succeed");

    // A should be banned in both
    for (label, merged) in [("merged_12", &merged_12), ("merged_21", &merged_21)] {
        let ids: Vec<MemberId> = merged
            .members
            .members
            .iter()
            .map(|m| m.member.id())
            .collect();
        assert!(!ids.contains(&member_a_id), "{}: A should be banned", label);
        assert!(ids.contains(&member_b.id()), "{}: B should remain", label);
        assert!(
            merged.verify(merged, &parameters).is_ok(),
            "{} should verify: {:?}",
            label,
            merged.verify(merged, &parameters)
        );
    }

    // Commutativity
    let mut bytes_12 = Vec::new();
    ciborium::ser::into_writer(&merged_12, &mut bytes_12).unwrap();
    let mut bytes_21 = Vec::new();
    ciborium::ser::into_writer(&merged_21, &mut bytes_21).unwrap();
    assert_eq!(bytes_12, bytes_21, "Owner ban merge must be commutative");
}

/// After the owner lowers `max_members`, a peer that has not yet seen the new
/// configuration still holds the larger member set. Exchanging states in both
/// directions converges both peers on the same state under the new limit.
/// Returns how many merges were rejected along the way.
fn lower_max_members_with_a_stale_peer(held: usize, new_max: usize) -> usize {
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};

    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_id: MemberId = owner_sk.verifying_key().into();
    let parameters = ChatRoomParametersV1 {
        owner: owner_sk.verifying_key(),
    };
    let config = |version: u32, max_members: usize| {
        AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: owner_id,
                configuration_version: version,
                max_members,
                max_recent_messages: held,
                ..Default::default()
            },
            &owner_sk,
        )
    };

    let mut members = Vec::new();
    let mut messages = Vec::new();
    for i in 0..held {
        let (member, sk) = create_test_member(owner_id, owner_id);
        messages.push(create_test_msg(owner_id, member.id(), &sk, i as u64));
        members.push(create_authorized_member(member, &owner_sk));
    }
    members.sort_by_key(|m| m.member.id());
    messages.sort_by(|a, b| {
        a.message
            .time
            .cmp(&b.message.time)
            .then_with(|| a.id().cmp(&b.id()))
    });
    let mut stale = ChatRoomStateV1 {
        configuration: config(1, held),
        members: MembersV1 { members },
        recent_messages: MessagesV1 {
            messages,
            ..Default::default()
        },
        ..Default::default()
    };
    stale.recent_messages.rebuild_actions_state();
    stale
        .verify(&stale, &parameters)
        .expect("stale peer verifies");

    // The owner's peer applies the lowered limit.
    let mut updated = stale.clone();
    let lower = river_core::room_state::ChatRoomStateV1Delta {
        configuration: Some(config(2, new_max)),
        ..Default::default()
    };
    updated
        .apply_delta(&stale, &parameters, &Some(lower))
        .expect("the configuration delta applies");
    assert_eq!(updated.members.members.len(), new_max);

    let ser = |s: &ChatRoomStateV1| {
        let mut v = Vec::new();
        ciborium::ser::into_writer(s, &mut v).unwrap();
        v
    };
    // The updated peer hears from the stale one first. A rejected merge
    // leaves the receiver as it was, as on the network.
    let (mut a, mut b) = (stale, updated);
    let mut rejected = 0;
    for _ in 0..3 {
        let mut next_b = b.clone();
        match next_b.merge(&b, &parameters, &a) {
            Ok(()) => b = next_b,
            Err(_) => rejected += 1,
        }
        let mut next_a = a.clone();
        match next_a.merge(&a, &parameters, &b) {
            Ok(()) => a = next_a,
            Err(_) => rejected += 1,
        }
    }
    assert!(ser(&a) == ser(&b), "the peers converge");
    assert_eq!(a.members.members.len(), new_max);
    assert_eq!(a.configuration.configuration.max_members, new_max);
    a.verify(&a, &parameters).unwrap();
    rejected
}

/// The stale peer's members delta is larger than the new limit but within
/// the work bound, so it is accepted and trimmed: no merge is rejected.
#[test]
fn lowering_max_members_converges_with_a_stale_peer() {
    assert_eq!(lower_max_members_with_a_stale_peer(6, 2), 0);
}

/// From above the work bound: the stale peer holds more members than one
/// delta may carry in the updated room, under a configuration that does not
/// outrank the updated one, so the updated peer refuses its state once; the
/// stale peer takes the new configuration and the peers converge
/// (freenet/river#703).
#[test]
fn lowering_max_members_from_above_the_work_bound_converges() {
    assert_eq!(lower_max_members_with_a_stale_peer(1_003, 2), 1);
}

/// After the owner lowers `max_recent_messages`, a peer that has not yet seen
/// the new configuration still holds the larger message set. Exchanging
/// states in both directions converges both peers on the same state under the
/// new limit. Returns how many merges were rejected along the way.
fn lower_max_recent_messages_with_a_stale_peer(held: usize, new_max: usize) -> usize {
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};

    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_id: MemberId = owner_sk.verifying_key().into();
    let parameters = ChatRoomParametersV1 {
        owner: owner_sk.verifying_key(),
    };
    let config = |version: u32, max_recent_messages: usize| {
        AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: owner_id,
                configuration_version: version,
                max_members: 10,
                max_recent_messages,
                ..Default::default()
            },
            &owner_sk,
        )
    };
    let (member, member_sk) = create_test_member(owner_id, owner_id);
    let mut messages: Vec<AuthorizedMessageV1> = (0..held)
        .map(|i| create_test_msg(owner_id, member.id(), &member_sk, i as u64))
        .collect();
    messages.sort_by(|a, b| {
        a.message
            .time
            .cmp(&b.message.time)
            .then_with(|| a.id().cmp(&b.id()))
    });
    let mut stale = ChatRoomStateV1 {
        configuration: config(1, held),
        members: MembersV1 {
            members: vec![create_authorized_member(member, &owner_sk)],
        },
        recent_messages: MessagesV1 {
            messages,
            ..Default::default()
        },
        ..Default::default()
    };
    stale.recent_messages.rebuild_actions_state();
    stale
        .verify(&stale, &parameters)
        .expect("stale peer verifies");

    let mut updated = stale.clone();
    let lower = river_core::room_state::ChatRoomStateV1Delta {
        configuration: Some(config(2, new_max)),
        ..Default::default()
    };
    updated
        .apply_delta(&stale, &parameters, &Some(lower))
        .expect("the configuration delta applies");
    assert_eq!(updated.recent_messages.messages.len(), new_max);

    let ser = |s: &ChatRoomStateV1| {
        let mut v = Vec::new();
        ciborium::ser::into_writer(s, &mut v).unwrap();
        v
    };
    let (mut a, mut b) = (stale, updated);
    let mut rejected = 0;
    for _ in 0..3 {
        let mut next_b = b.clone();
        match next_b.merge(&b, &parameters, &a) {
            Ok(()) => b = next_b,
            Err(_) => rejected += 1,
        }
        let mut next_a = a.clone();
        match next_a.merge(&a, &parameters, &b) {
            Ok(()) => a = next_a,
            Err(_) => rejected += 1,
        }
    }
    assert!(ser(&a) == ser(&b), "the peers converge");
    assert_eq!(a.recent_messages.messages.len(), new_max);
    a.verify(&a, &parameters).unwrap();
    rejected
}

#[test]
fn lowering_max_recent_messages_converges_with_a_stale_peer() {
    assert_eq!(lower_max_recent_messages_with_a_stale_peer(6, 2), 0);
}

/// From above the work bound: the stale peer offers only messages newer than
/// what the updated peer retains, so nothing is rejected.
#[test]
fn lowering_max_recent_messages_from_above_the_work_bound_converges() {
    assert_eq!(lower_max_recent_messages_with_a_stale_peer(1_003, 2), 0);
}

/// One delta may carry as many messages as a room holds (`max_recent_messages`
/// and half as many events), or 1000 if that is more; one more is rejected. The bound counts the delta as sent, so repeated copies of one
/// message suffice.
#[test]
fn a_messages_delta_over_the_work_bound_is_rejected() {
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};

    for max_recent_messages in [10usize, 1_500] {
        let bound = (max_recent_messages + max_recent_messages.div_ceil(2)).max(1_000);
        let owner_sk = SigningKey::generate(&mut OsRng);
        let owner_id: MemberId = owner_sk.verifying_key().into();
        let parameters = ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        };
        let state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: owner_id,
                    max_recent_messages,
                    ..Default::default()
                },
                &owner_sk,
            ),
            ..Default::default()
        };
        let message = create_test_msg(owner_id, owner_id, &owner_sk, 1);
        let apply = |n: usize| {
            let mut after = state.clone();
            after
                .apply_delta(
                    &state,
                    &parameters,
                    &Some(river_core::room_state::ChatRoomStateV1Delta {
                        recent_messages: Some(vec![message.clone(); n]),
                        ..Default::default()
                    }),
                )
                .map(|()| after.recent_messages.messages.len())
        };
        assert_eq!(
            apply(bound),
            Ok(1),
            "max_recent_messages {max_recent_messages}"
        );
        assert!(
            apply(bound + 1).is_err(),
            "max_recent_messages {max_recent_messages}"
        );
    }
}

/// After the owner lowers `max_user_bans`, a peer that has not yet seen the
/// new configuration still holds the larger ban set and the ban evidence its
/// bans reference (one record per ban here: a member's bans on members it
/// invited). Exchanging states in both directions converges both peers on
/// the same state under the new limit. Returns how many merges were
/// rejected along the way.
fn lower_max_user_bans_with_a_stale_peer(held: usize, new_max: usize) -> usize {
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};

    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_id: MemberId = owner_sk.verifying_key().into();
    let parameters = ChatRoomParametersV1 {
        owner: owner_sk.verifying_key(),
    };
    let config = |version: u32, max_user_bans: usize| {
        AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: owner_id,
                configuration_version: version,
                max_members: held + 1,
                max_user_bans,
                ..Default::default()
            },
            &owner_sk,
        )
    };

    // A, invited by the owner, invited every target and bans each of them.
    let (a, a_sk) = create_test_member(owner_id, owner_id);
    let mut members = vec![create_authorized_member(a.clone(), &owner_sk)];
    let mut bans = Vec::new();
    for i in 0..held {
        let (target, _) = create_test_member(owner_id, a.id());
        bans.push(AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(i as u64))
                    .into(),
                banned_user: target.id(),
            },
            a.id(),
            &a_sk,
        ));
        members.push(create_authorized_member(target, &a_sk));
    }
    members.sort_by_key(|m| m.member.id());
    let mut stale = ChatRoomStateV1 {
        configuration: config(1, held),
        bans: BansV1(bans),
        members: MembersV1 { members },
        ..Default::default()
    };
    stale.post_apply_cleanup(&parameters).unwrap();
    assert_eq!(stale.ban_evidence.members.len(), held);
    stale
        .verify(&stale, &parameters)
        .expect("stale peer verifies");

    // The owner's peer applies the lowered limit.
    let mut updated = stale.clone();
    let lower = river_core::room_state::ChatRoomStateV1Delta {
        configuration: Some(config(2, new_max)),
        ..Default::default()
    };
    updated
        .apply_delta(&stale, &parameters, &Some(lower))
        .expect("the configuration delta applies");
    assert_eq!(updated.bans.0.len(), new_max);
    assert_eq!(updated.ban_evidence.members.len(), new_max);

    let ser = |s: &ChatRoomStateV1| {
        let mut v = Vec::new();
        ciborium::ser::into_writer(s, &mut v).unwrap();
        v
    };
    // The updated peer hears from the stale one first. A rejected merge
    // leaves the receiver as it was, as on the network.
    let (mut a, mut b) = (stale, updated);
    let mut rejected = 0;
    for _ in 0..3 {
        let mut next_b = b.clone();
        match next_b.merge(&b, &parameters, &a) {
            Ok(()) => b = next_b,
            Err(_) => rejected += 1,
        }
        let mut next_a = a.clone();
        match next_a.merge(&a, &parameters, &b) {
            Ok(()) => a = next_a,
            Err(_) => rejected += 1,
        }
    }
    assert!(ser(&a) == ser(&b), "the peers converge");
    assert_eq!(a.bans.0.len(), new_max);
    assert_eq!(a.ban_evidence.members.len(), new_max);
    a.verify(&a, &parameters).unwrap();
    rejected
}

/// The stale peer's ban delta is over the new `max_user_bans` but within
/// `MIN_BANS_DELTA_BOUND`, so the updated peer accepts it and trims it to the
/// new cap, and the peers converge without a rejection. Until
/// freenet/river#703 the delta was refused as a flood and the first merge
/// failed. The evidence itself is never the reason for a rejection.
#[test]
fn lowering_max_user_bans_converges_with_a_stale_peer() {
    assert_eq!(lower_max_user_bans_with_a_stale_peer(6, 2), 0);
}

/// From above `MIN_BANS_DELTA_BOUND`: a whole-state merge offers the owner's
/// and then the newest bans up to the bound (the merged room keeps fewer
/// still). Above the floor, the stale peer's state is refused once (it holds
/// more than one delta may carry in the updated room, under a configuration
/// that does not outrank the updated one); the stale peer takes the new
/// configuration and the peers converge (freenet/river#703).
#[test]
fn lowering_max_user_bans_from_above_the_floor_converges() {
    let held = river_core::room_state::ban::MIN_BANS_DELTA_BOUND + 3;
    assert_eq!(lower_max_user_bans_with_a_stale_peer(held, 2), 1);
}

/// A member bans the head and the tail of a 1003-deep invite chain under
/// them. Both bans take effect. Ban evidence keeps only records within
/// `MAX_EVIDENCE_DEPTH` invites of the owner, so of the whole chain only the
/// head's record stays (the tail's record is too deep to keep, and with it
/// the chain linking the tail to the head). A peer that has none of it merges
/// the state, and the two peers converge, in either order.
#[test]
fn a_deep_ban_evidence_chain_merges_into_a_fresh_peer() {
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};

    let depth = 1_003;
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_id: MemberId = owner_sk.verifying_key().into();
    let parameters = ChatRoomParametersV1 {
        owner: owner_sk.verifying_key(),
    };
    let (x, x_sk) = create_test_member(owner_id, owner_id);
    let mut members = vec![create_authorized_member(x.clone(), &owner_sk)];
    let (mut inviter_id, mut inviter_sk) = (x.id(), x_sk.clone());
    let mut chain = Vec::new();
    for _ in 0..depth {
        let (member, sk) = create_test_member(owner_id, inviter_id);
        members.push(create_authorized_member(member.clone(), &inviter_sk));
        chain.push(member.id());
        inviter_id = member.id();
        inviter_sk = sk;
    }
    members.sort_by_key(|m| m.member.id());
    let ban = |target: MemberId, secs: u64| {
        AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)).into(),
                banned_user: target,
            },
            x.id(),
            &x_sk,
        )
    };
    let mut deep = ChatRoomStateV1 {
        configuration: AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: owner_id,
                max_members: depth + 1,
                ..Default::default()
            },
            &owner_sk,
        ),
        bans: BansV1(vec![ban(chain[0], 1), ban(chain[depth - 1], 2)]),
        members: MembersV1 { members },
        ..Default::default()
    };
    deep.post_apply_cleanup(&parameters).unwrap();
    assert_eq!(deep.members.members.len(), 1);
    let evidence: Vec<MemberId> = deep
        .ban_evidence
        .members
        .iter()
        .map(|m| m.member.id())
        .collect();
    assert_eq!(evidence, vec![chain[0]]);
    deep.verify(&deep, &parameters).unwrap();

    let ser = |s: &ChatRoomStateV1| {
        let mut v = Vec::new();
        ciborium::ser::into_writer(s, &mut v).unwrap();
        v
    };
    let fresh = ChatRoomStateV1 {
        configuration: deep.configuration.clone(),
        ..Default::default()
    };
    let mut a = fresh.clone();
    a.merge(&fresh, &parameters, &deep)
        .expect("a fresh peer merges the deep evidence");
    let mut b = deep.clone();
    b.merge(&deep, &parameters, &fresh).unwrap();
    assert!(ser(&a) == ser(&b), "the peers converge");
    assert!(ser(&a) == ser(&deep));
    a.verify(&a, &parameters).unwrap();
}

/// freenet/river#703: two validly signed member records for one
/// member id, issued by different inviters, held on different peers. Each
/// peer keeps the record it holds (an arriving record never replaces a held
/// one), so each direction keeps its own record. Pinned so a change to it is
/// deliberate: each direction keeps its own record, neither merge fails, and
/// both results verify. Covered for an owner-issued record against a
/// member-issued one and for two members at the same depth.
#[test]
fn two_records_for_one_member_each_peer_keeps_its_own() {
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    let owner_sk = SigningKey::from_bytes(&[11; 32]);
    let owner_id: MemberId = owner_sk.verifying_key().into();
    let params = ChatRoomParametersV1 {
        owner: owner_sk.verifying_key(),
    };
    let (p, p_sk) = create_test_member(owner_id, owner_id);
    let (q, q_sk) = create_test_member(owner_id, owner_id);
    let (m, m_sk) = create_test_member(owner_id, owner_id);
    let p_rec = create_authorized_member(p.clone(), &owner_sk);
    let q_rec = create_authorized_member(q.clone(), &owner_sk);
    let by = |inviter: MemberId, sk: &SigningKey| {
        create_authorized_member(
            Member {
                invited_by: inviter,
                ..m.clone()
            },
            sk,
        )
    };
    let by_owner = by(owner_id, &owner_sk);
    let by_p = by(p.id(), &p_sk);
    let by_q = by(q.id(), &q_sk);
    let base = ChatRoomStateV1 {
        configuration: AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: owner_id,
                ..Default::default()
            },
            &owner_sk,
        ),
        ..Default::default()
    };
    let holding = |m_rec: &AuthorizedMember| {
        let mut s = base.clone();
        s.members.members = vec![p_rec.clone(), q_rec.clone(), m_rec.clone()];
        s.recent_messages.messages = vec![
            create_test_msg(owner_id, p.id(), &p_sk, 1),
            create_test_msg(owner_id, q.id(), &q_sk, 2),
            create_test_msg(owner_id, m.id(), &m_sk, 3),
        ];
        s.post_apply_cleanup(&params).unwrap();
        s.verify(&s, &params).unwrap();
        s
    };
    let mut failures = Vec::new();
    for (x, y, what) in [
        (&by_owner, &by_p, "owner vs member"),
        (&by_p, &by_q, "member vs member"),
    ] {
        let (a, b) = (holding(x), holding(y));
        let mut ab = a.clone();
        ab.merge(&a, &params, &b).unwrap();
        let mut ba = b.clone();
        ba.merge(&b, &params, &a).unwrap();
        let held = |s: &ChatRoomStateV1| {
            s.members
                .members
                .iter()
                .find(|r| r.member.id() == m.id())
                .cloned()
        };
        if held(&ab).as_ref() != Some(x) || held(&ba).as_ref() != Some(y) {
            failures.push(format!("{what}: a peer did not keep the record it held"));
        }
        ab.verify(&ab, &params).unwrap();
        ba.verify(&ba, &params).unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Fixture for the two ban-evidence tests below: owner O, members P and X
/// invited by O, Q invited by X, deterministic keys.
struct EvidenceRoom {
    owner_sk: SigningKey,
    owner_id: MemberId,
    params: ChatRoomParametersV1,
    p_sk: SigningKey,
    p: AuthorizedMember,
    x: AuthorizedMember,
    q: AuthorizedMember,
    m_sk: SigningKey,
    m: AuthorizedMember,
}

fn evidence_room() -> EvidenceRoom {
    let owner_sk = SigningKey::from_bytes(&[61; 32]);
    let owner_id: MemberId = owner_sk.verifying_key().into();
    let key = |b: u8| SigningKey::from_bytes(&[b; 32]);
    let (p_sk, x_sk, q_sk, m_sk) = (key(62), key(63), key(64), key(65));
    let rec = |sk: &SigningKey, inviter: MemberId, inviter_sk: &SigningKey| {
        create_authorized_member(
            Member {
                owner_member_id: owner_id,
                invited_by: inviter,
                member_vk: sk.verifying_key(),
            },
            inviter_sk,
        )
    };
    let p = rec(&p_sk, owner_id, &owner_sk);
    let x = rec(&x_sk, owner_id, &owner_sk);
    let q = rec(&q_sk, x.member.id(), &x_sk);
    let m = rec(&m_sk, owner_id, &owner_sk);
    EvidenceRoom {
        params: ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        },
        owner_sk,
        owner_id,
        p_sk,
        p,
        x,
        q,
        m_sk,
        m,
    }
}

fn evidence_room_state(r: &EvidenceRoom, max_recent_messages: usize) -> ChatRoomStateV1 {
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    ChatRoomStateV1 {
        configuration: AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: r.owner_id,
                max_recent_messages,
                ..Default::default()
            },
            &r.owner_sk,
        ),
        ..Default::default()
    }
}

fn timed_msg(r: &EvidenceRoom, author_sk: &SigningKey, t: u64) -> AuthorizedMessageV1 {
    AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: r.owner_id,
            author: author_sk.verifying_key().into(),
            time: (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + t)).into(),
            content: RoomMessageBody::public(format!("m{t}")),
        },
        author_sk,
    )
}

fn timed_ban(r: &EvidenceRoom, by_sk: &SigningKey, target: MemberId, t: u64) -> AuthorizedUserBan {
    AuthorizedUserBan::new(
        UserBan {
            owner_member_id: r.owner_id,
            banned_at: (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + t))
                .into(),
            banned_user: target,
        },
        by_sk.verifying_key().into(),
        by_sk,
    )
}

fn ser_room(s: &ChatRoomStateV1) -> Vec<u8> {
    let mut v = Vec::new();
    ciborium::ser::into_writer(s, &mut v).unwrap();
    v
}

/// The same records must leave the same ban evidence whichever field they
/// arrive in (freenet/river#703). X is owner-banned and is the
/// inviter of Q, whom P's stored ban names. Delivered as members, X and Q
/// were removed by the owner ban before cleanup saw them, so nothing was
/// kept; delivered as ban evidence, both were kept.
#[test]
fn ban_evidence_does_not_depend_on_how_a_record_arrived() {
    use river_core::room_state::ChatRoomStateV1Delta;
    let r = evidence_room();
    let mut base = evidence_room_state(&r, 100);
    base.members.members = vec![r.p.clone()];
    base.recent_messages.messages = vec![timed_msg(&r, &r.p_sk, 1)];
    base.bans = BansV1(vec![
        timed_ban(&r, &r.p_sk, r.q.member.id(), 2),
        timed_ban(&r, &r.owner_sk, r.x.member.id(), 3),
    ]);
    base.post_apply_cleanup(&r.params).unwrap();
    base.verify(&base, &r.params).unwrap();

    let as_members = ChatRoomStateV1Delta {
        members: Some(MembersDelta::new(vec![r.x.clone(), r.q.clone()])),
        ..Default::default()
    };
    let as_evidence = ChatRoomStateV1Delta {
        ban_evidence: Some(vec![r.x.clone(), r.q.clone()]),
        ..Default::default()
    };
    let mut via_members = base.clone();
    via_members
        .apply_delta(&base, &r.params, &Some(as_members))
        .unwrap();
    let mut via_evidence = base.clone();
    via_evidence
        .apply_delta(&base, &r.params, &Some(as_evidence))
        .unwrap();
    via_members.verify(&via_members, &r.params).unwrap();
    via_evidence.verify(&via_evidence, &r.params).unwrap();
    assert_eq!(
        via_members.ban_evidence, via_evidence.ban_evidence,
        "ban evidence differs by arrival path"
    );
    assert!(ser_room(&via_members) == ser_room(&via_evidence));
}

/// A member's `member_info` is kept while their record is held as ban
/// evidence, so it is still there when they come back (freenet/river#703
/// review). M is named by P's stored (inert) ban; with a cap of one
/// message, P's newer message prunes M into ban evidence, then M's own
/// newer message brings M back. In the other order M is never pruned. Both
/// orders must end in the same state, M's info included.
#[test]
fn member_info_survives_a_stay_in_ban_evidence() {
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, MemberInfoV1};
    use river_core::room_state::ChatRoomStateV1Delta;
    let r = evidence_room();
    let mut base = evidence_room_state(&r, 1);
    base.members.members = vec![r.p.clone(), r.m.clone()];
    base.recent_messages.messages = vec![timed_msg(&r, &r.m_sk, 1)];
    base.member_info = MemberInfoV1 {
        member_info: vec![AuthorizedMemberInfo::new_with_member_key(
            MemberInfo::new_public(r.m.member.id(), 1, "m".into()),
            &r.m_sk,
        )],
    };
    base.bans = BansV1(vec![timed_ban(&r, &r.p_sk, r.m.member.id(), 2)]);
    base.post_apply_cleanup(&r.params).unwrap();
    base.verify(&base, &r.params).unwrap();
    assert!(
        base.members.members.contains(&r.p),
        "premise: P is a banner"
    );

    let p_posts = ChatRoomStateV1Delta {
        recent_messages: Some(vec![timed_msg(&r, &r.p_sk, 2)]),
        ..Default::default()
    };
    let m_returns = ChatRoomStateV1Delta {
        members: Some(MembersDelta::new(vec![r.m.clone()])),
        recent_messages: Some(vec![timed_msg(&r, &r.m_sk, 3)]),
        ..Default::default()
    };
    let run = |first: &ChatRoomStateV1Delta, second: &ChatRoomStateV1Delta| {
        let mut s = base.clone();
        for d in [first, second] {
            let parent = s.clone();
            s.apply_delta(&parent, &r.params, &Some(d.clone())).unwrap();
            s.verify(&s, &r.params).unwrap();
        }
        s
    };
    let pruned_then_back = run(&p_posts, &m_returns);
    let never_pruned = run(&m_returns, &p_posts);
    assert!(
        never_pruned
            .member_info
            .member_info
            .iter()
            .any(|i| i.member_info.member_id == r.m.member.id()),
        "premise: M keeps its info when never pruned"
    );
    assert!(
        ser_room(&pruned_then_back) == ser_room(&never_pruned),
        "M's member_info was lost during its stay in ban evidence"
    );
}
