//! What a room's verified state shows, in the history's terms.

use super::*;
use crate::ecies::{decrypt_with_symmetric_key, unseal_bytes_with_secrets};
use crate::room_state::content::{
    ActionContentV1, ReplyContentV1, TextContentV1, ACTION_TYPE_DELETE, ACTION_TYPE_EDIT,
    CONTENT_TYPE_ACTION, CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT,
};
use crate::room_state::member::MemberId;
use crate::room_state::message::{MessageId, RoomMessageBody};
use crate::room_state::ChatRoomParametersV1;
use crate::signed_time::SignedTime;
use crate::ChatRoomStateV1;

/// A message id as the history keeps it.
pub fn message_id(id: &MessageId) -> Vec<u8> {
    id.0 .0.to_be_bytes().to_vec()
}

/// A member id as the history keeps it.
pub fn member_id(id: &MemberId) -> Vec<u8> {
    id.0 .0.to_be_bytes().to_vec()
}

/// A saved member id as text: for a [`MemberId`], what River shows for it.
pub fn member_text(id: &[u8]) -> String {
    match <[u8; 8]>::try_from(id) {
        Ok(id) => MemberId(freenet_scaffold::util::FastHash(i64::from_be_bytes(id))).to_string(),
        Err(_) => bs58::encode(id).into_string(),
    }
}

/// A room id as the history keeps it.
pub fn room_id(parameters: &ChatRoomParametersV1) -> Vec<u8> {
    parameters.owner.as_bytes().to_vec()
}

fn millis(time: SignedTime) -> i64 {
    i64::try_from(time.since_epoch().as_millis()).unwrap_or(i64::MAX)
}

/// The messages, edits, deletions and bans in a room whose state this client
/// has verified. `secrets` are a private room's, by version. Left out: join
/// notices, reactions, content of an unknown type, and what cannot be decrypted
/// yet (it is saved once it can be).
pub fn observe(
    state: &ChatRoomStateV1,
    parameters: &ChatRoomParametersV1,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Observed {
    let mut names: HashMap<MemberId, String> = HashMap::new();
    let mut seen = Observed {
        room: room_id(parameters),
        ..Observed::default()
    };
    let owner = MemberId::from(&parameters.owner);
    let members = state.members.members_by_member_id();
    let inviters = |author: MemberId| {
        let mut chain: Vec<Vec<u8>> = Vec::new();
        let mut at = author;
        while let Some(member) = members.get(&at) {
            at = member.member.invited_by;
            if at == owner || chain.contains(&member_id(&at)) {
                break;
            }
            chain.push(member_id(&at));
        }
        chain
    };
    for m in &state.recent_messages.messages {
        let author = m.message.author;
        let time = millis(m.message.time);
        let id = message_id(&m.id());
        let (kind, plain) = match &m.message.content {
            RoomMessageBody::Public {
                content_type, data, ..
            } => (*content_type, std::borrow::Cow::Borrowed(data.as_slice())),
            RoomMessageBody::Private {
                content_type,
                ciphertext,
                nonce,
                secret_version,
                ..
            } => {
                let plain = secrets
                    .get(secret_version)
                    .and_then(|key| decrypt_with_symmetric_key(key, ciphertext, nonce).ok());
                match plain {
                    Some(plain) => (*content_type, std::borrow::Cow::Owned(plain)),
                    None => continue,
                }
            }
        };
        let (text, reply_to) = match kind {
            CONTENT_TYPE_TEXT => match TextContentV1::decode(&plain) {
                Ok(t) => (t.text, None),
                Err(_) => continue,
            },
            CONTENT_TYPE_REPLY => match ReplyContentV1::decode(&plain) {
                Ok(r) => (r.text, Some(message_id(&r.target_message_id))),
                Err(_) => continue,
            },
            CONTENT_TYPE_ACTION => {
                let Ok(action) = ActionContentV1::decode(&plain) else {
                    continue;
                };
                let kind = match action.action_type {
                    ACTION_TYPE_DELETE => ActionKind::Delete,
                    ACTION_TYPE_EDIT => match action.edit_payload() {
                        Some(edit) => ActionKind::Edit(edit.new_text),
                        None => continue,
                    },
                    _ => continue,
                };
                seen.actions.push(Action {
                    id,
                    author: member_id(&author),
                    target: message_id(&action.target),
                    time,
                    kind,
                });
                continue;
            }
            _ => continue,
        };
        let nickname = names.entry(author).or_insert_with(|| {
            state
                .member_info
                .canonical(author)
                .and_then(|info| {
                    unseal_bytes_with_secrets(&info.member_info.preferred_nickname, secrets).ok()
                })
                .map(|name| String::from_utf8_lossy(&name).into_owned())
                .unwrap_or_default()
        });
        seen.messages.push(Record {
            id,
            author: member_id(&author),
            nickname: nickname.clone(),
            inviters: inviters(author),
            time,
            text,
            reply_to,
            edited: None,
            deleted: false,
        });
    }

    let present: HashSet<MemberId> = std::iter::once(MemberId::from(&parameters.owner))
        .chain(state.members.members.iter().map(|m| m.member.id()))
        .chain(state.provisional.entries.iter().map(|e| e.member_id()))
        .collect();
    seen.banned = bans_in_force(state, parameters);
    seen.banned
        .retain(|ban| !present.iter().any(|id| member_id(id) == ban.member));
    seen.present = present.iter().map(member_id).collect();
    seen
}

/// The bans that take effect by the room's state. Not every one: a ban by someone
/// with no authority over its target stays in the room without effect. Deciding
/// that checks each ban's signature, so the last answer for each room is kept.
fn bans_in_force(state: &ChatRoomStateV1, parameters: &ChatRoomParametersV1) -> Vec<Ban> {
    use std::hash::{DefaultHasher, Hasher};
    type Answers = HashMap<Vec<u8>, (u64, Vec<Ban>)>;
    thread_local! {
        static LAST: std::cell::RefCell<Answers> = std::cell::RefCell::default();
    }
    let mut h = DefaultHasher::new();
    hash_bans(state, &mut h);
    let print = h.finish();
    let room = room_id(parameters);
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        match last.get(&room) {
            Some((of, bans)) if *of == print => bans.clone(),
            _ => {
                let bans = resolve(state, parameters);
                last.insert(room, (print, bans.clone()));
                bans
            }
        }
    })
}

