use super::*;
use crate::rooms::room_tests::{Fixture, SECRET};
use crate::rooms::work::stored;
use freenet_stdlib::client_api::ContractRequest;
use river_core::room_state::member::MemberId;

fn now() -> SystemTime {
    SystemTime::now()
}

fn minutes(t: SystemTime) -> u32 {
    (t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        / 60) as u32
}

// A new room --------------------------------------------------------------------------------

/// The room contract is compiled in, so CI must build and test this app when it changes: a new
/// contract changes every room's key.
#[test]
fn apps_yml_runs_when_the_room_contract_changes() {
    const WORKFLOW: &str = include_str!("../../../../.github/workflows/apps.yml");
    assert_eq!(
        WORKFLOW
            .matches("- 'ui/public/contracts/room_contract.wasm'")
            .count(),
        2,
        "in the pull_request and push path lists"
    );
}

#[test]
fn apps_yml_runs_when_short_handle_changes() {
    const WORKFLOW: &str = include_str!("../../../../.github/workflows/apps.yml");
    assert_eq!(
        WORKFLOW.matches("- 'ui/src/short_handle.rs'").count(),
        2,
        "short_handle.rs must be in the pull_request and push path lists"
    );
}

#[test]
fn a_new_public_room_is_the_web_uis() {
    let owner = SigningKey::from_bytes(&[40; 32]);
    let owner_vk = owner.verifying_key();
    let plan = new_room(owner.clone(), "Book club", "Ada", false).unwrap();
    let room = &plan.room;
    assert_eq!(room.owner_vk, owner_vk);
    assert_eq!(room.self_verifying_key(), Some(owner_vk));
    assert_eq!(room.self_vk, Some(owner_vk));
    // The web UI's key for this owner and the bundled contract.
    let expected = ContractKey::from_params_and_code(
        Parameters::from(params_bytes(&owner_vk)),
        ContractCode::from(ROOM_CONTRACT_WASM),
    );
    assert_eq!(room.contract_key, expected);
    // The owner holds none of an invitee's credentials.
    assert!(room.self_authorized_member.is_none() && room.invite_chain.is_empty());
    assert!(room.invitation_secrets.is_empty() && room.self_nickname.is_none());
    let state = &room.room_state;
    let params = ChatRoomParametersV1 { owner: owner_vk };
    state.verify(state, &params).expect("the room accepts it");
    assert_eq!(state.normalized(&params).unwrap(), *state);
    let config = &state.configuration.configuration;
    assert_eq!(config.privacy_mode, PrivacyMode::Public);
    assert_eq!(config.owner_member_id, MemberId::from(&owner_vk));
    let view = LiveRoom::new(stored(room)).view(&minutes);
    assert_eq!(view.name, "Book club");
    assert!(!view.private);
    let me = view.members.iter().find(|m| m.id == view.me).unwrap();
    assert_eq!(me.nickname, "Ada");
    assert_eq!(state.member_info.member_info[0].member_info.version, 0);
}

/// The new room's secret record is stamped from the real clock.
#[test]
fn a_new_private_rooms_secret_record_is_stamped_a_whole_millisecond() {
    let plan = new_room(SigningKey::from_bytes(&[43; 32]), "Club", "Ada", true).unwrap();
    let versions = &plan.room.room_state.secrets.versions;
    assert!(!versions.is_empty());
    for v in versions {
        let d = v
            .record
            .created_at
            .duration_since(SystemTime::UNIX_EPOCH.into())
            .unwrap();
        assert_eq!(d.subsec_nanos() % 1_000_000, 0, "{d:?}");
    }
}

#[test]
fn a_new_private_room_seals_its_name_and_nickname_and_gives_the_owner_the_secret() {
    let owner = SigningKey::from_bytes(&[41; 32]);
    let plan = new_room(owner, "Secret club", "Ada", true).unwrap();
    let state = &plan.room.room_state;
    let config = &state.configuration.configuration;
    assert_eq!(config.privacy_mode, PrivacyMode::Private);
    assert!(matches!(
        config.display.name,
        SealedBytes::Private {
            secret_version: 0,
            declared_len_bytes: 11,
            ..
        }
    ));
    assert!(matches!(
        state.member_info.member_info[0]
            .member_info
            .preferred_nickname,
        SealedBytes::Private {
            secret_version: 0,
            ..
        }
    ));
    assert_eq!(state.secrets.current_version, 0);
    assert_eq!(state.secrets.versions.len(), 1);
    // The owner's version 0 is a hybrid record (a key wrap and one version 2 blob), never a v1 blob.
    assert!(state.secrets.encrypted_secrets.is_empty());
    assert_eq!(state.secrets.member_key_wraps.len(), 1);
    assert_eq!(state.secrets.encrypted_secrets_v2.len(), 1);
    // The owner reads it back from the room alone, as the web UI does after a reload.
    let view = LiveRoom::new(stored(&plan.room)).view(&minutes);
    assert_eq!(view.name, "Secret club");
    assert!(view.private);
    let me = view.members.iter().find(|m| m.id == view.me).unwrap();
    assert_eq!(me.nickname, "Ada");
    // The room's secret is not stored beside the key: the owner's blob is the record.
    assert!(plan.room.invitation_secrets.is_empty());
}

#[test]
fn the_seed_put_carries_the_contract_its_parameters_and_the_normalized_state() {
    let plan = new_room(SigningKey::from_bytes(&[42; 32]), "Room", "Ada", false).unwrap();
    let ContractRequest::Put {
        contract,
        state,
        subscribe,
        ..
    } = plan.put()
    else {
        panic!("a PUT");
    };
    assert!(subscribe);
    assert_eq!(contract.key(), plan.room.contract_key);
    let sent: ChatRoomStateV1 = ciborium::de::from_reader(state.as_ref()).unwrap();
    assert_eq!(sent, plan.room.room_state);
}

