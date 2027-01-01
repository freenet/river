//! Sending a signed message to the node before committing it locally.
//!
//! The ordinary path commits a signed entry to `ROOMS`, which re-renders the
//! conversation, and only then does `process_rooms` check and send the change.
//! In a large room that is several hundred milliseconds. The bytes wait even
//! after `WebApi::send` returns: on a Freenet node the app runs in an iframe
//! whose WebSocket is a `postMessage` to the shell page on the same thread, so
//! nothing leaves until this thread is idle.
//!
//! So when a signature arrives, [`try_send`] works out the result on a copy,
//! sends the update, and writes no room or outbox signal. The caller commits in
//! a later macrotask, which lets the shell page forward the update first.
//! `process_rooms` stays the path for everything this one declines, and for a
//! send that fails: the baseline moves only for an update that was sent.

use super::outbox::{PendingEntry, OUTBOX};
use super::outbox_commit::apply_entry_with_floor;
use crate::components::app::freenet_api::room_synchronizer::compute_update_data;
use crate::components::app::sync_info::SYNC_INFO;
use crate::components::app::{ROOMS, WEB_API};
use crate::room_data::RoomData;
use dioxus::logger::tracing::{info, warn};
use dioxus::prelude::*;
use ed25519_dalek::{Signature, VerifyingKey};
use freenet_stdlib::client_api::{ClientRequest, ContractRequest};
use freenet_stdlib::prelude::UpdateData;
use futures::FutureExt;
use river_core::room_state::{sigcheck, ChatRoomParametersV1, ChatRoomStateV1};

/// An update that went out before its entries were committed to `ROOMS`.
pub(crate) struct SentAhead {
    /// The outbox entries it carried, in order.
    entries: Vec<u64>,
    /// The room as it was when the update was made, and with the entries.
    before: ChatRoomStateV1,
    after: ChatRoomStateV1,
    /// What the update was a difference from (`RoomSyncInfo::last_synced_state`).
    baseline: ChatRoomStateV1,
}

impl SentAhead {
    /// Commit by taking over the state already worked out. False, changing
    /// nothing, if the room or the entries to commit are no longer the ones
    /// the update was made from: the caller then applies them as usual.
    pub fn commit_to(&self, room_data: &mut RoomData, ready: &[PendingEntry]) -> bool {
        let same = ready.iter().map(|e| e.id).eq(self.entries.iter().copied())
            && room_data.room_state == self.before;
        if same {
            room_data.room_state = self.after.clone();
        }
        same
    }

    /// After [`Self::commit_to`]: the room holds nothing unsent, so
    /// `process_rooms` need not send the same update again.
    pub fn record_synced_now(self, room: &VerifyingKey) {
        SYNC_INFO.with_mut(|s| s.advance_baseline(room, &self.baseline, self.after));
    }
}

/// The update that carries `ready`, if it can go ahead of the commit. `None`
/// (use the ordinary path) when
/// * the room holds another unsent change, which `process_rooms` must check
///   before it is published;
/// * any entry would be refused, which the commit reports to the user;
/// * we are a newcomer, whose message cap the commit has to watch.
fn plan(
    room_data: &RoomData,
    ready: &[PendingEntry],
    baseline: &ChatRoomStateV1,
    sealed_floor: Option<u32>,
) -> Option<(SentAhead, UpdateData<'static>)> {
    if ready.is_empty() || room_data.is_self_provisional() {
        return None;
    }
    let params = ChatRoomParametersV1 {
        owner: room_data.owner_vk,
    };
    // By difference, not `==`: a baseline that came from the network has no
    // `actions_state` cache, so the two are rarely equal as structs.
    let Ok(None) = compute_update_data(&room_data.room_state, Some(baseline), &params) else {
        return None;
    };
    let mut trial = room_data.clone();
    // One scope: cleanup checks every ban signature more than once.
    sigcheck::scope(|| {
        ready
            .iter()
            .try_for_each(|e| apply_entry_with_floor(&mut trial, e, sealed_floor))
    })
    .ok()?;
    let data = compute_update_data(&trial.room_state, Some(baseline), &params).ok()??;
    let sent = SentAhead {
        entries: ready.iter().map(|e| e.id).collect(),
        before: room_data.room_state.clone(),
        after: trial.room_state,
        baseline: baseline.clone(),
    };
    Some((sent, data))
}

