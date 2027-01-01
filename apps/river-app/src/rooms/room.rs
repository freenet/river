//! One room read from the node: the stored copy, its decrypted secrets, and how it turns into
//! the chat screen's view model.
//!
//! This follows the web UI's own reading of a room: the secrets are rebuilt as
//! `RoomData::repopulate_secrets_from_state` does (`ui/src/room_data.rs`), private edits,
//! deletions and reactions as `rebuild_private_actions_state` does, and message bodies decrypt
//! as `try_decrypt_message_content` / `decrypt_message_content` do
//! (`ui/src/components/conversation.rs`).

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use freenet_scaffold::ComposableState;
use freenet_stdlib::prelude::ContractInstanceId;
use river_core::ecies::{decrypt_with_symmetric_key, unseal_bytes_with_secrets};
use river_core::room_state::configuration::Configuration;
use river_core::room_state::content::{
    CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT, ReplyContentV1, TextContentV1,
};
use river_core::room_state::member::MemberId as RiverMemberId;
use river_core::room_state::message::{
    AuthorizedMessageV1, MessageId as RiverMessageId, RoomMessageBody,
};
use river_core::room_state::privacy::{PrivacyMode, SealedBytes};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use river_core::stored_rooms::StoredRoom;

use super::arrivals::Arrivals;
use super::deputies;
use crate::chat::model::{
    self, Appointer, Details, Editable, Join, Limits, Member, MemberId, Message, Reaction, ReplyTo,
    Role, Room, RotateOffer, Usage,
};
use crate::chat::name_tags::NameTags;

/// Why the owner can't change the room's details here (the web UI's `edit-room-no-key-notice`).
pub const NO_KEY_TO_EDIT: &str =
    "This device doesn't hold your key for this room, so you can't change its settings here.";
/// Why the owner of a private room can't change its name or description yet (the web UI's
/// privacy guard, freenet/river#299, which refuses with only a log line).
pub const NO_SECRET_TO_EDIT: &str = "This private room's key hasn't reached this computer yet, so you can't change its settings here until it does.";

/// How many characters of the replied-to message a reply quotes.
const REPLY_PREVIEW_CHARS: usize = 100;
/// Join events fold into one line while each is within this long of the one before (the web
/// UI's one hour).
const JOIN_FOLD_SECS: u64 = 60 * 60;

#[derive(Clone)]
pub struct LiveRoom {
    pub stored: StoredRoom,
    /// Decrypted room secrets by version. Empty for a public room.
    secrets: HashMap<u32, [u8; 32]>,
    /// Monotonic revision bumped whenever `stored.room_state` is initialized or refreshed.
    state_rev: u64,
    /// The last open-admission entry this copy of the room held for the user, kept after the room
    /// prunes it so their next message can re-attach it ([`super::readmit`]). Signed, public
    /// data, in memory only (as the web UI keeps its proofs).
    pub(super) own_entry: Option<super::readmit::Held>,
    /// This device joined the room from its link and the room has not taken its first message
    /// yet ([`super::link_pending`]). Set from the outbox's record by
    /// [`super::outbox::Outbox::reconcile`].
    pub(super) joined_by_link: bool,
    /// When its messages reached this app.
    pub(super) arrivals: Arrivals,
}

fn next_state_rev() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// What a merge of what the network sent did to a room's copy.
#[derive(Debug)]
pub struct NetworkMerge {
    /// The copy changed: what shows may have, even when the merge failed partway.
    pub changed: bool,
    pub result: Result<(), String>,
}

impl NetworkMerge {
    pub fn is_err(&self) -> bool {
        self.result.is_err()
    }
}

impl LiveRoom {
    pub fn new(stored: StoredRoom) -> Self {
        let mut room = LiveRoom {
            stored,
            secrets: HashMap::new(),
            state_rev: 0,
            own_entry: None,
            joined_by_link: false,
            arrivals: Arrivals::default(),
        };
        room.refresh();
        room
    }

    pub fn state_rev(&self) -> u64 {
        self.state_rev
    }

    /// Bump `state_rev` after direct `stored.room_state` mutation in unit tests.
    #[cfg(test)]
    pub(crate) fn bump_state_rev(&mut self) {
        self.state_rev = next_state_rev();
    }

    pub fn key(&self) -> String {
        bs58::encode(self.stored.owner_vk.to_bytes()).into_string()
    }

    pub fn contract_id(&self) -> ContractInstanceId {
        *self.stored.contract_key.id()
    }

    pub fn params(&self) -> ChatRoomParametersV1 {
        ChatRoomParametersV1 {
            owner: self.stored.owner_vk,
        }
    }

    /// Every room secret this member holds, by version.
    pub fn held_secrets(&self) -> &HashMap<u32, [u8; 32]> {
        &self.secrets
    }

    /// The secret messages are sealed under now, as the web UI's `RoomData::get_secret`: the
    /// room's current version, if this member has it. `None` for a public room.
    pub fn current_secret(&self) -> Option<([u8; 32], u32)> {
        let version = self.stored.room_state.secrets.current_version;
        self.secrets.get(&version).map(|s| (*s, version))
    }

    /// The message (not an action) keyed `key` (see [`message_key`]).
    pub fn message_by_key(&self, key: &str) -> Option<&AuthorizedMessageV1> {
        self.stored
            .room_state
            .recent_messages
            .messages
            .iter()
            .filter(|m| !m.message.content.is_action())
            .find(|m| message_key(&m.id()) == key)
    }

    /// A message's text as the conversation shows it: edited, decrypted, mentions as names.
    pub fn shown_text(&self, m: &AuthorizedMessageV1) -> String {
        let raw = self
            .written_text(m)
            .unwrap_or_else(|| self.body_text(&m.message.content));
        self.render(&raw)
    }

    /// Text as written, with mentions as names.
    fn render(&self, raw: &str) -> String {
        let state = &self.stored.room_state;
        let owner = RiverMemberId::from(&self.stored.owner_vk);
        let me = self
            .stored
            .self_verifying_key()
            .map(|vk| RiverMemberId::from(&vk));
        let resolve_mention = |r: &river_core::mention::MemberRef| -> Option<String> {
            std::iter::once(owner)
                .chain(state.members.members.iter().map(|m| m.member.id()))
                .find(|id| r.matches(*id))
                .map(|id| self.nickname(id, me))
        };
        river_core::mention::render_plaintext_transformed(raw, resolve_mention, |name| clean(&name))
    }