/// Hash what decides which bans are in force and who is in the room.
pub fn hash_bans(state: &ChatRoomStateV1, h: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    for ban in &state.bans.0 {
        ban.id().hash(h);
    }
    state.ban_evidence.members.len().hash(h);
    for m in state
        .members
        .members
        .iter()
        .chain(&state.ban_evidence.members)
    {
        (m.member.id(), m.member.invited_by).hash(h);
    }
    for info in &state.member_info.member_info {
        (info.member_info.member_id, info.member_info.version).hash(h);
    }
    for ban in &state.provisional.bans {
        ban.ban.target.hash(h);
    }
    for entry in &state.provisional.entries {
        entry.member_id().hash(h);
    }
}

fn resolve(state: &ChatRoomStateV1, parameters: &ChatRoomParametersV1) -> Vec<Ban> {
    let owner = parameters.owner_id();
    let resolved = state.members.resolve_bans(
        &state.ban_evidence,
        &state.bans,
        &state.member_info,
        parameters,
    );
    // Who made each deputy one.
    let mut principals: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
    for info in &state.member_info.member_info {
        let member = info.member_info.member_id;
        for deputy in state.member_info.deputies_of(member) {
            let of = principals.entry(*deputy).or_default();
            if !of.contains(&member) {
                of.push(member);
            }
        }
    }
    let mut bans: BTreeMap<Vec<u8>, Ban> = BTreeMap::new();
    let mut add = |target: MemberId, by: Vec<MemberId>| {
        let for_all = by.contains(&owner);
        let ban = bans.entry(member_id(&target)).or_insert_with(|| Ban {
            member: member_id(&target),
            by: by.iter().map(member_id).collect(),
        });
        if for_all || ban.by.is_empty() {
            ban.by.clear();
        } else {
            for id in by.iter().map(member_id) {
                if !ban.by.contains(&id) {
                    ban.by.push(id);
                }
            }
        }
    };
    // Who had invited a member, who had invited that one, and so on.
    let records = state.ban_evidence.lookup(&state.members, owner);
    let above = |member: MemberId| {
        let mut line: Vec<MemberId> = Vec::new();
        let mut at = member;
        while let Some(record) = records.get(&at) {
            at = record.member.invited_by;
            if at == member || line.contains(&at) {
                break;
            }
            line.push(at);
        }
        line
    };
    for ban in &state.bans.0 {
        if !resolved.ban_tiers.contains_key(&ban.id()) {
            continue;
        }
        let target = ban.ban.banned_user;
        let line = above(target);
        let mut by = vec![ban.banned_by];
        let for_others = principals.get(&ban.banned_by).into_iter().flatten();
        by.extend(for_others.filter(|p| **p == owner || line.contains(p)));
        if resolved.removed.contains(&target) {
            add(target, by);
            continue;
        }
        // One of two that answer each other can remove only those below its target.
        for member in &resolved.removed {
            if above(*member).contains(&target) {
                add(*member, by.clone());
            }
        }
    }
    // Only the owner and the owner's deputies can ban a newcomer.
    for ban in &state.provisional.bans {
        add(ban.ban.target, vec![owner]);
    }
    bans.into_values().collect()
}
