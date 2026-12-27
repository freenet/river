use crate::room_state::member::MemberId;
use crate::room_state::privacy::{PrivacyMode, SecretVersion};
use crate::room_state::ChatRoomParametersV1;
use crate::signed_time::SignedTime;
use crate::util::sign_struct;
use crate::util::{truncated_base64, verify_struct};
use crate::ChatRoomStateV1;
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use freenet_scaffold::util::{fast_hash, FastHash};
use freenet_scaffold::ComposableState;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fmt;

/// Ciphertext overhead added by AES-256-GCM (`encrypt_with_symmetric_key`):
/// the 16-byte authentication tag appended to the plaintext. The nonce lives
/// in a separate field of [`RoomMessageBody::Private`] and does not count
/// toward [`RoomMessageBody::content_len`]. Pinned against real encryption
/// by the `measure_*_matches_private_*` tests (feature `ecies-randomized`).
pub const ENCRYPTION_TAG_OVERHEAD: usize = 16;

/// Computed state for message actions (edits, deletes, reactions)
/// This is rebuilt from action messages and not serialized
#[derive(Clone, PartialEq, Debug, Default)]
pub struct MessageActionsState {
    /// Messages that have been edited: message_id -> new text content
    pub edited_content: HashMap<MessageId, String>,
    /// Messages that have been deleted
    pub deleted: std::collections::HashSet<MessageId>,
    /// Reactions on messages: message_id -> (emoji -> list of reactors)
    pub reactions: HashMap<MessageId, HashMap<String, Vec<MemberId>>>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct MessagesV1 {
    pub messages: Vec<AuthorizedMessageV1>,
    /// Computed state from action messages (not serialized - rebuilt on each delta)
    #[serde(skip)]
    pub actions_state: MessageActionsState,
}

/// The total order the `max_recent_messages` cap retains by: messages sort
/// ascending on `(time, id)` and `post_apply_cleanup` keeps the newest
/// `max_recent_messages` of those whose authors it keeps, so this key
/// decides which of them survives a merge. Events are capped apart from the
/// rest, by the same key ([`max_recent_events`]).
///
/// `id` breaks ties deterministically; without it two messages sharing a
/// timestamp would order differently on different peers.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct MessageOrderKey {
    pub time: SignedTime,
    pub id: MessageId,
}

/// How much appetite a peer has for older messages, published in its
/// [`MessagesSummary`] so a sender never offers a message the receiver would
/// discard on arrival.
///
/// # Why this exists
///
/// The merge (`post_apply_cleanup`) DROPS the oldest messages over
/// `max_recent_messages`, which makes the merge non-monotonic: without a horizon, `delta` is a pure
/// "everything you don't have" set-difference, so a peer holding an older
/// window re-offers the same messages on every fan-out, the receiver re-prunes
/// them, and neither side's summary ever changes. `delta` never returns `None`,
/// the "empty delta -> skip" path in freenet-core's broadcast never fires, and
/// the pair loops forever. That loop drove the 2026-07-25 bandwidth incident
/// (the room contract reached 63.7% of all byte-weighted broadcast work
/// network-wide).
///
/// # Why it terminates
///
/// [`RetentionHorizon::OldestRetained`] is the oldest key the peer currently
/// holds, published only once it is AT capacity. A sender offers only keys
/// strictly above it. Applying any such message pushes the peer over capacity,
/// so the prune drops at least the horizon message itself and the horizon
/// strictly increases. A peer BELOW capacity publishes [`RetentionHorizon::Open`]
/// and discards nothing, so its id set only grows. Each exchange therefore
/// either grows a bounded set or strictly advances a bounded key: no cycles.
///
/// Events and all other messages are two disjoint sets with a cap each, told
/// apart by the message's own signed content, so sender and receiver always
/// agree which set a message is in. Each set has its own horizon and the
/// argument above holds for each alone.
///
/// Deliberately conservative — publishing the oldest HELD key rather than the
/// exact post-merge cutoff means a peer may occasionally accept a message it
/// then prunes, costing one extra round. The opposite error (an over-stated
/// horizon) would silently drop messages the peer would have kept, so the
/// conservative direction is the safe one.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum RetentionHorizon {
    /// The peer holds fewer than `max_recent_messages`; it retains anything.
    Open,
    /// The peer is at (or over) capacity and holds nothing older than this key.
    /// Anything ordering strictly before it is discarded on arrival.
    OldestRetained(MessageOrderKey),
    /// `max_recent_messages == 0`: the peer retains no messages at all.
    ///
    /// A configuration with a zero cap fails the value checks and ranks below
    /// every valid one, but `verify` does not check it, so an owner-signed
    /// zero can still be held after a full-state PUT. Represented explicitly rather than folded into
    /// `OldestRetained` so the sender suppresses the delta instead of looping
    /// against a peer that keeps nothing.
    Closed,
}

/// Summary of the messages a peer holds, plus the retention horizon a sender
/// needs in order to avoid offering messages the peer would immediately prune.
///
/// `BTreeSet` (not `HashSet`, and not a `Vec` inheriting the state's own
/// ordering) so the ciborium bytes are canonical for a given logical set:
/// freenet-core byte-compares `summarize_state` output for staleness, and a
/// non-canonical order makes two identical peers look perpetually out of sync.
/// See `.claude/rules/contract-summary-determinism.md` and
/// freenet/freenet-core#4857.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct MessagesSummary {
    /// Every message held, events included.
    pub message_ids: BTreeSet<MessageId>,
    /// The horizon of the messages that are not events.
    pub horizon: RetentionHorizon,
    /// The horizon of the events.
    pub event_horizon: RetentionHorizon,
}

/// How many events (joins) a room keeps beside its `max_recent_messages` other
/// messages: half as many, rounded up, so any room that keeps messages has
/// room for a join.
///
/// Events have a window of their own so that a burst of joins does not push
/// the conversation out of the room. It is not small, because a member is kept
/// only while something of theirs is held (`post_apply_cleanup`): a member who
/// has not spoken stays in the room for as long as their join event does.
pub fn max_recent_events(max_recent_messages: usize) -> usize {
    max_recent_messages.div_ceil(2)
}

/// The floor of [`messages_work_bound`].
const MIN_MESSAGES_DELTA_BOUND: usize = 1_000;

/// The most NEW messages one delta may carry under `max_recent_messages`: all
/// that a room holds, events included, or 1000 if that is more. See
/// `MessagesV1::apply_delta`.
pub fn messages_work_bound(max_recent_messages: usize) -> usize {
    max_recent_messages
        .saturating_add(max_recent_events(max_recent_messages))
        .max(MIN_MESSAGES_DELTA_BOUND)
}

impl ComposableState for MessagesV1 {
    type ParentState = ChatRoomStateV1;
    type Summary = MessagesSummary;
    type Delta = Vec<AuthorizedMessageV1>;
    type Parameters = ChatRoomParametersV1;

    fn verify(
        &self,
        parent_state: &Self::ParentState,
        parameters: &Self::Parameters,
    ) -> Result<(), String> {
        let members_by_id = parent_state.members.members_by_member_id();
        let owner_id = parameters.owner_id();
        // A provisional author (freenet/river#974): an id with no `members`
        // record resolves to the key its held entries share.
        let provisional_keys = parent_state.provisional.key_map();

        for message in &self.messages {
            let verifying_key = if message.message.author == owner_id {
                // Owner's messages are validated against the owner's key
                &parameters.owner
            } else if let Some(member) = members_by_id.get(&message.message.author) {
                // Regular member messages are validated against their member key
                &member.member.member_vk
            } else if let Some(Some(key)) = provisional_keys.get(&message.message.author) {
                key
            } else {
                return Err(format!(
                    "Message author not found: {:?}",
                    message.message.author
                ));
            };

            if message.validate(verifying_key).is_err() {
                return Err(format!("Invalid message signature: id:{:?}", message.id()));
            }
        }

        Ok(())
    }

    /// NOTE: unlike every other field in `ChatRoomStateV1`, this `summarize`
    /// READS `parent_state` (for `max_recent_messages`, which sizes the
    /// retention horizons). Callers must pass the SUMMARIZING peer's own state,
    /// which is what `summarize_state` in the contract and every `merge` call
    /// site do. Passing a cheap `ChatRoomStateV1::default()` sentinel — as
    /// `room_synchronizer` used to — reads the DEFAULT cap instead of the
    /// room's, understating the horizon and re-opening the resend loop.
    /// Pinned by `merge_uses_room_state_as_parent_so_horizon_is_correct`.
    fn summarize(
        &self,
        parent_state: &Self::ParentState,
        _parameters: &Self::Parameters,
    ) -> Self::Summary {
        let max_recent_messages = parent_state.configuration.configuration.max_recent_messages;
        MessagesSummary {
            message_ids: self.messages.iter().map(|m| m.id()).collect(),
            horizon: self.retention_horizon(max_recent_messages),
            event_horizon: self.event_retention_horizon(max_recent_messages),
        }
    }

    /// Deliberately does NOT read `parent_state`: the default
    /// `ComposableState::merge` passes the RECEIVER's state as `parent_state`
    /// when asking the SENDER for a delta, so anything read from it here would
    /// be the wrong peer's configuration. Everything this needs about the
    /// receiver travels in `old_state_summary`.
    fn delta(
        &self,
        _parent_state: &Self::ParentState,
        _parameters: &Self::Parameters,
        old_state_summary: &Self::Summary,
    ) -> Option<Self::Delta> {
        // A message the receiver would prune the instant it applied it must
        // never be offered, or the pair loops forever re-sending it.
        let retained_by_receiver = |m: &AuthorizedMessageV1| {
            let horizon = if m.message.content.is_event() {
                &old_state_summary.event_horizon
            } else {
                &old_state_summary.horizon
            };
            match horizon {
                RetentionHorizon::Open => true,
                RetentionHorizon::OldestRetained(oldest) => m.order_key() > *oldest,
                RetentionHorizon::Closed => false,
            }
        };

        let delta: Vec<AuthorizedMessageV1> = self
            .messages
            .iter()
            .filter(|m| !old_state_summary.message_ids.contains(&m.id()))
            .filter(|m| retained_by_receiver(m))
            .cloned()
            .collect();
        if delta.is_empty() {
            None
        } else {
            Some(delta)
        }
    }