    /// Text as written as markdown for display: each mention a link to
    /// [`model::mention_scheme`] carrying the member's current nickname.
    fn render_md(&self, raw: &str, tags: &NameTags<i64>) -> String {
        use river_core::mention::{MentionSegment, parse_segments};
        let state = &self.stored.room_state;
        let owner = RiverMemberId::from(&self.stored.owner_vk);
        let me = self
            .stored
            .self_verifying_key()
            .map(|vk| RiverMemberId::from(&vk));
        let mut out = String::with_capacity(raw.len());
        for seg in parse_segments(raw) {
            match seg {
                MentionSegment::Text(t) => out.push_str(&t),
                MentionSegment::Mention(m) => {
                    let id = std::iter::once(owner)
                        .chain(state.members.members.iter().map(|x| x.member.id()))
                        .find(|id| m.member_ref.matches(*id));
                    let name = match id {
                        Some(id) => self.nickname(id, me),
                        None => m.display_name,
                    };
                    let name = clean(&name);
                    let name = if name.is_empty() {
                        "Member".to_owned()
                    } else {
                        // With the member's ID tag when their name collides (freenet/river#1213).
                        crate::chat::name_tags::tagged(&name, id.and_then(|id| tags.get(id.0.0)))
                    };
                    // A member this room knows carries their id, so a click on the chip can
                    // open their dialog.
                    let kind = match id {
                        Some(id) if Some(id) == me => format!("self:{id}"),
                        Some(id) => format!("member:{id}"),
                        None => "unknown".to_owned(),
                    };
                    out.push_str(&format!(
                        "[@{}]({}:{kind})",
                        escape_markdown(&name),
                        model::mention_scheme()
                    ));
                }
            }
        }
        out
    }

    /// A message's text as written: edited and decrypted, with mention tokens kept, so an edit
    /// of it keeps its mentions. `None` for a private body this computer cannot decrypt, whose
    /// placeholder must never be offered for editing.
    pub fn written_text(&self, m: &AuthorizedMessageV1) -> Option<String> {
        if let Some(edited) = self.stored.room_state.recent_messages.effective_text(m) {
            return Some(edited);
        }
        match &m.message.content {
            RoomMessageBody::Private { .. } => {
                let (content_type, plain) = self.private_plaintext(&m.message.content)?;
                Some(plain_text(content_type, &plain))
            }
            content @ RoomMessageBody::Public { .. } => Some(self.body_text(content)),
        }
    }

    /// What a reply to `m` carries: its id, its author's name and the start of what it says.
    /// Used both to build a reply and to measure a draft, so the two cannot differ.
    pub fn reply_wrap(&self, m: &AuthorizedMessageV1) -> model::ReplyWrap {
        reply_wrap_from_parts(
            m.id(),
            self.member_name(m.message.author),
            &self.shown_text(m),
        )
    }

    /// A member's name as the conversation shows it.
    pub fn member_name(&self, id: RiverMemberId) -> String {
        let me = self
            .stored
            .self_verifying_key()
            .map(|vk| RiverMemberId::from(&vk));
        self.nickname(id, me)
    }

    /// [`NameTags`] for this room's current members (freenet/river#1213). Build once per pass,
    /// outside any per-member loop.
    pub fn current_name_tags(&self) -> NameTags<i64> {
        let owner = RiverMemberId::from(&self.stored.owner_vk);
        let me = self
            .stored
            .self_verifying_key()
            .map(|vk| RiverMemberId::from(&vk));
        self.name_tags(owner, me, &self.newcomers())
    }

    /// [`Self::member_name`] with the member's ID tag when their name collides: the name to
    /// show, never to send (a reply carries [`Self::member_name`]).
    pub fn shown_member_name(&self, id: RiverMemberId, tags: &NameTags<i64>) -> String {
        crate::chat::name_tags::tagged(&self.member_name(id), tags.get(id.0.0))
    }

    /// The room's direct-message threads for this user, read-only (see [`super::dm`]).
    /// `room_label` names the room an invitation is for when the caller has that room.
    pub fn dm_threads(
        &self,
        cache: &super::dm_cache::OutboundCache,
        room_label: &dyn Fn(&ed25519_dalek::VerifyingKey) -> Option<String>,
    ) -> super::dm::Threads {
        self.with_dm_source(
            cache,
            room_label,
            &std::cell::OnceCell::new(),
            super::dm::threads,
        )
    }

