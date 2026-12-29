use super::*;
use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_scaffold::util::FastHash;
use freenet_stdlib::prelude::{ContractCode, ContractKey, Parameters};
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};
use std::time::{Duration, UNIX_EPOCH};

const NOW: i64 = 1_000_000_000;

fn sk(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn id_of(key: &SigningKey) -> MemberId {
    (&key.verifying_key()).into()
}

const ME: u8 = 1;
const OWNER: u8 = 2;

fn message(author: &SigningKey, secs: u64, content: RoomMessageBody) -> AuthorizedMessageV1 {
    AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: id_of(&sk(OWNER)),
            author: id_of(author),
            content,
            time: (UNIX_EPOCH + Duration::from_secs(secs)).into(),
        },
        author,
    )
}

fn says(author: u8, secs: u64, text: &str) -> AuthorizedMessageV1 {
    message(&sk(author), secs, RoomMessageBody::public(text.to_string()))
}

fn mention(secs: u64) -> AuthorizedMessageV1 {
    let token = river_core::mention::encode_mention(id_of(&sk(ME)), "Me");
    says(OWNER, secs, &format!("hey {token}, look at {secs}"))
}

fn reply_to(target: &AuthorizedMessageV1, secs: u64) -> AuthorizedMessageV1 {
    let body = RoomMessageBody::reply(
        "answering".to_string(),
        target.id(),
        "Me".to_string(),
        "quoted".to_string(),
    );
    message(&sk(OWNER), secs, body)
}

fn room(messages: Vec<AuthorizedMessageV1>) -> RoomData {
    let owner_vk = sk(OWNER).verifying_key();
    let mut room_state = ChatRoomStateV1::default();
    room_state.recent_messages.messages = messages;
    // Signed by the owner, so the room does not count as still syncing.
    room_state.configuration = AuthorizedConfigurationV1::new(
        Configuration {
            owner_member_id: id_of(&sk(OWNER)),
            ..Default::default()
        },
        &sk(OWNER),
    );
    let contract_key = ContractKey::from_params_and_code(
        Parameters::from(crate::util::to_cbor_vec(&ChatRoomParametersV1 {
            owner: owner_vk,
        })),
        ContractCode::from(crate::constants::ROOM_CONTRACT_WASM),
    );
    RoomData {
        owner_vk,
        room_state,
        self_sk: Some(sk(ME)),
        self_vk: None,
        contract_key,
        last_read_message_id: None,
        secrets: HashMap::new(),
        current_secret_version: None,
        last_secret_rotation: None,
        key_migrated_to_delegate: false,
        self_authorized_member: None,
        invite_chain: vec![],
        self_member_info: None,
        self_nickname: None,
        previous_contract_key: None,
        rekey_merge: Default::default(),
        own_purges: Default::default(),
        read_ahead: Default::default(),
        invitation_secrets: std::collections::BTreeMap::new(),
    }
}

fn rooms(room: RoomData) -> Rooms {
    Rooms {
        map: HashMap::from([(room.owner_vk, room)]),
        current_room_key: None,
        removed_rooms: HashSet::new(),
        notification_modes: HashMap::new(),
        room_order: Vec::new(),
        migrated_rooms: Vec::new(),
    }
}

fn owner_vk() -> VerifyingKey {
    sk(OWNER).verifying_key()
}

fn the_room(rooms: &mut Rooms) -> &mut RoomData {
    rooms.map.get_mut(&owner_vk()).unwrap()
}

/// One scan applied to `log`.
fn record(scanner: &mut Scanner, rooms: &Rooms, log: &mut MentionsLog) -> bool {
    let delta = scanner.scan(rooms, NOW);
    delta.apply(log, &scanner.facts)
}

fn item(n: i64) -> MentionItem {
    MentionItem {
        room: owner_vk().to_bytes(),
        message: MessageId(FastHash(n)),
        author: id_of(&sk(OWNER)),
        author_name: "Owner".to_string(),
        time_ms: n,
        snippet: format!("item {n}"),
        is_reply: false,
        mark: ReadMark::Unread,
    }
}