    fn apply_delta(
        &mut self,
        parent_state: &Self::ParentState,
        parameters: &Self::Parameters,
        delta: &Option<Self::Delta>,
    ) -> Result<(), String> {
        let max_recent_messages = parent_state.configuration.configuration.max_recent_messages;
        let max_message_size = parent_state.configuration.configuration.max_message_size;

        // A new message is kept only if its signature verifies against its
        // author's key: the owner's for the owner, otherwise the member's in
        // `parent_state.members` (final by field order). Others are dropped,
        // as `DirectMessagesV1::apply_delta` does, before the checks below
        // can reject the delta over them. Held messages are not re-checked,
        // so the cost follows the delta.
        let members_by_id = parent_state.members.members_by_member_id();
        let owner_id = parameters.owner_id();
        // The provisional field as held at this point of the apply (every
        // entry that passed arrival, including one in this same delta), so a
        // new member's first message is accepted with its entry
        // (freenet/river#974). A non-owner message is accepted when it
        // verifies under its author's `members` record or under any held
        // entry for the id that passes the current policy, and skipped
        // otherwise, never an error. Which of those keys the id ends with is
        // decided by cleanup (C1, C2, C3) from the merged records, so an
        // arrival is never skipped over a key cleanup drops.
        let provisional_keys = parent_state
            .provisional
            .admitted_keys(&parent_state.configuration.configuration, &parameters.owner);
        let has_author_key = |author: &MemberId| {
            *author == owner_id
                || members_by_id.contains_key(author)
                || provisional_keys.contains_key(author)
        };
        let signed_by_author = |msg: &AuthorizedMessageV1| {
            let author = &msg.message.author;
            if *author == owner_id {
                return msg.validate(&parameters.owner).is_ok();
            }
            members_by_id
                .get(author)
                .map(|m| &m.member.member_vk)
                .into_iter()
                .chain(provisional_keys.get(author).into_iter().flatten())
                .any(|key| msg.validate(key).is_ok())
        };

        // Validate message constraints before adding
        if let Some(delta) = delta {
            // A bound on the compute work one delta can cause, not a room
            // rule: each message costs a signature check. A delta derived
            // from a peer's held messages never exceeds what that peer's
            // caps keep. A peer still holding more from before a
            // big `max_recent_messages` reduction offers only messages above
            // this peer's retention horizon, and is refused at worst until it
            // receives the new configuration and trims its own set.
            //
            // Only NEW messages count: one this peer already holds (by id,
            // which is what the summary and `delta` compare) costs no check,
            // so a re-delivered message never pushes a delta over the bound
            // (freenet/river#703). A raw length past held + bound is refused
            // before any per-record work.
            let work_bound = messages_work_bound(max_recent_messages);
            if !crate::room_state::work_bounds::lifted()
                && delta.len() > self.messages.len().saturating_add(work_bound)
            {
                return Err(format!(
                    "Messages delta of {} exceeds {}",
                    delta.len(),
                    work_bound
                ));
            }
            let held_ids: std::collections::HashSet<MessageId> =
                self.messages.iter().map(|m| m.id()).collect();
            let new_count = delta.iter().filter(|m| !held_ids.contains(&m.id())).count();
            if !crate::room_state::work_bounds::lifted() && new_count > work_bound {
                return Err(format!(
                    "Messages delta of {} new messages exceeds {}",
                    new_count, work_bound
                ));
            }
            // Held messages (by id, as the summary and `delta` compare them)
            // and repeats inside this delta are filtered before any
            // signature is checked; a message this room cannot admit (see
            // `admissible_in_room`) is skipped, not an error, and one already
            // held is dropped below.
            let mut in_delta = std::collections::HashSet::new();
            let admitted: Vec<&AuthorizedMessageV1> = delta
                .iter()
                .filter(|msg| !held_ids.contains(&msg.id()))
                .filter(|msg| in_delta.insert(crate::util::record_digest(*msg)))
                .filter(|msg| signed_by_author(msg))
                .filter(|msg| admissible_in_room(msg, parent_state))
                .collect();
            self.messages.extend(admitted.into_iter().cloned());
        }

        // A message held twice (a state `verify` accepts but no apply
        // produces) is kept once, so a peer holding the copy and one that
        // does not end in the same state (freenet/river#703).
        let mut seen = std::collections::HashSet::new();
        self.messages
            .retain(|m| seen.insert(crate::util::record_digest(m)));

        // Always enforce message constraints
        // Ensure there are no messages over the size limit
        self.messages
            .retain(|m| m.message.content.content_len() <= max_message_size);

        // Ensure all messages are signed by a valid member or the room owner, remove if not
        self.messages.retain(|m| has_author_key(&m.message.author));

        // The same admission rule as for arrivals above.
        self.messages
            .retain(|m| admissible_in_room(m, parent_state));

        // Sort messages by time, with MessageId as secondary sort for deterministic ordering
        // (CRDT convergence requirement - without this, ties produce non-deterministic order)
        self.messages.sort_by(|a, b| {
            a.message
                .time
                .cmp(&b.message.time)
                .then_with(|| a.id().cmp(&b.id()))
        });

        // The caps (`max_recent_messages`, and `max_recent_events` for events)
        // are not applied here: `post_apply_cleanup` applies them after bans
        // and pruning, keeping the newest by `(time, id)` among the messages
        // whose authors it keeps,
        // so a message of a member cleanup removes never takes a slot. That
        // truncation is what makes the merge non-monotonic, so it MUST stay
        // paired with the retention horizon that `summarize` publishes and
        // `delta` filters on — see [`RetentionHorizon`].

        // Rebuild computed state from action messages
        self.rebuild_actions_state();

        Ok(())
    }
}

/// Whether `msg`'s body is one this room admits. In a private room: a private
/// body must cite a secret version the room holds an owner-signed record
/// for, and a public body must be an event (joins and the like carry nothing
/// sensitive). A public room admits every body.
///
/// `apply_delta` skips arrivals that fail this and drops held messages that
/// fail it, rather than rejecting the delta. `verify` does not check it, so a
/// state can hold such a message, and an error on arrival would fail every
/// merge with a peer holding one (freenet/river#703). Dropping it
/// where held makes both sides of a merge agree.
///
/// History of the private-version rule (Bug #3, Ivvor's repro, and the
/// Codex review of 2026-05-17): any version with a record is accepted, not
/// only the current one, because a receiver whose secrets lagged the
/// sender's otherwise dropped every legitimate message; confidentiality of
/// post-rotation messages is enforced at the SENDER, which encrypts with the
/// newest secret it has. The version check stops a message citing a version
/// that has no owner-signed record.
fn admissible_in_room(msg: &AuthorizedMessageV1, room: &ChatRoomStateV1) -> bool {
    if room.configuration.configuration.privacy_mode != PrivacyMode::Private {
        return true;
    }
    match &msg.message.content {
        RoomMessageBody::Private { secret_version, .. } => room
            .secrets
            .versions
            .iter()
            .any(|v| v.record.version == *secret_version),
        content @ RoomMessageBody::Public { .. } => content.is_event(),
    }
}

impl MessagesV1 {
    /// The [`RetentionHorizon`] this peer publishes for the given
    /// `max_recent_messages`, over its messages that are not events. Events
    /// have their own ([`Self::event_retention_horizon`]).
    ///
    /// Computed as the MINIMUM held key rather than the exact post-prune
    /// cutoff, and only once the peer is at or over capacity. Two consequences
    /// worth stating:
    ///
    /// * It never over-states, so a sender is never told to withhold a message
    ///   the peer would in fact have kept. Under-stating merely costs an extra
    ///   round (the horizon strictly rises each time, so it still terminates).
    /// * It does not assume `self.messages` is sorted. `apply_delta` keeps it
    ///   sorted, but `verify` does not enforce that, so a hand-built or hostile
    ///   full-state PUT could arrive unsorted; taking the min is correct either
    ///   way and avoids an out-of-bounds index.
    pub fn retention_horizon(&self, max_recent_messages: usize) -> RetentionHorizon {
        self.horizon_of(false, max_recent_messages)
    }

    /// [`Self::retention_horizon`] over the events held, against
    /// [`max_recent_events`].
    pub fn event_retention_horizon(&self, max_recent_messages: usize) -> RetentionHorizon {
        self.horizon_of(true, max_recent_events(max_recent_messages))
    }

    /// The horizon of the events, or of everything else, under `cap`.
    fn horizon_of(&self, events: bool, cap: usize) -> RetentionHorizon {
        if cap == 0 {
            return RetentionHorizon::Closed;
        }
        let keys = || {
            self.messages
                .iter()
                .filter(|m| m.message.content.is_event() == events)
                .map(|m| m.order_key())
        };
        if keys().count() < cap {
            return RetentionHorizon::Open;
        }
        match keys().min() {
            Some(oldest) => RetentionHorizon::OldestRetained(oldest),
            // Unreachable: a count >= cap >= 1 means non-empty.
            // `Open` is the safe fallback (offers more, never drops).
            None => RetentionHorizon::Open,
        }
    }