    /// Run `f` on what [`super::dm::threads`] reads from this room.
    fn with_dm_source<R>(
        &self,
        cache: &super::dm_cache::OutboundCache,
        room_label: &dyn Fn(&ed25519_dalek::VerifyingKey) -> Option<String>,
        tags: &std::cell::OnceCell<NameTags<i64>>,
        f: impl FnOnce(&super::dm::Source<'_>) -> R,
    ) -> R {
        // Peers are named as the conversation shows them, tag included (freenet/river#1213).
        // `tags` is built when the first peer is named, so a room with no direct messages
        // never builds it, and a caller that names peers itself shares what it built.
        let name_of = |id: RiverMemberId| {
            self.shown_member_name(id, tags.get_or_init(|| self.current_name_tags()))
        };
        f(&super::dm::Source {
            room_key: &self.key(),
            room_name: &self.name(),
            owner: &self.stored.owner_vk,
            members: &self.stored.room_state.members,
            messages: &self.stored.room_state.direct_messages,
            self_sk: self.stored.self_sk.as_ref(),
            self_vk: self.stored.self_vk,
            cache,
            name_of: &name_of,
            room_label,
        })
    }

    /// What decides whether the threads built last time are still the threads to show
    /// ([`super::dm::DmKey`]). `all_room_names` is the name of every room the caller can label
    /// an invitation with: together with the nicknames of this room's peers it is the `names`
    /// value the key documents.
    pub fn dm_key(
        &self,
        cache: &super::dm_cache::OutboundCache,
        room_label: &dyn Fn(&ed25519_dalek::VerifyingKey) -> Option<String>,
        all_room_names: &[String],
    ) -> super::dm::DmKey {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        let tags = std::cell::OnceCell::new();
        for name in all_room_names {
            name.hash(&mut h);
        }
        // The peers the user has messages with, in a fixed order: `name_of` is only asked for
        // them. The owner is one of them when they wrote to the user.
        if let Some(me) = self.stored.self_verifying_key() {
            let me = RiverMemberId::from(&me);
            let mut peers: Vec<RiverMemberId> = self
                .stored
                .room_state
                .direct_messages
                .messages
                .iter()
                .filter_map(|m| {
                    let (s, r) = (m.message.sender, m.message.recipient);
                    if s == me {
                        Some(r)
                    } else if r == me {
                        Some(s)
                    } else {
                        None
                    }
                })
                .collect();
            peers.sort_by_key(|p| p.0.0);
            peers.dedup();
            for peer in peers {
                peer.0.0.hash(&mut h);
                self.shown_member_name(peer, tags.get_or_init(|| self.current_name_tags()))
                    .hash(&mut h);
            }
        }
        let names = h.finish();
        self.with_dm_source(cache, room_label, &tags, |src| {
            super::dm::DmKey::of(src, names)
        })
    }

    /// Every secret this member holds for the room, by version, ascending: what an invitation
    /// to a private room carries (the web UI's `collect_invitation_secrets`).
    pub fn secrets_by_version(&self) -> Vec<(u32, [u8; 32])> {
        let mut all: Vec<(u32, [u8; 32])> = self.secrets.iter().map(|(v, s)| (*v, *s)).collect();
        all.sort_by_key(|(v, _)| *v);
        all
    }

    /// The room's secrets by version, as [`river_core::history::observe`] takes them.
    pub(super) fn secrets(&self) -> &HashMap<u32, [u8; 32]> {
        &self.secrets
    }

    pub fn is_private(&self) -> bool {
        self.stored
            .room_state
            .configuration
            .configuration
            .privacy_mode
            == PrivacyMode::Private
    }

    /// Merge a whole room state from the network into the stored copy. All or nothing: a
    /// merge that fails partway leaves the copy as it was.
    pub fn merge_state(&mut self, incoming: &ChatRoomStateV1) -> Result<(), String> {
        if &self.stored.room_state == incoming {
            return Ok(());
        }
        let params = self.params();
        let mut next = self.stored.room_state.clone();
        next.merge_through_summary(&params, incoming)?;
        if next != self.stored.room_state {
            self.stored.room_state = next;
            self.refresh();
        }
        Ok(())
    }

    /// Apply a delta from an update notification. All or nothing, like
    /// [`merge_state`](Self::merge_state): the composed `apply_delta` changes fields one by
    /// one and can fail after some have changed.
    pub fn apply_delta(&mut self, delta: ChatRoomStateV1Delta) -> Result<(), String> {
        let params = self.params();
        let mut next = self.stored.room_state.clone();
        // The composed `apply_delta` ignores its parent-state argument (see the web UI's
        // `RoomSynchronizer::apply_delta_inner`), so a default stands in for it.
        next.apply_delta(&ChatRoomStateV1::default(), &params, &Some(delta))?;
        self.stored.room_state = next;
        self.refresh();
        Ok(())
    }

    /// Merge a whole room state from the network (a notification, or the answer to a subscribe
    /// or a read). Unlike [`merge_state`](Self::merge_state) this is NOT all or nothing: as in
    /// the web UI (`room_synchronizer.rs`, which merges into its copy in place), the steps that
    /// succeeded before the failing one stay, and the error is still returned so the room is
    /// named as not updated and read again (freenet/river#971).
    ///
    /// Why not roll back: the node sends the whole state with every notification, and a read
    /// again returns the same whole state, so a step that fails against this copy fails on
    /// every later delivery too. Rolled back, everything after the first step that failed
    /// would stay missing for good, a message included, however often the room is read. Kept,
    /// only the failing step and the ones after it wait.
    ///
    /// What is kept is cleaned up as a whole merge is (`post_apply_cleanup`: the room's caps,
    /// the bans checked against their issuers, the members and messages they remove), which a
    /// failed composed merge skips; the web UI skips it too and normalizes only what it sends.
    /// Cleaned up, the copy is a state the room contract accepts. If cleanup itself fails,
    /// nothing is kept: the copy stays as it was.
    ///
    /// A failed merge cannot leave a private room with a secret version it holds no secret
    /// for: the current version is part of the secrets step, so it moves only when that step,
    /// with the secret addressed to this member, is applied.
    ///
    /// What River composes and checks itself (the outbox, direct messages) uses the
    /// all-or-nothing [`apply_delta`](Self::apply_delta): there, a change that fails partway
    /// must not be shown at all.
    pub fn merge_network_state(&mut self, incoming: &ChatRoomStateV1) -> NetworkMerge {
        self.merge_from_network(|state, params| {
            state.merge_through_summary(params, incoming).map(|_| ())
        })
    }

    /// Apply a delta from an update notification, keeping the steps before a failing one, as
    /// [`merge_network_state`](Self::merge_network_state) does and for the same reasons.
    pub fn apply_network_delta(&mut self, delta: ChatRoomStateV1Delta) -> NetworkMerge {
        // The composed `apply_delta` ignores its parent-state argument (see
        // [`apply_delta`](Self::apply_delta)), so a default stands in for it.
        self.merge_from_network(|state, params| {
            state.apply_delta(&ChatRoomStateV1::default(), params, &Some(delta))
        })
    }

    fn merge_from_network(
        &mut self,
        merge: impl FnOnce(&mut ChatRoomStateV1, &ChatRoomParametersV1) -> Result<(), String>,
    ) -> NetworkMerge {
        self.merge_from_network_with(merge, |state, params| state.post_apply_cleanup(params))
    }

    /// [`merge_from_network`](Self::merge_from_network) with the cleanup of a failed merge's
    /// result given (tests make it fail). On success the copy counts as changed without
    /// comparing: the caller reports a success regardless. The copy's derived views
    /// (`refresh`) are rebuilt only when it changed; nothing else they read changes here.
    fn merge_from_network_with(
        &mut self,
        merge: impl FnOnce(&mut ChatRoomStateV1, &ChatRoomParametersV1) -> Result<(), String>,
        cleanup: impl FnOnce(&mut ChatRoomStateV1, &ChatRoomParametersV1) -> Result<(), String>,
    ) -> NetworkMerge {
        let params = self.params();
        let before = self.stored.room_state.clone();
        let mut result = merge(&mut self.stored.room_state, &params);
        let changed = match &result {
            Ok(()) => true,
            Err(merge_error) => {
                if let Err(cleanup_error) = cleanup(&mut self.stored.room_state, &params) {
                    result = Err(format!(
                        "{merge_error}; what it kept could not be cleaned up \
                         ({cleanup_error}), so nothing was kept"
                    ));
                    self.stored.room_state = before;
                    false
                } else {
                    self.stored.room_state != before
                }
            }
        };
        if changed {
            self.refresh();
        }
        NetworkMerge { changed, result }
    }

    /// The ids of the messages this copy holds.
    pub(super) fn message_ids(&self) -> HashSet<RiverMessageId> {
        let messages = &self.stored.room_state.recent_messages.messages;
        messages.iter().map(|m| m.id()).collect()
    }

    /// Note what a merge from the network brought: the messages held now and not in `before`,
    /// except those in `sent_here`, which came from this app.
    pub(super) fn note_arrivals(
        &mut self,
        before: &HashSet<RiverMessageId>,
        sent_here: &HashSet<RiverMessageId>,
        now: SystemTime,
    ) {
        let held = self.message_ids();
        let new = held.difference(before).filter(|id| !sent_here.contains(id));
        self.arrivals.record(new.cloned(), &held, now);
    }

    /// [`merge_network_state`](Self::merge_network_state) with a cleanup that fails (tests).
    #[cfg(test)]
    pub(super) fn merge_network_state_failing_cleanup(
        &mut self,
        incoming: &ChatRoomStateV1,
    ) -> NetworkMerge {
        self.merge_from_network_with(
            |state, params| state.merge_through_summary(params, incoming).map(|_| ()),
            |_, _| Err("cleanup refused".into()),
        )
    }

    /// Rebuild what the stored copy does not persist: the secrets, then the edits, deletions
    /// and reactions (which, in a private room, need the secrets).
    fn refresh(&mut self) {
        self.state_rev = next_state_rev();
        self.remember_own_entry();
        self.repopulate_secrets();
        let decrypted = self.decrypted_private_actions();
        self.stored
            .room_state
            .recent_messages
            .rebuild_actions_state_with_decrypted(&decrypted);
    }

    /// Keep the user's own open-admission entry while the room holds it, with the difficulty the
    /// room asked for then.
    fn remember_own_entry(&mut self) {
        let Some(vk) = self.stored.self_verifying_key() else {
            return;
        };
        if let Some(entry) = self
            .stored
            .room_state
            .provisional
            .entries
            .iter()
            .find(|e| e.provisional.member_vk == vk)
        {
            self.own_entry = Some((
                entry.clone(),
                super::readmit::policy_bits_of(&self.stored.room_state),
            ));
        }
    }

    /// The web UI's `repopulate_secrets_from_state`: the owner-signed blobs sealed to this
    /// member, then the invitation's secrets for any version no blob covers.
    fn repopulate_secrets(&mut self) {
        if !self.is_private() {
            return;
        }
        if let Some(sk) = &self.stored.self_sk {
            for (version, secret) in river_core::pq_secrets::secrets_for_member(
                sk,
                &self.stored.owner_vk,
                &self.stored.room_state.secrets,
            ) {
                // The owner-signed record wins over an invitation's copy of the version.
                self.secrets.insert(version, secret);
            }
        }
        for (version, secret) in &self.stored.invitation_secrets {
            self.secrets.entry(*version).or_insert(*secret);
        }
    }

    fn decrypted_private_actions(&self) -> HashMap<RiverMessageId, Vec<u8>> {
        self.stored
            .room_state
            .recent_messages
            .messages
            .iter()
            .filter(|m| m.message.content.is_action())
            .filter_map(|m| match &m.message.content {
                RoomMessageBody::Private {
                    ciphertext,
                    nonce,
                    secret_version,
                    ..
                } => {
                    let secret = self.secrets.get(secret_version)?;
                    let plain = decrypt_with_symmetric_key(secret, ciphertext, nonce).ok()?;
                    Some((m.id(), plain))
                }
                RoomMessageBody::Public { .. } => None,
            })
            .collect()
    }

    pub(super) fn unseal(&self, sealed: &SealedBytes) -> Option<String> {
        unseal_bytes_with_secrets(sealed, &self.secrets)
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    /// A message body's text: the decrypted text for a private body, and a placeholder when
    /// it can't be read yet (as the web UI's `decrypt_message_content`).
    fn body_text(&self, content: &RoomMessageBody) -> String {
        match content {
            RoomMessageBody::Public { .. } => match content.decode_content() {
                Some(river_core::room_state::content::DecodedContent::Text(t)) => t.text,
                Some(river_core::room_state::content::DecodedContent::Reply(r)) => r.text,
                _ => content.to_string_lossy(),
            },
            RoomMessageBody::Private { secret_version, .. } => {
                match self.private_plaintext(content) {
                    Some((content_type, plain)) => plain_text(content_type, &plain),
                    None if self.secrets.contains_key(secret_version) => content.to_string_lossy(),
                    None if self.secrets.is_empty() => {
                        // The web UI says "Decrypting messages" here because its delegate
                        // back-fills the secret shortly. This app only gets one if a later
                        // update carries it, so it says what is missing.
                        "[Encrypted message - this device doesn't have the room's secret yet]"
                            .into()
                    }
                    None => format!("[Encrypted message - secret v{secret_version} unavailable]"),
                }
            }
        }
    }

    fn private_plaintext(&self, content: &RoomMessageBody) -> Option<(u32, Vec<u8>)> {
        let RoomMessageBody::Private {
            content_type,
            ciphertext,
            nonce,
            secret_version,
            ..
        } = content
        else {
            return None;
        };
        let secret = self.secrets.get(secret_version)?;
        let plain = decrypt_with_symmetric_key(secret, ciphertext, nonce).ok()?;
        Some((*content_type, plain))
    }

    /// The message a reply answers, if this body is a reply that can be read.
    fn reply_target(&self, content: &RoomMessageBody) -> Option<RiverMessageId> {
        match content {
            RoomMessageBody::Public { .. } => match content.decode_content()? {
                river_core::room_state::content::DecodedContent::Reply(r) => {
                    Some(r.target_message_id)
                }
                _ => None,
            },
            RoomMessageBody::Private { .. } => {
                let (content_type, plain) = self.private_plaintext(content)?;
                (content_type == CONTENT_TYPE_REPLY)
                    .then(|| ReplyContentV1::decode(&plain).ok())
                    .flatten()
                    .map(|r| r.target_message_id)
            }
        }
    }

    pub fn name(&self) -> String {
        let display = &self.stored.room_state.configuration.configuration.display;
        match self.unseal(&display.name).map(|n| clean(&n)) {
            Some(n) if !n.is_empty() => n,
            _ if self.is_private() => "Private room".into(),
            _ => "Unnamed room".into(),
        }
    }

    /// The chat screen's view of this room. `minutes` turns a message's time into the chat's
    /// message time (minutes since 1970-01-01 in the local time zone).
    pub fn view(&self, minutes: &dyn Fn(SystemTime) -> u32) -> Room {
        let state = &self.stored.room_state;
        let owner = RiverMemberId::from(&self.stored.owner_vk);
        let me = self
            .stored
            .self_verifying_key()
            .map(|vk| RiverMemberId::from(&vk));

        // The room's newcomers (provisional members), as the web UI's `newcomers_of` lists
        // them: current members for the name tags, though not listed as members.
        let newcomers = self.newcomers();
        // Member-ID tags for names two current members share (freenet/river#1213), from the
        // web UI's set: the owner, the member list and the newcomers, each with the name they
        // chose (`None` under a placeholder). Worked out before the messages, whose mention
        // chips carry them.
        let names = self.current_names(owner, me, &newcomers);
        let tags = NameTags::new(
            names.iter().map(|(id, n)| (*id, n.as_deref())),
            crate::chat::name_tags::member_id_text,
        );

        let mut ids = Ids::default();
        let mut members = Vec::new();
        // Who is a deputy in this viewer's view. Without a local identity nobody is "you" and
        // no grant is relative to anyone, so none shows (as in the web UI).
        let badges = me
            .map(|me| deputies::badges(&state.members, &state.member_info, owner, me))
            .unwrap_or_default();
        // Who you have made a deputy yourself (your own canonical record), whoever else has.
        let my_deputies: &[RiverMemberId] = me
            .map(|me| state.member_info.deputies_of(me))
            .unwrap_or_default();
        let mut push_member = |id: RiverMemberId, role: Role, key: String, ids: &mut Ids| {
            let badge = badges.get(&id);
            let deputized_by = badge
                .map(|b| {
                    b.deputized_by
                        .iter()
                        .map(|a| match *a {
                            a if a == owner => Appointer::Owner,
                            a if Some(a) == me => Appointer::You,
                            a => Appointer::Member(ids.of(a)),
                        })
                        .collect()
                })
                .unwrap_or_default();
            members.push(Member {
                id: ids.of(id),
                nickname: self.nickname(id, me),
                role: if badge.is_some() && role == Role::Member {
                    Role::Deputy
                } else {
                    role
                },
                uid: id.to_string(),
                full_id: id.0.0,
                invited_by: None,
                key,
                claimed: self.claimed_nickname(id),
                deputized_by,
                can_ban_you: badge.and_then(|b| b.can_ban_viewer),
                my_deputy: my_deputies.contains(&id),
                order: id.0.0,
                named: self.claimed_nickname(id),
                tag: None,
            });
        };
        let key_of = |vk: &ed25519_dalek::VerifyingKey| bs58::encode(vk.as_bytes()).into_string();
        push_member(owner, Role::Owner, key_of(&self.stored.owner_vk), &mut ids);
        let mut inviters = Vec::new();
        for m in &state.members.members {
            let id = m.member.id();
            if id != owner {
                push_member(id, Role::Member, key_of(&m.member.member_vk), &mut ids);
                inviters.push((ids.of(id), m.member.invited_by));
            }
        }
        // The inviter is looked up, not added: someone no longer a member is not listed.
        let mut index: HashMap<MemberId, usize> = HashMap::new();
        for (i, m) in members.iter().enumerate() {
            index.entry(m.id).or_insert(i);
        }
        for (id, inviter) in inviters {
            let inviter = ids.map.get(&inviter).copied();
            if let Some(&i) = index.get(&id) {
                members[i].invited_by = inviter;
            }
        }

        let shown: Vec<&AuthorizedMessageV1> = super::sponsor::visible_messages(state).collect();
        let joins = self.joins(me, minutes, &tags);
        let message_ids: HashMap<RiverMessageId, model::MessageId> = shown
            .iter()
            .enumerate()
            .map(|(i, m)| (m.id(), i as model::MessageId + 1))
            .collect();
        // Each body decrypted once: as written (for editing), then as shown.
        let written: Vec<Option<String>> = shown.iter().map(|m| self.written_text(m)).collect();
        let texts: Vec<String> = shown
            .iter()
            .zip(&written)
            .map(|(m, w)| match w {
                Some(w) => self.render(w),
                None => self.render(&self.body_text(&m.message.content)),
            })
            .collect();

        let mut messages = Vec::with_capacity(shown.len());
        for (i, m) in shown.iter().enumerate() {
            let id = i as model::MessageId + 1;
            // A reply names its target by id. One whose target is not shown (pruned, deleted,
            // moderated, or not arrived yet) keeps no quote, as the web UI shows none: it is
            // drawn as unavailable until the target appears.
            let target = self.reply_target(&m.message.content);
            let reply_to = target.clone().and_then(|target| {
                let target_id = *message_ids.get(&target)?;
                let t = shown[target_id as usize - 1];
                Some(ReplyTo {
                    message: target_id,
                    author: ids.of(t.message.author),
                    preview: model::preview(&texts[target_id as usize - 1], REPLY_PREVIEW_CHARS),
                })
            });
            let reply_gone = target.is_some() && reply_to.is_none();
            let mut reactions: Vec<Reaction> = state
                .recent_messages
                .reactions(&m.id())
                .into_iter()
                .flatten()
                .map(|(emoji, by)| Reaction {
                    emoji: emoji.clone(),
                    by: by.iter().map(|r| ids.of(*r)).collect(),
                })
                .filter(|r| !r.by.is_empty())
                .collect();
            // The stored reactions are a hash map; give them a stable order.
            reactions.sort_by(|a, b| b.by.len().cmp(&a.by.len()).then(a.emoji.cmp(&b.emoji)));
            messages.push(Message {
                id,
                key: message_key(&m.id()),
                author: ids.of(m.message.author),
                time: minutes(m.message.time.into()),
                delay_secs: self.arrivals.delay_secs(&m.id(), m.message.time.into()),
                text: texts[i].clone(),
                source: written[i].clone().unwrap_or_default(),
                md: written[i]
                    .as_deref()
                    .map(|w| self.render_md(w, &tags))
                    .unwrap_or_default(),
                reply_to,
                reply_gone,
                reactions,
                edited: state.recent_messages.is_edited(&m.id()),
                pending: None,
            });
        }

        // Someone who reacted or wrote but is no longer a member still needs a name.
        for (river_id, id) in ids.extra(members.iter().map(|m| m.id)) {
            members.push(Member {
                uid: river_id.to_string(),
                full_id: river_id.0.0,
                claimed: false,
                order: river_id.0.0,
                named: newcomers.contains(&river_id) && self.claimed_nickname(river_id),
                ..Member::new(id, self.nickname(river_id, me), Role::Member)
            });
        }
        // Tags for names two current members share (freenet/river#1213), worked out above.
        for m in &mut members {
            m.tag = tags.get(m.full_id).map(str::to_owned);
        }
        // Newcomers who chose a name but have not written are current members the tags count
        // and the member list does not show: the nickname notice counts them too.
        let listed: std::collections::HashSet<i64> = members.iter().map(|m| m.full_id).collect();
        let silent_names: Vec<(i64, String)> = names
            .into_iter()
            .filter(|(id, _)| !listed.contains(id))
            .filter_map(|(id, name)| Some((id, name?)))
            .collect();

        let me_id = match me {
            Some(me) => ids.of(me),
            // No local identity: nobody on screen is "you".
            None => 0,
        };
        let read_to = self.read_to(&shown);
        let unread = read_to.as_ref().map_or(0, |r| {
            shown[r.shown..]
                .iter()
                .filter(|m| Some(m.message.author) != me)
                .count()
        });
        let clock = river_core::SignedTime::now();
        let ahead = shown
            .iter()
            .filter(|m| crate::signed_time::is_ahead(m.message.time, clock))
            .map(|m| message_key(&m.id()))
            .collect();
        let description = state
            .configuration
            .configuration
            .display
            .description
            .as_ref()
            .and_then(|d| self.unseal(d))
            .map(|d| clean_multiline(&d))
            .unwrap_or_default();
        let member_names: HashMap<RiverMemberId, String> = {
            let mut by_local: HashMap<model::MemberId, &str> =
                HashMap::with_capacity(members.len());
            for m in &members {
                by_local.entry(m.id).or_insert(m.nickname.as_str());
            }
            shown
                .iter()
                .map(|m| m.message.author)
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .map(|river_id| {
                    let local_id = ids.of(river_id);
                    let name = by_local
                        .get(&local_id)
                        .map(|s| (*s).to_owned())
                        .unwrap_or_else(|| self.nickname(river_id, me));
                    (river_id, name)
                })
                .collect()
        };
        let wraps: HashMap<String, model::ReplyWrap> = shown
            .iter()
            .zip(&texts)
            .map(|(m, text)| {
                let author_name = member_names
                    .get(&m.message.author)
                    .cloned()
                    .unwrap_or_else(|| self.nickname(m.message.author, me));
                (
                    message_key(&m.id()),
                    reply_wrap_from_parts(m.id(), author_name, text),
                )
            })
            .collect();
        Room {
            key: self.key(),
            name: self.name(),
            description,
            private: self.is_private(),
            members,
            messages,
            joins,
            full: state.recent_messages.non_event_count()
                >= state.configuration.configuration.max_recent_messages,
            me: me_id,
            me_full_id: me.map_or(0, |me| me.0.0),
            unread,
            read_to,
            ahead,
            seen_ahead: Default::default(),
            deleted: state
                .recent_messages
                .actions_state
                .deleted
                .iter()
                .map(message_key)
                .collect(),
            send_block: None,
            rejoin: None,
            not_member: false,
            notices: Vec::new(),
            nickname_limit: state
                .configuration
                .configuration
                .max_nickname_size
                .min(river_core::room_state::member_info::NICKNAME_CEILING),
            own_nickname: None,
            nickname_block: None,
            deputy_changes: Vec::new(),
            deputy_block: None,
            deputy_grant_block: None,
            ban_offers: super::bans::offers(self),
            ban_preview: Default::default(),
            deputies_full: my_deputies.len() >= river_core::room_state::member_info::MAX_DEPUTIES,
            newcomer_note: None,
            newcomer_send_warning: None,
            newcomer_eviction: None,
            newcomer_cannot_invite: false,
            details: self.details(),
            wraps: Some(wraps),
            silent_names,
            // With the member-ID tag when another current member's name looks the same.
            newcomers: super::sponsor::newcomers(self, |id| {
                crate::chat::name_tags::tagged(&self.nickname(id, me), tags.get(id.0.0))
            }),
        }
    }

    /// What the room details dialog shows beyond the name, description and privacy: the web
    /// UI's `EditRoomModal` fields, and whether this member may change them (its
    /// `OwnerEditGate`: the owner, holding the private half of the key, since every change is
    /// signed).
    pub fn details(&self) -> Details {
        self.details_of(&self.stored.room_state.configuration.configuration)
    }

    /// [`details`](Self::details) as `config`, a configuration of this room (the room's, or
    /// one waiting to be published), would show.
    pub fn details_of(&self, config: &Configuration) -> Details {
        let is_owner = self.stored.self_verifying_key() == Some(self.stored.owner_vk);
        let editable = if !is_owner {
            Editable::No
        } else if self.stored.self_sk.is_none() {
            Editable::Blocked(NO_KEY_TO_EDIT.into())
        } else if self.is_private() && self.current_secret().is_none() {
            Editable::Blocked(NO_SECRET_TO_EDIT.into())
        } else {
            Editable::Yes
        };
        Details {
            contract_id: self.contract_id().to_string(),
            owner_key: bs58::encode(self.stored.owner_vk.to_bytes()).into_string(),
            limits: Limits {
                max_members: config.max_members,
                max_recent_messages: config.max_recent_messages,
                max_message_size: config.max_message_size,
                max_user_bans: config.max_user_bans,
                max_nickname_size: config.max_nickname_size,
                max_room_name: config.max_room_name,
                max_room_description: config.max_room_description,
            },
            usage: Usage {
                members: self.stored.room_state.members.members.len(),
                bans: self.stored.room_state.bans.0.len(),
                // Shown against `max_recent_messages`, which does not count events.
                messages: self.stored.room_state.recent_messages.non_event_count(),
            },
            secret_version: self.stored.room_state.secrets.current_version,
            name_source: self.unseal(&config.display.name).unwrap_or_default(),
            description_source: config
                .display
                .description
                .as_ref()
                .and_then(|d| self.unseal(d))
                .unwrap_or_default(),
            rotate: match (&editable, self.is_private()) {
                (_, false) | (Editable::No, _) => RotateOffer::No,
                (Editable::Yes, true) => RotateOffer::Allowed,
                (Editable::Blocked(why), true) => RotateOffer::Blocked(why.clone()),
            },
            editable,
            pending: None,
            rotation: None,
            open: config.public_admission.is_some(),
            open_unused: config.public_admission.is_some() && self.is_private(),
            open_no_pow: config
                .public_admission
                .as_ref()
                .is_some_and(|p| p.pow.is_none()),
            listed: !self.is_private()
                && config.public_admission.as_ref().is_some_and(|p| p.listed),
        }
    }

    /// The last message this user read and how many of `shown` are up to it, by the web UI's rule
    /// (`unread_candidate_messages` in `ui/src/components/app/document_title.rs`): it is looked
    /// for among all the room's messages, where a deleted one keeps its place, and one the room
    /// has dropped leaves everything unread, because what the room still holds is newer. So does
    /// one on a message dated ahead of this device's clock ([`super::read`]).
    fn read_to(&self, shown: &[&AuthorizedMessageV1]) -> Option<model::ReadTo> {
        let last = self.stored.last_read_message_id.as_ref()?;
        let all = &self.stored.room_state.recent_messages.messages;
        let now = river_core::SignedTime::now();
        let up_to: std::collections::HashSet<RiverMessageId> = all
            .iter()
            .position(|m| m.id() == *last)
            .filter(|at| !crate::signed_time::is_ahead(all[*at].message.time, now))
            .map(|at| all[..=at].iter().map(|m| m.id()).collect())
            .unwrap_or_default();
        Some(model::ReadTo {
            key: message_key(last),
            shown: shown.iter().take_while(|m| up_to.contains(&m.id())).count(),
        })
    }

    /// [`NameTags`] for this room's current members, keyed by full member id.
    fn name_tags(
        &self,
        owner: RiverMemberId,
        me: Option<RiverMemberId>,
        newcomers: &std::collections::HashSet<RiverMemberId>,
    ) -> NameTags<i64> {
        let names = self.current_names(owner, me, newcomers);
        NameTags::new(
            names.iter().map(|(id, n)| (*id, n.as_deref())),
            crate::chat::name_tags::member_id_text,
        )
    }

    /// Whether the user may not choose `candidate` as their nickname here, because another
    /// current member uses that name.
    pub(super) fn nickname_refused(&self, candidate: &str) -> bool {
        let owner = RiverMemberId::from(&self.stored.owner_vk);
        let me = self
            .stored
            .self_verifying_key()
            .map(|vk| RiverMemberId::from(&vk));
        let names = self.current_names(owner, me, &self.newcomers());
        crate::chat::name_tags::nickname_refused(
            candidate,
            me.map(|id| id.0.0),
            names.iter().map(|(id, n)| (*id, n.as_deref())),
        )
    }

    /// The current members, each with the name they chose (`None` under a placeholder): the
    /// owner, the member list and the newcomers, in a fixed order. What the tags and the
    /// nickname notice are both worked out from.
    ///
    /// The user's own identity just after a join is a placeholder here until its sealed
    /// nickname record has arrived ([`Self::claimed_nickname`] needs the record), so it is not
    /// tagged and does not count as a name in use until then.
    fn current_names(
        &self,
        owner: RiverMemberId,
        me: Option<RiverMemberId>,
        newcomers: &std::collections::HashSet<RiverMemberId>,
    ) -> Vec<(i64, Option<String>)> {
        let state = &self.stored.room_state;
        let mut newcomers: Vec<RiverMemberId> = newcomers.iter().copied().collect();
        newcomers.sort();
        std::iter::once(owner)
            .chain(
                state
                    .members
                    .members
                    .iter()
                    .map(|m| m.member.id())
                    .filter(|id| *id != owner),
            )
            .chain(newcomers)
            .map(|id| {
                (
                    id.0.0,
                    self.claimed_nickname(id).then(|| self.nickname(id, me)),
                )
            })
            .collect()
    }

    /// The room's newcomers: provisional members who are neither the owner, nor in the member
    /// list, nor banned as newcomers. The web UI's `newcomer_ban::newcomers_of`.
    fn newcomers(&self) -> std::collections::HashSet<RiverMemberId> {
        let state = &self.stored.room_state;
        let owner = RiverMemberId::from(&self.stored.owner_vk);
        let members = state.members.members_by_member_id();
        let banned: std::collections::HashSet<RiverMemberId> = state
            .provisional
            .bans
            .iter()
            .map(|b| b.ban.target)
            .collect();
        state
            .provisional
            .entries
            .iter()
            .map(|e| RiverMemberId::from(&e.provisional.member_vk))
            .filter(|id| *id != owner && !members.contains_key(id) && !banned.contains(id))
            .collect()
    }

    /// Whether `id` has published a nickname this computer can read and that shows something:
    /// the web UI's `claimed_name`, which never protects a name the member did not choose
    /// ("Member <id>" here is the stand-in for its "Unknown", "UNNAMED" and "[Encrypted: ...]").
    fn claimed_nickname(&self, id: RiverMemberId) -> bool {
        self.stored
            .room_state
            .member_info
            .canonical(id)
            .and_then(|i| self.unseal(&i.member_info.preferred_nickname))
            .is_some_and(|n| !shown_nickname(&n).is_empty())
    }

    /// The room's join events as lines between the messages: consecutive events (no message
    /// between them) within an hour of the one before fold into one line, as the web UI does.
    /// Events are not messages here: they are in no list a count, a search or a notification
    /// reads.
    fn joins(
        &self,
        me: Option<RiverMemberId>,
        minutes: &dyn Fn(SystemTime) -> u32,
        tags: &NameTags<i64>,
    ) -> Vec<Join> {
        let mut out: Vec<Join> = Vec::new();
        // The newest folded event's real time: the fold compares instants, as the web UI does,
        // not the local minutes shown (which lose seconds and jump at a clock change).
        let mut last_secs = 0u64;
        let mut before = 0;
        for m in self.stored.room_state.recent_messages.display_messages() {
            if !m.message.content.is_event() {
                before += 1;
                continue;
            }
            let secs = m
                .message
                .time
                .duration_since(SystemTime::UNIX_EPOCH.into())
                .map_or(0, |d| d.as_secs());
            // With the member-ID tag when the name collides (freenet/river#1213).
            let name = crate::chat::name_tags::tagged(
                &self.nickname(m.message.author, me),
                tags.get(m.message.author.0.0),
            );
            match out.last_mut() {
                Some(j)
                    if j.before == before
                        && secs >= last_secs
                        && secs - last_secs < JOIN_FOLD_SECS =>
                {
                    j.names.push(name);
                    j.time = minutes(m.message.time.into());
                }
                _ => out.push(Join {
                    key: message_key(&m.id()),
                    names: vec![name],
                    time: minutes(m.message.time.into()),
                    before,
                }),
            }
            last_secs = secs;
        }
        out
    }

    pub(super) fn nickname(&self, id: RiverMemberId, me: Option<RiverMemberId>) -> String {
        let state = &self.stored.room_state;
        let sealed = state
            .member_info
            .canonical(id)
            .map(|i| &i.member_info.preferred_nickname);
        let name = match sealed {
            // A nickname that can't be decrypted yet shows as "Member <id>" below, not as
            // the sealed value's "[Encrypted: ...]" placeholder.
            Some(s) => self.unseal(s).unwrap_or_default(),
            None if Some(id) == me => self.stored.self_nickname.clone().unwrap_or_default(),
            None => String::new(),
        };
        let name = shown_nickname(&name);
        if name.is_empty() {
            format!("Member {id}")
        } else {
            name
        }
    }
}

/// A decrypted body's text, as the web UI's `try_decrypt_message_content` reads it.
fn plain_text(content_type: u32, plain: &[u8]) -> String {
    if content_type == CONTENT_TYPE_TEXT
        && let Ok(t) = TextContentV1::decode(plain)
    {
        return t.text;
    }
    if content_type == CONTENT_TYPE_REPLY
        && let Ok(r) = ReplyContentV1::decode(plain)
    {
        return r.text;
    }
    String::from_utf8_lossy(plain).into_owned()
}

/// `s` with every ASCII punctuation character backslash-escaped, so it is literal text in
/// markdown (a name like `a]b(c)` cannot end its own link early).
fn escape_markdown(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The stable key of a River message on screen: its id (a hash of its signature) in decimal.
pub fn message_key(id: &RiverMessageId) -> String {
    id.0.0.to_string()
}

/// River member ids to the small ids the view models use, assigned in order of first use.
#[derive(Default)]
struct Ids {
    map: HashMap<RiverMemberId, MemberId>,
    order: Vec<RiverMemberId>,
}

impl Ids {
    fn of(&mut self, id: RiverMemberId) -> MemberId {
        if let Some(n) = self.map.get(&id) {
            return *n;
        }
        let n = self.order.len() as MemberId + 1;
        self.map.insert(id, n);
        self.order.push(id);
        n
    }

    /// Ids handed out that are not in `listed`.
    fn extra(&self, listed: impl Iterator<Item = MemberId>) -> Vec<(RiverMemberId, MemberId)> {
        let listed: std::collections::HashSet<MemberId> = listed.collect();
        self.order
            .iter()
            .map(|id| (*id, self.map[id]))
            .filter(|(_, n)| !listed.contains(n))
            .collect()
    }
}

/// Characters that draw nothing or reorder text, which a name could use to look like someone
/// else's. A short list next to the web UI's `sanitize_display_name`
/// (`ui/src/util/display_name.rs`), which also folds confusable characters.
pub(crate) fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}' | '\u{200E}' | '\u{200F}'
            | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0000}'..='\u{E007F}')
}

