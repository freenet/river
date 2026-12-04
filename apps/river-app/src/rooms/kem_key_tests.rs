//! Publishing the user's post-quantum key for a record that predates it
//! ([`Rooms::kem_key_tick`], [`Outbox::upgrade_kem_key`]): a member with no published key is
//! sent no new room secrets and no direct messages, so a desktop user who upgrades must have
//! the key put in their record without changing anything themselves.

use std::sync::mpsc;
use std::time::{Instant, SystemTime};

use river_core::room_state::ChatRoomStateV1Delta;
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};

use super::*;
use crate::rooms::outbox::Action;
use crate::rooms::room_tests::Fixture;

fn minutes(t: SystemTime) -> u32 {
    (t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() / 60) as u32
}

/// The user's record as a build before the key existed signed it: nickname "Mia", no key.
fn keyless(f: &Fixture) -> AuthorizedMemberInfo {
    AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: 3,
            preferred_nickname: f.seal("Mia"),
            deputies: Vec::new(),
            kem_public_key: None,
        },
        &f.me,
    )
}

/// A session holding Fixture's private room, the user's record in it signed without the key
/// when `without_key`, and read from the network when `seen`.
fn rooms(without_key: bool, seen: bool) -> Rooms {
    let f = Fixture::new();
    let mut state = f.private_state();
    if without_key {
        let me = f.me_id();
        state
            .member_info
            .member_info
            .retain(|i| i.member_info.member_id != me);
        state.member_info.member_info.push(keyless(&f));
    }
    let mut rooms = Rooms::default();
    let room = LiveRoom::new(f.stored(state));
    if seen {
        rooms.network_seen.insert(room.stored.owner_vk);
    }
    rooms.list.push(room);
    rooms.loaded = true;
    rooms.complete = true;
    rooms
}

fn canonical(rooms: &Rooms) -> AuthorizedMemberInfo {
    rooms.list[0]
        .stored
        .room_state
        .member_info
        .canonical(Fixture::new().me_id())
        .unwrap()
        .clone()
}

fn owner(rooms: &Rooms) -> VerifyingKey {
    rooms.list[0].stored.owner_vk
}

fn next(rooms: &mut Rooms) -> Option<ChatRoomStateV1Delta> {
    let mut changed = false;
    rooms
        .outbox
        .next_update(&rooms.list[0], Instant::now(), &mut changed)
}

fn answer(rooms: &mut Rooms, result: Result<(), String>) {
    let id = rooms.list[0].contract_id();
    rooms.update_answered(&id, result);
}

/// Nothing about it shows: no notice, no pending nickname.
fn assert_hidden(rooms: &Rooms) {
    let view = rooms.outbox.view(&rooms.list[0], &minutes);
    assert!(view.notices.is_empty(), "{:?}", view.notices.len());
    assert!(view.own_nickname.is_none());
}

#[test]
fn a_record_without_the_key_is_upgraded_once_hidden_and_then_needs_nothing() {
    let f = Fixture::new();
    let mut rooms = rooms(true, true);
    let vk = owner(&rooms);
    // The record the room holds (sealing uses a fresh nonce, so this one, not another seal).
    let old = canonical(&rooms).member_info;
    assert_eq!(old.kem_public_key, None);
    let now = Instant::now();
    rooms.kem_key_tick(now);
    assert!(rooms.outbox.kem_upgrade_held(&vk));
    assert_hidden(&rooms);
    // Looked at again while it waits: still the one.
    rooms.kem_looked.clear();
    rooms.kem_key_tick(now);

    let delta = next(&mut rooms).expect("the upgrade goes out");
    // A member_info-only update carrying exactly one record: the room's, one version up, with
    // the key, the nickname and deputies as they were.
    assert!(delta.recent_messages.is_none());
    assert!(delta.members.is_none());
    let records = delta.member_info.clone().unwrap();
    assert_eq!(records.len(), 1);
    let sent = &records[0].member_info;
    assert_eq!(sent.member_id, f.me_id());
    assert_eq!(sent.version, old.version + 1);
    assert_eq!(
        sent.kem_public_key,
        river_core::pq_kem::published_kem_public_key(&f.me)
    );
    assert_eq!(sent.preferred_nickname, old.preferred_nickname);
    assert_eq!(sent.deputies, old.deputies);
    records[0]
        .verify_signature_with_key(&f.me.verifying_key())
        .expect("signed by the member");
    // Nothing else is queued beside it.
    assert!(next(&mut rooms).is_none());
    assert_hidden(&rooms);

    answer(&mut rooms, Ok(()));
    assert!(rooms.outbox.is_empty());
    assert_eq!(canonical(&rooms), records[0]);
    // A rejoin now carries the key.
    assert_eq!(
        rooms.list[0].stored.self_member_info.as_ref(),
        Some(&records[0])
    );
    // No loop: the room's record needs nothing now, and the tick queues nothing.
    assert!(
        rooms.list[0]
            .stored
            .room_state
            .member_info
            .kem_key_upgrade(&f.me)
            .is_none()
    );
    rooms.kem_looked.clear();
    rooms.kem_key_tick(now);
    assert!(rooms.outbox.is_empty());
}