    /// How many messages that are not events are held: what
    /// `max_recent_messages` limits.
    pub fn non_event_count(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| !m.message.content.is_event())
            .count()
    }

    /// Rebuild the computed actions state by scanning all action messages.
    ///
    /// This method only processes PUBLIC action messages. For private rooms,
    /// use `rebuild_actions_state_with_decrypted` and provide the decrypted
    /// content for each private action message.
    pub fn rebuild_actions_state(&mut self) {
        self.rebuild_actions_state_with_decrypted(&HashMap::new());
    }

    /// Rebuild actions state with decrypted content for private action messages.
    ///
    /// For private rooms, the caller should decrypt each private action message
    /// and provide the plaintext bytes in `decrypted_content`, keyed by message ID.
    ///
    /// # Arguments
    /// * `decrypted_content` - Map of message_id -> decrypted plaintext bytes for
    ///   private action messages. Public actions are decoded directly.
    pub fn rebuild_actions_state_with_decrypted(
        &mut self,
        decrypted_content: &HashMap<MessageId, Vec<u8>>,
    ) {
        use crate::room_state::content::{
            ActionContentV1, DecodedContent, ACTION_TYPE_DELETE, ACTION_TYPE_EDIT,
            ACTION_TYPE_REACTION, ACTION_TYPE_REMOVE_REACTION,
        };

        // Clear existing computed state
        self.actions_state = MessageActionsState::default();

        // Build a map of message_id -> author for authorization checks
        let message_authors: HashMap<MessageId, MemberId> = self
            .messages
            .iter()
            .filter(|m| !m.message.content.is_action())
            .map(|m| (m.id(), m.message.author))
            .collect();

        // Process action messages in timestamp order (messages are already sorted)
        for msg in &self.messages {
            let actor = msg.message.author;

            // Skip non-action messages
            if !msg.message.content.is_action() {
                continue;
            }

            // Decode the action content - either from public data or decrypted bytes
            let action = match &msg.message.content {
                RoomMessageBody::Public { .. } => {
                    // Public action - decode directly
                    match msg.message.content.decode_content() {
                        Some(DecodedContent::Action(action)) => action,
                        _ => continue,
                    }
                }
                RoomMessageBody::Private { .. } => {
                    // Private action - use provided decrypted content
                    let msg_id = msg.id();
                    if let Some(plaintext) = decrypted_content.get(&msg_id) {
                        match ActionContentV1::decode(plaintext) {
                            Ok(action) => action,
                            Err(_) => continue,
                        }
                    } else {
                        // No decrypted content provided - skip this action
                        continue;
                    }
                }
            };

            let target = &action.target;

            match action.action_type {
                ACTION_TYPE_EDIT => {
                    // Only the original author can edit their message
                    if let Some(&original_author) = message_authors.get(target) {
                        if actor == original_author {
                            // Don't allow editing deleted messages
                            if !self.actions_state.deleted.contains(target) {
                                if let Some(payload) = action.edit_payload() {
                                    self.actions_state
                                        .edited_content
                                        .insert(target.clone(), payload.new_text);
                                }
                            }
                        }
                    }
                }
                ACTION_TYPE_DELETE => {
                    // Only the original author can delete their message
                    if let Some(&original_author) = message_authors.get(target) {
                        if actor == original_author {
                            self.actions_state.deleted.insert(target.clone());
                            // Also remove any edited content for deleted messages
                            self.actions_state.edited_content.remove(target);
                        }
                    }
                }
                ACTION_TYPE_REACTION => {
                    // Anyone can add reactions to non-deleted messages
                    if message_authors.contains_key(target)
                        && !self.actions_state.deleted.contains(target)
                    {
                        if let Some(payload) = action.reaction_payload() {
                            let reactions = self
                                .actions_state
                                .reactions
                                .entry(target.clone())
                                .or_default();
                            let reactors = reactions.entry(payload.emoji).or_default();
                            // Idempotent: only add if not already present
                            if !reactors.contains(&actor) {
                                reactors.push(actor);
                            }
                        }
                    }
                }
                ACTION_TYPE_REMOVE_REACTION => {
                    // Users can only remove their own reactions
                    if let Some(payload) = action.reaction_payload() {
                        if let Some(reactions) = self.actions_state.reactions.get_mut(target) {
                            if let Some(reactors) = reactions.get_mut(&payload.emoji) {
                                reactors.retain(|r| r != &actor);
                                // Clean up empty entries
                                if reactors.is_empty() {
                                    reactions.remove(&payload.emoji);
                                }
                            }
                            if reactions.is_empty() {
                                self.actions_state.reactions.remove(target);
                            }
                        }
                    }
                }
                _ => {
                    // Unknown action type - ignore for forward compatibility
                }
            }
        }
    }

    /// Check if a message has been edited
    pub fn is_edited(&self, message_id: &MessageId) -> bool {
        self.actions_state.edited_content.contains_key(message_id)
    }

    /// Check if a message has been deleted
    pub fn is_deleted(&self, message_id: &MessageId) -> bool {
        self.actions_state.deleted.contains(message_id)
    }

    /// Get the effective text content for a message (edited content if edited, original otherwise)
    /// Returns the text content as a string, or None if the message is encrypted/undecodable
    pub fn effective_text(&self, message: &AuthorizedMessageV1) -> Option<String> {
        let id = message.id();
        // Check if there's edited content first
        if let Some(edited_text) = self.actions_state.edited_content.get(&id) {
            return Some(edited_text.clone());
        }
        // Otherwise return the original content's text
        message.message.content.as_public_string()
    }

    /// Get reactions for a message
    pub fn reactions(&self, message_id: &MessageId) -> Option<&HashMap<String, Vec<MemberId>>> {
        self.actions_state.reactions.get(message_id)
    }

    /// Get all non-deleted, non-action messages for display
    pub fn display_messages(&self) -> impl Iterator<Item = &AuthorizedMessageV1> {
        self.messages.iter().filter(|m| {
            !m.message.content.is_action() && !self.actions_state.deleted.contains(&m.id())
        })
    }
}

/// Message body that can be either public or private (encrypted).
///
/// Content is opaque to the contract - interpretation happens client-side.
/// This design enables adding new content types without contract redeployment.
///
/// # Content Types
/// - `content_type = 1`: Text message (TextContentV1)
/// - `content_type = 2`: Action on another message (ActionContentV1)
/// - `content_type = 3`: Reply to another message (ReplyContentV1)
/// - `content_type = 4`: Room event like join/leave (EventContentV1)
///   - Allowed as Public even in private rooms (contains no sensitive content)
///   - Old clients display as "[Unsupported message type 4.1 - please upgrade]"
/// - Future types can be added without contract changes
///
/// # Extensibility
/// - New content types: Just use a new content_type number
/// - New action types: Just use a new action_type number within ActionContentV1
/// - New fields: Add to content structs (old clients ignore unknown fields)
/// - Breaking changes: Bump content_version
/// # Do NOT apply `serde_bytes` to `data` / `ciphertext`
///
/// Both are bare `Vec<u8>`, so like `ActionContentV1::payload` before
/// freenet/river#443 they serialize as a CBOR array of integers (~2 bytes per
/// byte). That looks like the same easy win, and it is NOT: these fields live
/// inside `MessageV1`, which `verify_struct` RE-SERIALIZES to check the
/// signature (`AuthorizedMessageV1::verify`). Changing their encoding would
/// invalidate the signature of **every existing message in every room** —
/// unlike `ActionContentV1`, which is pre-encoded into these opaque bytes and
/// is therefore outside the signed representation.
///
/// The #443 fix was safe precisely because it stopped at that boundary. If the
/// on-wire size of message bodies ever needs to shrink, it requires a versioned
/// migration, not a serde attribute.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub enum RoomMessageBody {
    /// Public (unencrypted) message
    Public {
        /// Content type identifier (see content module for constants)
        content_type: u32,
        /// Version of the content format
        content_version: u32,
        /// CBOR-encoded content bytes.
        ///
        /// Do NOT add `serde(with = "serde_bytes")` — see the type-level note.
        data: Vec<u8>,
    },
    /// Private (encrypted) message
    Private {
        /// Content type identifier (see content module for constants)
        content_type: u32,
        /// Version of the content format
        content_version: u32,
        /// Encrypted CBOR-encoded content.
        ///
        /// Do NOT add `serde(with = "serde_bytes")` — see the type-level note.
        ciphertext: Vec<u8>,
        /// Nonce used for encryption
        nonce: [u8; 12],
        /// Version of the room secret used for encryption
        secret_version: SecretVersion,
    },
}

impl RoomMessageBody {
    /// Create a new public text message
    pub fn public(text: String) -> Self {
        use crate::room_state::content::{TextContentV1, CONTENT_TYPE_TEXT, TEXT_CONTENT_VERSION};
        let content = TextContentV1::new(text);
        Self::Public {
            content_type: CONTENT_TYPE_TEXT,
            content_version: TEXT_CONTENT_VERSION,
            data: content.encode(),
        }
    }

    /// Create a join event message
    pub fn join_event() -> Self {
        use crate::room_state::content::{
            EventContentV1, CONTENT_TYPE_EVENT, EVENT_CONTENT_VERSION,
        };
        let content = EventContentV1::join();
        Self::Public {
            content_type: CONTENT_TYPE_EVENT,
            content_version: EVENT_CONTENT_VERSION,
            data: content.encode(),
        }
    }

    /// Create a new public message with raw content
    pub fn public_raw(content_type: u32, content_version: u32, data: Vec<u8>) -> Self {
        Self::Public {
            content_type,
            content_version,
            data,
        }
    }

    /// Create a new private message
    pub fn private(
        content_type: u32,
        content_version: u32,
        ciphertext: Vec<u8>,
        nonce: [u8; 12],
        secret_version: SecretVersion,
    ) -> Self {
        Self::Private {
            content_type,
            content_version,
            ciphertext,
            nonce,
            secret_version,
        }
    }

    /// Create a private text message (convenience method)
    pub fn private_text(
        ciphertext: Vec<u8>,
        nonce: [u8; 12],
        secret_version: SecretVersion,
    ) -> Self {
        use crate::room_state::content::{CONTENT_TYPE_TEXT, TEXT_CONTENT_VERSION};
        Self::Private {
            content_type: CONTENT_TYPE_TEXT,
            content_version: TEXT_CONTENT_VERSION,
            ciphertext,
            nonce,
            secret_version,
        }
    }

    /// Create an edit action (public)
    pub fn edit(target: MessageId, new_text: String) -> Self {
        use crate::room_state::content::{
            ActionContentV1, ACTION_CONTENT_VERSION, CONTENT_TYPE_ACTION,
        };
        let action = ActionContentV1::edit(target, new_text);
        Self::Public {
            content_type: CONTENT_TYPE_ACTION,
            content_version: ACTION_CONTENT_VERSION,
            data: action.encode(),
        }
    }

    /// Create a delete action (public)
    pub fn delete(target: MessageId) -> Self {
        use crate::room_state::content::{
            ActionContentV1, ACTION_CONTENT_VERSION, CONTENT_TYPE_ACTION,
        };
        let action = ActionContentV1::delete(target);
        Self::Public {
            content_type: CONTENT_TYPE_ACTION,
            content_version: ACTION_CONTENT_VERSION,
            data: action.encode(),
        }
    }

    /// Create a reaction action (public)
    pub fn reaction(target: MessageId, emoji: String) -> Self {
        use crate::room_state::content::{
            ActionContentV1, ACTION_CONTENT_VERSION, CONTENT_TYPE_ACTION,
        };
        let action = ActionContentV1::reaction(target, emoji);
        Self::Public {
            content_type: CONTENT_TYPE_ACTION,
            content_version: ACTION_CONTENT_VERSION,
            data: action.encode(),
        }
    }

    /// Create a remove reaction action (public)
    pub fn remove_reaction(target: MessageId, emoji: String) -> Self {
        use crate::room_state::content::{
            ActionContentV1, ACTION_CONTENT_VERSION, CONTENT_TYPE_ACTION,
        };
        let action = ActionContentV1::remove_reaction(target, emoji);
        Self::Public {
            content_type: CONTENT_TYPE_ACTION,
            content_version: ACTION_CONTENT_VERSION,
            data: action.encode(),
        }
    }