/// Single builder for [`model::ReplyWrap`], shared by [`LiveRoom::reply_wrap`] and
/// [`LiveRoom::view`] so the composer size counter and sent replies stay identical.
fn reply_wrap_from_parts(
    id: river_core::room_state::message::MessageId,
    author_name: String,
    text: &str,
) -> model::ReplyWrap {
    model::ReplyWrap {
        id,
        author_name,
        preview: text.chars().take(model::REPLY_WRAP_CHARS).collect(),
    }
}

/// A one-line name: hidden characters dropped, whitespace runs collapsed, trimmed.
pub(crate) fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !is_hidden(*c))
        .collect::<String>()
        .split(' ')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn clean_multiline(s: &str) -> String {
    s.chars()
        .filter(|c| *c == '\n' || !is_hidden(*c))
        .collect::<String>()
        .trim()
        .to_owned()
}

/// A nickname as every River client shows it: the web UI's `sanitize_display_name` (copied
/// verbatim in `chat::visual_fold`), so a name with invisible characters reads the same here as
/// in the browser. Empty when there is nothing to show (nothing, or only whitespace and
/// characters that draw nothing), for the stand-in "Member <id>"; the web UI shows "Unnamed"
/// for a name made only of emoji, and so does this.
pub(crate) fn shown_nickname(raw: &str) -> String {
    use crate::chat::visual_fold::{UNNAMED, sanitize_display_name};
    let shown = sanitize_display_name(raw);
    if shown == UNNAMED && clean(raw).is_empty() {
        String::new()
    } else {
        shown
    }
}