#[test]
fn records_mentions_and_replies_to_me_and_nothing_else() {
    let mine = says(ME, 1, "my own message");
    let other = says(OWNER, 2, "not for me");
    let to_other = reply_to(&other, 3);
    let reply = reply_to(&mine, 4);
    let mention = mention(5);
    let ids = [mention.id(), reply.id()];
    let rooms = rooms(room(vec![mine, other, to_other, reply, mention]));
    let mut log = MentionsLog::default();
    assert!(record(&mut Scanner::default(), &rooms, &mut log));

    // Newest first.
    let got: Vec<_> = log.items.iter().map(|i| i.message.clone()).collect();
    assert_eq!(got, ids);
    assert_eq!(log.items[0].snippet, "hey @Me, look at 5");
    assert!(!log.items[0].is_reply);
    assert!(log.items[1].is_reply);
    assert_eq!(log.items[1].snippet, "answering");
    assert!(log.items.iter().all(MentionItem::is_unread));
}

#[test]
fn a_message_behind_the_read_marker_is_recorded_as_read() {
    let (old, marker, new) = (mention(1), says(OWNER, 2, "seen"), mention(3));
    let mut data = room(vec![old.clone(), marker.clone(), new.clone()]);
    data.last_read_message_id = Some(marker.id());
    let mut log = MentionsLog::default();
    record(&mut Scanner::default(), &rooms(data), &mut log);
    let read: Vec<_> = log
        .items
        .iter()
        .map(|i| (i.message.clone(), !i.is_unread()))
        .collect();
    assert_eq!(read, [(new.id(), false), (old.id(), true)]);
}

/// Backlog 1286: a marker on a message dated ahead is last in the room whatever
/// was read, so it does not say the mentions before it were.
#[test]
fn a_read_marker_dated_ahead_reads_no_mention() {
    let now = river_core::SignedTime::now().secs();
    let (old, ahead) = (mention(now - 60), says(OWNER, now + 6 * 3600, "fast clock"));
    let mut data = room(vec![old, ahead.clone()]);
    data.last_read_message_id = Some(ahead.id());
    let mut log = MentionsLog::default();
    record(&mut Scanner::default(), &rooms(data), &mut log);
    assert_eq!(log.items.len(), 1);
    assert!(log.items[0].is_unread());
}

/// The user's complaint: a room read to its newest message, and a mention that
/// has since rolled out of it, are both still in the log.
#[test]
fn an_item_outlives_the_room_being_read_and_the_message_rolling_out() {
    let first = mention(1);
    let mut rooms = rooms(room(vec![first.clone()]));
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);
    assert_eq!(whereabouts(&log.items, &rooms), [Whereabouts::InRoom]);

    let later = says(OWNER, 2, "later");
    the_room(&mut rooms).room_state.recent_messages.messages = vec![later.clone()];
    the_room(&mut rooms).last_read_message_id = Some(later.id());
    record(&mut scanner, &rooms, &mut log);
    assert_eq!(log.items.len(), 1);
    assert_eq!(log.items[0].message, first.id());
    assert!(
        log.items[0].is_unread(),
        "reading the room does not read a mention further up"
    );
    assert_eq!(whereabouts(&log.items, &rooms), [Whereabouts::RolledOut]);
    // The inbox badge counts it; the row's does not, as opening the room could
    // not clear it.
    assert_eq!(log.unread_badge(&rooms), 1);
    assert_eq!(log.unread_in(the_room(&mut rooms)), 0);

    rooms.map.clear();
    assert_eq!(whereabouts(&log.items, &rooms), [Whereabouts::NoRoom]);
}

#[test]
fn an_unchanged_room_is_not_scanned_again() {
    let mut rooms = rooms(room(vec![mention(1)]));
    let mut scanner = Scanner::default();
    assert!(!scanner.scan(&rooms, NOW).is_empty());
    assert!(scanner.scan(&rooms, NOW).is_empty());
    // An arrival finds only itself.
    let new = mention(2);
    the_room(&mut rooms)
        .room_state
        .recent_messages
        .messages
        .push(new.clone());
    let delta = scanner.scan(&rooms, NOW);
    assert_eq!(delta.found.len(), 1);
    assert_eq!(delta.found[0].message, new.id());
}

