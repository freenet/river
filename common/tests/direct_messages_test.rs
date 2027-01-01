//! Integration tests for in-room direct messages (#230 Phase 1).

use ed25519_dalek::{Signer, SigningKey};
use freenet_scaffold::ComposableState;
use rand::rngs::OsRng;
use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::direct_messages::{
    build_direct_message_signed_bytes, build_recipient_purges_signed_bytes, check_dm_future_skew,
    sign_direct_message, sign_recipient_purges, AuthorizedDirectMessage, AuthorizedRecipientPurges,
    DirectMessage, DirectMessagesDelta, DirectMessagesV1, PurgeToken, RecipientPurges,
    DOMAIN_TAG_MESSAGE, DOMAIN_TAG_PURGES, MAX_DM_CIPHERTEXT_BYTES, MAX_DM_FUTURE_SKEW_SECS,
    MAX_DM_MESSAGES_PER_PAIR, MAX_PURGED_TOMBSTONES_PER_RECIPIENT,
};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersDelta, MembersV1};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
use river_core::room_state::privacy::SealedBytes;
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use std::collections::HashSet;
use std::time::SystemTime;

// ---------------------------------------------------------------------------
// Fixture builder: owner + 3 members (Alice, Bob, Carol) in a room.
// ---------------------------------------------------------------------------

struct Fixture {
    params: ChatRoomParametersV1,
    owner_sk: SigningKey,
    owner_id: MemberId,
    alice_sk: SigningKey,
    alice_id: MemberId,
    bob_sk: SigningKey,
    bob_id: MemberId,
    #[allow(dead_code)]
    carol_sk: SigningKey,
    #[allow(dead_code)]
    carol_id: MemberId,
    state: ChatRoomStateV1,
}

fn make_fixture() -> Fixture {
    let owner_sk = SigningKey::generate(&mut OsRng);
    let owner_vk = owner_sk.verifying_key();
    let owner_id = MemberId::from(&owner_vk);

    let alice_sk = SigningKey::generate(&mut OsRng);
    let alice_vk = alice_sk.verifying_key();
    let alice_id = MemberId::from(&alice_vk);

    let bob_sk = SigningKey::generate(&mut OsRng);
    let bob_vk = bob_sk.verifying_key();
    let bob_id = MemberId::from(&bob_vk);

    let carol_sk = SigningKey::generate(&mut OsRng);
    let carol_vk = carol_sk.verifying_key();
    let carol_id = MemberId::from(&carol_vk);

    let auth_alice = AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: alice_vk,
        },
        &owner_sk,
    );
    let auth_bob = AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: bob_vk,
        },
        &owner_sk,
    );
    let auth_carol = AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: carol_vk,
        },
        &owner_sk,
    );

    let config = Configuration {
        max_members: 10,
        max_recent_messages: 100,
        max_user_bans: 10,
        ..Default::default()
    };
    let auth_config = AuthorizedConfigurationV1::new(config, &owner_sk);

    let state = ChatRoomStateV1 {
        configuration: auth_config,
        members: MembersV1 {
            members: vec![auth_alice, auth_bob, auth_carol],
        },
        ..Default::default()
    };

    let params = ChatRoomParametersV1 { owner: owner_vk };

    Fixture {
        params,
        owner_sk,
        owner_id,
        alice_sk,
        alice_id,
        bob_sk,
        bob_id,
        carol_sk,
        carol_id,
        state,
    }
}

fn dm_at(
    f: &Fixture,
    sk: &SigningKey,
    sender: MemberId,
    recipient: MemberId,
    timestamp: u64,
    ct: &[u8],
) -> AuthorizedDirectMessage {
    sign_direct_message(
        sk,
        sender,
        recipient,
        &f.params.owner,
        timestamp,
        ct.to_vec(),
    )
    .expect("sign_direct_message")
}

fn tok(n: u8) -> PurgeToken {
    PurgeToken([n; 16])
}

// ---------------------------------------------------------------------------
// Round-trip
// ---------------------------------------------------------------------------

#[test]
fn round_trip_send_state_contains_and_serializes() {
    let f = make_fixture();
    let mut dms = DirectMessagesV1::default();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1_000, b"hello bob");
    dms.messages.push(msg.clone());

    let mut state = f.state.clone();
    state.direct_messages = dms.clone();
    assert!(
        state.verify(&state, &f.params).is_ok(),
        "verify failed: {:?}",
        state.verify(&state, &f.params)
    );

    let mut buf = Vec::new();
    ciborium::ser::into_writer(&dms, &mut buf).unwrap();
    let decoded: DirectMessagesV1 = ciborium::de::from_reader(buf.as_slice()).unwrap();
    assert_eq!(decoded, dms);
}

// ---------------------------------------------------------------------------
// JSON round-trip (bug-prevention-patterns: HashMap-with-struct-key trap, #3987)
// ---------------------------------------------------------------------------

#[test]
fn json_round_trip_with_populated_purges_does_not_drop_fields() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi");

    let purges = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 7,
            purged: vec![tok(0xAA), tok(0xBB)],
        },
    )
    .unwrap();

    let mut dms = DirectMessagesV1::default();
    dms.messages.push(msg);
    dms.purges.push(purges);

    let json = serde_json::to_string(&dms).expect("DM state must JSON-serialize");
    let decoded: DirectMessagesV1 =
        serde_json::from_str(&json).expect("DM state must JSON-deserialize");
    assert_eq!(decoded, dms, "JSON round-trip must preserve all fields");
    assert_eq!(decoded.purges.len(), 1);
    assert_eq!(decoded.purges[0].state.purged.len(), 2);
}

#[test]
fn json_round_trip_of_full_chat_room_state_preserves_dms() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi bob");
    let purges = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![tok(0xCC)],
        },
    )
    .unwrap();

    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);
    state.direct_messages.purges.push(purges);

    let json = serde_json::to_string(&state).expect("ChatRoomStateV1 must JSON-serialize");
    let decoded: ChatRoomStateV1 = serde_json::from_str(&json).expect("must deserialize");
    assert_eq!(
        decoded.direct_messages, state.direct_messages,
        "direct_messages must survive JSON round-trip"
    );
}

#[test]
fn json_round_trip_of_summary_does_not_drop_fields() {
    // Companion to json_round_trip_with_populated_purges: the Summary
    // is the wire-boundary type traversed by delta computation.
    // `purge_versions: Vec<(MemberId, PurgeRank)>` must survive JSON round-trip.
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi");
    let purges = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 9,
            purged: vec![tok(0xDE)],
        },
    )
    .unwrap();
    let mut dms = DirectMessagesV1::default();
    dms.messages.push(msg);
    dms.purges.push(purges);

    let summary = dms.summarize(&f.state, &f.params);
    let json = serde_json::to_string(&summary).expect("Summary must JSON-serialize");
    let decoded: river_core::room_state::direct_messages::DirectMessagesSummary =
        serde_json::from_str(&json).expect("Summary must JSON-deserialize");
    assert_eq!(decoded, summary);
    assert_eq!(decoded.purge_versions.len(), 1);
}

// ---------------------------------------------------------------------------
// Backwards-compat: pre-#230 state without direct_messages field
// ---------------------------------------------------------------------------

#[test]
fn serde_default_lets_pre230_state_decode() {
    // Encode a state, then mutate its CBOR-decoded value-view to drop
    // `direct_messages`, re-encode, and decode again. The decoded state
    // must populate `direct_messages` with `Default::default()` and
    // still verify.
    let f = make_fixture();
    let state = f.state.clone();

    let mut buf = Vec::new();
    ciborium::ser::into_writer(&state, &mut buf).unwrap();
    let mut value: ciborium::Value = ciborium::de::from_reader(buf.as_slice()).unwrap();

    // The encoded ChatRoomStateV1 is a CBOR map; remove the
    // `direct_messages` key if present.
    if let ciborium::Value::Map(ref mut entries) = value {
        entries.retain(|(k, _)| match k {
            ciborium::Value::Text(s) => s != "direct_messages",
            _ => true,
        });
    }

    let mut buf2 = Vec::new();
    ciborium::ser::into_writer(&value, &mut buf2).unwrap();
    let decoded: ChatRoomStateV1 = ciborium::de::from_reader(buf2.as_slice()).unwrap();

    assert_eq!(
        decoded.direct_messages,
        DirectMessagesV1::default(),
        "missing direct_messages must serde-default"
    );
    assert!(
        decoded.verify(&decoded, &f.params).is_ok(),
        "pre-#230 state must still verify"
    );
}