#[test]
fn a_room_the_room_would_refuse_is_not_made() {
    let owner = || SigningKey::from_bytes(&[43; 32]);
    for (name, nick) in [
        ("", "Ada"),
        ("   ", "Ada"),
        ("Book\u{200B}club", "Ada"),
        ("Book club", "A\u{202E}da"),
        (&*"n".repeat(1000), "Ada"),
        ("Book club", &*"k".repeat(1000)),
    ] {
        assert!(create_refusal(name, nick).is_some(), "{name:?} / {nick:?}");
        assert!(new_room(owner(), name, nick, false).is_err());
    }
    assert_eq!(create_refusal("Book club", "Ada"), None);
}

// Invitations --------------------------------------------------------------------------------

const WEB_APP: &str = "http://127.0.0.1:7509/v1/contract/web/raAq/";

#[test]
fn an_invitation_is_signed_by_the_inviting_member_and_carries_the_rooms_secrets() {
    let f = Fixture::new();
    let room = LiveRoom::new(f.stored(f.private_state()));
    let (inv, link) = invitation(&room, WEB_APP).unwrap();
    assert_eq!(inv.room, f.owner.verifying_key());
    let member = &inv.invitee.member;
    assert_eq!(member.owner_member_id, f.owner_id());
    // `me` invites, not the owner: the signature is `me`'s.
    assert_eq!(member.invited_by, f.me_id());
    assert_eq!(member.member_vk, inv.invitee_signing_key.verifying_key());
    inv.invitee
        .verify_signature(&f.me.verifying_key())
        .expect("signed by the inviting member");
    assert!(
        inv.invitee
            .verify_signature(&f.owner.verifying_key())
            .is_err()
    );
    assert_eq!(inv.room_secrets, vec![(0, SECRET)]);
    // The link is the web app's, with the code.
    let code = link
        .strip_prefix(&format!("{WEB_APP}?invitation="))
        .unwrap();
    assert!(Invitation::from_encoded_string(code).unwrap() == inv);
    // Each invitation is a new invitee.
    let (again, _) = invitation(&room, WEB_APP).unwrap();
    assert_ne!(
        again.invitee_signing_key.to_bytes(),
        inv.invitee_signing_key.to_bytes()
    );
}

#[test]
fn a_public_room_invitation_carries_no_secrets_and_a_room_without_a_key_makes_none() {
    let plan = new_room(SigningKey::from_bytes(&[44; 32]), "Open", "Ada", false).unwrap();
    let room = LiveRoom::new(stored(&plan.room));
    let (inv, _) = invitation(&room, WEB_APP).unwrap();
    assert!(inv.room_secrets.is_empty());
    let f = Fixture::new();
    let mut keyless = f.stored(f.private_state());
    keyless.self_sk = None;
    keyless.self_vk = Some(f.me.verifying_key());
    assert!(invitation(&LiveRoom::new(keyless), WEB_APP).is_err());
}

#[test]
fn secrets_by_version_are_in_version_order() {
    let f = Fixture::new();
    let mut state = f.private_state();
    crate::rooms::room_tests::add_secret(&f, &mut state, 2, &[9; 32], &f.me);
    crate::rooms::room_tests::add_secret(&f, &mut state, 1, &[8; 32], &f.me);
    let room = LiveRoom::new(f.stored(state));
    let versions: Vec<u32> = room.secrets_by_version().iter().map(|(v, _)| *v).collect();
    assert_eq!(versions, [0, 1, 2]);
}

// Joining ------------------------------------------------------------------------------------

/// A public room owned by `owner`, and an invitation into it from the owner.
fn public_room_and_invitation(owner: &SigningKey) -> (ChatRoomStateV1, Invitation) {
    let plan = new_room(owner.clone(), "Open room", "Olive", false).unwrap();
    let room = LiveRoom::new(stored(&plan.room));
    let (inv, _) = invitation(&room, WEB_APP).unwrap();
    (plan.room.room_state, inv)
}

#[test]
fn joining_adds_the_invitee_their_nickname_and_a_join_event() {
    let owner = SigningKey::from_bytes(&[45; 32]);
    let (state, inv) = public_room_and_invitation(&owner);
    let key = contract_key(&owner.verifying_key());
    let at = now();
    let plan = join(&inv, "Bea", &state, key, at).unwrap();
    let me = MemberId::from(&inv.invitee_signing_key.verifying_key());
    let delta = plan.delta.as_ref().unwrap();
    assert_eq!(
        delta.members.as_ref().unwrap().added(),
        std::slice::from_ref(&inv.invitee)
    );
    let info = &delta.member_info.as_ref().unwrap()[0];
    assert_eq!(info.member_info.member_id, me);
    assert_eq!(info.member_info.version, 0);
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Bea".to_vec())
    );
    info.verify_signature_with_key(&inv.invitee_signing_key.verifying_key())
        .expect("signed by the invitee");
    let messages = delta.recent_messages.as_ref().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].message.author, me);
    assert_eq!(messages[0].message.content, RoomMessageBody::join_event());
    assert_eq!(
        messages[0].message.time,
        crate::signed_time::whole_millis(at).into()
    );
    // Joining again at the same time sends the same bytes (a resend after a lost answer).
    let again = join(&inv, "Bea", &state, key, at).unwrap();
    let cbor = |d: &ChatRoomStateV1Delta| {
        let mut b = Vec::new();
        ciborium::ser::into_writer(d, &mut b).unwrap();
        b
    };
    assert_eq!(cbor(again.delta.as_ref().unwrap()), cbor(delta));

    // What is stored: the invitation's identity and credentials, the room with the join in.
    let room = &plan.room;
    assert_eq!(room.owner_vk, owner.verifying_key());
    assert_eq!(room.contract_key, key);
    assert_eq!(
        room.self_verifying_key(),
        Some(inv.invitee_signing_key.verifying_key())
    );
    assert_eq!(room.self_authorized_member.as_ref(), Some(&inv.invitee));
    assert_eq!(room.self_member_info.as_ref(), Some(info));
    assert_eq!(room.self_nickname.as_deref(), Some("Bea"));
    let view = LiveRoom::new(stored(room)).view(&minutes);
    assert!(
        view.members
            .iter()
            .any(|m| m.nickname == "Bea" && m.id == view.me)
    );
    assert!(view.send_block.is_none(), "{:?}", view.send_block);
}