    /// Create a public reply message
    pub fn reply(
        text: String,
        target_message_id: MessageId,
        target_author_name: String,
        target_content_preview: String,
    ) -> Self {
        use crate::room_state::content::{
            ReplyContentV1, CONTENT_TYPE_REPLY, REPLY_CONTENT_VERSION,
        };
        let reply = ReplyContentV1::new(
            text,
            target_message_id,
            target_author_name,
            target_content_preview,
        );
        Self::Public {
            content_type: CONTENT_TYPE_REPLY,
            content_version: REPLY_CONTENT_VERSION,
            data: reply.encode(),
        }
    }

    /// Create a private action message (encrypted)
    ///
    /// Use this for any action (edit, delete, reaction, remove_reaction) in a private room.
    /// The caller should:
    /// 1. Create the ActionContentV1 (e.g., `ActionContentV1::edit(target, new_text)`)
    /// 2. Encode it: `action.encode()`
    /// 3. Encrypt the bytes with the room secret
    /// 4. Pass the ciphertext here
    pub fn private_action(
        ciphertext: Vec<u8>,
        nonce: [u8; 12],
        secret_version: SecretVersion,
    ) -> Self {
        use crate::room_state::content::{ACTION_CONTENT_VERSION, CONTENT_TYPE_ACTION};
        Self::Private {
            content_type: CONTENT_TYPE_ACTION,
            content_version: ACTION_CONTENT_VERSION,
            ciphertext,
            nonce,
            secret_version,
        }
    }

    /// Check if this is a public message
    pub fn is_public(&self) -> bool {
        matches!(self, Self::Public { .. })
    }

    /// Check if this is a private message
    pub fn is_private(&self) -> bool {
        matches!(self, Self::Private { .. })
    }

    /// Get the content type
    pub fn content_type(&self) -> u32 {
        match self {
            Self::Public { content_type, .. } | Self::Private { content_type, .. } => *content_type,
        }
    }

    /// Get the content version
    pub fn content_version(&self) -> u32 {
        match self {
            Self::Public {
                content_version, ..
            }
            | Self::Private {
                content_version, ..
            } => *content_version,
        }
    }

    /// Check if this is an action message (content_type = ACTION)
    pub fn is_action(&self) -> bool {
        use crate::room_state::content::CONTENT_TYPE_ACTION;
        self.content_type() == CONTENT_TYPE_ACTION
    }

    /// Check if this is an event message (content_type = EVENT)
    pub fn is_event(&self) -> bool {
        use crate::room_state::content::CONTENT_TYPE_EVENT;
        self.content_type() == CONTENT_TYPE_EVENT
    }

    /// Decode the content (for public messages only)
    /// Returns None for private messages - decrypt first
    pub fn decode_content(&self) -> Option<crate::room_state::content::DecodedContent> {
        use crate::room_state::content::{
            ActionContentV1, DecodedContent, EventContentV1, ReplyContentV1, TextContentV1,
            CONTENT_TYPE_ACTION, CONTENT_TYPE_EVENT, CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT,
        };
        match self {
            Self::Public {
                content_type,
                content_version,
                data,
            } => match *content_type {
                CONTENT_TYPE_TEXT => TextContentV1::decode(data).ok().map(DecodedContent::Text),
                CONTENT_TYPE_ACTION => ActionContentV1::decode(data)
                    .ok()
                    .map(DecodedContent::Action),
                CONTENT_TYPE_REPLY => ReplyContentV1::decode(data).ok().map(DecodedContent::Reply),
                CONTENT_TYPE_EVENT => EventContentV1::decode(data).ok().map(DecodedContent::Event),
                _ => Some(DecodedContent::Unknown {
                    content_type: *content_type,
                    content_version: *content_version,
                }),
            },
            Self::Private { .. } => None,
        }
    }

    /// Get the target message ID if this is an action
    pub fn target_id(&self) -> Option<MessageId> {
        use crate::room_state::content::{ActionContentV1, CONTENT_TYPE_ACTION};
        match self {
            Self::Public {
                content_type, data, ..
            } if *content_type == CONTENT_TYPE_ACTION => {
                ActionContentV1::decode(data).ok().map(|a| a.target)
            }
            _ => None,
        }
    }

    /// Get the content length for validation (contract uses this for size limits)
    pub fn content_len(&self) -> usize {
        match self {
            Self::Public { data, .. } => data.len(),
            Self::Private { ciphertext, .. } => ciphertext.len(),
        }
    }

    /// Exact [`Self::content_len`] of the body [`Self::public`] builds for
    /// `text` — or, with `encrypted`, of the private body the senders build
    /// by AES-256-GCM-sealing the encoded `TextContentV1`.
    ///
    /// Send gates and byte counters MUST use the `measure_*` functions, not
    /// `text.len()`: the contract validates encoded content bytes (CBOR
    /// framing, plus the AEAD tag in private rooms), so a raw-text gate
    /// passes messages the contract then silently prunes (freenet/river#430,
    /// the "message was lost" reports).
    pub fn measure_text(text: &str, encrypted: bool) -> usize {
        use crate::room_state::content::TextContentV1;
        let plain = TextContentV1::new(text.to_owned()).encode().len();
        Self::with_encryption_overhead(plain, encrypted)
    }

    /// Exact [`Self::content_len`] of the body [`Self::reply`] builds — or,
    /// with `encrypted`, of the private reply body (encrypted encoded
    /// `ReplyContentV1`). Reply bodies embed the quoted author name and
    /// content preview, so their overhead is much larger than plain text.
    pub fn measure_reply(
        text: &str,
        target_message_id: MessageId,
        target_author_name: &str,
        target_content_preview: &str,
        encrypted: bool,
    ) -> usize {
        use crate::room_state::content::ReplyContentV1;
        let plain = ReplyContentV1::new(
            text.to_owned(),
            target_message_id,
            target_author_name.to_owned(),
            target_content_preview.to_owned(),
        )
        .encode()
        .len();
        Self::with_encryption_overhead(plain, encrypted)
    }

    /// Exact [`Self::content_len`] of the body [`Self::edit`] builds — or,
    /// with `encrypted`, of the private edit body (encrypted encoded
    /// `ActionContentV1`).
    pub fn measure_edit(target: MessageId, new_text: &str, encrypted: bool) -> usize {
        use crate::room_state::content::ActionContentV1;
        let plain = ActionContentV1::edit(target, new_text.to_owned())
            .encode()
            .len();
        Self::with_encryption_overhead(plain, encrypted)
    }

    fn with_encryption_overhead(plain_len: usize, encrypted: bool) -> usize {
        if encrypted {
            plain_len + ENCRYPTION_TAG_OVERHEAD
        } else {
            plain_len
        }
    }

    /// Get the secret version (if private)
    pub fn secret_version(&self) -> Option<SecretVersion> {
        match self {
            Self::Public { .. } => None,
            Self::Private { secret_version, .. } => Some(*secret_version),
        }
    }

    /// Get a string representation for display purposes
    pub fn to_string_lossy(&self) -> String {
        match self {
            Self::Public { .. } => {
                if let Some(decoded) = self.decode_content() {
                    decoded.to_display_string()
                } else {
                    "[Failed to decode message]".to_string()
                }
            }
            Self::Private {
                ciphertext,
                secret_version,
                ..
            } => {
                format!(
                    "[Encrypted message: {} bytes, v{}]",
                    ciphertext.len(),
                    secret_version
                )
            }
        }
    }

    /// Try to get the public plaintext, returns None if private or not a text message
    pub fn as_public_string(&self) -> Option<String> {
        self.decode_content()
            .and_then(|c| c.as_text().map(|s| s.to_string()))
    }
}

impl fmt::Display for RoomMessageBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_string_lossy())
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct MessageV1 {
    pub room_owner: MemberId,
    pub author: MemberId,
    pub time: SignedTime,
    pub content: RoomMessageBody,
}

impl Default for MessageV1 {
    fn default() -> Self {
        Self {
            room_owner: MemberId(FastHash(0)),
            author: MemberId(FastHash(0)),
            time: SignedTime::UNIX_EPOCH,
            content: RoomMessageBody::public(String::new()),
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthorizedMessageV1 {
    pub message: MessageV1,
    /// Encoded as a CBOR byte string, accepting the legacy array form on
    /// read; see [`crate::util::sig_serde`] (freenet/river#575).
    #[serde(with = "crate::util::sig_serde")]
    pub signature: Signature,
}

impl fmt::Debug for AuthorizedMessageV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorizedMessage")
            .field("message", &self.message)
            .field(
                "signature",
                &format_args!("{}", truncated_base64(self.signature.to_bytes())),
            )
            .finish()
    }
}

#[derive(Eq, PartialEq, Hash, Serialize, Deserialize, Clone, Debug, Ord, PartialOrd)]
pub struct MessageId(pub FastHash);

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

impl AuthorizedMessageV1 {
    pub fn new(message: MessageV1, signing_key: &SigningKey) -> Self {
        Self {
            message: message.clone(),
            signature: sign_struct(&message, signing_key),
        }
    }

    /// Create an AuthorizedMessageV1 with a pre-computed signature.
    /// Use this when signing is done externally (e.g., via delegate).
    pub fn with_signature(message: MessageV1, signature: Signature) -> Self {
        Self { message, signature }
    }

    pub fn validate(
        &self,
        verifying_key: &VerifyingKey,
    ) -> Result<(), ed25519_dalek::SignatureError> {
        verify_struct(&self.message, &self.signature, verifying_key)
    }

    pub fn id(&self) -> MessageId {
        MessageId(fast_hash(&self.signature.to_bytes()))
    }