// ---------------------------------------------------------------------------
// Signature failure
// ---------------------------------------------------------------------------

#[test]
fn sender_signature_failure_rejected() {
    let f = make_fixture();
    let mut bad = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1_000, b"hi");
    let bytes = build_direct_message_signed_bytes(
        f.alice_id,
        f.bob_id,
        &f.params.owner,
        bad.message.timestamp,
        &bad.message.ciphertext,
    )
    .unwrap();
    bad.sender_signature = f.bob_sk.sign(&bytes);

    let mut state = f.state.clone();
    state.direct_messages.messages.push(bad);

    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(err.contains("Invalid DM sender signature"), "got: {err}");
}

// ---------------------------------------------------------------------------
// Membership checks in verify
// ---------------------------------------------------------------------------

#[test]
fn sender_not_member_rejected() {
    let f = make_fixture();
    let stranger_sk = SigningKey::generate(&mut OsRng);
    let stranger_id = MemberId::from(&stranger_sk.verifying_key());

    let msg = dm_at(&f, &stranger_sk, stranger_id, f.bob_id, 1, b"hi");
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);

    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(
        err.contains("sender") && err.contains("not a current member"),
        "got: {err}"
    );
}

#[test]
fn recipient_not_member_rejected() {
    let f = make_fixture();
    let stranger_sk = SigningKey::generate(&mut OsRng);
    let stranger_id = MemberId::from(&stranger_sk.verifying_key());

    let msg = dm_at(&f, &f.alice_sk, f.alice_id, stranger_id, 1, b"hi");
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);

    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(
        err.contains("recipient") && err.contains("not a current member"),
        "got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Inactive-but-invited sender can DM when bundling a rejoin delta (Bug #1,
// reported by Ivvor on Matrix 2026-05-16).
//
// Symptom: "You can't DM from an inactive member that otherwise has a valid
// invite. They have to post something new in the room for it to work."
//
// Root cause: `post_apply_cleanup` prunes invited-but-inactive members from
// `members.members`, after which `DirectMessagesV1::apply_delta` silent-drops
// any DM whose sender (or recipient) isn't currently in members. The regular
// message-send path already works around this by bundling a rejoin delta
// (`MembersDelta` + `member_info`) into the same `ChatRoomStateV1Delta` as
// the new message; the DM-send path did not. The fix is in the UI/CLI send
// paths — these tests pin the contract-level invariant the fix relies on:
//
// - Bundling the sender's `AuthorizedMember` into the same delta as the DM
//   makes the DM applied + verifying.
// - WITHOUT the bundle, the DM is silent-dropped (legacy buggy behaviour).
// ---------------------------------------------------------------------------

/// Helper: rebuild a fixture state with Alice pruned from `members.members`
/// (simulates `post_apply_cleanup` having removed her for inactivity). Alice
/// is still cryptographically authorised — `auth_alice` is still a valid
/// owner-signed `AuthorizedMember`, returned for the caller to bundle into
/// a rejoin delta.
fn pruned_alice_fixture() -> (Fixture, AuthorizedMember) {
    let mut f = make_fixture();
    // Re-derive Alice's `AuthorizedMember` so the caller can bundle it into
    // a rejoin delta. Re-signing with the same key + same Member fields
    // yields the same byte-canonical envelope as the one in the fixture.
    let auth_alice = AuthorizedMember::new(
        Member {
            owner_member_id: f.owner_id,
            invited_by: f.owner_id,
            member_vk: f.alice_sk.verifying_key(),
        },
        &f.owner_sk,
    );

    // Remove Alice from members.members (post_apply_cleanup's effect).
    f.state
        .members
        .members
        .retain(|m| m.member.id() != f.alice_id);
    // Sanity: state without Alice still verifies; bob+carol remain.
    f.state
        .verify(&f.state, &f.params)
        .expect("pruned state verifies");

    (f, auth_alice)
}

/// Bug #1 regression: an inactive (pruned) sender can DM by bundling their
/// `AuthorizedMember` + `AuthorizedMemberInfo` into the same delta as the
/// DM. The `members` sub-state apply_delta runs first (it precedes
/// `direct_messages` in `ChatRoomStateV1`'s field order), so by the time
/// the DM sub-state apply runs, Alice is back in members and the
/// sender-membership check passes.
#[test]
fn pruned_sender_can_dm_when_bundling_rejoin_delta() {
    let (f, auth_alice) = pruned_alice_fixture();

    // Pre-condition: Alice is NOT in members.
    assert!(
        !f.state
            .members
            .members
            .iter()
            .any(|m| m.member.id() == f.alice_id),
        "precondition: Alice should be pruned"
    );

    // Compose the DM Alice wants to send Bob.
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi bob");

    // Build the rejoin pieces: AuthorizedMember (Alice) + AuthorizedMemberInfo.
    let alice_info = AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.alice_id,
            version: 0,
            preferred_nickname: SealedBytes::public(b"Alice".to_vec()),
            deputies: Vec::new(),
            kem_public_key: None,
        },
        &f.alice_sk,
    );

    // Apply members + member_info + DM in a single delta — the order the
    // real UI/CLI fix produces.
    let delta = ChatRoomStateV1Delta {
        members: Some(MembersDelta::new(vec![auth_alice])),
        member_info: Some(vec![alice_info]),
        direct_messages: Some(DirectMessagesDelta {
            new_messages: vec![msg.clone()],
            advanced_purges: vec![],
        }),
        ..Default::default()
    };

    let mut state = f.state.clone();
    state
        .apply_delta(&f.state, &f.params, &Some(delta))
        .expect("bundled rejoin + DM delta must apply cleanly");

    // Alice is back in members.
    assert!(
        state
            .members
            .members
            .iter()
            .any(|m| m.member.id() == f.alice_id),
        "Alice must be re-added to members by the bundled rejoin"
    );
    // The DM is in state.
    assert!(
        state
            .direct_messages
            .messages
            .iter()
            .any(|m| m.message.sender == f.alice_id && m.message.recipient == f.bob_id),
        "the DM from pruned Alice to Bob must be present, not silent-dropped"
    );
    // The state verifies.
    state
        .verify(&state, &f.params)
        .expect("post-merge state must verify");
}

/// Demonstrates the pre-fix broken behaviour: WITHOUT bundling the rejoin
/// delta, the DM-bearing delta is silent-dropped (Alice is not in members,
/// so `DirectMessagesV1::apply_delta` continues past her DM at the sender
/// membership check). Pins what the UI/CLI path used to do, so a regression
/// that drops the rejoin bundle re-surfaces visibly here.
#[test]
fn pruned_sender_dm_without_rejoin_bundle_is_silent_dropped() {
    let (f, _auth_alice) = pruned_alice_fixture();

    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi bob");

    let delta = ChatRoomStateV1Delta {
        direct_messages: Some(DirectMessagesDelta {
            new_messages: vec![msg],
            advanced_purges: vec![],
        }),
        ..Default::default()
    };

    let mut state = f.state.clone();
    state
        .apply_delta(&f.state, &f.params, &Some(delta))
        .expect("apply_delta itself does not error — the DM is silently dropped");

    assert!(
        state.direct_messages.messages.is_empty(),
        "without a rejoin bundle, the DM from a pruned sender must be silent-dropped \
         by the contract; UI/CLI must bundle a rejoin delta to land the message"
    );
    assert!(
        !state
            .members
            .members
            .iter()
            .any(|m| m.member.id() == f.alice_id),
        "Alice stays pruned without a rejoin bundle"
    );
}

#[test]
fn self_dm_rejected_in_verify() {
    let f = make_fixture();
    // sign_direct_message refuses self-DMs at construction time, so
    // build one manually to test the verify-side check.
    let timestamp = 1u64;
    let bytes = build_direct_message_signed_bytes(
        f.alice_id,
        f.alice_id,
        &f.params.owner,
        timestamp,
        b"hi",
    )
    .unwrap();
    let sig = f.alice_sk.sign(&bytes);
    let manual = AuthorizedDirectMessage {
        message: DirectMessage {
            sender: f.alice_id,
            recipient: f.alice_id,
            timestamp,
            ciphertext: b"hi".to_vec(),
        },
        sender_signature: sig,
    };
    let mut state = f.state.clone();
    state.direct_messages.messages.push(manual);
    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(err.contains("must differ"), "got: {err}");
}