/// Every cold start of a private room begins with no secrets. The mention must
/// be found when they arrive, not decided as "not a mention" before.
#[test]
fn a_private_mention_is_found_once_its_secret_arrives() {
    let secret = [7u8; 32];
    let mut rooms = rooms(room(vec![private_mention(&secret, 1)]));
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    assert!(!record(&mut scanner, &rooms, &mut log));

    the_room(&mut rooms).secrets.insert(1, secret);
    assert!(record(&mut scanner, &rooms, &mut log));
    assert_eq!(log.items[0].snippet, "secret @Me");
}

#[test]
fn a_deleted_message_leaves_the_log_and_a_stored_copy_cannot_bring_it_back() {
    let msg = mention(1);
    let mut rooms = rooms(room(vec![msg.clone()]));
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);
    let stored = log.encode().unwrap();

    let recent = &mut the_room(&mut rooms).room_state.recent_messages;
    recent.actions_state.deleted.insert(msg.id());
    assert!(record(&mut scanner, &rooms, &mut log));
    assert!(log.items.is_empty());

    let (merged, _) = reconcile(Some(&stored), &log, &scanner.facts)
        .unwrap()
        .unwrap();
    assert!(merged.items.is_empty());
}

#[test]
fn an_edit_replaces_the_snippet() {
    let msg = mention(1);
    let mut rooms = rooms(room(vec![msg.clone()]));
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);
    for text in ["redacted", "redacted twice"] {
        let recent = &mut the_room(&mut rooms).room_state.recent_messages;
        recent
            .actions_state
            .edited_content
            .insert(msg.id(), text.to_string());
        assert!(record(&mut scanner, &rooms, &mut log));
        assert_eq!(log.items[0].snippet, text);
    }
}

#[test]
fn leaving_a_room_drops_its_items_and_rejoining_finds_them_again() {
    let mut rooms = rooms(room(vec![mention(1)]));
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);

    let data = rooms.map.remove(&owner_vk()).unwrap();
    rooms.removed_rooms.insert(owner_vk());
    record(&mut scanner, &rooms, &mut log);
    assert!(log.items.is_empty());

    rooms.removed_rooms.clear();
    rooms.map.insert(owner_vk(), data);
    record(&mut scanner, &rooms, &mut log);
    assert_eq!(log.items.len(), 1);
}

#[test]
fn a_sender_clock_running_ahead_is_held_to_now() {
    let ahead = mention(NOW as u64);
    let mut log = MentionsLog::default();
    record(&mut Scanner::default(), &rooms(room(vec![ahead])), &mut log);
    assert_eq!(log.items[0].time_ms, NOW);
}

#[test]
fn the_log_keeps_only_the_newest_items() {
    let mut log = MentionsLog::default();
    let items = (0..MAX_ITEMS as i64 + 5).map(item).collect();
    log.merge(MentionsLog { items }, &RoomFacts::default());
    assert_eq!(log.items.len(), MAX_ITEMS);
    assert_eq!(log.items[0].time_ms, MAX_ITEMS as i64 + 4);
    assert_eq!(log.items.last().unwrap().time_ms, 5);
}

/// Two tabs: each keeps the other's items, and a read in either is a read.
#[test]
fn a_save_merges_with_what_is_stored() {
    let mut read = item(1);
    read.mark = ReadMark::Read;
    let stored = MentionsLog {
        items: vec![item(2), read],
    };
    let local = MentionsLog {
        items: vec![item(3), item(1)],
    };
    let none = RoomFacts::default();
    let (merged, bytes) = reconcile(Some(&stored.encode().unwrap()), &local, &none)
        .unwrap()
        .unwrap();
    let got: Vec<_> = merged
        .items
        .iter()
        .map(|i| (i.time_ms, !i.is_unread()))
        .collect();
    assert_eq!(got, [(3, false), (2, false), (1, true)]);
    assert_eq!(MentionsLog::decode(&bytes), Some(merged.clone()));

    // Saving what is stored writes the same bytes, which the CAS skips.
    let (_, again) = reconcile(Some(&bytes), &MentionsLog::default(), &none)
        .unwrap()
        .unwrap();
    assert_eq!(again, bytes);
    // Nothing stored and nothing to store: no write.
    assert_eq!(reconcile(None, &MentionsLog::default(), &none), Ok(None));
}