    /// This message's position in the retention order — the key
    /// [`MessagesV1::apply_delta`] sorts and prunes by. Must stay in step with
    /// that sort; see [`RetentionHorizon`].
    pub fn order_key(&self) -> MessageOrderKey {
        MessageOrderKey {
            time: self.message.time,
            id: self.id(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use rand::rngs::OsRng;
    use std::time::Duration;
    use std::time::SystemTime;

    fn create_test_message(owner_id: MemberId, author_id: MemberId) -> MessageV1 {
        MessageV1 {
            room_owner: owner_id,
            author: author_id,
            time: SystemTime::now().into(),
            content: RoomMessageBody::public("Test message".to_string()),
        }
    }

    #[test]
    fn test_messages_v1_default() {
        let default_messages = MessagesV1::default();
        assert!(default_messages.messages.is_empty());
    }

    /// Full-stack pin for freenet/river#443's backward compatibility.
    ///
    /// The unit tests in `content.rs` prove `ActionContentV1::decode` accepts
    /// the legacy array-of-integers payload, but the behaviour that actually
    /// matters is that `rebuild_actions_state` — the entry point the contract
    /// and every client run after `apply_delta` — still SURFACES those
    /// pre-existing edits, deletes and reactions. A change to which decode
    /// path that routes through would break every already-stored action while
    /// the unit tests stayed green.
    #[test]
    fn legacy_encoded_actions_still_render_through_rebuild_actions_state() {
        use crate::room_state::content::{
            ActionContentV1, ACTION_TYPE_DELETE, ACTION_TYPE_EDIT, ACTION_TYPE_REACTION,
            CONTENT_TYPE_ACTION,
        };

        /// Pre-#443 shape: bare `Vec<u8>` -> CBOR array of integers.
        #[derive(Serialize)]
        struct LegacyAction {
            action_type: u32,
            target: MessageId,
            payload: Vec<u8>,
        }

        fn legacy_action_body(action: &ActionContentV1) -> RoomMessageBody {
            let mut data = Vec::new();
            ciborium::into_writer(
                &LegacyAction {
                    action_type: action.action_type,
                    target: action.target.clone(),
                    payload: action.payload.clone(),
                },
                &mut data,
            )
            .expect("serialize legacy action");
            RoomMessageBody::public_raw(CONTENT_TYPE_ACTION, 1, data)
        }

        let signing_key = SigningKey::generate(&mut OsRng);
        let owner_id = MemberId(FastHash(0));
        let author_id = MemberId::from(&signing_key.verifying_key());

        let original = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: author_id,
                time: SystemTime::now().into(),
                content: RoomMessageBody::public("original text".to_string()),
            },
            &signing_key,
        );
        let target = original.id();

        let push_action = |messages: &mut MessagesV1, action: ActionContentV1| {
            messages.messages.push(AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: owner_id,
                    author: author_id,
                    time: (SystemTime::now() + Duration::from_secs(1)).into(),
                    content: legacy_action_body(&action),
                },
                &signing_key,
            ));
        };

        // --- a legacy EDIT must still render ---
        let mut messages = MessagesV1 {
            messages: vec![original.clone()],
            ..Default::default()
        };
        push_action(
            &mut messages,
            ActionContentV1 {
                action_type: ACTION_TYPE_EDIT,
                target: target.clone(),
                payload: ActionContentV1::edit(target.clone(), "edited text".to_string()).payload,
            },
        );
        messages.rebuild_actions_state();
        assert!(
            messages.is_edited(&target),
            "a pre-#443 stored edit must still be seen as an edit"
        );
        assert_eq!(
            messages.effective_text(&original).as_deref(),
            Some("edited text"),
            "a pre-#443 stored edit must still render its new text"
        );

        // --- a legacy REACTION (emoji -> bytes >= 0x80) must still render ---
        let mut messages = MessagesV1 {
            messages: vec![original.clone()],
            ..Default::default()
        };
        push_action(
            &mut messages,
            ActionContentV1 {
                action_type: ACTION_TYPE_REACTION,
                target: target.clone(),
                payload: ActionContentV1::reaction(target.clone(), "👍".to_string()).payload,
            },
        );
        messages.rebuild_actions_state();
        assert!(
            messages
                .actions_state
                .reactions
                .get(&target)
                .is_some_and(|r| r.contains_key("👍")),
            "a pre-#443 stored emoji reaction must still render"
        );

        // --- a legacy DELETE (empty payload) must still apply ---
        let mut messages = MessagesV1 {
            messages: vec![original.clone()],
            ..Default::default()
        };
        push_action(
            &mut messages,
            ActionContentV1 {
                action_type: ACTION_TYPE_DELETE,
                target: target.clone(),
                payload: Vec::new(),
            },
        );
        messages.rebuild_actions_state();
        assert!(
            messages.is_deleted(&target),
            "a pre-#443 stored delete must still apply"
        );
    }

    #[test]
    fn test_authorized_message_v1_debug() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let owner_id = MemberId(FastHash(0));
        let author_id = MemberId(FastHash(1));

        let message = create_test_message(owner_id, author_id);
        let authorized_message = AuthorizedMessageV1::new(message, &signing_key);