#[test]
fn self_dm_rejected_at_signing_time() {
    let f = make_fixture();
    let err = sign_direct_message(
        &f.alice_sk,
        f.alice_id,
        f.alice_id,
        &f.params.owner,
        1,
        b"hi".to_vec(),
    )
    .expect_err("self-DM at signing time must be rejected");
    assert!(err.contains("must differ"), "got: {err}");
}

// ---------------------------------------------------------------------------
// Banned participants: `verify` is STABLE (bans not enforced in verify);
// sweep in post_apply_cleanup is what drops them.
// ---------------------------------------------------------------------------

#[test]
fn ban_then_existing_dm_state_still_verifies() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi");
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);
    assert!(state.verify(&state, &f.params).is_ok(), "pre-ban verify");

    // Owner bans Alice while her DM is still in state.
    state.bans.0.push(AuthorizedUserBan::new(
        UserBan {
            owner_member_id: f.owner_id,
            banned_at: SystemTime::now().into(),
            banned_user: f.alice_id,
        },
        f.owner_id,
        &f.owner_sk,
    ));
    // verify MUST stay green - the sweep in post_apply_cleanup runs
    // after apply_delta and removes banned-participant DMs.
    assert!(
        state.verify(&state, &f.params).is_ok(),
        "verify must remain stable after ban"
    );
}

#[test]
fn post_apply_cleanup_sweeps_banned_sender_dms() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi");
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);

    // Add a single recent message from Alice so she's retained as a
    // member through normal cleanup, then ban her.
    state.bans.0.push(AuthorizedUserBan::new(
        UserBan {
            owner_member_id: f.owner_id,
            banned_at: SystemTime::now().into(),
            banned_user: f.alice_id,
        },
        f.owner_id,
        &f.owner_sk,
    ));
    state.post_apply_cleanup(&f.params).unwrap();

    assert!(
        state.direct_messages.messages.is_empty(),
        "banned-sender DM must be swept; got {:?}",
        state.direct_messages.messages
    );
}

#[test]
fn post_apply_cleanup_sweeps_banned_recipient_dms() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi");
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);

    state.bans.0.push(AuthorizedUserBan::new(
        UserBan {
            owner_member_id: f.owner_id,
            banned_at: SystemTime::now().into(),
            banned_user: f.bob_id,
        },
        f.owner_id,
        &f.owner_sk,
    ));
    state.post_apply_cleanup(&f.params).unwrap();

    assert!(
        state.direct_messages.messages.is_empty(),
        "banned-recipient DM must be swept"
    );
}

#[test]
fn post_apply_cleanup_retains_dm_participants_as_members() {
    let f = make_fixture();
    // Alice DMs Bob. Neither has any recent_messages, so without the
    // DM-participant retention they'd both be pruned, and the DM
    // would then orphan into an unverifiable state. With retention,
    // they stay.
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi bob");
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);

    state.post_apply_cleanup(&f.params).unwrap();

    let member_ids: HashSet<MemberId> = state
        .members
        .members
        .iter()
        .map(|m| m.member.id())
        .collect();
    assert!(
        member_ids.contains(&f.alice_id),
        "Alice (DM sender) must be retained as a member"
    );
    assert!(
        member_ids.contains(&f.bob_id),
        "Bob (DM recipient) must be retained as a member"
    );
    assert!(
        !state.direct_messages.messages.is_empty(),
        "DM must be retained when its participants are members"
    );
    assert!(state.verify(&state, &f.params).is_ok());
}

#[test]
fn cleanup_retains_purge_envelope_when_recipient_has_no_other_activity() {
    // Regression for codex re-review finding (2026-05-13):
    // After Bob purges his only received DM, his purge envelope is the
    // only record of the tombstone. If post_apply_cleanup were to drop
    // Bob (no recent_messages, no remaining DMs) it would also sweep
    // his purge envelope - allowing a stale peer to re-merge the
    // original signed DM and bypass the tombstone-as-block guarantee.
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi bob");
    let token = msg.purge_token();
    let purges = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![token],
        },
    )
    .unwrap();

    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg.clone());
    state.direct_messages.purges.push(purges);

    // Bob purges the message - apply the purge tombstone.
    state
        .direct_messages
        .apply_delta(
            &state.clone(),
            &f.params,
            &Some(DirectMessagesDelta {
                new_messages: vec![],
                advanced_purges: vec![],
            }),
        )
        .unwrap();
    // Force the post_apply_cleanup path (mimicking what apply_delta on
    // the parent state does).
    state.post_apply_cleanup(&f.params).unwrap();

    assert!(
        state.direct_messages.messages.is_empty(),
        "the tombstoned DM should be swept"
    );
    let member_ids: HashSet<MemberId> = state
        .members
        .members
        .iter()
        .map(|m| m.member.id())
        .collect();
    assert!(
        member_ids.contains(&f.bob_id),
        "Bob must remain a member while holding a purge envelope so the envelope survives"
    );
    assert!(
        state
            .direct_messages
            .purges
            .iter()
            .any(|p| p.recipient_id == f.bob_id),
        "Bob's purge envelope must be retained to block re-merge of the purged DM"
    );

    // Now a stale peer ships the original message back in a fresh
    // delta. The retained tombstone must block it.
    state
        .direct_messages
        .apply_delta(
            &state.clone(),
            &f.params,
            &Some(DirectMessagesDelta {
                new_messages: vec![msg],
                advanced_purges: vec![],
            }),
        )
        .unwrap();
    assert!(
        state.direct_messages.messages.is_empty(),
        "stale peer re-merge must remain blocked"
    );
}

#[test]
fn cleanup_drops_purge_envelope_for_non_member() {
    let f = make_fixture();
    let purges = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![tok(0x11)],
        },
    )
    .unwrap();
    let mut state = f.state.clone();
    state.direct_messages.purges.push(purges);

    // Ban Bob. With no DMs referencing him, the participant set is
    // empty, but his purge envelope was attached to him.
    state.bans.0.push(AuthorizedUserBan::new(
        UserBan {
            owner_member_id: f.owner_id,
            banned_at: SystemTime::now().into(),
            banned_user: f.bob_id,
        },
        f.owner_id,
        &f.owner_sk,
    ));
    state.post_apply_cleanup(&f.params).unwrap();
    assert!(
        state.direct_messages.purges.is_empty(),
        "banned recipient's purge envelope must be swept"
    );
}

// ---------------------------------------------------------------------------
// Tombstone blocks re-add via merge
// ---------------------------------------------------------------------------

#[test]
fn tombstone_blocks_remerge_of_purged_message() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi bob");
    let purge_token = msg.purge_token();

    let purges = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![purge_token],
        },
    )
    .unwrap();

    let mut bob_state = f.state.clone();
    bob_state.direct_messages.purges.push(purges.clone());

    assert!(
        bob_state.verify(&bob_state, &f.params).is_ok(),
        "bob's purged state should verify"
    );

    // Stale peer sends Bob a delta with the message back.
    let delta = DirectMessagesDelta {
        new_messages: vec![msg.clone()],
        advanced_purges: vec![],
    };
    bob_state
        .direct_messages
        .apply_delta(&bob_state.clone(), &f.params, &Some(delta))
        .expect("apply_delta should succeed");

    assert!(
        bob_state.direct_messages.messages.is_empty(),
        "tombstoned message must not be re-installed via merge"
    );
}

#[test]
fn purge_advance_retroactively_drops_already_installed_message() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi bob");
    let token = msg.purge_token();

    // Bob's state already contains the message.
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg.clone());
    assert!(state.verify(&state, &f.params).is_ok());

    // Bob signs a purge for that token.
    let purges = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![token],
        },
    )
    .unwrap();
    let delta = DirectMessagesDelta {
        new_messages: vec![],
        advanced_purges: vec![purges],
    };
    state
        .direct_messages
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .expect("apply_delta should succeed");

    assert!(
        state.direct_messages.messages.is_empty(),
        "retroactive tombstone retain should drop the message"
    );
}