#[test]
fn a_muted_room_adds_nothing_to_the_badge() {
    let mut rooms = rooms(room(vec![mention(1), mention(2)]));
    let mut log = MentionsLog::default();
    record(&mut Scanner::default(), &rooms, &mut log);
    let in_row = |log: &MentionsLog, rooms: &Rooms| log.unread_in(&rooms.map[&owner_vk()]);
    assert_eq!((log.unread_badge(&rooms), in_row(&log, &rooms)), (2, 2));

    let first = log.items[0].message.clone();
    assert!(log.mark_read(|i| i.message == first));
    assert!(!log.mark_read(|i| i.message == first));
    assert_eq!((log.unread_badge(&rooms), in_row(&log, &rooms)), (1, 1));
    assert_eq!(log.items.len(), 2, "reading keeps the item");

    rooms
        .notification_modes
        .insert(owner_vk(), NotificationMode::Muted);
    assert_eq!(log.unread_badge(&rooms), 0);
}

#[test]
fn a_snippet_is_one_bounded_line() {
    assert_eq!(snippet_of("one\n\ntwo\u{2028}three"), "one two three");
    let long = snippet_of(&"\u{e9}".repeat(1000));
    assert_eq!(long.chars().count(), SNIPPET_MAX_CHARS);
    assert!(long.ends_with('\u{2026}'));
}

/// A mention unread above the view, in a room opened at its end, so the read
/// marker is past it. Returns the rooms and what the delegate holds.
fn opened_below_a_mention() -> (Rooms, Vec<u8>) {
    let (above, newest) = (mention(1), says(OWNER, 2, "newest"));
    let mut rooms = rooms(room(vec![above, newest.clone()]));
    let mut log = MentionsLog::default();
    record(&mut Scanner::default(), &rooms, &mut log);
    the_room(&mut rooms).last_read_message_id = Some(newest.id());
    assert!(log.items[0].is_unread(), "premise");
    (rooms, log.encode().unwrap())
}

/// A reload scans every message afresh, with the read marker now past the
/// mention. That guess must not mark it read, whichever loads first.
#[test]
fn a_reload_keeps_an_unread_mention_unread() {
    let (rooms, stored) = opened_below_a_mention();
    let none = RoomFacts::default();

    // The rooms first, then the stored log.
    let mut log = MentionsLog::default();
    record(&mut Scanner::default(), &rooms, &mut log);
    let (merged, bytes) = reconcile(Some(&stored), &log, &none).unwrap().unwrap();
    assert!(merged.items[0].is_unread());
    assert!(MentionsLog::decode(&bytes).unwrap().items[0].is_unread());
    log.merge(merged, &none);
    assert!(log.items[0].is_unread());

    // The stored log first, then the rooms.
    let mut log = MentionsLog::decode(&stored).unwrap();
    record(&mut Scanner::default(), &rooms, &mut log);
    assert!(log.items[0].is_unread());

    // Reading it, in any tab, still wins.
    assert!(log.mark_read(|_| true));
    log.merge(MentionsLog::decode(&stored).unwrap(), &none);
    assert_eq!(log.items[0].mark, ReadMark::Read);
}

/// After a delegate re-key the first save can precede the migration walk. The
/// guess it stores must still give way to the log the walk brings.
#[test]
fn a_recovered_log_beats_a_guess_already_stored() {
    let (rooms, old) = opened_below_a_mention();
    let none = RoomFacts::default();
    let mut log = MentionsLog::default();
    record(&mut Scanner::default(), &rooms, &mut log);
    let (_, saved) = reconcile(None, &log, &none).unwrap().unwrap();

    let mut log = MentionsLog::decode(&saved).unwrap();
    assert!(!log.items[0].is_unread());
    log.merge(MentionsLog::decode(&old).unwrap(), &none);
    assert!(log.items[0].is_unread());
}