/// Send what becomes ready in `room` once message `index` of entry `id` is
/// signed with `sig`. Call before recording the signature, and if this returns
/// `Some`, record and commit in a later macrotask: a signal write now would
/// re-render before the update leaves the page.
///
/// If the room's secret rotates between the two, the commit treats the entry as
/// unsent: it is sealed and sent again, or fails back to the composer if this
/// device lacks the new secret. A private message could then show twice. Nothing
/// is lost, and the gap is one macrotask.
pub(crate) fn try_send(
    room: VerifyingKey,
    id: u64,
    index: usize,
    sig: Signature,
) -> Option<SentAhead> {
    let (sent, data) = {
        let outbox = OUTBOX.try_peek().ok()?;
        let ready = outbox.ready_once_signed(&room, id, index, sig);
        let rooms = ROOMS.try_peek().ok()?;
        let sync_info = SYNC_INFO.try_peek().ok()?;
        plan(
            rooms.map.get(&room)?,
            &ready,
            sync_info.subscribed_baseline(&room)?,
            outbox.sealed_high(&room),
        )?
    };
    let request = ClientRequest::ContractOp(ContractRequest::Update {
        key: crate::util::owner_vk_to_contract_key(&room),
        data,
    });
    let mut web_api = WEB_API.signal();
    let mut web_api = web_api.try_write().ok()?;
    // The browser's `send` never suspends. If that changes, `None` here means
    // it was not sent, and the ordinary path sends it.
    match web_api.as_mut()?.send(request).now_or_never() {
        Some(Ok(())) => {
            info!("Message {id}: update sent ahead of the local commit");
            Some(sent)
        }
        other => {
            warn!("Message {id}: not sent ahead ({other:?}); the next sync sends it");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::outbox::{Outbox, PendingKind};
    use super::super::outbox_commit::commit_ready_now;
    use super::*;
    use crate::components::app::sync_info::RoomSyncStatus;
    use ed25519_dalek::{Signer, SigningKey};
    use freenet_scaffold::ComposableState;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::{AuthorizedMember, Member, MemberId};
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    use river_core::room_state::ChatRoomStateV1Delta;
    use std::time::{Duration, SystemTime};

    fn owner_sk() -> SigningKey {
        // The key `test_minimal_room_data` stores as `self_sk`.
        SigningKey::from_bytes(&[1u8; 32])
    }

    fn message(author: &SigningKey, text: &str, ms: u64) -> MessageV1 {
        MessageV1 {
            room_owner: MemberId::from(&owner_sk().verifying_key()),
            author: MemberId::from(&author.verifying_key()),
            content: RoomMessageBody::public(text.to_string()),
            time: (SystemTime::now() - Duration::from_secs(60) + Duration::from_millis(ms)).into(),
        }
    }

    /// A room with a signed configuration and one earlier message, in sync.
    fn room() -> RoomData {
        let owner = owner_sk().verifying_key();
        let mut data = crate::room_data::test_minimal_room_data(owner);
        data.room_state.configuration = AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: MemberId::from(&owner),
                ..Default::default()
            },
            &owner_sk(),
        );
        let earlier = AuthorizedMessageV1::new(message(&owner_sk(), "earlier", 0), &owner_sk());
        data.room_state.recent_messages.messages.push(earlier);
        data
    }

    /// Queue a send by `author`, unsigned. Returns its id and its signature.
    fn queue(outbox: &mut Outbox, author: &SigningKey, text: &str, ms: u64) -> (u64, Signature) {
        let message = message(author, text, ms);
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&message, &mut bytes).unwrap();
        let sig = author.sign(&bytes);
        let kind = PendingKind::Send {
            text: text.to_string(),
            reply: None,
        };
        let (id, _) = outbox.enqueue(
            owner_sk().verifying_key(),
            kind,
            author.verifying_key(),
            vec![(message, bytes)],
        );
        (id, sig)
    }

    fn ready(author: &SigningKey, text: &str) -> Vec<PendingEntry> {
        let mut outbox = Outbox::default();
        let (id, sig) = queue(&mut outbox, author, text, 1);
        outbox.ready_once_signed(&owner_sk().verifying_key(), id, 0, sig)
    }

    fn delta(data: &UpdateData<'static>) -> ChatRoomStateV1Delta {
        let UpdateData::Delta(bytes) = data else {
            panic!("a difference, never the whole room")
        };
        crate::util::from_cbor_slice(bytes.as_ref())
    }

    fn texts(messages: &[AuthorizedMessageV1]) -> Vec<String> {
        messages
            .iter()
            .filter_map(|m| m.message.content.as_public_string())
            .collect()
    }

    #[test]
    fn the_update_carries_the_message_and_gives_the_node_the_committed_state() {
        let data = room();
        let baseline = data.room_state.clone();
        let (sent, update) =
            plan(&data, &ready(&owner_sk(), "hello"), &baseline, None).expect("goes");
        let delta = delta(&update);
        assert_eq!(texts(delta.recent_messages.as_ref().unwrap()), ["hello"]);

        let params = ChatRoomParametersV1 {
            owner: data.owner_vk,
        };
        let mut node = baseline.clone();
        node.apply_delta(&baseline, &params, &Some(delta)).unwrap();
        assert!(node == sent.after);
        // `process_rooms` would normalize before sending; nothing to change.
        assert!(sent.after.normalized(&params).unwrap() == sent.after);
    }

    /// A baseline decoded from the network has no `actions_state` cache. A
    /// room with a reaction must still count as in sync.
    #[test]
    fn a_room_with_actions_is_in_sync_with_its_decoded_baseline() {
        let mut data = room();
        let target = data.room_state.recent_messages.messages[0].id();
        let mut reaction = message(&owner_sk(), "", 1);
        reaction.content = RoomMessageBody::reaction(target, "\u{1F44D}".to_string());
        let reaction = AuthorizedMessageV1::new(reaction, &owner_sk());
        data.room_state.recent_messages.messages.push(reaction);
        data.room_state.recent_messages.rebuild_actions_state();
        let baseline: ChatRoomStateV1 =
            crate::util::from_cbor_slice(&crate::util::to_cbor_vec(&data.room_state));
        assert!(baseline != data.room_state, "else this tests nothing");
        assert!(plan(&data, &ready(&owner_sk(), "hello"), &baseline, None).is_some());
    }

    /// `process_rooms` drops messages whose signature does not verify before it
    /// publishes a pending change, so a pending change must go through it.
    #[test]
    fn another_unsent_change_is_left_to_the_ordinary_path() {
        let mut data = room();
        let baseline = data.room_state.clone();
        let unsent = AuthorizedMessageV1::new(message(&owner_sk(), "unsent", 1), &owner_sk());
        data.room_state.recent_messages.messages.push(unsent);
        assert!(plan(&data, &ready(&owner_sk(), "hello"), &baseline, None).is_none());
    }

    #[test]
    fn a_message_the_room_would_refuse_is_not_sent() {
        let data = room();
        let stranger = SigningKey::from_bytes(&[9u8; 32]);
        assert!(plan(&data, &ready(&stranger, "hello"), &data.room_state, None).is_none());
        assert!(plan(&data, &[], &data.room_state, None).is_none());
    }

    /// The commit watches which messages a newcomer's cap drops.
    #[test]
    fn a_newcomers_message_is_left_to_the_ordinary_path() {
        use river_core::room_state::provisional::{
            AdmissionEvidence, AuthorizedProvisionalMember, ProvisionalMember,
        };
        let mut data = room();
        let entry = AuthorizedProvisionalMember {
            provisional: ProvisionalMember {
                member_vk: owner_sk().verifying_key(),
                evidence: AdmissionEvidence::Pow { nonce: 0 },
            },
            signature: owner_sk().sign(b""),
        };
        data.room_state.provisional.entries.push(entry);
        assert!(plan(&data, &ready(&owner_sk(), "hello"), &data.room_state, None).is_none());
    }

    /// Sealed under a secret the room, or this device, has moved on from: it
    /// would reach a member the rotation excluded. The commit seals it again.
    #[test]
    fn a_message_sealed_under_an_old_secret_is_not_sent() {
        let mut data = room();
        data.secrets.insert(2, [7u8; 32]);
        data.current_secret_version = Some(2);
        let sealed = |version: u32| {
            let mut message = message(&owner_sk(), "", 1);
            message.content = RoomMessageBody::private(
                river_core::room_state::content::CONTENT_TYPE_TEXT,
                river_core::room_state::content::TEXT_CONTENT_VERSION,
                vec![1, 2, 3],
                [0u8; 12],
                version,
            );
            let mut entries = ready(&owner_sk(), "");
            let bytes = crate::util::to_cbor_vec(&message);
            entries[0].messages[0].signature = Some(owner_sk().sign(&bytes));
            entries[0].messages[0].message = message;
            entries
        };
        let goes =
            |version, floor| plan(&data, &sealed(version), &data.room_state, floor).is_some();
        assert!(goes(2, Some(2)));
        assert!(!goes(1, None), "the room is at version 2");
        assert!(!goes(2, Some(3)), "this device has sealed at version 3");
    }

    /// A member pruned for inactivity rejoins with its first message.
    #[test]
    fn a_pruned_member_is_sent_with_its_membership() {
        let mut data = room();
        let me = SigningKey::from_bytes(&[5u8; 32]);
        let owner_id = MemberId::from(&data.owner_vk);
        data.self_sk = Some(me.clone());
        data.self_authorized_member = Some(AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: me.verifying_key(),
            },
            &owner_sk(),
        ));
        let (_, update) = plan(&data, &ready(&me, "back"), &data.room_state, None).expect("goes");
        let delta = delta(&update);
        assert_eq!(delta.members.expect("rejoins").added().len(), 1);
        assert_eq!(texts(&delta.recent_messages.unwrap()), ["back"]);
    }

    #[test]
    fn looking_ahead_changes_nothing_and_keeps_the_sent_order() {
        let room = owner_sk().verifying_key();
        let mut outbox = Outbox::default();
        let (first, sig1) = queue(&mut outbox, &owner_sk(), "first", 1);
        let (second, sig2) = queue(&mut outbox, &owner_sk(), "second", 2);
        assert!(outbox.ready_once_signed(&room, second, 0, sig2).is_empty());
        assert_eq!(outbox.ready_once_signed(&room, first, 0, sig1).len(), 1);
        assert!(!outbox.has_ready(&room), "nothing was recorded");
        outbox.record_signature(&room, second, 0, sig2);
        let ids: Vec<u64> = outbox
            .ready_once_signed(&room, first, 0, sig1)
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, [first, second]);
    }

    /// Put `data` in the global signals, in sync, with one signed message
    /// planned. Returns the room and the update that went ahead.
    fn sent_ahead(data: RoomData) -> (VerifyingKey, SentAhead) {
        let room = data.owner_vk;
        SYNC_INFO.with_mut(|s| {
            s.register_new_room(room);
            s.update_sync_status(&room, RoomSyncStatus::Subscribed);
            s.update_last_synced_state(&room, &data.room_state);
        });
        let (id, sig) = OUTBOX.with_mut(|o| queue(o, &owner_sk(), "hello", 1));
        let ready = OUTBOX.peek().ready_once_signed(&room, id, 0, sig);
        let (sent, _) = plan(&data, &ready, &data.room_state, None).expect("goes");
        ROOMS.with_mut(|r| r.map.insert(room, data));
        OUTBOX.with_mut(|o| o.record_signature(&room, id, 0, sig));
        (room, sent)
    }

    fn in_runtime(f: impl FnOnce()) {
        VirtualDom::new(|| rsx! {}).in_scope(ScopeId::ROOT, f);
    }

    fn pass_sends(room: &VerifyingKey) -> bool {
        SYNC_INFO
            .with_mut(|s| s.needs_to_send_update())
            .contains_key(room)
    }

    fn shown(room: &VerifyingKey) -> Vec<String> {
        texts(&ROOMS.peek().map[room].room_state.recent_messages.messages)
    }

    #[test]
    fn a_message_sent_ahead_is_committed_and_not_sent_again() {
        in_runtime(|| {
            let (room, sent) = sent_ahead(self::room());
            commit_ready_now(room, Some(sent));
            assert_eq!(shown(&room), ["earlier", "hello"]);
            assert!(!OUTBOX.peek().has_room(&room));
            assert!(!pass_sends(&room));
        });
    }

    #[test]
    fn a_message_not_sent_ahead_is_committed_and_sent_by_the_sync_pass() {
        in_runtime(|| {
            let (room, _) = sent_ahead(self::room());
            commit_ready_now(room, None);
            assert_eq!(shown(&room), ["earlier", "hello"]);
            assert!(pass_sends(&room));
        });
    }

    /// An update from the network lands between the send and the commit: both
    /// messages stay, and the sync pass decides what is still unsent.
    #[test]
    fn a_room_that_changed_since_the_send_keeps_both_changes() {
        in_runtime(|| {
            let (room, sent) = sent_ahead(self::room());
            let other = AuthorizedMessageV1::new(message(&owner_sk(), "other", 0), &owner_sk());
            ROOMS.with_mut(|r| {
                let state = &mut r.map.get_mut(&room).unwrap().room_state;
                state.recent_messages.messages.push(other);
            });
            commit_ready_now(room, Some(sent));
            let shown = shown(&room);
            assert!(shown.contains(&"other".to_string()) && shown.contains(&"hello".to_string()));
            assert!(pass_sends(&room));
        });
    }

    /// A second message is signed between the first one's send and its commit.
    /// Taking over the first one's state would drop the second.
    #[test]
    fn a_message_signed_since_the_send_is_committed_too() {
        in_runtime(|| {
            let (room, sent) = sent_ahead(self::room());
            OUTBOX.with_mut(|o| {
                let (id, sig) = queue(o, &owner_sk(), "second", 2);
                o.record_signature(&room, id, 0, sig);
            });
            commit_ready_now(room, Some(sent));
            assert_eq!(shown(&room), ["earlier", "hello", "second"]);
            assert!(pass_sends(&room));
        });
    }

    /// The connection dropped between the send and the commit: the update may
    /// not have arrived, so it stays unsent.
    #[test]
    fn a_lost_subscription_keeps_the_message_unsent() {
        in_runtime(|| {
            let (room, sent) = sent_ahead(self::room());
            SYNC_INFO.with_mut(|s| s.mark_subscribed_rooms_disconnected());
            commit_ready_now(room, Some(sent));
            SYNC_INFO.with_mut(|s| s.update_sync_status(&room, RoomSyncStatus::Subscribed));
            assert!(pass_sends(&room));
        });
    }

    /// What no unit test can time: the send comes before any signal write, and
    /// the commit after it waits for a later macrotask. Either one lost puts
    /// the re-render back in front of the message.
    #[test]
    fn the_send_comes_first_and_the_commit_waits_for_a_later_task() {
        let source = crate::util::strip_comments(include_str!("outbox_commit.rs"));
        let squashed: String = source.chars().filter(|c| !c.is_whitespace()).collect();
        let from = squashed.find("fnstart_signing(").unwrap();
        let body = &squashed[from..from + squashed[from..].find("fnrecord_result_now(").unwrap()];
        let send = body
            .find("send_ahead::try_send(room,id,index,*sig)")
            .unwrap();
        assert!(!body[..send].contains(".with_mut(") && !body[..send].contains(".write()"));
        assert!(body[send..].contains(
            "ifsent.is_some(){crate::util::defer(move||record_result_now(room,id,index,result,sent));}"
        ));
    }
}