// ---------------------------------------------------------------------------
// Purge envelope: signature + signer identity + monotonic version + content
// ---------------------------------------------------------------------------

#[test]
fn recipient_purges_signature_failure_rejected() {
    let f = make_fixture();
    let purges = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![tok(1), tok(2), tok(3)],
        },
    )
    .unwrap();

    let mut tampered = purges.clone();
    let bytes =
        build_recipient_purges_signed_bytes(f.bob_id, &f.params.owner, &tampered.state).unwrap();
    tampered.recipient_signature = f.alice_sk.sign(&bytes);

    let mut state = f.state.clone();
    state.direct_messages.purges.push(tampered);

    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(
        err.contains("Invalid recipient purges signature"),
        "got: {err}"
    );
}

#[test]
fn non_recipient_signing_purges_rejected() {
    let f = make_fixture();
    let state_purges = RecipientPurges {
        version: 1,
        purged: vec![tok(42)],
    };
    let bytes =
        build_recipient_purges_signed_bytes(f.bob_id, &f.params.owner, &state_purges).unwrap();
    let alice_sig = f.alice_sk.sign(&bytes);
    let bogus = AuthorizedRecipientPurges {
        recipient_id: f.bob_id,
        state: state_purges,
        recipient_signature: alice_sig,
    };

    let mut state = f.state.clone();
    state.direct_messages.purges.push(bogus);

    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(
        err.contains("Invalid recipient purges signature"),
        "got: {err}"
    );
}

#[test]
fn purge_envelope_version_zero_rejected_in_verify() {
    let f = make_fixture();
    let bogus = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 0,
            purged: vec![],
        },
    )
    .unwrap();
    let mut state = f.state.clone();
    state.direct_messages.purges.push(bogus);
    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(err.contains("version 0 is reserved"), "got: {err}");
}

#[test]
fn purge_envelope_monotonic_version_apply_delta() {
    let f = make_fixture();
    let mut state = f.state.clone();

    let v2 = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 2,
            purged: vec![tok(10)],
        },
    )
    .unwrap();
    state.direct_messages.purges.push(v2.clone());

    let v1 = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![tok(10), tok(20)],
        },
    )
    .unwrap();
    let delta = DirectMessagesDelta {
        new_messages: vec![],
        advanced_purges: vec![v1],
    };
    state
        .direct_messages
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .expect("older version is silently ignored");

    assert_eq!(state.direct_messages.purges.len(), 1);
    assert_eq!(state.direct_messages.purges[0], v2);
}

#[test]
fn purge_envelope_same_version_resolves_to_the_higher_rank() {
    // A buggy / multi-device recipient might sign two envelopes at the
    // same version with different content. The envelope with the greater
    // signature digest wins in either arrival order, and the summary tells
    // the two apart, so peers converge (freenet/river#703). Until then the
    // first-seen one won and peers stayed forked. Neither conflict may
    // poison the rest of the delta.
    let f = make_fixture();
    let sign = |purged: Vec<PurgeToken>| {
        sign_recipient_purges(
            &f.bob_sk,
            f.bob_id,
            &f.params.owner,
            RecipientPurges { version: 2, purged },
        )
        .unwrap()
    };
    let (x, y) = (sign(vec![tok(10)]), sign(vec![tok(20)]));
    let (hi, lo) = if x.rank() > y.rank() { (x, y) } else { (y, x) };

    for (held, incoming) in [(lo.clone(), hi.clone()), (hi.clone(), lo.clone())] {
        let mut state = f.state.clone();
        state.direct_messages.purges.push(held);
        let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"unrelated");
        let delta = DirectMessagesDelta {
            new_messages: vec![msg.clone()],
            advanced_purges: vec![incoming],
        };
        state
            .direct_messages
            .apply_delta(&state.clone(), &f.params, &Some(delta))
            .expect("conflicting same-version must NOT poison the whole delta");
        assert_eq!(state.direct_messages.purges, vec![hi.clone()]);
        assert_eq!(state.direct_messages.messages, vec![msg]);
    }

    let mut on_lo = DirectMessagesV1::default();
    on_lo.purges.push(lo.clone());
    let mut on_hi = DirectMessagesV1::default();
    on_hi.purges.push(hi.clone());
    assert_ne!(
        on_lo.summarize(&f.state, &f.params),
        on_hi.summarize(&f.state, &f.params),
        "the summary must tell equal-version envelopes apart"
    );
    let offered = on_hi
        .delta(&f.state, &f.params, &on_lo.summarize(&f.state, &f.params))
        .expect("the higher-ranked envelope is offered");
    assert_eq!(offered.advanced_purges, vec![hi.clone()]);
    assert_eq!(
        on_lo.delta(&f.state, &f.params, &on_hi.summarize(&f.state, &f.params)),
        None
    );
}

/// The higher-ranked envelope replaces the held one whatever either lists
/// (freenet/river#703): ranking by (version, signature digest) alone is what
/// makes every peer choose the same envelope regardless of arrival order.
/// Clients still carry tombstones forward (`advance_recipient_purges`).
#[test]
fn higher_ranked_purge_envelope_wins_whatever_it_lists() {
    let f = make_fixture();
    let mut state = f.state.clone();

    let v1 = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![tok(10), tok(20)],
        },
    )
    .unwrap();
    state.direct_messages.purges.push(v1.clone());

    let v2 = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 2,
            purged: vec![tok(10)],
        },
    )
    .unwrap();
    let delta = DirectMessagesDelta {
        new_messages: vec![],
        advanced_purges: vec![v2.clone()],
    };
    state
        .direct_messages
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .expect("a purge envelope never fails the delta");
    assert_eq!(state.direct_messages.purges, vec![v2.clone()]);

    // And the lower-ranked one, arriving afterwards, changes nothing.
    let delta = DirectMessagesDelta {
        new_messages: vec![],
        advanced_purges: vec![v1],
    };
    state
        .direct_messages
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .unwrap();
    assert_eq!(state.direct_messages.purges, vec![v2]);
}