#[test]
fn a_record_that_carries_the_key_is_not_upgraded() {
    let mut rooms = rooms(false, true);
    rooms.kem_key_tick(Instant::now());
    assert!(rooms.outbox.is_empty());
}

#[test]
fn no_upgrade_before_the_room_is_read_from_the_network() {
    let mut rooms = rooms(true, false);
    let now = Instant::now();
    rooms.kem_key_tick(now);
    assert!(rooms.outbox.is_empty());
    let vk = owner(&rooms);
    rooms.network_seen.insert(vk);
    rooms.kem_key_tick(now);
    assert!(rooms.outbox.kem_upgrade_held(&vk));
}

#[test]
fn no_upgrade_while_a_nickname_edit_is_pending_and_that_edit_carries_the_key() {
    let f = Fixture::new();
    let mut rooms = rooms(true, true);
    let vk = owner(&rooms);
    let (tx, rx) = mpsc::channel();
    tx.send(Command {
        room: rooms.list[0].key(),
        action: Action::SetNickname {
            nickname: "Mira".into(),
        },
    })
    .unwrap();
    rooms.take_commands(&rx);
    assert!(rooms.outbox.record_edit_pending(&vk));
    let now = Instant::now();
    rooms.kem_key_tick(now);
    assert!(!rooms.outbox.kem_upgrade_held(&vk));

    // Out, and still no upgrade beside it.
    let delta = next(&mut rooms).unwrap();
    rooms.kem_key_tick(now);
    assert!(!rooms.outbox.kem_upgrade_held(&vk));
    let records = delta.member_info.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].member_info.kem_public_key,
        river_core::pq_kem::published_kem_public_key(&f.me)
    );
    answer(&mut rooms, Ok(()));
    rooms.kem_looked.clear();
    rooms.kem_key_tick(now);
    assert!(rooms.outbox.is_empty(), "the edit published the key");
}

#[test]
fn a_nickname_edit_replaces_an_upgrade_still_waiting() {
    let mut rooms = rooms(true, true);
    let vk = owner(&rooms);
    rooms.kem_key_tick(Instant::now());
    assert!(rooms.outbox.kem_upgrade_held(&vk));
    let room = rooms.list[0].clone();
    rooms.outbox.command(
        &room,
        Action::SetNickname {
            nickname: "Mira".into(),
        },
    );
    assert!(!rooms.outbox.kem_upgrade_held(&vk));
    assert!(rooms.outbox.record_edit_pending(&vk));
}

#[test]
fn a_refused_upgrade_is_dropped_quietly_and_not_signed_again_until_the_wait_is_over() {
    let mut rooms = rooms(true, true);
    let vk = owner(&rooms);
    let now = Instant::now();
    rooms.kem_key_tick(now);
    assert!(next(&mut rooms).is_some());
    answer(&mut rooms, Err("no".into()));
    assert_hidden(&rooms);
    // The next tick drops it, and does not sign another for the same record.
    rooms.kem_key_tick(now);
    assert!(rooms.outbox.is_empty());
    rooms.kem_key_tick(now + KEM_RETRY / 2);
    assert!(rooms.outbox.is_empty());
    // After the wait it is tried again.
    rooms.kem_key_tick(now + KEM_RETRY);
    assert!(rooms.outbox.kem_upgrade_held(&vk));
}