#[test]
fn joining_a_private_room_seals_the_nickname_with_the_invitations_secret() {
    let f = Fixture::new();
    let state = f.private_state();
    let room = LiveRoom::new(f.stored(state.clone()));
    let (mut inv, _) = invitation(&room, WEB_APP).unwrap();
    // A secret for a version the room has not reached is dropped.
    inv.room_secrets.push((5, [7; 32]));
    let plan = join(
        &inv,
        "Bea",
        &state,
        contract_key(&f.owner.verifying_key()),
        now(),
    )
    .unwrap();
    assert_eq!(plan.room.invitation_secrets, BTreeMap::from([(0, SECRET)]));
    let info = &plan.delta.as_ref().unwrap().member_info.as_ref().unwrap()[0];
    assert!(matches!(
        info.member_info.preferred_nickname,
        SealedBytes::Private {
            secret_version: 0,
            ..
        }
    ));
    // Readable with the room's secret: the members see the nickname.
    let view = LiveRoom::new(stored(&plan.room)).view(&minutes);
    assert_eq!(view.name, "Secret garden");
    assert!(
        view.members
            .iter()
            .any(|m| m.nickname == "Bea" && m.id == view.me)
    );
}

#[test]
fn a_private_room_with_no_secret_to_seal_with_gets_no_nickname_record() {
    let f = Fixture::new();
    let state = f.private_state();
    let room = LiveRoom::new(f.stored(state.clone()));
    let (mut inv, _) = invitation(&room, WEB_APP).unwrap();
    inv.room_secrets.clear();
    let plan = join(
        &inv,
        "Bea",
        &state,
        contract_key(&f.owner.verifying_key()),
        now(),
    )
    .unwrap();
    assert!(plan.delta.as_ref().unwrap().member_info.is_none());
    assert!(plan.room.self_member_info.is_none());
    // Still a member, with the join event in.
    assert!(plan.delta.as_ref().unwrap().members.is_some());
    assert_eq!(plan.room.self_nickname.as_deref(), Some("Bea"));
}

#[test]
fn a_room_that_would_not_take_the_invitee_refuses_the_join() {
    let owner = SigningKey::from_bytes(&[46; 32]);
    let key = contract_key(&owner.verifying_key());
    let (state, inv) = public_room_and_invitation(&owner);

    // Full.
    let mut full = state.clone();
    let mut config = full.configuration.configuration.clone();
    config.max_members = 0;
    config.configuration_version += 1;
    full.configuration = AuthorizedConfigurationV1::new(config, &owner);
    let Err(e) = join(&inv, "Bea", &full, key, now()) else {
        panic!("a full room refuses");
    };
    assert!(e.why.contains("full") && e.retry, "{e:?}");

    // Banned.
    let mut banned = state.clone();
    let ban = river_core::room_state::ban::AuthorizedUserBan::new(
        river_core::room_state::ban::UserBan {
            owner_member_id: MemberId::from(&owner.verifying_key()),
            banned_at: SystemTime::now().into(),
            banned_user: MemberId::from(&inv.invitee_signing_key.verifying_key()),
        },
        MemberId::from(&owner.verifying_key()),
        &owner,
    );
    banned.bans.0.push(ban);
    // Banned: final, nothing to try again.
    assert!(join(&inv, "Bea", &banned, key, now()).is_err_and(|e| !e.retry));

    // A room with another owner than the invitation names.
    let (other, _) = public_room_and_invitation(&SigningKey::from_bytes(&[47; 32]));
    assert!(join(&inv, "Bea", &other, key, now()).is_err());

    // A nickname over the room's limit, or none.
    let mut tight = state.clone();
    let mut config = tight.configuration.configuration.clone();
    config.max_nickname_size = 2;
    config.configuration_version += 1;
    tight.configuration = AuthorizedConfigurationV1::new(config, &owner);
    // Over the room's limit: final, and it says what to change.
    assert!(
        join(&inv, "Bea", &tight, key, now())
            .is_err_and(|e| !e.retry && e.why.contains("shorter nickname"))
    );
    assert!(join(&inv, "  ", &state, key, now()).is_err());
    assert!(join(&inv, "B\u{200B}ea", &state, key, now()).is_err());

    // And the room as it was takes them, as a new member.
    let plan = join(&inv, "Bea", &state, key, now()).unwrap();
    assert!(plan.adds_member());
}

#[test]
fn an_invitee_already_in_the_room_is_not_added_twice() {
    let f = Fixture::new();
    let state = f.private_state();
    // An invitation re-sent to `me`, who is already a member: the web UI's "Restore access".
    let owner_room = {
        let mut s = f.stored(state.clone());
        s.self_sk = Some(f.owner.clone());
        LiveRoom::new(s)
    };
    let (mut inv, _) = invitation(&owner_room, WEB_APP).unwrap();
    inv.invitee_signing_key = f.me.clone();
    inv.invitee = state.members.members[0].clone();
    let plan = join(
        &inv,
        "Mia",
        &state,
        contract_key(&f.owner.verifying_key()),
        now(),
    )
    .unwrap();
    // Nothing to send: no second join event, no version-0 nickname record replacing the one
    // the room has, and no invite chain re-added.
    assert!(plan.delta.is_none());
    assert!(!plan.adds_member(), "a join from a message refuses this");
    assert_eq!(
        plan.room.self_member_info.as_ref(),
        state
            .member_info
            .member_info
            .iter()
            .find(|i| i.member_info.member_id == f.me_id())
    );
}