        let debug_output = format!("{:?}", authorized_message);
        assert!(debug_output.contains("AuthorizedMessage"));
        assert!(debug_output.contains("message"));
        assert!(debug_output.contains("signature"));
    }

    #[test]
    fn test_authorized_message_new_and_validate() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = signing_key.verifying_key();
        let owner_id = MemberId(FastHash(0));
        let author_id = MemberId(FastHash(1));

        let message = create_test_message(owner_id, author_id);
        let authorized_message = AuthorizedMessageV1::new(message.clone(), &signing_key);

        assert_eq!(authorized_message.message, message);
        assert!(authorized_message.validate(&verifying_key).is_ok());

        // Test with wrong key
        let wrong_key = SigningKey::generate(&mut OsRng).verifying_key();
        assert!(authorized_message.validate(&wrong_key).is_err());

        // Test with tampered message
        let mut tampered_message = authorized_message.clone();
        tampered_message.message.content = RoomMessageBody::public("Tampered content".to_string());
        assert!(tampered_message.validate(&verifying_key).is_err());
    }

    #[test]
    fn test_message_id() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let owner_id = MemberId(FastHash(0));
        let author_id = MemberId(FastHash(1));

        let message = create_test_message(owner_id, author_id);
        let authorized_message = AuthorizedMessageV1::new(message, &signing_key);

        let id1 = authorized_message.id();
        let id2 = authorized_message.id();

        assert_eq!(id1, id2);

        // Test that different messages have different IDs
        let message2 = create_test_message(owner_id, author_id);
        let authorized_message2 = AuthorizedMessageV1::new(message2, &signing_key);
        assert_ne!(authorized_message.id(), authorized_message2.id());
    }

    #[test]
    fn test_messages_verify() {
        // Generate a new signing key and its corresponding verifying key for the owner
        let owner_signing_key = SigningKey::generate(&mut OsRng);
        let owner_verifying_key = owner_signing_key.verifying_key();
        let owner_id = MemberId::from(&owner_verifying_key);

        // Generate a signing key for the author
        let author_signing_key = SigningKey::generate(&mut OsRng);
        let author_verifying_key = author_signing_key.verifying_key();
        let author_id = MemberId::from(&author_verifying_key);

        // Create a test message and authorize it with the author's signing key
        let message = create_test_message(owner_id, author_id);
        let authorized_message = AuthorizedMessageV1::new(message, &author_signing_key);

        // Create a Messages struct with the authorized message
        let messages = MessagesV1 {
            messages: vec![authorized_message],
            ..Default::default()
        };

        // Set up a parent room_state (ChatRoomState) with the author as a member
        let mut parent_state = ChatRoomStateV1::default();
        let author_member = crate::room_state::member::Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: author_verifying_key,
        };
        let authorized_author =
            crate::room_state::member::AuthorizedMember::new(author_member, &owner_signing_key);
        parent_state.members.members = vec![authorized_author];

        // Set up parameters for verification
        let parameters = ChatRoomParametersV1 {
            owner: owner_verifying_key,
        };

        // Verify that a valid message passes verification
        assert!(
            messages.verify(&parent_state, &parameters).is_ok(),
            "Valid messages should pass verification: {:?}",
            messages.verify(&parent_state, &parameters)
        );

        // Test with invalid signature
        let mut invalid_messages = messages.clone();
        invalid_messages.messages[0].signature = Signature::from_bytes(&[0; 64]); // Replace with an invalid signature
        assert!(
            invalid_messages.verify(&parent_state, &parameters).is_err(),
            "Messages with invalid signature should fail verification"
        );

        // Test with non-existent author
        let non_existent_author_id =
            MemberId::from(&SigningKey::generate(&mut OsRng).verifying_key());
        let invalid_message = create_test_message(owner_id, non_existent_author_id);
        let invalid_authorized_message =
            AuthorizedMessageV1::new(invalid_message, &author_signing_key);
        let invalid_messages = MessagesV1 {
            messages: vec![invalid_authorized_message],
            ..Default::default()
        };
        assert!(
            invalid_messages.verify(&parent_state, &parameters).is_err(),
            "Messages with non-existent author should fail verification"
        );
    }

    #[test]
    fn test_messages_summarize() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let owner_id = MemberId(FastHash(0));
        let author_id = MemberId(FastHash(1));

        let message1 = create_test_message(owner_id, author_id);
        let message2 = create_test_message(owner_id, author_id);

        let authorized_message1 = AuthorizedMessageV1::new(message1, &signing_key);
        let authorized_message2 = AuthorizedMessageV1::new(message2, &signing_key);

        let messages = MessagesV1 {
            messages: vec![authorized_message1.clone(), authorized_message2.clone()],
            ..Default::default()
        };

        let parent_state = ChatRoomStateV1::default();
        let parameters = ChatRoomParametersV1 {
            owner: signing_key.verifying_key(),
        };

        let summary = messages.summarize(&parent_state, &parameters);
        assert_eq!(summary.message_ids.len(), 2);
        assert!(summary.message_ids.contains(&authorized_message1.id()));
        assert!(summary.message_ids.contains(&authorized_message2.id()));
        // Two messages against the default cap of 100: plenty of room left.
        assert_eq!(summary.horizon, RetentionHorizon::Open);

        // Test empty messages
        let empty_messages = MessagesV1::default();
        let empty_summary = empty_messages.summarize(&parent_state, &parameters);
        assert!(empty_summary.message_ids.is_empty());
        assert_eq!(empty_summary.horizon, RetentionHorizon::Open);
    }

    #[test]
    fn test_messages_delta() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let owner_id = MemberId(FastHash(0));
        let author_id = MemberId(FastHash(1));

        // Use distinct timestamps to ensure unique message IDs
        let base = SystemTime::now();
        let message1 = MessageV1 {
            room_owner: owner_id,
            author: author_id,
            time: base.into(),
            content: RoomMessageBody::public("Message 1".to_string()),
        };
        let message2 = MessageV1 {
            room_owner: owner_id,
            author: author_id,
            time: (base + Duration::from_millis(1)).into(),
            content: RoomMessageBody::public("Message 2".to_string()),
        };
        let message3 = MessageV1 {
            room_owner: owner_id,
            author: author_id,
            time: (base + Duration::from_millis(2)).into(),
            content: RoomMessageBody::public("Message 3".to_string()),
        };

        let authorized_message1 = AuthorizedMessageV1::new(message1, &signing_key);
        let authorized_message2 = AuthorizedMessageV1::new(message2, &signing_key);
        let authorized_message3 = AuthorizedMessageV1::new(message3, &signing_key);

        let messages = MessagesV1 {
            messages: vec![
                authorized_message1.clone(),
                authorized_message2.clone(),
                authorized_message3.clone(),
            ],
            ..Default::default()
        };

        let parent_state = ChatRoomStateV1::default();
        let parameters = ChatRoomParametersV1 {
            owner: signing_key.verifying_key(),
        };

        // A receiver below its cap accepts anything, so these cases isolate the
        // id-set half of `delta` from the horizon half.
        let open_summary = |ids: &[MessageId]| MessagesSummary {
            message_ids: ids.iter().cloned().collect(),
            horizon: RetentionHorizon::Open,
            event_horizon: RetentionHorizon::Open,
        };

        // Test with partial old summary
        let old_summary = open_summary(&[authorized_message1.id(), authorized_message2.id()]);
        let delta = messages
            .delta(&parent_state, &parameters, &old_summary)
            .unwrap();
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0], authorized_message3);

        // Test with empty old summary
        let empty_summary = open_summary(&[]);
        let full_delta = messages
            .delta(&parent_state, &parameters, &empty_summary)
            .unwrap();
        assert_eq!(full_delta.len(), 3);
        assert_eq!(full_delta, messages.messages);

        // Test with full old summary (no changes)
        let full_summary = open_summary(&[
            authorized_message1.id(),
            authorized_message2.id(),
            authorized_message3.id(),
        ]);
        let no_delta = messages.delta(&parent_state, &parameters, &full_summary);
        assert!(no_delta.is_none());
    }

    #[test]
    fn test_messages_apply_delta() {
        use crate::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
        use crate::room_state::ChatRoomStateV1Delta;

        // Setup
        let owner_signing_key = SigningKey::generate(&mut OsRng);
        let owner_verifying_key = owner_signing_key.verifying_key();
        let owner_id = MemberId::from(&owner_verifying_key);

        let author_signing_key = SigningKey::generate(&mut OsRng);
        let author_verifying_key = author_signing_key.verifying_key();
        let author_id = MemberId::from(&author_verifying_key);

        // The `max_recent_messages` cap is a room rule applied by
        // `post_apply_cleanup`, so deltas are applied to the whole room. The
        // author is a member with a valid invitation, so cleanup keeps them
        // (as the author of the kept messages).
        let mut room = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: owner_id,
                    max_recent_messages: 3,
                    max_message_size: 100,
                    ..Configuration::default()
                },
                &owner_signing_key,
            ),
            ..Default::default()
        };
        room.members.members = vec![crate::room_state::member::AuthorizedMember::new(
            crate::room_state::member::Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: author_verifying_key,
            },
            &owner_signing_key,
        )];

        let parameters = ChatRoomParametersV1 {
            owner: owner_verifying_key,
        };

        // Create messages
        let create_message = |time: SystemTime| {
            let message = MessageV1 {
                room_owner: owner_id,
                author: author_id,
                time: time.into(),
                content: RoomMessageBody::public("Test message".to_string()),
            };
            AuthorizedMessageV1::new(message, &author_signing_key)
        };

        let now = SystemTime::now();
        let message1 = create_message(now - Duration::from_secs(3));
        let message2 = create_message(now - Duration::from_secs(2));
        let message3 = create_message(now - Duration::from_secs(1));
        let message4 = create_message(now);

        // Initial room_state with 2 messages
        room.recent_messages = MessagesV1 {
            messages: vec![message1.clone(), message2.clone()],
            ..Default::default()
        };

        // Apply delta with 2 new messages
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![message3.clone(), message4.clone()]),
            ..Default::default()
        };
        let parent = room.clone();
        assert!(room.apply_delta(&parent, &parameters, &Some(delta)).is_ok());
        let messages = &room.recent_messages;

        // Check results
        assert_eq!(
            messages.messages.len(),
            3,
            "Should have 3 messages after applying delta"
        );
        assert!(
            !messages.messages.contains(&message1),
            "Oldest message should be removed"
        );
        assert!(
            messages.messages.contains(&message2),
            "Second oldest message should be retained"
        );
        assert!(
            messages.messages.contains(&message3),
            "New message should be added"
        );
        assert!(
            messages.messages.contains(&message4),
            "Newest message should be added"
        );

        // Apply delta with an older message
        let old_message = create_message(now - Duration::from_secs(4));
        let delta = ChatRoomStateV1Delta {
            recent_messages: Some(vec![old_message.clone()]),
            ..Default::default()
        };
        let parent = room.clone();
        assert!(room.apply_delta(&parent, &parameters, &Some(delta)).is_ok());
        let messages = &room.recent_messages;

        // Check results
        assert_eq!(messages.messages.len(), 3, "Should still have 3 messages");
        assert!(
            !messages.messages.contains(&old_message),
            "Older message should not be added"
        );
        assert!(
            messages.messages.contains(&message2),
            "Message2 should be retained"
        );
        assert!(
            messages.messages.contains(&message3),
            "Message3 should be retained"
        );
        assert!(
            messages.messages.contains(&message4),
            "Newest message should be retained"
        );
    }

    #[test]
    fn test_oversized_message_filtered_by_apply_delta() {
        let owner_sk = SigningKey::generate(&mut OsRng);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);

        let author_sk = SigningKey::generate(&mut OsRng);
        let author_vk = author_sk.verifying_key();
        let author_id = MemberId::from(&author_vk);

        let mut parent_state = ChatRoomStateV1::default();
        parent_state.configuration.configuration.max_message_size = 50;
        parent_state.configuration.configuration.max_recent_messages = 10;
        parent_state.members.members = vec![crate::room_state::member::AuthorizedMember {
            member: crate::room_state::member::Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: author_vk,
            },
            signature: owner_sk.try_sign(&[0; 32]).unwrap(),
        }];

        let parameters = ChatRoomParametersV1 { owner: owner_vk };

        // Create a normal-sized message and an oversized message
        let small_msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: author_id,
                time: SystemTime::now().into(),
                content: RoomMessageBody::public("short".to_string()),
            },
            &author_sk,
        );
        let big_msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: author_id,
                time: SystemTime::now().into(),
                content: RoomMessageBody::public("x".repeat(100)),
            },
            &author_sk,
        );

        assert!(small_msg.message.content.content_len() <= 50);
        assert!(big_msg.message.content.content_len() > 50);

        let mut messages = MessagesV1::default();
        let delta = vec![small_msg.clone(), big_msg.clone()];
        assert!(messages
            .apply_delta(&parent_state, &parameters, &Some(delta))
            .is_ok());

        assert_eq!(
            messages.messages.len(),
            1,
            "Only small message should survive"
        );
        assert!(messages.messages.contains(&small_msg));
        assert!(
            !messages.messages.contains(&big_msg),
            "Oversized message should be filtered"
        );
    }

    #[test]
    fn test_message_author_preservation_across_users() {
        // Create two users
        let user1_sk = SigningKey::generate(&mut OsRng);
        let user1_vk = user1_sk.verifying_key();
        let user1_id = MemberId::from(&user1_vk);

        let user2_sk = SigningKey::generate(&mut OsRng);
        let user2_vk = user2_sk.verifying_key();
        let user2_id = MemberId::from(&user2_vk);

        let owner_sk = SigningKey::generate(&mut OsRng);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);

        println!("User1 ID: {}", user1_id);
        println!("User2 ID: {}", user2_id);
        println!("Owner ID: {}", owner_id);

        // Create messages from different users
        let msg1 = MessageV1 {
            room_owner: owner_id,
            author: user1_id,
            content: RoomMessageBody::public("Message from user1".to_string()),
            time: SystemTime::now().into(),
        };

        let msg2 = MessageV1 {
            room_owner: owner_id,
            author: user2_id,
            content: RoomMessageBody::public("Message from user2".to_string()),
            time: (SystemTime::now() + Duration::from_secs(1)).into(),
        };

        let auth_msg1 = AuthorizedMessageV1::new(msg1.clone(), &user1_sk);
        let auth_msg2 = AuthorizedMessageV1::new(msg2.clone(), &user2_sk);

        // Create a messages state with both messages
        let messages = MessagesV1 {
            messages: vec![auth_msg1.clone(), auth_msg2.clone()],
            ..Default::default()
        };

        // Verify authors are preserved
        assert_eq!(messages.messages.len(), 2);

        let stored_msg1 = &messages.messages[0];
        let stored_msg2 = &messages.messages[1];

        assert_eq!(
            stored_msg1.message.author, user1_id,
            "Message 1 author should be user1, but got {}",
            stored_msg1.message.author
        );
        assert_eq!(
            stored_msg2.message.author, user2_id,
            "Message 2 author should be user2, but got {}",
            stored_msg2.message.author
        );

        // Test that author IDs are different
        assert_ne!(user1_id, user2_id, "User IDs should be different");

        // Test Display implementation
        let user1_id_str = user1_id.to_string();
        let user2_id_str = user2_id.to_string();

        println!("User1 ID string: {}", user1_id_str);
        println!("User2 ID string: {}", user2_id_str);

        assert_ne!(
            user1_id_str, user2_id_str,
            "User ID strings should be different"
        );
    }

    #[test]
    fn test_edit_action() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = signing_key.verifying_key();
        let owner_id = MemberId::from(&verifying_key);
        let author_id = owner_id;

        // Create original message
        let original_msg = MessageV1 {
            room_owner: owner_id,
            author: author_id,
            time: SystemTime::now().into(),
            content: RoomMessageBody::public("Original content".to_string()),
        };
        let auth_original = AuthorizedMessageV1::new(original_msg, &signing_key);
        let original_id = auth_original.id();

        // Create edit action
        let edit_msg = MessageV1 {
            room_owner: owner_id,
            author: author_id,
            time: (SystemTime::now() + Duration::from_secs(1)).into(),
            content: RoomMessageBody::edit(original_id.clone(), "Edited content".to_string()),
        };
        let auth_edit = AuthorizedMessageV1::new(edit_msg, &signing_key);

        // Create messages state and rebuild
        let mut messages = MessagesV1 {
            messages: vec![auth_original.clone(), auth_edit],
            ..Default::default()
        };
        messages.rebuild_actions_state();

        // Verify edit was applied
        assert!(messages.is_edited(&original_id));
        let effective = messages.effective_text(&auth_original);
        assert_eq!(effective, Some("Edited content".to_string()));

        // Verify display_messages still shows the original message
        let display: Vec<_> = messages.display_messages().collect();
        assert_eq!(display.len(), 1);
    }

    #[test]
    fn test_edit_by_non_author_ignored() {
        let owner_sk = SigningKey::generate(&mut OsRng);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);

        let other_sk = SigningKey::generate(&mut OsRng);
        let other_id = MemberId::from(&other_sk.verifying_key());

        // Create message by owner
        let original_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: SystemTime::now().into(),
            content: RoomMessageBody::public("Original content".to_string()),
        };
        let auth_original = AuthorizedMessageV1::new(original_msg, &owner_sk);
        let original_id = auth_original.id();

        // Create edit action by OTHER user (should be ignored)
        let edit_msg = MessageV1 {
            room_owner: owner_id,
            author: other_id,
            time: (SystemTime::now() + Duration::from_secs(1)).into(),
            content: RoomMessageBody::edit(original_id.clone(), "Hacked content".to_string()),
        };
        let auth_edit = AuthorizedMessageV1::new(edit_msg, &other_sk);

        let mut messages = MessagesV1 {
            messages: vec![auth_original.clone(), auth_edit],
            ..Default::default()
        };
        messages.rebuild_actions_state();

        // Edit should be ignored - original content preserved
        assert!(!messages.is_edited(&original_id));
        let effective = messages.effective_text(&auth_original);
        assert_eq!(effective, Some("Original content".to_string()));
    }

    #[test]
    fn test_delete_action() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = signing_key.verifying_key();
        let owner_id = MemberId::from(&verifying_key);

        // Create original message
        let original_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: SystemTime::now().into(),
            content: RoomMessageBody::public("Will be deleted".to_string()),
        };
        let auth_original = AuthorizedMessageV1::new(original_msg, &signing_key);
        let original_id = auth_original.id();

        // Create delete action
        let delete_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: (SystemTime::now() + Duration::from_secs(1)).into(),
            content: RoomMessageBody::delete(original_id.clone()),
        };
        let auth_delete = AuthorizedMessageV1::new(delete_msg, &signing_key);

        let mut messages = MessagesV1 {
            messages: vec![auth_original, auth_delete],
            ..Default::default()
        };
        messages.rebuild_actions_state();

        // Verify message is deleted
        assert!(messages.is_deleted(&original_id));

        // Verify display_messages excludes deleted message
        let display: Vec<_> = messages.display_messages().collect();
        assert_eq!(display.len(), 0);
    }

    #[test]
    fn test_reaction_action() {
        let user1_sk = SigningKey::generate(&mut OsRng);
        let user1_id = MemberId::from(&user1_sk.verifying_key());

        let user2_sk = SigningKey::generate(&mut OsRng);
        let user2_id = MemberId::from(&user2_sk.verifying_key());

        let owner_id = user1_id;

        // Create original message
        let original_msg = MessageV1 {
            room_owner: owner_id,
            author: user1_id,
            time: SystemTime::now().into(),
            content: RoomMessageBody::public("React to me!".to_string()),
        };
        let auth_original = AuthorizedMessageV1::new(original_msg, &user1_sk);
        let original_id = auth_original.id();

        // Create reaction from user2
        let reaction_msg = MessageV1 {
            room_owner: owner_id,
            author: user2_id,
            time: (SystemTime::now() + Duration::from_secs(1)).into(),
            content: RoomMessageBody::reaction(original_id.clone(), "👍".to_string()),
        };
        let auth_reaction = AuthorizedMessageV1::new(reaction_msg, &user2_sk);

        // Create another reaction from user1
        let reaction_msg2 = MessageV1 {
            room_owner: owner_id,
            author: user1_id,
            time: (SystemTime::now() + Duration::from_secs(2)).into(),
            content: RoomMessageBody::reaction(original_id.clone(), "👍".to_string()),
        };
        let auth_reaction2 = AuthorizedMessageV1::new(reaction_msg2, &user1_sk);

        let mut messages = MessagesV1 {
            messages: vec![auth_original, auth_reaction, auth_reaction2],
            ..Default::default()
        };
        messages.rebuild_actions_state();

        // Verify reactions
        let reactions = messages.reactions(&original_id).unwrap();
        let thumbs_up = reactions.get("👍").unwrap();
        assert_eq!(thumbs_up.len(), 2);
        assert!(thumbs_up.contains(&user1_id));
        assert!(thumbs_up.contains(&user2_id));
    }

    #[test]
    fn test_remove_reaction_action() {
        let user_sk = SigningKey::generate(&mut OsRng);
        let user_id = MemberId::from(&user_sk.verifying_key());
        let owner_id = user_id;

        // Create original message
        let original_msg = MessageV1 {
            room_owner: owner_id,
            author: user_id,
            time: SystemTime::now().into(),
            content: RoomMessageBody::public("Test message".to_string()),
        };
        let auth_original = AuthorizedMessageV1::new(original_msg, &user_sk);
        let original_id = auth_original.id();

        // Add reaction
        let reaction_msg = MessageV1 {
            room_owner: owner_id,
            author: user_id,
            time: (SystemTime::now() + Duration::from_secs(1)).into(),
            content: RoomMessageBody::reaction(original_id.clone(), "❤️".to_string()),
        };
        let auth_reaction = AuthorizedMessageV1::new(reaction_msg, &user_sk);

        // Remove reaction
        let remove_msg = MessageV1 {
            room_owner: owner_id,
            author: user_id,
            time: (SystemTime::now() + Duration::from_secs(2)).into(),
            content: RoomMessageBody::remove_reaction(original_id.clone(), "❤️".to_string()),
        };
        let auth_remove = AuthorizedMessageV1::new(remove_msg, &user_sk);

        let mut messages = MessagesV1 {
            messages: vec![auth_original, auth_reaction, auth_remove],
            ..Default::default()
        };
        messages.rebuild_actions_state();

        // Verify reaction was removed
        assert!(messages.reactions(&original_id).is_none());
    }

    /// Swapping one reaction for another emits remove(old) + add(new) as a
    /// PAIR, and since freenet/river#512 removed the delegate round-trip that
    /// used to separate them, both are stamped from the same `Date.now()` —
    /// so they now essentially always share a millisecond. `MessageOrderKey`
    /// then breaks the tie by message id, which is a signature hash: the
    /// replay order is effectively random and differs between peers.
    ///
    /// That is only safe because `ACTION_TYPE_REMOVE_REACTION` is scoped to
    /// its own emoji, so the two actions touch disjoint map keys and commute.
    /// If `remove_reaction` is ever widened to "clear this actor's reaction on
    /// this target" — the natural reading of the one-reaction-per-user rule
    /// the UI enforces client-side — a reaction swap starts silently
    /// no-opping about half the time, on a hash comparison. This is what says
    /// so.
    #[test]
    fn a_same_millisecond_reaction_swap_converges_either_way() {
        let user_sk = SigningKey::generate(&mut OsRng);
        let user_id = MemberId::from(&user_sk.verifying_key());
        let owner_id = user_id;

        let original = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner_id,
                author: user_id,
                time: SystemTime::UNIX_EPOCH.into(),
                content: RoomMessageBody::public("React to me!".to_string()),
            },
            &user_sk,
        );
        let target = original.id();

        let react = |emoji: &str, remove: bool, time: SystemTime| {
            let content = if remove {
                RoomMessageBody::remove_reaction(target.clone(), emoji.to_string())
            } else {
                RoomMessageBody::reaction(target.clone(), emoji.to_string())
            };
            AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: owner_id,
                    author: user_id,
                    time: time.into(),
                    content,
                },
                &user_sk,
            )
        };

        let first = react("👍", false, SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        // The swap pair: identical timestamps, as the UI now produces them.
        let swap_at = SystemTime::UNIX_EPOCH + Duration::from_secs(2);
        let remove_old = react("👍", true, swap_at);
        let add_new = react("❤️", false, swap_at);

        for (label, pair) in [
            ("remove first", vec![remove_old.clone(), add_new.clone()]),
            ("add first", vec![add_new, remove_old]),
        ] {
            let mut messages = MessagesV1 {
                messages: [vec![original.clone(), first.clone()], pair].concat(),
                ..Default::default()
            };
            let replay_order: Vec<_> = messages.messages.iter().map(|m| m.id()).collect();
            messages.rebuild_actions_state();
            // Premise: the replay really is in vector order, so the two
            // iterations of this loop exercise two DIFFERENT orders. If a
            // future refactor sorts inside `rebuild_actions_state`, this test
            // would otherwise degenerate into running one order twice and
            // stay green.
            assert_eq!(
                messages.messages.iter().map(|m| m.id()).collect::<Vec<_>>(),
                replay_order,
                "{label}: rebuild_actions_state must replay in vector order"
            );

            let reactions = messages
                .reactions(&target)
                .unwrap_or_else(|| panic!("{label}: the swapped-in reaction must survive"));
            assert_eq!(
                reactions.get("❤️").map(|r| r.as_slice()),
                Some([user_id].as_slice()),
                "{label}: the new reaction must be present"
            );
            assert!(
                !reactions.contains_key("👍"),
                "{label}: the old reaction must be gone"
            );
        }
    }

    #[test]
    fn test_action_on_deleted_message_ignored() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = signing_key.verifying_key();
        let owner_id = MemberId::from(&verifying_key);

        // Create original message
        let original_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: SystemTime::now().into(),
            content: RoomMessageBody::public("Will be deleted".to_string()),
        };
        let auth_original = AuthorizedMessageV1::new(original_msg, &signing_key);
        let original_id = auth_original.id();

        // Delete it
        let delete_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: (SystemTime::now() + Duration::from_secs(1)).into(),
            content: RoomMessageBody::delete(original_id.clone()),
        };
        let auth_delete = AuthorizedMessageV1::new(delete_msg, &signing_key);

        // Try to edit deleted message (should be ignored)
        let edit_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: (SystemTime::now() + Duration::from_secs(2)).into(),
            content: RoomMessageBody::edit(original_id.clone(), "Too late!".to_string()),
        };
        let auth_edit = AuthorizedMessageV1::new(edit_msg, &signing_key);

        let mut messages = MessagesV1 {
            messages: vec![auth_original, auth_delete, auth_edit],
            ..Default::default()
        };
        messages.rebuild_actions_state();

        // Message should be deleted, edit should be ignored
        assert!(messages.is_deleted(&original_id));
        assert!(!messages.is_edited(&original_id));
    }

    #[test]
    fn test_display_messages_filters_actions() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = signing_key.verifying_key();
        let owner_id = MemberId::from(&verifying_key);

        // Create regular message
        let msg1 = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: SystemTime::now().into(),
            content: RoomMessageBody::public("Hello".to_string()),
        };
        let auth_msg1 = AuthorizedMessageV1::new(msg1, &signing_key);
        let msg1_id = auth_msg1.id();

        // Create reaction (action message)
        let reaction_msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: (SystemTime::now() + Duration::from_secs(1)).into(),
            content: RoomMessageBody::reaction(msg1_id, "👍".to_string()),
        };
        let auth_reaction = AuthorizedMessageV1::new(reaction_msg, &signing_key);

        // Create another regular message
        let msg2 = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: (SystemTime::now() + Duration::from_secs(2)).into(),
            content: RoomMessageBody::public("World".to_string()),
        };
        let auth_msg2 = AuthorizedMessageV1::new(msg2, &signing_key);

        let mut messages = MessagesV1 {
            messages: vec![auth_msg1, auth_reaction, auth_msg2],
            ..Default::default()
        };
        messages.rebuild_actions_state();

        // display_messages should only return regular messages, not actions
        let display: Vec<_> = messages.display_messages().collect();
        assert_eq!(display.len(), 2);
        assert_eq!(
            display[0].message.content.as_public_string(),
            Some("Hello".to_string())
        );
        assert_eq!(
            display[1].message.content.as_public_string(),
            Some("World".to_string())
        );
    }
}