#[test]
fn an_upgrade_the_room_no_longer_needs_is_dropped_before_it_goes_out() {
    let f = Fixture::new();
    let mut rooms = rooms(true, true);
    let now = Instant::now();
    rooms.kem_key_tick(now);
    // Another device published the key meanwhile.
    let theirs = rooms.list[0]
        .stored
        .room_state
        .member_info
        .kem_key_upgrade(&f.me)
        .unwrap();
    rooms.list[0]
        .apply_delta(ChatRoomStateV1Delta {
            member_info: Some(vec![theirs]),
            ..Default::default()
        })
        .unwrap();
    assert!(next(&mut rooms).is_none());
    rooms.kem_key_tick(now);
    assert!(rooms.outbox.is_empty());
    assert_hidden(&rooms);
}

#[test]
fn no_upgrade_once_river_has_moved_on() {
    let mut rooms = rooms(true, true);
    rooms.update_required = true;
    rooms.kem_key_tick(Instant::now());
    assert!(rooms.outbox.is_empty());
}

/// The room moved to secret version 1, which the user does not hold yet (only v0).
fn rotated_past_the_user(state: &mut ChatRoomStateV1, f: &Fixture) {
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
}

#[test]
fn the_key_is_published_in_a_private_room_whose_current_secret_the_user_does_not_hold() {
    let f = Fixture::new();
    let mut state = f.private_state();
    let me = f.me_id();
    state
        .member_info
        .member_info
        .retain(|i| i.member_info.member_id != me);
    state.member_info.member_info.push(keyless(&f));
    rotated_past_the_user(&mut state, &f);
    let mut rooms = Rooms::default();
    let room = LiveRoom::new(f.stored(state));
    assert!(room.current_secret().is_none(), "premise: v1 is not held");
    assert!(
        crate::rooms::outbox::can_post(&room).is_err(),
        "premise: posting is blocked"
    );
    assert!(crate::rooms::outbox::can_fix_own_record(&room).is_ok());
    let vk = room.stored.owner_vk;
    rooms.network_seen.insert(vk);
    rooms.list.push(room);
    rooms.loaded = true;
    rooms.complete = true;

    rooms.kem_key_tick(Instant::now());
    assert!(
        rooms.outbox.kem_upgrade_held(&vk),
        "queued despite no secret"
    );
    let delta = next(&mut rooms).expect("and it goes out: the key brings the secret");
    let records = delta.member_info.unwrap();
    assert_eq!(
        records[0].member_info.kem_public_key,
        river_core::pq_kem::published_kem_public_key(&f.me)
    );
}

/// The user's record as a join under an older secret left it: the shared placeholder sealed at v0,
/// with the key.
fn placeholder_record(f: &Fixture) -> AuthorizedMemberInfo {
    let placeholder = river_core::room_state::member_info::PLACEHOLDER_NICKNAME;
    AuthorizedMemberInfo::new_with_member_key(
        MemberInfo {
            member_id: f.me_id(),
            version: 0,
            preferred_nickname: river_core::ecies::seal_bytes(
                placeholder.as_bytes(),
                &crate::rooms::room_tests::SECRET,
                0,
            ),
            deputies: Vec::new(),
            kem_public_key: river_core::pq_kem::published_kem_public_key(&f.me),
        },
        &f.me,
    )
}

fn placeholder_room(f: &Fixture, v1: Option<[u8; 32]>) -> LiveRoom {
    let mut state = f.private_state();
    let me = f.me_id();
    state
        .member_info
        .member_info
        .retain(|i| i.member_info.member_id != me);
    state.member_info.member_info.push(placeholder_record(f));
    rotated_past_the_user(&mut state, f);
    let mut stored = f.stored(state);
    if let Some(s) = v1 {
        stored.invitation_secrets.insert(1, s);
    }
    LiveRoom::new(stored)
}