/// Whole-state merges of peers holding different envelopes for one
/// recipient: every pair must be one-shot commutative and the peers must
/// converge, for envelopes at equal and at different versions with any
/// relation between their lists (freenet/river#703). Exhaustive over a small
/// set of envelopes, held as any single one per peer, so it does not depend
/// on random draws.
#[test]
fn purge_envelope_merges_are_commutative_and_converge() {
    let f = make_fixture();
    let sign = |version: u64, purged: Vec<PurgeToken>| {
        sign_recipient_purges(
            &f.bob_sk,
            f.bob_id,
            &f.params.owner,
            RecipientPurges { version, purged },
        )
        .unwrap()
    };
    let envelopes = [
        sign(1, vec![tok(1)]),
        sign(1, vec![tok(2)]),
        sign(2, vec![tok(1), tok(2)]),
        sign(2, vec![tok(3)]),
        sign(2, vec![tok(2), tok(3)]),
        sign(3, vec![tok(1)]),
        sign(3, vec![]),
    ];
    let holding = |e: Option<&AuthorizedRecipientPurges>| {
        let mut s = f.state.clone();
        // Keeps Bob a member through cleanup, so his envelope survives it.
        s.direct_messages
            .messages
            .push(dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi"));
        if let Some(e) = e {
            s.direct_messages.purges.push(e.clone());
        }
        s.post_apply_cleanup(&f.params).unwrap();
        s.verify(&s, &f.params).unwrap();
        s
    };
    let ser = |s: &ChatRoomStateV1| {
        let mut v = Vec::new();
        ciborium::ser::into_writer(s, &mut v).unwrap();
        v
    };
    let peers: Vec<ChatRoomStateV1> = std::iter::once(None)
        .chain(envelopes.iter().map(Some))
        .map(holding)
        .collect();
    let mut failures = Vec::new();
    for (i, a) in peers.iter().enumerate() {
        for (j, b) in peers.iter().enumerate() {
            let mut ab = a.clone();
            ab.merge(a, &f.params, b).unwrap();
            let mut ba = b.clone();
            ba.merge(b, &f.params, a).unwrap();
            if ser(&ab) != ser(&ba) {
                failures.push(format!("peers {i} and {j}: merge(A, B) != merge(B, A)"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    // Every peer gossiping with every other ends on the highest-ranked
    // envelope.
    let best = envelopes.iter().max_by_key(|e| e.rank()).unwrap().clone();
    let mut net = peers.clone();
    for _ in 0..2 {
        for i in 0..net.len() {
            for j in 0..net.len() {
                let other = net[j].clone();
                let parent = net[i].clone();
                net[i].merge(&parent, &f.params, &other).unwrap();
            }
        }
    }
    for p in &net {
        assert_eq!(p.direct_messages.purges, vec![best.clone()]);
    }
}

#[test]
fn purge_envelope_version_zero_rejected_in_apply_delta() {
    let f = make_fixture();
    let bogus = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 0,
            purged: vec![],
        },
    )
    .unwrap();
    let mut state = f.state.clone();
    let delta = DirectMessagesDelta {
        new_messages: vec![],
        advanced_purges: vec![bogus],
    };
    let err = state
        .direct_messages
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .expect_err("apply_delta must reject version 0");
    assert!(err.contains("version 0 is reserved"), "got: {err}");
}

// ---------------------------------------------------------------------------
// Caps
// ---------------------------------------------------------------------------

#[test]
fn per_pair_count_cap_at_limit_accepted() {
    let f = make_fixture();
    let mut state = f.state.clone();
    for i in 0..MAX_DM_MESSAGES_PER_PAIR as u64 {
        let msg = dm_at(
            &f,
            &f.alice_sk,
            f.alice_id,
            f.bob_id,
            1_000 + i,
            format!("msg {i}").as_bytes(),
        );
        state.direct_messages.messages.push(msg);
    }
    assert!(state.verify(&state, &f.params).is_ok());
}

#[test]
fn per_pair_count_cap_just_over_rejected() {
    let f = make_fixture();
    let mut state = f.state.clone();
    for i in 0..(MAX_DM_MESSAGES_PER_PAIR as u64 + 1) {
        let msg = dm_at(
            &f,
            &f.alice_sk,
            f.alice_id,
            f.bob_id,
            1_000 + i,
            format!("msg {i}").as_bytes(),
        );
        state.direct_messages.messages.push(msg);
    }
    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(err.contains("exceeds cap"), "got: {err}");
}

#[test]
fn ciphertext_size_cap_at_limit_accepted() {
    let f = make_fixture();
    let at_limit = vec![0u8; MAX_DM_CIPHERTEXT_BYTES];
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, &at_limit);
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);
    assert!(state.verify(&state, &f.params).is_ok());
}

#[test]
fn ciphertext_size_cap_just_over_rejected() {
    let f = make_fixture();
    let too_big = vec![0u8; MAX_DM_CIPHERTEXT_BYTES + 1];
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, &too_big);
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);
    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(err.contains("ciphertext too large"), "got: {err}");
}

#[test]
fn purge_list_cap_just_over_rejected() {
    let f = make_fixture();
    let huge: Vec<PurgeToken> = (0..(MAX_PURGED_TOMBSTONES_PER_RECIPIENT as u32 + 1))
        .map(|i| {
            let mut t = [0u8; 16];
            t[0..4].copy_from_slice(&i.to_le_bytes());
            PurgeToken(t)
        })
        .collect();
    let purges = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: huge,
        },
    )
    .unwrap();
    let mut state = f.state.clone();
    state.direct_messages.purges.push(purges);
    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(err.contains("exceed cap"), "got: {err}");
}

/// A delta refused for one of its purge envelopes changes nothing, whichever
/// of its envelopes is the bad one.
#[test]
fn a_refused_purge_delta_leaves_the_field_unchanged() {
    let f = make_fixture();
    let sign = |sk, id, purged| {
        sign_recipient_purges(
            sk,
            id,
            &f.params.owner,
            RecipientPurges { version: 1, purged },
        )
        .unwrap()
    };
    let good = sign(&f.bob_sk, f.bob_id, vec![tok(1)]);
    let over_cap = (0..MAX_PURGED_TOMBSTONES_PER_RECIPIENT as u32 + 1)
        .map(|i| {
            let mut t = [0u8; 16];
            t[0..4].copy_from_slice(&i.to_le_bytes());
            PurgeToken(t)
        })
        .collect();
    let bad = sign(&f.alice_sk, f.alice_id, over_cap);
    for advanced_purges in [vec![good.clone(), bad.clone()], vec![bad, good]] {
        let mut dms = f.state.direct_messages.clone();
        dms.apply_delta(
            &f.state,
            &f.params,
            &Some(DirectMessagesDelta {
                new_messages: vec![],
                advanced_purges,
            }),
        )
        .expect_err("an envelope over the cap refuses the delta");
        assert_eq!(dms, f.state.direct_messages);
    }
}

/// A whole state refused for one record changes nothing in the room it was
/// merged into, by either merge: no field applied before the bad one stays.
#[test]
fn a_refused_whole_state_leaves_the_room_unchanged() {
    let f = make_fixture();
    let mut incoming = f.state.clone();
    incoming.bans.0.push(AuthorizedUserBan::new(
        UserBan {
            owner_member_id: f.owner_id,
            banned_at: SystemTime::UNIX_EPOCH.into(),
            banned_user: f.carol_id,
        },
        f.owner_id,
        &f.owner_sk,
    ));
    let mut bad = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![tok(1)],
        },
    )
    .unwrap();
    bad.state.version = 0;
    incoming.direct_messages.purges.push(bad);

    let mut room = f.state.clone();
    room.merge_through_summary(&f.params, &incoming)
        .expect_err("version 0 is reserved");
    assert_eq!(room, f.state);
    room.merge_from(&f.params, &incoming)
        .expect_err("version 0 is reserved");
    assert_eq!(room, f.state);
}

#[test]
fn duplicate_recipient_purges_envelope_rejected() {
    let f = make_fixture();
    let env1 = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![tok(1)],
        },
    )
    .unwrap();
    let env2 = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 2,
            purged: vec![tok(1), tok(2)],
        },
    )
    .unwrap();
    let mut state = f.state.clone();
    state.direct_messages.purges.push(env1);
    state.direct_messages.purges.push(env2);
    let err = state
        .direct_messages
        .verify(&state, &f.params)
        .expect_err("verify should fail");
    assert!(err.contains("duplicate envelope"), "got: {err}");
}

// ---------------------------------------------------------------------------
// Future-skew helper
// ---------------------------------------------------------------------------

#[test]
fn future_skew_boundary() {
    let now = 1_700_000_000u64;
    assert!(check_dm_future_skew(now, now).is_ok());
    assert!(check_dm_future_skew(now + MAX_DM_FUTURE_SKEW_SECS, now).is_ok());
    let err = check_dm_future_skew(now + MAX_DM_FUTURE_SKEW_SECS + 1, now)
        .expect_err("far-future must be rejected");
    assert!(err.contains("ahead of now"), "got: {err}");
    assert!(check_dm_future_skew(0, now).is_ok());
}

// ---------------------------------------------------------------------------
// Deterministic wire format (locked hex)
// ---------------------------------------------------------------------------

