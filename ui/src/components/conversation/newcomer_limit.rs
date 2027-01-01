//! Explaining the newcomer message limit (freenet/river#1119).
//!
//! In an open-admission room a newcomer (a provisional member, no invitation)
//! keeps at most their newest few messages (at most
//! [`PROVISIONAL_MESSAGES_PER_AUTHOR`], fewer when the room's newcomer allowance
//! is lower) until a member sponsors them. The room enforces that when it
//! applies one of the newcomer's own actions, and the oldest message simply
//! leaves the list. This module says so, in two places near the composer, to
//! provisional members only:
//!
//! * a one-line note;
//! * a line for each of this device's own messages the room dropped for that
//!   reason, so it does not vanish unexplained.
//!
//! The wording says what the room does now ("No longer kept in the room") and
//! makes no promise either way about the message: observed in the River Lobby,
//! a sponsored newcomer's dropped messages came back, but convergence normally
//! keeps the capped set, so either can happen.
//!
//! The cap counts every action the author makes (a message, an edit, a delete, a
//! reaction), so any of them can push an older message out. Which messages left
//! is known exactly where this device applies its own action
//! (`outbox_commit::apply_entry`): the author's own live messages before and
//! after that one apply, while the author is a provisional member and ends at or
//! under their allowance. The one other thing that removes a message at that
//! moment is a full history window rolling off the oldest, which can look the
//! same for an author at or under the allowance; that is accepted. A message
//! dropped before this session, or by an apply on another device, is not shown.

use super::outbox::OUTBOX;
use crate::components::app::ROOMS;
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::configuration::Configuration;
use river_core::room_state::member::MemberId;
use river_core::room_state::message::{MessageId, MessagesV1};
use river_core::room_state::provisional::PROVISIONAL_MESSAGES_PER_AUTHOR;
use std::collections::{HashMap, HashSet};

/// How many messages a newcomer keeps under `config`, `None` when the room has
/// no open-admission policy: the room's newcomer quota
/// (`PublicRoomPolicy::quota`, which includes the half of the history window),
/// never more than one author keeps. It can be 0 in a tiny window, where
/// nobody can post as a newcomer.
pub(crate) fn allowance(config: &Configuration) -> Option<usize> {
    config.public_admission.as_ref().map(|p| {
        p.quota(config.max_recent_messages)
            .min(PROVISIONAL_MESSAGES_PER_AUTHOR)
    })
}

fn messages_phrase(n: usize) -> String {
    if n == 1 {
        "latest message".to_string()
    } else {
        format!("{n} latest messages")
    }
}

/// The note under which a newcomer writes.
pub(crate) fn newcomer_note(allowance: usize) -> String {
    if allowance == 0 {
        return "This room keeps no messages from newcomers until a member sponsors them."
            .to_string();
    }
    format!(
        "Newcomers keep their {} until a member sponsors them.",
        messages_phrase(allowance)
    )
}

/// What sponsoring is, for the newcomer: who can do it, how, and what changes.
/// Shown under the note. The desktop app says the same
/// (`apps/river-app/src/rooms/outbox.rs`, `SPONSOR_EXPLAINER`).
pub(crate) const SPONSOR_EXPLAINER: &str = "A member can sponsor you in the members panel or by clicking the \"new\" tag next to your name. Once sponsored, you can post freely, invite people and back up your identity.";

/// The line above the composer when the next send would drop a message.
pub(crate) const SEND_WARNING: &str = "Sending this will remove your oldest message.";

/// Eviction warnings for reactions and message deletions.
pub(crate) const REACT_WARNING: &str = "Reacting will remove your oldest message.";
pub(crate) const UNREACT_WARNING: &str = "Removing your reaction will remove your oldest message.";
pub(crate) const REACT_SWAP_WARNING: &str =
    "Changing your reaction will remove your oldest message.";
pub(crate) const REACT_CHANGE_OR_REMOVE_WARNING: &str =
    "Changing or removing your reaction will remove your oldest message.";
pub(crate) const DELETE_WARNING: &str = "Deleting this will also remove your oldest message.";
pub(crate) const EDIT_WARNING: &str = "Editing this will remove your oldest message.";
pub(crate) const EDIT_SELF_WARNING: &str = "Editing this will remove this message.";
pub(crate) const EDIT_SELF_AND_OTHER_WARNING: &str =
    "Editing this will remove this message and another.";

/// Allowance, ordered record visibility flags (`true` for visible non-event text),
/// and held message indices for a provisional newcomer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct NewcomerEviction {
    pub(crate) allowance: usize,
    pub(crate) records: Vec<bool>,
    pub(crate) key_indices: HashMap<MessageId, usize>,
}

impl NewcomerEviction {
    pub(crate) fn reaction_warning(
        &self,
        has_existing: bool,
        same_emoji: bool,
    ) -> Option<&'static str> {
        reaction_warning(self.allowance, &self.records, has_existing, same_emoji)
    }

    pub(crate) fn reaction_picker_warning(&self, has_existing: bool) -> Option<&'static str> {
        reaction_picker_warning(self.allowance, &self.records, has_existing)
    }

    /// Aggregate chip-bar warning across all chips on a message row (touch devices).
    pub(crate) fn chip_bar_warning<I>(
        &self,
        has_existing: bool,
        chip_is_mine: I,
    ) -> Option<&'static str>
    where
        I: IntoIterator<Item = bool>,
    {
        let mut warning: Option<&'static str> = None;
        for mine in chip_is_mine {
            if let Some(w) = self.reaction_warning(has_existing, mine) {
                warning = Some(match warning {
                    None => w,
                    Some(prev) if prev == w => prev,
                    Some(_) => REACT_CHANGE_OR_REMOVE_WARNING,
                });
            }
        }
        warning
    }

    pub(crate) fn delete_warning(&self, id: &MessageId) -> Option<&'static str> {
        let idx = self.key_indices.get(id).copied();
        delete_would_drop(self.allowance, &self.records, idx).then_some(DELETE_WARNING)
    }

    pub(crate) fn edit_warning(&self, id: &MessageId) -> Option<&'static str> {
        let idx = self.key_indices.get(id).copied();
        edit_warning(self.allowance, &self.records, idx)
    }
}

/// Whether adding `added` records of the newcomer's own would evict at least one
/// visible text message (`true` in `records`, oldest first).
pub(crate) fn records_would_drop(allowance: usize, records: &[bool], added: usize) -> bool {
    if allowance == 0 || added == 0 {
        return false;
    }
    let evicted = (records.len() + added).saturating_sub(allowance);
    records[..evicted.min(records.len())].iter().any(|v| *v)
}

/// Exact eviction warning for a single reaction button or chip.
pub(crate) fn reaction_warning(
    allowance: usize,
    records: &[bool],
    has_existing: bool,
    same_emoji: bool,
) -> Option<&'static str> {
    let (added, msg) = match (has_existing, same_emoji) {
        (false, _) => (1, REACT_WARNING),
        (true, true) => (1, UNREACT_WARNING),
        (true, false) => (2, REACT_SWAP_WARNING),
    };
    records_would_drop(allowance, records, added).then_some(msg)
}