#[test]
fn own_record_fix_replaces_the_placeholder_once_the_current_secret_is_held() {
    let f = Fixture::new();
    let v1 = [0x31u8; 32];
    let fix = crate::rooms::outbox::own_record_fix;

    // The current secret is not held: nothing to do.
    assert!(fix(&placeholder_room(&f, None)).is_none());

    // Held: the chosen nickname, one version up, sealed at v1, key kept.
    let room = placeholder_room(&f, Some(v1));
    let out = fix(&room).expect("the chosen name replaces the placeholder");
    assert_eq!(out.member_info.version, 1);
    assert_eq!(
        out.member_info.kem_public_key,
        river_core::pq_kem::published_kem_public_key(&f.me)
    );
    assert_eq!(out.member_info.preferred_nickname.secret_version(), Some(1));
    assert_eq!(
        river_core::ecies::unseal_bytes_with_secrets(
            &out.member_info.preferred_nickname,
            room.held_secrets()
        )
        .unwrap(),
        b"Mia"
    );

    // No chosen nickname stored: nothing to put in.
    let mut no_name = placeholder_room(&f, Some(v1));
    no_name.stored.self_nickname = None;
    assert!(fix(&no_name).is_none());

    // The result is final: applying it leaves nothing to fix (no loop).
    let mut done = placeholder_room(&f, Some(v1));
    done.apply_delta(ChatRoomStateV1Delta {
        member_info: Some(vec![out]),
        ..Default::default()
    })
    .unwrap();
    assert!(fix(&done).is_none());
}

#[test]
fn the_tick_looks_again_when_the_current_secret_arrives() {
    let f = Fixture::new();
    let mut rooms = Rooms::default();
    let room = placeholder_room(&f, None);
    let vk = room.stored.owner_vk;
    rooms.network_seen.insert(vk);
    rooms.list.push(room);
    rooms.loaded = true;
    rooms.complete = true;
    let now = Instant::now();

    rooms.kem_key_tick(now);
    assert!(!rooms.outbox.kem_upgrade_held(&vk), "nothing to fix yet");

    // v1 arrives, with the record unchanged and well inside the retry wait.
    rooms.list[0] = placeholder_room(&f, Some([0x31u8; 32]));
    rooms.kem_key_tick(now);
    assert!(rooms.outbox.kem_upgrade_held(&vk));
    let delta = next(&mut rooms).expect("the re-seal goes out");
    let records = delta.member_info.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].member_info.version, 1);
}

/// A room the user owns, as read from the network: `Fixture`'s private room with the owner's
/// record removed, or the same room made public.
fn owner_room(f: &Fixture, private: bool, keep_record: bool, secret_held: bool) -> LiveRoom {
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::privacy::PrivacyMode;
    let mut state = f.private_state();
    if !private {
        state.configuration = AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: f.owner_id(),
                privacy_mode: PrivacyMode::Public,
                ..Configuration::default()
            },
            &f.owner,
        );
    }
    if !keep_record {
        let owner = f.owner_id();
        state
            .member_info
            .member_info
            .retain(|i| i.member_info.member_id != owner);
    }
    let mut stored = f.stored(state);
    stored.self_sk = Some(f.owner.clone());
    stored.self_nickname = Some("Olive".into());
    if private && secret_held {
        stored
            .invitation_secrets
            .insert(0, crate::rooms::room_tests::SECRET);
    }
    LiveRoom::new(stored)
}

#[test]
fn own_record_fix_gives_an_owner_with_no_record_a_first_keyed_record() {
    let f = Fixture::new();
    let fix = crate::rooms::outbox::own_record_fix;
    let room = owner_room(&f, false, false, false);
    let out = fix(&room).expect("the owner's first record");
    assert_eq!(out.member_info.member_id, f.owner_id());
    assert_eq!(out.member_info.version, 0);
    assert_eq!(
        out.member_info.kem_public_key,
        river_core::pq_kem::published_kem_public_key(&f.owner)
    );
    assert!(out.member_info.kem_public_key.is_some());
    assert_eq!(
        out.member_info.preferred_nickname.to_string_lossy(),
        "Olive"
    );
    out.verify_signature_with_key(&f.owner.verifying_key())
        .expect("signed by the owner");

    // Applied: the owner's record carries its key, so there is nothing to fix.
    let mut done = owner_room(&f, false, false, false);
    done.apply_delta(ChatRoomStateV1Delta {
        member_info: Some(vec![out]),
        ..Default::default()
    })
    .unwrap();
    assert!(fix(&done).is_none());
    // A room whose record for the owner already carries the key: also nothing.
    assert!(fix(&owner_room(&f, false, true, false)).is_none());
}