#[test]
fn direct_messages_wire_format_locked() {
    let sender_sk = SigningKey::from_bytes(&[7u8; 32]);
    let recipient_sk = SigningKey::from_bytes(&[11u8; 32]);
    let owner_sk = SigningKey::from_bytes(&[42u8; 32]);
    let room_owner_vk = owner_sk.verifying_key();

    let sender_id = MemberId::from(&sender_sk.verifying_key());
    let recipient_id = MemberId::from(&recipient_sk.verifying_key());

    let msg = sign_direct_message(
        &sender_sk,
        sender_id,
        recipient_id,
        &room_owner_vk,
        1_700_000_000,
        b"deterministic ciphertext".to_vec(),
    )
    .unwrap();

    let purges = sign_recipient_purges(
        &recipient_sk,
        recipient_id,
        &room_owner_vk,
        RecipientPurges {
            version: 5,
            purged: vec![PurgeToken([0xAA; 16]), PurgeToken([0xBB; 16])],
        },
    )
    .unwrap();

    let mut dms = DirectMessagesV1::default();
    dms.messages.push(msg);
    dms.purges.push(purges);

    let mut buf = Vec::new();
    ciborium::ser::into_writer(&dms, &mut buf).unwrap();

    let decoded: DirectMessagesV1 = ciborium::de::from_reader(buf.as_slice()).unwrap();
    assert_eq!(decoded, dms);

    let hex_actual = data_encoding::HEXLOWER.encode(&buf);
    let expected_hex_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("direct_messages_wire_format.hex");

    if std::env::var("RIVER_DM_WIRE_CAPTURE").is_ok() {
        std::fs::write(&expected_hex_path, &hex_actual).unwrap();
        eprintln!("captured wire format to {}", expected_hex_path.display());
    }

    let expected_hex = std::fs::read_to_string(&expected_hex_path).unwrap_or_else(|e| {
        panic!(
            "missing wire-format snapshot at {}: {e}. \
             Run `RIVER_DM_WIRE_CAPTURE=1 cargo test --test direct_messages_test \
             direct_messages_wire_format_locked` once to capture, then commit \
             the file.",
            expected_hex_path.display()
        )
    });
    let expected_hex = expected_hex.trim();
    assert_eq!(
        expected_hex, hex_actual,
        "wire format drifted!\nold: {expected_hex}\nnew: {hex_actual}"
    );
}

/// The pre-freenet/river#575 snapshot of the exact same fixture, kept as a
/// permanent legacy-decode fixture. It was written by the code as it stood
/// before signatures moved to a CBOR byte string, so its `sender_signature` and
/// `recipient_signature` are genuinely in the legacy array-of-integers form —
/// not something this test could have produced accidentally.
///
/// Two assertions, and both matter:
///
/// * it still decodes — this is the arm that keeps pre-#575 rooms alive across
///   the contract migration, which re-PUTs existing state;
/// * re-encoding what it decodes to yields the CURRENT snapshot, byte for byte
///   — so old bytes are canonicalized on the way through and cannot alias to a
///   second on-wire representation of the same state between peers.
///
/// Do NOT regenerate this file. It is a frozen historical artifact; if it ever
/// stops decoding, the legacy arm of `util::sig_serde` has been broken and
/// every existing room would be stranded.
#[test]
fn legacy_signature_array_wire_format_still_decodes_and_canonicalizes() {
    let tests_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let legacy_hex =
        std::fs::read_to_string(tests_dir.join("direct_messages_wire_format_legacy_sig_array.hex"))
            .expect("frozen pre-#575 wire-format fixture must be present");
    let legacy_bytes = data_encoding::HEXLOWER
        .decode(legacy_hex.trim().as_bytes())
        .expect("fixture must be valid hex");

    let decoded: DirectMessagesV1 = ciborium::de::from_reader(legacy_bytes.as_slice())
        .expect("pre-#575 direct-message state must still decode");
    assert_eq!(decoded.messages.len(), 1);
    assert_eq!(decoded.purges.len(), 1);

    let mut re_encoded = Vec::new();
    ciborium::ser::into_writer(&decoded, &mut re_encoded).unwrap();
    assert_ne!(
        re_encoded, legacy_bytes,
        "the legacy fixture must NOT already be in the byte-string form, or \
         this test proves nothing"
    );
    assert!(
        re_encoded.len() < legacy_bytes.len(),
        "the byte-string form must be smaller: {} vs {}",
        re_encoded.len(),
        legacy_bytes.len()
    );

    let current_hex =
        std::fs::read_to_string(tests_dir.join("direct_messages_wire_format.hex")).unwrap();
    assert_eq!(
        data_encoding::HEXLOWER.encode(&re_encoded),
        current_hex.trim(),
        "re-encoding the legacy fixture must reproduce the current snapshot"
    );
}

// ---------------------------------------------------------------------------
// Domain separation: DM signed bytes start with 'M', purge with 'P'
// ---------------------------------------------------------------------------

#[test]
fn signed_bytes_carry_domain_tag() {
    let f = make_fixture();
    let dm_bytes =
        build_direct_message_signed_bytes(f.alice_id, f.bob_id, &f.params.owner, 0, b"hi").unwrap();
    assert_eq!(dm_bytes[0], DOMAIN_TAG_MESSAGE);

    let p_bytes = build_recipient_purges_signed_bytes(
        f.bob_id,
        &f.params.owner,
        &RecipientPurges {
            version: 1,
            purged: vec![tok(0xAB)],
        },
    )
    .unwrap();
    assert_eq!(p_bytes[0], DOMAIN_TAG_PURGES);
    assert_ne!(dm_bytes[0], p_bytes[0]);
}

// ---------------------------------------------------------------------------
// Owner can DM members + members can DM owner
// ---------------------------------------------------------------------------

#[test]
fn owner_can_send_dm_to_member() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.owner_sk, f.owner_id, f.bob_id, 1, b"from owner");
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);
    assert!(state.verify(&state, &f.params).is_ok());
}

#[test]
fn member_can_send_dm_to_owner() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.owner_id, 1, b"to owner");
    let mut state = f.state.clone();
    state.direct_messages.messages.push(msg);
    assert!(state.verify(&state, &f.params).is_ok());
}

// ---------------------------------------------------------------------------
// CRDT convergence: commutativity + idempotency of apply_delta
// ---------------------------------------------------------------------------

#[test]
fn apply_delta_commutativity_two_messages() {
    let f = make_fixture();
    let m1 = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hello");
    let m2 = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 2, b"world");

    let mut a = f.state.clone();
    let mut b = f.state.clone();

    let delta_a = DirectMessagesDelta {
        new_messages: vec![m1.clone()],
        advanced_purges: vec![],
    };
    let delta_b = DirectMessagesDelta {
        new_messages: vec![m2.clone()],
        advanced_purges: vec![],
    };

    a.direct_messages
        .apply_delta(&a.clone(), &f.params, &Some(delta_a.clone()))
        .unwrap();
    a.direct_messages
        .apply_delta(&a.clone(), &f.params, &Some(delta_b.clone()))
        .unwrap();

    b.direct_messages
        .apply_delta(&b.clone(), &f.params, &Some(delta_b))
        .unwrap();
    b.direct_messages
        .apply_delta(&b.clone(), &f.params, &Some(delta_a))
        .unwrap();

    assert_eq!(
        a.direct_messages, b.direct_messages,
        "applying deltas in different orders must converge"
    );
}

#[test]
fn apply_delta_commutativity_message_then_purge_vs_purge_then_message() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi bob");
    let purge = sign_recipient_purges(
        &f.bob_sk,
        f.bob_id,
        &f.params.owner,
        RecipientPurges {
            version: 1,
            purged: vec![msg.purge_token()],
        },
    )
    .unwrap();

    let m_delta = DirectMessagesDelta {
        new_messages: vec![msg.clone()],
        advanced_purges: vec![],
    };
    let p_delta = DirectMessagesDelta {
        new_messages: vec![],
        advanced_purges: vec![purge.clone()],
    };

    let mut a = f.state.clone();
    a.direct_messages
        .apply_delta(&a.clone(), &f.params, &Some(m_delta.clone()))
        .unwrap();
    a.direct_messages
        .apply_delta(&a.clone(), &f.params, &Some(p_delta.clone()))
        .unwrap();

    let mut b = f.state.clone();
    b.direct_messages
        .apply_delta(&b.clone(), &f.params, &Some(p_delta))
        .unwrap();
    b.direct_messages
        .apply_delta(&b.clone(), &f.params, &Some(m_delta))
        .unwrap();

    assert_eq!(a.direct_messages, b.direct_messages, "must converge");
    assert!(
        a.direct_messages.messages.is_empty(),
        "tombstone must win regardless of order"
    );
}

#[test]
fn apply_delta_idempotency() {
    let f = make_fixture();
    let m = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi");
    let delta = DirectMessagesDelta {
        new_messages: vec![m.clone()],
        advanced_purges: vec![],
    };

    let mut once = f.state.clone();
    once.direct_messages
        .apply_delta(&once.clone(), &f.params, &Some(delta.clone()))
        .unwrap();

    let mut twice = once.clone();
    twice
        .direct_messages
        .apply_delta(&twice.clone(), &f.params, &Some(delta))
        .unwrap();

    assert_eq!(
        once.direct_messages, twice.direct_messages,
        "applying the same delta twice must be idempotent"
    );
    assert_eq!(once.direct_messages.messages.len(), 1);
}