#[test]
fn an_invitation_whose_key_is_not_its_membership_is_refused() {
    let owner = SigningKey::from_bytes(&[48; 32]);
    let (state, mut inv) = public_room_and_invitation(&owner);
    inv.invitee_signing_key = SigningKey::from_bytes(&[49; 32]);
    assert!(invitation_refusal(&inv).is_some());
    let e = join(
        &inv,
        "Bea",
        &state,
        contract_key(&owner.verifying_key()),
        now(),
    )
    .err()
    .unwrap();
    assert!(!e.retry && e.why.contains("damaged"), "{e:?}");
}

/// A secret blob addressed to the invitee that does not decrypt (damaged in the room) is
/// skipped, not fatal: the invitation's copy of the secret seals the nickname.
#[test]
fn a_blob_that_does_not_decrypt_falls_back_to_the_invitations_secret() {
    let f = Fixture::new();
    let mut state = f.private_state();
    let room = LiveRoom::new(f.stored(state.clone()));
    let (inv, _) = invitation(&room, WEB_APP).unwrap();
    // A blob for the invitee whose ciphertext is garbage.
    let me = MemberId::from(&inv.invitee_signing_key.verifying_key());
    let mut bad = state.secrets.encrypted_secrets[0].secret.clone();
    bad.member_id = me;
    bad.ciphertext = vec![1, 2, 3];
    // Signed by the owner, so the room itself takes it: only its ciphertext is damaged.
    state.secrets.encrypted_secrets.push(
        river_core::room_state::secret::AuthorizedEncryptedSecretForMember::new(bad, &f.owner),
    );
    assert!(current_secret_from_state(&state, &inv.room, &inv.invitee_signing_key).is_none());
    let plan = join(
        &inv,
        "Bea",
        &state,
        contract_key(&f.owner.verifying_key()),
        now(),
    )
    .expect("the join goes ahead");
    let delta = plan.delta.expect("something to send");
    let info = &delta.member_info.as_ref().expect("a nickname record")[0];
    let nickname = river_core::ecies::unseal_bytes_with_secrets(
        &info.member_info.preferred_nickname,
        &std::collections::HashMap::from([(0, SECRET)]),
    )
    .expect("sealed under the invitation's secret");
    assert_eq!(nickname, b"Bea");
}

#[test]
fn new_room_trims_what_was_typed() {
    let plan = new_room(
        SigningKey::from_bytes(&[50; 32]),
        "  Book club ",
        " Ada ",
        false,
    )
    .unwrap();
    // What the room stores, not how a view shows it (a view trims what it shows anyway).
    let state = &plan.room.room_state;
    assert_eq!(
        state.configuration.configuration.display.name,
        SealedBytes::public(b"Book club".to_vec())
    );
    assert_eq!(
        state.member_info.member_info[0]
            .member_info
            .preferred_nickname,
        SealedBytes::public(b"Ada".to_vec())
    );
}

// Pasted invitations --------------------------------------------------------------------------

#[test]
fn a_pasted_link_or_code_decodes_and_anything_else_is_refused_without_echoing_it() {
    let owner = SigningKey::from_bytes(&[50; 32]);
    let (_, inv) = public_room_and_invitation(&owner);
    let code = inv.to_encoded_string().unwrap();
    for pasted in [
        code.clone(),
        format!("  {code}\n"),
        format!("{WEB_APP}?invitation={code}"),
    ] {
        assert!(decode_invitation(&pasted).unwrap() == inv, "{pasted}");
    }
    // Garbage that is not base58, is base58 but not an invitation, or is a valid prefix cut
    // short: each is refused, none panics, none repeats the paste.
    let half = &code[..code.len() / 2];
    let secret = "SECRETSECRETSECRET";
    for bad in [
        "",
        "   ",
        "not a code!",
        "3mJr7AoUXx2Wqd",
        half,
        &format!("{WEB_APP}?invitation={half}"),
        &format!("0OIl{secret}"),
        &format!("{WEB_APP}?invitation=%FF%FE{secret}"),
    ] {
        let why = decode_invitation(bad).unwrap_err();
        assert!(!why.is_empty());
        assert!(!why.contains(secret) && !why.contains("3mJr7"), "{why}");
        if bad.trim().len() > 12 {
            assert!(!why.contains(bad.trim()), "{why}");
        }
    }
}

#[test]
fn a_paste_over_the_bound_is_refused_before_it_is_decoded() {
    let long = "z".repeat(MAX_INVITE_PASTE_LEN + 1);
    assert!(decode_invitation(&long).unwrap_err().contains("too long"));
    // At the bound, with the character base58 decodes slowest ("1" decodes for free), it is
    // decoded and refused for what it holds. Base58 decoding is quadratic, which is why the
    // bound is small. No timing is asserted: the decode completes.
    let at = "z".repeat(MAX_INVITE_PASTE_LEN);
    assert!(!decode_invitation(&at).unwrap_err().contains("too long"));
}

/// The bound leaves room for a private room that has rotated its secret 100 times (about 9.9 KB
/// as a code: each version's 32-byte secret costs about 90 characters).
#[test]
fn an_invitation_to_a_room_with_100_secret_versions_fits_the_bound() {
    let owner = SigningKey::from_bytes(&[53; 32]);
    let (_, mut inv) = public_room_and_invitation(&owner);
    inv.room_secrets = (0..100u32).map(|v| (v, [0xF0 ^ v as u8; 32])).collect();
    let code = inv.to_encoded_string().unwrap();
    assert!(code.len() < MAX_INVITE_PASTE_LEN, "{}", code.len());
    assert!(decode_invitation(&format!("{WEB_APP}?invitation={code}")).unwrap() == inv);
}