/// A time as the chat's message time: minutes since 1970-01-01 in the local time zone.
///
/// A message's time is whatever its author put there, so it can be anywhere a `SystemTime`
/// can be. Never panics: times before 1970 show as 1970, and times past what the chat's
/// message time can hold (the year 10136) show as the last minute it can.
/// (`chrono`'s `From<SystemTime>` panics outside its own range, so it is not used.)
pub fn local_minutes(t: SystemTime) -> u32 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => local_minutes_of_secs(d.as_secs()),
        Err(_) => 0,
    }
}

/// [`local_minutes`] for unix seconds that did not come from a `SystemTime`, such as a direct
/// message's signed timestamp. Adding such a number to the epoch as a `SystemTime` panics when
/// it overflows (a `u64::MAX` does on Linux), so convert it here instead. Never panics.
pub fn local_minutes_of_secs(secs: u64) -> u32 {
    use chrono::{Offset, TimeZone};
    let secs: i64 = i64::try_from(secs).unwrap_or(i64::MAX);
    let max_secs = i64::from(u32::MAX) * 60;
    let secs = secs.min(max_secs);
    let offset = chrono::DateTime::from_timestamp(secs, 0)
        .map(|utc| {
            chrono::Local
                .offset_from_utc_datetime(&utc.naive_utc())
                .fix()
                .local_minus_utc()
        })
        .unwrap_or(0);
    (secs + i64::from(offset))
        .div_euclid(60)
        .clamp(0, i64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod md_tests {
    use super::escape_markdown;

    #[test]
    fn a_hostile_name_is_literal_markdown() {
        let name = r"a](file:///x) [b\ <i>&*_`";
        let md = format!("[@{}](dest:member)", escape_markdown(name));
        // Parsed as markdown, the only link is the one we built, and the name is its text.
        let mut dests = Vec::new();
        let mut text = String::new();
        for ev in pulldown_cmark::Parser::new(&md) {
            match ev {
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link { dest_url, .. }) => {
                    dests.push(dest_url.to_string())
                }
                pulldown_cmark::Event::Text(t) => text.push_str(&t),
                pulldown_cmark::Event::Html(_) | pulldown_cmark::Event::InlineHtml(_) => {
                    panic!("html")
                }
                _ => {}
            }
        }
        assert_eq!(dests, ["dest:member"]);
        assert_eq!(text, format!("@{name}"));
    }
}