// ---------------------------------------------------------------------------
// Intra-delta duplicate-signature dedup
// ---------------------------------------------------------------------------

#[test]
fn intra_delta_duplicate_signature_only_pushes_once() {
    let f = make_fixture();
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi");
    // Same message twice in the same delta.
    let delta = DirectMessagesDelta {
        new_messages: vec![msg.clone(), msg.clone()],
        advanced_purges: vec![],
    };
    let mut state = f.state.clone();
    state
        .direct_messages
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .unwrap();
    assert_eq!(
        state.direct_messages.messages.len(),
        1,
        "duplicate within delta must not double-push"
    );
}

// ---------------------------------------------------------------------------
// apply_delta silent-drop branches
// ---------------------------------------------------------------------------

#[test]
fn apply_delta_silently_drops_non_member_sender() {
    let f = make_fixture();
    let stranger_sk = SigningKey::generate(&mut OsRng);
    let stranger_id = MemberId::from(&stranger_sk.verifying_key());
    let msg = sign_direct_message(
        &stranger_sk,
        stranger_id,
        f.bob_id,
        &f.params.owner,
        1,
        b"hi".to_vec(),
    )
    .unwrap();
    let delta = DirectMessagesDelta {
        new_messages: vec![msg],
        advanced_purges: vec![],
    };
    let mut state = f.state.clone();
    state
        .direct_messages
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .expect("apply_delta succeeds");
    assert!(
        state.direct_messages.messages.is_empty(),
        "stranger-sender must be silently dropped"
    );
}

#[test]
fn apply_delta_silently_drops_self_dm() {
    let f = make_fixture();
    // Construct a self-DM manually since sign_direct_message rejects it.
    let timestamp = 1u64;
    let bytes = build_direct_message_signed_bytes(
        f.alice_id,
        f.alice_id,
        &f.params.owner,
        timestamp,
        b"hi",
    )
    .unwrap();
    let sig = f.alice_sk.sign(&bytes);
    let manual = AuthorizedDirectMessage {
        message: DirectMessage {
            sender: f.alice_id,
            recipient: f.alice_id,
            timestamp,
            ciphertext: b"hi".to_vec(),
        },
        sender_signature: sig,
    };
    let delta = DirectMessagesDelta {
        new_messages: vec![manual],
        advanced_purges: vec![],
    };
    let mut state = f.state.clone();
    state
        .direct_messages
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .expect("apply_delta succeeds (drops self-DM silently)");
    assert!(state.direct_messages.messages.is_empty());
}

#[test]
fn apply_delta_silently_drops_oversize_ciphertext() {
    let f = make_fixture();
    let too_big = vec![0u8; MAX_DM_CIPHERTEXT_BYTES + 1];
    let msg = dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, &too_big);
    let delta = DirectMessagesDelta {
        new_messages: vec![msg],
        advanced_purges: vec![],
    };
    let mut state = f.state.clone();
    state
        .direct_messages
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .expect("apply_delta succeeds");
    assert!(state.direct_messages.messages.is_empty());
}

/// The per-pair cap keeps the NEWEST `MAX_DM_MESSAGES_PER_PAIR`, evicting the
/// oldest — it does NOT drop the arrival.
///
/// This test was previously named `apply_delta_silently_drops_per_pair_overflow`
/// and asserted only `len == MAX`, which stayed green across the first-come-wins
/// -> newest-N change while its name and failure message asserted the OPPOSITE
/// of what the code now does. A length check cannot tell "kept the arrival,
/// evicted the oldest" from "dropped the arrival", so it now asserts on the
/// SET: the newcomer is present and the displaced oldest is gone.
#[test]
fn apply_delta_evicts_the_oldest_to_admit_a_newer_message_at_the_pair_cap() {
    let f = make_fixture();
    let mut state = f.state.clone();
    // Pre-fill to the cap.
    for i in 0..MAX_DM_MESSAGES_PER_PAIR as u64 {
        state
            .direct_messages
            .messages
            .push(dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, i, b"x"));
    }
    // One more in a delta, NEWER than everything held. It must be admitted and
    // must displace the oldest — never rejected, and never take the pair over
    // the cap.
    let newcomer = dm_at(
        &f,
        &f.alice_sk,
        f.alice_id,
        f.bob_id,
        MAX_DM_MESSAGES_PER_PAIR as u64 + 100,
        b"over",
    );
    // Applied at ROOM level: the per-pair cap is a room rule, enforced by
    // `post_apply_cleanup` after every field has applied.
    let delta = ChatRoomStateV1Delta {
        direct_messages: Some(DirectMessagesDelta {
            new_messages: vec![newcomer.clone()],
            advanced_purges: vec![],
        }),
        ..Default::default()
    };
    state
        .apply_delta(&state.clone(), &f.params, &Some(delta))
        .expect("apply_delta must NOT fail at the per-pair cap");

    assert_eq!(
        state.direct_messages.messages.len(),
        MAX_DM_MESSAGES_PER_PAIR,
        "the pair must still be exactly at the cap"
    );
    assert!(
        state
            .direct_messages
            .messages
            .iter()
            .any(|m| m.sender_signature == newcomer.sender_signature),
        "the NEWER arrival must be admitted — first-come-wins silently discarded \
         every later DM once a pair filled up, which is the user-visible half of \
         the bug this change fixes"
    );
    assert!(
        !state
            .direct_messages
            .messages
            .iter()
            .any(|m| m.message.timestamp == 0),
        "and the OLDEST held DM must be the one evicted to make room"
    );
}

// ---------------------------------------------------------------------------
// compose_direct_message / open_direct_message / advance_recipient_purges
// (#243 — helpers that UI + riverctl share so wire bytes are identical)
// ---------------------------------------------------------------------------

#[cfg(feature = "pq-kem-randomized")]
mod end_to_end_helpers {
    use super::*;

    fn kem(sk: &ed25519_dalek::SigningKey) -> Vec<u8> {
        river_core::pq_kem::member_kem_public(sk).to_bytes()
    }
    use river_core::room_state::direct_messages::{
        advance_recipient_purges, compose_direct_message, open_direct_message,
    };

    #[test]
    fn compose_then_open_round_trips_through_full_room_state() {
        let f = make_fixture();
        let alice_vk = f.alice_sk.verifying_key();
        let bob_vk = f.bob_sk.verifying_key();

        // Alice encrypts + signs a body to Bob.
        let body = b"hello bob, this is alice";
        let now = 1_700_000_000;
        let auth = compose_direct_message(
            &f.alice_sk,
            &bob_vk,
            Some(kem(&f.bob_sk).as_slice()),
            &f.params.owner,
            now,
            now,
            body,
        )
        .expect("compose_direct_message");

        // Sender signature must validate against alice's vk.
        auth.verify_signature(&alice_vk, &f.params.owner)
            .expect("sender signature must verify");

        // Wrap in room state and run the full ComposableState verify path.
        let mut state = f.state.clone();
        state.direct_messages.messages.push(auth.clone());
        state.verify(&state, &f.params).expect("state must verify");

        // Bob can read it back.
        let plaintext = open_direct_message(&f.bob_sk, &alice_vk, &auth).expect("bob decrypts");
        assert_eq!(plaintext, body);

        // Carol can NOT read it.
        assert!(open_direct_message(&f.carol_sk, &alice_vk, &auth).is_err());
    }

    /// No X25519-only fallback (Ian, 2026-12-03): with no published key the
    /// DM is refused, and the error is the one clients match on.
    #[test]
    fn compose_refuses_a_recipient_without_a_pq_key() {
        use river_core::room_state::direct_messages::NO_PQ_KEY_REFUSAL;
        let f = make_fixture();
        let err = compose_direct_message(
            &f.alice_sk,
            &f.bob_sk.verifying_key(),
            None,
            &f.params.owner,
            1,
            1,
            b"hi",
        )
        .unwrap_err();
        assert_eq!(err, NO_PQ_KEY_REFUSAL);
    }