#[test]
fn an_invitation_whose_membership_is_for_another_room_is_refused() {
    let owner = SigningKey::from_bytes(&[51; 32]);
    let (_, mut inv) = public_room_and_invitation(&owner);
    // Names one room, grants membership in another.
    inv.room = SigningKey::from_bytes(&[52; 32]).verifying_key();
    let why = invitation_refusal(&inv).unwrap();
    assert!(why.contains("different room"), "{why}");
    assert!(decode_invitation(&inv.to_encoded_string().unwrap()).is_err());
}

#[test]
fn the_invitation_message_is_the_web_uis_and_cleans_the_room_name() {
    let msg = invitation_message("Book club", "http://x/?invitation=abc");
    assert!(
        msg.starts_with("You've been invited to join the chat room \"Book club\"!\n\nTo join:\n")
    );
    assert!(msg.contains("1. Install Freenet from https://freenet.org\n"));
    assert!(msg.contains("2. Open this link:\nhttp://x/?invitation=abc\n\n"));
    assert!(msg.contains("for you only"));
    // The owner's text: no control, line-separator, bidi, zero-width or other format
    // characters, bounded, and a stand-in when nothing is left.
    let odd = invitation_message("A\nB\u{7}C", "l");
    assert!(odd.contains("\"A BC\""), "{odd}");
    for hostile in [
        "Ro\u{202E}om",
        "Ro\u{2066}o\u{2069}m",
        "Ro\u{200B}o\u{FEFF}m",
        "Ro\u{AD}o\u{2060}m\u{E0041}",
    ] {
        assert_eq!(plain_room_name(hostile), "Room", "{hostile:?}");
        assert!(invitation_message(hostile, "l").contains("\"Room\""));
    }
    // The sidebar's own cleaning: line and paragraph separators and doubled spaces are single
    // spaces, and the joiners some scripts need (ZWNJ, ZWJ) stay.
    assert_eq!(
        plain_room_name("Book\u{2028}club\u{2029}  night"),
        "Book club night"
    );
    assert_eq!(plain_room_name("  a   b  "), "a b");
    assert_eq!(
        plain_room_name("\u{0645}\u{200C}\u{06CC}"),
        "\u{0645}\u{200C}\u{06CC}"
    );
    assert_eq!(plain_room_name("a\u{200D}b"), "a\u{200D}b");
    for hidden in ["\u{202E}\u{200B}", "\u{2028}", "   ", ""] {
        assert_eq!(plain_room_name(hidden), "");
        assert_eq!(room_name_or_standin(hidden), "this chat room");
        assert!(invitation_message(hidden, "l").contains("\"this chat room\""));
    }
    // The cut is on a character, not a byte, and a name of nothing visible gets the stand-in.
    assert_eq!(plain_room_name(&"\u{e9}".repeat(500)).chars().count(), 80);
    assert!(invitation_message(&"x".repeat(500), "l").len() < 700);
    assert!(invitation_message("  ", "l").contains("\"this chat room\""));
    assert!(invitation_message("\u{202E}\u{200B}", "l").contains("\"this chat room\""));
}

#[test]
fn a_generated_nickname_is_cut_to_the_limit_with_a_fixed_fallback() {
    let cfg = |n: usize| Configuration {
        max_nickname_size: n,
        ..Configuration::default()
    };
    assert_eq!(
        fit_nickname("Cipher Daylight", &cfg(50)).as_deref(),
        Some("Cipher Daylight")
    );
    assert_eq!(
        fit_nickname("Cipher Daylight", &cfg(7)).as_deref(),
        Some("Cipher")
    );
    // Never inside a character: a 2-byte character at a 3-byte limit leaves one.
    assert_eq!(
        fit_nickname("\u{e9}\u{e9}", &cfg(3)).as_deref(),
        Some("\u{e9}")
    );
    // Nothing left: "Member" when it fits, else nothing.
    assert_eq!(fit_nickname("\u{e9}x", &cfg(1)), None);
    assert_eq!(
        fit_nickname("       Bea", &cfg(6)).as_deref(),
        Some("Member")
    );
    assert_eq!(fit_nickname("x", &cfg(0)), None);
}

// A pasted room link ------------------------------------------------------------------------

const ROOM_KEY: &str = "4uNUKFzZQCnzo4K2ecZ16cMsYEEfoaRS35z6exEsbvm4";

#[test]
fn a_room_link_is_read_in_every_form_river_shares() {
    for pasted in [
        format!(
            "https://freenet.org/open#raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv/?room={ROOM_KEY}"
        ),
        format!(
            "  http://127.0.0.1:7509/v1/contract/web/raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv/?room={ROOM_KEY}\n"
        ),
        format!("freenet:raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv/?room={ROOM_KEY}"),
        format!("?room={ROOM_KEY}"),
        format!("https://example.org/?x=1&room={ROOM_KEY}#top"),
    ] {
        assert_eq!(
            room_link_target(&pasted).as_deref(),
            Some(ROOM_KEY),
            "{pasted}"
        );
    }
    // A short handle (16 bytes) is a room link too; the browser resolves it.
    let handle = bs58::encode([7u8; 16]).into_string();
    assert_eq!(
        room_link_target(&format!("?room={handle}")).as_deref(),
        Some(handle.as_str())
    );
}

#[test]
fn what_is_not_a_room_link_is_not_read_as_one() {
    for pasted in [
        String::new(),
        ROOM_KEY.to_owned(),
        "?room=".to_owned(),
        "?room=notbase58!!".to_owned(),
        format!("?room={ROOM_KEY}x"),
        format!("?room={ROOM_KEY}/extra"),
        "?room=3mJr7AoUXx2Wqd".to_owned(),
        // An invitation link is an invitation, whatever else it carries.
        format!("https://example.org/?invitation=3mJr7AoUXx2Wqd&room={ROOM_KEY}"),
        format!("?room={ROOM_KEY}{}", " ".repeat(2000)) + "x",
    ] {
        assert_eq!(room_link_target(&pasted), None, "{pasted:?}");
    }
}