#[test]
fn a_new_room_secret_keeps_an_unread_mention_unread() {
    let (above, newest) = (mention(1), says(OWNER, 2, "newest"));
    let mut rooms = rooms(room(vec![above, newest.clone()]));
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);
    the_room(&mut rooms).last_read_message_id = Some(newest.id());
    the_room(&mut rooms).secrets.insert(1, [7; 32]);
    record(&mut scanner, &rooms, &mut log);
    assert!(log.items[0].is_unread());
}

fn private_mention(secret: &[u8; 32], secs: u64) -> AuthorizedMessageV1 {
    use river_core::room_state::content::{TextContentV1, CONTENT_TYPE_TEXT};
    let token = river_core::mention::encode_mention(id_of(&sk(ME)), "Me");
    let (ciphertext, nonce) = crate::util::ecies::encrypt_with_symmetric_key(
        secret,
        &TextContentV1::new(format!("secret {token}")).encode(),
    );
    let body = RoomMessageBody::private(CONTENT_TYPE_TEXT, 1, ciphertext, nonce, 1);
    message(&sk(OWNER), secs, body)
}

/// The marker can pass a message while it cannot be decrypted. Nobody has read
/// it.
#[test]
fn a_marker_that_passed_an_unreadable_mention_did_not_read_it() {
    let secret = [7u8; 32];
    let newest = says(OWNER, 2, "newest");
    let mut rooms = rooms(room(vec![private_mention(&secret, 1), newest.clone()]));
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);
    the_room(&mut rooms).last_read_message_id = Some(newest.id());
    // A scan while it is still unreadable keeps what the first one saw.
    let more = says(OWNER, 3, "more");
    the_room(&mut rooms)
        .room_state
        .recent_messages
        .messages
        .push(more);
    record(&mut scanner, &rooms, &mut log);
    the_room(&mut rooms).secrets.insert(1, secret);
    record(&mut scanner, &rooms, &mut log);
    assert!(log.items[0].is_unread());
}

#[test]
fn an_edit_that_adds_a_mention_is_found() {
    let msg = says(OWNER, 1, "hello");
    let token = river_core::mention::encode_mention(id_of(&sk(ME)), "Me");
    let mut rooms = rooms(room(vec![msg.clone()]));
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    assert!(!record(&mut scanner, &rooms, &mut log));
    let actions = &mut the_room(&mut rooms)
        .room_state
        .recent_messages
        .actions_state;
    actions
        .edited_content
        .insert(msg.id(), format!("hello {token}"));
    assert!(
        record(&mut scanner, &rooms, &mut log),
        "edited after the first scan"
    );
    assert_eq!(log.items[0].snippet, "hello @Me");

    let mut log = MentionsLog::default();
    assert!(
        record(&mut Scanner::default(), &rooms, &mut log),
        "edited before it"
    );
}

/// The read marker only says something about messages that were there when it
/// moved.
#[test]
fn a_mention_that_lands_behind_the_marker_later_is_unread() {
    let read = says(OWNER, 20, "read");
    let mut rooms = rooms(room(vec![read.clone()]));
    the_room(&mut rooms).last_read_message_id = Some(read.id());
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);
    // Its sender's clock is behind, or it was slow to arrive.
    the_room(&mut rooms)
        .room_state
        .recent_messages
        .messages
        .insert(0, mention(10));
    record(&mut scanner, &rooms, &mut log);
    assert!(log.items[0].is_unread());
}

/// The placeholder of a room that has not synced says nothing about what was
/// there when the marker moved.
#[test]
fn the_first_sync_of_a_room_is_its_first_look() {
    let (old, read) = (mention(10), says(OWNER, 20, "read"));
    let mut synced = room(vec![old, read.clone()]);
    synced.last_read_message_id = Some(read.id());
    let mut waiting = room(vec![]);
    waiting.room_state = ChatRoomStateV1::default();
    waiting.last_read_message_id = Some(read.id());
    assert!(waiting.has_placeholder_state(), "premise");
    // Until it syncs, nothing says a message has left it.
    let stored = says(OWNER, 1, "stored");
    let item = {
        let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
        record(&mut scanner, &rooms(room(vec![mention(1)])), &mut log);
        MentionItem {
            message: stored.id(),
            ..log.items[0].clone()
        }
    };
    assert_eq!(
        whereabouts(&[item], &rooms(waiting.clone())),
        [Whereabouts::InRoom]
    );
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms(waiting), &mut log);
    record(&mut scanner, &rooms(synced), &mut log);
    assert_eq!(log.items[0].mark, ReadMark::BehindMarker);
}