    /// A v1 (X25519) DM from before the change still opens, so history
    /// stays readable.
    #[test]
    fn a_v1_dm_still_opens() {
        let f = make_fixture();
        let envelope = river_core::ecies::seal_dm_for_recipient(&f.bob_sk.verifying_key(), b"old");
        let alice = MemberId::from(&f.alice_sk.verifying_key());
        let bob = MemberId::from(&f.bob_sk.verifying_key());
        let auth = river_core::room_state::direct_messages::sign_direct_message(
            &f.alice_sk,
            alice,
            bob,
            &f.params.owner,
            1,
            envelope,
        )
        .unwrap();
        assert!(!river_core::pq_dm::is_dm_v2(&auth.message.ciphertext));
        assert_eq!(
            open_direct_message(&f.bob_sk, &f.alice_sk.verifying_key(), &auth).unwrap(),
            b"old"
        );
    }

    #[test]
    fn compose_rejects_self_dm() {
        let f = make_fixture();
        let alice_vk = f.alice_sk.verifying_key();
        let err = compose_direct_message(
            &f.alice_sk,
            &alice_vk,
            Some(kem(&f.alice_sk).as_slice()),
            &f.params.owner,
            1,
            1,
            b"talking to myself",
        )
        .unwrap_err();
        assert!(err.contains("sender and recipient must differ"), "{err}");
    }

    #[test]
    fn compose_rejects_future_skew() {
        let f = make_fixture();
        let bob_vk = f.bob_sk.verifying_key();
        let now = 1_700_000_000;
        let future = now + MAX_DM_FUTURE_SKEW_SECS + 10;
        let err = compose_direct_message(
            &f.alice_sk,
            &bob_vk,
            Some(kem(&f.bob_sk).as_slice()),
            &f.params.owner,
            future,
            now,
            b"future me",
        )
        .unwrap_err();
        assert!(err.contains("ahead of now"), "{err}");
    }

    #[test]
    fn compose_rejects_overlong_body() {
        let f = make_fixture();
        let bob_vk = f.bob_sk.verifying_key();
        // MAX_DM_CIPHERTEXT_BYTES applies to the envelope; build a body
        // big enough that even with overhead removed it overflows the cap.
        let body = vec![0xAB; MAX_DM_CIPHERTEXT_BYTES + 1];
        let err = compose_direct_message(
            &f.alice_sk,
            &bob_vk,
            Some(kem(&f.bob_sk).as_slice()),
            &f.params.owner,
            1,
            1,
            &body,
        )
        .unwrap_err();
        assert!(err.contains("body too large"), "{err}");
    }

    #[test]
    fn advance_recipient_purges_unions_and_bumps_version() {
        let f = make_fixture();
        let bob_vk = f.bob_sk.verifying_key();

        // Compose a DM and have Bob purge it.
        let auth = compose_direct_message(
            &f.alice_sk,
            &bob_vk,
            Some(kem(&f.bob_sk).as_slice()),
            &f.params.owner,
            1,
            1,
            b"spam",
        )
        .unwrap();
        let token = auth.purge_token();

        let envelope1 = advance_recipient_purges(&f.bob_sk, &f.params.owner, None, [token])
            .expect("advance_recipient_purges (initial)");
        assert_eq!(envelope1.state.version, 1);
        assert_eq!(envelope1.state.purged, vec![token]);
        envelope1
            .verify_signature(&bob_vk, &f.params.owner)
            .expect("envelope1 verifies");

        // Compose another, purge that too — version bumps and list unions.
        let auth2 = compose_direct_message(
            &f.alice_sk,
            &bob_vk,
            Some(kem(&f.bob_sk).as_slice()),
            &f.params.owner,
            2,
            2,
            b"more spam",
        )
        .unwrap();
        let token2 = auth2.purge_token();

        let envelope2 =
            advance_recipient_purges(&f.bob_sk, &f.params.owner, Some(&envelope1), [token2])
                .expect("advance_recipient_purges (bump)");
        assert_eq!(envelope2.state.version, 2);
        // Sorted dedup union.
        let mut expected = vec![token, token2];
        expected.sort();
        assert_eq!(envelope2.state.purged, expected);
        envelope2
            .verify_signature(&bob_vk, &f.params.owner)
            .expect("envelope2 verifies");
    }

    #[test]
    fn advance_recipient_purges_rejects_recipient_mismatch() {
        let f = make_fixture();
        // Build a bob-signed envelope, then try to extend it with alice's key.
        let auth = compose_direct_message(
            &f.alice_sk,
            &f.bob_sk.verifying_key(),
            Some(kem(&f.bob_sk).as_slice()),
            &f.params.owner,
            1,
            1,
            b"spam",
        )
        .unwrap();
        let bob_env =
            advance_recipient_purges(&f.bob_sk, &f.params.owner, None, [auth.purge_token()])
                .unwrap();

        let err =
            advance_recipient_purges(&f.alice_sk, &f.params.owner, Some(&bob_env), []).unwrap_err();
        assert!(err.contains("signing key"), "{err}");
    }

    #[test]
    fn end_to_end_send_purge_resend_through_apply_delta() {
        // Tie the helpers, sign-path, and ComposableState together: send a
        // DM, observe it on the recipient side, purge it, attempt to
        // re-deliver -> the tombstone gate must drop the redelivery.
        let f = make_fixture();
        let bob_vk = f.bob_sk.verifying_key();
        let mut state = f.state.clone();

        let auth = compose_direct_message(
            &f.alice_sk,
            &bob_vk,
            Some(kem(&f.bob_sk).as_slice()),
            &f.params.owner,
            1,
            1,
            b"hi",
        )
        .unwrap();
        let delta1 = DirectMessagesDelta {
            new_messages: vec![auth.clone()],
            advanced_purges: vec![],
        };
        state
            .direct_messages
            .apply_delta(&state.clone(), &f.params, &Some(delta1))
            .unwrap();
        assert_eq!(state.direct_messages.messages.len(), 1);

        // Bob purges; state already had no envelope, so this is version 1.
        let purge =
            advance_recipient_purges(&f.bob_sk, &f.params.owner, None, [auth.purge_token()])
                .unwrap();
        let delta2 = DirectMessagesDelta {
            new_messages: vec![],
            advanced_purges: vec![purge.clone()],
        };
        state
            .direct_messages
            .apply_delta(&state.clone(), &f.params, &Some(delta2))
            .unwrap();
        assert!(
            state.direct_messages.messages.is_empty(),
            "purge must drop the existing message"
        );
        assert_eq!(state.direct_messages.purges.len(), 1);

        // Re-delivery of the same signed bytes must be tombstoned.
        let delta3 = DirectMessagesDelta {
            new_messages: vec![auth.clone()],
            advanced_purges: vec![],
        };
        state
            .direct_messages
            .apply_delta(&state.clone(), &f.params, &Some(delta3))
            .unwrap();
        assert!(
            state.direct_messages.messages.is_empty(),
            "re-delivered message must be dropped by the tombstone gate"
        );

        // Whole-state verify still holds.
        state.verify(&state, &f.params).expect("state must verify");
    }

    #[test]
    fn pair_message_count_only_counts_the_ordered_pair() {
        use river_core::room_state::direct_messages::pair_message_count;
        let f = make_fixture();
        let mut dms = DirectMessagesV1::default();
        dms.messages
            .push(dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 1, b"hi 1"));
        dms.messages
            .push(dm_at(&f, &f.alice_sk, f.alice_id, f.bob_id, 2, b"hi 2"));
        dms.messages.push(dm_at(
            &f,
            &f.bob_sk,
            f.bob_id,
            f.alice_id,
            3,
            b"back at you",
        ));
        dms.messages.push(dm_at(
            &f,
            &f.alice_sk,
            f.alice_id,
            f.carol_id,
            4,
            b"hi carol",
        ));

        // Ordered pair (alice -> bob) only.
        assert_eq!(pair_message_count(&dms, f.alice_id, f.bob_id), 2);
        assert_eq!(pair_message_count(&dms, f.bob_id, f.alice_id), 1);
        assert_eq!(pair_message_count(&dms, f.alice_id, f.carol_id), 1);
        assert_eq!(pair_message_count(&dms, f.carol_id, f.alice_id), 0);
        assert_eq!(pair_message_count(&dms, f.bob_id, f.carol_id), 0);
    }
}