/// An invitation minted before the room's latest rotation carries only v0. The join still
/// publishes the record (it holds the key the owner seals the current secret to), but it carries
/// the shared placeholder under v0, never the chosen nickname.
#[test]
fn joining_with_only_an_older_secret_seals_the_shared_placeholder_not_the_nickname() {
    let f = Fixture::new();
    let mut state = f.private_state();
    let room = LiveRoom::new(f.stored(state.clone()));
    let (inv, _) = invitation(&room, WEB_APP).unwrap();
    // The room rotated to v1 after the invitation was made.
    let record = river_core::room_state::secret::SecretVersionRecordV1 {
        version: 1,
        cipher_spec: river_core::room_state::privacy::RoomCipherSpec::Aes256Gcm,
        created_at: (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(2)).into(),
    };
    state
        .secrets
        .versions
        .push(river_core::room_state::secret::AuthorizedSecretVersionRecord::new(record, &f.owner));
    state.secrets.current_version = 1;
    assert_eq!(
        inv.room_secrets.len(),
        1,
        "premise: the invitation holds v0 only"
    );
    let plan = join(
        &inv,
        "Bea",
        &state,
        contract_key(&f.owner.verifying_key()),
        now(),
    )
    .unwrap();
    let info = &plan
        .delta
        .as_ref()
        .unwrap()
        .member_info
        .as_ref()
        .expect("a record goes out")[0];
    assert_eq!(
        info.member_info.preferred_nickname.secret_version(),
        Some(0),
        "sealed under the older version"
    );
    let opened = river_core::ecies::unseal_bytes_with_secrets(
        &info.member_info.preferred_nickname,
        &std::collections::HashMap::from([(0, SECRET)]),
    )
    .unwrap();
    assert_eq!(
        opened,
        river_core::room_state::member_info::PLACEHOLDER_NICKNAME.as_bytes(),
        "the one placeholder every client seals, so any client can replace it"
    );
    assert_ne!(opened, b"Bea");
    assert_eq!(
        info.member_info.kem_public_key,
        river_core::pq_kem::published_kem_public_key(&inv.invitee_signing_key)
    );
    // The chosen name is kept locally for the later re-seal.
    assert_eq!(plan.room.self_nickname.as_deref(), Some("Bea"));
}

/// An invitation holding versions 0, 1 and 2 of a room already at 3: the placeholder is sealed
/// under 2, the newest held, never an older one. Twin of the web UI's
/// `newest_held_secret_and_the_heal_use_the_newest_of_several_older_versions`.
#[test]
fn joining_with_several_older_secrets_seals_the_placeholder_under_the_newest() {
    let f = Fixture::new();
    let mut state = f.private_state();
    let room = LiveRoom::new(f.stored(state.clone()));
    let (mut inv, _) = invitation(&room, WEB_APP).unwrap();
    let (s0, s1, s2) = (SECRET, [0x21u8; 32], [0x22u8; 32]);
    inv.room_secrets = vec![(0, s0), (1, s1), (2, s2)];
    state.secrets.current_version = 3;
    let plan = join(
        &inv,
        "Bea",
        &state,
        contract_key(&f.owner.verifying_key()),
        now(),
    )
    .unwrap();
    let info = &plan
        .delta
        .as_ref()
        .unwrap()
        .member_info
        .as_ref()
        .expect("a record goes out")[0];
    assert_eq!(
        info.member_info.preferred_nickname.secret_version(),
        Some(2),
        "sealed under the newest held version, not 0 or 1"
    );
    let opened = river_core::ecies::unseal_bytes_with_secrets(
        &info.member_info.preferred_nickname,
        &std::collections::HashMap::from([(2, s2)]),
    )
    .unwrap();
    assert_eq!(
        opened,
        river_core::room_state::member_info::PLACEHOLDER_NICKNAME.as_bytes()
    );
}

#[test]
fn invitation_link_routes_contract_urls_through_freenet_org_open() {
    let id = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    let local = format!("http://127.0.0.1:7509/v1/contract/web/{id}/");
    let open = super::format_invitation_link(&local, "abc123");
    assert_eq!(
        open,
        format!("https://freenet.org/open#{id}/?invitation=abc123")
    );
    assert!(crate::chat::share_link::parse_share_link(&open).is_some());

    let v2 = format!("https://try.freenet.org/v2/contract/web/{id}");
    assert_eq!(
        super::format_invitation_link(&v2, "abc123"),
        format!("https://freenet.org/open#{id}/?invitation=abc123")
    );

    // Non-contract, placeholder, and all-'1's ids (rejected by share_link) fall back.
    assert_eq!(
        super::format_invitation_link("http://x/", "abc123"),
        "http://x/?invitation=abc123"
    );
    let all_ones = format!("http://127.0.0.1:7509/v1/contract/web/{}/", "1".repeat(32));
    assert_eq!(
        super::format_invitation_link(&all_ones, "abc123"),
        format!("{all_ones}?invitation=abc123")
    );

    // Exact 2000-byte rest boundary: `/?invitation=` is 13 bytes -> 1987 fits, 1988 falls back.
    let fits = "a".repeat(1987);
    assert_eq!(
        super::format_invitation_link(&local, &fits),
        format!("https://freenet.org/open#{id}/?invitation={fits}")
    );
    let too_long = "a".repeat(1988);
    assert_eq!(
        super::format_invitation_link(&local, &too_long),
        format!("{local}?invitation={too_long}")
    );
}