/// Banner warning for an open reaction palette (desktop picker or mobile sheet).
pub(crate) fn reaction_picker_warning(
    allowance: usize,
    records: &[bool],
    has_existing: bool,
) -> Option<&'static str> {
    if !has_existing {
        return records_would_drop(allowance, records, 1).then_some(REACT_WARNING);
    }
    if records_would_drop(allowance, records, 1) {
        Some(REACT_CHANGE_OR_REMOVE_WARNING)
    } else if records_would_drop(allowance, records, 2) {
        Some(REACT_SWAP_WARNING)
    } else {
        None
    }
}

/// Whether deleting the record at `delete_index` (if held) would also evict another
/// visible message of the newcomer's.
pub(crate) fn delete_would_drop(
    allowance: usize,
    records: &[bool],
    delete_index: Option<usize>,
) -> bool {
    if allowance == 0 {
        return false;
    }
    let evicted = (records.len() + 1).saturating_sub(allowance);
    records[..evicted.min(records.len())]
        .iter()
        .enumerate()
        .any(|(i, v)| *v && Some(i) != delete_index)
}

/// Eviction warning for editing the record at `edit_index` (if held).
pub(crate) fn edit_warning(
    allowance: usize,
    records: &[bool],
    edit_index: Option<usize>,
) -> Option<&'static str> {
    if allowance == 0 {
        return None;
    }
    let evicted = (records.len() + 1)
        .saturating_sub(allowance)
        .min(records.len());
    let evicts_self = edit_index.is_some_and(|idx| idx < evicted && records[idx]);
    let evicts_other = records[..evicted]
        .iter()
        .enumerate()
        .any(|(i, v)| *v && Some(i) != edit_index);
    match (evicts_self, evicts_other) {
        (false, false) => None,
        (false, true) => Some(EDIT_WARNING),
        (true, false) => Some(EDIT_SELF_WARNING),
        (true, true) => Some(EDIT_SELF_AND_OTHER_WARNING),
    }
}

/// What this device has signed, or is signing, that the room does not hold yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingOwn {
    /// Each record in the order made, `true` for a visible text message.
    pub(crate) records: Vec<bool>,
    /// The messages its deletes remove: the conversation hides them already.
    pub(crate) deleting: HashSet<MessageId>,
}

impl PendingOwn {
    pub(super) fn read(
        outbox: &super::outbox::Outbox,
        room: &VerifyingKey,
        author: &VerifyingKey,
    ) -> Self {
        Self {
            records: outbox.pending_records(room, author),
            deleting: deletes_and_edits(&outbox.pending_effects(room, author)).0,
        }
    }
}

/// `me`'s records as the room will hold them once `pending` lands: those in
/// `messages`, oldest first by the room's own order, then the pending ones,
/// trimmed to the newest `allowance` as the room trims them. What the pending
/// records push out is already lost, so no later action is blamed for it. Each is
/// `true` when it is a visible text message, which one being deleted is not.
pub(crate) fn own_eviction_of(
    allowance: usize,
    messages: &MessagesV1,
    me: MemberId,
    pending: &PendingOwn,
) -> NewcomerEviction {
    let mut held: Vec<_> = messages
        .messages
        .iter()
        .filter(|m| m.message.author == me)
        .collect();
    held.sort_by_key(|m| m.order_key());
    let mut records = Vec::with_capacity(held.len() + pending.records.len());
    let mut key_indices = HashMap::new();
    for (idx, m) in held.into_iter().enumerate() {
        let id = m.id();
        // An event (`join_event`, etc.) is not a visible text message and must not
        // trigger eviction warnings. The room keeps none by a newcomer.
        let visible = !m.message.content.is_action()
            && !m.message.content.is_event()
            && !messages.is_deleted(&id)
            && !pending.deleting.contains(&id);
        if visible {
            key_indices.insert(id, idx);
        }
        records.push(visible);
    }
    records.extend_from_slice(&pending.records);
    let trimmed = records.len().saturating_sub(allowance);
    records.drain(..trimmed);
    key_indices.retain(|_, idx| match idx.checked_sub(trimmed) {
        Some(kept) => {
            *idx = kept;
            true
        }
        None => false,
    });
    NewcomerEviction {
        allowance,
        records,
        key_indices,
    }
}

/// Whether the newcomer's next send would make the room drop a message they can
/// see. `records` are the author's records the room holds or is about to hold
/// (sent, not yet applied), oldest first, each `true` when it is a visible text
/// message and `false` for any other record: a reaction, an edit, a delete, a
/// message already deleted. The room counts every record but an event (it keeps
/// none by a newcomer) toward the allowance and trims the author's OLDEST ones (`ProvisionalScan::take`, which
/// keeps the newest by `(time, id)`), so one more record evicts the oldest
/// `records.len() + 1 - allowance`. An allowance of 0 keeps nothing from
/// newcomers, so there is no oldest message to name. The desktop app runs the
/// same cases (`newcomer-warning-vectors.json`).
pub(crate) fn send_would_drop(allowance: usize, records: &[bool]) -> bool {
    records_would_drop(allowance, records, 1)
}

/// For a provisional newcomer who can currently participate in `room_data`,
/// their allowance, held records, and held message indices including pending
/// outbox records for this device.
pub(super) fn provisional_records(
    room_key: &VerifyingKey,
    room_data: &crate::room_data::RoomData,
    outbox: Option<&super::outbox::Outbox>,
) -> Option<NewcomerEviction> {
    if !room_data.is_self_provisional()
        || room_data.can_participate().is_err()
        || room_data.missing_room_secret()
    {
        return None;
    }
    let allowance_now = allowance(&room_data.room_state.configuration.configuration)?;
    let me = room_data.self_member_id()?;
    let pending = match (outbox, room_data.self_verifying_key()) {
        (Some(outbox), Some(author)) => PendingOwn::read(outbox, room_key, &author),
        _ => PendingOwn::default(),
    };
    Some(own_eviction_of(
        allowance_now,
        &room_data.room_state.recent_messages,
        me,
        &pending,
    ))
}

/// Eviction warning shown in the delete confirmation modal when deleting
/// `message_id` as a provisional newcomer would also evict another visible
/// message of theirs.
#[component]
pub(super) fn DeleteEvictionWarning(room: VerifyingKey, message_id: MessageId) -> Element {
    crate::util::signal_guard::anchor();
    let warn = match ROOMS.try_read() {
        Ok(rooms) => match rooms.map.get(&room) {
            Some(r) if r.is_self_provisional() => {
                let outbox = match OUTBOX.try_read() {
                    Ok(outbox) => Some(outbox),
                    Err(_) => {
                        crate::util::signal_guard::schedule_nudge();
                        None
                    }
                };
                provisional_records(&room, r, outbox.as_deref())
                    .and_then(|ev| ev.delete_warning(&message_id))
            }
            _ => None,
        },
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            None
        }
    };
    let Some(warn) = warn else {
        return rsx! {};
    };
    rsx! {
        p {
            "data-testid": "delete-eviction-warning",
            class: "text-warning-text text-[13px] font-medium mb-4",
            "{warn}"
        }
    }
}