#[test]
fn an_edit_behind_the_marker_is_unread_only_when_it_adds_the_mention() {
    let (plain, addressed) = (says(OWNER, 1, "hello"), mention(2));
    let mut rooms = rooms(room(vec![plain.clone(), addressed.clone()]));
    the_room(&mut rooms).last_read_message_id = Some(addressed.id());
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);
    let token = river_core::mention::encode_mention(id_of(&sk(ME)), "Me");
    let edits = &mut the_room(&mut rooms)
        .room_state
        .recent_messages
        .actions_state
        .edited_content;
    edits.insert(plain.id(), format!("hello {token}"));
    edits.insert(addressed.id(), format!("hey {token}, typo fixed"));
    record(&mut scanner, &rooms, &mut log);
    let mark = |id| log.items.iter().find(|i| i.message == id).unwrap().mark;
    assert_eq!(mark(plain.id()), ReadMark::Unread);
    assert_eq!(mark(addressed.id()), ReadMark::BehindMarker);
    assert_eq!(log.items.len(), 2);
    // Nothing changed, so nothing to do, edits or not.
    the_room(&mut rooms)
        .room_state
        .recent_messages
        .messages
        .push(says(OWNER, 3, "more"));
    assert!(scanner.scan(&rooms, NOW).is_empty());
}

/// Another copy of the room (an older delegate's, on a migration) brings
/// messages and the marker that covered them together.
#[test]
fn messages_that_come_with_their_marker_are_judged_by_it() {
    let (first, old, read) = (
        says(OWNER, 1, "first"),
        mention(10),
        says(OWNER, 20, "read"),
    );
    let mut rooms = rooms(room(vec![first.clone()]));
    the_room(&mut rooms).last_read_message_id = Some(first.id());
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);
    let room = the_room(&mut rooms);
    room.room_state
        .recent_messages
        .messages
        .extend([old, read.clone()]);
    room.last_read_message_id = Some(read.id());
    record(&mut scanner, &rooms, &mut log);
    assert_eq!(log.items[0].mark, ReadMark::BehindMarker);
}

/// The scan can run before the stored log arrives, and an edit that took the
/// mention out finds no item of its own.
#[test]
fn a_stored_copy_does_not_bring_back_text_from_before_an_edit() {
    let msg = mention(1);
    let mut rooms = rooms(room(vec![msg.clone()]));
    let mut log = MentionsLog::default();
    record(&mut Scanner::default(), &rooms, &mut log);
    let stored = log.encode().unwrap();
    the_room(&mut rooms)
        .room_state
        .recent_messages
        .actions_state
        .edited_content
        .insert(msg.id(), "never mind".to_string());
    let (mut scanner, mut log) = (Scanner::default(), MentionsLog::default());
    record(&mut scanner, &rooms, &mut log);
    assert!(log.items.is_empty(), "premise");
    let (merged, _) = reconcile(Some(&stored), &log, &scanner.facts)
        .unwrap()
        .unwrap();
    assert_eq!(merged.items[0].snippet, "never mind");
}

/// A later scan holds a fast clock to a later "now"; the item must not climb.
#[test]
fn a_rescan_does_not_move_an_item_up() {
    let (mut log, mut later) = (item(5), item(5));
    log.message = MessageId(FastHash(1));
    later.message = MessageId(FastHash(1));
    later.time_ms = 50;
    for (first, second) in [(&log, &later), (&later, &log)] {
        let mut held = MentionsLog {
            items: vec![first.clone()],
        };
        held.merge(
            MentionsLog {
                items: vec![second.clone()],
            },
            &RoomFacts::default(),
        );
        assert_eq!(held.items[0].time_ms, 5);
    }
}

/// The delegate load asks for the stored log. Nothing native can run it.
#[test]
fn the_delegate_load_reads_the_stored_log() {
    let src = include_str!("components/app/chat_delegate.rs");
    assert!(src.contains("crate::mentions_log::current_delegate_present();"));
}