/// "Anyone can join" at creation puts the web UI's default policy in the room's first signed
/// configuration (and raises the ban list to what an open room needs); a private room is never
/// opened, whatever is asked.
#[test]
fn a_new_room_anyone_can_join_has_the_web_uis_default_policy() {
    use crate::rooms::open_admission::{
        DEFAULT_DIFFICULTY_BITS, DEFAULT_MAX_PROVISIONAL, DEFAULT_MAX_PROVISIONAL_BANS,
        MIN_USER_BANS_WHEN_OPEN,
    };
    let owner = SigningKey::from_bytes(&[46; 32]);
    let plan = new_room_with(owner.clone(), "Open club", "Ada", false, true).unwrap();
    let state = &plan.room.room_state;
    let config = &state.configuration.configuration;
    let policy = config.public_admission.as_ref().expect("an open room");
    assert_eq!(policy.max_provisional, DEFAULT_MAX_PROVISIONAL);
    assert_eq!(policy.max_provisional_bans, DEFAULT_MAX_PROVISIONAL_BANS);
    assert_eq!(
        policy.max_provisional_messages,
        crate::rooms::open_admission::default_max_provisional_messages(config.max_recent_messages)
    );
    assert!(!policy.listed);
    assert_eq!(
        policy.pow.as_ref().map(|p| p.difficulty_bits),
        Some(DEFAULT_DIFFICULTY_BITS)
    );
    assert!(config.max_user_bans >= MIN_USER_BANS_WHEN_OPEN);
    // Signed by the owner and accepted by the room's own checks.
    let params = river_core::room_state::ChatRoomParametersV1 {
        owner: owner.verifying_key(),
    };
    state.verify(state, &params).unwrap();
    // What was PUT is the same room.
    let put: river_core::room_state::ChatRoomStateV1 =
        ciborium::de::from_reader(&plan.state[..]).unwrap();
    assert_eq!(
        put.configuration.configuration.public_admission,
        config.public_admission
    );

    // The whole first configuration is the web UI's: the room as it would be created closed,
    // with `with_admission` applied (the epoch is random, so it is taken from what was made).
    let as_closed = new_room_with(owner.clone(), "Open club", "Ada", false, false).unwrap();
    let mut expected = crate::rooms::open_admission::with_admission(
        as_closed
            .room
            .room_state
            .configuration
            .configuration
            .clone(),
        true,
    );
    if let (Some(want), Some(got)) = (
        expected
            .public_admission
            .as_mut()
            .and_then(|p| p.pow.as_mut()),
        policy.pow.as_ref(),
    ) {
        want.epoch = got.epoch;
    }
    assert_eq!(*config, expected);

    // Not asked: no policy, as before.
    let closed = new_room(SigningKey::from_bytes(&[47; 32]), "Club", "Ada", false).unwrap();
    assert!(
        closed
            .room
            .room_state
            .configuration
            .configuration
            .public_admission
            .is_none()
    );
    // A private room is never opened.
    let private =
        new_room_with(SigningKey::from_bytes(&[48; 32]), "Club", "Ada", true, true).unwrap();
    assert!(
        private
            .room
            .room_state
            .configuration
            .configuration
            .public_admission
            .is_none()
    );
}

/// The web UI's join from a room's link, in the shape its `build_room_data` stores.
#[test]
fn a_room_link_joins_an_open_room_as_the_web_ui_does() {
    use river_core::room_state::privacy::SealedBytes;
    let owner = SigningKey::from_bytes(&[48; 32]);
    let open = new_room_with(owner.clone(), "Open club", "Ada", false, true).unwrap();
    let state = &open.room.room_state;
    let me = SigningKey::from_bytes(&[49; 32]);
    let owner_vk = owner.verifying_key();
    let plan = link_join(
        owner_vk,
        me.clone(),
        "  Bo ",
        state,
        contract_key(&owner_vk),
        SystemTime::now(),
    )
    .unwrap();
    assert!(plan.delta.is_none());
    let r = &plan.room;
    assert_eq!(
        r.self_sk.as_ref().map(|k| k.to_bytes()),
        Some(me.to_bytes())
    );
    assert_eq!(r.self_vk, Some(me.verifying_key()));
    assert!(r.self_authorized_member.is_none());
    assert!(r.invite_chain.is_empty());
    assert_eq!(r.self_nickname.as_deref(), Some("Bo"));
    assert_eq!(r.room_state, *state);
    let info = r.self_member_info.as_ref().unwrap();
    assert_eq!(
        info.member_info.member_id,
        MemberId::from(&me.verifying_key())
    );
    assert_eq!(info.member_info.version, 1, "the web UI's first version");
    assert_eq!(
        info.member_info.preferred_nickname,
        SealedBytes::public(b"Bo".to_vec())
    );
    assert_eq!(
        info.member_info.kem_public_key,
        river_core::pq_kem::published_kem_public_key(&me)
    );
    assert!(info.member_info.kem_public_key.is_some());
    info.verify_signature_with_key(&me.verifying_key()).unwrap();
}