/// Shown beside a message of the reader's own that the room no longer keeps.
pub(crate) fn dropped_line(allowance: usize) -> String {
    let keep = if allowance == 0 {
        "no messages".to_string()
    } else if allowance == 1 {
        "1 message".to_string()
    } else {
        format!("{allowance} messages")
    };
    format!("No longer kept in the room (newcomers keep {keep} until a member sponsors them).")
}

/// How many dropped messages are kept for a room (the newest).
pub(crate) const KEEP_DROPPED: usize = 5;

/// A message of the reader's own the room dropped, by id so the marker can go
/// when the message is back.
pub(crate) type OwnMessage = (MessageId, String);

/// The reader's own messages the room dropped for the newcomer cap this
/// session, per room, oldest first. Memory only.
pub(crate) static NEWCOMER_DROPPED: GlobalSignal<HashMap<VerifyingKey, Vec<OwnMessage>>> =
    Global::new(HashMap::new);

/// The author's live text messages: not actions, not soft-deleted, with the
/// text as it reads now (edits applied).
pub(crate) fn own_live_messages(messages: &MessagesV1, me: MemberId) -> Vec<OwnMessage> {
    messages
        .messages
        .iter()
        .filter(|m| m.message.author == me)
        .filter(|m| !m.message.content.is_action() && !messages.is_deleted(&m.id()))
        .filter_map(|m| Some((m.id(), messages.effective_text(m)?)))
        .collect()
}

/// Every message id by the author the room holds, actions and deleted
/// messages included: that is what the newcomer cap counts.
pub(crate) fn own_message_ids(messages: &MessagesV1, me: MemberId) -> HashSet<MessageId> {
    messages
        .messages
        .iter()
        .filter(|m| m.message.author == me)
        .map(|m| m.id())
        .collect()
}

/// The messages one of the author's own applies dropped for the cap: only for a
/// provisional member, and only those held `before` that are not held `after`
/// while the author holds no more than their `allowance` (so the author is at
/// the cap, which is when the cap is what removes a message).
pub(crate) fn tracked_drops(
    is_provisional: bool,
    allowance: Option<usize>,
    before: &[OwnMessage],
    after_ids: &HashSet<MessageId>,
) -> Vec<OwnMessage> {
    let Some(allowance) = allowance else {
        return Vec::new();
    };
    if !is_provisional || after_ids.len() > allowance {
        return Vec::new();
    }
    before
        .iter()
        .filter(|(id, _)| !after_ids.contains(id))
        .cloned()
        .collect()
}

/// The messages an entry's effects delete, and the new text of those they edit.
pub(crate) fn deletes_and_edits(
    effects: &[super::outbox::PendingEffect],
) -> (HashSet<MessageId>, HashMap<MessageId, String>) {
    use super::outbox::PendingEffect;
    let mut deletes = HashSet::new();
    let mut edits = HashMap::new();
    for effect in effects {
        match effect {
            PendingEffect::Delete { target } => {
                deletes.insert(target.clone());
            }
            PendingEffect::Edit { target, text } => {
                edits.insert(target.clone(), text.clone());
            }
            PendingEffect::React { .. } | PendingEffect::Unreact { .. } => {}
        }
    }
    (deletes, edits)
}

/// `before` adjusted for the entry about to be applied: a message the entry
/// deletes is not offered (the user just deleted it, whatever the cap then does
/// to it), and a message the entry edits reads as the new text.
pub(crate) fn adjust_for_entry(
    before: Vec<OwnMessage>,
    deletes: &HashSet<MessageId>,
    edits: &HashMap<MessageId, String>,
) -> Vec<OwnMessage> {
    before
        .into_iter()
        .filter(|(id, _)| !deletes.contains(id))
        .map(|(id, text)| match edits.get(&id) {
            Some(new) => (id, new.clone()),
            None => (id, text),
        })
        .collect()
}

/// `list` with `new` added (each id once), keeping the newest [`KEEP_DROPPED`].
pub(crate) fn push_capped(list: &mut Vec<OwnMessage>, new: Vec<OwnMessage>) {
    for item in new {
        if !list.iter().any(|(id, _)| *id == item.0) {
            list.push(item);
        }
    }
    let excess = list.len().saturating_sub(KEEP_DROPPED);
    list.drain(..excess);
}

/// The markers still to show: those whose message is not back in the room.
pub(crate) fn visible_markers<'a>(
    markers: &'a [OwnMessage],
    held: &HashSet<MessageId>,
) -> Vec<&'a OwnMessage> {
    markers
        .iter()
        .filter(|(id, _)| !held.contains(id))
        .collect()
}

/// Remember dropped messages for `room`.
pub(crate) fn record_dropped(room: VerifyingKey, dropped: Vec<OwnMessage>) {
    if dropped.is_empty() {
        return;
    }
    crate::util::defer(move || {
        NEWCOMER_DROPPED.with_mut(|all| push_capped(all.entry(room).or_default(), dropped));
    });
}

/// Forget markers for `room` (all of them, or only the ones for `ids`).
fn forget_markers(room: VerifyingKey, ids: Option<Vec<MessageId>>) {
    crate::util::defer(move || {
        NEWCOMER_DROPPED.with_mut(|all| match ids {
            None => {
                all.remove(&room);
            }
            Some(ids) => {
                if let Some(list) = all.get_mut(&room) {
                    list.retain(|(id, _)| !ids.contains(id));
                }
            }
        });
    });
}

/// How many markers are held for `room` (a test hook reads it).
pub(crate) fn marker_count(room: &VerifyingKey) -> usize {
    NEWCOMER_DROPPED
        .try_peek()
        .map(|all| all.get(room).map_or(0, |list| list.len()))
        .unwrap_or(0)
}