#[test]
fn own_record_fix_seals_an_owners_first_record_under_the_current_secret_only() {
    let f = Fixture::new();
    let fix = crate::rooms::outbox::own_record_fix;
    // Private room, current secret not held: no plaintext name, nothing published.
    assert!(fix(&owner_room(&f, true, false, false)).is_none());
    // Held: sealed under it, with the key.
    let room = owner_room(&f, true, false, true);
    let out = fix(&room).expect("sealed under the current secret");
    assert_eq!(out.member_info.preferred_nickname.secret_version(), Some(0));
    assert_eq!(
        river_core::ecies::unseal_bytes_with_secrets(
            &out.member_info.preferred_nickname,
            room.held_secrets()
        )
        .unwrap(),
        b"Olive"
    );
    assert!(out.member_info.kem_public_key.is_some());
}

#[test]
fn own_record_fix_does_not_reseal_an_over_limit_nickname() {
    let f = Fixture::new();
    let fix = crate::rooms::outbox::own_record_fix;
    let v1 = [0x31u8; 32];
    let mut room = placeholder_room(&f, Some(v1));
    assert!(
        fix(&room).is_some(),
        "control: \"Mia\" replaces the placeholder"
    );
    let limit = room
        .stored
        .room_state
        .configuration
        .configuration
        .max_nickname_size;
    room.stored.self_nickname = Some("a".repeat(limit + 1));
    assert!(fix(&room).is_none(), "an over-limit name is never signed");
}

/// An owner with no record and a stored nickname over the room's `max_nickname_size` gets a first
/// record carrying the shared placeholder: not the long name and not a generated one.
#[test]
fn own_record_fix_gives_an_owner_with_an_over_limit_name_the_placeholder() {
    let f = Fixture::new();
    let fix = crate::rooms::outbox::own_record_fix;
    let mut room = owner_room(&f, false, false, false);
    let limit = room
        .stored
        .room_state
        .configuration
        .configuration
        .max_nickname_size;
    room.stored.self_nickname = Some("a".repeat(limit + 1));
    let out = fix(&room).expect("the owner's first record");
    assert_eq!(
        out.member_info.preferred_nickname.to_string_lossy(),
        river_core::room_state::member_info::PLACEHOLDER_NICKNAME
    );
    assert!(out.member_info.kem_public_key.is_some());
    // Control: a name at the limit is used as chosen.
    room.stored.self_nickname = Some("a".repeat(limit));
    let out = fix(&room).expect("the owner's first record");
    assert_eq!(
        out.member_info.preferred_nickname.to_string_lossy(),
        "a".repeat(limit)
    );
}

/// The tick reaches an owner whose room holds no record of them (it used to skip every room
/// without one, leaving the owner unable to seal any secret version): a first record carrying
/// the owner's key is queued as a hidden key publication.
#[test]
fn the_tick_publishes_a_first_record_for_an_owner_the_room_holds_none_for() {
    let f = Fixture::new();
    let mut rooms = Rooms::default();
    let room = owner_room(&f, false, false, false);
    let vk = room.stored.owner_vk;
    rooms.network_seen.insert(vk);
    rooms.list.push(room);
    rooms.loaded = true;
    rooms.complete = true;
    assert!(
        rooms.list[0]
            .stored
            .room_state
            .member_info
            .canonical(f.owner_id())
            .is_none(),
        "premise: no record of the owner"
    );

    rooms.kem_key_tick(Instant::now());
    assert!(
        rooms.outbox.kem_upgrade_held(&vk),
        "a key publication is queued"
    );
    let delta = next(&mut rooms).expect("the first record goes out");
    let records = delta.member_info.expect("a member_info record");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].member_info.member_id, f.owner_id());
    assert_eq!(
        records[0].member_info.kem_public_key,
        river_core::pq_kem::published_kem_public_key(&f.owner)
    );
    assert!(records[0].member_info.kem_public_key.is_some());
}