/// What the web UI does not offer to join is refused here, in its words.
#[test]
fn a_room_link_is_refused_where_the_web_ui_offers_no_join() {
    let owner = SigningKey::from_bytes(&[48; 32]);
    let owner_vk = owner.verifying_key();
    let me = SigningKey::from_bytes(&[49; 32]);
    let join = |state: &river_core::room_state::ChatRoomStateV1, nick: &str| {
        link_join(
            owner_vk,
            me.clone(),
            nick,
            state,
            contract_key(&owner_vk),
            SystemTime::now(),
        )
    };
    let not_open = crate::rooms::create::LINK_NOT_OPEN;
    let closed = new_room_with(owner.clone(), "Club", "Ada", false, false).unwrap();
    assert_eq!(
        join(&closed.room.room_state, "Bo").err().unwrap().why,
        not_open
    );
    let private = new_room_with(owner.clone(), "Club", "Ada", true, false).unwrap();
    assert_eq!(
        join(&private.room.room_state, "Bo").err().unwrap().why,
        not_open
    );
    let open = new_room_with(owner.clone(), "Club", "Ada", false, true).unwrap();
    let long = "x".repeat(
        open.room
            .room_state
            .configuration
            .configuration
            .max_nickname_size
            + 1,
    );
    assert!(
        join(&open.room.room_state, &long)
            .err()
            .unwrap()
            .why
            .contains("shorter nickname")
    );
    assert!(join(&open.room.room_state, "  ").is_err());
    // A key the room banned (a link join's key is new, so only by chance): the web UI's words.
    let mut banned = open.room.room_state.clone();
    let owner_id = MemberId::from(&owner_vk);
    banned
        .bans
        .0
        .push(river_core::room_state::ban::AuthorizedUserBan::new(
            river_core::room_state::ban::UserBan {
                owner_member_id: owner_id,
                banned_at: SystemTime::now().into(),
                banned_user: MemberId::from(&me.verifying_key()),
            },
            owner_id,
            &owner,
        ));
    let refused = join(&banned, "Bo").err().unwrap();
    assert_eq!(refused.why, crate::rooms::readmit::Refusal::Banned.text());
    assert!(!refused.retry, "trying again does not help");
    // Not tested here: a full room (river-core finds it full only for an entry, so the first
    // message's send says it, `readmit::decide`) and another key holding this one's id (a
    // member-id collision).
    assert!(join(&open.room.room_state, "Bo").is_ok());
    // Another room's state is not this one.
    let other = new_room_with(SigningKey::from_bytes(&[50; 32]), "C", "A", false, true).unwrap();
    assert!(join(&other.room.room_state, "Bo").is_err());
    // The owner's own key is not a newcomer.
    let mine = link_join(
        owner_vk,
        owner.clone(),
        "Bo",
        &open.room.room_state,
        contract_key(&owner_vk),
        SystemTime::now(),
    );
    assert!(mine.is_err());
}

/// The refusal for a room whose link joins nothing keeps its words.
#[test]
fn the_link_refusal_wording_is_pinned() {
    assert_eq!(
        crate::rooms::create::LINK_NOT_OPEN,
        "Only invited people can write here. Ask a member for an invitation."
    );
}

/// A new room can opt into Discover (`listed = true`) only when public and open to anyone;
/// closing or private rooms always keep `listed = false`.
#[test]
fn a_new_open_room_can_be_listed_in_discover_only_when_public_and_open() {
    let owner = SigningKey::from_bytes(&[51; 32]);
    let listed =
        new_room_with_options(owner.clone(), "Listed Club", "Ada", false, true, true).unwrap();
    let policy = listed
        .room
        .room_state
        .configuration
        .configuration
        .public_admission
        .as_ref()
        .expect("open room");
    assert!(policy.listed);

    let closed =
        new_room_with_options(owner.clone(), "Closed Club", "Ada", false, false, true).unwrap();
    assert!(
        closed
            .room
            .room_state
            .configuration
            .configuration
            .public_admission
            .is_none()
    );

    let private = new_room_with_options(owner, "Private Club", "Ada", true, true, true).unwrap();
    assert!(
        private
            .room
            .room_state
            .configuration
            .configuration
            .public_admission
            .is_none()
    );
}

/// A name another current member uses is refused before anything is signed, however it is
/// written; not once its holder left, and not for someone the room already has.
#[test]
fn joining_under_a_name_in_use_is_refused() {
    let owner = SigningKey::from_bytes(&[60; 32]);
    let (mut state, inv) = public_room_and_invitation(&owner);
    let key = contract_key(&inv.room);
    let me = MemberId::from(&owner.verifying_key());
    let info = MemberInfo::new_public(me, 9, "scottd".into());
    state.member_info.member_info = vec![AuthorizedMemberInfo::new_with_member_key(info, &owner)];
    for taken in ["scottd", "ScottD", "Scott D", "scott_d"] {
        let refusal = join(&inv, taken, &state, key, now()).err().expect(taken);
        assert!(refusal.name_taken && refusal.retry, "{taken}");
    }
    assert!(join(&inv, "Scott E", &state, key, now()).is_ok());

    let mut joined = state.clone();
    joined.members.members.push(inv.invitee.clone());
    assert!(join(&inv, "scottd", &joined, key, now()).is_ok());

    state.member_info.member_info.clear();
    assert!(join(&inv, "scottd", &state, key, now()).is_ok());
}

/// The same for a room link.
#[test]
fn joining_by_link_under_a_name_in_use_is_refused() {
    let owner = SigningKey::from_bytes(&[62; 32]);
    let plan = new_room_with_options(owner.clone(), "Open", "scottd", false, true, false).unwrap();
    let state = &plan.room.room_state;
    let vk = owner.verifying_key();
    let join = |name: &str| {
        let sk = SigningKey::from_bytes(&[63; 32]);
        link_join(vk, sk, name, state, contract_key(&vk), now())
    };
    assert!(join("Scott D").is_err_and(|r| r.name_taken));
    assert!(join("Scott E").is_ok());
}

/// A nickname made for the user gets a number when it is taken, within the room's limit.
#[test]
fn a_generated_nickname_in_use_gets_a_number() {
    let cfg = |max_nickname_size| Configuration {
        max_nickname_size,
        ..Default::default()
    };
    let free = |limit, taken: &[&str]| {
        free_nickname("Cipher Daylight", &cfg(limit), &|n| taken.contains(&n)).unwrap()
    };
    assert_eq!(free(50, &[]), "Cipher Daylight");
    assert_eq!(free(50, &["Cipher Daylight"]), "Cipher Daylight 2");
    assert_eq!(
        free(50, &["Cipher Daylight", "Cipher Daylight 2"]),
        "Cipher Daylight 3"
    );
    assert_eq!(free(15, &["Cipher Daylight"]), "Cipher Daylig 2");
}