#[cfg(test)]
mod measure_tests {
    use super::*;

    /// Text samples crossing CBOR length-prefix boundaries (23/24, 255/256
    /// bytes) and mixing multi-byte UTF-8 (the HostFat report: chars < limit
    /// but encoded bytes > limit).
    fn samples() -> Vec<String> {
        vec![
            String::new(),
            "a".to_string(),
            "a".repeat(23),
            "a".repeat(24),
            "a".repeat(255),
            "a".repeat(256),
            "a".repeat(997),
            "a".repeat(998),
            "a".repeat(1000),
            "é".repeat(400),  // 800 bytes, 400 chars
            "🎉".repeat(200), // 800 bytes, 200 chars
            format!("{}é🎉", "a".repeat(990)),
        ]
    }

    fn target_id() -> MessageId {
        MessageId(FastHash(0x1234_5678_9abc_def0_u64 as i64))
    }

    #[test]
    fn measure_text_matches_public_body() {
        for text in samples() {
            let body = RoomMessageBody::public(text.clone());
            assert_eq!(
                RoomMessageBody::measure_text(&text, false),
                body.content_len(),
                "text bytes={} chars={}",
                text.len(),
                text.chars().count()
            );
        }
    }

    #[test]
    fn measure_reply_matches_reply_body() {
        let previews = ["", "short", &"préview🎉 ".repeat(10)];
        let authors = ["", "Alice", "HöstFat"];
        for text in samples() {
            for preview in previews {
                for author in authors {
                    let body = RoomMessageBody::reply(
                        text.clone(),
                        target_id(),
                        author.to_string(),
                        preview.to_string(),
                    );
                    assert_eq!(
                        RoomMessageBody::measure_reply(&text, target_id(), author, preview, false),
                        body.content_len(),
                        "text bytes={} author={:?} preview bytes={}",
                        text.len(),
                        author,
                        preview.len()
                    );
                }
            }
        }
    }