/// The note and the dropped lines, for a provisional member of `room`. Nothing
/// for anyone else (an invited member, the owner, a visitor, a newcomer who has
/// since been sponsored).
#[component]
pub(super) fn NewcomerLimitNotice(room: VerifyingKey) -> Element {
    crate::util::signal_guard::anchor();
    let (allowance_now, held, would_drop) = match ROOMS.try_read() {
        Ok(rooms) => match rooms.map.get(&room) {
            Some(r) if r.is_self_provisional() => {
                let allowance_now = allowance(&r.room_state.configuration.configuration);
                let messages = &r.room_state.recent_messages;
                // Records signed here but not applied yet count too: the room
                // sees them before the next send.
                let pending = match (OUTBOX.try_read(), r.self_verifying_key()) {
                    (Ok(outbox), Some(author)) => PendingOwn::read(&outbox, &room, &author),
                    (Err(_), _) => {
                        // Contended: render without them and come back.
                        crate::util::signal_guard::schedule_nudge();
                        PendingOwn::default()
                    }
                    (Ok(_), None) => PendingOwn::default(),
                };
                let would_drop = match (allowance_now, r.self_member_id()) {
                    (Some(allowance), Some(me)) => {
                        let eviction = own_eviction_of(allowance, messages, me, &pending);
                        send_would_drop(eviction.allowance, &eviction.records)
                    }
                    _ => false,
                };
                (
                    allowance_now,
                    messages
                        .messages
                        .iter()
                        .map(|m| m.id())
                        .collect::<HashSet<_>>(),
                    would_drop,
                )
            }
            _ => (None, HashSet::new(), false),
        },
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            return rsx! {};
        }
    };
    let Some(allowance_now) = allowance_now else {
        // Not a newcomer any more (sponsored, banned, the room closed): the
        // markers belong to the time they were.
        if marker_count(&room) > 0 {
            forget_markers(room, None);
        }
        return rsx! {};
    };
    let markers: Vec<OwnMessage> = match NEWCOMER_DROPPED.try_read() {
        Ok(all) => all.get(&room).cloned().unwrap_or_default(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            Vec::new()
        }
    };
    let returned: Vec<MessageId> = markers
        .iter()
        .filter(|(id, _)| held.contains(id))
        .map(|(id, _)| id.clone())
        .collect();
    if !returned.is_empty() {
        forget_markers(room, Some(returned));
    }
    let shown: Vec<OwnMessage> = visible_markers(&markers, &held)
        .into_iter()
        .cloned()
        .collect();
    let note = newcomer_note(allowance_now);
    let line = dropped_line(allowance_now);
    let warning = would_drop.then_some(SEND_WARNING);
    rsx! {
        // The composer's own column (`.conversation-column`, centred on a wide
        // window) and padding, so the note sits over the message box. The text
        // size is set a level further in: `.conversation-column > *` resets a
        // direct child's.
        div { class: "px-3 md:px-5 pb-1 conversation-column",
            div { class: "px-1",
                "data-testid": "newcomer-limit-section",
                div { class: "text-xs text-text-muted",
                    for (id , text) in shown.iter() {
                        p {
                            key: "{id}",
                            class: "mb-1 [overflow-wrap:anywhere]",
                            "data-testid": "newcomer-dropped-message",
                            span { class: "font-medium", "{line}" }
                            " \u{201C}{text}\u{201D}"
                        }
                    }
                    if let Some(warning) = warning {
                        p {
                            class: "mb-1 font-medium text-warning-text",
                            "data-testid": "newcomer-send-warning",
                            "{warning}"
                        }
                    }
                    p { "data-testid": "newcomer-limit-note", "{note}" }
                    p { "data-testid": "newcomer-sponsor-explainer", "{SPONSOR_EXPLAINER}" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The desktop app shows this note above its composer in the same words
    /// (`apps/river-app/src/rooms/outbox.rs`, `newcomer_note`). This side runs
    /// on every pull request, so a change to either copy fails here.
    #[test]
    fn the_desktop_app_shows_the_same_note() {
        let desktop = include_str!("../../../../apps/river-app/src/rooms/outbox.rs");
        for said in [
            newcomer_note(0),
            newcomer_note(1),
            newcomer_note(2).replace('2', "{n}"),
        ] {
            assert!(
                desktop.contains(&format!("\"{said}\"")),
                "the desktop app no longer says {said:?}"
            );
        }
    }
    use ed25519_dalek::SigningKey;
    use freenet_scaffold::util::FastHash;
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};

    fn id(n: i64) -> MessageId {
        MessageId(FastHash(n))
    }

    fn pending(records: &[bool]) -> PendingOwn {
        PendingOwn {
            records: records.to_vec(),
            ..Default::default()
        }
    }

    /// The author's records in a room that keeps 2 of them.
    fn own_records(messages: &MessagesV1, me: MemberId, records: &[bool]) -> Vec<bool> {
        own_eviction_of(2, messages, me, &pending(records)).records
    }

    fn own(ids: &[i64]) -> Vec<OwnMessage> {
        ids.iter().map(|n| (id(*n), format!("m{n}"))).collect()
    }

    fn held(ids: &[i64]) -> HashSet<MessageId> {
        ids.iter().map(|n| id(*n)).collect()
    }

    fn texts(v: Vec<OwnMessage>) -> Vec<String> {
        v.into_iter().map(|(_, t)| t).collect()
    }

    #[test]
    fn the_third_action_drops_the_oldest_message() {
        assert_eq!(
            texts(tracked_drops(true, Some(2), &own(&[1, 2]), &held(&[2, 3]))),
            vec!["m1"]
        );
    }

    /// An edit, a delete or a reaction is an action by the author and counts
    /// toward the cap, so it can push an older message out too.
    #[test]
    fn an_action_message_counts_toward_the_cap() {
        // m1, m2 held; the author reacts (id 9): m1 leaves.
        assert_eq!(
            texts(tracked_drops(true, Some(2), &own(&[1, 2]), &held(&[2, 9]))),
            vec!["m1"]
        );
    }

    #[test]
    fn nothing_is_tracked_for_anyone_who_is_not_a_newcomer() {
        // The same numbers as a drop, for a member the room invited.
        assert!(tracked_drops(false, Some(2), &own(&[1, 2]), &held(&[2, 3])).is_empty());
        // A room with no open-admission policy has no newcomers.
        assert!(tracked_drops(true, None, &own(&[1, 2]), &held(&[2, 3])).is_empty());
    }

    #[test]
    fn nothing_is_dropped_while_the_author_is_over_the_allowance_or_loses_nothing() {
        // Nothing left the list.
        assert!(tracked_drops(true, Some(2), &own(&[1]), &held(&[1, 2])).is_empty());
        // More held than the allowance: the cap did not act on them.
        assert!(tracked_drops(true, Some(2), &own(&[1, 2]), &held(&[1, 2, 3])).is_empty());
        // Under the allowance and one left (the history window, say): still marked,
        // the accepted limit of the heuristic.
        assert_eq!(
            texts(tracked_drops(true, Some(2), &own(&[1, 2]), &held(&[2]))),
            vec!["m1"]
        );
    }

    #[test]
    fn an_allowance_of_one_keeps_one() {
        let config = |n: u32| Configuration {
            public_admission: Some(river_core::room_state::provisional::PublicRoomPolicy {
                listed: false,
                max_provisional: 4,
                max_provisional_messages: n,
                max_provisional_bans: 4,
                pow: None,
            }),
            ..Default::default()
        };
        assert_eq!(allowance(&config(1)), Some(1));
        assert_eq!(allowance(&config(2)), Some(2));
        assert_eq!(allowance(&config(40)), Some(2)); // never more than one author keeps
        assert_eq!(allowance(&Configuration::default()), None);
        // The room's quota is also half its history window (`PublicRoomPolicy::quota`).
        let small = |recent: usize| Configuration {
            max_recent_messages: recent,
            ..config(40)
        };
        assert_eq!(allowance(&small(100)), Some(2));
        assert_eq!(allowance(&small(4)), Some(2));
        assert_eq!(allowance(&small(3)), Some(1));
        assert_eq!(allowance(&small(2)), Some(1));
        assert_eq!(allowance(&small(1)), Some(0));
        assert_eq!(allowance(&small(0)), Some(0));
        assert_eq!(
            texts(tracked_drops(true, Some(1), &own(&[1]), &held(&[2]))),
            vec!["m1"]
        );
        assert!(tracked_drops(true, Some(1), &own(&[1]), &held(&[1, 2])).is_empty());
        assert_eq!(
            newcomer_note(1),
            "Newcomers keep their latest message until a member sponsors them."
        );
        assert_eq!(
            newcomer_note(2),
            "Newcomers keep their 2 latest messages until a member sponsors them."
        );
    }

    /// Deleting the oldest held message makes the cap drop it, but the user
    /// deleted it: it is not offered. An edit of it reads as the new text.
    #[test]
    fn an_entry_that_deletes_or_edits_a_message_adjusts_what_is_offered() {
        let deletes: HashSet<MessageId> = [id(1)].into_iter().collect();
        let none_edits = HashMap::new();
        let adjusted = adjust_for_entry(own(&[1, 2]), &deletes, &none_edits);
        assert_eq!(texts(adjusted.clone()), vec!["m2"]);
        // The delete is the newcomer's newest action, so the cap drops message 1;
        // it is not offered, so nothing is marked.
        assert!(tracked_drops(true, Some(2), &adjusted, &held(&[2, 9])).is_empty());

        let edits: HashMap<MessageId, String> =
            [(id(1), "m1 edited".to_string())].into_iter().collect();
        let adjusted = adjust_for_entry(own(&[1, 2]), &HashSet::new(), &edits);
        assert_eq!(
            texts(tracked_drops(true, Some(2), &adjusted, &held(&[2, 9]))),
            vec!["m1 edited"]
        );
        // No effects: unchanged.
        assert_eq!(
            texts(adjust_for_entry(
                own(&[1, 2]),
                &HashSet::new(),
                &HashMap::new()
            )),
            vec!["m1", "m2"]
        );
    }

    #[test]
    fn an_entrys_deletes_and_edits_are_read_from_its_effects() {
        use super::super::outbox::PendingEffect::*;
        let effects = vec![
            Delete { target: id(1) },
            Edit {
                target: id(2),
                text: "new".into(),
            },
            React {
                target: id(3),
                emoji: "x".into(),
            },
            Unreact {
                target: id(4),
                emoji: "x".into(),
            },
        ];
        let (deletes, edits) = deletes_and_edits(&effects);
        assert_eq!(deletes, held(&[1]));
        assert_eq!(edits.len(), 1);
        assert_eq!(edits.get(&id(2)).map(String::as_str), Some("new"));
        let (d, e) = deletes_and_edits(&[]);
        assert!(d.is_empty() && e.is_empty());
    }

    /// The cases both clients run (`newcomer-warning-vectors.json`, read by the
    /// desktop app too): the warning's words and the explanation, and for each
    /// list of an author's records (`t` a visible text message, `x` any other
    /// record, oldest first) whether the next send would evict a visible message.
    const VECTORS: &str = include_str!("newcomer-warning-vectors.json");

    #[test]
    fn the_shared_vectors_hold_here() {
        let v: serde_json::Value = serde_json::from_str(VECTORS).unwrap();
        assert_eq!(v["warning"], SEND_WARNING);
        assert_eq!(v["react_warning"], REACT_WARNING);
        assert_eq!(v["unreact_warning"], UNREACT_WARNING);
        assert_eq!(v["react_swap_warning"], REACT_SWAP_WARNING);
        assert_eq!(
            v["react_change_or_remove_warning"],
            REACT_CHANGE_OR_REMOVE_WARNING
        );
        assert_eq!(v["delete_warning"], DELETE_WARNING);
        assert_eq!(v["edit_warning"], EDIT_WARNING);
        assert_eq!(v["edit_self_warning"], EDIT_SELF_WARNING);
        assert_eq!(
            v["edit_self_and_other_warning"],
            EDIT_SELF_AND_OTHER_WARNING
        );
        assert_eq!(v["explainer"], SPONSOR_EXPLAINER);
        let parse_records = |s: &str| -> Vec<bool> { s.chars().map(|ch| ch == 't').collect() };
        let cases = v["cases"].as_array().unwrap();
        assert!(cases.len() >= 10, "the vectors went vacuous");
        for c in cases {
            let allowance = c["allowance"].as_u64().unwrap() as usize;
            let records = parse_records(c["records"].as_str().unwrap());
            assert_eq!(
                send_would_drop(allowance, &records),
                c["warn"].as_bool().unwrap(),
                "{c}"
            );
        }
        let reaction_cases = v["reaction_cases"].as_array().unwrap();
        assert!(reaction_cases.len() >= 10, "reaction_cases went vacuous");
        for c in reaction_cases {
            let allowance = c["allowance"].as_u64().unwrap() as usize;
            let records = parse_records(c["records"].as_str().unwrap());
            let has_existing = c["has_existing"].as_bool().unwrap();
            let same_emoji = c["same_emoji"].as_bool().unwrap();
            let got = reaction_warning(allowance, &records, has_existing, same_emoji);
            let want_warn = c["warn"].as_bool().unwrap();
            assert_eq!(got.is_some(), want_warn, "{c}");
            if let Some(key) = c["kind"].as_str() {
                assert_eq!(got, v[key].as_str(), "{c}");
            }
        }
        let picker_cases = v["picker_cases"].as_array().unwrap();
        assert!(picker_cases.len() >= 8, "picker_cases went vacuous");
        for c in picker_cases {
            let allowance = c["allowance"].as_u64().unwrap() as usize;
            let records = parse_records(c["records"].as_str().unwrap());
            let has_existing = c["has_existing"].as_bool().unwrap();
            let got = reaction_picker_warning(allowance, &records, has_existing);
            assert_eq!(got, c["kind"].as_str().and_then(|k| v[k].as_str()), "{c}");
        }
        let delete_cases = v["delete_cases"].as_array().unwrap();
        assert!(delete_cases.len() >= 8, "delete_cases went vacuous");
        for c in delete_cases {
            let allowance = c["allowance"].as_u64().unwrap() as usize;
            let records = parse_records(c["records"].as_str().unwrap());
            let idx = c["delete_index"].as_u64().map(|n| n as usize);
            assert_eq!(
                super::delete_would_drop(allowance, &records, idx),
                c["warn"].as_bool().unwrap(),
                "{c}"
            );
        }
        let edit_cases = v["edit_cases"].as_array().unwrap();
        assert!(edit_cases.len() >= 8, "edit_cases went vacuous");
        for c in edit_cases {
            let allowance = c["allowance"].as_u64().unwrap() as usize;
            let records = parse_records(c["records"].as_str().unwrap());
            let idx = c["edit_index"].as_u64().map(|n| n as usize);
            let got = edit_warning(allowance, &records, idx);
            assert_eq!(got, c["kind"].as_str().and_then(|k| v[k].as_str()), "{c}");
        }
    }

    /// The records a warning is worked out from, with entries still in the outbox:
    /// `held` is what the room holds, `pending` what is being signed, `deletes` the
    /// held messages (by index) the pending deletes remove. The desktop app runs the
    /// same cases through its own outbox.
    #[test]
    fn the_shared_pending_vectors_hold_here() {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let me = MemberId::from(&sk.verifying_key());
        let flags = |s: &str| -> Vec<bool> { s.chars().map(|ch| ch == 't').collect() };
        let v: serde_json::Value = serde_json::from_str(VECTORS).unwrap();
        let cases = v["pending_cases"].as_array().unwrap();
        assert!(cases.len() >= 6, "pending_cases went vacuous");
        for c in cases {
            let allowance = c["allowance"].as_u64().unwrap() as usize;
            let held: Vec<_> = flags(c["held"].as_str().unwrap())
                .into_iter()
                .enumerate()
                .map(|(i, text)| {
                    let body = if text {
                        RoomMessageBody::public(format!("m{i}"))
                    } else {
                        RoomMessageBody::reaction(id(1), "x".into())
                    };
                    message_with(&sk, me, i as i64 + 1, body)
                })
                .collect();
            let deleting = c["deletes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| held[i.as_u64().unwrap() as usize].id())
                .collect();
            let messages = MessagesV1 {
                messages: held,
                ..Default::default()
            };
            let pending = PendingOwn {
                records: flags(c["pending"].as_str().unwrap()),
                deleting,
            };
            let ev = own_eviction_of(allowance, &messages, me, &pending);
            assert_eq!(ev.records, flags(c["records"].as_str().unwrap()), "{c}");
            assert_eq!(
                send_would_drop(allowance, &ev.records),
                c["warn"].as_bool().unwrap(),
                "{c}"
            );
        }
    }

    /// A message a pending send pushes out is not blamed on an edit or a delete, and
    /// the ones that stay are still found at their new places.
    #[test]
    fn held_messages_keep_their_places_when_pending_ones_push_the_oldest_out() {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let me = MemberId::from(&sk.verifying_key());
        let (first, second) = (message(&sk, me, 1, "first"), message(&sk, me, 2, "second"));
        let messages = MessagesV1 {
            messages: vec![first.clone(), second.clone()],
            ..Default::default()
        };
        let ev = own_eviction_of(2, &messages, me, &pending(&[true]));
        assert_eq!(ev.records, vec![true, true]);
        assert_eq!(ev.key_indices, HashMap::from([(second.id(), 0)]));
        assert_eq!(ev.edit_warning(&second.id()), Some(EDIT_SELF_WARNING));
        assert_eq!(ev.delete_warning(&second.id()), None);
    }

    /// The outbox's pending delete reaches the warning: its target is hidden already.
    #[test]
    fn a_pending_delete_in_the_outbox_marks_its_target() {
        use super::super::outbox::{Outbox, PendingEffect, PendingKind};
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let me = MemberId::from(&sk.verifying_key());
        let room_vk = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
        let held = message(&sk, me, 1, "going");
        let delete = message_with(&sk, me, 2, RoomMessageBody::delete(held.id())).message;
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&delete, &mut bytes).unwrap();
        let mut outbox = Outbox::default();
        outbox.enqueue(
            room_vk,
            PendingKind::Action {
                label: "delete",
                effects: vec![PendingEffect::Delete { target: held.id() }],
            },
            sk.verifying_key(),
            vec![(delete, bytes)],
        );
        let messages = MessagesV1 {
            messages: vec![held],
            ..Default::default()
        };
        let pending = PendingOwn::read(&outbox, &room_vk, &sk.verifying_key());
        let ev = own_eviction_of(2, &messages, me, &pending);
        assert_eq!(ev.records, vec![false, false]);
        assert!(!send_would_drop(2, &ev.records), "nothing visible to lose");

        // The same through what the delete, edit and reaction warnings read.
        let room_data = newcomer_room(&sk, messages);
        let records = |outbox| {
            provisional_records(&room_vk, &room_data, outbox)
                .expect("a newcomer who can send")
                .records
        };
        assert_eq!(records(None), vec![true]);
        assert_eq!(records(Some(&outbox)), vec![false, false]);
    }

    /// A room of `SigningKey::from_bytes(&[9; 32])` that keeps 2 messages of a
    /// newcomer, as the newcomer `sk` has it.
    fn newcomer_room(sk: &SigningKey, messages: MessagesV1) -> crate::room_data::RoomData {
        use ed25519_dalek::Signer;
        use river_core::room_state::configuration::AuthorizedConfigurationV1;
        use river_core::room_state::provisional::{
            AdmissionEvidence, AuthorizedProvisionalMember, ProvisionalMember, PublicRoomPolicy,
        };
        let owner = SigningKey::from_bytes(&[9u8; 32]);
        let mut room = crate::room_data::test_minimal_room_data(owner.verifying_key());
        room.self_sk = Some(sk.clone());
        room.room_state.configuration = AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: MemberId::from(&owner.verifying_key()),
                public_admission: Some(PublicRoomPolicy {
                    listed: false,
                    max_provisional: 4,
                    max_provisional_messages: 8,
                    max_provisional_bans: 4,
                    pow: None,
                }),
                ..Default::default()
            },
            &owner,
        );
        room.room_state
            .provisional
            .entries
            .push(AuthorizedProvisionalMember {
                provisional: ProvisionalMember {
                    member_vk: sk.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                signature: sk.sign(b"test"),
            });
        room.room_state.recent_messages = messages;
        room
    }

    #[test]
    fn reaction_picker_banner_distinguishes_swap_only_from_change_or_remove() {
        // No existing reaction on the message: reacting adds 1 record.
        assert_eq!(reaction_picker_warning(2, &[true], false), None);
        assert_eq!(
            reaction_picker_warning(2, &[true, true], false),
            Some(REACT_WARNING)
        );
        // Existing reaction on the message, oldest record is reaction (x) then text (t):
        // removing adds 1 (evicts x, keeps t), changing adds 2 (evicts x and t).
        assert_eq!(
            reaction_picker_warning(2, &[false, true], true),
            Some(REACT_SWAP_WARNING)
        );
        // Existing reaction on the message, oldest record is text (t) then reaction (x):
        // under allowance 2, even removing adds 1 and evicts t.
        assert_eq!(
            reaction_picker_warning(2, &[true, false], true),
            Some(REACT_CHANGE_OR_REMOVE_WARNING)
        );
        // Under allowance 3 with [t, x]: removing (1) keeps 3, changing (2) evicts t.
        assert_eq!(
            reaction_picker_warning(3, &[true, false], true),
            Some(REACT_SWAP_WARNING)
        );
    }

    #[test]
    fn delete_and_edit_warnings_distinguish_target_and_exclude_join_events() {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let me = MemberId::from(&sk.verifying_key());
        let joined = message_with(&sk, me, 1, RoomMessageBody::join_event());
        let only = message(&sk, me, 2, "only");
        let with_event = MessagesV1 {
            messages: vec![joined, only.clone()],
            ..Default::default()
        };
        let ev_event = own_eviction_of(2, &with_event, me, &pending(&[]));
        assert_eq!(ev_event.records, vec![false, true]);
        assert!(!send_would_drop(ev_event.allowance, &ev_event.records));
        assert_eq!(ev_event.delete_warning(&only.id()), None);
        assert_eq!(ev_event.edit_warning(&only.id()), None);

        let first = message(&sk, me, 1, "first");
        let second = message(&sk, me, 2, "second");
        let messages = MessagesV1 {
            messages: vec![first.clone(), second.clone()],
            ..Default::default()
        };
        let ev = own_eviction_of(2, &messages, me, &pending(&[]));
        assert_eq!(ev.records, vec![true, true]);
        // Deleting the oldest (first) leaves [second, delete_record]: second stays visible.
        assert_eq!(ev.delete_warning(&first.id()), None);
        // Deleting the newer (second) adds a delete record and evicts first too.
        assert_eq!(ev.delete_warning(&second.id()), Some(DELETE_WARNING));
        // Editing the oldest (first) adds an edit record and evicts first itself.
        assert_eq!(ev.edit_warning(&first.id()), Some(EDIT_SELF_WARNING));
        // Editing the newer (second) adds an edit record and evicts first.
        assert_eq!(ev.edit_warning(&second.id()), Some(EDIT_WARNING));
    }

    #[test]
    fn the_wording_is_in_plain_words() {
        for text in [
            SEND_WARNING,
            REACT_WARNING,
            UNREACT_WARNING,
            REACT_SWAP_WARNING,
            REACT_CHANGE_OR_REMOVE_WARNING,
            DELETE_WARNING,
            EDIT_WARNING,
            EDIT_SELF_WARNING,
            EDIT_SELF_AND_OTHER_WARNING,
            SPONSOR_EXPLAINER,
        ] {
            assert!(!text.contains('\u{2014}'), "{text}: no em-dash");
        }
    }

    /// The warning agrees with what the room does: the next record evicts the
    /// author's oldest, and the warning shows exactly when that is a visible message.
    #[test]
    fn the_warning_matches_the_drop_the_room_makes() {
        for allowance in 1..=2usize {
            for held_n in 0..=3usize {
                let before: Vec<OwnMessage> = (1..=held_n as i64)
                    .map(|n| (id(n), format!("m{n}")))
                    .collect();
                // One more record, then the room trims the author to the allowance.
                let mut after: Vec<i64> = (1..=held_n as i64 + 1).collect();
                while after.len() > allowance {
                    after.remove(0);
                }
                let dropped =
                    !tracked_drops(true, Some(allowance), &before, &held_ids(&after)).is_empty();
                let records = vec![true; held_n];
                assert_eq!(
                    send_would_drop(allowance, &records),
                    dropped,
                    "allowance {allowance}, held {held_n}"
                );
            }
        }
    }

    fn held_ids(ids: &[i64]) -> HashSet<MessageId> {
        held(ids)
    }

    /// Read from real room messages. An older reaction followed by a newer text
    /// does not warn, since the send evicts only the reaction; the reverse does.
    #[test]
    fn the_warning_reads_the_records_the_room_holds() {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let me = MemberId::from(&sk.verifying_key());
        let mut messages = MessagesV1 {
            messages: vec![message(&sk, me, 1, "one")],
            ..Default::default()
        };
        let would =
            |m: &MessagesV1, pending: &[bool]| send_would_drop(2, &own_records(m, me, pending));
        assert!(!would(&messages, &[]), "one held message");
        messages.messages.push(message(&sk, me, 2, "two"));
        assert!(would(&messages, &[]), "two held messages");
        // Another member's messages do not count.
        let other = MemberId(FastHash(77));
        let mut theirs = MessagesV1 {
            messages: vec![message(&sk, other, 1, "a"), message(&sk, other, 2, "b")],
            ..Default::default()
        };
        theirs.messages.push(message(&sk, me, 3, "mine"));
        assert!(!would(&theirs, &[]));

        // An older reaction, then a newer text: the send would evict the reaction.
        let target = messages.messages[0].id();
        let mut mixed = MessagesV1 {
            messages: vec![
                message_with(
                    &sk,
                    me,
                    1,
                    RoomMessageBody::reaction(target.clone(), "x".into()),
                ),
                message(&sk, me, 2, "text"),
            ],
            ..Default::default()
        };
        // Held newest first: the order is the room's `(time, id)`, not the vector's.
        mixed.messages.reverse();
        assert_eq!(own_records(&mixed, me, &[]), vec![false, true]);
        assert!(!would(&mixed, &[]), "the oldest record is a reaction");
        // The other way round: a text, then a newer reaction.
        mixed.messages = vec![
            message(&sk, me, 1, "text"),
            message_with(&sk, me, 2, RoomMessageBody::reaction(target, "x".into())),
        ];
        assert!(would(&mixed, &[]));
        // A held message the author deleted is not visible: nothing to lose.
        let mut deleted = MessagesV1 {
            messages: vec![message(&sk, me, 1, "gone"), message(&sk, me, 2, "kept")],
            ..Default::default()
        };
        deleted
            .actions_state
            .deleted
            .insert(deleted.messages[0].id());
        assert_eq!(own_records(&deleted, me, &[]), vec![false, true]);
        assert!(!would(&deleted, &[]));
    }

    /// A send signed here and not applied yet is already one of the author's
    /// records, so it counts toward the next send.
    #[test]
    fn a_pending_send_counts_toward_the_warning() {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let me = MemberId::from(&sk.verifying_key());
        let messages = MessagesV1 {
            messages: vec![message(&sk, me, 1, "held")],
            ..Default::default()
        };
        let would = |pending: &[bool]| send_would_drop(2, &own_records(&messages, me, pending));
        assert!(!would(&[]), "one held, nothing pending");
        assert!(
            would(&[true]),
            "one held and one pending: the next evicts the held one"
        );
        // A pending reaction is a record too: it still evicts the visible older message.
        assert!(would(&[false]));
    }

    /// The component feeds the outbox's pending records to the warning.
    #[test]
    fn the_notice_counts_records_still_in_the_outbox() {
        let code = crate::util::strip_comments(include_str!("newcomer_limit.rs"));
        let prod: String = code
            .split("#[cfg(test)]")
            .next()
            .unwrap()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(prod.contains("PendingOwn::read(&outbox,&room,&author)"));
        assert!(prod.contains("own_eviction_of(allowance,messages,me,&pending)"));
    }

    /// The outbox reports a signing entry's records, and only the author's.
    #[test]
    fn the_outbox_reports_pending_records() {
        use super::super::outbox::{Outbox, PendingKind};
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let other_sk = SigningKey::from_bytes(&[6u8; 32]);
        let me = MemberId::from(&sk.verifying_key());
        let room_vk = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
        let mk = |body: RoomMessageBody| {
            let m = MessageV1 {
                room_owner: MemberId(FastHash(1)),
                author: me,
                time: river_core::SignedTime::new(5, 0).unwrap(),
                content: body,
            };
            let mut bytes = Vec::new();
            ciborium::ser::into_writer(&m, &mut bytes).unwrap();
            (m, bytes)
        };
        let mut outbox = Outbox::default();
        outbox.enqueue(
            room_vk,
            PendingKind::Send {
                text: "a".into(),
                reply: None,
            },
            sk.verifying_key(),
            vec![mk(RoomMessageBody::public("a".into()))],
        );
        outbox.enqueue(
            room_vk,
            PendingKind::Action {
                label: "react",
                effects: vec![],
            },
            sk.verifying_key(),
            vec![mk(RoomMessageBody::reaction(
                MessageId(FastHash(3)),
                "x".into(),
            ))],
        );
        outbox.enqueue(
            room_vk,
            PendingKind::Action {
                label: "join",
                effects: vec![],
            },
            sk.verifying_key(),
            vec![mk(RoomMessageBody::join_event())],
        );
        assert_eq!(
            outbox.pending_records(&room_vk, &sk.verifying_key()),
            vec![true, false, false]
        );
        assert!(outbox
            .pending_records(&room_vk, &other_sk.verifying_key())
            .is_empty());
    }

    #[test]
    fn chip_bar_warning_aggregates_mixed_and_uniform_chip_outcomes() {
        // At [true] under allowance 2: tapping own chip unreacts (no drop), tapping other swaps (+2, drops).
        let one_msg = NewcomerEviction {
            allowance: 2,
            records: vec![true],
            key_indices: HashMap::new(),
        };
        assert_eq!(
            one_msg.chip_bar_warning(true, [true, false]),
            Some(REACT_SWAP_WARNING)
        );
        assert_eq!(one_msg.chip_bar_warning(true, [true]), None);

        // At [true, true] under allowance 2: own chip unreacts (UNREACT_WARNING), other swaps (REACT_SWAP_WARNING).
        let at_cap = NewcomerEviction {
            allowance: 2,
            records: vec![true, true],
            key_indices: HashMap::new(),
        };
        assert_eq!(at_cap.chip_bar_warning(true, [true]), Some(UNREACT_WARNING));
        assert_eq!(
            at_cap.chip_bar_warning(true, [false]),
            Some(REACT_SWAP_WARNING)
        );
        assert_eq!(
            at_cap.chip_bar_warning(true, [true, false]),
            Some(REACT_CHANGE_OR_REMOVE_WARNING)
        );
        assert_eq!(
            at_cap.chip_bar_warning(false, [false, false]),
            Some(REACT_WARNING)
        );
    }

    #[test]
    fn the_wording_promises_nothing_about_the_message() {
        for n in [0, 1, 2] {
            for text in [newcomer_note(n), dropped_line(n)] {
                for banned in [
                    "deleted",
                    "gone",
                    "removed",
                    "lost",
                    "back",
                    "again",
                    "forever",
                    "permanent",
                    "return",
                    "restore",
                    "will",
                ] {
                    assert!(!text.to_lowercase().contains(banned), "{text}: {banned}");
                }
            }
        }
        assert!(dropped_line(2).starts_with("No longer kept in the room"));
    }

    #[test]
    fn a_marker_clears_when_its_message_is_back() {
        let markers = own(&[1, 2]);
        assert_eq!(visible_markers(&markers, &held(&[])).len(), 2);
        let shown = visible_markers(&markers, &held(&[1]));
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, id(2));
    }

    #[test]
    fn at_most_five_markers_are_kept_and_an_id_is_noted_once() {
        let mut list = Vec::new();
        push_capped(&mut list, own(&[1, 2, 3, 4]));
        push_capped(&mut list, own(&[4, 5, 6, 7]));
        assert_eq!(texts(list.clone()), vec!["m3", "m4", "m5", "m6", "m7"]);
        assert_eq!(list.len(), KEEP_DROPPED);
    }

    /// Every action is watched, and only while the author is a newcomer: the
    /// snapshot before an apply is taken for any entry kind, behind the
    /// provisional check.
    #[test]
    fn the_commit_path_watches_every_action_of_a_newcomer_only() {
        let code = crate::util::strip_comments(include_str!("outbox_commit.rs"));
        let prod: String = code
            .split("#[cfg(test)]")
            .next()
            .unwrap()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            prod.contains("room_data.is_self_provisional().then(||"),
            "the snapshot must be taken only for a provisional member"
        );
        assert!(
            !prod.contains("matches!(e.kind,PendingKind::Send"),
            "drops must be tracked for every action, not only sends"
        );
        assert!(prod.contains("super::newcomer_limit::tracked_drops("));
        assert!(
            !prod.contains("tracked_drops(false"),
            "a call that says the author is not a newcomer tracks nothing"
        );
        // No kind-of-entry condition between the start of the per-entry loop and
        // the tracking call (a Send-only gate written any way at all).
        let from = prod
            .find("ready.iter().map(|e|{")
            .expect("the per-entry apply loop");
        let to = prod[from..]
            .find("tracked_drops(")
            .expect("the tracking call")
            + from;
        let region = &prod[from..to];
        assert!(!region.contains("PendingKind::Send"), "{region}");
        // The delete/edit adjustment is applied to every entry before the apply.
        assert!(prod.contains("super::newcomer_limit::adjust_for_entry("));
        assert!(
            prod.contains("PendingKind::Action{effects,..}=>super::newcomer_limit::deletes_and_edits(effects)"),
            "an entry's own deletes and edits must be read from its effects"
        );
    }

    fn message_with(
        sk: &SigningKey,
        author: MemberId,
        secs: i64,
        content: RoomMessageBody,
    ) -> AuthorizedMessageV1 {
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId(FastHash(1)),
                author,
                time: river_core::SignedTime::new(secs as u64, 0).unwrap(),
                content,
            },
            sk,
        )
    }

    fn message(sk: &SigningKey, author: MemberId, secs: i64, text: &str) -> AuthorizedMessageV1 {
        message_with(sk, author, secs, RoomMessageBody::public(text.to_string()))
    }

    /// Deleted messages are not offered as dropped; an edited one reads as it
    /// does now; an action is not a text message but is counted by id.
    #[test]
    fn own_messages_skip_deleted_use_edited_text_and_count_actions() {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let me = MemberId::from(&sk.verifying_key());
        let other = MemberId(FastHash(77));
        let (a, b, c, theirs) = (
            message(&sk, me, 1, "A original"),
            message(&sk, me, 2, "B deleted"),
            message(&sk, me, 3, "C"),
            message(&sk, other, 4, "someone else"),
        );
        let mut messages = MessagesV1 {
            messages: vec![a.clone(), b.clone(), c.clone(), theirs],
            ..Default::default()
        };
        messages.actions_state.deleted.insert(b.id());
        messages
            .actions_state
            .edited_content
            .insert(a.id(), "A edited".to_string());
        let live: Vec<String> = own_live_messages(&messages, me)
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        assert_eq!(live, vec!["A edited", "C"]);
        // The cap counts all three of mine, the deleted one too.
        assert_eq!(own_message_ids(&messages, me).len(), 3);
        // A reaction and a delete are actions of mine: not text messages to mark,
        // but counted by the cap.
        let reaction = message_with(&sk, me, 5, RoomMessageBody::reaction(c.id(), "x".into()));
        let delete = message_with(&sk, me, 6, RoomMessageBody::delete(b.id()));
        messages.messages.push(reaction.clone());
        messages.messages.push(delete.clone());
        assert_eq!(own_live_messages(&messages, me).len(), 2);
        let ids = own_message_ids(&messages, me);
        assert_eq!(ids.len(), 5);
        assert!(ids.contains(&reaction.id()) && ids.contains(&delete.id()));
    }
}