    #[test]
    fn measure_edit_matches_edit_body() {
        for text in samples() {
            let body = RoomMessageBody::edit(target_id(), text.clone());
            let measured = RoomMessageBody::measure_edit(target_id(), &text, false);
            assert_eq!(measured, body.content_len(), "text bytes={}", text.len());

            // Consistency alone let freenet/river#443 hide here for months:
            // this loop happily accepted a 1000-char edit measuring ~2070
            // bytes because it only compared the measure against the body.
            // Also assert MAGNITUDE, across every sample — which covers the
            // multi-byte UTF-8 and CBOR length-prefix boundary cases that the
            // ASCII-only #443 pins do not.
            assert!(
                measured <= text.len() + 80,
                "edit overhead must be a small constant: {measured} bytes for {} text bytes",
                text.len()
            );
        }
    }

    /// Pins the bug class this API exists to prevent: raw text within the
    /// default 1000-byte limit whose ENCODED content exceeds it. The old UI
    /// gate compared `text.len()` and let these through; the contract then
    /// silently pruned them ("a message was lost").
    #[test]
    fn raw_text_gate_undercounts_encoded_size() {
        let max = 1000;
        let text = "a".repeat(998); // 998 chars -> 1007 encoded (raw + 9)
        assert!(text.len() <= max);
        assert!(RoomMessageBody::measure_text(&text, false) > max);

        // A reply blows the budget far earlier because of embedded metadata.
        let reply_text = "a".repeat(900);
        assert!(reply_text.len() <= max);
        assert!(
            RoomMessageBody::measure_reply(
                &reply_text,
                target_id(),
                "Alice",
                &"p".repeat(100),
                false
            ) > max
        );
    }

    /// Regression pin for freenet/river#443 at the level the UI gate uses.
    ///
    /// `ActionContentV1::payload` used to serialize as a CBOR array of
    /// integers, costing ~2.1 bytes per ASCII character against a plain
    /// message's ~1.01. Against the default 1000-byte limit that capped edits
    /// at ~467 characters while sends allowed ~991, so a message could be sent
    /// and then never edited.
    ///
    /// The fix makes edit cost **proportional-parity** with send: the overhead
    /// is now a small CONSTANT (CBOR framing for `action_type` / `target` /
    /// the nested `EditPayload`), not a per-character multiplier. This test
    /// pins that property, which is the one that actually prevents the bug
    /// class from scaling with message length.
    ///
    /// NOTE: a residual constant gap remains — see
    /// `edit_overhead_over_send_is_a_small_constant`. It is ~54 bytes, so the
    /// longest editable message (~946 chars) is still slightly shorter than
    /// the longest sendable one (~991). Closing that fully would mean either
    /// shrinking the send budget or another wire-format change, so it is
    /// deliberately left as a documented, bounded residual rather than
    /// silently fixed here.
    #[test]
    fn edit_cost_is_not_proportional_to_length() {
        for n in [100usize, 400, 900] {
            let text = "a".repeat(n);
            let overhead = RoomMessageBody::measure_edit(target_id(), &text, false) - n;
            assert!(
                overhead < 80,
                "edit overhead must be a small constant, got {overhead} bytes for {n} chars"
            );
        }

        // The concrete user-facing win: a 900-char edit now fits the default
        // budget (it measured ~1866 bytes before the fix).
        let text = "a".repeat(900);
        assert!(RoomMessageBody::measure_edit(target_id(), &text, false) <= 1000);

        // NOTE: deliberately no `private - public == ENCRYPTION_TAG_OVERHEAD`
        // assertion here — both sides funnel through `with_encryption_overhead`,
        // so it holds by construction for ANY encoding and would inflate this
        // test's apparent coverage. The real pin is
        // `private_bodies::measure_edit_matches_private_body`, which compares
        // against an actually-encrypted body.
    }

    /// Pins the RESIDUAL of freenet/river#443 so it cannot silently grow back
    /// into a proportional cost. An edit of the same text costs a bounded
    /// constant more than sending it; if this constant creeps up, the
    /// send-but-cannot-edit window widens again.
    #[test]
    fn edit_overhead_over_send_is_a_small_constant() {
        let mut overheads = vec![];
        for n in [10usize, 100, 500, 900] {
            let text = "a".repeat(n);
            let send = RoomMessageBody::measure_text(&text, false);
            let edit = RoomMessageBody::measure_edit(target_id(), &text, false);
            assert!(
                edit > send,
                "an edit carries strictly more framing than a send"
            );
            overheads.push(edit - send);
        }

        let max_overhead = *overheads.iter().max().expect("non-empty");
        assert!(
            max_overhead <= 60,
            "edit-over-send overhead must stay a small constant, got {overheads:?}"
        );
        // Constant, not growing with length: spread across sizes stays tight.
        let min_overhead = *overheads.iter().min().expect("non-empty");
        assert!(
            max_overhead - min_overhead <= 4,
            "edit-over-send overhead must not scale with length, got {overheads:?}"
        );
    }

    #[cfg(feature = "ecies-randomized")]
    mod private_bodies {
        use super::*;
        // Only these tests use the content-type constants, so they are imported
        // here rather than in the parent module — otherwise they are dead
        // imports whenever `ecies-randomized` is off, which is the default.
        use crate::ecies::encrypt_with_symmetric_key;
        use crate::room_state::content::{
            CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT, REPLY_CONTENT_VERSION, TEXT_CONTENT_VERSION,
        };

        const SECRET: [u8; 32] = [7u8; 32];

        #[test]
        fn measure_text_matches_private_body() {
            for text in samples() {
                let content_bytes =
                    crate::room_state::content::TextContentV1::new(text.clone()).encode();
                let (ciphertext, nonce) = encrypt_with_symmetric_key(&SECRET, &content_bytes);
                let body = RoomMessageBody::private(
                    CONTENT_TYPE_TEXT,
                    TEXT_CONTENT_VERSION,
                    ciphertext,
                    nonce,
                    1,
                );
                assert_eq!(
                    RoomMessageBody::measure_text(&text, true),
                    body.content_len(),
                    "text bytes={}",
                    text.len()
                );
            }
        }

        #[test]
        fn measure_reply_matches_private_body() {
            for text in samples() {
                let reply = crate::room_state::content::ReplyContentV1::new(
                    text.clone(),
                    target_id(),
                    "Alice".to_string(),
                    "some preview".to_string(),
                );
                let (ciphertext, nonce) = encrypt_with_symmetric_key(&SECRET, &reply.encode());
                let body = RoomMessageBody::private(
                    CONTENT_TYPE_REPLY,
                    REPLY_CONTENT_VERSION,
                    ciphertext,
                    nonce,
                    1,
                );
                assert_eq!(
                    RoomMessageBody::measure_reply(
                        &text,
                        target_id(),
                        "Alice",
                        "some preview",
                        true
                    ),
                    body.content_len(),
                    "text bytes={}",
                    text.len()
                );
            }
        }

        #[test]
        fn measure_edit_matches_private_body() {
            for text in samples() {
                let action =
                    crate::room_state::content::ActionContentV1::edit(target_id(), text.clone());
                let (ciphertext, nonce) = encrypt_with_symmetric_key(&SECRET, &action.encode());
                let body = RoomMessageBody::private_action(ciphertext, nonce, 1);
                assert_eq!(
                    RoomMessageBody::measure_edit(target_id(), &text, true),
                    body.content_len(),
                    "text bytes={}",
                    text.len()
                );
            }
        }
    }
}
